//! Codex Responses ↔ OpenAI Chat Completions conversion.
//!
//! This module is used when the Codex client talks to CC Switch through the
//! Responses API, while the selected upstream provider only exposes an
//! OpenAI-compatible Chat Completions endpoint.

use super::codex_chat_common::{
    append_reasoning_content, chat_thinking_part_text, codex_item_with_agent_payload_text,
    copy_tool_call_extra_content, extract_reasoning_field_text, extract_reasoning_summary_text,
    fill_gemini_thought_signature_fallback, normalize_inline_think,
    reject_codex_remote_compaction_items, response_function_call_item,
    response_function_call_item_with_namespace, ORPHAN_TOOL_OUTPUT_MARKER,
};
use crate::provider::CodexChatReasoningConfig;
use crate::proxy::{
    error::ProxyError,
    json_canonical::{
        canonical_json_string, canonicalize_json_string_if_parseable, canonicalize_tool_arguments,
        short_sha256_hex,
    },
    usage::parser::first_nonzero_cache_tokens,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const EXTRA_CHAT_PASSTHROUGH_FIELDS: &[&str] = &[
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "metadata",
    "n",
    "parallel_tool_calls",
    "presence_penalty",
    "response_format",
    "seed",
    // `service_tier` is deliberately not forwarded: catalogs generated for
    // Chat lines declare no tiers, so any tier Codex sends was never offered
    // for the model (see `strip_undeclared_codex_service_tier`).
    "stop",
    "stream_options",
    "top_logprobs",
    "user",
];

const TOOL_SEARCH_PROXY_NAME: &str = "tool_search";
/// Wrapper key for replayed tool-call arguments that are not a JSON object;
/// shared by the Chat and Anthropic bridges.
pub(crate) const RAW_TOOL_ARGUMENTS_FIELD: &str = "__raw_arguments";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CHAT_TOOL_NAME_MAX_LEN: usize = 64;
// Responses Lite wraps top-level tools in this namespace (CC Switch a2ab4f4318, MIT).
const DEFAULT_TOOL_NAMESPACE: &str = "functions";
const CUSTOM_TOOL_INPUT_DESCRIPTION: &str = "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description.";
const CUSTOM_TOOL_PRESERVED_METADATA_HEADING: &str = "Original tool definition:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexToolKind {
    Function,
    Namespace,
    Custom,
    ToolSearch,
}

#[derive(Debug, Clone)]
pub(crate) struct CodexToolSpec {
    pub(crate) kind: CodexToolKind,
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
}

// Adapted from farion1231/cc-switch c73d8a48 (MIT)
#[derive(Debug, Clone, Default)]
pub(crate) struct CodexToolContext {
    chat_tools: Vec<Value>,
    seen_chat_names: HashSet<String>,
    restricted: bool,
    chat_name_to_spec: HashMap<String, CodexToolSpec>,
    identity_to_chat_name: HashMap<(Option<String>, String), String>,
}

enum PendingToolPayload {
    Function { tool: Value },
    Custom { tool: Value },
    ToolSearch,
}

struct PendingCodexTool {
    namespace: Option<String>,
    name: String,
    spec_kind: CodexToolKind,
    preferred_chat_name: String,
    payload: PendingToolPayload,
}

fn normalize_tool_namespace(namespace: Option<&str>) -> Option<String> {
    namespace
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn canonical_tool_identity_bytes(namespace: Option<&str>, name: &str) -> Vec<u8> {
    match namespace {
        Some(ns) => format!("{}:{ns}:{name}", ns.len()).into_bytes(),
        None => format!("none::{name}").into_bytes(),
    }
}

fn is_valid_chat_tool_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn sanitize_chat_tool_prefix(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if is_valid_chat_tool_char(ch) {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() && max_len > 0 {
        out.push('t');
    }
    out
}

fn disambiguated_chat_tool_name(namespace: Option<&str>, name: &str, attempt: usize) -> String {
    let raw_candidate = match namespace {
        Some(ns) => format!("{ns}__{name}"),
        None => name.to_string(),
    };
    let hash = short_sha256_hex(&canonical_tool_identity_bytes(namespace, name));
    let suffix = if attempt == 0 {
        format!("__{hash}")
    } else {
        format!("__{hash}_{attempt}")
    };
    let prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let prefix = sanitize_chat_tool_prefix(&raw_candidate, prefix_len);
    format!("{prefix}{suffix}")
}

fn build_custom_chat_tool(tool: &Value, chat_name: &str) -> Value {
    let description = json!(responses_custom_tool_description(tool));
    json!({
        "type": "function",
        "function": {
            "name": chat_name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {
                    CUSTOM_TOOL_INPUT_FIELD: {
                        "type": "string",
                        "description": CUSTOM_TOOL_INPUT_DESCRIPTION
                    }
                },
                "required": [CUSTOM_TOOL_INPUT_FIELD]
            }
        }
    })
}

fn build_tool_search_chat_tool(chat_name: &str) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": chat_name,
            "description": "Search and load Codex tools, plugins, connectors, and MCP namespaces for the current task.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query for tools or connectors to load."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of tool groups to return."
                    }
                },
                "required": ["query"]
            }
        }
    })
}

fn collect_response_tool(
    tool: &Value,
    seen_identities: &mut HashSet<(Option<String>, String)>,
    out: &mut Vec<PendingCodexTool>,
) {
    match tool {
        Value::String(name) => {
            collect_response_tool(
                &json!({
                    "type": "custom",
                    "name": name
                }),
                seen_identities,
                out,
            );
        }
        Value::Object(_) => match tool.get("type").and_then(|v| v.as_str()) {
            Some("function") => {
                let Some(name) = responses_tool_name(tool) else {
                    return;
                };
                if !seen_identities.insert((None, name.clone())) {
                    return;
                }
                out.push(PendingCodexTool {
                    namespace: None,
                    preferred_chat_name: name.clone(),
                    name,
                    spec_kind: CodexToolKind::Function,
                    payload: PendingToolPayload::Function { tool: tool.clone() },
                });
            }
            Some("custom") => {
                let Some(name) = responses_tool_name(tool) else {
                    return;
                };
                if !seen_identities.insert((None, name.clone())) {
                    return;
                }
                out.push(PendingCodexTool {
                    namespace: None,
                    preferred_chat_name: name.clone(),
                    name,
                    spec_kind: CodexToolKind::Custom,
                    payload: PendingToolPayload::Custom { tool: tool.clone() },
                });
            }
            Some("tool_search") => {
                let name = TOOL_SEARCH_PROXY_NAME.to_string();
                if !seen_identities.insert((None, name.clone())) {
                    return;
                }
                out.push(PendingCodexTool {
                    namespace: None,
                    preferred_chat_name: name.clone(),
                    name,
                    spec_kind: CodexToolKind::ToolSearch,
                    payload: PendingToolPayload::ToolSearch,
                });
            }
            Some("namespace") => {
                let Some(namespace) =
                    normalize_tool_namespace(tool.get("name").and_then(|v| v.as_str()))
                else {
                    return;
                };
                let Some(children) = tool
                    .get("tools")
                    .or_else(|| tool.get("children"))
                    .and_then(|v| v.as_array())
                else {
                    return;
                };

                for child in children {
                    let (spec_kind, payload) = match child.get("type").and_then(Value::as_str) {
                        Some("function") => (
                            CodexToolKind::Namespace,
                            PendingToolPayload::Function {
                                tool: child.clone(),
                            },
                        ),
                        Some("custom") => (
                            CodexToolKind::Custom,
                            PendingToolPayload::Custom {
                                tool: child.clone(),
                            },
                        ),
                        _ => continue,
                    };
                    let Some(name) = responses_tool_name(child) else {
                        continue;
                    };
                    let ns = Some(namespace.clone());
                    if !seen_identities.insert((ns.clone(), name.clone())) {
                        continue;
                    }
                    let preferred_chat_name = flatten_namespace_tool_name(&namespace, &name);
                    out.push(PendingCodexTool {
                        namespace: ns,
                        name,
                        spec_kind,
                        preferred_chat_name,
                        payload,
                    });
                }
            }
            _ => {}
        },
        _ => {}
    }
}

impl CodexToolContext {
    /// Both bridges advertise the same filtered declarations and choice.
    pub(crate) fn select_chat_tools(
        &self,
        choice: Option<&Value>,
    ) -> Result<(Vec<&Value>, Option<Value>), ProxyError> {
        let Some(allowed) = choice.filter(|tc| tc["type"] == "allowed_tools") else {
            return Ok((
                self.chat_tools.iter().collect(),
                choice.map(|tc| responses_tool_choice_to_chat(tc, self)),
            ));
        };
        let tools: Vec<_> = self.chat_tools.iter().collect();
        let required = allowed["mode"] == "required";
        let mapped = match tools.as_slice() {
            [] if required => {
                return Err(ProxyError::InvalidRequest(
                    "No supported tool matches the required allowed_tools list".to_string(),
                ))
            }
            [] => None,
            [only] if required => Some(json!({
                "type":"function", "function":{"name":only["function"]["name"]}
            })),
            _ if required => Some(json!("required")),
            _ => Some(json!("auto")),
        };
        Ok((tools, mapped))
    }

    pub(crate) fn validate_returned_tool(&self, name: &str) -> Result<(), ProxyError> {
        if self.restricted && self.lookup_chat_name(name).is_none() {
            return Err(ProxyError::TransformError(
                "Upstream selected a tool outside the allowed_tools list".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn lookup_chat_name(&self, chat_name: &str) -> Option<&CodexToolSpec> {
        if let Some(spec) = self.chat_name_to_spec.get(chat_name) {
            return Some(spec);
        }
        // A bare name can refer to a default-namespace tool unless another
        // selected namespace declares the same name. "bulk_edit" is not "edit".
        let qualified = self.identity_to_chat_name.get(&(
            Some(DEFAULT_TOOL_NAMESPACE.to_string()),
            chat_name.to_string(),
        ))?;
        if self
            .chat_name_to_spec
            .iter()
            .any(|(other, spec)| other != qualified && spec.name == chat_name)
        {
            return None;
        }
        self.chat_name_to_spec.get(qualified)
    }

    pub(crate) fn has_longer_chat_name(&self, prefix: &str) -> bool {
        let extends = |name: &str| name.len() > prefix.len() && name.starts_with(prefix);
        // Include excluded names when assembling fragments. A gateway may
        // start an unselected "read_file" with the permitted name "read".
        self.seen_chat_names.iter().any(|name| extends(name))
            || self.identity_to_chat_name.keys().any(|(namespace, name)| {
                namespace.as_deref() == Some(DEFAULT_TOOL_NAMESPACE) && extends(name)
            })
    }

    pub(crate) fn can_stream_tool(&self, name: &str, has_arguments: bool) -> bool {
        if self.restricted {
            // Wait for arguments and a complete identity. Ambiguous short
            // names remain buffered until the final validation at EOF.
            return has_arguments
                && !self.has_longer_chat_name(name)
                && self.lookup_chat_name(name).is_some();
        }
        !self.has_longer_chat_name(name) || (has_arguments && self.lookup_chat_name(name).is_some())
    }

    pub(crate) fn is_custom_tool_chat_name(&self, chat_name: &str) -> bool {
        self.lookup_chat_name(chat_name)
            .is_some_and(|spec| matches!(&spec.kind, CodexToolKind::Custom))
    }

    pub(crate) fn chat_name_for_response_function(
        &self,
        name: &str,
        namespace: Option<&str>,
    ) -> String {
        let normalized_ns = normalize_tool_namespace(namespace);
        let trimmed_name = name.trim();
        if !trimmed_name.is_empty() {
            if let Some(chat_name) = self
                .identity_to_chat_name
                .get(&(normalized_ns.clone(), trimmed_name.to_string()))
            {
                return chat_name.clone();
            }
            // Replayed history can predate the switch to Responses Lite or vice versa.
            let alternate = match normalized_ns.as_deref() {
                None => Some(Some(DEFAULT_TOOL_NAMESPACE.to_string())),
                Some(DEFAULT_TOOL_NAMESPACE) => Some(None),
                Some(_) => None,
            };
            if let Some(chat_name) = alternate.and_then(|ns| {
                self.identity_to_chat_name
                    .get(&(ns, trimmed_name.to_string()))
            }) {
                return chat_name.clone();
            }
        }

        if let Some(ns) = normalized_ns.as_deref() {
            return flatten_namespace_tool_name(ns, trimmed_name);
        }

        if trimmed_name.len() > CHAT_TOOL_NAME_MAX_LEN {
            return disambiguated_chat_tool_name(None, trimmed_name, 0);
        }

        name.to_string()
    }

    fn register_pending_tools(&mut self, pending: Vec<PendingCodexTool>) {
        let mut preferred_counts: HashMap<String, usize> = HashMap::new();
        for item in &pending {
            *preferred_counts
                .entry(item.preferred_chat_name.clone())
                .or_insert(0) += 1;
        }

        let mut assigned_names: Vec<Option<String>> = vec![None; pending.len()];

        // First reserve preferred names that fit within the 64-char limit and
        // are unambiguous (including legacy flattened long namespace names when
        // non-colliding, and literal top-level names on top-vs-namespace clashes).
        for (idx, item) in pending.iter().enumerate() {
            let count = preferred_counts
                .get(&item.preferred_chat_name)
                .copied()
                .unwrap_or(0);
            let keeps_preferred = !item.preferred_chat_name.trim().is_empty()
                && item.preferred_chat_name.len() <= CHAT_TOOL_NAME_MAX_LEN
                && (count == 1 || item.namespace.is_none())
                && !self.seen_chat_names.contains(&item.preferred_chat_name);
            if keeps_preferred {
                self.seen_chat_names
                    .insert(item.preferred_chat_name.clone());
                assigned_names[idx] = Some(item.preferred_chat_name.clone());
            }
        }

        // Deterministically disambiguate any colliding or >64-char tool names using
        // a length-prefixed canonical `(namespace, name)` SHA-256 suffix.
        for (idx, item) in pending.iter().enumerate() {
            if assigned_names[idx].is_some() {
                continue;
            }
            let mut attempt = 0usize;
            let chat_name = loop {
                let candidate =
                    disambiguated_chat_tool_name(item.namespace.as_deref(), &item.name, attempt);
                if self.seen_chat_names.insert(candidate.clone()) {
                    break candidate;
                }
                attempt += 1;
            };
            assigned_names[idx] = Some(chat_name);
        }

        for (item, maybe_chat_name) in pending.into_iter().zip(assigned_names) {
            let Some(chat_name) = maybe_chat_name else {
                continue;
            };
            let chat_tool = match &item.payload {
                PendingToolPayload::Function { tool } => {
                    let Some(chat_tool) = responses_function_tool_to_chat_tool(tool, &chat_name)
                    else {
                        continue;
                    };
                    chat_tool
                }
                PendingToolPayload::Custom { tool } => build_custom_chat_tool(tool, &chat_name),
                PendingToolPayload::ToolSearch => build_tool_search_chat_tool(&chat_name),
            };
            let identity = (item.namespace.clone(), item.name.clone());
            let spec = CodexToolSpec {
                kind: item.spec_kind,
                name: item.name,
                namespace: item.namespace,
            };
            self.identity_to_chat_name
                .insert(identity, chat_name.clone());
            self.chat_name_to_spec.insert(chat_name, spec);
            self.chat_tools.push(chat_tool);
        }
    }
}

pub(crate) fn build_codex_tool_context_from_request(body: &Value) -> CodexToolContext {
    let mut context = CodexToolContext::default();
    let mut seen_identities: HashSet<(Option<String>, String)> = HashSet::new();
    let mut pending: Vec<PendingCodexTool> = Vec::new();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            collect_response_tool(tool, &mut seen_identities, &mut pending);
        }
    }

    if let Some(input) = body.get("input") {
        collect_input_declared_tools(input, &mut seen_identities, &mut pending);
    }

    context.register_pending_tools(pending);
    if let Some(choice) = body
        .get("tool_choice")
        .filter(|tc| tc["type"] == "allowed_tools")
    {
        let names = allowed_chat_names(choice, &context);
        // Keep the forward identity map for past calls. New replies must resolve
        // only against names sent this turn, including bare default aliases.
        context.restricted = true;
        context
            .chat_name_to_spec
            .retain(|name, _| names.contains(name));
        context
            .chat_tools
            .retain(|tool| chat_tool_name(tool).is_some_and(|name| names.contains(name)));
    }

    context
}

#[cfg(test)]
pub(super) fn restricted_edit_request() -> Value {
    json!({
        "model":"m", "input":[
            {"role":"user","content":"Edit."},
            {"type":"function_call","name":"edit","call_id":"old","arguments":"{}"},
            {"type":"function_call_output","call_id":"old","output":"ok"}
        ],
        "tools":[
            {"type":"function","name":"edit","parameters":{"type":"object"}},
            {"type":"function","name":"read","parameters":{"type":"object"}},
            {"type":"namespace","name":"functions","tools":[{"type":"custom","name":"edit"}]}
        ],
        "tool_choice":{"type":"allowed_tools","mode":"required","tools":[
            {"type":"custom","namespace":"functions","name":"edit"}
        ]}
    })
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request.
#[cfg(test)]
pub fn responses_to_chat_completions(body: Value) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning(body, None)
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request,
/// using provider-declared Codex Chat reasoning capabilities when available.
#[cfg(test)]
pub fn responses_to_chat_completions_with_reasoning(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning_for_upstream(body, reasoning_config, "")
}

pub fn responses_to_chat_completions_with_reasoning_for_upstream(
    mut body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
    upstream_url: &str,
) -> Result<Value, ProxyError> {
    reject_codex_remote_compaction_items(&body)?;
    super::codex::sync_configuration_effort(&mut body);
    let mut result = json!({});
    let tool_context = build_codex_tool_context_from_request(&body);

    if let Some(model) = body.get("model") {
        result["model"] = model.clone();
    }

    let mut messages = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        let instructions = instruction_text(instructions);
        if !instructions.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": instructions
            }));
        }
    }

    if let Some(input) = body.get("input") {
        append_responses_input_as_chat_messages(input, &mut messages, &tool_context)?;
    }
    // 严格校验的上游（Mistral）拒收 assistant 历史里的 reasoning_content，
    // 与 Claude → Chat 路径的 should_preserve_reasoning_content_for_openai_chat 同口径。
    // Adapted from farion1231/cc-switch f72c3048, e580a271 (MIT)
    if super::is_mistral_api(upstream_url) {
        let stripped = strip_assistant_reasoning_content(&mut messages);
        if stripped > 0 {
            log::debug!(
                "[Codex Chat] Dropped reasoning_content from {stripped} assistant message(s)"
            );
        }
    }
    let messages = if is_minimax_endpoint(upstream_url) {
        collapse_system_messages_to_head(messages)
    } else {
        messages
    };
    result["messages"] = json!(messages);

    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(max_tokens) = body.get("max_output_tokens") {
        if super::transform::is_openai_o_series(model) {
            result["max_completion_tokens"] = max_tokens.clone();
        } else {
            result["max_tokens"] = max_tokens.clone();
        }
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        result["max_tokens"] = max_tokens.clone();
    }
    if let Some(max_tokens) = body.get("max_completion_tokens") {
        result["max_completion_tokens"] = max_tokens.clone();
    }

    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = body.get(key) {
            result[key] = value.clone();
        }
    }

    apply_reasoning_options(&mut result, &body, model, reasoning_config);

    let (tools, choice) = tool_context.select_chat_tools(body.get("tool_choice"))?;
    if !tools.is_empty() {
        result["tools"] = json!(tools);
    }

    if let Some(choice) = choice {
        result["tool_choice"] = choice;
    }

    for key in EXTRA_CHAT_PASSTHROUGH_FIELDS {
        if let Some(value) = body.get(*key) {
            result[*key] = value.clone();
        }
    }
    drop_responses_only_stream_options(&mut result);

    // Strict OpenAI-compatible upstreams (vLLM, enterprise gateways) reject
    // requests that carry tool_choice or parallel_tool_calls without a non-empty
    // tools array. Drop both fields when tools ended up absent or empty after
    // conversion to avoid 503/400 from such providers.
    let has_tools = result
        .get("tools")
        .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
    if !has_tools {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("tool_choice");
            obj.remove("parallel_tool_calls");
        }
    }
    // OpenAI 兼容上游在流式下默认不在 SSE 里返回 usage，必须显式声明
    // include_usage 才会在末尾吐 usage chunk。Codex CLI 用 Responses 协议、
    // 自身不带 stream_options，缺这一注入会导致 kimi/MiniMax 等第三方流式请求的
    // token/成本/缓存命中率全部漏记（input/output/cache 全为 0）。
    // 与 Claude→openai_chat 路径共用同一 helper，保证两个客户端方向一致。
    super::transform::inject_openai_stream_include_usage(&mut result);

    if super::transform_codex_chat_gemini_schema::upstream_requires_string_enums(model) {
        let coerced = super::transform_codex_chat_gemini_schema::coerce_chat_tool_enums_for_gemini(
            &mut result,
        );
        if coerced > 0 {
            log::debug!("[CodexChat] coerced tool enums of {coerced} tool(s) for Gemini upstream");
        }
    }

    let signature_fallbacks = fill_gemini_thought_signature_fallback(&mut result);
    if signature_fallbacks > 0 {
        log::debug!(
            "[CodexChat] filled {signature_fallbacks} missing Gemini thought signature(s) with the skip placeholder"
        );
    }

    Ok(result)
}

/// `stream_options.reasoning_summary_delivery` 是 Responses 协议的字段，Chat Completions
/// 没有它；严格校验的上游（Mistral）收到会整条 422（#9507）。只删这一项，删完为空时整个键删掉。
// Adapted from farion1231/cc-switch 5494a765 (MIT)
fn drop_responses_only_stream_options(result: &mut Value) {
    let Some(obj) = result.as_object_mut() else {
        return;
    };
    let Some(stream_options) = obj.get_mut("stream_options").and_then(Value::as_object_mut) else {
        return;
    };
    if stream_options
        .remove("reasoning_summary_delivery")
        .is_some()
        && stream_options.is_empty()
    {
        obj.remove("stream_options");
    }
}

/// 移除 assistant 历史里的 `reasoning_content`，返回被移除的消息条数。
// Adapted from farion1231/cc-switch f72c3048 (MIT)
fn strip_assistant_reasoning_content(messages: &mut [Value]) -> usize {
    let mut stripped = 0;
    for message in messages.iter_mut() {
        let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
        if !is_assistant {
            continue;
        }
        if let Some(obj) = message.as_object_mut() {
            if obj.remove("reasoning_content").is_some() {
                stripped += 1;
            }
        }
    }
    stripped
}

fn is_minimax_endpoint(upstream_url: &str) -> bool {
    let Ok(url) = url::Url::parse(upstream_url.trim()) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("api.minimax.cn" | "api.minimax.io" | "api.minimaxi.com")
    )
}

