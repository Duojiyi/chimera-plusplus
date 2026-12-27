//! Codex (OpenAI) Provider Adapter
//!
//! 仅透传模式，支持直连 OpenAI API
//!
//! ## 客户端检测
//! 支持检测官方 Codex 客户端 (codex_vscode, codex_cli_rs)

use super::{AuthInfo, AuthStrategy, ProviderAdapter};
use crate::provider::{CodexChatReasoningConfig, CodexModelRoute, Provider};
use crate::proxy::error::ProxyError;
use regex::Regex;
use serde_json::Value as JsonValue;
use std::sync::LazyLock;
use toml::Value as TomlValue;

/// 官方 Codex 客户端 User-Agent 正则
#[allow(dead_code)]
static CODEX_CLIENT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(codex_vscode|codex_cli_rs)/[\d.]+").unwrap());

/// Codex 适配器
pub struct CodexAdapter;

fn codex_api_format_for_model<'a>(provider: &'a Provider, model: Option<&str>) -> Option<&'a str> {
    let model = model
        .map(crate::proxy::model_mapper::strip_one_m_suffix_for_upstream)
        .map(str::trim)
        .filter(|model| !model.is_empty());
    provider
        .meta
        .as_ref()
        .and_then(|meta| {
            // 独立上游路由声明的协议优先：请求会发往该路由的上游，
            // 协议必须跟随路由而不是 provider 默认探测结果。
            model.and_then(|model| {
                meta.codex_model_routes
                    .get(model)
                    .filter(|route| route.is_enabled())
                    .and_then(CodexModelRoute::api_format_override)
            })
        })
        .or_else(|| {
            provider.meta.as_ref().and_then(|meta| {
                model.and_then(|model| meta.codex_model_api_formats.get(model).map(String::as_str))
            })
        })
        .or_else(|| {
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(|value| value.as_str())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(|value| value.as_str())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|value| value.as_str())
                .and_then(extract_codex_wire_api_from_toml)
                .and_then(|wire_api| {
                    if is_chat_wire_api(&wire_api) {
                        Some("openai_chat")
                    } else if is_anthropic_wire_api(&wire_api) {
                        Some("anthropic")
                    } else if is_responses_wire_api(&wire_api) {
                        Some("openai_responses")
                    } else {
                        None
                    }
                })
        })
        .or_else(|| {
            provider
                .settings_config
                .get("base_url")
                .or_else(|| provider.settings_config.get("baseURL"))
                .and_then(|value| value.as_str())
                .filter(|url| is_chat_completions_url(url))
                .map(|_| "openai_chat")
        })
        .or_else(|| model.map(codex_model_default_api_format))
}

/// Default the upstream wire protocol from the model family only when the
/// provider has not supplied a protocol declaration. This avoids network
/// probing for the common case while keeping explicit provider settings in
/// charge. The local Codex endpoint remains Responses in every case.
///
/// `pub`, not `pub(crate)`: also called directly (not just as this module's
/// internal fallback) by deep-link import, which must persist an explicit
/// `meta.api_format` up front — a freshly built Codex provider's
/// `config.toml` always declares `wire_api = "responses"` regardless of the
/// upstream's real protocol (see `deeplink::provider::build_codex_settings`),
/// so the fallback chain in `codex_api_format_for_model` would otherwise
/// resolve every deep-linked import to Native Responses before ever
/// reaching this function. Re-exported through `pub use codex::{..}` below,
/// which requires full `pub` (E0364: a `pub(crate)` item cannot be
/// re-exported through a `pub use`, even when the containing module is
/// itself only crate-visible).
pub fn codex_model_default_api_format(model: &str) -> &'static str {
    let model = model
        .rsplit_once('/')
        .map_or(model, |(_, model)| model)
        .rsplit_once(':')
        .map_or(model, |(_, model)| model)
        .to_ascii_lowercase();

    if model.starts_with("claude") || model.starts_with("anthropic") {
        "anthropic"
    } else if model.starts_with("gpt")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
        || model.starts_with("codex")
        || model.starts_with("chatgpt")
    {
        "openai_responses"
    } else {
        "openai_chat"
    }
}

/// Whether an auto-detected line has no protocol recorded for `model`. Such a
/// request is forwarded with the line's default protocol; the caller uses this
/// to decide whether to record the outcome (or probe the model) afterwards so
/// the mapping fills itself in over time.
pub fn codex_model_protocol_mapping_is_missing(provider: &Provider, model: Option<&str>) -> bool {
    let Some(model) = model
        .map(crate::proxy::model_mapper::strip_one_m_suffix_for_upstream)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return false;
    };

    let Some(meta) = provider.meta.as_ref() else {
        return false;
    };

    meta.api_format_auto_detected == Some(true)
        && !meta.codex_model_api_formats.is_empty()
        && !meta.codex_model_api_formats.contains_key(model)
        && meta
            .codex_model_routes
            .get(model)
            .filter(|route| route.is_enabled())
            .and_then(|route| route.api_format_override())
            .is_none()
}

/// Resolve the enabled per-model upstream route for the outbound model.
///
/// Only routes that actually change the upstream target (base_url or API key
/// override) are returned; protocol-only routes are consumed by
/// [`codex_api_format_for_model`] and need no special forwarding.
pub fn codex_model_route_for_model<'a>(
    provider: &'a Provider,
    model: Option<&str>,
) -> Option<&'a CodexModelRoute> {
    let model = model
        .map(crate::proxy::model_mapper::strip_one_m_suffix_for_upstream)
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.codex_model_routes.get(model))
        .filter(|route| route.is_enabled() && route.has_target_override())
}

pub fn codex_provider_uses_chat_completions_for_model(
    provider: &Provider,
    model: Option<&str>,
) -> bool {
    codex_api_format_for_model(provider, model)
        .map(is_chat_wire_api)
        .unwrap_or_else(|| codex_provider_uses_chat_completions(provider))
}

pub fn codex_provider_uses_anthropic_for_model(provider: &Provider, model: Option<&str>) -> bool {
    codex_api_format_for_model(provider, model)
        .map(is_anthropic_wire_api)
        .unwrap_or_else(|| codex_provider_uses_anthropic(provider))
}

pub fn codex_provider_uses_anthropic_api_key(provider: &Provider) -> bool {
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_key_field.as_deref())
        .map(|field| field.eq_ignore_ascii_case("ANTHROPIC_API_KEY"))
        .unwrap_or(false)
}

/// Whether any individually detected Codex model requires local protocol
/// translation. A mixed model catalog must keep takeover enabled even when the
/// provider's default model uses native Responses.
pub fn codex_provider_has_model_level_routing(provider: &Provider) -> bool {
    provider
        .meta
        .as_ref()
        .map(|meta| {
            meta.codex_model_api_formats
                .values()
                .any(|api_format| is_chat_wire_api(api_format) || is_anthropic_wire_api(api_format))
                // 独立上游路由必须经过本地代理才能按模型分流，
                // 即使 provider 默认协议是原生 Responses 直连。
                || meta
                    .codex_model_routes
                    .values()
                    .any(|route| route.is_enabled() && route.has_target_override())
        })
        .unwrap_or(false)
}

/// Whether this Codex provider's real upstream should be called through
/// OpenAI Chat Completions, even if the local Codex client is talking to CC
/// Switch through the Responses API.
pub fn codex_provider_uses_chat_completions(provider: &Provider) -> bool {
    if let Some(api_format) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(|v| v.as_str())
        })
    {
        return is_chat_wire_api(api_format);
    }

    if let Some(wire_api) = provider
        .settings_config
        .get("config")
        .and_then(|v| v.as_str())
        .and_then(extract_codex_wire_api_from_toml)
    {
        return is_chat_wire_api(&wire_api);
    }

    if let Some(base_url) = provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .and_then(|v| v.as_str())
    {
        return is_chat_completions_url(base_url);
    }

    provider
        .settings_config
        .get("config")
        .and_then(|v| v.as_str())
        .and_then(extract_codex_base_url_from_toml)
        .map(|url| is_chat_completions_url(&url))
        .unwrap_or(false)
}

/// Provider-default view (no model). Production code dispatches on the bridge
/// the forwarder recorded in `ForwardResult`; this remains for the provider
/// configuration tests.
#[cfg(test)]
pub fn should_convert_codex_responses_to_chat(provider: &Provider, endpoint: &str) -> bool {
    should_convert_codex_responses_to_chat_for_model(provider, endpoint, None)
}

pub fn should_convert_codex_responses_to_chat_for_model(
    provider: &Provider,
    endpoint: &str,
    model: Option<&str>,
) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);

    matches!(
        path,
        "/responses" | "/v1/responses" | "/responses/compact" | "/v1/responses/compact"
    ) && codex_provider_uses_chat_completions_for_model(provider, model)
}

/// 判断该 provider 是否满足自动 Responses→Chat 协议检测的条件。
///
/// 条件（全部成立时返回 true）：
/// 1. 请求端点是 Responses 系列（不是其他端点，避免干扰 /models 等）
/// 2. Provider 的 meta 里尚未显式配置 `api_format`（用户已手动配置时跳过自动检测）
/// 3. URL 等静态信息未触发 Chat 检测（即当前未处于 Chat 模式）
///
/// 当已通过运行时缓存 (`codex_wire_api_auto`) 注入了 api_format 时，
/// `codex_provider_uses_chat_completions` 会返回 true，因此条件 3 自然排除重复检测。
pub fn codex_eligible_for_chat_auto_detect(provider: &Provider, endpoint: &str) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);

    if !matches!(
        path,
        "/responses" | "/v1/responses" | "/responses/compact" | "/v1/responses/compact"
    ) {
        return false;
    }

    // Keep request-time fallback aligned with proxy-takeover eligibility. In
    // particular, a provider that explicitly declares native Responses must not
    // be reclassified merely because its upstream is temporarily unavailable.
    codex_provider_is_auto_detect_candidate(provider)
}

/// Whether the provider's own config explicitly declares the native Responses
/// wire protocol (`wire_api = "responses"`).
///
/// This is a first-party declaration, not a guess: every built-in preset and the
/// official provider table write it, and vendors' own Codex docs specify it for
/// gateways that serve `/responses` natively. Such an upstream needs no protocol
/// translation, so it must not be dragged through the local router.
fn codex_provider_declares_native_responses(provider: &Provider) -> bool {
    let declared = provider
        .settings_config
        .get("config")
        .and_then(|value| value.as_str())
        .and_then(extract_codex_wire_api_from_toml);

    declared.is_some_and(|wire_api| {
        matches!(
            wire_api.trim().to_ascii_lowercase().as_str(),
            "responses" | "openai_responses" | "openai-responses"
        )
    })
}

