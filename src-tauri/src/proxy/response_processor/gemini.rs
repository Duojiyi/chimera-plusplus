//! Native Gemini can finish HTTP 200 with an SSE error or stop after sending
//! thoughts alone. Observe the wire without changing any bytes or keeping
//! prompt, response or error text. Adapted from farion1231/cc-switch
//! 6da6f679f and 7d5eaa6df (MIT).
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

enum Failure {
    Upstream(u16),
    ThoughtOnly,
}

#[derive(Default)]
pub(super) struct GeminiStreamProgress {
    thought: AtomicBool,
    answered: AtomicBool,
    failure: OnceLock<Failure>,
}

impl GeminiStreamProgress {
    pub(super) fn observe(&self, data: &str) {
        if self.failure.get().is_some()
            || (!data.contains("\"error\"")
                && (self.answered.load(Ordering::Relaxed)
                    || !(data.contains("\"candidates\"") || data.contains("\"promptFeedback\""))))
        {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some(error) = event.get("error").filter(|value| {
            value.as_object().is_some_and(|obj| !obj.is_empty())
                || value
                    .as_str()
                    .is_some_and(|message| !message.trim().is_empty())
        }) {
            let code = error
                .get("code")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|n| (400..600).contains(n))
                .unwrap_or(502);
            let _ = self.failure.set(Failure::Upstream(code as u16));
            return;
        }
        if event
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && s != "BLOCK_REASON_UNSPECIFIED")
        {
            self.answered.store(true, Ordering::Relaxed);
            return;
        }
        let Some(candidates) = event.get("candidates").and_then(Value::as_array) else {
            return;
        };
        for candidate in candidates {
            if candidate
                .get("finishReason")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty() && s != "FINISH_REASON_UNSPECIFIED")
            {
                self.answered.store(true, Ordering::Relaxed);
                return;
            }
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if part.get("thought").and_then(Value::as_bool) == Some(true)
                        && part["functionCall"].is_null()
                    {
                        self.thought.store(true, Ordering::Relaxed);
                    } else if part
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        || [
                            "functionCall",
                            "inlineData",
                            "fileData",
                            "executableCode",
                            "codeExecutionResult",
                        ]
                        .iter()
                        .any(|key| !part[*key].is_null())
                    {
                        self.answered.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            }
        }
    }

    // A dropped client can finish the usage collector too. Only a genuine
    // upstream EOF establishes that there was no answer after the thoughts.
    pub(super) fn eof(&self) {
        if self.thought.load(Ordering::Relaxed) && !self.answered.load(Ordering::Relaxed) {
            let _ = self.failure.set(Failure::ThoughtOnly);
        }
    }

    pub(super) fn failure(&self, http_status: u16) -> Option<(u16, String)> {
        Some(match self.failure.get()? {
            Failure::Upstream(code) => (*code, format!("HTTP {http_status} / SSE {code}")),
            Failure::ThoughtOnly => (
                502,
                format!("HTTP {http_status} / SSE ended without finishReason"),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{
        handler_config::GEMINI_PARSER_CONFIG,
        handler_context::tests::usage_context,
        hyper_client::ProxyResponse,
        response_processor::{
            handle_streaming,
            tests::{assert_usage_log, build_state},
        },
    };
    use std::sync::Arc;

    const THOUGHT: &str = r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"…"}]}}]}"#;
    const ERROR: &str = r#"{"error":{"code":429,"message":"do not persist this raw text"}}"#;

    #[test]
    fn gemini_stream_progress_needs_actual_eof_and_no_visible_or_terminal_event() {
        for final_event in [
            r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"functionCall":{"name":"read"}}]}}]}"#,
            r#"{"candidates":[{"finishReason":"STOP"}]}"#,
            r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#,
        ] {
            let progress = GeminiStreamProgress::default();
            progress.observe(THOUGHT);
            assert!(progress.failure(200).is_none());
            progress.observe(final_event);
            progress.eof();
            assert!(progress.failure(200).is_none(), "{final_event}");
            progress.observe(ERROR);
            assert_eq!(progress.failure(200).unwrap().0, 429);
        }
        let progress = GeminiStreamProgress::default();
        progress.observe(r#"{"error":null,"candidates":[]}"#);
        progress.eof();
        assert!(progress.failure(200).is_none());
    }

    #[tokio::test]
    async fn gemini_stream_logs_error_or_incomplete_answer_without_rewriting_bytes_or_double_counting(
    ) {
        let usage = r#"{"usageMetadata":{"promptTokenCount":4,"totalTokenCount":5}}"#;
        for (body, status, error, billable) in [
            (
                format!("data: {ERROR}"),
                429,
                Some("HTTP 200 / SSE 429"),
                false,
            ),
            (
                format!("data: {THOUGHT}\n\n"),
                502,
                Some("HTTP 200 / SSE ended without finishReason"),
                false,
            ),
            (
                format!("data: {THOUGHT}\n\ndata: {ERROR}"),
                429,
                Some("HTTP 200 / SSE 429"),
                false,
            ),
            (format!("data: {THOUGHT}\n\ndata: {usage}"), 200, None, true),
            (format!("data: {usage}\n\ndata: {ERROR}"), 200, None, true),
        ] {
            let db = Arc::new(crate::database::Database::memory().unwrap());
            let state = build_state(db.clone());
            let ctx = usage_context(&db, "gemini", true).await;
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("content-type", "text/event-stream".parse().unwrap());
            let upstream =
                ProxyResponse::buffered(axum::http::StatusCode::OK, headers, body.clone().into());
            let response =
                handle_streaming(upstream, &ctx, &state, &GEMINI_PARSER_CONFIG, None).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            assert_eq!(bytes.as_ref(), body.as_bytes());
            assert_usage_log(&db, &ctx, true, status, billable).await;
            let description: Option<String> = db
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT error_message FROM proxy_request_logs", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(description.as_deref(), error);
        }
    }
}