fn kimi_coding_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("k3") || model.contains("kimi-k3") || model.contains("for-coding")
}

fn kimi_coding_effort(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some("low"),
        "medium" | "high" => Some("high"),
        "xhigh" | "max" | "ultra" => Some("max"),
        _ => None,
    }
}

fn apply_reasoning_options(
    result: &mut Value,
    body: &Value,
    model: &str,
    config: Option<&CodexChatReasoningConfig>,
) {
    let Some(config) = config else {
        if kimi_coding_model(model) {
            if let Some(enabled) = reasoning_requested(body) {
                result["thinking"] = json!({"type": if enabled { "adaptive" } else { "disabled" }});
                if enabled {
                    if let Some(effort) = body
                        .pointer("/reasoning/effort")
                        .and_then(Value::as_str)
                        .and_then(kimi_coding_effort)
                    {
                        result["reasoning_effort"] = json!(effort);
                    }
                }
            }
        } else if super::transform::supports_reasoning_effort(model) {
            if let Some(effort) = body.pointer("/reasoning/effort") {
                result["reasoning_effort"] = effort.clone();
            }
        }
        return;
    };

    let supports_effort = config.supports_effort.unwrap_or(false);
    let supports_thinking = config.supports_thinking.unwrap_or(false) || supports_effort;
    let Some(reasoning_enabled) = reasoning_requested(body) else {
        return;
    };

    if supports_thinking {
        match config
            .thinking_param
            .as_deref()
            .unwrap_or("thinking")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "thinking" => {
                result["thinking"] = json!({
                    "type": if reasoning_enabled {
                        if kimi_coding_model(model) { "adaptive" } else { "enabled" }
                    } else { "disabled" }
                });
            }
            "enable_thinking" => {
                result["enable_thinking"] = json!(reasoning_enabled);
            }
            "reasoning_split" => {
                result["reasoning_split"] = json!(reasoning_enabled);
            }
            _ => {}
        }
    }

    // effort_param 在 early return 之前算出：reasoning.effort 形态的「显式关闭」分支要用到。
    let effort_param = config
        .effort_param
        .as_deref()
        .unwrap_or("reasoning_effort")
        .trim()
        .to_ascii_lowercase();

    if !reasoning_enabled {
        // OpenRouter 原生 reasoning.effort 支持显式 "none"（语义：彻底关闭推理）。
        // 上游显式发 effort=none/off/disabled（或 reasoning=null）时 reasoning_enabled 为 false，
        // 直接 return 会丢失关闭意图——OpenRouter 部分模型默认开思考，不带字段无法关闭，
        // 造成行为与成本偏差；故对该形态忠实转发 {"reasoning":{"effort":"none"}}。
        // 顶层 reasoning_effort 平台的枚举不含 none，仍走上方 thinking 关闭路径、不发 effort。
        // 注意：完全不带 reasoning 字段时 reasoning_requested 返回 None 已提前 return，
        // 不会走到这里，故只有上游「显式」表达关闭才透传 none。
        if effort_param == "reasoning.effort" {
            result["reasoning"] = json!({ "effort": "none" });
        }
        return;
    }

    if !supports_effort {
        return;
    }

    let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(mapped) = map_reasoning_effort(effort, config.effort_value_mode.as_deref()) else {
        return;
    };

    match effort_param.as_str() {
        // OpenAI 风格顶层字段（DeepSeek 官方、OpenAI o-series 等）。
        "reasoning_effort" => {
            result["reasoning_effort"] = json!(mapped);
        }
        // OpenRouter 原生归一化对象：reasoning.effort 会被 OpenRouter 翻译成各底层模型
        // （OpenAI/Grok/Gemini/Anthropic）的正确推理参数，覆盖面比顶层 OpenAI 别名更全。
        // 本转换从空对象构造、不残留原始 reasoning 对象，故不会出现 reasoning 与
        // reasoning_effort 并存触发 400 的情况（参见 openclaw#24119）。
        "reasoning.effort" => {
            result["reasoning"] = json!({ "effort": mapped });
        }
        _ => {}
    }
}

fn reasoning_requested(body: &Value) -> Option<bool> {
    if let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) {
        return Some(!matches!(
            effort.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled"
        ));
    }

    body.get("reasoning").map(|value| !value.is_null())
}

pub(crate) fn map_reasoning_effort(effort: &str, mode: Option<&str>) -> Option<&'static str> {
    let effort = effort.trim().to_ascii_lowercase();
    if matches!(effort.as_str(), "none" | "off" | "disabled") {
        return None;
    }

    // ultra 是 Codex 扩展档位：已知枚举的专用模式（deepseek/openrouter/low_high）
    // 钳到自身最高合法档而非丢弃——丢弃会让"选最深思考"静默退化成"不带 effort"；
    // passthrough 面向枚举未知的通用上游，档位由用户/预设的 reasoningLevels 声明
    // 背书，与 max/xhigh 一样原值透传。
    match mode.unwrap_or("passthrough") {
        // DeepSeek 官方档位 low / high / max，其余档位照官方服务端的换算折
        // （minimal→low、medium/xhigh→high、ultra→max）。
        // Adapted from farion1231/cc-switch 2122f7da (MIT)
        "deepseek" => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            "max" | "ultra" => Some("max"),
            _ => Some("high"),
        },
        "low_high" => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            _ => Some("high"),
        },
        // OpenRouter effort 枚举为 xhigh|high|medium|low|minimal（无 max）。max 是
        // Codex / 部分模型的扩展档位，对 OpenRouter 非法，会触发
        // `400 reasoning_effort: Invalid option`（见 openclaw#77350）；钳到最高合法档
        // xhigh，其余合法值透传，未知值丢弃以免被上游拒绝。
        "openrouter" => match effort.as_str() {
            "max" | "xhigh" | "ultra" => Some("xhigh"),
            "high" => Some("high"),
            "medium" => Some("medium"),
            "low" => Some("low"),
            "minimal" => Some("minimal"),
            _ => None,
        },
        _ => match effort.as_str() {
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            "ultra" => Some("ultra"),
            _ => None,
        },
    }
}

fn is_hoistable_system_message(msg: &Value) -> bool {
    msg.get("role").and_then(Value::as_str) == Some("system")
        && msg.get("content").and_then(Value::as_str).is_some()
}

/// MiniMax 严格要求 messages 中只能首条出现 `role=system`，
/// 否则返回 `invalid params, chat content has invalid message role: system (2013)`。
/// 所以 messages 里最多只留首条 system：
/// - 开头连续的 system（instructions 与首批 developer 指令）合并成首条。
/// - 会话中途、后面（只隔 system）紧接 user 的 system——Codex 在新回合开头插的
///   developer 指令（权限、协作模式、模型切换等）——原位改成 user 消息。拼进首条会
///   改动已经发过的前缀，上游前缀缓存从第一条消息断开，整段对话重算。
/// - 其余中途 system（夹在工具调用循环里，如图片缩放提示）仍拼进首条：原位插 user
///   会把一次工具循环拆成两个回合，影响 DeepSeek / Kimi 等的推理连续性。
// Adapted from farion1231/cc-switch abf441fe (MIT)
fn collapse_system_messages_to_head(messages: Vec<Value>) -> Vec<Value> {
    // 每条消息之后第一条非 system 消息是否为 user。
    let mut followed_by_user = vec![false; messages.len()];
    let mut next_is_user = false;
    for (idx, msg) in messages.iter().enumerate().rev() {
        followed_by_user[idx] = next_is_user;
        if !is_hoistable_system_message(msg) {
            next_is_user = msg.get("role").and_then(Value::as_str) == Some("user");
        }
    }

    let mut system_chunks: Vec<String> = Vec::new();
    let mut rest: Vec<Value> = Vec::with_capacity(messages.len());
    let mut seen_non_system = false;

    for (msg, followed_by_user) in messages.into_iter().zip(followed_by_user) {
        if is_hoistable_system_message(&msg) {
            let text = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !text.trim().is_empty() {
                if seen_non_system && followed_by_user {
                    rest.push(json!({"role": "user", "content": text}));
                } else {
                    system_chunks.push(text.to_string());
                }
            }
            continue;
        }
        seen_non_system = true;
        rest.push(msg);
    }

    let mut out: Vec<Value> = Vec::with_capacity(rest.len() + 1);
    if !system_chunks.is_empty() {
        out.push(json!({
            "role": "system",
            "content": system_chunks.join("\n\n")
        }));
    }
    out.extend(rest);
    out
}

fn instruction_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| part.as_str())
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.as_str().unwrap_or_default().to_string(),
    }
}

fn append_responses_input_as_chat_messages(
    input: &Value,
    messages: &mut Vec<Value>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    let mut pending_tool_calls = Vec::new();
    let mut pending_reasoning: Option<String> = None;
    let mut last_assistant_index: Option<usize> = None;
    let mut pending_media: Vec<Value> = Vec::new();
    // Call ids already answered by a `role:"tool"` message. A replayed result
    // for one of them is a duplicate and is dropped: its content already went
    // out once, and a second `tool` message for one call is rejected. A later
    // call that reuses the id reopens it (upstreams without ids, and this
    // bridge, number calls per response: `call_0` recurs every turn).
    let mut answered_tool_call_ids: HashSet<String> = HashSet::new();
    // Unpaired results wait for the end of the current run of results: a user
    // message between two paired results (`tool, user, tool`) is rejected too.
    let mut pending_orphan_outputs: Vec<&Value> = Vec::new();
    // System/developer notices that arrive inside a run of tool results (e.g.
    // Codex's `image_resize_notice` between parallel image outputs) wait for
    // the run to end, so the run stays `tool, tool, tool`.
    let mut deferred_system_messages: Vec<Value> = Vec::new();

    let items: &[Value] = match input {
        Value::String(text) => {
            messages.push(json!({
                "role": "user",
                "content": text
            }));
            &[]
        }
        Value::Array(items) => items.as_slice(),
        Value::Object(_) => std::slice::from_ref(input),
        _ => &[],
    };
    // Multi-agent payloads become text here; undecodable ones refuse the request.
    let items = chat_input_order(items)
        .into_iter()
        .map(codex_item_with_agent_payload_text)
        .collect::<Result<Vec<_>, _>>()?;
    for item in &items {
        let item: &Value = item;
        if empty_responses_user_message(item) {
            continue;
        }
        if is_responses_tool_result_item(item) {
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
            if !call_id.is_empty() && answered_tool_call_ids.contains(call_id) {
                log::debug!("[CodexChat] dropped duplicate tool result call_id={call_id}");
                continue;
            }
            if call_id.is_empty()
                || !tool_result_answers_open_call(messages, &pending_tool_calls, call_id)
            {
                pending_orphan_outputs.push(item);
                continue;
            }
            answered_tool_call_ids.insert(call_id.to_string());
        } else if let Some(system_message) = plain_system_message(item) {
            // Calls before the notice still become their assistant message
            // here, so a later result pairs with it across the notice.
            flush_pending_tool_calls(
                messages,
                &mut pending_tool_calls,
                &mut pending_reasoning,
                &mut last_assistant_index,
            );
            if chat_tool_run_is_open(messages, &pending_media, &pending_orphan_outputs) {
                deferred_system_messages.push(system_message);
                continue;
            }
        } else {
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call" | "tool_search_call")
            ) {
                answered_tool_call_ids.remove(responses_call_item_chat_id(item));
            }
            // Any other item ends the run of tool results. Media moved out of
            // the paired results goes first so their "moved to the following
            // user message" marker stays true, then the held orphans.
            flush_pending_chat_tool_media(messages, &mut pending_media);
            flush_pending_orphan_tool_outputs(messages, &mut pending_orphan_outputs);
            flush_deferred_system_messages(
                messages,
                &mut deferred_system_messages,
                &mut pending_reasoning,
                &mut last_assistant_index,
            );
        }
        append_responses_item_as_chat_message(
            item,
            messages,
            &mut pending_tool_calls,
            &mut pending_reasoning,
            &mut last_assistant_index,
            &mut pending_media,
            tool_context,
        )?;
    }

    flush_pending_chat_tool_media(messages, &mut pending_media);
    flush_pending_orphan_tool_outputs(messages, &mut pending_orphan_outputs);
    flush_deferred_system_messages(
        messages,
        &mut deferred_system_messages,
        &mut pending_reasoning,
        &mut last_assistant_index,
    );
    flush_pending_tool_calls(
        messages,
        &mut pending_tool_calls,
        &mut pending_reasoning,
        &mut last_assistant_index,
    );
    // 整个 input 处理完毕后仍剩余的 pending reasoning 属于「真正的尾部」思考
    // （其后已没有任何可前向附挂的 message / function_call），回溯附挂到最后一条
    // assistant；目标已有 reasoning_content 时追加，以保留同一 turn 的 embedded
    // reasoning 与 trailing reasoning。
    attach_pending_reasoning_to_previous_assistant(
        messages,
        last_assistant_index,
        &mut pending_reasoning,
    );
    answer_unanswered_tool_calls(messages);
    backfill_tool_call_reasoning_placeholders(messages);
    Ok(())
}

/// Adapted from CC Switch f7002d1e2853 (MIT). Skip before pairing tools:
/// an empty user must not break a run of results for parallel calls.
fn empty_responses_user_message(item: &Value) -> bool {
    let item_type = item.get("type").and_then(Value::as_str);
    let explicit_role = item.get("role").and_then(Value::as_str);
    let role = explicit_role
        .map(responses_role_to_chat_role)
        .unwrap_or("user");
    if role != "user" {
        return false;
    }
    let content = match item_type {
        Some("input_text" | "input_image" | "input_file" | "input_audio") => {
            responses_content_to_chat_content(role, &Value::Array(vec![item.clone()]))
        }
        None | Some("message") => match item.get("content") {
            Some(content) => responses_content_to_chat_content(role, content),
            None => return explicit_role.is_some(),
        },
        _ => return false,
    };
    content.is_null()
        || content.as_str() == Some("")
        || content.as_array().is_some_and(Vec::is_empty)
}

/// The Chat system message for a text-only `system`/`developer` message item,
/// or `None` for anything else (calls, results, carriers, media content).
///
/// Adapted from farion1231/cc-switch 8d8dc456
fn plain_system_message(item: &Value) -> Option<Value> {
    let item_type = item.get("type").and_then(Value::as_str);
    let role = item.get("role").and_then(Value::as_str)?;
    if responses_role_to_chat_role(role) != "system" {
        return None;
    }
    let content = match item_type {
        None | Some("message") => responses_content_to_chat_content("system", item.get("content")?),
        Some("input_text") => {
            responses_content_to_chat_content("system", &Value::Array(vec![item.clone()]))
        }
        _ => return None,
    };
    content
        .is_string()
        .then(|| json!({"role": "system", "content": content}))
}

/// Whether a message pushed now would interrupt a run of tool results: the
/// last message is an assistant tool-call message or a tool result, or moved
/// media / unpaired results are still held for the end of the run.
///
/// A strict Chat upstream (DeepSeek) rejects `tool, system, tool`, and the
/// second result would otherwise no longer pair with its call.
fn chat_tool_run_is_open(
    messages: &[Value],
    pending_media: &[Value],
    pending_orphan_outputs: &[&Value],
) -> bool {
    if !pending_media.is_empty() || !pending_orphan_outputs.is_empty() {
        return true;
    }
    messages.last().is_some_and(
        |message| match message.get("role").and_then(Value::as_str) {
            Some("tool") => true,
            Some("assistant") => message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty()),
            _ => false,
        },
    )
}

/// Emit the system notices held back during a run of tool results, with the
/// same turn-boundary effects a system message has when placed directly.
fn flush_deferred_system_messages(
    messages: &mut Vec<Value>,
    deferred: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if deferred.is_empty() {
        return;
    }
    attach_pending_reasoning_to_previous_assistant(
        messages,
        *last_assistant_index,
        pending_reasoning,
    );
    messages.append(deferred);
    *last_assistant_index = None;
}

/// Content of the `tool` message added for a call whose result never came, or
/// came too late to be placed (it then follows as a marked user message).
const MISSING_TOOL_RESULT_PLACEHOLDER: &str = "[no tool result was recorded for this call]";

/// Give every assistant tool call a `tool` reply in the run directly after it.
///
/// Chat requires one reply per `tool_calls` id before the next non-tool
/// message, and strict upstreams reject the whole request otherwise. Replies
/// can be missing when a result was replayed out of turn (it became an orphan
/// user message) or was never recorded; a placeholder is appended to the end
/// of that call's run of tool messages.
fn answer_unanswered_tool_calls(messages: &mut Vec<Value>) {
    let mut index = 0;
    while index < messages.len() {
        let call_ids: Vec<String> =
            if messages[index].get("role").and_then(Value::as_str) == Some("assistant") {
                messages[index]
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .filter_map(|call| call.get("id").and_then(Value::as_str))
                            .filter(|id| !id.is_empty())
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
        index += 1;
        if call_ids.is_empty() {
            continue;
        }
        let mut answered: HashSet<String> = HashSet::new();
        while index < messages.len()
            && messages[index].get("role").and_then(Value::as_str) == Some("tool")
        {
            if let Some(id) = messages[index].get("tool_call_id").and_then(Value::as_str) {
                answered.insert(id.to_string());
            }
            index += 1;
        }
        for id in call_ids {
            if answered.insert(id.clone()) {
                messages.insert(
                    index,
                    json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": MISSING_TOOL_RESULT_PLACEHOLDER
                    }),
                );
                index += 1;
            }
        }
    }
}

fn append_responses_item_as_chat_message(
    item: &Value,
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
    pending_media: &mut Vec<Value>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    // Pending tool-result media and unpaired results are flushed by the caller
    // at the end of each run of tool results.
    let item_type = item.get("type").and_then(|v| v.as_str());
    match item_type {
        Some("function_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            let mut tool_call = responses_function_call_to_chat_tool_call(item, tool_context);
            copy_tool_call_extra_content(&mut tool_call, item);
            pending_tool_calls.push(tool_call);
        }
        Some("custom_tool_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            let mut tool_call = responses_custom_tool_call_to_chat_tool_call(item, tool_context);
            copy_tool_call_extra_content(&mut tool_call, item);
            pending_tool_calls.push(tool_call);
        }
        Some("tool_search_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            let mut tool_call = responses_tool_search_call_to_chat_tool_call(item);
            copy_tool_call_extra_content(&mut tool_call, item);
            pending_tool_calls.push(tool_call);
        }
        // Only results paired with a converted call reach here; the caller
        // diverts the rest to `push_orphan_tool_output_message`.
        Some("function_call_output" | "custom_tool_call_output" | "tool_search_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            push_chat_tool_message(
                messages,
                pending_media,
                call_id,
                chat_tool_output_content(item),
            );
        }
        Some("reasoning") => {
            // reasoning 一律先进入 pending_reasoning，前向附挂到其后的
            // message / function_call（后者经 flush_pending_tool_calls 消费）。
            // 此前这里在 pending_tool_calls 为空时直接回溯附挂到上一条 assistant，
            // 会把新一轮的思考错拼进旧消息，导致紧跟的纯文本 assistant 丢失
            // reasoning_content，思考型模型（kimi 等）多轮对话因此中途"断片"。
            // 真正的尾部剩余由 input 结束时的收尾逻辑、或回合边界消息（user 等）
            // 到达时回溯附挂，见 attach_pending_reasoning_to_previous_assistant。
            append_pending_reasoning(pending_reasoning, responses_reasoning_item_text(item));
        }
        // An `additional_tools` carrier declares tools for this request; its
        // nested tools are lifted via `build_codex_tool_context_from_request`
        // and the carrier itself is not a message. It carries a `role` but no
        // `content`, so letting it fall through the generic message arm used
        // to fabricate a `content: null` system message that strict chat
        // gateways reject with `messages[N]: missing field "content"`.
        Some("additional_tools") => {}
        Some("input_text" | "input_image" | "input_file" | "input_audio") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .map(responses_role_to_chat_role)
                .unwrap_or("user");
            let message = json!({
                "role": role,
                "content": responses_content_to_chat_content(role, &Value::Array(vec![item.clone()]))
            });
            if role == "assistant" {
                let mut message = message;
                attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
                return Ok(());
            } else {
                // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接
                // 丢弃，优先回溯附挂到上一条 assistant；其已有 reasoning_content 时
                // 追加尾部 reasoning。reasoning 不允许跨 user 回合泄漏到之后的
                // assistant 消息；无上一条 assistant 可附挂时自然丢弃（等同原行为）。
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    *last_assistant_index,
                    pending_reasoning,
                );
            }
            update_last_assistant_index(messages, &message, last_assistant_index);
            messages.push(message);
        }
        Some("message") | None => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            if item.get("role").is_some() || item.get("content").is_some() {
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                );
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            }
        }
        _ => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            if item.get("role").is_some() || item.get("content").is_some() {
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                );
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            }
        }
    }

    Ok(())
}

const TOOL_RESULT_MEDIA_MOVED_MARKER: &str =
    "[tool result media moved to the following user message]";

/// Push a Chat `role:"tool"` message for one tool result.
///
/// Chat tool messages are text-only on the OpenAI contract and on most
/// compatible gateways, which reject image/file/audio parts there. Keep the
/// text in the tool message and queue the media parts for a synthetic user
/// message emitted right after the run of tool results, so every result still
/// directly follows its assistant tool call.
///
/// Adapted from farion1231/cc-switch src-tauri/src/proxy/tool_media.rs (MIT).
fn push_chat_tool_message(
    messages: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    call_id: &str,
    output: Value,
) {
    let content = match output {
        Value::Array(parts) if parts.iter().any(is_chat_media_part) => {
            let mut texts = Vec::new();
            let mut media = Vec::new();
            for part in parts {
                if is_chat_media_part(&part) {
                    media.push(part);
                } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text.to_string());
                }
            }
            texts.push(TOOL_RESULT_MEDIA_MOVED_MARKER.to_string());
            pending_media.push(json!({
                "type": "text",
                "text": format!("[media output of tool call {call_id}]")
            }));
            pending_media.extend(media);
            Value::String(texts.join("\n"))
        }
        other => other,
    };
    messages.push(json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": content
    }));
}

fn is_chat_media_part(part: &Value) -> bool {
    matches!(
        part.get("type").and_then(Value::as_str),
        Some("image_url" | "file" | "input_audio")
    )
}

fn flush_pending_chat_tool_media(messages: &mut Vec<Value>, pending_media: &mut Vec<Value>) {
    if pending_media.is_empty() {
        return;
    }
    messages.push(json!({
        "role": "user",
        "content": std::mem::take(pending_media)
    }));
}

fn is_responses_tool_result_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("function_call_output" | "custom_tool_call_output" | "tool_search_output")
    )
}