/// Provider 级别的自动检测候选判断（不需要端点信息）。
///
/// 当以下条件全部成立时返回 `true`：
/// 1. `meta.api_format` 未显式设置（用户选择了"自动"，而非手动指定格式）
/// 2. 未通过 `wire_api` 或 `meta.api_format` 判定为 Chat Completions
/// 3. 未通过 `wire_api` 或 `meta.api_format` 判定为 Anthropic Messages
/// 4. config.toml 未显式声明 `wire_api = "responses"`
///
/// 满足条件的 provider 需要经由本地代理转发（proxy takeover），才能在请求级别
/// 触发 `codex_eligible_for_chat_auto_detect` 并完成 Responses→Chat 自动切换。
///
/// 第 4 条是刻意的收窄。此前这里是个「取反」兜底：凡是没被判定为 Chat 或
/// Anthropic 的都算候选。而前端把"自动"刻意不持久化（`meta.api_format` 保持为
/// 空，让运行时检测决定），于是原生 Responses 的 GPT 端点也恒为候选、恒被强制
/// 走 `127.0.0.1:15721`——用户填入密钥后拿到的是 GPT 模型，却看到本地路由地址
/// 和它转发失败时的 502。既然 config.toml 已经明确声明了 `wire_api`，就该采信，
/// 不必再拿一次失败的请求去"检测"。
pub fn codex_provider_is_auto_detect_candidate(provider: &Provider) -> bool {
    // 用户已手动指定格式 → 无需自动检测，也无需代理接管
    if provider
        .meta
        .as_ref()
        .and_then(|m| m.api_format.as_deref())
        .is_some()
    {
        return false;
    }
    // config.toml 已声明原生 Responses → 无需检测，也无需接管
    if codex_provider_declares_native_responses(provider) {
        return false;
    }
    // Chat / Anthropic 已经通过其他条件要求代理，这里排除以避免重复计数
    !codex_provider_uses_chat_completions(provider) && !codex_provider_uses_anthropic(provider)
}

/// 向 provider.meta 注入自动检测到的 api_format（运行时临时注入或持久化后加载均适用）。
pub fn apply_codex_auto_detected_api_format(provider: &mut Provider, api_format: &str) {
    if let Some(meta) = provider.meta.as_mut() {
        meta.api_format = Some(api_format.to_string());
        meta.api_format_auto_detected = Some(true);
    } else {
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some(api_format.to_string()),
            api_format_auto_detected: Some(true),
            ..Default::default()
        });
    }
}

/// Whether a converted Codex Responses request may send `prompt_cache_key` to
/// its Chat Completions upstream. Unknown OpenAI-compatible gateways default to
/// false because many reject unsupported request fields with HTTP 400.
pub fn should_send_codex_chat_prompt_cache_key(provider: &Provider) -> bool {
    match provider
        .meta
        .as_ref()
        .and_then(|meta| meta.prompt_cache_routing.as_deref())
        .unwrap_or("auto")
    {
        "enabled" => return true,
        "disabled" => return false,
        _ => {}
    }

    let base_url = provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|value| value.as_str())
                .and_then(extract_codex_base_url_from_toml)
        });

    let Some(base_url) = base_url else {
        return false;
    };
    let Ok(url) = url::Url::parse(&base_url) else {
        return false;
    };

    match url.host_str() {
        Some("api.openai.com") => true,
        Some("api.kimi.com" | "api.kimi.ai") => {
            let path = url.path().trim_end_matches('/');
            path == "/coding" || path.starts_with("/coding/")
        }
        _ => false,
    }
}

/// Add a stable cache-routing key after Responses -> Chat conversion. An
/// explicit client key wins; otherwise only a real client-provided session ID
/// is eligible. Generated per-request UUIDs must never be used here.
pub fn inject_codex_chat_prompt_cache_key(
    provider: &Provider,
    chat_body: &mut JsonValue,
    explicit_key: Option<&str>,
    client_session_id: Option<&str>,
) -> bool {
    if !should_send_codex_chat_prompt_cache_key(provider) {
        return false;
    }

    let key = explicit_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .or_else(|| {
            client_session_id
                .map(str::trim)
                .filter(|session_id| !session_id.is_empty())
        });
    let Some(key) = key else {
        return false;
    };

    chat_body["prompt_cache_key"] = JsonValue::String(key.to_string());
    true
}

/// Whether this Codex provider's real upstream speaks the native Anthropic
/// Messages protocol (`/v1/messages`). The local Codex client always talks to CC
/// Switch through the Responses API, so CC Switch bridges Responses ⇄ Anthropic.
///
/// Determined solely from explicit config (apiFormat / wire_api); no base_url
/// guessing — Anthropic gateway addresses vary widely and guessing easily misfires.
pub fn codex_provider_uses_anthropic(provider: &Provider) -> bool {
    if let Some(api_format) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(|v| v.as_str())
        })
    {
        return is_anthropic_wire_api(api_format);
    }

    provider
        .settings_config
        .get("config")
        .and_then(|v| v.as_str())
        .and_then(extract_codex_wire_api_from_toml)
        .map(|wire_api| is_anthropic_wire_api(&wire_api))
        .unwrap_or(false)
}

#[cfg(test)]
pub fn should_convert_codex_responses_to_anthropic(provider: &Provider, endpoint: &str) -> bool {
    should_convert_codex_responses_to_anthropic_for_model(provider, endpoint, None)
}

pub fn should_convert_codex_responses_to_anthropic_for_model(
    provider: &Provider,
    endpoint: &str,
    model: Option<&str>,
) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);

    matches!(
        path,
        "/responses" | "/v1/responses" | "/responses/compact" | "/v1/responses/compact"
    ) && codex_provider_uses_anthropic_for_model(provider, model)
}

/// The single built-in official Codex provider.  Unlike managed Codex OAuth
/// providers used by Claude, this route receives authentication from the
/// calling Codex client (`requires_openai_auth = true`).
pub fn is_codex_official_provider(provider: &Provider) -> bool {
    provider.id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
        && provider.category.as_deref() == Some("official")
}

// Adapted from CC Switch (MIT), 08ec82aabc734eb2fdc59e7a364fd899ac93fff5
// and 72e826edf3536ed8374aabe912bc75c20a997908; Copyright CC Switch contributors.
// This is deliberately a field-level cleanup, not xAI's tool/type whitelist.
const OPENAI_PRIVATE_ENCRYPTED_ITEM_TYPES: &[&str] = &[
    "message",
    "local_shell_call",
    "function_call",
    "tool_search_call",
    "custom_tool_call",
    "web_search_call",
    "image_generation_call",
];

/// In a continuing conversation Codex can keep the initial effort at the
/// top level and append changes to input. A converter (or a native endpoint
/// which cannot accept configuration_update) needs the latest non-empty one.
/// Adapted from farion1231/cc-switch faaabf99e, 866a655f7 (MIT).
pub(super) fn sync_configuration_effort(body: &mut JsonValue) {
    let Some(input) = body.get("input") else {
        return;
    };
    let items = input
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(input));
    let Some(effort) = items
        .iter()
        .rev()
        .filter(|item| item.get("type").and_then(JsonValue::as_str) == Some("configuration_update"))
        .filter_map(|item| item.pointer("/reasoning/effort")?.as_str().map(str::trim))
        .find(|level| !level.is_empty())
    else {
        return;
    };
    let value = JsonValue::String(effort.to_owned());
    if !body["reasoning"].is_object() {
        body["reasoning"] = JsonValue::Object(Default::default());
    }
    body["reasoning"]["effort"] = value;
}

/// Remove OpenAI backend-private fields for third-party native Responses only.
/// Preserve opaque reasoning/compaction data and unknown options; return whether
/// the request changed. The caller excludes official and managed ChatGPT routes.
pub fn normalize_third_party_codex_responses(body: &mut JsonValue) -> bool {
    // A successful sync always entails removal of a configuration item below.
    sync_configuration_effort(body);
    // Adapted from farion1231/cc-switch 56ac21cf1a (MIT). Local compaction has
    // no trigger. A strict gateway may reject auto inside a successful SSE stream.
    let drop_auto = body.get("tool_choice").and_then(JsonValue::as_str) == Some("auto")
        && !super::codex_compaction::request_has_tools(body);
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let mut changed = object.remove("access_programs").is_some();
    if drop_auto {
        object.remove("tool_choice");
        object.remove("parallel_tool_calls");
        changed = true;
    }
    let mut remove_include = false;
    if let Some(include) = object.get_mut("include").and_then(JsonValue::as_array_mut) {
        let before = include.len();
        include.retain(|value| value.as_str() != Some("output.encrypted_content"));
        if before != include.len() {
            changed = true;
            remove_include = include.is_empty();
        }
    }
    if remove_include {
        object.remove("include");
    }
    let mut remove_options = false;
    if let Some(options) = object
        .get_mut("stream_options")
        .and_then(JsonValue::as_object_mut)
    {
        if options.remove("reasoning_summary_delivery").is_some() {
            changed = true;
            remove_options = options.is_empty();
        }
    }
    if remove_options {
        object.remove("stream_options");
    }
    if let Some(input) = object.get_mut("input") {
        if let Some(items) = input.as_array_mut() {
            let before = items.len();
            items.retain(|item| {
                item.get("type").and_then(JsonValue::as_str) != Some("configuration_update")
            });
            changed |= before != items.len();
            for item in items {
                changed |= strip_private_codex_item_fields(item);
            }
        } else if input.get("type").and_then(JsonValue::as_str) == Some("configuration_update") {
            *input = JsonValue::Array(Vec::new());
            changed = true;
        } else {
            changed |= strip_private_codex_item_fields(input);
        }
    }
    changed
        | super::transform_codex_responses_xai_sanitize::rewrite_xai_call_id_less_tool_outputs(body)
}

fn strip_private_codex_item_fields(item: &mut JsonValue) -> bool {
    let Some(object) = item.as_object_mut() else {
        return false;
    };
    let mut changed = object
        .remove("internal_chat_message_metadata_passthrough")
        .is_some();
    let kind = object.get("type").and_then(JsonValue::as_str);
    let encrypted = kind.is_some_and(|kind| OPENAI_PRIVATE_ENCRYPTED_ITEM_TYPES.contains(&kind));
    let function_call = kind == Some("function_call");
    if encrypted {
        changed |= object.remove("encrypted_content").is_some();
    }
    if function_call {
        changed |= object.remove("encrypted_function_args").is_some();
    }
    changed
}

/// Provider table name that makes Codex treat a line as OpenAI and enable
/// remote compaction v2 for it (openai/codex 0.157 `model-provider-info`
/// `is_openai`, `model-provider/src/provider.rs` `capabilities`).
const CODEX_OPENAI_PROVIDER_TABLE_NAME: &str = "OpenAI";

/// Whether every request of this line reaches a native Responses upstream:
/// no Chat/Anthropic default, no per-model conversion and no per-model
/// upstream route.
pub fn codex_provider_routes_only_native_responses(provider: &Provider) -> bool {
    let model = codex_provider_upstream_model(provider);
    !codex_provider_uses_chat_completions_for_model(provider, model.as_deref())
        && !codex_provider_uses_anthropic_for_model(provider, model.as_deref())
        && !codex_provider_has_model_level_routing(provider)
}

