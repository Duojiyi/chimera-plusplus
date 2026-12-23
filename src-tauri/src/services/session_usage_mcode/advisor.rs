//! MCode stores some advisor charges only in completed tool results.
//! Adapted from farion1231/cc-switch 8ef5da9a4a55 (MIT).
use super::{save_watermark, HistoryModels};
use crate::database::Database;
use crate::error::AppError;
use crate::proxy::usage::parser::TokenUsage;
use crate::services::{
    session_usage::{cost_columns, SessionSyncResult},
    sql_helpers::INPUT_TOKEN_SEMANTICS_FRESH,
    usage_stats::{find_model_pricing, has_recorded_request_id},
};
use rusqlite::{params, Connection, Statement, Transaction};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;

const SETTLE_MS: i64 = 120_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    model_id: String,
    provider_id: Option<String>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read_tokens: Option<u32>,
    cache_write_tokens: Option<u32>,
    duration_ms: Option<f64>,
}

struct Charge {
    request_id: String,
    session_id: String,
    created_ms: i64,
    details: Details,
    usage: TokenUsage,
}

fn parse_call(
    call: &Value,
    session: &str,
    created_ms: i64,
    row: i64,
    index: usize,
) -> Option<Charge> {
    if !matches!(
        call.get("tool_name")?.as_str()?,
        "advisor" | "advisor_review"
    ) {
        return None;
    }
    #[derive(Deserialize)]
    struct ToolResult {
        details: Details,
    }
    let raw = call.get("tool_call_result_data")?.as_str()?;
    let ToolResult { details } = serde_json::from_str(raw).ok()?;
    if details.model_id.trim().is_empty() {
        return None;
    }
    // The reported input total includes both cache reads and cache writes.
    // Store the three components separately, like the native MCode table.
    let read = details.cache_read_tokens.unwrap_or_default();
    let write = details.cache_write_tokens.unwrap_or_default();
    let usage = TokenUsage {
        input_tokens: details
            .input_tokens
            .unwrap_or_default()
            .checked_sub(read)?
            .checked_sub(write)?,
        output_tokens: details.output_tokens.unwrap_or_default(),
        cache_read_tokens: read,
        cache_creation_tokens: write,
        model: Some(details.model_id.clone()),
        ..Default::default()
    };
    if !usage.has_billable_tokens() {
        return None;
    }
    let identity = match call
        .get("tool_call_id")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(id) if !id.is_empty() => format!("call:{id}"),
        _ => format!("row:{row}:{index}"),
    };
    Some(Charge {
        request_id: format!("mcode-advisor:{session}:{identity}"),
        session_id: session.to_string(),
        created_ms,
        details,
        usage,
    })
}