/// A user update can arrive mid-call. Strict Chat servers require the entire
/// tool batch immediately after its assistant message. Pair from the end so
/// a reused call_id never attaches a later result to an older unanswered call.
/// Adapted from farion1231/cc-switch 26ade86e84 (MIT).
fn chat_input_order(items: &[Value]) -> Vec<&Value> {
    let mut later = HashSet::new();
    let mut paired = vec![None; items.len()];
    for (item, pair) in items.iter().zip(&mut paired).rev() {
        if is_responses_tool_result_item(item) {
            if let Some(id) = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                later.insert(id);
            }
        } else if matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call" | "custom_tool_call" | "tool_search_call")
        ) {
            let id = responses_call_item_chat_id(item);
            if later.remove(id) {
                *pair = Some(id);
            }
        } else if super::codex_compaction::is_compaction_item(item)
            || item.get("role").and_then(Value::as_str) == Some("assistant")
        {
            // A late result past an assistant reply cannot be paired with the
            // earlier turn. Keep the user's update before that reply.
            later.clear();
        }
    }

    let mut ordered = Vec::with_capacity(items.len());
    let mut pending = HashSet::new();
    let mut deferred = Vec::new();
    for (item, pair) in items.iter().zip(paired) {
        if is_responses_tool_result_item(item) {
            if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                pending.remove(id);
            }
        } else if pending.is_empty() {
            ordered.append(&mut deferred);
        } else {
            let is_message = match item.get("type").and_then(Value::as_str) {
                Some("message") | None => {
                    item.get("role").is_some() || item.get("content").is_some()
                }
                Some("input_text" | "input_image" | "input_file" | "input_audio") => true,
                _ => false,
            };
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            if (is_message && responses_role_to_chat_role(role) == "user")
                || (!deferred.is_empty() && plain_system_message(item).is_some())
            {
                deferred.push(item);
                continue;
            }
        }
        pending.extend(pair);
        ordered.push(item);
    }
    ordered.append(&mut deferred);
    ordered
}

/// Whether a tool result for `call_id` can go out as `role:"tool"` right now.
///
/// Chat accepts a tool message only inside the run of tool messages directly
/// after the assistant message whose `tool_calls` carries that id. Calls that
/// are still pending become that assistant message when the result flushes
/// them; otherwise the last emitted messages must be that assistant message
/// followed only by tool messages, none of which answered the id yet. A
/// result that arrives after anything else (a user message, a later call
/// turn) can no longer be placed validly and is treated as an orphan.
fn tool_result_answers_open_call(
    messages: &[Value],
    pending_tool_calls: &[Value],
    call_id: &str,
) -> bool {
    let call_ids_of = |calls: &[Value]| -> bool {
        calls
            .iter()
            .any(|call| call.get("id").and_then(Value::as_str) == Some(call_id))
    };
    if !pending_tool_calls.is_empty() {
        return call_ids_of(pending_tool_calls);
    }
    for message in messages.iter().rev() {
        match message.get("role").and_then(Value::as_str) {
            Some("tool") => {
                if message.get("tool_call_id").and_then(Value::as_str) == Some(call_id) {
                    return false;
                }
            }
            Some("assistant") => {
                return message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| call_ids_of(calls));
            }
            _ => return false,
        }
    }
    false
}

/// Chat tool-call id of a Responses call item (`call_id`, else `id`); tool
/// results pair with their call through it.
fn responses_call_item_chat_id(item: &Value) -> &str {
    item.get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// Chat content for the `output` of a Responses tool result.
///
/// Output may carry content parts (a browser or computer-use tool returning a
/// screenshot as an `input_image`); `structured_tool_output` turns them into
/// real Chat parts. Stringifying the whole value instead put the base64 data
/// into one text blob: a 2MB screenshot became ~2.7MB of text, about two
/// million tokens. A missing output is empty for `function_call_output`; the
/// custom/search results keep their whole-item fallback.
fn chat_tool_output_content(item: &Value) -> Value {
    match item.get("output") {
        Some(Value::String(s)) => Value::String(canonicalize_json_string_if_parseable(s)),
        Some(value) => structured_tool_output(value)
            .unwrap_or_else(|| Value::String(canonical_json_string(value))),
        None if item.get("type").and_then(Value::as_str) == Some("function_call_output") => {
            Value::String(String::new())
        }
        None => Value::String(canonical_json_string(item)),
    }
}

/// Emit the held unpaired tool results. Pending reasoning and
/// `last_assistant_index` are left alone on purpose: the synthetic user
/// message is not a real turn, so reasoning still attaches where it would
/// without it.
fn flush_pending_orphan_tool_outputs(messages: &mut Vec<Value>, pending: &mut Vec<&Value>) {
    for item in pending.drain(..) {
        push_orphan_tool_output_message(messages, item);
    }
}

/// Send a tool result that has no matching tool call as a marked user message.
///
/// Typical sources: an empty or unknown call_id, an extra parallel result, the
/// Codex desktop app's delegation receipt (`call_id: null`). Chat requires each
/// `role:"tool"` message to answer a preceding assistant tool call, strict
/// upstreams reject the whole request otherwise, and Codex replays the item
/// every turn, so the thread never recovered. The text is kept (and no empty
/// `tool_call_id` is ever sent); media stays as real parts.
///
/// Adapted from farion1231/cc-switch 9055dd37 (MIT).
fn push_orphan_tool_output_message(messages: &mut Vec<Value>, item: &Value) {
    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
    let marker = if call_id.is_empty() {
        ORPHAN_TOOL_OUTPUT_MARKER.to_string()
    } else {
        format!("{ORPHAN_TOOL_OUTPUT_MARKER} (call_id: {call_id})")
    };
    let mut texts = vec![marker];
    let mut media = Vec::new();
    match chat_tool_output_content(item) {
        Value::Array(parts) => {
            for part in parts {
                if is_chat_media_part(&part) {
                    media.push(part);
                } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text.to_string());
                } else {
                    texts.push(canonical_json_string(&part));
                }
            }
        }
        Value::String(text) if !text.is_empty() => texts.push(text),
        Value::String(_) => {}
        other => texts.push(canonical_json_string(&other)),
    }
    let text = texts.join("\n");
    let content = if media.is_empty() {
        Value::String(text)
    } else {
        let mut parts = vec![json!({"type": "text", "text": text})];
        parts.extend(media);
        Value::Array(parts)
    };
    messages.push(json!({
        "role": "user",
        "content": content
    }));
}

fn flush_pending_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    if merge_pending_tool_calls_into_adjacent_assistant(
        messages,
        pending_tool_calls,
        pending_reasoning,
    ) {
        *last_assistant_index = Some(messages.len() - 1);
        return;
    }

    let mut message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    *last_assistant_index = Some(messages.len());
    messages.push(message);
}

fn merge_pending_tool_calls_into_adjacent_assistant(
    messages: &mut [Value],
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
) -> bool {
    let Some(message) = messages.last_mut() else {
        return false;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if has_tool_calls {
        return false;
    }

    let Some(obj) = message.as_object_mut() else {
        return false;
    };
    obj.insert(
        "tool_calls".to_string(),
        Value::Array(std::mem::take(pending_tool_calls)),
    );
    attach_pending_reasoning_to_assistant_unique(message, pending_reasoning);
    true
}

fn attach_pending_reasoning_to_assistant_unique(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    let existing_text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let existing_segments: Vec<&str> = existing_text
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    let missing_segments: Vec<&str> = reasoning
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && !existing_segments.contains(segment))
        .collect();
    if missing_segments.is_empty() {
        return;
    }

    let merged = if existing_segments.is_empty() {
        missing_segments.join("\n\n")
    } else {
        let existing = existing_segments.join("\n\n");
        let missing = missing_segments.join("\n\n");
        format!("{existing}\n\n{missing}")
    };
    if let Some(obj) = message.as_object_mut() {
        obj.insert("reasoning_content".to_string(), Value::String(merged));
    }
}

fn responses_message_item_to_chat_message(
    item: &Value,
    pending_reasoning: &mut Option<String>,
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
) -> Value {
    let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let chat_role = responses_role_to_chat_role(role);
    let content = item
        .get("content")
        .map(|value| responses_content_to_chat_content(chat_role, value))
        .unwrap_or(Value::Null);

    let mut message = json!({
        "role": chat_role,
        "content": content
    });

    if chat_role == "assistant" {
        append_pending_reasoning(pending_reasoning, responses_message_reasoning_text(item));
        attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    } else {
        // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接丢弃，
        // 回溯附挂到上一条 assistant；其已有 reasoning_content 时追加尾部
        // reasoning，同时防止 reasoning 跨 user 回合泄漏到之后的 assistant 消息。
        attach_pending_reasoning_to_previous_assistant(
            messages,
            last_assistant_index,
            pending_reasoning,
        );
    }

    message
}

fn responses_role_to_chat_role(role: &str) -> &'static str {
    match role {
        "system" | "developer" => "system",
        "assistant" => "assistant",
        "tool" => "tool",
        "user" | "latest_reminder" => "user",
        _ => "user",
    }
}

fn update_last_assistant_index(
    messages: &[Value],
    message: &Value,
    last_assistant_index: &mut Option<usize>,
) {
    match message.get("role").and_then(|v| v.as_str()) {
        Some("assistant") => {
            *last_assistant_index = Some(messages.len());
        }
        Some("tool") => {}
        _ => {
            *last_assistant_index = None;
        }
    }
}

fn append_pending_reasoning(pending_reasoning: &mut Option<String>, reasoning: Option<String>) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn append_unique_pending_reasoning(
    pending_reasoning: &mut Option<String>,
    reasoning: Option<String>,
) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if existing.contains(reasoning) => {}
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn attach_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    if reasoning.trim().is_empty() {
        return;
    }

    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, &reasoning);
    }
}

/// 在所有 input 处理完毕后，对仍缺 `reasoning_content` 的 assistant tool-call 消息补占位。
/// 必须作为管线末端的最终兜底执行：真实 reasoning 可能以尾随 `reasoning` item 的形式经
/// `attach_pending_reasoning_to_previous_assistant` 回填，过早注入占位会被
/// `append_reasoning_content` 追加而污染真实思考。
fn backfill_tool_call_reasoning_placeholders(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        let is_assistant_tool_call = message.get("role").and_then(|value| value.as_str())
            == Some("assistant")
            && message
                .get("tool_calls")
                .and_then(|value| value.as_array())
                .is_some_and(|calls| !calls.is_empty());
        if is_assistant_tool_call {
            ensure_tool_call_reasoning_content(message);
        }
    }
}

/// kimi/Moonshot、DeepSeek 等 thinking 模型要求每条带 `tool_calls` 的 assistant
/// 消息都必须携带非空 `reasoning_content`。跨轮历史恢复 miss（如代理重启丢失内存缓存、
/// call_id 歧义无法恢复、上游某轮未产出思考）时，这里补一个占位，避免上游返回
/// `reasoning_content is missing in assistant tool call message`。
/// 与 `transform::anthropic_to_openai_with_reasoning_content` 的占位行为保持对称。
fn ensure_tool_call_reasoning_content(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let has_reasoning = obj
        .get("reasoning_content")
        .and_then(|value| value.as_str())
        .is_some_and(|text| !text.trim().is_empty());
    if !has_reasoning {
        obj.insert(
            "reasoning_content".to_string(),
            Value::String("tool call".to_string()),
        );
    }
}

/// 将仍未消费的 pending reasoning 回溯附挂到上一条 assistant 消息。
///
/// 只允许两种「真正的尾部」场景调用：
/// 1. 整个 input 处理完毕后 pending_reasoning 仍有剩余——其后已没有任何可
///    前向附挂的 message / function_call；
/// 2. user 等回合边界消息到达时 pending_reasoning 非空——reasoning 不允许
///    跨 user 回合泄漏到之后的 assistant 消息，也不能直接丢弃可归属的思考。
///
/// 这里已经处于尾部/边界收尾点，不是普通 reasoning 的前向归属路径；
/// 若目标已有 reasoning_content，追加尾部 reasoning 以保留同一 assistant turn
/// 中同时出现的 embedded reasoning 与尾随 reasoning。无论是否附挂成功，
/// pending 都会被消费（拿走），绝不留到下一条 assistant。
fn attach_pending_reasoning_to_previous_assistant(
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }
    let Some(message) = last_assistant_index.and_then(|index| messages.get_mut(index)) else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return;
    }
    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, reasoning);
    }
}

fn responses_message_reasoning_text(item: &Value) -> Option<String> {
    responses_item_reasoning_text(item)
}

fn responses_item_reasoning_text(item: &Value) -> Option<String> {
    extract_reasoning_field_text(item)
}

fn responses_reasoning_item_text(item: &Value) -> Option<String> {
    extract_reasoning_summary_text(item)
}

/// Whether `parts` is genuinely a Responses "content parts" array (as
/// opposed to some other array shape a tool might legitimately return,
/// e.g. a plain JSON array of filenames like `["main.rs", "lib.rs"]`) that
/// specifically needs the special multi-modal handling
/// `responses_content_to_chat_content` provides.
///
/// Only true when at least one element is a binary/rich part
/// (`input_image`/`input_file`/`input_audio`) — the cases that function
/// converts into a real Chat content block instead of text.
/// `responses_content_to_chat_content`'s catch-all silently drops any array
/// element that isn't one of its known types, so routing a plain data array
/// through it would lose the data instead of preserving it as JSON text.
/// Callers should fall back to whole-value JSON stringification (as before
/// this distinction existed) for every other array shape, matching what
/// they did before tool-output image handling was added.
fn structured_tool_output(output: &Value) -> Option<Value> {
    match output {
        Value::Array(parts) => {
            let converted: Vec<_> = parts.iter().map(structured_tool_output).collect();
            if !converted.iter().any(Option::is_some) {
                return None;
            }
            let mut result = Vec::new();
            for (part, converted) in parts.iter().zip(converted) {
                if let Some(Value::Array(parts)) = converted {
                    result.extend(parts);
                } else {
                    let text = part
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| canonical_json_string(part));
                    result.push(json!({"type":"text","text":text}));
                }
            }
            Some(Value::Array(result))
        }
        Value::Object(object) => {
            if output.get("type").and_then(Value::as_str) == Some("image_url") {
                let mut part = output.clone();
                if let Some(image_url) = part.get_mut("image_url") {
                    *image_url = chat_image_url_detail_downgraded(image_url.take());
                }
                return Some(json!([part]));
            }
            if output.get("type").and_then(Value::as_str) == Some("image") {
                if let Some(source) = output.get("source") {
                    let image_url = match source.get("type").and_then(Value::as_str) {
                        Some("base64") => source.get("data").and_then(Value::as_str).map(|data| {
                            let media_type = source
                                .get("media_type")
                                .and_then(Value::as_str)
                                .unwrap_or("image/png");
                            format!("data:{media_type};base64,{data}")
                        }),
                        Some("url") => source
                            .get("url")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        _ => None,
                    };
                    if let Some(image_url) = image_url {
                        return Some(json!([{"type":"image_url","image_url":{"url":image_url}}]));
                    }
                }
            }
            if responses_output_array_has_binary_content_part(std::slice::from_ref(output)) {
                return Some(responses_content_to_chat_content("tool", &json!([output])));
            }
            let mut metadata = object.clone();
            let mut parts = Vec::new();
            for key in ["content", "output"] {
                if let Some(Value::Array(converted)) =
                    object.get(key).and_then(structured_tool_output)
                {
                    parts.extend(converted);
                    metadata.remove(key);
                }
            }
            if parts.is_empty() {
                return None;
            }
            if !metadata.is_empty() {
                parts.insert(
                    0,
                    json!({"type":"text","text":canonical_json_string(&Value::Object(metadata))}),
                );
            }
            Some(Value::Array(parts))
        }
        _ => None,
    }
}

/// OpenAI-compatible Chat gateways accept only `auto` / `low` / `high` for
/// `image_url.detail`. Codex emits the Responses-only `original` for models
/// whose catalog advertises `supports_image_detail_original`, and strict
/// gateways reject the whole request with 400; since Codex replays the full
/// history, one such image would fail every later turn. Downgrade it to `auto`.
///
/// Adapted from farion1231/cc-switch 83a24dfbb (MIT).
fn chat_image_url_detail_downgraded(mut image_url: Value) -> Value {
    if let Some(object) = image_url.as_object_mut() {
        if object.get("detail").and_then(Value::as_str) == Some("original") {
            object.insert("detail".to_string(), json!("auto"));
        }
    }
    image_url
}

fn responses_output_array_has_binary_content_part(parts: &[Value]) -> bool {
    parts.iter().any(|part| {
        matches!(
            part.get("type").and_then(Value::as_str),
            Some("input_image" | "input_file" | "input_audio")
        )
    })
}

fn responses_content_to_chat_content(_role: &str, content: &Value) -> Value {
    if content.is_null() || content.is_string() {
        return content.clone();
    }

    let Some(parts) = content.as_array() else {
        return content.clone();
    };

    let mut chat_parts: Vec<Value> = Vec::new();
    let mut has_non_text_part = false;

    for part in parts {
        let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match part_type {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "refusal" => {
                if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "input_image" => {
                if let Some(image_url) = part.get("image_url") {
                    let image_url = if image_url.is_object() {
                        chat_image_url_detail_downgraded(image_url.clone())
                    } else {
                        json!({ "url": image_url.as_str().unwrap_or_default() })
                    };
                    chat_parts.push(json!({
                        "type": "image_url",
                        "image_url": image_url
                    }));
                    has_non_text_part = true;
                }
            }
            "input_file" => {
                if let Some(file) = responses_input_file_to_chat_file(part) {
                    chat_parts.push(json!({
                        "type": "file",
                        "file": file
                    }));
                    has_non_text_part = true;
                }
            }
            "input_audio" => {
                if let Some(input_audio) = part.get("input_audio") {
                    chat_parts.push(json!({
                        "type": "input_audio",
                        "input_audio": input_audio.clone()
                    }));
                    has_non_text_part = true;
                }
            }
            _ => {}
        }
    }

    if !has_non_text_part {
        return Value::String(
            chat_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    Value::Array(chat_parts)
}

fn responses_input_file_to_chat_file(part: &Value) -> Option<Value> {
    let mut file = serde_json::Map::new();
    let has_supported_file_ref = part.get("file_id").is_some() || part.get("file_data").is_some();
    if !has_supported_file_ref {
        return None;
    }

    for key in ["file_id", "file_data", "filename"] {
        if let Some(value) = part.get(key) {
            file.insert(key.to_string(), value.clone());
        }
    }
    Some(Value::Object(file))
}

/// Collect tools declared inline in the request `input` instead of top-level
/// `tools`: `tool_search_output` items (dynamically loaded tool groups) and
/// `additional_tools` carriers (Codex 0.154+ ships extra tools, e.g. the
/// `functions`/`collaboration` exec sandbox and plugins, in this Responses
/// private-extension carrier). The xAI Responses passthrough already promotes
/// the same carriers; the Chat and Anthropic converters go through this
/// registry so they keep the carried tools too.
///
/// Adapted from farion1231/cc-switch a35e5000b (MIT).
fn collect_input_declared_tools(
    value: &Value,
    seen_identities: &mut HashSet<(Option<String>, String)>,
    out: &mut Vec<PendingCodexTool>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_input_declared_tools(item, seen_identities, out);
            }
        }
        Value::Object(obj) => {
            if matches!(
                obj.get("type").and_then(|v| v.as_str()),
                Some("tool_search_output" | "additional_tools")
            ) {
                if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
                    for tool in tools {
                        collect_response_tool(tool, seen_identities, out);
                    }
                }
            }
            for value in obj.values() {
                collect_input_declared_tools(value, seen_identities, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    let full_name = format!("{namespace}__{name}");
    if full_name.len() <= CHAT_TOOL_NAME_MAX_LEN {
        return full_name;
    }

    let hash = short_sha256_hex(full_name.as_bytes());
    let suffix = format!("__{hash}");
    let prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let mut prefix = String::new();
    for ch in full_name.chars() {
        if prefix.len() + ch.len_utf8() > prefix_len {
            break;
        }
        prefix.push(ch);
    }
    format!("{prefix}{suffix}")
}

fn responses_tool_name(tool: &Value) -> Option<String> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn responses_custom_tool_description(tool: &Value) -> String {
    let mut description = String::new();
    description.push_str(CUSTOM_TOOL_PRESERVED_METADATA_HEADING);
    description.push_str("\n```json\n");
    description.push_str(&serialize_tool_definition_for_description(tool));
    description.push_str("\n```");
    description
}

fn serialize_tool_definition_for_description(tool: &Value) -> String {
    // Keep the embedded definition compact to reduce tool-description token
    // overhead for chat-only upstreams, while remaining stable across map
    // storage order.
    canonical_json_string(tool)
}

/// Normalize a function's `parameters` JSON Schema so `type` is always `"object"`.
///
/// Some Responses tools carry `parameters: null` or `parameters: {"type": null}`,
/// but OpenAI Chat Completions strictly requires `{"type": "object", "properties": {...}}`.
fn normalize_function_parameters(params: Option<&Value>) -> Value {
    let mut params = match params {
        Some(Value::Object(obj)) => Value::Object(obj.clone()),
        _ => json!({"type": "object", "properties": {}}),
    };
    strip_nested_null_schema_types(&mut params);
    if let Some(obj) = params.as_object_mut() {
        match obj.get("type").and_then(|v| v.as_str()) {
            Some("object") => {}
            _ => {
                obj.insert("type".to_string(), json!("object"));
            }
        }
    }
    params
}

/// Remove `"type": null` from every schema node of a tool's parameters.
///
/// Some Codex App MCP tools ship schemas with `type: null` on nested nodes;
/// strict providers (DeepSeek and others) reject the whole request ("got
/// 'type: null'"), and since Codex resends the tool list every turn the
/// session never recovers. A null type means "unspecified", so dropping the key
/// keeps the schema's meaning. Only schema positions are walked (a property
/// that happens to be named `type` is left alone), and combinators such as
/// `oneOf`/`anyOf` are traversed but never reshaped. Used by the Chat and
/// Anthropic bridges only; native Responses passthrough is untouched.
fn strip_nested_null_schema_types(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    // Codex multi-agent v2 stamps a Responses-only `"encrypted": true` marker on
    // some parameters (spawn_agent / send_message `message`). It is not a JSON
    // Schema keyword; Gemini behind a Chat gateway rejects the whole request
    // with `Unknown name "encrypted"` (#9168). Only schema nodes reach here, so
    // a parameter that is itself named `encrypted` (a key of `properties`) and
    // literal data under `default` / `examples` / `enum` stay untouched.
    // Adapted from farion1231/cc-switch 1963028e (MIT)
    object.remove("encrypted");
    if object.get("type").is_some_and(Value::is_null) {
        object.remove("type");
    }
    // Codex 0.150+ MCP resource tools can emit `required: null`, and strict
    // OpenAI-compatible gateways require `required` to be an array whenever
    // `additionalProperties: false` is set.
    let invalid_required = object
        .get("required")
        .is_some_and(|required| !required.is_array());
    let strict_object_without_required = object.get("required").is_none()
        && object.get("additionalProperties") == Some(&Value::Bool(false));
    if invalid_required || strict_object_without_required {
        object.insert("required".to_string(), json!([]));
    }
    for (key, value) in object.iter_mut() {
        match key.as_str() {
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
            | "dependencies" => {
                if let Some(children) = value.as_object_mut() {
                    children
                        .values_mut()
                        .for_each(strip_nested_null_schema_types);
                }
            }
            "items" | "prefixItems" | "anyOf" | "oneOf" | "allOf" => match value {
                Value::Array(children) => {
                    children.iter_mut().for_each(strip_nested_null_schema_types)
                }
                other => strip_nested_null_schema_types(other),
            },
            "additionalProperties"
            | "additionalItems"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "propertyNames"
            | "contains"
            | "contentSchema"
            | "not"
            | "if"
            | "then"
            | "else" => strip_nested_null_schema_types(value),
            _ => {}
        }
    }
}

fn responses_function_tool_to_chat_tool(tool: &Value, chat_name: &str) -> Option<Value> {
    if tool.get("type").and_then(|v| v.as_str()) != Some("function") {
        return None;
    }

    if let Some(function) = tool.get("function") {
        let mut chat_tool = json!({
            "type": "function",
            "function": function.clone()
        });
        if let Some(obj) = chat_tool
            .get_mut("function")
            .and_then(|value| value.as_object_mut())
        {
            // Ensure parameters.type is "object" for strict OpenAI-compatible providers
            let parameters = normalize_function_parameters(obj.get("parameters"));
            obj.insert("parameters".to_string(), parameters);

            obj.insert("name".to_string(), json!(chat_name));
            if let Some(strict) = tool.get("strict").cloned() {
                obj.entry("strict".to_string()).or_insert(strict);
            }
        }
        return Some(chat_tool);
    }

    let mut function = json!({
        "name": chat_name,

        "parameters": normalize_function_parameters(tool.get("parameters"))
    });
    if let Some(description) = tool
        .get("description")
        .filter(|description| !description.is_null())
    {
        function["description"] = description.clone();
    }
    if let Some(strict) = tool.get("strict") {
        function["strict"] = strict.clone();
    }

    Some(json!({
        "type": "function",
        "function": function
    }))
}

fn responses_function_call_to_chat_tool_call(
    item: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = responses_call_item_chat_id(item);
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let namespace = item.get("namespace").and_then(|v| v.as_str());
    let chat_name = tool_context.chat_name_for_response_function(name, namespace);
    let arguments = chat_request_tool_arguments(item.get("arguments"));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": chat_name,
            "arguments": arguments
        }
    })
}