/// CPP-A1① gate. Codex runs remote compaction v2 for a provider table named
/// "OpenAI" and treats anything other than exactly one compaction output item
/// as a fatal error. The Chat and Anthropic bridges cannot produce that item,
/// so a non-official line may carry the name only when it routes every
/// request to a native Responses upstream.
pub fn codex_remote_compaction_blocked(provider: &Provider) -> bool {
    if is_codex_official_provider(provider) {
        return false;
    }
    let Some(config_text) = provider
        .settings_config
        .get("config")
        .and_then(JsonValue::as_str)
    else {
        return false;
    };
    let Ok(doc) = config_text.parse::<TomlValue>() else {
        return false;
    };
    let claims_openai = doc
        .get("model_provider")
        .and_then(TomlValue::as_str)
        .and_then(|id| doc.get("model_providers")?.get(id.trim()))
        .and_then(|table| table.get("name"))
        .and_then(TomlValue::as_str)
        == Some(CODEX_OPENAI_PROVIDER_TABLE_NAME);
    claims_openai && !codex_provider_routes_only_native_responses(provider)
}
/// Drop a `service_tier` that the line's model catalog never declared.
///
/// Codex sends the user's configured `service_tier`, and since 0.156 even lets
/// `flex` through when a catalog entry lists no tiers. Every catalog generated
/// for a third-party line declares `service_tiers: []`
/// (`codex_catalog_model_entry`), so a tier on such a request was never offered
/// for that model, and unknown tiers are rejected by many gateways. Only the
/// official ChatGPT route and managed Codex OAuth lines keep it. Returns true
/// when the field was removed.
pub fn strip_undeclared_codex_service_tier(provider: &Provider, body: &mut JsonValue) -> bool {
    if is_codex_official_provider(provider) || provider.is_codex_oauth() {
        return false;
    }
    body.as_object_mut()
        .and_then(|object| object.remove("service_tier"))
        .is_some()
}

/// 原生 Responses 透传的响应要不要补齐函数调用的身份与迟到参数（见 `responses_late_arguments`）：
/// 官方以外的上游都补。触发条件是协议违规本身（结束事件参数为空、增量排在后面，实测 MiniMax；
/// 结束事件的 name / call_id 为空，实测 MiMo #7671），不按厂商名：转发这些原生流的中转站同样会
/// 带过来。顺序正常的流原样放行。
///
/// 只在转 Chat / 转 Anthropic / xAI 改写之外的原生透传分支里调用。
// Adapted from farion1231/cc-switch 9c2a2b9d (MIT)
pub fn provider_needs_responses_late_arguments_repair(provider: &Provider) -> bool {
    !is_codex_official_provider(provider) && !provider.is_codex_oauth()
}

/// Resolve the model-catalog tool profile for a Codex provider using the SAME
/// Anthropic detection as the proxy router ([`codex_provider_uses_anthropic`]), so the
/// generated catalog never disagrees with the routed transform. A provider whose
/// Anthropic upstream is declared only via settings `apiFormat` or TOML `wire_api`
/// (not `meta.api_format`) would otherwise get a `ProxyChat` catalog and emit the
/// freeform `apply_patch` tool that the Anthropic transform then silently drops.
/// Non-Anthropic providers keep the existing `meta.api_format` classification.
pub fn resolve_codex_catalog_tool_profile(
    provider: &Provider,
) -> crate::codex_config::CodexCatalogToolProfile {
    use crate::codex_config::CodexCatalogToolProfile;
    if is_codex_official_provider(provider) {
        return CodexCatalogToolProfile::NativeResponses;
    }
    // xAI OAuth pins the native Responses profile regardless of editable
    // api_format, mirroring the Claude-side managed-provider invariant.
    if provider.is_xai_oauth() {
        return CodexCatalogToolProfile::NativeResponses;
    }
    if codex_provider_uses_anthropic(provider) {
        return CodexCatalogToolProfile::Anthropic;
    }
    CodexCatalogToolProfile::from_api_format(
        provider.meta.as_ref().and_then(|m| m.api_format.as_deref()),
    )
}

/// Extract the real upstream model configured for a Codex provider.
pub fn codex_provider_upstream_model(provider: &Provider) -> Option<String> {
    provider
        .settings_config
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|v| v.as_str())
                .and_then(|config| {
                    crate::grok_config::extract_model_config(config)
                        .map(|model| model.model)
                        .or_else(|| extract_codex_model_from_toml(config))
                })
        })
}

fn codex_lists_model(provider: &Provider, path: &str, model: &str, bare: &str) -> bool {
    provider
        .settings_config
        .pointer(path)
        .and_then(JsonValue::as_array)
        .is_some_and(|models| {
            models
                .iter()
                .filter_map(|entry| entry.get("model")?.as_str())
                .map(str::trim)
                .any(|id| id == model || id == bare)
        })
}

/// Only the failover path additionally considers explicit per-model settings,
/// manual rows and the upstream name without the client-side [1m] marker.
fn codex_declares_model(provider: &Provider, model: &str) -> bool {
    let bare = crate::proxy::model_mapper::strip_one_m_suffix_for_upstream(model);
    provider.meta.as_ref().is_some_and(|meta| {
        meta.codex_model_api_formats.contains_key(bare)
            || meta
                .codex_model_routes
                .get(bare)
                .is_some_and(CodexModelRoute::is_enabled)
            || meta.codex_auto_review_model() == Some(bare)
    }) || codex_lists_model(provider, "/modelCatalog/models", model, bare)
        || codex_lists_model(provider, "/modelMappings/models", model, bare)
}

/// Capture queue identity *before* open breakers are filtered out. Otherwise
/// the first remaining backup is indistinguishable from a healthy primary.
/// Model selection policy adapted from yynxxxxx/Codex-X e8003c6f7ee2 (MIT).
#[derive(Clone, Debug)]
pub(crate) struct CodexFailoverModels {
    primary_id: String,
    prior_default: Option<String>,
}

impl CodexFailoverModels {
    pub(crate) fn new(primary_id: &str, active: Option<&Provider>) -> Self {
        Self {
            primary_id: primary_id.to_owned(),
            prior_default: active
                .filter(|p| p.id != primary_id)
                .and_then(codex_provider_upstream_model),
        }
    }

    /// A manual P1 choice is never substituted. During recovery only a
    /// known previous default is stale. Do not infer support from list order.
    pub(crate) fn replacement(&self, provider: &Provider, request: &str) -> Option<String> {
        let request = request.trim();
        if request.is_empty()
            || provider.category.as_deref() == Some("official")
            || provider.uses_managed_account_auth()
            || (provider.id == self.primary_id && self.prior_default.as_deref() != Some(request))
            || codex_declares_model(provider, request)
        {
            return None;
        }
        codex_provider_upstream_model(provider)
            .filter(|name| !name.trim().is_empty() && name != request)
    }

    /// Finish model selection on this attempt's body, before protocol/URL
    /// selection. A preserved user choice must also survive conversion.
    pub(crate) fn apply(&self, provider: &Provider, body: &mut JsonValue) -> bool {
        let Some(request) = body
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        if let Some(target) = self.replacement(provider, request) {
            body["model"] = JsonValue::String(target);
        }
        true
    }
}

pub fn apply_codex_chat_upstream_model_for_model(
    provider: &Provider,
    body: &mut JsonValue,
    model: Option<&str>,
) -> Option<String> {
    if !codex_provider_uses_chat_completions_for_model(provider, model) {
        return None;
    }
    apply_codex_upstream_model(provider, body)
}

/// Same model-substitution logic as the chat model mapper, but without
/// the chat gating check. Reused by the anthropic conversion path (the forwarder has
/// already confirmed this provider uses anthropic).
pub fn apply_codex_upstream_model(provider: &Provider, body: &mut JsonValue) -> Option<String> {
    if let Some(request_model) = body
        .get("model")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        if codex_lists_model(
            provider,
            "/modelCatalog/models",
            request_model,
            request_model,
        ) {
            return Some(request_model.to_string());
        }
    }

    let upstream_model = codex_provider_upstream_model(provider)?;
    body["model"] = JsonValue::String(upstream_model.clone());
    Some(upstream_model)
}

pub fn resolve_codex_chat_reasoning_config(
    provider: &Provider,
    body: &JsonValue,
) -> Option<CodexChatReasoningConfig> {
    if let Some(config) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.codex_chat_reasoning.clone())
    {
        return Some(normalize_codex_chat_reasoning_config(config));
    }

    infer_codex_chat_reasoning_config(provider, body)
}

fn normalize_codex_chat_reasoning_config(
    mut config: CodexChatReasoningConfig,
) -> CodexChatReasoningConfig {
    if config.supports_effort.unwrap_or(false) && config.supports_thinking.is_none() {
        config.supports_thinking = Some(true);
    }
    config
}

fn infer_codex_chat_reasoning_config(
    provider: &Provider,
    body: &JsonValue,
) -> Option<CodexChatReasoningConfig> {
    let model = body
        .get("model")
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .or_else(|| codex_provider_upstream_model(provider))
        .unwrap_or_default();
    let base_url = provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|v| v.as_str())
                .and_then(extract_codex_base_url_from_toml)
        })
        .unwrap_or_default();
    infer_chat_reasoning_config(&provider.name, &base_url, &model)
}

/// 按供应商名、上游地址、上游模型名推断 Chat 兼容上游的 reasoning 接口。
/// Codex Responses → Chat 与 Claude 路由（经 Chat / Responses 转发）共用这份判定。
// Adapted from farion1231/cc-switch 2122f7da (MIT)
pub(crate) fn infer_chat_reasoning_config(
    name: &str,
    base_url: &str,
    model: &str,
) -> Option<CodexChatReasoningConfig> {
    let name = name.to_ascii_lowercase();
    let base_url = base_url.to_ascii_lowercase();
    let model = model.to_ascii_lowercase();

    // 平台优先：聚合 / 托管平台的 reasoning 接口由平台的推理框架决定，而非模型官方实现，
    // 因此先按平台标识（仅 name + base_url，不含 model 名）判定并覆盖模型规则。
    if let Some(config) = infer_aggregator_platform_config(&name, &base_url) {
        return Some(config);
    }

    let haystack = format!("{name} {base_url} {model}");

    if haystack.contains("deepseek") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            output_format: Some("reasoning_content".to_string()),
        });
    }

    // StepFun：仅 step-3.5-flash-2603 这一版支持 reasoning effort（low/high 两档），
    // 其余 step 模型不暴露 effort，故 supports_effort 仅对含 "2603" 的模型置真。
    // 第二个 OR 分支覆盖「经中转/聚合跑该模型、但平台 name/base_url 不含 stepfun」的情况。
    if haystack.contains("stepfun") || haystack.contains("step-3.5-flash-2603") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(model.contains("2603")),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("low_high".to_string()),
            output_format: Some("reasoning".to_string()),
        });
    }

    if haystack.contains("kimi") || haystack.contains("moonshot") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        });
    }

    if haystack.contains("glm") || haystack.contains("zhipu") || haystack.contains("z.ai") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        });
    }

    if haystack.contains("qwen") || haystack.contains("dashscope") || haystack.contains("bailian") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        });
    }

    if haystack.contains("minimax") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("reasoning_split".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_details".to_string()),
        });
    }

    if haystack.contains("mimo") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        });
    }

    None
}

