//! 模型映射模块
//!
//! 在请求转发前，根据 Provider 配置替换请求中的模型名称

use crate::claude_desktop_config::ONE_M_CONTEXT_MARKER;
use crate::provider::Provider;
use serde_json::Value;

/// 模型映射配置
pub struct ModelMapping {
    pub haiku_model: Option<String>,
    pub sonnet_model: Option<String>,
    pub opus_model: Option<String>,
    pub fable_model: Option<String>,
    pub subagent_model: Option<String>,
    pub default_model: Option<String>,
}

impl ModelMapping {
    /// 从 Provider 配置中提取模型映射
    pub fn from_provider(provider: &Provider) -> Self {
        let env = provider.settings_config.get("env");

        Self {
            haiku_model: env
                .and_then(|e| e.get("ANTHROPIC_DEFAULT_HAIKU_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            sonnet_model: env
                .and_then(|e| e.get("ANTHROPIC_DEFAULT_SONNET_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            opus_model: env
                .and_then(|e| e.get("ANTHROPIC_DEFAULT_OPUS_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            fable_model: env
                .and_then(|e| e.get("ANTHROPIC_DEFAULT_FABLE_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            subagent_model: env
                .and_then(|e| e.get("CLAUDE_CODE_SUBAGENT_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            default_model: env
                .and_then(|e| e.get("ANTHROPIC_MODEL"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
        }
    }

    /// 检查是否配置了任何模型映射
    pub fn has_mapping(&self) -> bool {
        self.haiku_model.is_some()
            || self.sonnet_model.is_some()
            || self.opus_model.is_some()
            || self.fable_model.is_some()
            || self.subagent_model.is_some()
            || self.default_model.is_some()
    }

    /// 根据原始模型名称获取映射后的模型
    pub fn map_model(&self, original_model: &str) -> String {
        let model_lower = original_model.to_lowercase();

        // 1. 按模型类型匹配
        if model_lower.contains("fable") {
            if let Some(ref m) = self.fable_model {
                return m.clone();
            }
            // 未单独配置 fable 档时归入 opus 档，与 Claude Code 官方
            // 分类器降级方向一致（fable→opus），避免落到 default 失去层级。
            if let Some(ref m) = self.opus_model {
                return m.clone();
            }
        }
        if model_lower.contains("haiku") {
            if let Some(ref m) = self.haiku_model {
                return m.clone();
            }
        }
        if model_lower.contains("opus") {
            if let Some(ref m) = self.opus_model {
                return m.clone();
            }
        }
        if model_lower.contains("sonnet") {
            if let Some(ref m) = self.sonnet_model {
                return m.clone();
            }
        }

        if let Some(ref m) = self.subagent_model {
            if strip_one_m_suffix_for_upstream(original_model) == strip_one_m_suffix_for_upstream(m)
            {
                return original_model.to_string();
            }
        }

        // 2. 默认模型
        if let Some(ref m) = self.default_model {
            return m.clone();
        }

        // 3. 无映射，保持原样
        original_model.to_string()
    }
}

/// 对请求体应用模型映射
///
/// 返回 (映射后的请求体, 原始模型名, 映射后模型名)
pub fn apply_model_mapping(
    mut body: Value,
    provider: &Provider,
) -> (Value, Option<String>, Option<String>) {
    let mapping = ModelMapping::from_provider(provider);

    // 如果没有配置映射，直接返回
    if !mapping.has_mapping() {
        let original = body.get("model").and_then(|m| m.as_str()).map(String::from);
        return (body, original, None);
    }

    // 提取原始模型名
    let original_model = body.get("model").and_then(|m| m.as_str()).map(String::from);

    if let Some(ref original) = original_model {
        let mapped = mapping.map_model(original);

        if mapped != *original {
            log::debug!("[ModelMapper] 模型映射: {original} → {mapped}");
            body["model"] = serde_json::json!(mapped);
            return (body, Some(original.clone()), Some(mapped));
        }
    }

    (body, original_model, None)
}

/// Claude Code 通过 `[1M]` 后缀声明 100 万上下文能力；上游 API
/// 通常不接受这个本地能力标记，转发前需要剥离。
pub fn strip_one_m_suffix_for_upstream(model: &str) -> &str {
    let trimmed = model.trim_end();
    let marker = ONE_M_CONTEXT_MARKER.as_bytes();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= marker.len()
        && bytes[bytes.len() - marker.len()..].eq_ignore_ascii_case(marker)
    {
        return trimmed[..trimmed.len() - marker.len()].trim_end();
    }
    model
}

pub fn strip_one_m_suffix_for_upstream_from_body(mut body: Value) -> Value {
    let Some(model) = body.get("model").and_then(Value::as_str) else {
        return body;
    };

    let stripped = strip_one_m_suffix_for_upstream(model);
    if stripped != model {
        log::debug!("[ModelMapper] 去除本地 1M 标记: {model} → {stripped}");
        body["model"] = serde_json::json!(stripped);
    }
    body
}

/// Claude `/v1/messages` 是否应把响应中的 `model` 字段回写为客户端可见的请求模型。
// Adapted from farion1231/cc-switch 50473613 (MIT)
pub fn should_force_response_model_for_app(app_type: &crate::app_config::AppType) -> bool {
    matches!(
        app_type,
        crate::app_config::AppType::Claude | crate::app_config::AppType::ClaudeDesktop
    )
}

/// 返回本次请求应当回写到 Claude 响应中的客户端模型名；不适用或缺失/无效时返回 `None`。
pub fn force_response_model_for_request<'a>(
    app_type: &crate::app_config::AppType,
    request_model: &'a str,
) -> Option<&'a str> {
    if !should_force_response_model_for_app(app_type) {
        return None;
    }
    let trimmed = request_model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return None;
    }
    Some(trimmed)
}

/// 把 Anthropic 形态响应 JSON 中的 `model` 字段改写为 `client_model`。
///
/// 改写的路径（存在时）：
/// - 顶层 `model`
/// - `message.model`（SSE `message_start` 或嵌套 message 对象）
///
/// 任一字段被修改时返回 `true`。
pub fn rewrite_anthropic_response_model(json: &mut Value, client_model: &str) -> bool {
    let client_model = client_model.trim();
    if client_model.is_empty() || client_model.eq_ignore_ascii_case("unknown") {
        return false;
    }

    let mut changed = false;

    if let Some(model) = json.get("model").and_then(Value::as_str) {
        if model != client_model {
            json["model"] = Value::String(client_model.to_string());
            changed = true;
        }
    }

    if let Some(message) = json.get_mut("message") {
        if let Some(model) = message.get("model").and_then(Value::as_str) {
            if model != client_model {
                message["model"] = Value::String(client_model.to_string());
                changed = true;
            }
        }
    }

    changed
}

/// 改写单个 SSE 事件块（不含尾部空行）内的 `model` 字段。
///
/// 按 SSE 规范合并同一事件块内的全部 `data:` 行后再解析 JSON，从而同时兼容单行与
/// 多行拆分的 `data:` 负载；非 JSON 的 data 行与控制字段原样保留。
pub fn rewrite_anthropic_sse_event_block(event_text: &str, client_model: &str) -> String {
    let client_model = client_model.trim();
    if client_model.is_empty()
        || client_model.eq_ignore_ascii_case("unknown")
        || !event_text.contains("\"model\"")
    {
        return event_text.to_string();
    }

    let lines = super::sse::split_sse_lines(event_text);
    let mut data_payloads: Vec<&str> = Vec::new();
    let mut first_data_prefix: Option<&str> = None;

    for &line in &lines {
        if let Some(rest) = line.strip_prefix("data:") {
            let (prefix, payload) = if let Some(after_space) = rest.strip_prefix(' ') {
                ("data: ", after_space)
            } else {
                ("data:", rest)
            };
            if first_data_prefix.is_none() {
                first_data_prefix = Some(prefix);
            }
            data_payloads.push(payload);
        }
    }

    let Some(first_prefix) = first_data_prefix else {
        return event_text.to_string();
    };

    let joined_owned;
    let joined: &str = if data_payloads.len() == 1 {
        data_payloads[0]
    } else {
        joined_owned = data_payloads.join("\n");
        &joined_owned
    };

    let trimmed = joined.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" || !trimmed.starts_with('{') {
        return event_text.to_string();
    }

    let Ok(mut json) = serde_json::from_str::<Value>(trimmed) else {
        return event_text.to_string();
    };
    if !rewrite_anthropic_response_model(&mut json, client_model) {
        return event_text.to_string();
    }
    let Ok(rewritten) = serde_json::to_string(&json) else {
        return event_text.to_string();
    };

    let mut out_lines = Vec::with_capacity(lines.len());
    let mut emitted_data = false;
    for line in lines {
        if line.starts_with("data:") {
            if !emitted_data {
                out_lines.push(format!("{first_prefix}{rewritten}"));
                emitted_data = true;
            }
        } else {
            out_lines.push(line.to_string());
        }
    }
    out_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create_provider_with_mapping() -> Provider {
        Provider {
            id: "test".to_string(),
            name: "Test".to_string(),
            settings_config: json!({
                "env": {
                    "ANTHROPIC_MODEL": "default-model",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "haiku-mapped",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "sonnet-mapped",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "opus-mapped",
                    "ANTHROPIC_DEFAULT_FABLE_MODEL": "fable-mapped"
                }
            }),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    fn create_provider_without_mapping() -> Provider {
        Provider {
            id: "test".to_string(),
            name: "Test".to_string(),
            settings_config: json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    #[test]
    fn test_sonnet_mapping() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "claude-sonnet-4-5-20250929"});
        let (result, original, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "sonnet-mapped");
        assert_eq!(original, Some("claude-sonnet-4-5-20250929".to_string()));
        assert_eq!(mapped, Some("sonnet-mapped".to_string()));
    }

    #[test]
    fn test_haiku_mapping() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "claude-haiku-4-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "haiku-mapped");
        assert_eq!(mapped, Some("haiku-mapped".to_string()));
    }

    #[test]
    fn test_opus_mapping() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "claude-opus-4-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "opus-mapped");
        assert_eq!(mapped, Some("opus-mapped".to_string()));
    }

    #[test]
    fn test_fable_mapping() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "claude-fable-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "fable-mapped");
        assert_eq!(mapped, Some("fable-mapped".to_string()));
    }

    #[test]
    fn test_fable_with_one_m_suffix_mapping() {
        // Claude Code 实际会发 claude-fable-5[1m] 形态（issue #3980）
        let provider = create_provider_with_mapping();
        let body = json!({"model": "claude-fable-5[1m]"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "fable-mapped");
        assert_eq!(mapped, Some("fable-mapped".to_string()));
    }

    #[test]
    fn test_fable_falls_back_to_opus_when_unset() {
        let mut provider = create_provider_with_mapping();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_MODEL": "default-model",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "opus-mapped"
            }
        });
        let body = json!({"model": "claude-fable-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "opus-mapped");
        assert_eq!(mapped, Some("opus-mapped".to_string()));
    }

    #[test]
    fn test_fable_falls_back_to_default_without_opus() {
        let mut provider = create_provider_with_mapping();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_MODEL": "default-model"
            }
        });
        let body = json!({"model": "claude-fable-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "default-model");
        assert_eq!(mapped, Some("default-model".to_string()));
    }

    #[test]
    fn test_thinking_does_not_affect_model_mapping() {
        // Issue #2081: thinking 参数不应影响模型映射
        let provider = create_provider_with_mapping();
        let body = json!({
            "model": "claude-sonnet-4-5",
            "thinking": {"type": "enabled"}
        });
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "sonnet-mapped");
        assert_eq!(mapped, Some("sonnet-mapped".to_string()));
    }

    #[test]
    fn test_thinking_adaptive_does_not_affect_model_mapping() {
        // Issue #2081: adaptive thinking 也不应影响模型映射
        let provider = create_provider_with_mapping();
        let body = json!({
            "model": "claude-sonnet-4-5",
            "thinking": {"type": "adaptive"}
        });
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "sonnet-mapped");
        assert_eq!(mapped, Some("sonnet-mapped".to_string()));
    }

    #[test]
    fn test_thinking_disabled() {
        let provider = create_provider_with_mapping();
        let body = json!({
            "model": "claude-sonnet-4-5",
            "thinking": {"type": "disabled"}
        });
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "sonnet-mapped");
        assert_eq!(mapped, Some("sonnet-mapped".to_string()));
    }

    #[test]
    fn test_unknown_model_uses_default() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "some-unknown-model"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "default-model");
        assert_eq!(mapped, Some("default-model".to_string()));
    }