/// Arguments of a replayed history `function_call` for a Chat upstream.
///
/// History can legitimately hold arguments that are not a JSON object: a call
/// cut off by the token budget, or a model that emitted a bare value. Strict
/// Chat gateways parse `arguments` and reject the whole request, and Codex
/// replays the same history every turn, so the session would never recover.
/// Wrap it the same way the Anthropic bridge does (`__raw_arguments`), keeping
/// the call/output pair intact; an empty value stays `{}`.
fn chat_request_tool_arguments(value: Option<&Value>) -> String {
    let parsed = match value {
        None | Some(Value::Null) => return "{}".to_string(),
        Some(Value::String(text)) if text.trim().is_empty() => return "{}".to_string(),
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(text.trim()).map_err(|_| text.clone())
        }
        Some(other) => Ok(other.clone()),
    };
    let object = match parsed {
        Ok(value @ Value::Object(_)) => value,
        Ok(other) => json!({ RAW_TOOL_ARGUMENTS_FIELD: other }),
        Err(raw) => json!({ RAW_TOOL_ARGUMENTS_FIELD: raw }),
    };
    canonical_json_string(&object)
}

fn responses_custom_tool_call_to_chat_tool_call(
    item: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = responses_call_item_chat_id(item);
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let namespace = item.get("namespace").and_then(Value::as_str);
    let chat_name = tool_context.chat_name_for_response_function(name, namespace);
    let input = item.get("input").cloned().unwrap_or_else(|| json!(""));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": chat_name,
            "arguments": canonical_json_string(&json!({ CUSTOM_TOOL_INPUT_FIELD: input }))
        }
    })
}

fn responses_tool_search_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = responses_call_item_chat_id(item);
    let arguments = item
        .get("arguments")
        .map(canonical_json_string)
        .unwrap_or_else(|| "{}".to_string());

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": TOOL_SEARCH_PROXY_NAME,
            "arguments": arguments
        }
    })
}

fn chat_tool_name(tool: &Value) -> Option<&str> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
}

/// Only declared identities can be selected. An invented namespace must not
/// match a literal top-level tool whose name happens to look flattened.
fn allowed_chat_names(tool_choice: &Value, tool_context: &CodexToolContext) -> HashSet<String> {
    let entries = tool_choice
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut requested: HashSet<String> = HashSet::new();
    for entry in entries {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        match entry.get("type").and_then(Value::as_str) {
            Some(kind @ ("function" | "custom")) => {
                let namespace = entry.get("namespace").and_then(Value::as_str);
                let chat_name = tool_context.chat_name_for_response_function(name, namespace);
                let Some(spec) = tool_context.chat_name_to_spec.get(&chat_name) else {
                    continue;
                };
                if spec.name == name.trim()
                    && spec.kind != CodexToolKind::ToolSearch
                    && (spec.kind == CodexToolKind::Custom) == (kind == "custom")
                    && spec.namespace.as_deref().unwrap_or(DEFAULT_TOOL_NAMESPACE)
                        == normalize_tool_namespace(namespace)
                            .as_deref()
                            .unwrap_or(DEFAULT_TOOL_NAMESPACE)
                {
                    requested.insert(chat_name);
                }
            }
            Some("tool_search")
                if tool_context
                    .chat_name_to_spec
                    .get(TOOL_SEARCH_PROXY_NAME)
                    .is_some_and(|spec| spec.kind == CodexToolKind::ToolSearch) =>
            {
                requested.insert(TOOL_SEARCH_PROXY_NAME.to_string());
            }
            Some("namespace") => {
                requested.extend(
                    tool_context
                        .chat_name_to_spec
                        .iter()
                        .filter(|(_, spec)| spec.namespace.as_deref() == Some(name))
                        .map(|(chat_name, _)| chat_name.clone()),
                );
            }
            _ => {}
        }
    }
    requested
}

fn responses_tool_choice_to_chat(tool_choice: &Value, tool_context: &CodexToolContext) -> Value {
    match tool_choice {
        Value::Object(obj)
            if matches!(
                obj.get("type").and_then(Value::as_str),
                Some("function" | "custom")
            ) =>
        {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let namespace = obj.get("namespace").and_then(|v| v.as_str());
            let chat_name = tool_context.chat_name_for_response_function(name, namespace);
            json!({
                "type": "function",
                "function": {
                    "name": chat_name
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("tool_search") => {
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME
                }
            })
        }
        // Hosted-tool selectors (web_search, web_search_preview, file_search,
        // image_generation, ...)
        // point at tools the tool context never forwards, and strict gateways
        // 400 on the raw OpenAI object.
        // Degrade to "auto" like the Anthropic bridge; when no tools remain,
        // tool_choice is dropped further down.
        Value::Object(_) => json!("auto"),
        _ => tool_choice.clone(),
    }
}

/// Convert a non-streaming Chat Completions response into a Responses response.
#[allow(dead_code)]
pub fn chat_completion_to_response(body: Value) -> Result<Value, ProxyError> {
    chat_completion_to_response_with_context(body, &CodexToolContext::default())
}

/// Convert a non-streaming Chat Completions response into a Responses response,
/// restoring Codex-specific tool names using the original Responses request.
pub(crate) fn chat_completion_to_response_with_context(
    body: Value,
    tool_context: &CodexToolContext,
) -> Result<Value, ProxyError> {
    let body = super::transform::unwrap_chat_completion_envelope(body);
    let choices = body
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ProxyError::TransformError("No choices in chat response".to_string()))?;
    let choice = choices
        .first()
        .ok_or_else(|| ProxyError::TransformError("Empty choices in chat response".to_string()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| ProxyError::TransformError("No message in chat choice".to_string()))?;

    let response_id = response_id_from_chat_id(body.get("id").and_then(|v| v.as_str()));
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let created_at = body.get("created").and_then(|v| v.as_u64()).unwrap_or(0);
    let finish_reason = choice.get("finish_reason").and_then(|v| v.as_str());

    let message = normalize_inline_think(message);
    let message = &message;
    let reasoning = chat_reasoning_text(message);
    let mut output = Vec::new();
    if let Some(reasoning_item) =
        chat_reasoning_to_response_output_item(reasoning.as_deref(), &response_id)
    {
        output.push(reasoning_item);
    }
    if let Some(message_item) = chat_message_to_response_output_item(message, &response_id) {
        output.push(message_item);
    }
    output.extend(chat_tool_calls_to_response_output_items(
        message,
        reasoning.as_deref(),
        tool_context,
        finish_reason == Some("length"),
    )?);

    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": response_status_from_finish_reason(finish_reason),
        "model": model,
        "output": output,
        "usage": chat_usage_to_responses_usage(body.get("usage"))
    });

    if let Some(reason) = incomplete_reason_from_finish_reason(finish_reason) {
        response["incomplete_details"] = json!({ "reason": reason });
    }

    Ok(response)
}

fn chat_reasoning_to_response_output_item(
    reasoning: Option<&str>,
    response_id: &str,
) -> Option<Value> {
    let reasoning = reasoning?;
    if reasoning.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("rs_{response_id}"),
        "type": "reasoning",
        "summary": [{
            "type": "summary_text",
            "text": reasoning
        }]
    }))
}

fn chat_reasoning_text(message: &Value) -> Option<String> {
    if let Some(reasoning) = extract_reasoning_field_text(message) {
        return Some(reasoning);
    }

    // Mistral 开思考后把思考放在分段 content 的 thinking 段里（#9902）
    // Adapted from farion1231/cc-switch 0c1121ce (MIT)
    if let Some(parts) = message.get("content").and_then(|v| v.as_array()) {
        let reasoning = parts
            .iter()
            .filter(|part| part.get("type").and_then(|v| v.as_str()) == Some("thinking"))
            .filter_map(chat_thinking_part_text)
            .collect::<String>();
        if !reasoning.is_empty() {
            return Some(reasoning);
        }
    }

    None
}

fn chat_message_to_response_output_item(message: &Value, response_id: &str) -> Option<Value> {
    let mut content = Vec::new();

    if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
        if !text.is_empty() {
            content.push(json!({
                "type": "output_text",
                "text": text,
                "annotations": []
            }));
        }
    } else if let Some(parts) = message.get("content").and_then(|v| v.as_array()) {
        for part in parts {
            let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match part_type {
                "text" | "output_text" => {
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "output_text",
                                "text": text,
                                "annotations": []
                            }));
                        }
                    }
                }
                "refusal" => {
                    if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "refusal",
                                "refusal": text
                            }));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(refusal) = message.get("refusal").and_then(|v| v.as_str()) {
        if !refusal.is_empty() {
            content.push(json!({
                "type": "refusal",
                "refusal": refusal
            }));
        }
    }

    if content.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("{response_id}_msg"),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": content
    }))
}

fn chat_tool_calls_to_response_output_items(
    message: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
    truncated: bool,
) -> Result<Vec<Value>, ProxyError> {
    let mut output = Vec::new();

    if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (index, tool_call) in tool_calls.iter().enumerate() {
            // Skip tool calls with missing function names (defensive: some models
            // may generate tool calls without providing a valid name)
            let function = tool_call.get("function").unwrap_or(&Value::Null);
            let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                log::warn!("[Codex] Skipping tool call with missing name");
                continue;
            }
            tool_context.validate_returned_tool(name)?;
            output.push(chat_tool_call_to_response_item(
                tool_call,
                index,
                reasoning,
                tool_context,
                truncated,
            ));
        }
    } else if let Some(function_call) = message.get("function_call") {
        if let Some(name) = function_call.get("name").and_then(Value::as_str) {
            tool_context.validate_returned_tool(name)?;
        }
        if let Some(item) = chat_legacy_function_call_to_response_item(
            function_call,
            reasoning,
            tool_context,
            truncated,
        ) {
            output.push(item);
        }
    }

    Ok(output)
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
    truncated: bool,
) -> Value {
    let call_id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let function = tool_call.get("function").unwrap_or(&Value::Null);
    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = canonicalize_tool_arguments(function.get("arguments"));

    let item_id = response_tool_call_item_id_from_chat_name(&call_id, name, tool_context);
    let mut item = response_tool_call_item_from_chat_name(
        &item_id,
        response_tool_call_status(&arguments, truncated),
        &call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    );
    // Gemini's thought signature rides on the call; the history store keeps
    // it for the next request, which must send it back.
    copy_tool_call_extra_content(&mut item, tool_call);
    item
}

fn chat_legacy_function_call_to_response_item(
    function_call: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
    truncated: bool,
) -> Option<Value> {
    let call_id = function_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("call_0");
    let name = function_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Skip legacy function calls with missing names (defensive: some models
    // may generate function_call without providing a valid name)
    if name.is_empty() {
        log::warn!("[Codex] Skipping legacy function_call with missing name");
        return None;
    }

    let arguments = canonicalize_tool_arguments(function_call.get("arguments"));

    let item_id = response_tool_call_item_id_from_chat_name(call_id, name, tool_context);
    Some(response_tool_call_item_from_chat_name(
        &item_id,
        response_tool_call_status(&arguments, truncated),
        call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    ))
}

/// Status of a converted tool call. When the upstream stopped at its output
/// limit, a call whose arguments never closed into a JSON object was cut off
/// and is reported `incomplete` instead of `completed`. On replay, such
/// arguments are wrapped the same way by both bridges (`__raw_arguments`).
pub(crate) fn response_tool_call_status(arguments: &str, truncated: bool) -> &'static str {
    let is_object = serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object());
    if truncated && !is_object {
        "incomplete"
    } else {
        "completed"
    }
}

pub(crate) fn response_tool_call_item_id_from_chat_name(
    call_id: &str,
    chat_name: &str,
    tool_context: &CodexToolContext,
) -> String {
    if tool_context.is_custom_tool_chat_name(chat_name) {
        format!("ctc_{call_id}")
    } else {
        format!("fc_{call_id}")
    }
}

pub(crate) fn response_tool_call_item_from_chat_name(
    item_id: &str,
    status: &str,
    call_id: &str,
    chat_name: &str,
    arguments: &str,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    match tool_context.lookup_chat_name(chat_name) {
        Some(spec) if spec.kind == CodexToolKind::ToolSearch => {
            response_tool_search_call_item(call_id, status, arguments, reasoning)
        }
        Some(spec) if spec.kind == CodexToolKind::Custom => {
            response_custom_tool_call_item(item_id, status, call_id, spec, arguments, reasoning)
        }
        Some(spec) => response_function_call_item_with_namespace(
            item_id,
            status,
            call_id,
            &spec.name,
            spec.namespace.as_deref(),
            arguments,
            reasoning,
        ),
        None => {
            response_function_call_item(item_id, status, call_id, chat_name, arguments, reasoning)
        }
    }
}

fn response_tool_search_call_item(
    call_id: &str,
    status: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let parsed_arguments = parse_tool_arguments_object(arguments);
    let mut item = json!({
        "type": "tool_search_call",
        "call_id": call_id,
        "status": status,
        "execution": "client",
        "arguments": parsed_arguments
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn response_custom_tool_call_item(
    item_id: &str,
    status: &str,
    call_id: &str,
    spec: &CodexToolSpec,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let input = custom_tool_input_from_chat_arguments(arguments);
    let mut item = json!({
        "id": item_id,
        "type": "custom_tool_call",
        "status": status,
        "call_id": call_id,
        "name": spec.name,
        "input": input
    });
    if let Some(namespace) = &spec.namespace {
        item["namespace"] = json!(namespace);
    }
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn parse_tool_arguments_object(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({ "query": arguments }))
}

pub(crate) fn custom_tool_input_from_chat_arguments(arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(obj)) => obj
            .get(CUSTOM_TOOL_INPUT_FIELD)
            .and_then(|value| value.as_str())
            .unwrap_or(arguments)
            .to_string(),
        _ => arguments.to_string(),
    }
}

pub(crate) fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage.filter(|value| value.is_object() && !value.is_null()) else {
        return json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "total_tokens": 0,
            "output_tokens_details": { "reasoning_tokens": 0 }
        });
    };

    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(input_tokens + output_tokens);

    let mut result = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens
    });

    let cached = first_nonzero_cache_tokens([
        usage.pointer("/prompt_tokens_details/cached_tokens"),
        usage.pointer("/input_tokens_details/cached_tokens"),
        usage.get("prompt_cache_hit_tokens"),
        usage.get("cache_read_input_tokens"),
        usage.pointer("/input_token_details/cached_tokens"),
    ]);
    let cache_write = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    if cached > 0 || cache_write > 0 {
        result["input_tokens_details"] = json!({
            "cached_tokens": cached,
            "cache_write_tokens": cache_write
        });
    }

    if let Some(details) = usage
        .get("completion_tokens_details")
        .filter(|v| v.is_object())
    {
        let mut details = details.clone();
        if details.get("reasoning_tokens").is_none() {
            details["reasoning_tokens"] = json!(0);
        }
        result["output_tokens_details"] = details;
    } else {
        result["output_tokens_details"] = json!({ "reasoning_tokens": 0 });
    }

    if let Some(cache_read) = usage.get("cache_read_input_tokens") {
        result["cache_read_input_tokens"] = cache_read.clone();
    }
    if cache_write > 0 {
        result["cache_creation_input_tokens"] = json!(cache_write);
    }

    result
}

pub(crate) fn response_id_from_chat_id(id: Option<&str>) -> String {
    let id = id.unwrap_or("ccswitch");
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

pub(crate) fn response_status_from_finish_reason(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length" | "content_filter") => "incomplete",
        _ => "completed",
    }
}

pub(crate) fn incomplete_reason_from_finish_reason(
    finish_reason: Option<&str>,
) -> Option<&'static str> {
    match finish_reason {
        Some("length") => Some("max_output_tokens"),
        Some("content_filter") => Some("content_filter"),
        _ => None,
    }
}

/// Gemini's OpenAI-compatible endpoint reports an over-long input with this
/// text and a numeric (or no) `code`. Codex only treats the string code
/// `context_length_exceeded` as a context-budget failure it can recover from
/// by compacting. Only this documented wording is matched: a broader pattern
/// such as "maximum context length" also covers an oversized `max_tokens`,
/// which compaction cannot fix.
const GEMINI_INPUT_OVERFLOW_MESSAGE: &str =
    "input token count exceeds the maximum number of tokens allowed";
const CONTEXT_LENGTH_EXCEEDED_CODE: &str = "context_length_exceeded";

// Adapted from farion1231/cc-switch a94f997f
fn normalized_context_overflow_code(message: &str, code: Value) -> Value {
    if message
        .to_ascii_lowercase()
        .contains(GEMINI_INPUT_OVERFLOW_MESSAGE)
    {
        return json!(CONTEXT_LENGTH_EXCEEDED_CODE);
    }
    code
}