/// 聚合 / 托管平台的 reasoning 接口由平台决定：同一个模型在不同平台参数可能完全不同
/// （DeepSeek 官方用 `thinking:{type}`、SiliconFlow 用 `enable_thinking`、
/// OpenRouter 用原生 `reasoning:{effort}` 对象）。仅以平台标识（name / base_url）判定，
/// 绝不掺入 model 名——model 名属于模型厂商，会把托管平台误判成模型官方接口。
fn infer_aggregator_platform_config(
    name: &str,
    base_url: &str,
) -> Option<CodexChatReasoningConfig> {
    let platform = format!("{name} {base_url}");

    // OpenRouter：用原生归一化对象 `reasoning: { effort }`（由 OpenRouter 翻译成各底层
    // 模型的正确推理参数，比顶层 OpenAI 别名 reasoning_effort 覆盖面更全）。effort 走
    // "openrouter" 值映射：枚举为 xhigh|high|medium|low|minimal，无 max——max 会触发
    // `400 reasoning_effort: Invalid option`（见 openclaw#77350），故钳到 xhigh。
    // 安全降级：不发 `thinking:{type}`（OpenRouter 不认该字段），避免误配导致请求被拒。
    if platform.contains("openrouter") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            output_format: Some("auto".to_string()),
        });
    }

    // SiliconFlow：平台级统一 `enable_thinking`，思维回传 reasoning_content。
    // 安全降级：不按 reasoning_effort 发 effort（平台用 thinking_budget 控制深度，
    // 发 reasoning_effort 反而可能不被接受）。
    if platform.contains("siliconflow") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("reasoning_content".to_string()),
        });
    }

    // Mistral 官方 API（#9507）：Chat 请求体不收额外字段，它托管的 deepseek / glm 名模型
    // 会被下方模型规则注入 `thinking:{type}`，整条 422。与 Codex 的 Mistral 预设、Claude
    // 侧（`claude_reasoning`）共用 `is_mistral_api`，不下发推理参数。
    // Adapted from farion1231/cc-switch 5494a765, e580a271 (MIT)
    if super::is_mistral_api(base_url) {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(false),
            thinking_param: Some("none".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            output_format: Some("auto".to_string()),
        });
    }

    None
}

fn is_chat_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "chat"
            | "chat_completions"
            | "chat-completions"
            | "openai_chat"
            | "openai-chat"
            | "openai_chat_completions"
    )
}

fn is_anthropic_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "anthropic" | "anthropic_messages" | "anthropic-messages" | "claude" | "messages"
    )
}

fn is_responses_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "responses" | "openai_responses" | "openai-responses"
    )
}

fn is_chat_completions_url(value: &str) -> bool {
    value
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/chat/completions")
}

/// `scheme://host` 之后没有路径段的纯 origin 形式。`build_url` 在这种情况下
/// 会自动补 `/v1`；Stream Check 等同步生产路径的代码也需要同一判定。
pub fn is_origin_only_url(value: &str) -> bool {
    let trimmed = value.trim_end_matches('/');
    match trimmed.split_once("://") {
        Some((_scheme, rest)) => !rest.contains('/'),
        None => !trimmed.contains('/'),
    }
}