impl Charge {
    // Some earlier versions also wrote the same request to the native usage
    // table. Its timestamp is the start, while the tool result marks the end.
    fn in_native_usage(
        &self,
        query: &mut Statement<'_>,
        history: &mut HistoryModels<'_>,
    ) -> Result<bool, AppError> {
        let mut rows = query.query(params![
            self.session_id,
            self.details.input_tokens.unwrap_or_default(),
            self.usage.output_tokens,
            self.created_ms.saturating_sub(600_000),
            self.created_ms.saturating_add(60_000),
        ])?;
        let model = self.details.model_id.as_str();
        while let Some(row) = rows.next()? {
            let matches = match row.get::<_, Option<String>>(0)? {
                None => history.lookup(&self.session_id, row.get(1)?).as_deref() == Some(model),
                Some(native) => {
                    native == model
                        || native.split_once('/').is_some_and(|(provider, name)| {
                            name == model
                                && self
                                    .details
                                    .provider_id
                                    .as_deref()
                                    .is_none_or(|id| id == provider)
                        })
                }
            };
            if matches {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn insert(&self, tx: &Transaction<'_>) -> Result<bool, AppError> {
        if has_recorded_request_id(tx, &self.request_id)? {
            return Ok(false);
        }
        let model = &self.details.model_id;
        let [input, output, read, write, total] = cost_columns(
            "mcode",
            &self.usage,
            find_model_pricing(tx, model).as_ref(),
            Decimal::ONE,
        );
        let latency = self
            .details
            .duration_ms
            .filter(|ms| ms.is_finite() && *ms > 0.0)
            .map_or(0, |ms| ms.round() as i64);
        tx.execute(
            "INSERT INTO proxy_request_logs (
                request_id, provider_id, app_type, model, request_model,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd,
                total_cost_usd, latency_ms, status_code, session_id, provider_type,
                is_streaming, cost_multiplier, created_at, data_source, input_token_semantics
             ) VALUES (?1, '_mcode_advisor', 'mcode', ?2, ?2, ?3, ?4, ?5, ?6,
                       ?7, ?8, ?9, ?10, ?11, ?12, 200, ?13, 'mcode_advisor', 1, '1',
                       ?14, 'mcode_advisor', ?15)",
            params![
                self.request_id,
                model,
                self.usage.input_tokens,
                self.usage.output_tokens,
                self.usage.cache_read_tokens,
                self.usage.cache_creation_tokens,
                input,
                output,
                read,
                write,
                total,
                latency,
                self.session_id,
                self.created_ms / 1000,
                INPUT_TOKEN_SEMANTICS_FRESH,
            ],
        )?;
        Ok(true)
    }
}

pub(super) fn sync(
    db: &Database,
    source: &Connection,
    key: &str,
) -> Result<SessionSyncResult, AppError> {
    let mut result = SessionSyncResult::default();
    let supported: bool = source.query_row(
        "SELECT COUNT(*) = 4 FROM pragma_table_info('local_runtime_message_rows')
         WHERE name IN ('id', 'session_id', 'created_at_ms', 'data_json')",
        [],
        |r| r.get(0),
    )?;
    if !supported {
        return Ok(result);
    }
    let cursor: i64 = db.conn_guard()?.query_row(
        "SELECT COALESCE(MAX(last_line_offset), 0) FROM session_log_sync WHERE file_path = ?1",
        [key],
        |r| r.get(0),
    )?;
    let mut messages = source.prepare(
        "SELECT id, session_id, created_at_ms,
                CASE WHEN instr(data_json, 'advisor') > 0 THEN data_json END
         FROM local_runtime_message_rows WHERE id > ?1 ORDER BY id",
    )?;
    let mut native = source.prepare(
        "SELECT model, ts FROM local_runtime_token_usage WHERE session_id = ?1
         AND ts BETWEEN ?4 AND ?5
         AND input_tokens + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0) = ?2
         AND output_tokens + COALESCE(reasoning_tokens, 0) = ?3",
    )?;
    let mut history = HistoryModels::prepare(source);
    let mut rows = messages.query([cursor])?;
    let mut mark = cursor;
    let mut settled = true;
    let cutoff = chrono::Utc::now().timestamp_millis() - SETTLE_MS;
    let mut charges = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let created_ms = row.get::<_, Option<i64>>(2)?.unwrap_or_default();
        // A later ID can be an older backfill. Import it by identity, but
        // never advance the cursor past the first potentially streaming row.
        if created_ms >= cutoff {
            settled = false;
            continue;
        }
        if settled {
            mark = id;
        }
        let (Some(session), Some(data)) = (
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(3)?,
        ) else {
            continue;
        };
        if session.is_empty() || created_ms <= 0 {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for (index, call) in calls.iter().enumerate() {
            if let Some(charge) = parse_call(call, &session, created_ms, id, index) {
                if charge.in_native_usage(&mut native, &mut history)? {
                    result.skipped += 1;
                } else {
                    charges.push(charge);
                }
            }
        }
    }
    if mark == cursor && charges.is_empty() {
        return Ok(result);
    }
    // Keep the application database unlocked while reading and parsing MCode.
    let mut conn = db.conn_guard()?;
    let tx = conn.transaction()?;
    for charge in charges {
        if charge.insert(&tx)? {
            result.imported += 1;
        } else {
            result.skipped += 1;
        }
    }
    save_watermark(&tx, key, mark)?;
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::sync_from_database;
    use super::*;
    use serde_json::json;

    fn source() -> Connection {
        let source = Connection::open_in_memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, cost_usd REAL);
             CREATE TABLE local_runtime_message_rows (
                id INTEGER PRIMARY KEY, session_id TEXT, created_at_ms INTEGER, data_json TEXT);",
            )
            .unwrap();
        source
    }

    fn call(tool: &str, id: &str) -> Value {
        let nested = json!({"details":{
            "modelId":"vendor/model", "providerId":"p", "inputTokens":100,
            "cacheReadTokens":60, "cacheWriteTokens":10, "outputTokens":33, "durationMs":127.6
        }});
        json!({"tool_name":tool, "tool_call_id":id, "tool_call_result_data":nested.to_string()})
    }

    fn message(source: &Connection, session: &str, ts: i64, calls: Value) {
        source
            .execute(
                "INSERT INTO local_runtime_message_rows (session_id, created_at_ms, data_json)
             VALUES (?1, ?2, ?3)",
                params![session, ts, json!({"tool_calls":calls}).to_string()],
            )
            .unwrap();
    }

    #[test]
    fn advisor_tracks_calls_separately_and_splits_both_cache_components() {
        let source = source();
        let db = Database::memory().unwrap();
        message(
            &source,
            "s1",
            100_000,
            json!([
                call("advisor", "call-1"), call("advisor_review", ""), call("advisor", ""),
                call("advisor", "call-1"), call("other", "ignored"),
                {"tool_name":"advisor","tool_call_result_data":"bad JSON"}
            ]),
        );
        message(&source, "s2", 100_000, json!([call("advisor", "call-1")]));
        source
            .execute_batch(
                "INSERT INTO local_runtime_message_rows (session_id, created_at_ms, data_json)
             VALUES ('s1', 100000, '{\"msg_content\":\"advisor\"}'), ('s1', 100000, 'advisor');
             PRAGMA query_only = ON;",
            )
            .unwrap();
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            (result.imported, result.skipped, result.files_scanned),
            (4, 1, 1)
        );
        let count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'mcode_advisor'
             AND model = 'vendor/model' AND input_tokens = 30 AND output_tokens = 33
             AND cache_read_tokens = 60 AND cache_creation_tokens = 10
             AND input_token_semantics = ?1 AND latency_ms = 128",
                [INPUT_TOKEN_SEMANTICS_FRESH],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 4);
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            0
        );
    }

    #[test]
    fn advisor_waits_for_streaming_rows_without_losing_an_older_backfill() {
        let source = source();
        let db = Database::memory().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        message(&source, "s1", now, json!([]));
        message(
            &source,
            "s1",
            100_000,
            json!([call("advisor_review", "backfill")]),
        );
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            1
        );
        assert_eq!(db.rollup_and_prune(1).unwrap(), 1);
        source.execute(
            "UPDATE local_runtime_message_rows SET created_at_ms = 200000, data_json = ?1 WHERE id = 1",
            [json!({"tool_calls":[call("advisor", "settled")]}).to_string()],
        ).unwrap();
        let recovered = sync_from_database(&db, &source, "mcode").unwrap();
        assert_eq!((recovered.imported, recovered.skipped), (1, 1));
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            0
        );
    }

    #[test]
    fn advisor_deduplicates_native_totals_in_the_same_session_and_time_window() {
        let source = source();
        let db = Database::memory().unwrap();
        source
            .execute_batch(
                "INSERT INTO local_runtime_token_usage VALUES
             (1, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
            )
            .unwrap();
        message(&source, "s1", 101_000, json!([call("advisor", "native")]));
        message(&source, "s2", 101_000, json!([call("advisor", "other")]));
        message(&source, "s1", 800_000, json!([call("advisor", "later")]));
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert!(result.errors.is_empty());
        assert_eq!((result.imported, result.skipped), (3, 1));
        let conn = db.conn.lock().unwrap();
        assert!(has_recorded_request_id(&conn, "mcode:s1:1").unwrap());
        assert!(!has_recorded_request_id(&conn, "mcode-advisor:s1:call:native").unwrap());
        assert!(has_recorded_request_id(&conn, "mcode-advisor:s2:call:other").unwrap());
        assert!(has_recorded_request_id(&conn, "mcode-advisor:s1:call:later").unwrap());
    }

    #[test]
    fn advisor_rejects_empty_and_inconsistent_totals() {
        for details in [
            json!({"modelId":"m","inputTokens":0,"outputTokens":0}),
            json!({"modelId":"m","inputTokens":1,"cacheReadTokens":2}),
            json!({"modelId":"m","inputTokens":-1}),
            json!({"modelId":"m","inputTokens":4294967296_u64}),
            json!({"modelId":" ","outputTokens":2}),
        ] {
            let mut value = call("advisor", "bad");
            value["tool_call_result_data"] = json!(json!({"details":details}).to_string());
            assert!(parse_call(&value, "s1", 123, 1, 0).is_none());
        }
    }
}