/// 把 Chat Completions 上游的错误体规整成 OpenAI Responses API 风格的错误对象。
///
/// 兼容三类输入：
/// 1. 标准 OpenAI 形式 `{"error": {"message": "...", "type": "...", "code": ...}}`
/// 2. MiniMax 等非标形式（如 `{"base_resp": {"status_code": 2013, "status_msg": "..."}}`）
/// 3. 顶层只有 `message` / `detail` / 裸字符串的最小错误
///
/// 输出统一为 `{"error": {"message", "type", "code", "param"}}`，与 OpenAI Responses
/// API 错误响应一致；Codex 客户端的错误处理只识别这个形状。Gemini 的输入超长
/// 错误码规整为 `context_length_exceeded`（见 `normalized_context_overflow_code`）。
pub fn chat_error_to_response_error(body: Option<&Value>) -> Value {
    let Some(value) = body else {
        return json!({
            "error": {
                "message": "Upstream returned an empty error response",
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    };

    if let Some(text) = value.as_str() {
        return json!({
            "error": {
                "message": text,
                "type": "upstream_error",
                "code": normalized_context_overflow_code(text, Value::Null),
                "param": serde_json::Value::Null,
            }
        });
    }

    let value = crate::proxy::error::unwrap_error_array_body(value);
    let source = value.get("error").unwrap_or(value);

    let message = source
        .get("message")
        .or_else(|| source.get("detail"))
        .or_else(|| source.get("status_msg"))
        .or_else(|| source.pointer("/base_resp/status_msg"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| source.as_str().map(ToString::to_string))
        .unwrap_or_else(|| {
            // 没法从字段提取出文本，就把整个 JSON 序列化回去，方便用户排查。
            serde_json::to_string(source).unwrap_or_else(|_| "Upstream error".to_string())
        });

    let error_type = source
        .get("type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| "upstream_error".to_string());

    let code = source
        .get("code")
        .cloned()
        .or_else(|| source.pointer("/base_resp/status_code").cloned())
        .unwrap_or(serde_json::Value::Null);
    let code = normalized_context_overflow_code(&message, code);

    let param = source
        .get("param")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": code,
            "param": param,
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn inline_think_non_streaming_separates_reasoning() {
        for (content, expected_reasoning, expected_text) in [
            (
                json!("before<thinking>hidden</thinking>after<think>unfinished"),
                "hiddenunfinished",
                "beforeafter",
            ),
            (json!("<thinking>hidden"), "hidden", ""),
            (
                json!("Use `<think>literal</think>`"),
                "",
                "Use `<think>literal</think>`",
            ),
            (json!("text <thi"), "", "text <thi"),
            (
                json!([{"type": "text", "text": "<thin"}, {"type": "output_text", "text": "king>hidden</thinking>answer"}]),
                "hidden",
                "answer",
            ),
        ] {
            let result = chat_completion_to_response(json!({
                "id": "chatcmpl_inline", "model": "test", "choices": [{
                    "message": {"role": "assistant", "content": content}, "finish_reason": "stop"
                }], "usage": {"prompt_tokens": 1, "completion_tokens": 2}
            }))
            .unwrap();
            let text = result["output"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|item| item["content"].as_array().into_iter().flatten())
                .filter_map(|part| part["text"].as_str())
                .collect::<String>();
            let reasoning = result["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .filter_map(|item| item["summary"][0]["text"].as_str())
                .collect::<String>();
            assert_eq!(text, expected_text);
            assert_eq!(reasoning, expected_reasoning);
        }
    }

    #[test]
    fn wrapped_chat_and_anthropic_images_keep_binary_out_of_text() {
        for image in [
            json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}),
        ] {
            let converted =
                structured_tool_output(&json!({"output":{"content":[image]},"status":"ok"}))
                    .unwrap();
            let parts = converted.as_array().unwrap();
            assert!(parts
                .iter()
                .any(|part| part["image_url"]["url"] == "data:image/png;base64,AAAA"));
            assert!(parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .all(|text| !text.contains("AAAA")));
        }
    }

    #[test]
    fn wrapped_tool_images_preserve_media_and_metadata() {
        let output = json!({"isError":false,"content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"},{"type":"text","text":"caption"},{"custom":42}]});
        // Each result is paired with its call; unpaired ones become user messages.
        for (call, kind) in [
            (
                json!({"type":"function_call","call_id":"call_a","name":"shot","arguments":"{}"}),
                "function_call_output",
            ),
            (
                json!({"type":"custom_tool_call","call_id":"call_a","name":"shot","input":""}),
                "custom_tool_call_output",
            ),
            (
                json!({"type":"tool_search_call","call_id":"call_a","arguments":{}}),
                "tool_search_output",
            ),
        ] {
            let result = responses_to_chat_completions(json!({"model":"gpt-4.1","input":[call,{"type":kind,"call_id":"call_a","output":output}]})).unwrap();
            assert_eq!(result["messages"][0]["role"], "assistant");
            // The tool message keeps only text; the media follows as a user message.
            let tool = &result["messages"][1];
            assert_eq!(tool["role"], "tool");
            assert_eq!(tool["tool_call_id"], "call_a");
            let text = tool["content"].as_str().expect("text-only tool content");
            assert!(text.contains("isError"));
            assert!(text.contains("custom"));
            assert!(text.contains("caption"));
            assert!(!text.contains("base64"));
            let media = &result["messages"][2];
            assert_eq!(media["role"], "user");
            assert!(media["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part["image_url"]["url"] == "data:image/png;base64,AAAA"));
        }
        assert!(structured_tool_output(&json!({"content":null})).is_none());
        assert!(structured_tool_output(&json!({"count":42})).is_none());
    }

    #[test]
    fn responses_chat_tools_omit_missing_description() {
        let result = responses_to_chat_completions(json!({"model":"gpt-4.1","input":"hi","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]})).unwrap();
        assert!(result["tools"][0]["function"].get("description").is_none());
    }

    #[test]
    fn commentary_and_parallel_calls_share_one_assistant_turn() {
        let result = responses_to_chat_completions(json!({"model":"gpt-4.1","input":[
            {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking now"}]},
            {"type":"function_call","call_id":"call_a","name":"read","arguments":"{}"},
            {"type":"function_call","call_id":"call_b","name":"read","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_a","output":"ok"},
            {"type":"function_call_output","call_id":"call_b","output":"ok"}
        ]})).unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["content"], "Checking now");
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn tool_call_merge_preserves_turn_boundaries_and_deduplicates_reasoning() {
        let mut messages =
            vec![json!({"role":"assistant","content":"Checking","reasoning_content":"Plan"})];
        let mut calls = vec![json!({"id":"call_a"})];
        let mut reasoning = Some("Plan".to_string());
        assert!(merge_pending_tool_calls_into_adjacent_assistant(
            &mut messages,
            &mut calls,
            &mut reasoning
        ));
        assert_eq!(messages[0]["reasoning_content"], "Plan");
        assert!(calls.is_empty());
        for role in ["user", "tool"] {
            messages.push(json!({"role":role,"content":"next"}));
            calls.push(json!({"id":"call_b"}));
            assert!(!merge_pending_tool_calls_into_adjacent_assistant(
                &mut messages,
                &mut calls,
                &mut reasoning
            ));
            assert!(!calls.is_empty());
            calls.clear();
        }
    }

    #[test]
    fn kimi_coding_uses_adaptive_and_preserves_explicit_disable() {
        for model in ["k3", "kimi-k3", "kimi-for-coding"] {
            for (effort, expected) in [("low", "low"), ("medium", "high"), ("xhigh", "max")] {
                let mut result = json!({});
                apply_reasoning_options(
                    &mut result,
                    &json!({"reasoning":{"effort":effort}}),
                    model,
                    None,
                );
                assert_eq!(result["thinking"]["type"], "adaptive");
                assert_eq!(result["reasoning_effort"], expected);
            }
            let mut result = json!({});
            apply_reasoning_options(
                &mut result,
                &json!({"reasoning":{"effort":"none"}}),
                model,
                None,
            );
            assert_eq!(result["thinking"]["type"], "disabled");
            assert!(result.get("reasoning_effort").is_none());
        }
        assert!(!kimi_coding_model("kimi-k2-thinking"));
    }

    use super::super::codex_chat_common::{
        CODEX_AGENT_MESSAGE_ENCRYPTED_UNSUPPORTED, CODEX_REMOTE_COMPACTION_CHECKPOINT_UNSUPPORTED,
        CODEX_REMOTE_COMPACTION_TRIGGER_UNSUPPORTED,
    };
    use super::*;

    #[test]
    fn chat_cache_normalization_skips_invalid_candidates_without_changing_priority() {
        for ignored in [
            json!(0),
            Value::Null,
            json!(-1),
            json!(1.5),
            json!("64"),
            json!(true),
            json!({}),
            json!([]),
        ] {
            let mut usage = json!({
                "prompt_tokens_details": {"cached_tokens": 11},
                "input_tokens_details": {"cached_tokens": 22},
                "prompt_cache_hit_tokens": 33,
                "cache_read_input_tokens": 44,
                "input_token_details": {"cached_tokens": 55}
            });
            for (path, expected) in [
                ("/prompt_tokens_details/cached_tokens", 11),
                ("/input_tokens_details/cached_tokens", 22),
                ("/prompt_cache_hit_tokens", 33),
                ("/cache_read_input_tokens", 44),
                ("/input_token_details/cached_tokens", 55),
            ] {
                let normalized = chat_usage_to_responses_usage(Some(&usage));
                assert_eq!(
                    normalized["input_tokens_details"]["cached_tokens"], expected,
                    "{usage}"
                );
                *usage.pointer_mut(path).unwrap() = ignored.clone();
            }
            assert!(chat_usage_to_responses_usage(Some(&usage))
                .get("input_tokens_details")
                .is_none());
        }
        assert!(chat_usage_to_responses_usage(Some(&json!({})))
            .get("input_tokens_details")
            .is_none());
    }

    #[test]
    fn nonstreaming_chat_conversion_preserves_relay_cache_hits_for_accounting() {
        for usage in [
            json!({
                "prompt_tokens": 100, "completion_tokens": 5,
                "cache_read_input_tokens": 0,
                "prompt_tokens_details": {"cached_tokens": 0},
                "input_tokens_details": {"cached_tokens": null},
                "prompt_cache_hit_tokens": 64
            }),
            json!({
                "prompt_tokens": 100, "completion_tokens": 5,
                "cache_read_input_tokens": 64
            }),
            json!({
                "prompt_tokens": 100, "completion_tokens": 5,
                "input_token_details": {"cached_tokens": 64}
            }),
        ] {
            let response = chat_completion_to_response(json!({
                "id": "chatcmpl_cache",
                "model": "deepseek-chat",
                "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": usage
            })).unwrap();
            assert_eq!(
                response["usage"]["input_tokens_details"]["cached_tokens"],
                64
            );
            let parsed = crate::proxy::usage::TokenUsage::from_codex_response(&response).unwrap();
            assert_eq!(parsed.cache_read_tokens, 64);
            assert_eq!(parsed.input_tokens, 100);
            assert_eq!(parsed.output_tokens, 5);
        }
    }

    #[test]
    fn chat_usage_normalization_reads_deepseek_prompt_cache_hit_tokens() {
        // DeepSeek reports cache hits as a top-level `prompt_cache_hit_tokens`
        // instead of the OpenAI `*_tokens_details/cached_tokens` shapes — the
        // fallback must surface them into `input_tokens_details.cached_tokens`.
        let deepseek = json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_cache_hit_tokens": 64
        });
        let normalized = chat_usage_to_responses_usage(Some(&deepseek));
        assert_eq!(normalized["input_tokens_details"]["cached_tokens"], 64);

        // The OpenAI shape still wins when both are present.
        let both = json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_tokens_details": { "cached_tokens": 32 },
            "prompt_cache_hit_tokens": 64
        });
        let normalized = chat_usage_to_responses_usage(Some(&both));
        assert_eq!(normalized["input_tokens_details"]["cached_tokens"], 32);
    }

    #[test]
    fn map_reasoning_effort_handles_ultra_per_mode() {
        // passthrough 面向枚举未知的通用上游：ultra 与 max/xhigh 一样原值透传，
        // 让声明了该档位的上游能收到用户选择。
        assert_eq!(map_reasoning_effort("ultra", None), Some("ultra"));
        // 已知枚举的专用模式钳到自身最高合法档，而不是走 None 被静默丢弃。
        assert_eq!(map_reasoning_effort("ultra", Some("deepseek")), Some("max"));
        assert_eq!(
            map_reasoning_effort("ultra", Some("low_high")),
            Some("high")
        );
        assert_eq!(
            map_reasoning_effort("ultra", Some("openrouter")),
            Some("xhigh")
        );
        // 真正的未知值仍然丢弃，防上游 400。
        assert_eq!(map_reasoning_effort("turbo", None), None);
    }

    #[test]
    fn responses_request_with_stream_injects_include_usage() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["stream"], true);
        assert_eq!(result["stream_options"]["include_usage"], true);
    }

    #[test]
    fn responses_request_without_stream_omits_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(result.get("stream_options").is_none());
    }

    #[test]
    fn responses_request_merges_include_usage_into_existing_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true,
            "stream_options": {"continuous_usage_stats": true}
        });

        let result = responses_to_chat_completions(input).unwrap();

        // 既补上 include_usage，又保留客户端原有的 stream_options 字段。
        assert_eq!(result["stream_options"]["include_usage"], true);
        assert_eq!(result["stream_options"]["continuous_usage_stats"], true);
    }

    #[test]
    fn empty_user_between_parallel_results_does_not_break_pairing() {
        let request = json!({"model": "test", "input": [
            {"type":"function_call","call_id":"one","name":"search","arguments":"{}"},
            {"type":"function_call","call_id":"two","name":"search","arguments":"{}"},
            {"type":"function_call_output","call_id":"one","output":"first"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":""}]},
            {"type":"function_call_output","call_id":"two","output":"second"}
        ]});
        let converted = responses_to_chat_completions(request).unwrap();
        let messages = converted["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["content"], "first");
        assert_eq!(messages[2]["tool_call_id"], "two");
        assert_eq!(messages[2]["content"], "second");
    }

    #[test]
    fn responses_request_drops_empty_users_and_keeps_media_text_and_order() {
        let input = json!({"model": "chat-model", "input": [
            {"role": "user", "content": "first"},
            {"role": "user", "content": ""},
            {"role": "assistant", "content": "reply"},
            {"role": "user", "content": []},
            {"role": "developer", "content": "instructions"},
            {"role": "user", "content": [{"type": "input_text", "text": ""}]},
            {"role": "user", "content": [{"type": "input_image", "image_url": "https://example.invalid/image.png"}]},
            {"role": "user", "content": "last"}
        ]});
        let expected = json!([
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "reply"},
            {"role": "system", "content": "instructions"},
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "https://example.invalid/image.png"}}]},
            {"role": "user", "content": "last"}
        ]);
        let normal = responses_to_chat_completions(input.clone()).unwrap();
        assert_eq!(normal["messages"], expected);
        let minimax = responses_to_chat_completions_with_reasoning_for_upstream(
            input,
            None,
            "https://api.minimax.io/v1",
        )
        .unwrap();
        let mut minimax_expected = expected.as_array().unwrap().clone();
        // Mid-conversation turn-start developer message stays in place as `user`
        // for MiniMax so earlier conversation prefix cache stays intact (CS-P1-03).
        minimax_expected[2]["role"] = json!("user");
        assert_eq!(minimax["messages"], json!(minimax_expected));
    }

    #[test]
    fn responses_request_maps_input_file_content_parts() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this."},
                    {
                        "type": "input_file",
                        "file_id": "file_123",
                        "file_url": "https://example.com/spec.pdf",
                        "filename": "spec.pdf"
                    },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": "UklGRg==",
                            "format": "wav"
                        }
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "file");
        assert_eq!(content[1]["file"]["file_id"], "file_123");
        assert!(content[1]["file"].get("file_url").is_none());
        assert_eq!(content[1]["file"]["filename"], "spec.pdf");
        assert_eq!(content[2]["type"], "input_audio");
        assert_eq!(content[2]["input_audio"]["format"], "wav");
    }

    #[test]
    fn responses_request_does_not_emit_chat_file_for_url_only_input_file() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this URL file."},
                    {
                        "type": "input_file",
                        "file_url": "https://example.com/spec.pdf"
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["messages"][0]["content"], "Summarize this URL file.");
    }

    #[test]
    fn responses_request_maps_top_level_input_file_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "input_file",
                    "file_id": "file_top",
                    "filename": "top.pdf"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(result["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "file");
        assert_eq!(content[0]["file"]["file_id"], "file_top");
        assert_eq!(content[0]["file"]["filename"], "top.pdf");
    }

    #[test]
    fn top_level_user_content_part_clears_pending_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"text": "stale reasoning"}]
                },
                {
                    "type": "input_text",
                    "text": "Please run the tool."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Please run the tool.");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["reasoning_content"], "tool call");
    }

    #[test]
    fn responses_request_to_chat_maps_messages_tools_and_limits() {
        let input = json!({
            "model": "gpt-5.4",
            "instructions": "You are concise.",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Weather?"},
                        {"type": "input_image", "image_url": "data:image/png;base64,abc"},
                        {"type": "input_text", "text": "Use Celsius."}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Tokyo\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Sunny"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"},
                "strict": true
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "max_output_tokens": 100,
            "reasoning": {"effort": "high"},
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["model"], "gpt-5.4");
        assert_eq!(result["messages"][0]["role"], "system");
        assert_eq!(result["messages"][1]["role"], "user");
        assert_eq!(result["messages"][1]["content"][0]["type"], "text");
        assert_eq!(result["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(result["messages"][1]["content"][2]["type"], "text");
        assert_eq!(result["messages"][1]["content"][2]["text"], "Use Celsius.");
        assert_eq!(result["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(result["messages"][3]["role"], "tool");
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(result["tools"][0]["function"]["strict"], true);
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
        assert_eq!(result["max_tokens"], 100);
        assert_eq!(result["reasoning_effort"], "high");
    }

    #[test]
    fn responses_request_to_chat_defaults_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "codex_app__automation_update",
                "description": "Update an automation.",
                "parameters": null
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation.",
                    "parameters": null
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_missing_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation."
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_normalizes_explicit_null_tool_parameter_type() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": null,
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        assert_eq!(parameters["required"], json!(["query"]));
    }

    // Adapted from farion1231/cc-switch 1963028e (MIT)
    #[test]
    fn responses_request_to_chat_strips_encrypted_schema_marker() {
        let input = json!({
            "model": "gemini-3.8-flash",
            "tools": [{
                "type": "function",
                "name": "send_message",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": {"type": "string"},
                        "message": {"type": "string", "encrypted": true},
                        "items": {
                            "type": "array",
                            "items": {"type": "string", "encrypted": true}
                        }
                    },
                    "required": ["target", "message"]
                }
            }, {
                "type": "namespace",
                "name": "agents",
                "tools": [{
                    "type": "function",
                    "name": "followup_task",
                    "parameters": {
                        "type": "object",
                        "properties": {"message": {"type": "string", "encrypted": true}}
                    }
                }]
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let serialized = result["tools"].to_string();
        assert!(!serialized.contains("encrypted"), "{serialized}");
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["properties"]["message"],
            json!({"type": "string"})
        );
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["required"],
            json!(["target", "message"])
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_parameters_and_data_named_encrypted() {
        let parameters = json!({
            "type": "object",
            "properties": {
                "encrypted": {
                    "type": "boolean",
                    "default": {"encrypted": false},
                    "examples": [{"encrypted": true}]
                }
            },
            "required": ["encrypted"]
        });
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "function", "name": "store", "parameters": parameters.clone()}],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        assert_eq!(result["tools"][0]["function"]["parameters"], parameters);
    }
    #[test]
    fn responses_request_to_chat_strips_nested_null_schema_types() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "tools": [{
                "type": "function",
                "name": "codex_app__automation_update",
                "parameters": {
                    "type": null,
                    "properties": {
                        "schedule": {"type": null, "description": "When to run."},
                        "type": {"type": "string"},
                        "steps": {"type": "array", "items": {"type": null, "properties": {"cmd": {"type": null}}}},
                        "target": {"anyOf": [{"type": null}, {"type": "string"}]}
                    },
                    "required": ["type"]
                }
            }],
            "input": "hi"
        });
        let result = responses_to_chat_completions(input.clone()).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];
        assert_eq!(parameters["type"], "object");
        assert_eq!(
            parameters["properties"]["schedule"],
            json!({"description": "When to run."})
        );
        // A property literally named `type` is kept.
        assert_eq!(parameters["properties"]["type"], json!({"type": "string"}));
        assert_eq!(
            parameters["properties"]["steps"]["items"],
            json!({"properties": {"cmd": {}}})
        );
        // Combinators keep their shape.
        assert_eq!(
            parameters["properties"]["target"],
            json!({"anyOf": [{}, {"type": "string"}]})
        );
        assert!(!canonical_json_string(parameters).contains("null"));

        // The Anthropic bridge reuses the same registry.
        let anthropic =
            super::super::transform_codex_anthropic::responses_request_to_anthropic(input, 4096)
                .unwrap();
        let schema = &anthropic["tools"][0]["input_schema"];
        assert_eq!(schema["type"], "object");
        assert!(!canonical_json_string(schema).contains("null"));
    }

    #[test]
    fn responses_request_to_chat_defaults_top_level_one_of_tool_parameters_to_object() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"id": {"type": "string"}}
                        },
                        {
                            "type": "object",
                            "properties": {"slug": {"type": "string"}}
                        }
                    ]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(
            parameters["oneOf"],
            json!([
                {
                    "type": "object",
                    "properties": {"id": {"type": "string"}}
                },
                {
                    "type": "object",
                    "properties": {"slug": {"type": "string"}}
                }
            ])
        );
    }

    #[test]
    fn responses_request_to_chat_exposes_tool_search_and_loaded_namespace_tools() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "arguments": {"query": "Gmail search emails", "limit": 5}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__codex_apps__gmail",
                        "description": "Find and reference emails from your inbox.",
                        "tools": [{
                            "type": "function",
                            "name": "_search_emails",
                            "description": "Search Gmail for emails matching a query.",
                            "strict": false,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "query": {"type": "string"},
                                    "max_results": {"type": "integer"}
                                },
                                "required": ["query"]
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Search unread inbox mail."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().unwrap();
        let tool_names = tools
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>();

        assert!(tool_names.contains(&"tool_search"));
        assert!(tool_names.contains(&"mcp__codex_apps__gmail___search_emails"));
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["name"],
            "tool_search"
        );
        assert_eq!(result["messages"][1]["role"], "tool");
        assert_eq!(result["messages"][1]["tool_call_id"], "call_tool_search_1");
        assert!(result["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("mcp__codex_apps__gmail"));
    }

    #[test]
    fn responses_request_to_chat_maps_custom_tool_and_choice() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [{
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** End Patch"
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["required"][0],
            "input"
        );
        assert_eq!(result["tool_choice"]["function"]["name"], "apply_patch");
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["arguments"],
            r#"{"input":"*** Begin Patch\n*** End Patch"}"#
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_custom_tool_metadata_in_description() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Use the `apply_patch` tool to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: begin_patch hunk+ end_patch"
                }
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let description = result["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();

        assert!(description.starts_with("Original tool definition:"));
        assert!(!description.contains("Original Codex tool definition"));
        assert!(description.contains("\"type\":\"custom\""));
        assert!(description.contains("\"format\":"));
        assert!(description.contains("\"syntax\":\"lark\""));
    }

    #[test]
    fn responses_request_to_chat_uses_provider_reasoning_effort_for_deepseek_model() {
        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "xhigh"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            output_format: Some("reasoning_content".to_string()),
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        // DeepSeek 官方服务端把 xhigh 当 high。
        assert_eq!(result["reasoning_effort"], "high");
    }

    #[test]
    fn responses_request_to_chat_maps_openrouter_to_native_reasoning_object() {
        // OpenRouter 平台形态：原生 reasoning:{effort} 对象 + "openrouter" 值映射
        // （与 infer_aggregator_platform_config 推断出的配置保持一致）。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            output_format: Some("auto".to_string()),
        };

        // max 不在 OpenRouter 枚举内（见 openclaw#77350），必须钳成 xhigh，
        // 且写进原生 reasoning 对象，而非顶层 reasoning_effort 别名。
        let input = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "max"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "xhigh");
        assert!(result.get("reasoning_effort").is_none());
        // thinking_param=none：即使 supports_effort 把 supports_thinking 带成 true，
        // 也不写任何 thinking 字段（OpenRouter 不认 thinking:{type}）。
        assert!(result.get("thinking").is_none());

        // 合法档位原样透传。
        let input_high = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let result_high =
            responses_to_chat_completions_with_reasoning(input_high, Some(&config)).unwrap();
        assert_eq!(result_high["reasoning"]["effort"], "high");
        assert!(result_high.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_passes_explicit_none_through_for_openrouter() {
        // OpenRouter 原生 reasoning 对象支持显式关闭：effort=none 应忠实转发为
        // {"reasoning":{"effort":"none"}}，而非被吞掉——否则默认开思考的模型无法关闭，
        // 带来行为与成本偏差。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            output_format: Some("auto".to_string()),
        };

        let input = json!({
            "model": "openai/gpt-5",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "none");
        // none 不是 OpenAI 顶层 reasoning_effort 的合法枚举，不写顶层别名；也不写 thinking。
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_drops_explicit_none_for_top_level_effort_provider() {
        // 对照：顶层 reasoning_effort 平台（DeepSeek/OpenAI 风格）的 effort 枚举不含 none，
        // 显式 none 不应透传成 reasoning_effort:"none"（会被上游拒），仅走 thinking 关闭路径。
        // 锁定「none 透传仅限 reasoning.effort 形态」的边界，防止回归。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            output_format: Some("reasoning_content".to_string()),
        };

        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        // thinking 关闭信号照发；但不写 reasoning_effort，也不写原生 reasoning 对象。
        assert_eq!(result["thinking"]["type"], "disabled");
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("reasoning").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_thinking_only_provider_without_effort() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_enable_thinking_provider() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn chat_response_to_responses_extracts_reasoning_details() {
        let input = json!({
            "id": "chatcmpl_minimax",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_details": [
                        {"type": "reasoning_text", "text": "Need to inspect the code."}
                    ],
                    "content": "Done"
                },
                "finish_reason": "stop"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "Need to inspect the code."
        );
        assert_eq!(result["output"][1]["content"][0]["text"], "Done");
    }

    #[test]
    fn responses_request_to_chat_normalizes_codex_internal_roles() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        {"type": "input_text", "text": "Follow project instructions."}
                    ]
                },
                {
                    "type": "message",
                    "role": "latest_reminder",
                    "content": "Keep the reply brief."
                },
                {
                    "type": "message",
                    "role": "unknown_codex_role",
                    "content": "Fallback content."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Follow project instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Keep the reply brief.");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "Fallback content.");
    }

    #[test]
    fn responses_request_to_chat_merges_mid_stream_system_into_head() {
        let input = json!({
            "model": "custom-model-alias",
            "instructions": "You are Codex.",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions block"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "AGENTS.md"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Collaboration Mode: Default"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]}
            ]
        });

        for endpoint in [
            "https://api.minimax.io/v1/chat/completions",
            "https://api.minimax.cn/v1/chat/completions",
            "https://api.minimaxi.com/v1/chat/completions",
        ] {
            let result = responses_to_chat_completions_with_reasoning_for_upstream(
                input.clone(),
                None,
                endpoint,
            )
            .unwrap();
            let messages = result["messages"].as_array().unwrap();

            for (idx, msg) in messages.iter().enumerate() {
                let role = msg.get("role").and_then(|v| v.as_str()).unwrap();
                if idx == 0 {
                    assert_eq!(role, "system", "first message must be system");
                } else {
                    assert_ne!(
                        role, "system",
                        "no system role allowed past index 0 (got at {idx})"
                    );
                }
            }

            let head_content = messages[0]["content"].as_str().unwrap();
            assert!(head_content.contains("You are Codex."));
            assert!(head_content.contains("Permissions block"));
            // A developer message opening a later turn stays in place as user, so
            // the head (and the prefix already sent) does not change.
            assert!(!head_content.contains("Collaboration Mode: Default"));
            assert_eq!(messages.len(), 6);
            assert_eq!(messages[1]["content"], "AGENTS.md");
            assert_eq!(messages[3]["role"], "user");
            assert_eq!(messages[3]["content"], "Collaboration Mode: Default");
        }
    }

    #[test]
    fn turn_start_developer_message_keeps_previous_request_as_prefix() {
        let first_turn = vec![
            json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions: read-only"}]}),
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "list files"}]}),
            json!({"type": "function_call", "call_id": "call_0", "name": "exec_command", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "call_0", "output": "a.rs"}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]}),
        ];
        let mut second_turn = first_turn.clone();
        second_turn.extend([
            json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions: workspace-write"}]}),
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "edit a.rs"}]}),
        ]);

        let convert = |input: Vec<Value>| {
            let body = json!({"model": "k3", "instructions": "You are Codex.", "input": input});
            responses_to_chat_completions_with_reasoning_for_upstream(
                body,
                None,
                "https://api.minimax.io/v1/chat/completions",
            )
            .unwrap()["messages"]
                .as_array()
                .unwrap()
                .clone()
        };
        let first = convert(first_turn);
        let second = convert(second_turn);

        assert_eq!(&second[..first.len()], &first[..]);
        assert_eq!(second[first.len()]["role"], "user");
        assert_eq!(
            second[first.len()]["content"],
            "Permissions: workspace-write"
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_intermediate_system_order() {
        for model in ["gpt-5.4", "MiniMax-M2.7"] {
            let input = json!({
                "model": model,
                "instructions": "S0",
                "input": [
                    {"role": "user", "content": "U1"},
                    {"role": "developer", "content": "D1"},
                    {"role": "assistant", "content": "A1"},
                    {"role": "system", "content": "S1"},
                    {"role": "user", "content": "U2"}
                ]
            });
            let expected = json!([
                {"role": "system", "content": "S0"},
                {"role": "user", "content": "U1"},
                {"role": "system", "content": "D1"},
                {"role": "assistant", "content": "A1"},
                {"role": "system", "content": "S1"},
                {"role": "user", "content": "U2"}
            ]);
            assert_eq!(
                responses_to_chat_completions(input.clone()).unwrap()["messages"],
                expected
            );
            for endpoint in [
                "https://api.openai.com/v1/chat/completions",
                "https://api.deepseek.com/chat/completions",
                "https://openrouter.ai/api/v1/chat/completions",
                "https://api.siliconflow.cn/v1/chat/completions",
                "https://api.minimax.io.example.com/v1",
                "https://api.minimax.io@other.example/v1",
                "https://other.example/minimax.io?model=MiniMax-M2.7",
                "not a URL",
            ] {
                let result = responses_to_chat_completions_with_reasoning_for_upstream(
                    input.clone(),
                    None,
                    endpoint,
                )
                .unwrap();
                assert_eq!(result["messages"], expected, "{model} at {endpoint}");
            }
        }
    }

    fn chat_message_roles(result: &Value) -> Vec<&str> {
        result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["role"].as_str())
            .collect()
    }

    // Adapted from farion1231/cc-switch 8d8dc456
    #[test]
    fn developer_notice_between_parallel_image_outputs_keeps_tool_messages_contiguous() {
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let input = json!({
            "model": "deepseek-flash",
            "input": [
                {"type": "message", "role": "user", "content": "inspect screenshots"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Checking images."}]},
                {"type": "function_call", "call_id": "call_0", "name": "view_image", "arguments": "{\"path\":\"a.png\"}"},
                {"type": "function_call", "call_id": "call_1", "name": "view_image", "arguments": "{\"path\":\"b.png\"}"},
                {"type": "function_call", "call_id": "call_2", "name": "view_image", "arguments": "{\"path\":\"c.png\"}"},
                {"type": "function_call_output", "call_id": "call_0", "output": [{"type": "input_image", "image_url": png}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "<image_resize_notice>\nImage 1 was resized.\n</image_resize_notice>"}]},
                {"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_image", "image_url": png}]},
                {"type": "function_call_output", "call_id": "call_2", "output": [{"type": "input_image", "image_url": png}]}
            ]
        });

        let result = responses_to_chat_completions(input.clone()).unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(
            chat_message_roles(&result),
            vec![
                "user",
                "assistant",
                "tool",
                "tool",
                "tool",
                "user",
                "system"
            ]
        );
        assert_eq!(messages[1]["content"], "Checking images.");
        assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 3);
        assert_eq!(messages[2]["tool_call_id"], "call_0");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[4]["tool_call_id"], "call_2");
        // All three images follow the run in one user message.
        let media = messages[5]["content"].as_array().unwrap();
        assert_eq!(
            media
                .iter()
                .filter(|part| part["type"] == "image_url")
                .count(),
            3
        );
        assert!(messages[6]["content"]
            .as_str()
            .unwrap()
            .contains("image_resize_notice"));
        assert!(!messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|text| text.contains(ORPHAN_TOOL_OUTPUT_MARKER)
                || text == MISSING_TOOL_RESULT_PLACEHOLDER)));

        // MiniMax still gets every system message collapsed to the head.
        let minimax = responses_to_chat_completions_with_reasoning_for_upstream(
            input,
            None,
            "https://api.minimax.io/v1/chat/completions",
        )
        .unwrap();
        assert_eq!(
            chat_message_roles(&minimax),
            vec![
                "system",
                "user",
                "assistant",
                "tool",
                "tool",
                "tool",
                "user"
            ]
        );
    }

    #[test]
    fn developer_notice_between_call_and_output_keeps_commentary_merge() {
        let result = responses_to_chat_completions(json!({
            "model": "deepseek-flash",
            "input": [
                {"type": "message", "role": "user", "content": "look"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Checking the image."}]},
                {"type": "function_call", "call_id": "call_0", "name": "view_image", "arguments": "{}"},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "<image_resize_notice>resized</image_resize_notice>"}]},
                {"type": "function_call_output", "call_id": "call_0", "output": "ok"},
                {"type": "message", "role": "user", "content": "next"}
            ]
        }))
        .unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(
            chat_message_roles(&result),
            vec!["user", "assistant", "tool", "system", "user"]
        );
        assert_eq!(messages[1]["content"], "Checking the image.");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_0");
        assert_eq!(messages[2]["tool_call_id"], "call_0");
        assert_eq!(messages[2]["content"], "ok");
        assert_eq!(
            messages[3]["content"],
            "<image_resize_notice>resized</image_resize_notice>"
        );
    }

    #[test]
    fn gemini_request_coerces_non_string_tool_enums_and_other_models_keep_them() {
        let input = |model: &str| {
            json!({
                "model": model,
                "input": "hi",
                "tools": [{
                    "type": "function",
                    "name": "set",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "enabled": {"type": "boolean", "enum": [true, false]},
                            "mode": {"type": "string", "enum": ["a", 1]}
                        }
                    }
                }]
            })
        };

        let result = responses_to_chat_completions(input("google/gemini-2.5-pro")).unwrap();
        let properties = &result["tools"][0]["function"]["parameters"]["properties"];
        assert!(properties["enabled"].get("enum").is_none(), "{properties}");
        assert_eq!(properties["enabled"]["type"], "boolean");
        assert_eq!(properties["mode"]["enum"], json!(["a", "1"]));

        let result = responses_to_chat_completions(input("gpt-4.1")).unwrap();
        let properties = &result["tools"][0]["function"]["parameters"]["properties"];
        assert_eq!(properties["enabled"]["enum"], json!([true, false]));
        assert_eq!(properties["mode"]["enum"], json!(["a", 1]));
    }

    #[test]
    fn gemini_request_keeps_signatures_and_fills_only_missing_current_turn_ones() {
        let signature = json!({"google": {"thought_signature": "sig-real"}});
        let input = |model: &str| {
            json!({
                "model": model,
                "input": [
                    {"type": "message", "role": "user", "content": "old"},
                    {"type": "function_call", "call_id": "call_old", "name": "f", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "call_old", "output": "x"},
                    {"type": "message", "role": "user", "content": "now"},
                    {"type": "custom_tool_call", "call_id": "call_1", "name": "apply_patch", "input": "p", "extra_content": signature},
                    {"type": "custom_tool_call_output", "call_id": "call_1", "output": "ok"},
                    {"type": "function_call", "call_id": "call_2", "name": "f", "arguments": "{}"},
                    {"type": "function_call", "call_id": "call_3", "name": "f", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "call_2", "output": "a"},
                    {"type": "function_call_output", "call_id": "call_3", "output": "b"}
                ]
            })
        };

        let result = responses_to_chat_completions(input("google/gemini-3-flash")).unwrap();
        let assistants: Vec<&Value> = result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 3);
        assert!(assistants[0]["tool_calls"][0]
            .get("extra_content")
            .is_none());
        assert_eq!(assistants[1]["tool_calls"][0]["extra_content"], signature);
        assert_eq!(
            assistants[2]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "skip_thought_signature_validator"
        );
        assert!(assistants[2]["tool_calls"][1]
            .get("extra_content")
            .is_none());

        // Other models only get the pass-through, never the placeholder.
        let result = responses_to_chat_completions(input("gemini-2.5-pro")).unwrap();
        let calls: Vec<&Value> = result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["tool_calls"].as_array())
            .flatten()
            .collect();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[1]["extra_content"], signature);
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.get("extra_content").is_some())
                .count(),
            1
        );
    }

    // Adapted from BigPizzaV3/CodexPlusPlus dbd6b30
    #[test]
    fn agent_message_plaintext_payload_is_forwarded_after_its_header() {
        let result = responses_to_chat_completions(json!({
            "model": "deepseek-v4-flash",
            "input": [{
                "type": "agent_message",
                "author": "/root/orchestrator",
                "recipient": "/root/worker",
                "content": [
                    {"type": "input_text", "text": "Message Type: NEW_TASK\nTask name: /root/worker\nPayload:\n"},
                    {"type": "encrypted_content", "encrypted_content": "请审查 a.rs 并给出结论"}
                ]
            }]
        }))
        .unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        let content = messages[0]["content"].as_str().unwrap();
        let header = content.find("Payload:").unwrap();
        let payload = content.find("请审查 a.rs 并给出结论").unwrap();
        assert!(payload > header, "{content}");
    }

    #[test]
    fn encrypted_content_parts_that_cannot_be_read_refuse_the_request() {
        let opaque = "BU6X4ClyuwRNlt8ocboDTJXeJ3C5AkuU3SZvuAFKk9wlbrcASZLbJG22_0iR2iNs";
        for item in [
            // Ciphertext (base64url) inside the confirmed shape.
            json!({"type": "agent_message", "content": [
                {"type": "input_text", "text": "Message Type: NEW_TASK Payload:"},
                {"type": "encrypted_content", "encrypted_content": opaque}
            ]}),
            // No `Payload:` header.
            json!({"type": "agent_message", "content": [
                {"type": "encrypted_content", "encrypted_content": opaque}
            ]}),
            // Object-shaped content.
            json!({"type": "agent_message", "content": {
                "type": "encrypted_content", "encrypted_content": opaque
            }}),
            // Empty payload.
            json!({"type": "agent_message", "content": [
                {"type": "input_text", "text": "Payload:"},
                {"type": "encrypted_content", "encrypted_content": "  "}
            ]}),
        ] {
            let error = responses_to_chat_completions(json!({
                "model": "deepseek-v4-flash",
                "input": [{"role": "user", "content": "hi"}, item]
            }))
            .expect_err("unreadable encrypted_content must not be dropped silently");
            match error {
                ProxyError::InvalidRequest(message) => {
                    assert_eq!(message, CODEX_AGENT_MESSAGE_ENCRYPTED_UNSUPPORTED);
                    assert!(!message.contains(opaque));
                }
                other => panic!("expected InvalidRequest, got {other:?}"),
            }
        }

        // Other items keep their previous handling: the unknown part is
        // dropped, the request is not refused.
        assert!(responses_to_chat_completions(json!({
            "model": "deepseek-v4-flash",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "Payload:"},
                {"type": "encrypted_content", "text": opaque}
            ]}]
        }))
        .is_ok());

        // A reasoning item's encrypted_content field is not a content part.
        assert!(responses_to_chat_completions(json!({
            "model": "deepseek-v4-flash",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "reasoning", "summary": [], "encrypted_content": opaque},
                {"type": "message", "role": "assistant", "content": "done"}
            ]
        }))
        .is_ok());
    }

    #[test]
    fn system_message_outside_a_tool_run_keeps_its_position() {
        let result = responses_to_chat_completions(json!({
            "model": "deepseek-flash",
            "input": [
                {"type": "function_call", "call_id": "call_0", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_0", "output": "ok"},
                {"type": "message", "role": "assistant", "content": "done"},
                {"type": "message", "role": "developer", "content": "D1"},
                {"type": "message", "role": "user", "content": "U1"}
            ]
        }))
        .unwrap();
        assert_eq!(
            chat_message_roles(&result),
            vec!["assistant", "tool", "assistant", "system", "user"]
        );
        assert_eq!(result["messages"][3]["content"], "D1");
    }

    #[test]
    fn collapse_system_messages_preserves_non_system_order() {
        let input = vec![
            json!({"role": "system", "content": "S1"}),
            json!({"role": "user", "content": "U1"}),
            json!({"role": "assistant", "content": "A1"}),
            json!({"role": "system", "content": "S2"}),
            json!({"role": "user", "content": "U2"}),
        ];
        let out = collapse_system_messages_to_head(input);

        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[0]["content"], "S1");
        assert_eq!(out[1]["content"], "U1");
        assert_eq!(out[2]["content"], "A1");
        assert_eq!(out[3]["role"], "user");
        assert_eq!(out[3]["content"], "S2");
        assert_eq!(out[4]["content"], "U2");
    }

    #[test]
    fn collapse_system_messages_hoists_mid_system_not_followed_by_user() {
        let input = vec![
            json!({"role": "system", "content": "S1"}),
            json!({"role": "user", "content": "U1"}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c0", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "system", "content": "Notice"}),
            json!({"role": "tool", "tool_call_id": "c0", "content": "ok"}),
        ];
        let out = collapse_system_messages_to_head(input);

        let roles: Vec<&str> = out.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool"]);
        assert_eq!(out[0]["content"], "S1\n\nNotice");
    }

    #[test]
    fn responses_request_to_chat_passes_reasoning_content_back_to_assistant_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Need to inspect the repo."}
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "I will check the files."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I will check the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Need to inspect the repo."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_previous_assistant() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "I checked the files."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "The answer came from README."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I checked the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "The answer came from README."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_embedded_assistant_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "I need to preserve thinking history.",
                    "content": "Done."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "I need to preserve thinking history."
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_trailing_reasoning_after_embedded_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "Embedded thought.",
                    "content": "Done."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Trailing thought."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Embedded thought.\n\nTrailing thought."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_recovers_reasoning_from_function_call_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}",
                    "reasoning_content": "Need to read a file."
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_injects_placeholder_reasoning_for_bare_tool_call() {
        // 历史恢复 miss 时，带 tool_calls 的 assistant 消息没有任何可用 reasoning，
        // 必须补占位，否则 kimi/Moonshot thinking 模型会拒绝整个请求。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "tool call");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_forward_to_following_assistant() {
        // 回归：reasoning 必须前向附挂到其后的 assistant 消息，不得回溯拼进
        // 上一条 assistant。此前多轮序列 [r1, m1, r2, m2] 中 r2 会被拼到 m1
        // 尾部、 m2 丢失 reasoning_content，思考型模型（kimi 等）因此中途"断片"。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "first thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "First answer."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "second thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Second answer."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "First answer.");
        assert_eq!(messages[0]["reasoning_content"], "first thought");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "Second answer.");
        assert_eq!(messages[1]["reasoning_content"], "second thought");
        assert_eq!(messages[2]["role"], "user");
        assert!(messages[2].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_reasoning_on_final_answer_after_tool_call() {
        // 回归（Kimi 契约）：[reasoning, function_call, output, reasoning, message]
        // 最后一个纯文本 assistant 必须保留自己的 reasoning_content，且该 reasoning
        // 不得被回溯拼进前面的 tool-call 消息（否则上游历史里 tool-call 消息的思考
        // 被污染、最终答复消息反而没有 reasoning_content）。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need to read a file"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "now I can answer"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "The file says hello."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to read a file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "The file says hello.");
        assert_eq!(messages[2]["reasoning_content"], "now I can answer");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_converts_tool_output_image_instead_of_stringifying() {
        // Regression for the tool-output image blowup (CodexPlusPlus #1996):
        // a `function_call_output.output` array containing an `input_image`
        // part (e.g. a browser/computer-use tool's screenshot) must produce
        // a real `image_url` content part, not a JSON-stringified blob with
        // the base64 payload tokenized as literal text.
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "screenshot",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": [
                        {"type": "output_text", "text": "captured"},
                        {"type": "input_image", "image_url": "data:image/png;base64,abc123"}
                    ]
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        // Chat tool messages are text-only: the text stays with the result and
        // the image moves to a user message right after it.
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        let tool_text = messages[1]["content"].as_str().expect("text content");
        assert!(tool_text.starts_with("captured"));
        assert!(tool_text.contains(TOOL_RESULT_MEDIA_MOVED_MARKER));
        assert_eq!(messages[2]["role"], "user");
        let content = messages[2]["content"].as_array().expect("array content");
        assert_eq!(content[0]["type"], "text");
        assert!(content[0]["text"].as_str().unwrap().contains("call_1"));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/png;base64,abc123"
        );
        // The whole point: the base64 payload must not appear as literal
        // text anywhere in the request (that's the multi-million-token blowup).
        let as_text = serde_json::to_string(messages).unwrap();
        assert_eq!(as_text.matches("base64,abc123").count(), 1);
    }

    #[test]
    fn responses_request_to_chat_emits_tool_media_after_the_whole_result_run() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "function_call", "call_id": "call_1", "name": "shot", "arguments": "{}"},
                {"type": "function_call", "call_id": "call_2", "name": "read", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": [
                    {"type": "input_image", "image_url": {"url": "https://example.com/a.png", "detail": "original"}}
                ]},
                {"type": "function_call_output", "call_id": "call_2", "output": "text"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user", "user"]);
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        let media = messages[3]["content"].as_array().unwrap();
        assert_eq!(media[1]["image_url"]["url"], "https://example.com/a.png");
        // Responses-only `original` detail is downgraded for Chat gateways.
        assert_eq!(media[1]["image_url"]["detail"], "auto");
        assert_eq!(messages[4]["content"], "next");
    }

    // Unpaired tool results. Adapted from farion1231/cc-switch 9055dd37 (MIT):
    // strict Chat upstreams reject a `role:"tool"` message that answers no
    // preceding tool call, so these must arrive as marked user messages.

    fn chat_messages_for(input: Value) -> Vec<Value> {
        let result =
            responses_to_chat_completions(json!({"model": "gpt-5.4", "input": input})).unwrap();
        result["messages"].as_array().expect("messages").clone()
    }

    fn chat_roles(messages: &[Value]) -> Vec<&str> {
        messages
            .iter()
            .map(|message| message["role"].as_str().unwrap_or_default())
            .collect()
    }

    #[test]
    fn orphan_tool_output_without_call_id_becomes_marked_user_message() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call_output", "output": "delegation-result"}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "user"]);
        assert_eq!(
            messages[1]["content"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER}\ndelegation-result")
        );
        assert!(messages
            .iter()
            .all(|message| message.get("tool_call_id").is_none()));
    }

    #[test]
    fn orphan_tool_output_with_unknown_call_id_keeps_the_id() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call_output", "call_id": "call_missing", "output": "stale-result"}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "user"]);
        assert_eq!(
            messages[1]["content"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER} (call_id: call_missing)\nstale-result")
        );
    }

    #[test]
    fn paired_tool_output_stays_a_tool_message() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_pair_1", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_pair_1", "output": "tool-result"}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "assistant", "tool"]);
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_pair_1");
        assert_eq!(messages[2]["tool_call_id"], "call_pair_1");
        assert_eq!(messages[2]["content"], "tool-result");
    }

    #[test]
    fn extra_tool_output_without_call_becomes_user_message() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_a", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"},
            {"type": "function_call_output", "call_id": "call_b", "output": "orphan-b"}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "assistant", "tool", "user"]);
        assert_eq!(messages[2]["tool_call_id"], "call_a");
        assert_eq!(
            messages[3]["content"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER} (call_id: call_b)\norphan-b")
        );
    }

    #[test]
    fn desktop_delegation_receipt_becomes_user_message() {
        // First turn of a thread created by the Codex desktop app: the
        // create_thread receipt arrives with `call_id: null` and no call.
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "environment-context"}]},
            {
                "type": "function_call_output",
                "name": "create_thread",
                "namespace": "codex_app",
                "call_id": null,
                "output": "<codex_delegation>...</codex_delegation>"
            }
        ]));

        assert_eq!(chat_roles(&messages), ["user", "user"]);
        assert_eq!(
            messages[1]["content"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER}\n<codex_delegation>...</codex_delegation>")
        );
    }

    /// Every `tool` message must sit in the run of tool messages directly after
    /// the assistant message whose `tool_calls` holds its id, at most once.
    fn assert_valid_chat_tool_sequence(messages: &[Value]) {
        let mut open: Option<Vec<String>> = None;
        let mut answered: Vec<String> = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            match message["role"].as_str().unwrap_or_default() {
                "tool" => {
                    let id = message["tool_call_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let calls = open
                        .as_ref()
                        .unwrap_or_else(|| panic!("tool message {index} has no open call turn"));
                    assert!(
                        calls.contains(&id),
                        "tool message {index} answers {id} out of turn"
                    );
                    assert!(!answered.contains(&id), "tool message {index} repeats {id}");
                    answered.push(id);
                }
                role => {
                    open = (role == "assistant")
                        .then(|| message["tool_calls"].as_array())
                        .flatten()
                        .map(|calls| {
                            calls
                                .iter()
                                .map(|call| call["id"].as_str().unwrap_or_default().to_string())
                                .collect()
                        });
                    answered.clear();
                }
            }
        }
    }

    #[test]
    fn tool_output_after_an_intervening_user_message_stays_paired() {
        let messages = chat_messages_for(json!([
            {"type": "function_call", "call_id": "call_a", "name": "read", "arguments": "{}"},
            {"role": "user", "content": [{"type": "input_text", "text": "still there?"}]},
            {"type": "function_call_output", "call_id": "call_a", "output": "late-a"}
        ]));

        assert_valid_chat_tool_sequence(&messages);
        assert_eq!(chat_roles(&messages), ["assistant", "tool", "user"]);
        assert_eq!(messages[1]["tool_call_id"], "call_a");
        assert_eq!(messages[1]["content"], "late-a");
        assert!(messages[2]["content"].to_string().contains("still there?"));
    }

    #[test]
    fn late_output_does_not_move_a_user_message_past_an_assistant_reply() {
        let input = json!([
            {"type":"function_call","call_id":"a","name":"read","arguments":"{}"},
            {"role":"user","content":"update"},
            {"type":"message","role":"assistant","content":"answer"},
            {"type":"function_call_output","call_id":"a","output":"late"}
        ]);
        let items = input.as_array().unwrap();
        assert_eq!(chat_input_order(items), items.iter().collect::<Vec<_>>());
        let messages = chat_messages_for(input);
        assert_valid_chat_tool_sequence(&messages);
        assert_eq!(
            chat_roles(&messages),
            ["assistant", "tool", "user", "assistant", "user"]
        );
        assert_eq!(messages[1]["content"], MISSING_TOOL_RESULT_PLACEHOLDER);
        assert_eq!(messages[2]["content"], "update");
        assert_eq!(messages[3]["content"], "answer");
        assert!(messages[4]["content"]
            .as_str()
            .unwrap()
            .contains(ORPHAN_TOOL_OUTPUT_MARKER));
    }

    #[test]
    fn duplicated_tool_output_is_sent_once() {
        let messages = chat_messages_for(json!([
            {"type": "function_call", "call_id": "call_a", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"},
            {"role": "user", "content": [{"type": "input_text", "text": "next"}]},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"}
        ]));

        assert_valid_chat_tool_sequence(&messages);
        assert_eq!(chat_roles(&messages), ["assistant", "tool", "user"]);
        assert_eq!(messages[1]["content"], "ok-a");
    }

    #[test]
    fn a_call_id_reused_in_a_later_turn_keeps_its_result() {
        let messages = chat_messages_for(json!([
            {"type": "function_call", "call_id": "call_0", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_0", "output": "first"},
            {"role": "user", "content": [{"type": "input_text", "text": "again"}]},
            {"type": "function_call", "call_id": "call_0", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_0", "output": "second"},
            {"type": "function_call_output", "call_id": "call_0", "output": "second"}
        ]));

        assert_valid_chat_tool_sequence(&messages);
        assert_eq!(
            chat_roles(&messages),
            ["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[1]["content"], "first");
        assert_eq!(messages[4]["content"], "second");
    }

    #[test]
    fn tool_output_for_an_earlier_call_turn_becomes_an_orphan() {
        let messages = chat_messages_for(json!([
            {"type": "function_call", "call_id": "call_a", "name": "read", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_b", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "next step"}]},
            {"type": "function_call", "call_id": "call_c", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_b", "output": "late-b"},
            {"type": "function_call_output", "call_id": "call_c", "output": "ok-c"}
        ]));

        assert_valid_chat_tool_sequence(&messages);
        assert_eq!(
            chat_roles(&messages),
            ["assistant", "tool", "tool", "assistant", "tool", "user"]
        );
        assert_eq!(messages[1]["tool_call_id"], "call_a");
        assert_eq!(messages[2]["tool_call_id"], "call_b");
        assert_eq!(messages[2]["content"], MISSING_TOOL_RESULT_PLACEHOLDER);
        assert_eq!(messages[4]["tool_call_id"], "call_c");
        assert_eq!(
            messages[5]["content"],
            format!(
                "{ORPHAN_TOOL_OUTPUT_MARKER} (call_id: call_b)
late-b"
            )
        );
    }

    #[test]
    fn orphan_tool_output_keeps_media_as_parts() {
        let image = "data:image/png;base64,iVBORw0KGgo=";
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "custom_tool_call_output", "call_id": "", "output": [
                {"type": "input_text", "text": "screenshot follows"},
                {"type": "input_image", "image_url": image}
            ]}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "user"]);
        let parts = messages[1]["content"]
            .as_array()
            .expect("orphan media stays in content parts");
        assert_eq!(
            parts[0]["text"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER}\nscreenshot follows")
        );
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], image);
        // The image travels once, as an image part, never as base64 text.
        let serialized = serde_json::to_string(&messages).unwrap();
        assert_eq!(serialized.matches(image).count(), 1);
    }

    #[test]
    fn user_update_inside_parallel_calls_follows_the_last_result() {
        let messages = chat_messages_for(json!([
            {"role":"user","content":"start"},
            {"type":"function_call","call_id":"a","name":"lookup","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"lookup","arguments":"{}"},
            {"type":"function_call_output","call_id":"a","output":"first"},
            {"type":"message","role":"user","content":"update"},
            {"type":"function_call_output","call_id":"b","output":"second"}
        ]));
        assert_eq!(
            chat_roles(&messages),
            ["user", "assistant", "tool", "tool", "user"]
        );
        assert_eq!(messages[3]["tool_call_id"], "b");
        assert_eq!(messages[4]["content"], "update");
    }

    #[test]
    fn user_deferral_respects_reused_ids_notices_and_compaction_boundaries() {
        let input = json!([
            {"type":"function_call","call_id":"a"},
            {"role":"user","content":"earlier"},
            {"type":"custom_tool_call","id":"a"},
            {"role":"user","content":"update"},
            {"role":"developer","content":"notice"},
            {"type":"custom_tool_call_output","call_id":"a"},
            {"type":"function_call","call_id":"b"},
            {"role":"user","content":"before compaction"},
            {"type":"compaction","encrypted_content":"value"},
            {"type":"function_call_output","call_id":"b"}
        ]);
        let items = input.as_array().unwrap();
        assert_eq!(
            chat_input_order(items),
            [0, 1, 2, 5, 3, 4, 6, 7, 8, 9].map(|n| &items[n])
        );
    }

    #[test]
    fn orphan_between_parallel_tool_outputs_waits_for_the_run_to_end() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_a", "name": "read", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_b", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_a", "output": "ok-a"},
            {"type": "tool_search_output", "call_id": "call_orphan", "output": "orphan-in-middle"},
            {"type": "function_call_output", "call_id": "call_b", "output": "ok-b"}
        ]));

        assert_eq!(
            chat_roles(&messages),
            ["user", "assistant", "tool", "tool", "user"]
        );
        assert_eq!(messages[2]["tool_call_id"], "call_a");
        assert_eq!(messages[3]["tool_call_id"], "call_b");
        assert!(messages[4]["content"]
            .as_str()
            .unwrap()
            .contains("orphan-in-middle"));
    }

    #[test]
    fn orphan_follows_media_moved_out_of_paired_results() {
        let messages = chat_messages_for(json!([
            {"type": "function_call", "call_id": "call_shot", "name": "shot", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_shot", "output": [
                {"type": "input_image", "image_url": "https://example.com/a.png"}
            ]},
            {"type": "function_call_output", "output": "receipt"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
        ]));

        assert_eq!(
            chat_roles(&messages),
            ["assistant", "tool", "user", "user", "user"]
        );
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(TOOL_RESULT_MEDIA_MOVED_MARKER));
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "https://example.com/a.png"
        );
        assert_eq!(
            messages[3]["content"],
            format!("{ORPHAN_TOOL_OUTPUT_MARKER}\nreceipt")
        );
        assert_eq!(messages[4]["content"], "next");
    }

    #[test]
    fn orphan_keeps_trailing_reasoning_on_the_previous_assistant() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "commentary"}]},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "trailing-before-orphan"}]},
            {"type": "function_call_output", "output": "orphan-payload"},
            {"role": "user", "content": [{"type": "input_text", "text": "next"}]}
        ]));

        assert_eq!(chat_roles(&messages), ["user", "assistant", "user", "user"]);
        assert_eq!(messages[1]["reasoning_content"], "trailing-before-orphan");
        assert!(messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("orphan-payload"));
        assert_eq!(messages[3]["content"], "next");
    }

    #[test]
    fn orphan_does_not_divert_reasoning_from_the_next_tool_call() {
        let messages = chat_messages_for(json!([
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "commentary"}]},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "think-before-call"}]},
            {"type": "function_call_output", "output": "orphan-payload"},
            {"type": "function_call", "call_id": "call_next", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_next", "output": "next-result"}
        ]));

        assert_eq!(
            chat_roles(&messages),
            ["user", "assistant", "user", "assistant", "tool"]
        );
        assert!(messages[1].get("reasoning_content").is_none());
        assert_eq!(messages[3]["reasoning_content"], "think-before-call");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_next");
        assert_eq!(messages[4]["tool_call_id"], "call_next");
    }

    #[test]
    fn chat_image_detail_original_is_downgraded_but_others_kept() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": {"url": "https://example.com/a.png", "detail": "original"}},
                {"type": "input_image", "image_url": {"url": "https://example.com/b.png", "detail": "high"}}
            ]}]
        });
        let result = responses_to_chat_completions(input).unwrap();
        let parts = result["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["image_url"]["detail"], "auto");
        assert_eq!(parts[1]["image_url"]["detail"], "high");

        let chat_shaped = structured_tool_output(&json!({
            "type": "image_url",
            "image_url": {"url": "https://example.com/c.png", "detail": "original"}
        }))
        .unwrap();
        assert_eq!(chat_shaped[0]["image_url"]["detail"], "auto");
    }

    #[test]
    fn responses_request_to_chat_keeps_multiple_tool_calls_adjacent_to_outputs() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call",
                    "call_id": "call_2",
                    "name": "list_files",
                    "arguments": "{\"path\":\"src\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_2",
                    "output": ["main.rs", "lib.rs"]
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert_eq!(messages[2]["content"], "[\"main.rs\",\"lib.rs\"]");
        assert_eq!(messages[3]["role"], "user");
    }

    #[test]
    fn responses_request_to_chat_canonicalizes_json_string_tool_payloads() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{ \"b\": 2, \"a\": 1 }"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{ \"z\": true, \"a\": [2, 1] }"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"a":1,"b":2}"#
        );
        assert_eq!(messages[1]["content"], r#"{"a":[2,1],"z":true}"#);
    }

    #[test]
    fn responses_request_to_chat_preserves_plain_text_tool_output() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "not json"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "plain text result"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        // Invalid replayed arguments are wrapped like the Anthropic bridge does,
        // so strict Chat gateways still accept the history.
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"__raw_arguments":"not json"}"#
        );
        assert_eq!(messages[1]["content"], "plain text result");
    }

    #[test]
    fn responses_request_to_chat_wraps_truncated_and_bare_tool_arguments() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "function_call", "call_id": "c1", "name": "write_file", "arguments": "{\"path\":\"a.txt\",\"content\":\"hel"},
                {"type": "function_call", "call_id": "c2", "name": "count", "arguments": "42"},
                {"type": "function_call", "call_id": "c3", "name": "noop", "arguments": ""},
                {"type": "function_call", "call_id": "c4", "name": "read", "arguments": "{ \"b\": 1, \"a\": 2 }"},
                {"type": "function_call_output", "call_id": "c1", "output": "error"},
                {"type": "function_call_output", "call_id": "c2", "output": "ok"},
                {"type": "function_call_output", "call_id": "c3", "output": "ok"},
                {"type": "function_call_output", "call_id": "c4", "output": "ok"}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let calls = result["messages"][0]["tool_calls"].as_array().unwrap();
        let args: Vec<Value> = calls
            .iter()
            .map(|call| {
                serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap()
            })
            .collect();

        // Every replayed argument string is a JSON object again.
        assert_eq!(
            args[0],
            json!({"__raw_arguments": "{\"path\":\"a.txt\",\"content\":\"hel"})
        );
        assert_eq!(args[1], json!({"__raw_arguments": 42}));
        assert_eq!(args[2], json!({}));
        assert_eq!(calls[3]["function"]["arguments"], r#"{"a":2,"b":1}"#);
    }

    #[test]
    fn chat_response_to_responses_maps_text_tool_calls_and_usage() {
        let input = json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "I should check the weather before answering.",
                    "content": "Let me check.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Tokyo\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 2}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["id"], "resp_chatcmpl_1");
        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should check the weather before answering."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "Let me check.");
        assert_eq!(result["output"][2]["type"], "function_call");
        assert_eq!(result["output"][2]["call_id"], "call_1");
        assert_eq!(
            result["output"][2]["reasoning_content"],
            "I should check the weather before answering."
        );
        assert_eq!(result["usage"]["input_tokens"], 10);
        assert_eq!(result["usage"]["output_tokens"], 5);
        assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 3);
        assert_eq!(
            result["usage"]["input_tokens_details"]["cache_write_tokens"],
            2
        );
    }

    #[test]
    fn chat_response_to_responses_restores_loaded_namespace_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "description": "Find and reference emails from your inbox.",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail for emails matching a query.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"},
                                "label_ids": {"type": "array", "items": {"type": "string"}},
                                "max_results": {"type": "integer"}
                            }
                        }
                    }]
                }]
            }]
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_gmail",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_gmail",
                        "type": "function",
                        "function": {
                            "name": "mcp__codex_apps__gmail___search_emails",
                            "arguments": "{\"query\":\"-in:spam -in:trash\",\"label_ids\":[\"UNREAD\"],\"max_results\":5}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_gmail");
        assert_eq!(result["output"][0]["namespace"], "mcp__codex_apps__gmail");
        assert_eq!(result["output"][0]["name"], "_search_emails");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"label_ids":["UNREAD"],"max_results":5,"query":"-in:spam -in:trash"}"#
        );
    }

    #[test]
    fn chat_response_to_responses_restores_tool_search_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Find tools."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_tool_search",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_tool_search_1",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"Gmail search emails\",\"limit\":10}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "tool_search_call");
        assert_eq!(result["output"][0]["call_id"], "call_tool_search_1");
        assert_eq!(result["output"][0]["execution"], "client");
        assert_eq!(
            result["output"][0]["arguments"]["query"],
            "Gmail search emails"
        );
        assert_eq!(result["output"][0]["arguments"]["limit"], 10);
    }

    #[test]
    fn responses_lite_custom_tools_round_trip_with_mixed_history() {
        let request = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"additional_tools","role":"developer","tools":[{
                    "type":"namespace","name":"functions","tools":[
                        {"type":"custom","name":"apply_patch","description":"Edit files."},
                        {"type":"function","name":"wait","parameters":{"type":"object"}}
                    ]
                }]},
                {"role":"user","content":"Edit."},
                {"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"sample"},
                {"type":"custom_tool_call_output","call_id":"c1","output":"ok"}
            ],
            "tool_choice":{"type":"custom","name":"apply_patch"}
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = responses_to_chat_completions(request).unwrap();
        assert_eq!(
            chat_tool_names(&chat),
            ["functions__apply_patch", "functions__wait"]
        );
        assert_eq!(
            chat["tool_choice"]["function"]["name"],
            "functions__apply_patch"
        );
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            "functions__apply_patch"
        );
        for name in ["functions__apply_patch", "apply_patch"] {
            let result = chat_completion_to_response_with_context(json!({
                "id": "r1", "model": "m",
                "choices": [{"message":{"role":"assistant","tool_calls":[{
                    "id":"c2","type":"function","function":{"name":name,"arguments":r#"{"input":"sample"}"#}
                }]}, "finish_reason":"tool_calls"}]
            }), &context).unwrap();
            let call = &result["output"][0];
            assert_eq!(call["type"], "custom_tool_call");
            assert_eq!(call["name"], "apply_patch");
            assert_eq!(call["namespace"], "functions");
            assert_eq!(call["input"], "sample");
        }
    }

    #[test]
    fn custom_tool_selection_preserves_explicit_and_default_namespaces() {
        let request = json!({
            "model":"m",
            "tools":[
                {"type":"custom","name":"edit"},
                {"type":"namespace","name":"workspace","children":[{"type":"custom","name":"edit"}]}
            ],
            "tool_choice":{"type":"allowed_tools","mode":"required","tools":[
                {"type":"custom","namespace":"workspace","name":"edit"}
            ]},
            "input":[
                {"role":"user","content":"Edit."},
                {"type":"custom_tool_call","call_id":"c1","namespace":"functions","name":"edit","input":"a"},
                {"type":"custom_tool_call_output","call_id":"c1","output":"ok"}
            ]
        });
        let chat = responses_to_chat_completions(request).unwrap();
        assert_eq!(chat_tool_names(&chat), ["workspace__edit"]);
        assert_eq!(chat["tool_choice"]["function"]["name"], "workspace__edit");
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            "edit"
        );
    }

    #[test]
    fn chat_response_to_responses_restores_custom_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "input": "Patch it."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_custom",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "custom_tool_call");
        assert_eq!(result["output"][0]["id"], "ctc_call_patch");
        assert_eq!(result["output"][0]["call_id"], "call_patch");
        assert_eq!(result["output"][0]["name"], "apply_patch");
        assert_eq!(
            result["output"][0]["input"],
            "*** Begin Patch\n*** End Patch"
        );
    }

    #[test]
    fn chat_response_to_responses_canonicalizes_json_string_tool_arguments() {
        let input = json!({
            "id": "chatcmpl_args",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "lookup",
                            "arguments": "{ \"b\": 2, \"a\": 1 }"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["arguments"], r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn chat_response_to_responses_splits_inline_think_content() {
        let input = json!({
            "id": "chatcmpl_think",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<think>\nI should answer with pong.\n</think>\n\npong"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 20,
                "total_tokens": 30,
                "completion_tokens_details": {"reasoning_tokens": 18}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should answer with pong."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "pong");
        assert_eq!(
            result["usage"]["output_tokens_details"]["reasoning_tokens"],
            18
        );
    }

    #[test]
    fn chat_response_length_maps_to_incomplete_response() {
        let input = json!({
            "id": "chatcmpl_2",
            "model": "gpt-5.4",
            "choices": [{
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_standard_openai_shape() {
        let input = json!({
            "error": {
                "message": "Invalid API key",
                "type": "invalid_request_error",
                "code": "invalid_api_key",
                "param": "api_key"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Invalid API key");
        assert_eq!(result["error"]["type"], "invalid_request_error");
        assert_eq!(result["error"]["code"], "invalid_api_key");
        assert_eq!(result["error"]["param"], "api_key");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_minimax_base_resp() {
        // MiniMax 把错误塞在 base_resp 里，code 是数字而不是字符串
        let input = json!({
            "base_resp": {
                "status_code": 2013,
                "status_msg": "invalid params, chat content has invalid message role: system"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(
            result["error"]["message"],
            "invalid params, chat content has invalid message role: system"
        );
        assert_eq!(result["error"]["code"], 2013);
        // type 没有显式给出，应该回落到 upstream_error
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_handles_plain_text_body() {
        let input = json!("Upstream timeout");

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Upstream timeout");
        assert_eq!(result["error"]["type"], "upstream_error");
        assert!(result["error"]["code"].is_null());
        assert!(result["error"]["param"].is_null());
    }

    #[test]
    fn chat_error_to_response_error_handles_missing_body() {
        let result = chat_error_to_response_error(None);

        assert_eq!(
            result["error"]["message"],
            "Upstream returned an empty error response"
        );
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_completion_to_response_unwraps_data_envelope() {
        let result = chat_completion_to_response(json!({
            "success": true,
            "data": {
                "id": "chatcmpl-wrapped",
                "model": "relay/deepseek",
                "choices": [{
                    "message": {"role": "assistant", "content": "OK"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
            }
        }))
        .unwrap();
        assert_eq!(result["model"], "relay/deepseek");
        let text = result["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "message")
            .unwrap()["content"][0]["text"]
            .clone();
        assert_eq!(text, "OK");
        assert!(chat_completion_to_response(json!({"data": {"text": "x"}})).is_err());
    }

    #[test]
    fn chat_error_to_response_error_unwraps_gemini_array_body() {
        let input = json!([{"error": {
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "message": "Invalid JSON payload received."
        }}]);
        let result = chat_error_to_response_error(Some(&input));
        assert_eq!(result["error"]["message"], "Invalid JSON payload received.");
        assert_eq!(result["error"]["code"], 400);

        // 多元素数组或元素不带 error 对象：不猜，整段序列化回消息里。
        for input in [
            json!([{"error": {"message": "a"}}, {"error": {"message": "b"}}]),
            json!([{"message": "plain"}]),
        ] {
            let result = chat_error_to_response_error(Some(&input));
            assert_eq!(
                result["error"]["message"],
                serde_json::to_string(&input).unwrap(),
                "{input}"
            );
        }
    }

    #[test]
    fn chat_error_to_response_error_marks_gemini_input_overflow() {
        let message = "The input token count exceeds the maximum number of tokens allowed 1048576.";
        for input in [
            json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "message": message}}),
            json!({"error": {"type": "invalid_request_error", "message": message}}),
            json!({"detail": message}),
            json!(message),
        ] {
            let result = chat_error_to_response_error(Some(&input));
            assert_eq!(
                result["error"]["code"], "context_length_exceeded",
                "{input}"
            );
            assert_eq!(result["error"]["message"], message);
        }

        // Other limits keep the upstream code: compaction cannot fix them.
        let output_limit = json!({"error": {
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "message": "max_output_tokens exceeds the maximum number of tokens allowed 65536."
        }});
        assert_eq!(
            chat_error_to_response_error(Some(&output_limit))["error"]["code"],
            400
        );
        let openai_style = json!({"error": {
            "code": "context_length_exceeded",
            "message": "This model's maximum context length is 128000 tokens."
        }});
        assert_eq!(
            chat_error_to_response_error(Some(&openai_style))["error"]["code"],
            "context_length_exceeded"
        );
    }

    #[test]
    fn chat_error_to_response_error_falls_back_to_detail_field() {
        // 部分中转把错误塞在顶层 detail 字段（OpenAI 兼容层常见）
        let input = json!({
            "detail": "rate limit exceeded"
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "rate limit exceeded");
        assert_eq!(result["error"]["type"], "upstream_error");
    }
    // Regression tests for tool_choice without tools guard
    // https://github.com/Duojiyi/chimera-plusplus/issues/3557

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_no_tools() {
        // When tools is absent from the request, tool_choice must be dropped
        // to avoid 503/400 from strict OpenAI-compatible upstreams.
        let input = json!({
            "model": "qwen3-7-max",
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert_eq!(result["model"], "qwen3-7-max");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_tools_empty_array() {
        // When tools is an empty array, tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is empty"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when input tools was empty"
        );
    }

    #[test]
    fn responses_request_to_chat_drops_parallel_tool_calls_when_no_tools() {
        // parallel_tool_calls must also be dropped when tools is absent,
        // as it is part of EXTRA_CHAT_PASSTHROUGH_FIELDS.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped"
        );
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be dropped"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_all_tools_filtered() {
        // When all tools are filtered out (e.g., missing name), tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function"}
            ],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when all tools filtered"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when all filtered"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_when_tools_present() {
        // When tools is present and non-empty, tool_choice must be preserved.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tools present"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result.get("parallel_tool_calls").is_some(),
            "parallel_tool_calls should be kept"
        );
        assert_eq!(result["parallel_tool_calls"], true);
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_function_when_tools_present() {
        // When tools is present, function-type tool_choice must be preserved and mapped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_no_tool_choice_no_tools_stays_clean() {
        // When neither tool_choice nor tools are present, the output should be clean.
        let input = json!({
            "model": "gpt-5.4",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be absent"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_choice_none_dropped_when_no_tools() {
        // Even tool_choice: "none" should be dropped when tools is absent,
        // because strict upstreams reject the combination regardless of value.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "none",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice 'none' should be dropped when no tools"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_search_output_provides_tools_keeps_tool_choice() {
        // When tool_search_output in input provides tools, tool_choice should be kept.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": [{
                "type": "tool_search_call",
                "call_id": "call_ts_1",
                "arguments": {"query": "docs"}
            }, {
                "type": "tool_search_output",
                "call_id": "call_ts_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "function",
                    "name": "search_docs",
                    "description": "Search documentation.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string"}
                        }
                    }
                }]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tool_search_output provides tools"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present from tool_search_output"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "search_docs");
    }

    #[test]
    fn responses_request_to_chat_downgrades_hosted_tool_choice() {
        for tool_choice in [
            json!({"type": "web_search"}),
            json!({"type": "web_search_preview"}),
            json!({"type": "file_search"}),
            json!({"type": "image_generation"}),
        ] {
            let result = responses_to_chat_completions(json!({
                "model": "gpt-5.4",
                "tools": [
                    {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
                    {"type": "web_search"}
                ],
                "tool_choice": tool_choice,
                "input": "hi"
            }))
            .unwrap();

            assert_eq!(result["tool_choice"], "auto", "{tool_choice}");
            let tools = result["tools"].as_array().expect("function tool kept");
            assert_eq!(tools.len(), 1, "{tool_choice}");
            assert_eq!(tools[0]["function"]["name"], "get_weather");
        }
    }

    fn allowed_tools_request(mode: &str, allowed: Value) -> Value {
        responses_to_chat_completions(json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
                {"type": "function", "name": "get_time", "parameters": {"type": "object"}},
                {"type": "function", "name": "send_mail", "parameters": {"type": "object"}},
                {"type": "web_search"}
            ],
            "tool_choice": {"type": "allowed_tools", "mode": mode, "tools": allowed},
            "input": "hi"
        }))
        .unwrap()
    }

    fn chat_tool_names(result: &Value) -> Vec<&str> {
        result["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn restricted_replies_resolve_only_against_selected_tools_and_keep_history() {
        use super::super::transform_codex_anthropic::{
            anthropic_response_to_responses_with_context, responses_request_to_anthropic,
        };
        let request = restricted_edit_request();
        let context = build_codex_tool_context_from_request(&request);
        let chat = responses_to_chat_completions(request.clone()).unwrap();
        assert_eq!(chat_tool_names(&chat), ["functions__edit"]);
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            "edit"
        );
        let anthropic = responses_request_to_anthropic(request, 4096).unwrap();
        assert_eq!(anthropic["tools"].as_array().unwrap().len(), 1);
        assert_eq!(anthropic["tools"][0]["name"], "functions__edit");
        assert_eq!(
            context.lookup_chat_name("edit").unwrap().kind,
            CodexToolKind::Custom
        );
        let from_chat = |name: &str| {
            chat_completion_to_response_with_context(
                json!({
                    "id":"r1", "model":"m", "choices":[{"message":{"role":"assistant","tool_calls":[
                        {"id":"c1","type":"function","function":{"name":name,"arguments":r#"{"input":"test"}"#}}
                    ]},"finish_reason":"tool_calls"}]
                }),
                &context,
            )
        };
        let from_anthropic = |name: &str| {
            anthropic_response_to_responses_with_context(
                json!({
                    "id":"r1","content":[{"type":"tool_use","id":"c1","name":name,"input":{"input":"test"}}]
                }),
                &context,
            )
        };
        for name in ["functions__edit", "edit"] {
            for response in [from_chat(name).unwrap(), from_anthropic(name).unwrap()] {
                let call = &response["output"][0];
                assert_eq!(call["type"], "custom_tool_call");
                assert_eq!(call["namespace"], "functions");
                assert_eq!(call["name"], "edit");
                assert_eq!(call["input"], "test");
            }
        }
        assert!(from_chat("read").is_err());
        assert!(from_anthropic("read").is_err());
    }

    #[test]
    fn shared_suffix_does_not_make_a_restricted_bare_name_ambiguous() {
        let context = build_codex_tool_context_from_request(&json!({
            "tools":[{"type":"namespace","name":"functions","tools":[
                {"type":"custom","name":"edit"}, {"type":"custom","name":"bulk_edit"}
            ]}],
            "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[
                {"type":"namespace","name":"functions"}
            ]}
        }));
        assert_eq!(context.lookup_chat_name("edit").unwrap().name, "edit");
        assert!(context.validate_returned_tool("edit").is_ok());
        assert!(context.validate_returned_tool("bulk_edit").is_ok());
    }

    #[test]
    fn allowed_tools_must_never_expand_when_nothing_matches() {
        for entry in [
            json!({"type":"web_search"}),
            json!({"type":"custom","name":"edit","namespace":"workspace"}),
            json!({"type":"function","name":"edit","namespace":"workspace"}),
            json!({"type":"tool_search"}),
        ] {
            let mut request = json!({
                "model":"m","input":"hi",
                "tools":[{"type":"function","name":"workspace__edit"},{"type":"function","name":"tool_search"}],
                "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[entry]}
            });
            let auto = responses_to_chat_completions(request.clone()).unwrap();
            assert!(auto.get("tools").is_none());
            assert!(auto.get("tool_choice").is_none());
            request["tool_choice"]["mode"] = json!("required");
            assert!(matches!(
                responses_to_chat_completions(request),
                Err(ProxyError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn allowed_tools_required_with_several_tools_stays_required() {
        let result = allowed_tools_request(
            "required",
            json!([
                {"type": "function", "name": "get_weather"},
                {"type": "function", "name": "get_time"},
                {"type": "web_search"}
            ]),
        );

        assert_eq!(result["tool_choice"], "required");
        assert_eq!(chat_tool_names(&result), ["get_weather", "get_time"]);
    }

    #[test]
    fn allowed_tools_required_with_one_tool_names_it() {
        let result = allowed_tools_request(
            "required",
            json!([{"type": "function", "name": "get_time"}]),
        );

        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "get_time");
        assert_eq!(chat_tool_names(&result), ["get_time"]);
    }

    #[test]
    fn allowed_tools_auto_narrows_the_tools_list() {
        let result = allowed_tools_request(
            "auto",
            json!([
                {"type": "function", "name": "send_mail"},
                {"type": "function", "name": "not_declared"}
            ]),
        );

        assert_eq!(result["tool_choice"], "auto");
        assert_eq!(chat_tool_names(&result), ["send_mail"]);
    }

    #[test]
    fn responses_request_to_chat_drops_hosted_tool_choice_without_tools() {
        let result = responses_to_chat_completions(json!({
            "model": "gpt-5.4",
            "tools": [{"type": "web_search"}],
            "tool_choice": {"type": "web_search"},
            "input": "hi"
        }))
        .unwrap();

        assert!(result.get("tool_choice").is_none());
        assert!(result.get("tools").is_none());
    }

    fn expect_invalid_request(result: Result<Value, ProxyError>) -> String {
        match result {
            Err(ProxyError::InvalidRequest(message)) => message,
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn responses_request_with_remote_compaction_checkpoint_is_rejected() {
        for checkpoint in [
            json!({"type": "compaction", "encrypted_content": "gAAAAB-checkpoint"}),
            json!({"type": "compaction_summary", "encrypted_content": "gAAAAB-checkpoint"}),
            json!({"type": "context_compaction", "encrypted_content": "gAAAAB-checkpoint"}),
        ] {
            let result = responses_to_chat_completions(json!({
                "model": "deepseek-v4-flash",
                "input": [
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "fix the build"}]},
                    checkpoint,
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "continue"}]}
                ]
            }));

            let message = expect_invalid_request(result);
            assert_eq!(
                message, CODEX_REMOTE_COMPACTION_CHECKPOINT_UNSUPPORTED,
                "{checkpoint}"
            );
            assert!(message.contains("切回原线路") && message.contains("新建会话"));
        }
    }

    #[test]
    fn responses_request_with_compaction_trigger_is_rejected() {
        for input in [
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "fix the build"}]},
                {"type": "compaction_trigger"}
            ]),
            json!({"type": "compaction_trigger"}),
            // On a thread that already holds a checkpoint the trigger is named.
            json!([
                {"type": "compaction", "encrypted_content": "gAAAAB-checkpoint"},
                {"type": "compaction_trigger"}
            ]),
        ] {
            let result = responses_to_chat_completions(json!({
                "model": "deepseek-v4-flash",
                "input": input
            }));

            let message = expect_invalid_request(result);
            assert_eq!(
                message, CODEX_REMOTE_COMPACTION_TRIGGER_UNSUPPORTED,
                "{input}"
            );
            assert!(message.contains("切回原线路") && message.contains("新建会话"));
        }
    }

    #[test]
    fn responses_request_without_remote_checkpoint_still_converts() {
        // Local compaction (what Codex runs on converted lines) writes its
        // summary back as a plain user message. That, official reasoning
        // ciphertext and context_compaction markers without a checkpoint must
        // all keep converting.
        let summary = "Another language model started to solve this problem and produced a summary of its thinking process.\nThe build now passes.";
        let result = responses_to_chat_completions(json!({
            "model": "deepseek-v4-flash",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "fix the build"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": summary}]},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "Checked the logs."}], "encrypted_content": "gAAAAB-official-reasoning"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]},
                {"type": "context_compaction"},
                {"type": "context_compaction", "encrypted_content": null},
                {"type": "context_compaction", "encrypted_content": " "},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "continue"}]}
            ]
        }))
        .expect("items without a remote checkpoint must still convert");

        let messages = result["messages"].as_array().expect("messages");
        assert!(messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == summary));
        assert!(messages.iter().any(|message| message["role"] == "assistant"
            && message["content"] == "Done."
            && message["reasoning_content"] == "Checked the logs."));
        assert_eq!(
            messages.last().expect("last message")["content"],
            "continue"
        );
    }

    // Adapted from farion1231/cc-switch a35e5000b (MIT).
    #[test]
    fn additional_tools_carrier_is_lifted_not_converted_to_a_message() {
        // Codex 0.154+ ships extra tools in an `additional_tools` input
        // carrier (role `developer`, no `content`).
        let input = json!({
            "model": "agnes-3.0-flash",
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_a8d5b9f5",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [
                                {
                                    "type": "function",
                                    "name": "exec_command",
                                    "description": "Run a shell command.",
                                    "strict": false,
                                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
                                }
                            ]
                        },
                        {
                            "type": "function",
                            "name": "wait",
                            "description": "Waits on a yielded exec cell.",
                            "strict": false,
                            "parameters": {"type": "object", "properties": {"cell_id": {"type": "string"}}, "required": ["cell_id"]}
                        }
                    ]
                },
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Codex, a coding agent."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input.clone()).unwrap();
        let messages = result["messages"].as_array().unwrap();

        for (idx, message) in messages.iter().enumerate() {
            assert!(
                !matches!(message.get("content"), None | Some(Value::Null)),
                "messages[{idx}] lost its content: {message}"
            );
        }
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are Codex, a coding agent.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hi");

        let tool_names: Vec<&str> = result["tools"]
            .as_array()
            .expect("carried tools must be lifted into top-level tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            tool_names.contains(&"functions__exec_command"),
            "{tool_names:?}"
        );
        assert!(tool_names.contains(&"wait"), "{tool_names:?}");

        // The Anthropic bridge shares the registry and keeps the tools too.
        let anthropic =
            super::super::transform_codex_anthropic::responses_request_to_anthropic(input, 4096)
                .unwrap();
        let anthropic_names: Vec<&str> = anthropic["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(anthropic_names.contains(&"functions__exec_command"));
        assert!(anthropic_names.contains(&"wait"));
    }

    #[test]
    fn additional_tools_carrier_tools_dedup_against_top_level_tools() {
        let input = json!({
            "model": "m",
            "tools": [
                {"type": "function", "name": "wait", "description": "Top-level wait.", "parameters": {"type": "object", "properties": {}}}
            ],
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [
                        {"type": "function", "name": "wait", "description": "Carried wait.", "parameters": {"type": "object", "properties": {}}}
                    ]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();

        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "duplicate carried tool must be dropped");
        assert_eq!(tools[0]["function"]["name"], "wait");
        assert_eq!(tools[0]["function"]["description"], "Top-level wait.");
    }

    #[test]
    fn responses_request_to_chat_never_forwards_service_tier() {
        for tier in ["flex", "priority", "default"] {
            let result = responses_to_chat_completions(json!({
                "model": "deepseek-v4-flash",
                "service_tier": tier,
                "seed": 7,
                "input": "hi"
            }))
            .unwrap();
            assert!(result.get("service_tier").is_none(), "{tier}");
            assert_eq!(result["seed"], 7);
        }
    }

    #[test]
    fn plain_developer_messages_convert_without_additional_tools_carrier() {
        let input = json!({
            "model": "m",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Instructions."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert!(result.get("tools").is_none());
    }

    #[test]
    fn chat_response_length_marks_cut_tool_call_incomplete() {
        let body = json!({
            "id": "chatcmpl_cut",
            "model": "gpt-5.4",
            "choices": [{
                "finish_reason": "length",
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {"id": "call_ok", "type": "function", "function": {"name": "a", "arguments": "{\"x\":1}"}},
                        {"id": "call_cut", "type": "function", "function": {"name": "b", "arguments": "{\"x\":"}}
                    ]
                }
            }]
        });
        let response = chat_completion_to_response(body).unwrap();
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["output"][0]["status"], "completed");
        assert_eq!(response["output"][1]["status"], "incomplete");

        assert_eq!(response_tool_call_status("{\"x\":", false), "completed");
    }

    #[test]
    fn colliding_namespace_boundaries_preserve_both_tools_and_round_trip() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [
                {
                    "type": "namespace",
                    "name": "a__b",
                    "tools": [{
                        "type": "function",
                        "name": "c",
                        "description": "Tool from namespace a__b.",
                        "parameters": {
                            "type": "object",
                            "properties": { "from_ab": { "type": "string" } },
                            "required": ["from_ab"]
                        }
                    }]
                },
                {
                    "type": "namespace",
                    "name": "a",
                    "tools": [{
                        "type": "function",
                        "name": "b__c",
                        "description": "Tool from namespace a.",
                        "parameters": {
                            "type": "object",
                            "properties": { "from_a": { "type": "integer" } },
                            "required": ["from_a"]
                        }
                    }]
                }
            ],
            "input": [
                { "type": "message", "role": "user", "content": "Start." },
                { "type": "function_call", "call_id": "hist_ab", "namespace": "a__b", "name": "c", "arguments": "{\"from_ab\":\"hello\"}" },
                { "type": "function_call_output", "call_id": "hist_ab", "output": "ok_ab" },
                { "type": "function_call", "call_id": "hist_a", "namespace": "a", "name": "b__c", "arguments": "{\"from_a\":42}" },
                { "type": "function_call_output", "call_id": "hist_a", "output": "ok_a" }
            ]
        });

        let tool_context = build_codex_tool_context_from_request(&request);
        let chat_req = responses_to_chat_completions(request).unwrap();
        let tools = chat_req["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2);

        let chat_name_ab = tools[0]["function"]["name"].as_str().unwrap();
        let chat_name_a = tools[1]["function"]["name"].as_str().unwrap();
        assert_ne!(chat_name_ab, chat_name_a);
        assert!(chat_name_ab.len() <= CHAT_TOOL_NAME_MAX_LEN);
        assert!(chat_name_a.len() <= CHAT_TOOL_NAME_MAX_LEN);
        assert_eq!(
            chat_req["messages"][1]["tool_calls"][0]["function"]["name"],
            chat_name_ab
        );
        assert_eq!(
            chat_req["messages"][3]["tool_calls"][0]["function"]["name"],
            chat_name_a
        );

        let chat_resp = json!({
            "id": "chatcmpl_ns_collide",
            "created": 1700000000,
            "model": "gpt-5.4",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        { "id": "call_out_ab", "type": "function", "function": { "name": chat_name_ab, "arguments": "{\"from_ab\":\"world\"}" } },
                        { "id": "call_out_a", "type": "function", "function": { "name": chat_name_a, "arguments": "{\"from_a\":7}" } }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let resp = chat_completion_to_response_with_context(chat_resp, &tool_context).unwrap();
        assert_eq!(resp["output"][0]["namespace"], "a__b");
        assert_eq!(resp["output"][0]["name"], "c");
        assert_eq!(resp["output"][1]["namespace"], "a");
        assert_eq!(resp["output"][1]["name"], "b__c");
    }

    #[test]
    fn chat_completion_to_response_reads_mistral_thinking_chunks() {
        let input = json!({
            "id": "chatcmpl_mistral",
            "created": 123,
            "model": "mistral-large-4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": [{"type": "text", "text": "We "}, {"type": "text", "text": "add"}]},
                        {"type": "text", "text": "391"}
                    ]
                },
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(result["output"][0]["summary"][0]["text"], "We add");
        assert_eq!(result["output"][1]["content"][0]["text"], "391");
        assert_eq!(result["output"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn responses_request_to_chat_drops_responses_only_stream_options() {
        let input = json!({
            "model": "deepseek-v4-1-flash-1017",
            "input": "hello",
            "stream": true,
            "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"},
            "tools": [{"type": "web_search"}]
        });

        let result = responses_to_chat_completions(input).unwrap();
        assert_eq!(result["stream_options"], json!({"include_usage": true}));
        assert!(result.get("tools").is_none());

        let non_stream = responses_to_chat_completions(json!({
            "model": "m",
            "input": "hello",
            "stream_options": {"reasoning_summary_delivery": "sequential_cutoff", "other": 1}
        }))
        .unwrap();
        assert_eq!(non_stream["stream_options"], json!({"other": 1}));

        let only_private = responses_to_chat_completions(json!({
            "model": "m",
            "input": "hello",
            "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"}
        }))
        .unwrap();
        assert!(only_private.get("stream_options").is_none());
    }

    #[test]
    fn responses_request_to_chat_drops_reasoning_content_for_mistral_upstream() {
        let input = json!({
            "model": "deepseek-v4-1-flash-1017",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "list files"}]
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need ls"}]
                },
                {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "shell",
                    "arguments": "{\"cmd\":\"ls\"}"
                },
                {"type": "function_call_output", "call_id": "c1", "output": "a.txt"},
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "thanks"}]
                },
                {
                    "type": "function_call",
                    "call_id": "c2",
                    "name": "shell",
                    "arguments": "{\"cmd\":\"pwd\"}"
                },
                {"type": "function_call_output", "call_id": "c2", "output": "/tmp"}
            ]
        });

        let preserved = responses_to_chat_completions_with_reasoning_for_upstream(
            input.clone(),
            None,
            "https://api.deepseek.com/v1/chat/completions",
        )
        .unwrap();
        let preserved_reasoning: Vec<&str> = preserved["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message.get("reasoning_content")?.as_str())
            .collect();
        assert!(preserved_reasoning.contains(&"need ls"));
        assert!(preserved_reasoning.contains(&"tool call"));

        let stripped = responses_to_chat_completions_with_reasoning_for_upstream(
            input,
            None,
            "https://api.mistral.ai/v1/chat/completions",
        )
        .unwrap();
        assert!(stripped["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message.get("reasoning_content").is_none()));
        assert!(stripped["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message.get("tool_calls").is_some()));
    }

    #[test]
    fn map_reasoning_effort_deepseek_keeps_official_tiers() {
        for (requested, expected) in [
            ("minimal", "low"),
            ("low", "low"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "max"),
            ("ultra", "max"),
        ] {
            assert_eq!(
                map_reasoning_effort(requested, Some("deepseek")),
                Some(expected),
                "requested={requested}"
            );
        }
    }

    #[test]
    fn chat_completion_content_filter_maps_to_incomplete_with_reason() {
        let input = json!({
            "id": "chatcmpl_filtered",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "refusal": "Policy blocked this request."
                },
                "finish_reason": "content_filter"
            }]
        });
        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "content_filter");
        assert_eq!(result["output"][0]["content"][0]["type"], "refusal");
        assert_eq!(
            result["output"][0]["content"][0]["refusal"],
            "Policy blocked this request."
        );
    }
}