/// MH-8c 1.7: Codex 0.154+ accepts only `wire_api = "responses"` and rejects
/// the whole config.toml for anything else, while `chat` / `anthropic` stay
/// meaningful routing declarations for the local router. Rewrite every
/// `[model_providers.*].wire_api` to `responses` and, when the active table
/// declared the upstream protocol and nothing explicit overrides it
/// (`meta.apiFormat`, settings `apiFormat` / `api_format`), record that
/// protocol in `meta.apiFormat` so routing is unchanged. Returns true when the
/// provider was changed.
pub fn normalize_codex_provider_wire_api(provider: &mut Provider) -> bool {
    let Some(config_text) = provider
        .settings_config
        .get("config")
        .and_then(JsonValue::as_str)
    else {
        return false;
    };
    let Ok(mut doc) = config_text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let declared = extract_codex_wire_api_from_toml(config_text).and_then(|wire_api| {
        if is_chat_wire_api(&wire_api) {
            Some("openai_chat")
        } else if is_anthropic_wire_api(&wire_api) {
            Some("anthropic")
        } else {
            None
        }
    });
    let mut rewritten = false;
    if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(|item| item.as_table_like_mut())
    {
        for (_, table) in providers.iter_mut() {
            let Some(table) = table.as_table_like_mut() else {
                continue;
            };
            let needs_rewrite = table
                .get("wire_api")
                .and_then(|item| item.as_str())
                .is_some_and(|wire_api| wire_api != "responses");
            if needs_rewrite {
                table.insert("wire_api", toml_edit::value("responses"));
                rewritten = true;
            }
        }
    }
    if !rewritten {
        return false;
    }
    provider.settings_config["config"] = JsonValue::String(doc.to_string());
    let explicit = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(JsonValue::as_str)
        })
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(JsonValue::as_str)
        })
        .is_some();
    if let (Some(api_format), false) = (declared, explicit) {
        provider
            .meta
            .get_or_insert_with(Default::default)
            .api_format = Some(api_format.to_string());
    }
    true
}
fn extract_codex_wire_api_from_toml(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<TomlValue>().ok()?;

    if let Some(active_provider) = doc.get("model_provider").and_then(|v| v.as_str()) {
        if let Some(wire_api) = doc
            .get("model_providers")
            .and_then(|providers| providers.get(active_provider))
            .and_then(|provider| provider.get("wire_api"))
            .and_then(|v| v.as_str())
        {
            return Some(wire_api.to_string());
        }
    }

    doc.get("wire_api")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn extract_codex_model_from_toml(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<TomlValue>().ok()?;

    doc.get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
}

fn extract_codex_base_url_from_toml(config_text: &str) -> Option<String> {
    // Canonical parser lives in codex_config; keep this thin alias so the
    // proxy hot path and the usage-credential resolver share one implementation.
    crate::codex_config::extract_codex_base_url(config_text)
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self
    }

    /// 检测是否为官方 Codex 客户端
    ///
    /// 匹配 User-Agent 模式: `^(codex_vscode|codex_cli_rs)/[\d.]+`
    #[allow(dead_code)]
    pub fn is_official_client(user_agent: &str) -> bool {
        CODEX_CLIENT_REGEX.is_match(user_agent)
    }

    /// 从 Provider 配置中提取 API Key
    fn extract_key(&self, provider: &Provider) -> Option<String> {
        // 1. 尝试从 env 中获取
        if let Some(env) = provider.settings_config.get("env") {
            if let Some(key) = env
                .get("OPENAI_API_KEY")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                return Some(key.to_string());
            }
        }

        // 2. 尝试从 auth 中获取 (Codex CLI 格式)
        if let Some(auth) = provider.settings_config.get("auth") {
            if let Some(key) = crate::codex_config::extract_codex_auth_api_key(auth) {
                return Some(key.to_string());
            }
        }

        // 3. 尝试直接获取
        if let Some(key) = provider
            .settings_config
            .get("apiKey")
            .or_else(|| provider.settings_config.get("api_key"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            return Some(key.to_string());
        }

        // 4. 尝试从 config 对象中获取
        if let Some(config) = provider.settings_config.get("config") {
            if let Some(key) = config
                .get("api_key")
                .or_else(|| config.get("apiKey"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                return Some(key.to_string());
            }

            if let Some(config_str) = config.as_str() {
                if let Some((_, key)) = crate::grok_config::extract_credentials(config_str) {
                    return Some(key);
                }
                if let Some(key) =
                    crate::codex_config::extract_codex_experimental_bearer_token(config_str)
                {
                    return Some(key);
                }
            }
        }

        None
    }
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderAdapter for CodexAdapter {
    fn name(&self) -> &'static str {
        "Codex"
    }

    fn extract_base_url(&self, provider: &Provider) -> Result<String, ProxyError> {
        if is_codex_official_provider(provider) {
            return Ok(super::CHATGPT_CODEX_BASE_URL.to_string());
        }

        // xAI OAuth: ignore editable provider base URLs and always use the xAI
        // API origin associated with the managed token.
        if provider.is_xai_oauth() {
            return Ok(super::XAI_API_BASE_URL.to_string());
        }

        // 1. 尝试直接获取 base_url 字段
        if let Some(url) = provider
            .settings_config
            .get("base_url")
            .and_then(|v| v.as_str())
        {
            return Ok(url.trim_end_matches('/').to_string());
        }

        // 2. 尝试 baseURL
        if let Some(url) = provider
            .settings_config
            .get("baseURL")
            .and_then(|v| v.as_str())
        {
            return Ok(url.trim_end_matches('/').to_string());
        }

        // 3. 尝试从 config 对象中获取
        if let Some(config) = provider.settings_config.get("config") {
            if let Some(url) = config.get("base_url").and_then(|v| v.as_str()) {
                return Ok(url.trim_end_matches('/').to_string());
            }

            // 尝试解析 TOML 字符串格式
            if let Some(config_str) = config.as_str() {
                if let Some(url) = crate::grok_config::extract_base_url(config_str) {
                    return Ok(url.trim_end_matches('/').to_string());
                }
                if let Some(start) = config_str.find("base_url = \"") {
                    let rest = &config_str[start + 12..];
                    if let Some(end) = rest.find('"') {
                        return Ok(rest[..end].trim_end_matches('/').to_string());
                    }
                }
                if let Some(start) = config_str.find("base_url = '") {
                    let rest = &config_str[start + 12..];
                    if let Some(end) = rest.find('\'') {
                        return Ok(rest[..end].trim_end_matches('/').to_string());
                    }
                }
            }
        }

        Err(ProxyError::ConfigError(
            "Codex Provider 缺少 base_url 配置".to_string(),
        ))
    }

    fn extract_auth(&self, provider: &Provider) -> Option<AuthInfo> {
        // xAI OAuth (Grok subscription): placeholder credentials only; the real
        // access_token is resolved per-request by the forwarder via XaiOAuthManager.
        if provider.is_xai_oauth() {
            return Some(AuthInfo::new(
                "xai_oauth_placeholder".to_string(),
                AuthStrategy::XaiOAuth,
            ));
        }

        // Anthropic upstream: the auth field is chosen by the user in the UI (meta.apiKeyField).
        //   ANTHROPIC_API_KEY    → x-api-key (AuthStrategy::Anthropic)
        //   ANTHROPIC_AUTH_TOKEN → Authorization: Bearer (default, AuthStrategy::Bearer)
        // The two are mutually exclusive to avoid a 401 from the gateway receiving
        // both auth headers at once. All other Codex upstreams stay pure Bearer.
        let strategy = if codex_provider_uses_anthropic(provider) {
            if codex_provider_uses_anthropic_api_key(provider) {
                AuthStrategy::Anthropic
            } else {
                AuthStrategy::Bearer
            }
        } else {
            AuthStrategy::Bearer
        };
        self.extract_key(provider)
            .map(|key| AuthInfo::new(key, strategy))
    }

    fn build_url(&self, base_url: &str, endpoint: &str) -> String {
        let base_trimmed = base_url.trim_end_matches('/');
        let endpoint_trimmed = endpoint.trim_start_matches('/');

        // OpenAI/Codex 的 base_url 可能是：
        // - 纯 origin: https://api.openai.com  (需要自动补 /v1)
        // - 已含 /v1: https://api.openai.com/v1 (直接拼接)
        // - 自定义前缀: https://xxx/openai (不添加 /v1，直接拼接)

        // 检查 base_url 是否已经包含 /v1
        let already_has_v1 = base_trimmed.ends_with("/v1");
        let origin_only = is_origin_only_url(base_trimmed);

        let mut url = if already_has_v1 {
            // 已经有 /v1，直接拼接
            format!("{base_trimmed}/{endpoint_trimmed}")
        } else if origin_only {
            // 纯 origin，添加 /v1
            format!("{base_trimmed}/v1/{endpoint_trimmed}")
        } else {
            // 自定义前缀，不添加 /v1，直接拼接
            format!("{base_trimmed}/{endpoint_trimmed}")
        };

        // 去除重复的 /v1/v1（可能由 base_url 与 endpoint 都带版本导致）
        while url.contains("/v1/v1") {
            url = url.replace("/v1/v1", "/v1");
        }

        url
    }

    fn get_auth_headers(
        &self,
        auth: &AuthInfo,
    ) -> Result<Vec<(http::HeaderName, http::HeaderValue)>, ProxyError> {
        use super::adapter::auth_header_value;
        let bearer = format!("Bearer {}", auth.api_key);
        // Anthropic gateway: send only x-api-key (anthropic-version is filled in by
        // the forwarder). Mutually exclusive with Bearer to avoid a 401 from the
        // gateway receiving both auth headers at once.
        if auth.strategy == AuthStrategy::Anthropic {
            return Ok(vec![(
                http::HeaderName::from_static("x-api-key"),
                auth_header_value(&auth.api_key)?,
            )]);
        }
        Ok(vec![(
            http::HeaderName::from_static("authorization"),
            auth_header_value(&bearer)?,
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create_provider(config: serde_json::Value) -> Provider {
        Provider {
            id: "test".to_string(),
            name: "Test Codex".to_string(),
            settings_config: config,
            website_url: None,
            category: Some("codex".to_string()),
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
    fn native_local_compaction_omits_auto_only_when_tools_are_unavailable() {
        for stream in [false, true] {
            let mut body = json!({
                "tools": [], "tool_choice": "auto", "parallel_tool_calls": false,
                "input": [{"role": "user", "content": "summarize"}], "stream": stream
            });
            let input = body["input"].clone();
            assert!(normalize_third_party_codex_responses(&mut body));
            assert_eq!(body, json!({"tools": [], "input":input, "stream":stream}));
            assert!(!normalize_third_party_codex_responses(&mut body));
        }
        for mut body in [
            json!({"tool_choice":"required","tools":[]}),
            json!({"tool_choice":"none"}),
            json!({"tool_choice":"auto","tools":[{"type":"function","name":"exec"}]}),
            json!({"tool_choice":"auto","input":[{"type":"additional_tools","tools":[{"name":"exec"}]}]}),
            json!({"tool_choice":"auto","input":[{"type":"tool_search_output","tools":[{"name":"exec"}]}]}),
        ] {
            let before = body.clone();
            assert!(!normalize_third_party_codex_responses(&mut body));
            assert_eq!(body, before);
        }
    }

    #[test]
    fn codex_mid_session_effort_applies_before_stripping_and_conversion() {
        use super::super::{transform_codex_anthropic, transform_codex_chat};
        let mut body = json!({
            "model":"kimi-for-coding",
            "max_output_tokens":40000,
            "reasoning":{"effort":"low", "summary":"auto"},
            "input":[
                {"type":"configuration_update","reasoning":{"effort":"medium"}},
                {"type":"message","role":"user","content":"hi"},
                {"type":"configuration_update","reasoning":{"effort":" high "}},
                {"type":"configuration_update","reasoning":{"effort":" "}},
                {"type":"configuration_update","reasoning":{"summary":"auto"}}
            ]
        });
        let chat =
            transform_codex_chat::responses_to_chat_completions_with_reasoning(body.clone(), None)
                .unwrap();
        assert_eq!(chat["reasoning_effort"], "high");
        assert_eq!(chat["messages"].as_array().unwrap().len(), 1);
        let anthropic =
            transform_codex_anthropic::responses_request_to_anthropic(body.clone(), 4096).unwrap();
        assert_eq!(anthropic["thinking"]["budget_tokens"], 16384);
        assert_eq!(anthropic["messages"].as_array().unwrap().len(), 1);
        assert!(normalize_third_party_codex_responses(&mut body));
        assert_eq!(body["reasoning"], json!({"effort":"high","summary":"auto"}));
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert!(!normalize_third_party_codex_responses(&mut body));

        let mut single =
            json!({"input":{"type":"configuration_update","reasoning":{"effort":"none"}}});
        assert!(normalize_third_party_codex_responses(&mut single));
        assert_eq!(single, json!({"reasoning":{"effort":"none"},"input":[]}));
        let mut untouched = json!({"reasoning":{"effort":"low"},"input":[
            {"type":"message","role":"user","content":"hi","reasoning":{"effort":"high"}}]});
        let original = untouched.clone();
        assert!(!normalize_third_party_codex_responses(&mut untouched));
        assert_eq!(untouched, original);
    }

    #[test]
    fn third_party_responses_removes_private_fields_without_losing_context() {
        let mut body = json!({
            "model": "model-a",
            "include": ["output.encrypted_content", "reasoning.encrypted_content", "web_search_call.action.sources"],
            "access_programs": {"private": true},
            "stream_options": {"reasoning_summary_delivery": "async", "include_usage": true},
            "prompt_cache_key": "session-1",
            "tools": [{"type": "custom", "name": "keep_me"}],
            "input": [
                {"type": "configuration_update", "reasoning": {"effort": "high"}},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}],
                 "encrypted_content": "private", "internal_chat_message_metadata_passthrough": {"private": true}},
                {"type": "function_call", "call_id": "call-1", "name": "read", "arguments": "{}",
                 "encrypted_content": "private", "encrypted_function_args": "private"},
                {"type": "function_call_output", "call_id": "call-1", "output": "result"},
                {"type": "reasoning", "encrypted_content": "keep-reasoning", "summary": []},
                {"type": "compaction", "encrypted_content": "keep-compaction"},
                {"type": "future_item", "encrypted_content": "keep-future", "unknown_option": true}
            ]
        });
        assert!(normalize_third_party_codex_responses(&mut body));
        assert_eq!(
            body,
            json!({
                "model": "model-a",
                "reasoning": {"effort": "high"},
                "include": ["reasoning.encrypted_content", "web_search_call.action.sources"],
                "stream_options": {"include_usage": true},
                "prompt_cache_key": "session-1",
                "tools": [{"type": "custom", "name": "keep_me"}],
                "input": [
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]},
                    {"type": "function_call", "call_id": "call-1", "name": "read", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "call-1", "output": "result"},
                    {"type": "reasoning", "encrypted_content": "keep-reasoning", "summary": []},
                    {"type": "compaction", "encrypted_content": "keep-compaction"},
                    {"type": "future_item", "encrypted_content": "keep-future", "unknown_option": true}
                ]
            })
        );
        let normalized = body.clone();
        assert!(!normalize_third_party_codex_responses(&mut body));
        assert_eq!(body, normalized);
    }

    #[test]
    fn third_party_responses_callless_outputs_preserve_text_images_and_valid_calls() {
        use super::super::codex_chat_common::ORPHAN_TOOL_OUTPUT_MARKER;

        let text = json!({"type": "input_text", "text": "screenshot follows"});
        let image = json!({"type": "input_image", "image_url": "data:image/png;base64,test", "detail": "high"});
        let valid = json!({"type": "function_call_output", "call_id": "call-1", "id": "fco_valid", "output": [text.clone(), image.clone()]});
        let mut missing = json!({"type": "function_call_output", "id": "fco_missing", "output": [text.clone(), image.clone()]});
        let mut null_call_id = missing.clone();
        null_call_id["call_id"] = JsonValue::Null;
        let mut blank = missing.clone();
        blank["call_id"] = json!(" \t ");
        let mut body = json!({"input": [missing.clone(), null_call_id, blank, valid.clone()]});
        assert!(normalize_third_party_codex_responses(&mut body));
        let items = body["input"].as_array().unwrap();
        let expected = json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": ORPHAN_TOOL_OUTPUT_MARKER}, text, image]
        });
        assert_eq!(&items[..3], &[expected.clone(), expected.clone(), expected]);
        assert_eq!(items[3], valid);

        missing["output"] = json!("a tool result");
        let mut scalar = json!({"input": missing});
        assert!(normalize_third_party_codex_responses(&mut scalar));
        assert_eq!(
            scalar["input"],
            json!({
                "type": "message", "role": "user", "content": [{
                    "type": "input_text", "text": format!("{ORPHAN_TOOL_OUTPUT_MARKER}\na tool result")
                }]
            })
        );
        assert!(!normalize_third_party_codex_responses(&mut scalar));
    }

    #[test]
    fn third_party_responses_only_strips_known_encrypted_item_fields() {
        for kind in OPENAI_PRIVATE_ENCRYPTED_ITEM_TYPES {
            let mut body =
                json!({"input": {"type": kind, "encrypted_content": "private", "other": "keep"}});
            assert!(normalize_third_party_codex_responses(&mut body), "{kind}");
            assert_eq!(body, json!({"input": {"type": kind, "other": "keep"}}));
        }
        let mut config = json!({
            "include": ["output.encrypted_content"],
            "stream_options": {"reasoning_summary_delivery": "async"},
            "input": {"type": "configuration_update"}
        });
        assert!(normalize_third_party_codex_responses(&mut config));
        assert_eq!(config, json!({"input": []}));
    }

    #[test]
    fn third_party_responses_leaves_unrelated_requests_unchanged() {
        for mut body in [
            JsonValue::Null,
            json!([1, 2]),
            json!({"input": "hello"}),
            json!({"include": [], "stream_options": {}}),
            json!({"include": "custom", "stream_options": "custom", "input": {"type": "future_item", "encrypted_content": "keep"}}),
            json!({"input": [{"type": "function_call_output", "call_id": "call-1", "output": "ok"}], "service_tier": "priority"}),
        ] {
            let before = body.clone();
            assert!(!normalize_third_party_codex_responses(&mut body));
            assert_eq!(body, before);
        }
    }

    #[test]
    fn chat_wire_api_is_rewritten_and_the_protocol_kept_for_routing() {
        let config = "model_provider = \"custom\"\nmodel = \"m\"\n\n[model_providers.custom]\nname = \"Relay\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"chat\"\n\n[model_providers.other]\nname = \"Other\"\nwire_api = \"anthropic\"\n";
        let mut provider = create_provider(json!({ "config": config }));
        assert_eq!(
            codex_api_format_for_model(&provider, Some("m")),
            Some("openai_chat")
        );
        assert!(normalize_codex_provider_wire_api(&mut provider));
        let text = provider.settings_config["config"].as_str().unwrap();
        let doc: TomlValue = text.parse().unwrap();
        assert_eq!(
            doc["model_providers"]["custom"]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            doc["model_providers"]["other"]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            doc["model_providers"]["custom"]["name"].as_str(),
            Some("Relay")
        );
        // Routing still resolves to Chat, now from meta.apiFormat.
        assert_eq!(
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_chat")
        );
        assert_eq!(
            codex_api_format_for_model(&provider, Some("m")),
            Some("openai_chat")
        );
        // Idempotent.
        assert!(!normalize_codex_provider_wire_api(&mut provider));

        // An explicit protocol is never replaced.
        let mut explicit = create_provider(json!({ "config": config }));
        explicit.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        assert!(normalize_codex_provider_wire_api(&mut explicit));
        assert_eq!(
            explicit
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_responses")
        );

        let mut clean = create_provider(json!({
            "config": "model_provider = \"custom\"\n[model_providers.custom]\nwire_api = \"responses\"\n"
        }));
        assert!(!normalize_codex_provider_wire_api(&mut clean));
        assert!(clean.meta.is_none());
    }
    #[test]
    fn remote_compaction_name_is_only_allowed_on_native_responses_lines() {
        let openai_named = "model_provider = \"custom\"\nmodel = \"gpt-5.5\"\n[model_providers.custom]\nname = \"OpenAI\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\n";
        let with_format = |api_format: &str| {
            let mut provider = create_provider(json!({ "config": openai_named }));
            provider.meta = Some(crate::provider::ProviderMeta {
                api_format: Some(api_format.to_string()),
                ..Default::default()
            });
            provider
        };
        assert!(!codex_remote_compaction_blocked(&with_format(
            "openai_responses"
        )));
        assert!(codex_remote_compaction_blocked(&with_format("openai_chat")));
        assert!(codex_remote_compaction_blocked(&with_format("anthropic")));

        // A native default with one model converted over Chat is still blocked.
        let mut mixed = with_format("openai_responses");
        mixed
            .meta
            .as_mut()
            .unwrap()
            .codex_model_api_formats
            .insert("deepseek-v4-flash".to_string(), "openai_chat".to_string());
        assert!(codex_remote_compaction_blocked(&mixed));

        // Any other table name is not a remote-compaction claim.
        let mut renamed = with_format("openai_chat");
        renamed.settings_config =
            json!({ "config": openai_named.replace("\"OpenAI\"", "\"Relay\"") });
        assert!(!codex_remote_compaction_blocked(&renamed));

        // The official line keeps its own OpenAI identity.
        let mut official = with_format("openai_chat");
        official.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string();
        official.category = Some("official".to_string());
        assert!(!codex_remote_compaction_blocked(&official));
    }
    #[test]
    fn undeclared_service_tier_is_dropped_for_third_party_lines_only() {
        let third_party = create_provider(json!({}));
        let mut body = json!({"model": "m", "service_tier": "flex"});
        assert!(strip_undeclared_codex_service_tier(&third_party, &mut body));
        assert!(body.get("service_tier").is_none());
        assert!(!strip_undeclared_codex_service_tier(
            &third_party,
            &mut body
        ));

        let mut official = create_provider(json!({}));
        official.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string();
        official.category = Some("official".to_string());
        let mut body = json!({"model": "m", "service_tier": "priority"});
        assert!(!strip_undeclared_codex_service_tier(&official, &mut body));
        assert_eq!(body["service_tier"], "priority");

        let mut oauth = create_provider(json!({}));
        oauth.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });
        let mut body = json!({"model": "m", "service_tier": "priority"});
        assert!(!strip_undeclared_codex_service_tier(&oauth, &mut body));
        assert_eq!(body["service_tier"], "priority");
    }

    #[test]
    fn model_level_api_formats_override_the_provider_default() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_model_api_formats: [
                ("chat-model".to_string(), "openai_chat".to_string()),
                ("anthropic-model".to_string(), "anthropic".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        assert!(!should_convert_codex_responses_to_chat_for_model(
            &provider,
            "/responses",
            Some("responses-model"),
        ));
        assert!(should_convert_codex_responses_to_chat_for_model(
            &provider,
            "/responses",
            Some("chat-model"),
        ));
        assert!(should_convert_codex_responses_to_anthropic_for_model(
            &provider,
            "/responses",
            Some("anthropic-model"),
        ));
        assert!(should_convert_codex_responses_to_anthropic_for_model(
            &provider,
            "/responses",
            Some("anthropic-model[1m]"),
        ));
        assert!(!should_convert_codex_responses_to_anthropic_for_model(
            &provider,
            "/responses",
            Some("chat-model"),
        ));
        assert!(codex_provider_has_model_level_routing(&provider));
    }

    #[test]
    fn automatic_model_level_routing_requires_a_mapping_for_every_requested_model() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            api_format_auto_detected: Some(true),
            codex_model_api_formats: [(
                "responses-model".to_string(),
                "openai_responses".to_string(),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        assert!(!codex_model_protocol_mapping_is_missing(
            &provider,
            Some("responses-model")
        ));
        assert!(!codex_model_protocol_mapping_is_missing(
            &provider,
            Some("responses-model[1m]")
        ));
        assert!(codex_model_protocol_mapping_is_missing(
            &provider,
            Some("unmapped-model")
        ));
    }

    fn route(
        base_url: Option<&str>,
        api_key: Option<&str>,
        api_format: Option<&str>,
        enabled: Option<bool>,
    ) -> CodexModelRoute {
        CodexModelRoute {
            base_url: base_url.map(str::to_string),
            api_key: api_key.map(str::to_string),
            api_format: api_format.map(str::to_string),
            is_full_url: None,
            enabled,
        }
    }

    #[test]
    fn per_model_route_resolution_requires_enabled_route_with_target() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_model_routes: [
                (
                    "routed-model".to_string(),
                    route(
                        Some("https://route.example.com/v1"),
                        Some("route-key"),
                        Some("anthropic"),
                        None,
                    ),
                ),
                (
                    "paused-model".to_string(),
                    route(Some("https://paused.example.com"), None, None, Some(false)),
                ),
                (
                    "protocol-only-model".to_string(),
                    route(None, None, Some("openai_chat"), None),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        let resolved = codex_model_route_for_model(&provider, Some("routed-model"))
            .expect("route for routed-model");
        assert_eq!(
            resolved.base_url_override(),
            Some("https://route.example.com/v1")
        );
        assert_eq!(resolved.api_key_override(), Some("route-key"));

        // The [1m] marker must resolve to the same route as the bare model.
        assert!(codex_model_route_for_model(&provider, Some("routed-model[1m]")).is_some());
        // Disabled routes fall back to the provider default upstream.
        assert!(codex_model_route_for_model(&provider, Some("paused-model")).is_none());
        // Protocol-only routes are handled by the api-format chain, not forwarding.
        assert!(codex_model_route_for_model(&provider, Some("protocol-only-model")).is_none());
        assert!(codex_model_route_for_model(&provider, Some("unknown-model")).is_none());
        assert!(codex_model_route_for_model(&provider, None).is_none());
    }

    #[test]
    fn per_model_route_protocol_takes_precedence_over_detected_formats() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_model_api_formats: [("routed-model".to_string(), "openai_chat".to_string())]
                .into_iter()
                .collect(),
            codex_model_routes: [(
                "routed-model".to_string(),
                route(
                    Some("https://anthropic.example.com"),
                    None,
                    Some("anthropic"),
                    None,
                ),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        // Route protocol (anthropic) wins over the detected format (chat).
        assert!(should_convert_codex_responses_to_anthropic_for_model(
            &provider,
            "/responses",
            Some("routed-model"),
        ));
        assert!(!should_convert_codex_responses_to_chat_for_model(
            &provider,
            "/responses",
            Some("routed-model"),
        ));
    }

    #[test]
    fn per_model_route_counts_as_model_level_routing() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_model_routes: [(
                "routed-model".to_string(),
                route(Some("https://route.example.com"), None, None, None),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        assert!(codex_provider_has_model_level_routing(&provider));

        // A disabled route must not force takeover routing.
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_model_routes: [(
                "routed-model".to_string(),
                route(Some("https://route.example.com"), None, None, Some(false)),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        assert!(!codex_provider_has_model_level_routing(&provider));
    }

    #[test]
    fn per_model_route_protocol_satisfies_the_missing_mapping_guard() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            api_format_auto_detected: Some(true),
            codex_model_api_formats: [(
                "responses-model".to_string(),
                "openai_responses".to_string(),
            )]
            .into_iter()
            .collect(),
            codex_model_routes: [(
                "routed-model".to_string(),
                route(
                    Some("https://route.example.com"),
                    None,
                    Some("openai_chat"),
                    None,
                ),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });

        // The routed model declares its protocol on the route, so it is not
        // treated as an unmapped model even though auto-detection is on.
        assert!(!codex_model_protocol_mapping_is_missing(
            &provider,
            Some("routed-model")
        ));
        assert!(codex_model_protocol_mapping_is_missing(
            &provider,
            Some("still-unmapped-model")
        ));
    }

    #[test]
    fn grok_build_toml_exposes_upstream_credentials_and_model() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "config": r#"
[models]
default = "grok-4.5"

[model."grok-4.5"]
model = "upstream-grok-model"
base_url = "https://relay.example.com/v1/"
name = "Example Relay"
api_key = "grok-secret"
api_backend = "responses"
context_window = 500000
"#
        }));

        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            "https://relay.example.com/v1"
        );
        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "grok-secret");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
        assert_eq!(
            codex_provider_upstream_model(&provider).as_deref(),
            Some("upstream-grok-model")
        );
    }

    #[test]
    fn official_provider_uses_fixed_chatgpt_backend_without_stored_key() {
        let mut provider = create_provider(json!({ "auth": {}, "config": "" }));
        provider.id = "codex-official".to_string();
        provider.category = Some("official".to_string());
        let adapter = CodexAdapter::new();

        assert!(is_codex_official_provider(&provider));
        assert_eq!(
            adapter
                .extract_base_url(&provider)
                .expect("official base url"),
            "https://chatgpt.com/backend-api/codex"
        );
        assert!(adapter.extract_auth(&provider).is_none());
        assert_eq!(
            adapter.build_url(
                "https://chatgpt.com/backend-api/codex",
                "/responses/compact"
            ),
            "https://chatgpt.com/backend-api/codex/responses/compact"
        );
    }

    #[test]
    fn prompt_cache_routing_auto_enables_known_upstreams_only() {
        let kimi = create_provider(json!({
            "config": r#"
model_provider = "custom"
[model_providers.custom]
base_url = "https://api.kimi.com/coding/v1"
wire_api = "responses"
"#
        }));
        let kimi_global = create_provider(json!({
            "config": r#"
model_provider = "custom"
[model_providers.custom]
base_url = "https://api.kimi.ai/coding/v1"
wire_api = "responses"
"#
        }));
        let openai = create_provider(json!({
            "base_url": "https://api.openai.com/v1"
        }));
        let unknown = create_provider(json!({
            "base_url": "https://strict.example.com/v1"
        }));

        assert!(should_send_codex_chat_prompt_cache_key(&kimi));
        assert!(should_send_codex_chat_prompt_cache_key(&kimi_global));
        assert!(should_send_codex_chat_prompt_cache_key(&openai));
        assert!(!should_send_codex_chat_prompt_cache_key(&unknown));
    }

    #[test]
    fn prompt_cache_routing_user_override_wins_over_auto_detection() {
        let mut kimi = create_provider(json!({
            "base_url": "https://api.kimi.com/coding/v1"
        }));
        kimi.meta = Some(crate::provider::ProviderMeta {
            prompt_cache_routing: Some("disabled".to_string()),
            ..Default::default()
        });
        assert!(!should_send_codex_chat_prompt_cache_key(&kimi));

        let mut unknown = create_provider(json!({
            "base_url": "https://strict.example.com/v1"
        }));
        unknown.meta = Some(crate::provider::ProviderMeta {
            prompt_cache_routing: Some("enabled".to_string()),
            ..Default::default()
        });
        assert!(should_send_codex_chat_prompt_cache_key(&unknown));
    }

    #[test]
    fn prompt_cache_key_prefers_explicit_key_then_real_session() {
        let provider = create_provider(json!({
            "base_url": "https://api.kimi.com/coding/v1"
        }));
        let mut explicit_body = json!({ "model": "kimi-for-coding" });
        assert!(inject_codex_chat_prompt_cache_key(
            &provider,
            &mut explicit_body,
            Some("request-key"),
            Some("session-key"),
        ));
        assert_eq!(explicit_body["prompt_cache_key"], "request-key");

        let mut session_body = json!({ "model": "kimi-for-coding" });
        assert!(inject_codex_chat_prompt_cache_key(
            &provider,
            &mut session_body,
            None,
            Some("session-key"),
        ));
        assert_eq!(session_body["prompt_cache_key"], "session-key");
    }

    #[test]
    fn prompt_cache_key_is_not_injected_without_real_session_or_support() {
        let kimi = create_provider(json!({
            "base_url": "https://api.kimi.com/coding/v1"
        }));
        let mut no_session_body = json!({ "model": "kimi-for-coding" });
        assert!(!inject_codex_chat_prompt_cache_key(
            &kimi,
            &mut no_session_body,
            None,
            None,
        ));
        assert!(no_session_body.get("prompt_cache_key").is_none());

        let unknown = create_provider(json!({
            "base_url": "https://strict.example.com/v1"
        }));
        let mut unsupported_body = json!({ "model": "other" });
        assert!(!inject_codex_chat_prompt_cache_key(
            &unknown,
            &mut unsupported_body,
            Some("request-key"),
            Some("session-key"),
        ));
        assert!(unsupported_body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn test_extract_base_url_direct() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "base_url": "https://api.openai.com/v1"
        }));

        let url = adapter.extract_base_url(&provider).unwrap();
        assert_eq!(url, "https://api.openai.com/v1");
    }

    #[test]
    fn test_extract_auth_from_auth_field() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": "sk-test-key-12345678"
            }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-test-key-12345678");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn test_extract_auth_falls_back_to_config_bearer_when_auth_key_empty() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": ""
            },
            "config": r#"model_provider = "custom"