    #[test]
    fn test_subagent_model_preserved_before_default_fallback() {
        let mut provider = create_provider_with_mapping();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_MODEL": "default-model",
                "CLAUDE_CODE_SUBAGENT_MODEL": "gpt-5.4-mini"
            }
        });

        let body = json!({"model": "gpt-5.4-mini"});
        let (result, original, mapped) = apply_model_mapping(body, &provider);

        assert_eq!(result["model"], "gpt-5.4-mini");
        assert_eq!(original, Some("gpt-5.4-mini".to_string()));
        assert!(mapped.is_none());
    }

    #[test]
    fn test_subagent_model_preserved_with_one_m_suffix_before_default_fallback() {
        let mut provider = create_provider_with_mapping();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_MODEL": "default-model",
                "CLAUDE_CODE_SUBAGENT_MODEL": "gpt-5.4-mini"
            }
        });

        let body = json!({"model": "gpt-5.4-mini[1M]"});
        let (result, original, mapped) = apply_model_mapping(body, &provider);

        assert_eq!(result["model"], "gpt-5.4-mini[1M]");
        assert_eq!(original, Some("gpt-5.4-mini[1M]".to_string()));
        assert!(mapped.is_none());
    }

    #[test]
    fn test_no_mapping_configured() {
        let provider = create_provider_without_mapping();
        let body = json!({"model": "claude-sonnet-4-5"});
        let (result, original, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "claude-sonnet-4-5");
        assert_eq!(original, Some("claude-sonnet-4-5".to_string()));
        assert!(mapped.is_none());
    }

    #[test]
    fn test_case_insensitive() {
        let provider = create_provider_with_mapping();
        let body = json!({"model": "Claude-SONNET-4-5"});
        let (result, _, mapped) = apply_model_mapping(body, &provider);
        assert_eq!(result["model"], "sonnet-mapped");
        assert_eq!(mapped, Some("sonnet-mapped".to_string()));
    }

    #[test]
    fn strips_one_m_suffix_before_upstream() {
        let body = json!({"model": "deepseek-v4-pro[1M]"});
        let result = strip_one_m_suffix_for_upstream_from_body(body);
        assert_eq!(result["model"], "deepseek-v4-pro");
    }

    #[test]
    fn strips_one_m_suffix_after_mapping() {
        let mut provider = create_provider_with_mapping();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "deepseek-v4-pro [1M]"
            }
        });

        let body = json!({"model": "claude-sonnet-4-6"});
        let (mapped, _, _) = apply_model_mapping(body, &provider);
        let result = strip_one_m_suffix_for_upstream_from_body(mapped);

        assert_eq!(result["model"], "deepseek-v4-pro");
    }

    #[test]
    fn keeps_model_without_one_m_suffix() {
        let body = json!({"model": "deepseek-v4-pro"});
        let result = strip_one_m_suffix_for_upstream_from_body(body);
        assert_eq!(result["model"], "deepseek-v4-pro");
    }

    // Adapted from farion1231/cc-switch 50473613 (MIT)
    #[test]
    fn rewrite_response_model_updates_top_level_and_message() {
        let mut json = json!({
            "id": "msg_1",
            "model": "grok-4.5-build-free",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "step by step",
                    "signature": "sig_abc123"
                },
                {
                    "type": "text",
                    "text": "hello"
                }
            ],
            "message": {
                "id": "msg_1",
                "model": "grok-4.5-build-free",
                "role": "assistant",
                "content": []
            }
        });
        assert!(rewrite_anthropic_response_model(
            &mut json,
            "claude-fable-5"
        ));
        assert_eq!(json["model"], "claude-fable-5");
        assert_eq!(json["message"]["model"], "claude-fable-5");
        assert_eq!(json["content"][0]["signature"], "sig_abc123");
    }

    #[test]
    fn rewrite_response_model_noop_when_already_client_model_or_invalid() {
        let mut json = json!({"model": "claude-fable-5"});
        assert!(!rewrite_anthropic_response_model(
            &mut json,
            "claude-fable-5"
        ));
        assert!(!rewrite_anthropic_response_model(&mut json, ""));
        assert!(!rewrite_anthropic_response_model(&mut json, "   "));
        assert!(!rewrite_anthropic_response_model(&mut json, "unknown"));
        assert!(!rewrite_anthropic_response_model(&mut json, "UNKNOWN"));
        assert_eq!(json["model"], "claude-fable-5");
    }

    #[test]
    fn rewrite_sse_event_rewrites_message_start_and_preserves_other_events() {
        let event = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"grok-4.5-build-free\",\"content\":[]}}";
        let out = rewrite_anthropic_sse_event_block(event, "claude-fable-5");
        assert!(out.contains("\"model\":\"claude-fable-5\""));
        assert!(!out.contains("grok-4.5-build-free"));
        assert!(out.starts_with("event: message_start\ndata: "));

        let ping = "event: ping\ndata: {not-json}";
        assert_eq!(
            rewrite_anthropic_sse_event_block(ping, "claude-fable-5"),
            ping
        );

        let thinking = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_xyz\"}}";
        assert_eq!(
            rewrite_anthropic_sse_event_block(thinking, "claude-fable-5"),
            thinking
        );

        let multiline = "event: message_start\ndata: {\"type\":\"message_start\",\ndata: \"message\":{\"id\":\"m2\",\"model\":\"grok-4.5-build-free\"}}";
        let multiline_out = rewrite_anthropic_sse_event_block(multiline, "claude-fable-5");
        assert!(multiline_out.contains("\"model\":\"claude-fable-5\""));
        assert!(!multiline_out.contains("grok-4.5-build-free"));
        assert_eq!(multiline_out.lines().count(), 2);

        let bare_cr = "event: message_start\rdata: {\"type\":\"message_start\",\"message\":{\"id\":\"m3\",\"model\":\"grok-4.5-build-free\"}}";
        let bare_cr_out = rewrite_anthropic_sse_event_block(bare_cr, "claude-fable-5");
        assert!(bare_cr_out.contains("\"model\":\"claude-fable-5\""));
        assert!(!bare_cr_out.contains("grok-4.5-build-free"));
    }

    #[test]
    fn force_response_model_applies_only_to_claude_apps_with_valid_model() {
        assert_eq!(
            force_response_model_for_request(&crate::app_config::AppType::Claude, "claude-fable-5"),
            Some("claude-fable-5")
        );
        assert_eq!(
            force_response_model_for_request(
                &crate::app_config::AppType::ClaudeDesktop,
                " claude-fable-5 "
            ),
            Some("claude-fable-5")
        );
        assert_eq!(
            force_response_model_for_request(&crate::app_config::AppType::Claude, "unknown"),
            None
        );
        assert_eq!(
            force_response_model_for_request(&crate::app_config::AppType::Claude, "  "),
            None
        );
        assert_eq!(
            force_response_model_for_request(&crate::app_config::AppType::Codex, "claude-fable-5"),
            None
        );
    }
}