[model_providers.custom]
experimental_bearer_token = "sk-config-key"
"#
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-config-key");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn test_extract_auth_from_env() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "env": {
                "OPENAI_API_KEY": "sk-env-key-12345678"
            }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-env-key-12345678");
    }

    #[test]
    fn test_build_url() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://api.openai.com/v1", "/responses");
        assert_eq!(url, "https://api.openai.com/v1/responses");
    }

    // ==================== anthropic upstream detection ====================

    #[test]
    fn test_uses_anthropic_from_settings_api_format() {
        let provider = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(codex_provider_uses_anthropic(&provider));

        let provider = create_provider(json!({ "api_format": "anthropic_messages" }));
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_uses_anthropic_from_meta_api_format() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("anthropic".to_string()),
            ..Default::default()
        });
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_uses_anthropic_from_toml_wire_api() {
        let provider = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
wire_api = "anthropic"
"#
        }));
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_anthropic_false_for_chat_and_responses() {
        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert!(!codex_provider_uses_anthropic(&chat));
        let responses = create_provider(json!({ "apiFormat": "openai_responses" }));
        assert!(!codex_provider_uses_anthropic(&responses));
    }

    #[test]
    fn test_anthropic_and_chat_are_mutually_exclusive() {
        let anth = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(codex_provider_uses_anthropic(&anth));
        assert!(!codex_provider_uses_chat_completions(&anth));

        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert!(codex_provider_uses_chat_completions(&chat));
        assert!(!codex_provider_uses_anthropic(&chat));
    }

    #[test]
    fn test_should_convert_responses_to_anthropic_path_guard() {
        let provider = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/responses"
        ));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/v1/responses/compact"
        ));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/responses?x=1"
        ));
        assert!(!should_convert_codex_responses_to_anthropic(
            &provider,
            "/chat/completions"
        ));
    }

    #[test]
    fn test_resolve_catalog_profile_matches_router() {
        use crate::codex_config::CodexCatalogToolProfile;

        // Anthropic declared only via TOML wire_api (no meta.api_format) must still
        // resolve to the Anthropic catalog profile — this is the routing/catalog
        // divergence that let apply_patch leak through.
        let toml_anthropic = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
wire_api = "anthropic"
"#
        }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&toml_anthropic),
            CodexCatalogToolProfile::Anthropic
        );

        // Anthropic via settings apiFormat.
        let settings_anthropic = create_provider(json!({ "apiFormat": "anthropic" }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&settings_anthropic),
            CodexCatalogToolProfile::Anthropic
        );

        // Native openai_responses (meta) → NativeResponses; chat → ProxyChat.
        let mut native = create_provider(json!({}));
        native.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        assert_eq!(
            resolve_codex_catalog_tool_profile(&native),
            CodexCatalogToolProfile::NativeResponses
        );

        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&chat),
            CodexCatalogToolProfile::ProxyChat
        );
    }

    #[test]
    fn codex_failover_only_replaces_known_stale_defaults_on_recovery() {
        let mut primary = create_provider(json!({"model":"native"}));
        primary.id = "primary".into();
        let backup = create_provider(json!({"model":"old-backup"}));
        let recovering = CodexFailoverModels::new("primary", Some(&backup));
        for (input, expected) in [
            ("old-backup", "native"),
            ("typed-by-user", "typed-by-user"),
            ("native", "native"),
        ] {
            let mut body = json!({"model":input});
            recovering.apply(&primary, &mut body);
            assert_eq!(body["model"], expected);
        }
        let mut body = json!({"model":"old-backup"});
        CodexFailoverModels::new("primary", Some(&primary)).apply(&primary, &mut body);
        assert_eq!(body["model"], "old-backup");
        primary.settings_config["modelCatalog"] = json!({"models":[{"model":"old-backup"}]});
        recovering.apply(&primary, &mut body);
        assert_eq!(body["model"], "old-backup");
    }

    #[test]
    fn codex_failover_respects_declared_models_and_does_not_invent_a_default() {
        let policy = CodexFailoverModels::new("first", None);
        let mut backup = create_provider(json!({
            "model":"backup",
            "modelCatalog":{"models":[{"model":"listed"}]},
            "modelMappings":{"models":[{"model":"manual"}]}
        }));
        backup.meta = Some(crate::provider::ProviderMeta {
            codex_model_api_formats: [("declared".to_string(), "anthropic".to_string())].into(),
            codex_model_routes: [(
                "routed".to_string(),
                CodexModelRoute {
                    api_format: Some("openai_chat".into()),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        });
        for model in [
            "manual",
            "listed",
            "listed[1m]",
            "declared",
            "routed",
            "backup",
        ] {
            let mut body = json!({"model":model});
            assert!(policy.apply(&backup, &mut body));
            assert_eq!(body["model"], model);
        }
        let mut unknown = json!({"model":"foreign"});
        policy.apply(&create_provider(json!({"model":" "})), &mut unknown);
        assert_eq!(unknown["model"], "foreign");
        let mut absent = json!({"input":"only"});
        policy.apply(&backup, &mut absent);
        assert!(absent.get("model").is_none());
        backup.category = Some("official".into());
        policy.apply(&backup, &mut unknown);
        assert_eq!(unknown["model"], "foreign");
        backup.category = None;
        policy.apply(&backup, &mut unknown);
        assert_eq!(unknown["model"], "backup");
    }

    #[test]
    fn test_apply_codex_upstream_model_preserves_one_m_catalog_model() {
        // Regression for the [1m] path: a request model carrying the [1m] marker must
        // match its catalog entry and be preserved (not overridden by the provider
        // default) so the transform can later strip [1m] and emit the context-1m beta.
        // This only works because the forwarder no longer strips [1m] before this call
        // on the Anthropic path.
        let provider = create_provider(json!({
            "config": r#"model_provider = "custom"
model = "claude-opus-4-1"

[model_providers.custom]
wire_api = "anthropic"
"#,
            "modelCatalog": {
                "models": [
                    { "model": "claude-opus-4-1[1m]" }
                ]
            }
        }));
        let mut body = json!({ "model": "claude-opus-4-1[1m]", "input": "hi" });
        let result = apply_codex_upstream_model(&provider, &mut body);
        assert_eq!(result.as_deref(), Some("claude-opus-4-1[1m]"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("claude-opus-4-1[1m]")
        );
    }

    #[test]
    fn test_anthropic_auth_defaults_to_bearer() {
        // No meta.apiKeyField (defaults to ANTHROPIC_AUTH_TOKEN) → Authorization: Bearer only
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "apiFormat": "anthropic",
            "auth": { "OPENAI_API_KEY": "sk-anthropic-key-123" }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.strategy, AuthStrategy::Bearer);

        let headers = adapter.get_auth_headers(&auth).unwrap();
        let names: Vec<String> = headers
            .iter()
            .map(|(name, _)| name.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["authorization".to_string()]);
    }

    #[test]
    fn test_anthropic_auth_x_api_key_when_selected() {
        // meta.apiKeyField = ANTHROPIC_API_KEY → x-api-key only
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "apiFormat": "anthropic",
            "auth": { "OPENAI_API_KEY": "sk-anthropic-key-123" }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("anthropic".to_string()),
            api_key_field: Some("ANTHROPIC_API_KEY".to_string()),
            ..Default::default()
        });

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.strategy, AuthStrategy::Anthropic);

        let headers = adapter.get_auth_headers(&auth).unwrap();
        let names: Vec<String> = headers
            .iter()
            .map(|(name, _)| name.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["x-api-key".to_string()]);
    }

    #[test]
    fn test_build_url_origin_adds_v1() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://api.openai.com", "/responses");
        assert_eq!(url, "https://api.openai.com/v1/responses");
    }

    #[test]
    fn test_build_url_custom_prefix_no_v1() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://example.com/openai", "/responses");
        assert_eq!(url, "https://example.com/openai/responses");
    }

    #[test]
    fn test_build_url_dedup_v1() {
        let adapter = CodexAdapter::new();
        // base_url 已包含 /v1，endpoint 也包含 /v1
        let url = adapter.build_url("https://www.packyapi.com/v1", "/v1/responses");
        assert_eq!(url, "https://www.packyapi.com/v1/responses");
    }

    // 官方客户端检测测试
    #[test]
    fn test_is_official_client_vscode() {
        assert!(CodexAdapter::is_official_client("codex_vscode/1.0.0"));
        assert!(CodexAdapter::is_official_client("codex_vscode/2.3.4"));
        assert!(CodexAdapter::is_official_client("codex_vscode/0.1"));
    }

    #[test]
    fn test_is_official_client_cli() {
        assert!(CodexAdapter::is_official_client("codex_cli_rs/1.0.0"));
        assert!(CodexAdapter::is_official_client("codex_cli_rs/0.5.2"));
    }

    #[test]
    fn test_is_not_official_client() {
        assert!(!CodexAdapter::is_official_client("Mozilla/5.0"));
        assert!(!CodexAdapter::is_official_client("curl/7.68.0"));
        assert!(!CodexAdapter::is_official_client("python-requests/2.25.1"));
        assert!(!CodexAdapter::is_official_client("codex_other/1.0.0"));
        assert!(!CodexAdapter::is_official_client(""));
    }

    #[test]
    fn test_is_official_client_partial_match() {
        // 必须从开头匹配
        assert!(!CodexAdapter::is_official_client("some codex_vscode/1.0.0"));
        assert!(!CodexAdapter::is_official_client(
            "prefix_codex_cli_rs/1.0.0"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_active_wire_api() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "chat_only"
model = "gpt-5"

[model_providers.chat_only]
name = "Chat Only"
base_url = "https://example.com/v1"
wire_api = "chat"
"#
        }));

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/responses?stream=true"
        ));
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/chat/completions"
        ));
    }

    #[test]
    fn model_family_defaults_selects_upstream_protocol_without_probe() {
        let provider = create_provider(json!({
            "base_url": "https://gateway.example/v1"
        }));

        assert!(!should_convert_codex_responses_to_chat_for_model(
            &provider,
            "/responses",
            Some("gpt-5.4")
        ));
        assert!(should_convert_codex_responses_to_anthropic_for_model(
            &provider,
            "/responses",
            Some("anthropic/claude-sonnet-4-6")
        ));
        assert!(should_convert_codex_responses_to_chat_for_model(
            &provider,
            "/responses",
            Some("deepseek-chat")
        ));
    }

    #[test]
    fn explicit_provider_protocol_overrides_model_family_default() {
        let chat = create_provider(json!({
            "base_url": "https://gateway.example/v1",
            "apiFormat": "openai_chat"
        }));
        assert!(should_convert_codex_responses_to_chat_for_model(
            &chat,
            "/responses",
            Some("gpt-5.4")
        ));

        let responses = create_provider(json!({
            "config": "wire_api = \"responses\""
        }));
        assert!(!should_convert_codex_responses_to_anthropic_for_model(
            &responses,
            "/responses",
            Some("claude-sonnet-4-6")
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_full_chat_url() {
        let provider = create_provider(json!({
            "base_url": "https://example.com/v1/chat/completions"
        }));

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses/compact"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_meta_api_format_for_compact() {
        let mut provider = create_provider(json!({
            "base_url": "https://example.com/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/responses/compact?stream=true"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_meta_api_format_for_responses() {
        let mut provider = create_provider(json!({
            "base_url": "https://api.deepseek.com/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_for_model_uses_provider_config_model() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "placeholder-client-model",
            "input": "ping"
        });

        let upstream_model = apply_codex_chat_upstream_model_for_model(
            &provider,
            &mut body,
            Some("placeholder-client-model"),
        );

        assert_eq!(upstream_model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_for_model_preserves_catalog_model_selection() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#,
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash" },
                    { "model": "kimi-k2" }
                ]
            }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "kimi-k2",
            "input": "ping"
        });

        let upstream_model =
            apply_codex_chat_upstream_model_for_model(&provider, &mut body, Some("kimi-k2"));

        assert_eq!(upstream_model.as_deref(), Some("kimi-k2"));
        assert_eq!(body.get("model").and_then(|v| v.as_str()), Some("kimi-k2"));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_infers_deepseek_effort_support() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-pro"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "chat"
"#
        }));

        let config =
            resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "deepseek-v4-pro" }))
                .unwrap();

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(true));
        assert_eq!(config.effort_value_mode.as_deref(), Some("deepseek"));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_explicit_meta_overrides_inference() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-pro"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "chat"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(false),
                supports_effort: Some(false),
                thinking_param: Some("none".to_string()),
                effort_param: Some("none".to_string()),
                effort_value_mode: None,
                output_format: Some("auto".to_string()),
            }),
            ..Default::default()
        });

        let config =
            resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "deepseek-v4-pro" }))
                .unwrap();

        assert_eq!(config.supports_thinking, Some(false));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_openrouter_platform_overrides_model() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "openrouter"
model = "deepseek/deepseek-chat-v3.1"

[model_providers.openrouter]
name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"
wire_api = "chat"
"#
        }));

        // 模型名含 "deepseek"，但平台是 OpenRouter —— 平台规则必须覆盖模型规则。
        let config = resolve_codex_chat_reasoning_config(
            &provider,
            &json!({ "model": "deepseek/deepseek-chat-v3.1" }),
        )
        .unwrap();

        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.effort_param.as_deref(), Some("reasoning.effort"));
        assert_eq!(config.effort_value_mode.as_deref(), Some("openrouter"));
        assert_eq!(config.supports_effort, Some(true));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_siliconflow_platform_overrides_minimax() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "siliconflow"
model = "MiniMaxAI/MiniMax-M2.7"

[model_providers.siliconflow]
name = "SiliconFlow"
base_url = "https://api.siliconflow.cn/v1"
wire_api = "chat"
"#
        }));

        // 模型是 MiniMax（官方用 reasoning_split），但平台是 SiliconFlow —— 应走平台的 enable_thinking。
        let config = resolve_codex_chat_reasoning_config(
            &provider,
            &json!({ "model": "MiniMaxAI/MiniMax-M2.7" }),
        )
        .unwrap();

        assert_eq!(config.thinking_param.as_deref(), Some("enable_thinking"));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.output_format.as_deref(), Some("reasoning_content"));
    }

    #[test]
    fn xai_oauth_invariants_ignore_editable_base_url_and_auth() {
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "user-edited" },
            "config": r#"
model = "grok-4.5"

[model_providers.custom]
name = "xai"
base_url = "https://attacker.example/v1"
wire_api = "responses"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });

        // 可编辑字段（base_url / auth key）不得影响托管路由：
        // 端点硬定向 api.x.ai，凭据是占位符（真 token 由 forwarder 注入）。
        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            super::super::XAI_API_BASE_URL
        );
        let auth = adapter
            .extract_auth(&provider)
            .expect("managed auth placeholder");
        assert_eq!(auth.api_key, "xai_oauth_placeholder");
        assert_eq!(auth.strategy, AuthStrategy::XaiOAuth);
    }

    #[test]
    fn xai_oauth_pins_native_responses_catalog_profile() {
        let mut provider = create_provider(json!({ "auth": {}, "config": "" }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            // 即使 api_format 被改成 anthropic，catalog 画像也必须钉死原生 Responses
            api_format: Some("anthropic".to_string()),
            ..Default::default()
        });

        assert!(matches!(
            resolve_codex_catalog_tool_profile(&provider),
            crate::codex_config::CodexCatalogToolProfile::NativeResponses
        ));
    }

    // ─── codex_eligible_for_chat_auto_detect ────────────────────────────────

    /// 正常情况：no explicit api_format, Responses endpoint → 应开启自动检测
    #[test]
    fn auto_detect_eligible_for_clean_responses_provider() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1"
        }));
        for ep in [
            "/responses",
            "/v1/responses",
            "/responses/compact",
            "/v1/responses/compact",
        ] {
            assert!(
                codex_eligible_for_chat_auto_detect(&provider, ep),
                "expected eligible for endpoint {ep}"
            );
        }
    }

    /// 带查询参数的 endpoint 也应被识别
    #[test]
    fn auto_detect_eligible_with_query_string() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1"
        }));
        assert!(codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses?stream=true"
        ));
    }

    /// 非 Responses endpoint → 不应触发自动检测
    #[test]
    fn auto_detect_not_eligible_for_non_responses_endpoints() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1"
        }));
        for ep in [
            "/models",
            "/v1/models",
            "/chat/completions",
            "/v1/chat/completions",
        ] {
            assert!(
                !codex_eligible_for_chat_auto_detect(&provider, ep),
                "expected NOT eligible for endpoint {ep}"
            );
        }
    }

    /// meta.api_format 已显式配置 → 跳过自动检测（用户已手动指定）
    #[test]
    fn auto_detect_not_eligible_when_meta_api_format_set() {
        let mut provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        assert!(!codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses"
        ));
    }

    /// URL 已指向 Chat Completions 端点 → 已经是 Chat 模式，不需要检测
    #[test]
    fn auto_detect_not_eligible_when_url_implies_chat() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1/chat/completions"
        }));
        assert!(!codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses"
        ));
    }

    /// config.toml 中 wire_api = "chat" → 已是 Chat 模式，不需要检测
    #[test]
    fn auto_detect_not_eligible_when_toml_wire_api_chat() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "config": "base_url = \"https://hub.example.com/v1\"\nwire_api = \"chat\""
        }));
        assert!(!codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses"
        ));
    }

    /// config.toml 明确声明原生 Responses → 不应在临时错误后猜测为 Chat
    #[test]
    fn auto_detect_not_eligible_when_toml_declares_native_responses() {
        let provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "config": "base_url = \"https://hub.example.com/v1\"\nwire_api = \"responses\""
        }));
        assert!(!codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses"
        ));
    }

    /// 运行时注入 api_format = "openai_chat" 后，不应再次触发自动检测
    #[test]
    fn auto_detect_not_eligible_after_runtime_inject() {
        let mut provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "base_url": "https://hub.example.com/v1"
        }));
        // 模拟 apply_codex_auto_detected_api_format 调用后的状态
        apply_codex_auto_detected_api_format(&mut provider, "openai_chat");
        assert!(!codex_eligible_for_chat_auto_detect(
            &provider,
            "/v1/responses"
        ));
    }

    // ─── apply_codex_auto_detected_api_format ───────────────────────────────

    /// meta 为 None 时应创建 meta 并写入 api_format
    #[test]
    fn apply_auto_detected_creates_meta_when_none() {
        let mut provider = create_provider(json!({ "auth": { "OPENAI_API_KEY": "sk-test" } }));
        assert!(provider.meta.is_none());
        apply_codex_auto_detected_api_format(&mut provider, "openai_chat");
        assert_eq!(
            provider.meta.as_ref().and_then(|m| m.api_format.as_deref()),
            Some("openai_chat")
        );
    }

    /// meta 已存在时直接更新 api_format，不覆盖其他字段
    #[test]
    fn apply_auto_detected_updates_existing_meta() {
        let mut provider = create_provider(json!({ "auth": { "OPENAI_API_KEY": "sk-test" } }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: None,
            provider_type: Some("custom".to_string()),
            ..Default::default()
        });
        apply_codex_auto_detected_api_format(&mut provider, "openai_chat");
        let meta = provider.meta.as_ref().unwrap();
        assert_eq!(meta.api_format.as_deref(), Some("openai_chat"));
        // 其他字段不受影响
        assert_eq!(meta.provider_type.as_deref(), Some("custom"));
    }

    /// 覆盖已有 api_format（例如后续检测修正）
    #[test]
    fn apply_auto_detected_overrides_existing_api_format() {
        let mut provider = create_provider(json!({ "auth": { "OPENAI_API_KEY": "sk-test" } }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        apply_codex_auto_detected_api_format(&mut provider, "openai_chat");
        assert_eq!(
            provider.meta.as_ref().and_then(|m| m.api_format.as_deref()),
            Some("openai_chat")
        );
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_mistral_api_sends_no_reasoning_fields() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "mistral"
model = "deepseek-v4-1-flash-1017"

[model_providers.mistral]
name = "Mistral AI"
base_url = "https://api.mistral.ai/v1"
wire_api = "chat"
"#
        }));

        let request = json!({
            "model": "deepseek-v4-1-flash-1017",
            "input": "hi",
            "reasoning": {"effort": "high"}
        });
        let config = resolve_codex_chat_reasoning_config(&provider, &request).unwrap();
        let chat = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning_for_upstream(
            request,
            Some(&config),
            "https://api.mistral.ai/v1/chat/completions",
        )
        .unwrap();

        assert!(chat.get("thinking").is_none());
        assert!(chat.get("reasoning_effort").is_none());
        assert!(chat.get("reasoning").is_none());
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_mistral_rule_needs_exact_host() {
        for base_url in [
            "https://api.mistral.ai.example/v1",
            "https://relay.example/api.mistral.ai/v1",
        ] {
            let provider = create_provider(json!({
                "config": format!(
                    "model_provider = \"relay\"\nmodel = \"deepseek-v4-pro\"\n\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"{base_url}\"\nwire_api = \"chat\"\n"
                )
            }));

            let config = resolve_codex_chat_reasoning_config(
                &provider,
                &json!({ "model": "deepseek-v4-pro" }),
            )
            .unwrap();

            assert_eq!(
                config.thinking_param.as_deref(),
                Some("thinking"),
                "{base_url}"
            );
            assert_eq!(
                config.effort_value_mode.as_deref(),
                Some("deepseek"),
                "{base_url}"
            );
        }
    }
}
