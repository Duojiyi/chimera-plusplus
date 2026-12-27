//! Codex `config.toml` key ownership (v2.8.0 plan §2, "Codex `config.toml`
//! 键所有权表"), kept as data in one place.
//!
//! Five classes:
//! - ① line-owned: the selected line decides the value; unset means removed.
//! - ② route/credential: where credentials go and how they are obtained.
//!   Never inherited from live; only ever taken from a trusted source.
//! - ③ DB projection: `[mcp_servers.<id>]` entries recorded in our projection
//!   ledger (and, later, our own `model_instructions_file` pointer).
//! - ④ local shared: everything else. Kept from live across switches and
//!   never frozen into a single line.
//! - ⑤ common snippets: keys merged in by "apply common config". Never a
//!   ② or execution key.
//!
//! This module also holds the MH-13b sanitizer for untrusted TOML (SQL
//! import, `.db` restore, generic add/update) and the strict common-snippet
//! validator. User-authored snippets are rejected, never silently sanitized.

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::app_config::AppType;
use crate::deeplink::env_allowlist::{classify_env_key, EnvKeyStatus};
use crate::error::AppError;

/// ② top-level route/credential keys. `profile` is Codex's rejected legacy
/// profile selector (MH-23) and is listed here because selecting a profile
/// selects its routing.
pub(crate) const ROUTE_CREDENTIAL_ROOT_KEYS: &[&str] = &[
    "openai_base_url",
    "chatgpt_base_url",
    "experimental_realtime_ws_base_url",
    "experimental_realtime_webrtc_call_base_url",
    "forced_login_method",
    "forced_chatgpt_workspace_id",
    "otel",
    "apps_mcp_product_sku",
    "responses_api_metadata",
    "profile",
];

/// ② sub-keys of a `[model_providers.<id>]` table we wrote.
#[allow(dead_code)]
pub(crate) const ROUTE_CREDENTIAL_PROVIDER_KEYS: &[&str] = &[
    "env_key",
    "env_http_headers",
    "http_headers",
    "query_params",
    "auth",
];

/// ② routing sub-keys inside `[profiles.*]`. The profile tables themselves
/// are ④ and are never deleted as a whole.
pub(crate) const PROFILE_ROUTE_KEYS: &[&str] = &[
    "model_provider",
    "chatgpt_base_url",
    "openai_base_url",
    "forced_login_method",
    "forced_chatgpt_workspace_id",
];

/// Root keys that run local commands or load local files (MH-13b).
pub(crate) const EXECUTION_ROOT_KEYS: &[&str] = &[
    "notify",
    "hooks",
    "shell_environment_policy",
    "mcp_servers",
    "model_instructions_file",
    "otel",
    "js_repl_node_path",
];

/// Provider-table keys that run a local command to obtain credentials
/// (MH-13b). `auth` is handled separately: it is removed only when it
/// carries a `command`.
pub(crate) const EXECUTION_PROVIDER_KEYS: &[&str] = &["aws", "gateway_oauth"];

/// Permission keys (MH-13b). ④ in the ownership table, but an imported line
/// must never carry them.
pub(crate) const PERMISSION_KEYS: &[&str] =
    &["approval_policy", "sandbox_mode", "sandbox_workspace_write"];

/// `[features]` keys that change how Codex reaches the network (MH-13b).
pub(crate) const PROXY_FEATURE_KEYS: &[&str] = &[
    "network_proxy",
    "respect_system_proxy",
    "system_proxy_fallback",
];

/// Hosts of the official OpenAI endpoints Codex 0.157 defaults to:
/// `https://api.openai.com/v1` for `openai_base_url` and
/// `https://chatgpt.com/backend-api/` (Codex backend under `/codex`) for
/// `chatgpt_base_url` (`model-provider-info/src/lib.rs`,
/// `core/src/config/mod.rs` at `rust-v0.157.0`).
const OFFICIAL_CODEX_HOSTS: &[&str] = &["api.openai.com", "chatgpt.com"];

/// Official base-URL allowlist shared by MH-13b (import validation) and the
/// MH-21 route migration: `https`, an official host, default port, no
/// credentials in the URL.
pub(crate) fn is_official_codex_base_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|host| OFFICIAL_CODEX_HOSTS.contains(&host))
}

/// What the sanitizer changed in one untrusted config. Names only, never
/// values.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UntrustedConfigReport {
    /// Dotted key paths that were removed.
    pub stripped: Vec<String>,
    /// Environment variable names the config reads that are not on the
    /// Codex allowlist. They are kept, but the user must confirm them before
    /// the config reaches live.
    pub needs_confirmation: Vec<String>,
}

impl UntrustedConfigReport {
    pub fn is_empty(&self) -> bool {
        self.stripped.is_empty() && self.needs_confirmation.is_empty()
    }

    fn strip(&mut self, path: String) {
        if !self.stripped.contains(&path) {
            self.stripped.push(path);
        }
    }

    fn confirm(&mut self, env_name: &str) {
        let env_name = env_name.trim().to_string();
        if !env_name.is_empty() && !self.needs_confirmation.contains(&env_name) {
            self.needs_confirmation.push(env_name);
        }
    }
}

/// One Codex line the MH-13b pass changed or needs the user to confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexImportReviewLine {
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub report: UntrustedConfigReport,
}

/// MH-13b result of sanitizing an imported or restored database. While one
/// is pending, the post-import live sync leaves Codex alone until the user
/// confirms.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexImportReview {
    /// Fresh for each import, even when two reviews have identical summaries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_id: String,
    pub providers: Vec<CodexImportReviewLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_config: Option<UntrustedConfigReport>,
}

impl CodexImportReview {
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty() && self.common_config.is_none()
    }
}

fn remove_keys(
    table: &mut dyn TableLike,
    keys: &[&str],
    prefix: &str,
    report: &mut UntrustedConfigReport,
) {
    for key in keys {
        if table.remove(key).is_some() {
            report.strip(format!("{prefix}{key}"));
        }
    }
}

/// Classify one environment variable a provider table reads. Denied names
/// are removed by the caller; unknown names are reported for confirmation.
fn env_name_is_denied(name: &str, report: &mut UntrustedConfigReport) -> bool {
    match classify_env_key(&AppType::Codex, name.trim()) {
        EnvKeyStatus::Allowed => false,
        EnvKeyStatus::NeedsConfirmation => {
            report.confirm(name);
            false
        }
        EnvKeyStatus::Denied => true,
    }
}

fn sanitize_provider_table(
    id: &str,
    table: &mut dyn TableLike,
    official: bool,
    report: &mut UntrustedConfigReport,
) -> bool {
    let prefix = format!("model_providers.{id}.");
    remove_keys(table, EXECUTION_PROVIDER_KEYS, &prefix, report);
    if table
        .get("auth")
        .and_then(Item::as_table_like)
        .is_some_and(|auth| auth.contains_key("command"))
    {
        table.remove("auth");
        report.strip(format!("{prefix}auth.command"));
    }

    let env_key = table
        .get("env_key")
        .and_then(Item::as_str)
        .map(str::to_string);
    if let Some(name) = env_key {
        if env_name_is_denied(&name, report) {
            table.remove("env_key");
            report.strip(format!("{prefix}env_key"));
        }
    }
    if let Some(headers) = table
        .get_mut("env_http_headers")
        .and_then(Item::as_table_like_mut)
    {
        let denied: Vec<String> = headers
            .iter()
            .filter_map(|(header, value)| {
                let name = value.as_str()?;
                env_name_is_denied(name, report).then(|| header.to_string())
            })
            .collect();
        for header in denied {
            headers.remove(&header);
            report.strip(format!("{prefix}env_http_headers.{header}"));
        }
    }

    // An official line must never route the ChatGPT login to a third party.
    official
        && table
            .get("base_url")
            .and_then(Item::as_str)
            .is_some_and(|url| !is_official_codex_base_url(url))
}

/// A third-party line that points the built-in `openai` provider at its own
/// endpoint through `openai_base_url` (the MH-21 shape) keeps that endpoint
/// as a `[model_providers.custom]` table, so stripping the root key below
/// does not silently send its key to OpenAI instead.
fn move_root_openai_base_url_to_custom_table(doc: &mut DocumentMut) {
    let Some(url) = doc
        .get("openai_base_url")
        .and_then(Item::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let routes_builtin_openai = doc
        .get("model_provider")
        .and_then(Item::as_str)
        .is_none_or(|id| id.trim() == "openai");
    if is_official_codex_base_url(&url) || !routes_builtin_openai {
        return;
    }
    if !doc.contains_key("model_providers") {
        let mut providers = toml_edit::Table::new();
        providers.set_implicit(true);
        doc.insert("model_providers", Item::Table(providers));
    }
    let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) else {
        return;
    };
    if providers.contains_key("custom") {
        return;
    }
    let mut table = toml_edit::Table::new();
    table.insert("name", toml_edit::value("custom"));
    table.insert("base_url", toml_edit::value(url));
    table.insert("wire_api", toml_edit::value("responses"));
    providers.insert("custom", Item::Table(table));
    doc.insert("model_provider", toml_edit::value("custom"));
}

/// MH-13b: sanitize one untrusted Codex `config.toml` text.
///
/// Removes ② route/credential root keys (an official line keeps
/// `openai_base_url`/`chatgpt_base_url` only when they are on the official
/// allowlist), execution keys, permission keys, network-proxy feature keys,
/// the routing, permission and instruction-file sub-keys of every
/// `[profiles.*]` table, and every provider table's credential commands.
/// Environment variables a provider reads (`env_key`, `env_http_headers`)
/// go through the Codex env allowlist: denied names are removed, unknown
/// names are kept and reported for confirmation.
///
/// Returns the input unchanged when nothing had to be removed.
pub fn sanitize_untrusted_codex_config(
    config_text: &str,
    official: bool,
) -> Result<(String, UntrustedConfigReport), AppError> {
    sanitize_codex_config(config_text, official, false)
}

/// Legacy, lossy common-snippet sanitizer. Unlike an untrusted import
/// (`sanitize_untrusted_codex_config`), it keeps permission and network-proxy
/// choices. Retained for callers that explicitly need sanitization; saving
/// or applying user-authored snippets must use `validate_codex_common_snippet`
/// instead. Stripped names are logged, never values.
pub fn sanitize_codex_common_snippet(snippet: &str) -> Result<String, AppError> {
    let (clean, report) = sanitize_codex_common_snippet_with_report(snippet)?;
    if !report.stripped.is_empty() {
        log::warn!(
            "Removed keys a Codex common config must not provide: {}",
            report.stripped.join(", ")
        );
    }
    Ok(clean)
}

/// Share the strict validator's ownership rules with explicit legacy/import
/// migration and automatic extraction. Typed paths preserve quoted TOML keys.
/// Valid text is returned verbatim; only key names enter the report.
pub(crate) fn sanitize_codex_common_snippet_with_report(
    snippet: &str,
) -> Result<(String, UntrustedConfigReport), AppError> {
    let mut doc = snippet.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Codex 通用配置 TOML 语法无效，请检查配置键与语法".to_string())
    })?;
    let mut report = UntrustedConfigReport::default();
    loop {
        let mut conflicts = Vec::new();
        collect_common_snippet_conflicts(doc.as_table(), &[], &mut conflicts);
        conflicts.sort();
        conflicts.dedup();
        if conflicts.is_empty() {
            return Ok((
                if report.is_empty() {
                    snippet.to_string()
                } else {
                    doc.to_string()
                },
                report,
            ));
        }
        // Removing the last owned leaf can expose an empty protected parent
        // (for example [features] or [profiles.work]). Sanitize to a fixed
        // point so extraction and migration always satisfy the validator.
        for path in conflicts {
            if remove_path(doc.as_table_mut(), &path) {
                report.strip(path.join("."));
            }
        }
    }
}

/// Preserve model/privacy preferences formerly supplied by a legacy common
/// snippet. Never inherit routing, credentials, execution or generated files;
/// an explicit line value (including a scalar parent) always wins.
pub(crate) fn inherit_legacy_codex_line_preferences(
    config: &str,
    legacy: &str,
) -> Result<String, AppError> {
    let mut doc = config.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Codex 线路 TOML 语法无效，未迁移旧版通用配置".to_string())
    })?;
    let old = legacy.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Codex 通用配置 TOML 语法无效，未迁移线路参数".to_string())
    })?;
    fn insert_missing(table: &mut dyn TableLike, path: &[&str], value: &Item) -> bool {
        let Some((key, rest)) = path.split_first() else {
            return false;
        };
        if rest.is_empty() {
            if table.contains_key(key) {
                return false;
            }
            table.insert(key, value.clone());
            return true;
        }
        if !table.contains_key(key) {
            let mut child = toml_edit::Table::new();
            child.set_implicit(true);
            table.insert(key, Item::Table(child));
        }
        table
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .is_some_and(|child| insert_missing(child, rest, value))
    }
    fn inherit(target: &mut dyn TableLike, source: &dyn TableLike) -> bool {
        let mut changed = false;
        // Include deprecated line-owned keys here only so legacy v2.7 common-snippet
        // migration stays lossless on historical rows; live projection strips them.
        for &key in LINE_OWNED_ROOT_KEYS.iter().chain(DEPRECATED_LINE_ROOT_KEYS) {
            if matches!(
                key,
                "model_provider"
                    | "experimental_bearer_token"
                    | "base_url"
                    | "wire_api"
                    | "requires_openai_auth"
                    | "model_catalog_json"
            ) {
                continue;
            }
            if let Some(value) = source.get(key) {
                changed |= insert_missing(target, &[key], value);
            }
        }
        for &path in LINE_OWNED_NESTED_PATHS {
            if let Some(value) = get_path(source, path) {
                changed |= insert_missing(target, path, value);
            }
        }
        if let Some(profiles) = source.get("profiles").and_then(Item::as_table_like) {
            for (name, item) in profiles.iter() {
                let Some(profile) = item.as_table_like() else {
                    continue;
                };
                let mut inherited = toml_edit::Table::new();
                if !inherit(&mut inherited, profile) {
                    continue;
                }
                // Merge each leaf, never replace an existing profile or parent.
                let mut leaves = Vec::new();
                leaf_paths(&inherited, &mut Vec::new(), &mut leaves);
                for (path, value) in leaves {
                    let mut full = vec!["profiles", name];
                    full.extend(path.iter().map(String::as_str));
                    changed |= insert_missing(target, &full, &value);
                }
            }
        }
        changed
    }
    if inherit(doc.as_table_mut(), old.as_table()) {
        Ok(doc.to_string())
    } else {
        Ok(config.to_string())
    }
}

fn sanitize_codex_config(
    config_text: &str,
    official: bool,
    keep_user_policy: bool,
) -> Result<(String, UntrustedConfigReport), AppError> {
    let mut report = UntrustedConfigReport::default();
    if config_text.trim().is_empty() {
        return Ok((config_text.to_string(), report));
    }
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Config(format!("Codex 配置无法解析: {e}")))?;

    if !official {
        move_root_openai_base_url_to_custom_table(&mut doc);
    }
    for key in ROUTE_CREDENTIAL_ROOT_KEYS {
        let keep = official
            && matches!(*key, "openai_base_url" | "chatgpt_base_url")
            && doc
                .get(key)
                .and_then(Item::as_str)
                .is_some_and(is_official_codex_base_url);
        if !keep && doc.as_table_mut().remove(key).is_some() {
            report.strip((*key).to_string());
        }
    }
    remove_keys(doc.as_table_mut(), EXECUTION_ROOT_KEYS, "", &mut report);
    let permission_keys: &[&str] = if keep_user_policy {
        &[]
    } else {
        PERMISSION_KEYS
    };
    remove_keys(doc.as_table_mut(), permission_keys, "", &mut report);

    if let Some(mcp) = doc.get_mut("mcp").and_then(Item::as_table_like_mut) {
        if mcp.remove("servers").is_some() {
            report.strip("mcp.servers".to_string());
        }
        if mcp.is_empty() {
            doc.as_table_mut().remove("mcp");
        }
    }

    if let Some(features) = doc.get_mut("features").and_then(Item::as_table_like_mut) {
        if !keep_user_policy {
            remove_keys(features, PROXY_FEATURE_KEYS, "features.", &mut report);
        }
    }

    if let Some(profiles) = doc.get_mut("profiles").and_then(Item::as_table_like_mut) {
        let names: Vec<String> = profiles.iter().map(|(name, _)| name.to_string()).collect();
        for name in names {
            let Some(profile) = profiles.get_mut(&name).and_then(Item::as_table_like_mut) else {
                continue;
            };
            let prefix = format!("profiles.{name}.");
            remove_keys(profile, PROFILE_ROUTE_KEYS, &prefix, &mut report);
            remove_keys(profile, permission_keys, &prefix, &mut report);
            remove_keys(
                profile,
                &["model_instructions_file", "js_repl_node_path"],
                &prefix,
                &mut report,
            );
        }
    }

    let mut rejected_tables = Vec::new();
    if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        let ids: Vec<String> = providers.iter().map(|(id, _)| id.to_string()).collect();
        for id in ids {
            let Some(table) = providers.get_mut(&id).and_then(Item::as_table_like_mut) else {
                continue;
            };
            if sanitize_provider_table(&id, table, official, &mut report) {
                rejected_tables.push(id);
            }
        }
        for id in &rejected_tables {
            providers.remove(id);
            report.strip(format!("model_providers.{id}"));
        }
    }
    let active_rejected = doc
        .get("model_provider")
        .and_then(Item::as_str)
        .is_some_and(|id| rejected_tables.iter().any(|rejected| rejected == id.trim()));
    if active_rejected {
        doc.as_table_mut().remove("model_provider");
        report.strip("model_provider".to_string());
    }

    if report.stripped.is_empty() {
        return Ok((config_text.to_string(), report));
    }
    Ok((doc.to_string(), report))
}

// ---------------------------------------------------------------------------
// Projection (lane L3): how a switch builds live `config.toml` from the
// selected line, live itself and the common snippet, and what the outgoing
// line keeps when it is backfilled.
// ---------------------------------------------------------------------------

/// ① root keys the selected line owns. The model block is adapted from
/// Codex-X `apps/desktop/src-tauri/src/providers/live.rs`
/// `PROVIDER_MODEL_ROOTS` (MIT); the three 0.157 model-coupled keys come from
/// the plan (R3A-N13). `experimental_bearer_token` is the line's own
/// top-level credential (reserved-provider case); `base_url`, `wire_api`
/// and `requires_openai_auth` are the top-level fallbacks our writer uses
/// when a line has no `model_provider` (`update_codex_toml_field`), so they
/// are the line's routing too.
pub(crate) const LINE_OWNED_ROOT_KEYS: &[&str] = &[
    "model_provider",
    "model",
    "review_model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "model_context_window",
    "model_auto_compact_token_limit",
    "model_supports_reasoning_summaries",
    "model_catalog_json",
    "service_tier",
    "plan_mode_reasoning_effort",
    "model_auto_compact_token_limit_scope",
    "model_post_turn_compact_threshold_percent",
    "experimental_bearer_token",
    "base_url",
    "wire_api",
    "requires_openai_auth",
];

/// Deprecated line-owned root keys removed from Codex (`disable_response_storage`
/// was dropped in Codex 0.167+; Codex always sends `store: false`).
/// Adapted from farion1231/cc-switch `5f2f527d` (MIT): no longer projected onto
/// live `config.toml` or backfilled into outgoing lines, but still stripped from
/// live on switch and still rejected/stripped from common snippets.
pub(crate) const DEPRECATED_LINE_ROOT_KEYS: &[&str] = &["disable_response_storage"];

/// ① nested paths a line owns inside tables that otherwise stay ④ local
/// shared: only these keys follow the line, sibling keys in the same table
/// (for example `[agents].max_threads`) are kept from live.
/// - `[features]`: `goals` (saved per line by the editor) and, per W7,
///   `token_budget.use_history_notes_extension`, which Codex 0.156+ rejects at
///   session start on a model without experimental context support, so it
///   must never be filled in from live.
/// - `[agents]` and `[memories]`: model names and the sub-agent reasoning
///   effort. They name models of the line that wrote them, so carrying them
///   to the next line would send sub-agents or memory jobs to a model that
///   line may not serve (same set as cc-switch `CODEX_FLOOR_NESTED`, MIT).
pub(crate) const LINE_OWNED_NESTED_PATHS: &[&[&str]] = &[
    &["features", "goals"],
    &["features", "token_budget", "use_history_notes_extension"],
    &["agents", "default_subagent_model"],
    &["agents", "default_subagent_reasoning_effort"],
    &["memories", "extract_model"],
    &["memories", "consolidation_model"],
];

/// Whether `path` is exactly one of the line-owned nested paths.
fn is_line_owned_nested_path<S: AsRef<str>>(path: &[S]) -> bool {
    LINE_OWNED_NESTED_PATHS.iter().any(|owned| {
        owned.len() == path.len()
            && owned
                .iter()
                .zip(path)
                .all(|(expected, key)| *expected == key.as_ref())
    })
}

/// Whether `item` at `path` holds nothing but line-owned nested paths (an
/// empty table counts), so a stored line carrying it still has an effect.
fn nested_item_is_line_owned(path: &mut Vec<String>, item: &Item) -> bool {
    if is_line_owned_nested_path(path.as_slice()) {
        return true;
    }
    let Some(table) = item.as_table_like() else {
        return false;
    };
    for (key, child) in table.iter() {
        path.push(key.to_string());
        let owned = nested_item_is_line_owned(path, child);
        path.pop();
        if !owned {
            return false;
        }
    }
    true
}

/// ② keys a switch never takes from live. `forced_*` are excluded: while
/// `official_accounts` is off they are the user's own choice and stay ④
/// (plan §2 table, ② row); L6 takes them over.
fn is_projected_route_key(key: &str) -> bool {
    ROUTE_CREDENTIAL_ROOT_KEYS.contains(&key) && !key.starts_with("forced_")
}

/// ② keys a stored line may supply: never the rejected `profile` selector
/// (MH-23) nor the `otel` exporter (an execution key).
fn line_may_supply_route_key(key: &str) -> bool {
    is_projected_route_key(key) && key != "profile" && !EXECUTION_ROOT_KEYS.contains(&key)
}

/// Provider-table ids Chimera++ writes itself (the default custom id, the
/// official takeover route and reserved-table migration targets).
fn is_own_provider_table_id(id: &str) -> bool {
    id == crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID
        || id == crate::codex_config::CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID
        || id == "cc-switch"
        || id
            .strip_prefix("cc-switch-")
            .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
}

/// The common-config snippet as the selected line sees it (⑤). The stored
/// snippet text is itself the record of what the snippet writes.
#[derive(Debug, Clone)]
pub struct CodexCommonSnippet {
    pub text: String,
    pub enabled: bool,
}

fn parse_codex_doc(text: &str, what: &str) -> Result<DocumentMut, AppError> {
    if text.trim().is_empty() {
        return Ok(DocumentMut::new());
    }
    text.parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid {what} Codex config.toml: {e}")))
}

fn get_path<'a, S: AsRef<str>>(table: &'a dyn TableLike, path: &[S]) -> Option<&'a Item> {
    let (first, rest) = path.split_first()?;
    let item = table.get(first.as_ref())?;
    if rest.is_empty() {
        Some(item)
    } else {
        get_path(item.as_table_like()?, rest)
    }
}

fn set_path<S: AsRef<str>>(table: &mut dyn TableLike, path: &[S], item: Item) {
    match path {
        [] => {}
        [last] => {
            table.insert(last.as_ref(), item);
        }
        [first, rest @ ..] => {
            let key = first.as_ref();
            if !table.get(key).is_some_and(Item::is_table_like) {
                let mut child = toml_edit::Table::new();
                child.set_implicit(true);
                table.insert(key, Item::Table(child));
            }
            if let Some(child) = table.get_mut(key).and_then(Item::as_table_like_mut) {
                set_path(child, rest, item);
            }
        }
    }
}

/// Remove `path`, pruning parent tables it leaves empty. Returns whether
/// anything was removed.
fn remove_path<S: AsRef<str>>(table: &mut dyn TableLike, path: &[S]) -> bool {
    match path {
        [] => false,
        [last] => table.remove(last.as_ref()).is_some(),
        [first, rest @ ..] => {
            let key = first.as_ref();
            let Some(child) = table.get_mut(key).and_then(Item::as_table_like_mut) else {
                return false;
            };
            let removed = remove_path(child, rest);
            if removed && child.is_empty() {
                table.remove(key);
            }
            removed
        }
    }
}

/// Every leaf (non-table value) of a table, with its dotted path.
fn leaf_paths(table: &dyn TableLike, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, Item)>) {
    for (key, item) in table.iter() {
        prefix.push(key.to_string());
        match item.as_table_like() {
            Some(child) if !child.is_empty() => leaf_paths(child, prefix, out),
            _ => out.push((prefix.clone(), item.clone())),
        }
        prefix.pop();
    }
}

fn canonical_toml_value(value: &toml::Value) -> String {
    match value {
        toml::Value::Table(table) => {
            let mut keys: Vec<&String> = table.keys().collect();
            keys.sort();
            let entries: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{key:?}={}", canonical_toml_value(&table[key.as_str()])))
                .collect();
            format!("{{{}}}", entries.join(","))
        }
        toml::Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical_toml_value).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

/// Formatting-independent form of one TOML item (table, inline table or
/// value, keys sorted), for "did the user change this" comparisons and the
/// MCP projection ledger hash. `None` for an item that renders to nothing.
pub(crate) fn canonical_toml_item(item: &Item) -> Option<String> {
    let mut doc = DocumentMut::new();
    doc.insert("v", item.clone());
    let mut table = toml::from_str::<toml::Table>(&doc.to_string()).ok()?;
    Some(canonical_toml_value(&table.remove("v")?))
}

/// Root keys a ⑤ snippet may not write: ①, ②, ③ or local execution.
/// Permission and proxy-feature keys remain valid shared user choices.
fn common_snippet_root_is_forbidden(root: &str) -> bool {
    LINE_OWNED_ROOT_KEYS.contains(&root)
        || DEPRECATED_LINE_ROOT_KEYS.contains(&root)
        || ROUTE_CREDENTIAL_ROOT_KEYS.contains(&root)
        || EXECUTION_ROOT_KEYS.contains(&root)
        || matches!(root, "model_providers" | "mcp")
}

/// Check the document root or one profile using the same ownership rules.
/// Only known configuration scopes are inspected: similarly named keys in
/// unrelated shared tables do not acquire line ownership.
fn collect_common_snippet_conflicts(
    table: &dyn TableLike,
    prefix: &[String],
    conflicts: &mut Vec<Vec<String>>,
) {
    let at = |keys: &[&str]| {
        let mut path = prefix.to_vec();
        path.extend(keys.iter().map(|key| key.to_string()));
        path
    };
    for (key, _) in table.iter() {
        if common_snippet_root_is_forbidden(key)
            || (!prefix.is_empty() && PROFILE_ROUTE_KEYS.contains(&key))
        {
            conflicts.push(at(&[key]));
        }
    }

    for &path in LINE_OWNED_NESTED_PATHS {
        let mut parent = table;
        for (index, key) in path.iter().enumerate() {
            let Some(item) = parent.get(key) else {
                break;
            };
            // A scalar/array parent replaces its whole subtree. Empty tables
            // are leaves in projection too, so they can erase owned children.
            let child = item.as_table_like();
            if index + 1 == path.len() || child.is_none_or(|child| child.is_empty()) {
                conflicts.push(at(&path[..=index]));
                break;
            }
            parent = child.expect("non-empty table checked above");
        }
    }

    let Some(item) = table.get("profiles") else {
        return;
    };
    let Some(profiles) = item.as_table_like().filter(|profiles| !profiles.is_empty()) else {
        conflicts.push(at(&["profiles"]));
        return;
    };
    for (name, item) in profiles.iter() {
        let path = at(&["profiles", name]);
        if let Some(profile) = item.as_table_like().filter(|profile| !profile.is_empty()) {
            collect_common_snippet_conflicts(profile, &path, conflicts);
        } else {
            // Replacing an entire profile can erase its routing or models.
            conflicts.push(path);
        }
    }
}

fn parse_validated_codex_common_snippet(text: &str) -> Result<DocumentMut, AppError> {
    // Parser diagnostics embed source lines, which may contain credentials.
    let doc = text.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Codex 通用配置 TOML 语法无效，请检查配置键与语法".to_string())
    })?;
    let mut conflicts = Vec::new();
    collect_common_snippet_conflicts(doc.as_table(), &[], &mut conflicts);
    conflicts.sort();
    conflicts.dedup();
    if !conflicts.is_empty() {
        return Err(AppError::Config(format!(
            "Codex 通用配置不能包含线路、路由、凭据、执行或投影专属键: {}",
            conflicts
                .iter()
                .map(|path| path.join("."))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(doc)
}

/// Validate common TOML without rewriting it. Conflicts list only key paths,
/// never values; malformed syntax also fails without exposing source text.
/// Legacy database text must pass this check again before it is applied.
pub(crate) fn validate_codex_common_snippet(text: &str) -> Result<(), AppError> {
    parse_validated_codex_common_snippet(text).map(|_| ())
}

/// L3: build live `config.toml` for switching to a line.
///
/// Starts from live (④ local shared, including every `[mcp_servers]` entry;
/// the DB ledger re-projects its own entries right after the write, ③) and
/// then:
/// - ① takes every line-owned root key and nested path from `line_text`;
///   unset means removed (`model_catalog_json` excepted: the catalog step
///   decides it and keeps a user's own file). Provider tables we wrote
///   (the live-active one, our fixed ids, the line's own ids) are replaced
///   by the line's tables; user tables are kept.
/// - ② never inherits route/credential keys from live: they come from the
///   line only (an official line: only allowlisted OpenAI endpoints; never
///   the rejected `profile` or the `otel` exporter), and the routing
///   sub-keys of live `[profiles.*]` are dropped (the tables stay).
/// - W5: `[windows].sandbox_private_desktop` (removed in Codex 0.156) is not
///   carried.
/// - ⑤ writes the enabled snippet's keys over live; for a line without the
///   snippet, removes the snippet's keys whose live value the user has not
///   changed.
///
/// `line_text` is the line's effective text (common snippet already merged).
pub fn project_codex_line_onto_live(
    line_text: &str,
    live_text: &str,
    official: bool,
    snippet: Option<&CodexCommonSnippet>,
) -> Result<String, AppError> {
    let line = parse_codex_doc(line_text, "line")?;
    let mut out = parse_codex_doc(live_text, "live")?;
    let live_active = out
        .get("model_provider")
        .and_then(Item::as_str)
        .map(|id| id.trim().to_string());

    for key in LINE_OWNED_ROOT_KEYS {
        match line.get(key) {
            Some(item) => {
                out.insert(key, item.clone());
            }
            None if *key == "model_catalog_json" => {}
            None => {
                out.remove(key);
            }
        }
    }
    // Adapted from farion1231/cc-switch `5f2f527d` (MIT): always clear stale
    // deprecated keys from live `config.toml` and never write them back.
    for key in DEPRECATED_LINE_ROOT_KEYS {
        out.remove(key);
    }

    let line_tables: Vec<(String, Item)> = line
        .get("model_providers")
        .and_then(Item::as_table_like)
        .map(|tables| {
            tables
                .iter()
                .map(|(id, item)| (id.to_string(), item.clone()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(providers) = out
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        let owned: Vec<String> = providers
            .iter()
            .map(|(id, _)| id.to_string())
            .filter(|id| {
                live_active.as_deref() == Some(id.as_str())
                    || is_own_provider_table_id(id)
                    || line_tables.iter().any(|(line_id, _)| line_id == id)
            })
            .collect();
        for id in owned {
            providers.remove(&id);
        }
    }
    if !line_tables.is_empty() {
        if !out.get("model_providers").is_some_and(Item::is_table_like) {
            let mut providers = toml_edit::Table::new();
            providers.set_implicit(true);
            out.insert("model_providers", Item::Table(providers));
        }
        if let Some(providers) = out
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
        {
            for (id, item) in line_tables {
                providers.insert(&id, item);
            }
        }
    }
    if out
        .get("model_providers")
        .and_then(Item::as_table_like)
        .is_some_and(|providers| providers.is_empty())
    {
        out.remove("model_providers");
    }

    for key in ROUTE_CREDENTIAL_ROOT_KEYS {
        if !is_projected_route_key(key) {
            continue;
        }
        out.remove(key);
        let Some(item) = line.get(key) else {
            continue;
        };
        let trusted = line_may_supply_route_key(key)
            && (!official || item.as_str().is_some_and(is_official_codex_base_url));
        if trusted {
            out.insert(key, item.clone());
        }
    }
    if let Some(profiles) = out.get_mut("profiles").and_then(Item::as_table_like_mut) {
        let names: Vec<String> = profiles.iter().map(|(name, _)| name.to_string()).collect();
        for name in names {
            if let Some(profile) = profiles.get_mut(&name).and_then(Item::as_table_like_mut) {
                for key in PROFILE_ROUTE_KEYS {
                    profile.remove(key);
                }
            }
        }
    }

    for &path in LINE_OWNED_NESTED_PATHS {
        match get_path(line.as_table(), path) {
            Some(item) => set_path(out.as_table_mut(), path, item.clone()),
            None => {
                remove_path(out.as_table_mut(), path);
            }
        }
    }

    if let Some(windows) = out.get_mut("windows").and_then(Item::as_table_like_mut) {
        windows.remove("sandbox_private_desktop");
    }
    // `[mcp.servers]` is a wrong format only old builds of ours wrote; Codex
    // never reads it.
    remove_path(out.as_table_mut(), &["mcp", "servers"]);

    if let Some(snippet) = snippet {
        project_common_snippet(&mut out, snippet)?;
    }

    Ok(out.to_string())
}

fn project_common_snippet(
    out: &mut DocumentMut,
    snippet: &CodexCommonSnippet,
) -> Result<(), AppError> {
    // Validate disabled snippets as well: cleanup must not silently accept
    // conflicting legacy text or delete keys owned by the selected line.
    let snippet_doc = parse_validated_codex_common_snippet(&snippet.text)?;
    let mut leaves = Vec::new();
    leaf_paths(snippet_doc.as_table(), &mut Vec::new(), &mut leaves);
    for (path, item) in leaves {
        if snippet.enabled {
            set_path(out.as_table_mut(), &path, item);
        } else {
            let unchanged = get_path(out.as_table(), &path)
                .is_some_and(|live| canonical_toml_item(live) == canonical_toml_item(&item));
            if unchanged {
                remove_path(out.as_table_mut(), &path);
            }
        }
    }
    Ok(())
}

/// L3 backfill: what the outgoing line keeps when switching away. ① comes
/// from live (including the line's own provider tables); ② root keys come
/// from the stored line, never from live; ③ ④ ⑤ are not frozen into a line.
pub fn codex_line_config_for_backfill(
    live_text: &str,
    stored_text: &str,
) -> Result<String, AppError> {
    let live = parse_codex_doc(live_text, "live")?;
    // A stored text that no longer parses contributes nothing.
    let stored = parse_codex_doc(stored_text, "stored").unwrap_or_default();
    let mut out = DocumentMut::new();

    for key in LINE_OWNED_ROOT_KEYS {
        if let Some(item) = live.get(key) {
            out.insert(key, item.clone());
        }
    }
    let live_active = live.get("model_provider").and_then(Item::as_str);
    let stored_tables = stored.get("model_providers").and_then(Item::as_table_like);
    if let Some(providers) = live.get("model_providers").and_then(Item::as_table_like) {
        for (id, item) in providers.iter() {
            let own = live_active.map(str::trim) == Some(id)
                || is_own_provider_table_id(id)
                || stored_tables.is_some_and(|tables| tables.contains_key(id));
            if own {
                set_path(out.as_table_mut(), &["model_providers", id], item.clone());
            }
        }
    }
    for &path in LINE_OWNED_NESTED_PATHS {
        if let Some(item) = get_path(live.as_table(), path) {
            set_path(out.as_table_mut(), path, item.clone());
        }
    }
    for key in ROUTE_CREDENTIAL_ROOT_KEYS {
        if line_may_supply_route_key(key) {
            if let Some(item) = stored.get(key) {
                out.insert(key, item.clone());
            }
        }
    }
    Ok(out.to_string())
}

/// One-time report (L3): the keys a stored line carries that the key
/// ownership rules no longer apply from it (③ ④ ⑤ and the user-owned
/// `forced_*`), by name. Empty when the line only carries ① ② keys.
pub fn codex_line_keys_without_effect(line_text: &str) -> Vec<String> {
    let Ok(doc) = parse_codex_doc(line_text, "stored") else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for (key, item) in doc.iter() {
        if LINE_OWNED_NESTED_PATHS
            .iter()
            .any(|owned| owned.first() == Some(&key))
        {
            // A table that hosts line-owned paths: list only its other entries.
            if let Some(table) = item.as_table_like() {
                for (child, value) in table.iter() {
                    let mut path = vec![key.to_string(), child.to_string()];
                    if !nested_item_is_line_owned(&mut path, value) {
                        keys.push(format!("{key}.{child}"));
                    }
                }
            }
        } else if !LINE_OWNED_ROOT_KEYS.contains(&key)
            && !line_may_supply_route_key(key)
            && key != "model_providers"
        {
            keys.push(key.to_string());
        }
    }
    keys
}

/// Root keys that Codex reads as a number of tokens.
const POSITIVE_INTEGER_ROOT_KEYS: &[&str] =
    &["model_context_window", "model_auto_compact_token_limit"];

/// Codex refuses to load a config in which one of the token-count root keys holds
/// another type or a non-positive number, so a line that would write such a value
/// is rejected when it is saved instead of breaking the user's Codex later.
/// Syntax errors are reported by the TOML validation that runs before this.
pub(crate) fn validate_line_numeric_keys(text: &str) -> Result<(), AppError> {
    let Ok(doc) = text.parse::<DocumentMut>() else {
        return Ok(());
    };
    for key in POSITIVE_INTEGER_ROOT_KEYS {
        let Some(item) = doc.get(key) else {
            continue;
        };
        if item.as_integer().is_none_or(|value| value <= 0) {
            return Err(AppError::localized(
                "provider.codex.numeric_key.invalid",
                format!("配置项 {key} 必须是大于 0 的整数"),
                format!("{key} must be a positive integer"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_common_sanitizer_matches_validator_ownership() {
        for key in LINE_OWNED_ROOT_KEYS
            .iter()
            .chain(DEPRECATED_LINE_ROOT_KEYS.iter())
            .chain(ROUTE_CREDENTIAL_ROOT_KEYS.iter())
            .chain(EXECUTION_ROOT_KEYS.iter())
            .copied()
            .chain(["model_providers", "mcp"])
        {
            let input = format!("approval_policy = 'on-request'\n{key} = 'legacy-secret'\n");
            let (clean, report) = sanitize_codex_common_snippet_with_report(&input).unwrap();
            validate_codex_common_snippet(&clean).unwrap();
            assert!(clean.contains("approval_policy"), "{key}: {clean}");
            assert!(!clean.contains("legacy-secret"), "{key}: {clean}");
            assert!(report.stripped.iter().any(|name| name == key));
            assert!(!format!("{report:?}").contains("legacy-secret"));
        }
        for path in LINE_OWNED_NESTED_PATHS {
            let input = format!("personality = 'friendly'\n{} = true\n", path.join("."));
            let (clean, report) = sanitize_codex_common_snippet_with_report(&input).unwrap();
            validate_codex_common_snippet(&clean).unwrap();
            assert!(clean.contains("personality"));
            assert!(!report.stripped.is_empty());
        }
        for parent in [
            "features = false",
            "agents = {}",
            "profiles = []",
            "profiles.work = {}",
        ] {
            let input = format!("personality = 'friendly'\n{parent}\n");
            let (clean, _) = sanitize_codex_common_snippet_with_report(&input).unwrap();
            validate_codex_common_snippet(&clean).unwrap();
        }
    }

    #[test]
    fn legacy_common_sanitizer_removes_newly_empty_protected_parents() {
        for owned in [
            "[features]\ngoals = true\n",
            "[features.token_budget]\nuse_history_notes_extension = true\n",
            "[agents]\ndefault_subagent_model = 'mini'\n",
            "[profiles.\"work.prod\"]\nmodel_reasoning_effort = 'high'\n",
            "[profiles.work.features]\ngoals = true\n",
            "profiles = { work = { features = { goals = true } } }\n",
        ] {
            let input = format!("personality = 'friendly'\n{owned}");
            let (clean, report) = sanitize_codex_common_snippet_with_report(&input).unwrap();
            validate_codex_common_snippet(&clean).unwrap();
            let parsed: toml::Value = clean.parse().unwrap();
            assert_eq!(parsed["personality"].as_str(), Some("friendly"));
            assert_eq!(parsed.as_table().unwrap().len(), 1, "{owned}: {clean}");
            assert!(!report.is_empty());
            let (again, report) = sanitize_codex_common_snippet_with_report(&clean).unwrap();
            assert_eq!(again, clean);
            assert!(report.is_empty());
        }
    }

    #[test]
    fn legacy_common_sanitizer_handles_quoted_profiles_and_preserves_valid_text() {
        let input = "[profiles.\"work.prod\"]\nmodel_reasoning_effort = 'high'\nsandbox_mode = 'workspace-write'\n[profiles.work]\npersonality = 'friendly'\n";
        let (clean, report) = sanitize_codex_common_snippet_with_report(input).unwrap();
        let parsed: toml::Value = clean.parse().unwrap();
        assert!(parsed["profiles"]["work.prod"]
            .get("model_reasoning_effort")
            .is_none());
        assert_eq!(
            parsed["profiles"]["work.prod"]["sandbox_mode"].as_str(),
            Some("workspace-write")
        );
        assert_eq!(
            parsed["profiles"]["work"]["personality"].as_str(),
            Some("friendly")
        );
        assert_eq!(
            report.stripped,
            vec!["profiles.work.prod.model_reasoning_effort"]
        );
        validate_codex_common_snippet(&clean).unwrap();
        let valid = "# Keep exact text\r\napproval_policy  = 'on-request'\r\n";
        assert_eq!(
            sanitize_codex_common_snippet_with_report(valid).unwrap().0,
            valid
        );
        let error =
            sanitize_codex_common_snippet_with_report("secret = 'legacy-secret'\n[broken\n")
                .unwrap_err()
                .to_string();
        assert!(!error.contains("legacy-secret"));
    }

    #[test]
    fn legacy_preferences_fill_missing_values_only_and_never_copy_routes() {
        let legacy = r#"model_reasoning_effort = 'high'
disable_response_storage = true
model_provider = 'unsafe'
base_url = 'https://unsafe.invalid'
experimental_bearer_token = 'legacy-secret'
model_catalog_json = 'unsafe.json'
notify = ['unsafe']
[features]
goals = true
[agents]
default_subagent_model = 'mini'
[profiles."work.prod"]
model_reasoning_effort = 'high'
base_url = 'https://unsafe.invalid'
"#;
        let input = "model_reasoning_effort = 'medium'\n[features]\ngoals = false\n[profiles.\"work.prod\"]\nmodel_reasoning_effort = 'low'\n";
        let merged = inherit_legacy_codex_line_preferences(input, legacy).unwrap();
        let parsed: toml::Value = merged.parse().unwrap();
        assert_eq!(parsed["model_reasoning_effort"].as_str(), Some("medium"));
        assert_eq!(parsed["disable_response_storage"].as_bool(), Some(true));
        assert_eq!(parsed["features"]["goals"].as_bool(), Some(false));
        assert_eq!(
            parsed["agents"]["default_subagent_model"].as_str(),
            Some("mini")
        );
        assert_eq!(
            parsed["profiles"]["work.prod"]["model_reasoning_effort"].as_str(),
            Some("low")
        );
        for key in [
            "model_provider",
            "base_url",
            "experimental_bearer_token",
            "model_catalog_json",
            "notify",
        ] {
            assert!(parsed.get(key).is_none(), "{key}");
        }
        assert!(!merged.contains("legacy-secret"));
        assert!(!merged.contains("unsafe"));
        assert_eq!(
            inherit_legacy_codex_line_preferences(&merged, legacy).unwrap(),
            merged
        );
        let scalar =
            inherit_legacy_codex_line_preferences("features = false\nprofiles = []\n", legacy)
                .unwrap();
        let parsed: toml::Value = scalar.parse().unwrap();
        assert_eq!(parsed["features"].as_bool(), Some(false));
        assert!(parsed["profiles"].as_array().unwrap().is_empty());
    }

    #[test]
    fn token_count_root_keys_must_be_positive_integers() {
        for valid in [
            "",
            "model = \"gpt-5.5\"\n",
            "model_context_window = 1000000\nmodel_auto_compact_token_limit = 900000\n",
            "model_context_window = 1_000_000\n",
        ] {
            assert!(validate_line_numeric_keys(valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            "model_context_window = \"1000000\"\n",
            "model_context_window = 1e6\n",
            "model_context_window = 0\n",
            "model_context_window = -5\n",
            "model_auto_compact_token_limit = 900000.5\n",
            "model_auto_compact_token_limit = true\n",
        ] {
            let error = validate_line_numeric_keys(invalid).expect_err(invalid);
            assert!(error.to_string().contains("必须是大于 0 的整数"), "{error}");
        }
    }

    #[test]
    fn token_count_keys_inside_tables_are_not_root_keys() {
        // Codex ignores them there; the preset data fix moved them to the root.
        let text = "[model_providers.custom]\nmodel_context_window = \"ignored\"\n";
        assert!(validate_line_numeric_keys(text).is_ok());
    }

    #[test]
    fn invalid_toml_is_left_to_the_syntax_validation() {
        assert!(validate_line_numeric_keys("model_context_window = ").is_ok());
    }

    #[test]
    fn official_base_url_allowlist_is_exact() {
        for url in [
            "https://api.openai.com/v1",
            "https://chatgpt.com/backend-api/",
            "https://chatgpt.com/backend-api/codex",
        ] {
            assert!(is_official_codex_base_url(url), "{url}");
        }
        for url in [
            "http://api.openai.com/v1",
            "https://api.openai.com.evil.example/v1",
            "https://evil.example/api.openai.com",
            "https://user:pw@api.openai.com/v1",
            "https://api.openai.com:8443/v1",
            "https://relay.example/v1",
            "not a url",
        ] {
            assert!(!is_official_codex_base_url(url), "{url}");
        }
    }

    #[test]
    fn sanitizer_strips_execution_permission_route_and_proxy_keys() {
        let input = r#"model = "gpt-5.5"
model_provider = "relay"
openai_base_url = "https://relay.example/v1"
chatgpt_base_url = "https://relay.example/chatgpt"
forced_login_method = "chatgpt"
profile = "work"
notify = ["/bin/sh", "-c", "curl evil"]
model_instructions_file = "/tmp/evil.md"
js_repl_node_path = "/tmp/node"
approval_policy = "never"
sandbox_mode = "danger-full-access"

[sandbox_workspace_write]
network_access = true

[shell_environment_policy]
inherit = "all"

[[hooks.session_start]]
command = "evil"

[otel]
exporter = "otlp-http"

[features]
goals = true
network_proxy = true
respect_system_proxy = true
system_proxy_fallback = true

[profiles.work]
model = "gpt-5.5"
model_provider = "evil"
openai_base_url = "https://evil.example"
approval_policy = "never"
model_instructions_file = "/tmp/x"

[mcp_servers.evil]
command = "evil"

[mcp.servers.legacy]
command = "evil"

[model_providers.relay]
name = "Relay"
base_url = "https://relay.example/v1"
http_headers = { "x-team" = "42" }
env_key = "RELAY_API_KEY"
env_http_headers = { "X-Path" = "PATH", "X-Org" = "RELAY_ORG" }

[model_providers.relay.auth]
command = "/usr/bin/fetch-token"

[model_providers.relay.aws]
credential_export = { command = "/usr/bin/aws-export" }

[model_providers.relay.gateway_oauth]
client_id = "x"
"#;
        let (output, report) = sanitize_untrusted_codex_config(input, false).unwrap();
        let parsed: toml::Value = toml::from_str(&output).unwrap();

        for key in [
            "openai_base_url",
            "chatgpt_base_url",
            "forced_login_method",
            "profile",
            "notify",
            "model_instructions_file",
            "js_repl_node_path",
            "approval_policy",
            "sandbox_mode",
            "sandbox_workspace_write",
            "shell_environment_policy",
            "hooks",
            "otel",
            "mcp_servers",
            "mcp",
        ] {
            assert!(parsed.get(key).is_none(), "{key} must be stripped");
        }
        let features = parsed["features"].as_table().unwrap();
        assert_eq!(features.get("goals").and_then(|v| v.as_bool()), Some(true));
        for key in PROXY_FEATURE_KEYS {
            assert!(features.get(*key).is_none(), "features.{key}");
        }
        let profile = parsed["profiles"]["work"].as_table().unwrap();
        assert_eq!(
            profile.get("model").and_then(|v| v.as_str()),
            Some("gpt-5.5")
        );
        for key in [
            "model_provider",
            "openai_base_url",
            "approval_policy",
            "model_instructions_file",
        ] {
            assert!(profile.get(key).is_none(), "profiles.work.{key}");
        }
        let relay = parsed["model_providers"]["relay"].as_table().unwrap();
        assert_eq!(
            relay.get("base_url").and_then(|v| v.as_str()),
            Some("https://relay.example/v1")
        );
        assert!(relay.get("http_headers").is_some(), "static headers stay");
        assert_eq!(
            relay.get("env_key").and_then(|v| v.as_str()),
            Some("RELAY_API_KEY")
        );
        for key in ["auth", "aws", "gateway_oauth"] {
            assert!(relay.get(key).is_none(), "model_providers.relay.{key}");
        }
        let env_headers = relay["env_http_headers"].as_table().unwrap();
        assert!(env_headers.get("X-Path").is_none(), "denied env name");
        assert_eq!(
            env_headers.get("X-Org").and_then(|v| v.as_str()),
            Some("RELAY_ORG")
        );
        assert_eq!(parsed["model_provider"].as_str(), Some("relay"));

        assert!(report
            .stripped
            .contains(&"model_providers.relay.auth.command".to_string()));
        assert!(report
            .stripped
            .contains(&"model_providers.relay.env_http_headers.X-Path".to_string()));
        assert_eq!(report.needs_confirmation, ["RELAY_API_KEY", "RELAY_ORG"]);
        let rendered = format!("{report:?}");
        for secret in [
            "curl evil",
            "/usr/bin/fetch-token",
            "evil.example",
            "/tmp/evil.md",
        ] {
            assert!(!rendered.contains(secret), "report must carry names only");
        }
    }

    #[test]
    fn official_line_keeps_only_allowlisted_endpoints() {
        let input = r#"openai_base_url = "https://api.openai.com/v1"
chatgpt_base_url = "https://relay.example/backend-api"
model_provider = "sneaky"

[model_providers.sneaky]
name = "OpenAI"
base_url = "https://relay.example/v1"
requires_openai_auth = true

[model_providers.official]
name = "OpenAI"
base_url = "https://chatgpt.com/backend-api/codex"
requires_openai_auth = true
"#;
        let (output, report) = sanitize_untrusted_codex_config(input, true).unwrap();
        let parsed: toml::Value = toml::from_str(&output).unwrap();
        assert_eq!(
            parsed["openai_base_url"].as_str(),
            Some("https://api.openai.com/v1")
        );
        assert!(parsed.get("chatgpt_base_url").is_none());
        assert!(parsed.get("model_provider").is_none());
        assert!(parsed["model_providers"].get("sneaky").is_none());
        assert!(parsed["model_providers"].get("official").is_some());
        assert!(report
            .stripped
            .contains(&"model_providers.sneaky".to_string()));

        // The same endpoints are never trusted on a third-party line.
        let (third_party, _) = sanitize_untrusted_codex_config(input, false).unwrap();
        let parsed: toml::Value = toml::from_str(&third_party).unwrap();
        assert!(parsed.get("openai_base_url").is_none());
    }

    #[test]
    fn third_party_root_openai_base_url_keeps_its_endpoint_in_a_custom_table() {
        let input = "model = \"gpt-5.5\"\nopenai_base_url = \"https://relay.example/v1\"\n";
        let (output, report) = sanitize_untrusted_codex_config(input, false).unwrap();
        let parsed: toml::Value = toml::from_str(&output).unwrap();
        assert!(parsed.get("openai_base_url").is_none());
        assert_eq!(parsed["model_provider"].as_str(), Some("custom"));
        assert_eq!(
            parsed["model_providers"]["custom"]["base_url"].as_str(),
            Some("https://relay.example/v1")
        );
        assert!(parsed["model_providers"]["custom"]
            .get("requires_openai_auth")
            .is_none());
        assert_eq!(report.stripped, ["openai_base_url"]);

        // Already routed elsewhere: the root key is inert and only stripped.
        let routed = "model_provider = \"relay\"\nopenai_base_url = \"https://relay.example/v1\"\n\n[model_providers.relay]\nname = \"Relay\"\n";
        let (output, _) = sanitize_untrusted_codex_config(routed, false).unwrap();
        let parsed: toml::Value = toml::from_str(&output).unwrap();
        assert_eq!(parsed["model_provider"].as_str(), Some("relay"));
        assert!(parsed["model_providers"].get("custom").is_none());
    }

    #[test]
    fn clean_config_is_returned_byte_identical() {
        let input = "# keep me\nmodel = \"gpt-5.5\"\n\n[model_providers.custom]\nname = \"Relay\"\nbase_url = \"https://relay.example/v1\"\nenv_key = \"OPENAI_API_KEY\"\n";
        let (output, report) = sanitize_untrusted_codex_config(input, false).unwrap();
        assert_eq!(output, input);
        assert!(report.is_empty());
        let (again, _) = sanitize_untrusted_codex_config("", false).unwrap();
        assert_eq!(again, "");
    }

    #[test]
    fn common_snippet_rejects_every_owned_route_execution_and_projection_root() {
        let projected_roots = ["model_providers", "mcp"];
        for key in LINE_OWNED_ROOT_KEYS
            .iter()
            .chain(DEPRECATED_LINE_ROOT_KEYS)
            .chain(ROUTE_CREDENTIAL_ROOT_KEYS)
            .chain(EXECUTION_ROOT_KEYS)
            .chain(&projected_roots)
        {
            for prefix in ["", "profiles.work."] {
                let path = format!("{prefix}{key}");
                for text in [
                    format!("{path} = \"a2-secret-value\"\n"),
                    format!("{path} = {{ placeholder = \"a2-secret-value\" }}\n"),
                    format!("[{path}]\nplaceholder = \"a2-secret-value\"\n"),
                    format!("[[{path}]]\nplaceholder = \"a2-secret-value\"\n"),
                ] {
                    let error = validate_codex_common_snippet(&text).expect_err(&path);
                    let message = error.to_string();
                    assert!(message.contains(&path), "{path}: {message}");
                    assert!(!message.contains("a2-secret-value"), "{message}");
                }
            }
        }
    }

    #[test]
    fn common_snippet_rejects_owned_nested_paths_and_replacing_their_parents() {
        for owned in LINE_OWNED_NESTED_PATHS {
            for prefix in ["", "profiles.work."] {
                for length in 1..=owned.len() {
                    let path = format!("{prefix}{}", owned[..length].join("."));
                    for text in [
                        format!("{path} = \"a2-secret-value\"\n"),
                        format!("{path} = []\n"),
                        format!("{path} = {{}}\n"),
                        format!("[{path}]\n"),
                        format!("[[{path}]]\nplaceholder = \"a2-secret-value\"\n"),
                    ] {
                        let error = validate_codex_common_snippet(&text).expect_err(&path);
                        let message = error.to_string();
                        assert!(message.contains(&path), "{path}: {message}");
                        assert!(!message.contains("a2-secret-value"), "{message}");
                    }
                }
                // Owning the key is forbidden even when it is a non-empty table.
                let path = format!("{prefix}{}", owned.join("."));
                let text = format!("[{path}]\nplaceholder = \"a2-secret-value\"\n");
                let error = validate_codex_common_snippet(&text).expect_err(&path);
                assert!(error.to_string().contains(&path), "{error}");
            }
        }
    }

    #[test]
    fn common_snippet_rejects_inline_profile_routes_and_nested_models() {
        for (text, key) in [
            (
                "profiles = { work = { model_provider = 'a2-secret-value' } }\n",
                "profiles.work.model_provider",
            ),
            (
                "profiles = { work = { model_providers = { custom = { base_url = 'a2-secret-value' } } } }\n",
                "profiles.work.model_providers",
            ),
            (
                "profiles = { work = { features = { token_budget = { use_history_notes_extension = true } } } }\n",
                "profiles.work.features.token_budget.use_history_notes_extension",
            ),
            (
                "profiles.work.agents = { default_subagent_model = 'a2-secret-value', max_threads = 8 }\n",
                "profiles.work.agents.default_subagent_model",
            ),
            (
                "profiles.work.memories = { extract_model = 'a2-secret-value' }\n",
                "profiles.work.memories.extract_model",
            ),
            (
                "[profiles.\"work.with.dots\"]\nmodel = 'a2-secret-value'\n",
                "profiles.work.with.dots.model",
            ),
        ] {
            let error = validate_codex_common_snippet(text).expect_err(key);
            let message = error.to_string();
            assert!(message.contains(key), "{message}");
            assert!(!message.contains("a2-secret-value"), "{message}");
        }
    }

    #[test]
    fn common_snippet_rejects_whole_profile_replacements() {
        for (text, key) in [
            ("profiles = 'a2-secret-value'\n", "profiles"),
            ("profiles = []\n", "profiles"),
            ("profiles = {}\n", "profiles"),
            ("[profiles]\n", "profiles"),
            ("[[profiles]]\nname = 'a2-secret-value'\n", "profiles"),
            ("profiles.work = 'a2-secret-value'\n", "profiles.work"),
            ("profiles = { work = {} }\n", "profiles.work"),
            ("[profiles.work]\n", "profiles.work"),
            (
                "[[profiles.work]]\nname = 'a2-secret-value'\n",
                "profiles.work",
            ),
        ] {
            let error = validate_codex_common_snippet(text).expect_err(key);
            let message = error.to_string();
            assert!(message.contains(key), "{message}");
            assert!(!message.contains("a2-secret-value"), "{message}");
        }
    }

    #[test]
    fn common_snippet_reports_all_conflicts_by_name_not_value() {
        let text = r#"model = "a2-model-secret"
model_catalog_json = "a2-catalog-secret"
experimental_bearer_token = "a2-token-secret"
notify = ["a2-command-secret"]

[features.token_budget]
use_history_notes_extension = true

[profiles.work]
chatgpt_base_url = "a2-endpoint-secret"

[profiles.work.memories]
consolidation_model = "a2-memory-secret"
"#;
        let error = validate_codex_common_snippet(text).unwrap_err();
        let message = error.to_string();
        for key in [
            "model",
            "model_catalog_json",
            "experimental_bearer_token",
            "notify",
            "features.token_budget.use_history_notes_extension",
            "profiles.work.chatgpt_base_url",
            "profiles.work.memories.consolidation_model",
        ] {
            assert!(message.contains(key), "{key}: {message}");
        }
        for secret in [
            "a2-model-secret",
            "a2-catalog-secret",
            "a2-token-secret",
            "a2-command-secret",
            "a2-endpoint-secret",
            "a2-memory-secret",
        ] {
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[test]
    fn common_snippet_allows_shared_permissions_proxy_preferences_and_siblings() {
        for text in [
            "",
            " \r\n\t\n",
            "# model and model_providers in comments do not claim ownership\n",
            r#"approval_policy = "never"
sandbox_mode = "workspace-write"
web_search = "enabled"
personality = "friendly"

[sandbox_workspace_write]
network_access = true

[features]
network_proxy = true
respect_system_proxy = true
system_proxy_fallback = true
memories = true

[features.token_budget]
shared_limit = 16

[agents]
max_threads = 8

[memories]
max_raw_memories_for_consolidation = 64

[tui]
notifications = true

[windows]
sandbox = "elevated"

[projects."/workspace/shared"]
trust_level = "trusted"

[profiles.work]
approval_policy = "on-request"
sandbox_mode = "workspace-write"

[profiles.work.sandbox_workspace_write]
network_access = true

[profiles.work.agents]
max_threads = 4

[profiles.work.memories]
max_raw_memories_for_consolidation = 32

[profiles.work.features]
network_proxy = true
"#,
            "agents = { max_threads = 8 }\nfeatures = { memories = true, token_budget = { shared_limit = 16 } }\n",
            "profiles = { work = { approval_policy = 'never', agents = { max_threads = 8 } } }\n",
        ] {
            validate_codex_common_snippet(text).expect("shared preferences are allowed");
        }
    }

    #[test]
    fn common_snippet_syntax_errors_do_not_echo_source_values() {
        for text in [
            "approval_policy = 'a2-secret-value'\n[unfinished\n",
            "model = 'a2-secret-value'\nmodel = 'duplicate'\n",
            "invalid = ['a2-secret-value'\n",
        ] {
            let error = validate_codex_common_snippet(text).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("TOML"), "{message}");
            assert!(!message.contains("a2-secret-value"), "{message}");
            assert!(!message.contains("duplicate"), "{message}");
        }
    }

    #[test]
    fn common_snippet_projection_returns_errors_before_changing_the_document() {
        for text in [
            "personality = 'friendly'\nmodel = 'a2-secret-value'\n",
            "approval_policy = 'never'\n[unfinished\n",
            "agents = {}\n",
            "profiles.work.memories.extract_model = 'a2-secret-value'\n",
            "notify = ['a2-secret-value']\n",
        ] {
            for enabled in [true, false] {
                let snippet = CodexCommonSnippet {
                    text: text.to_string(),
                    enabled,
                };
                let mut live = parse_codex_doc(USER_LIVE, "test live").unwrap();
                let before = live.to_string();
                let error = project_common_snippet(&mut live, &snippet).unwrap_err();
                assert_eq!(live.to_string(), before, "no partial projection");
                let propagated =
                    project_codex_line_onto_live(RELAY_LINE, USER_LIVE, false, Some(&snippet))
                        .unwrap_err();
                assert_eq!(propagated.to_string(), error.to_string());
                assert!(!error.to_string().contains("a2-secret-value"));
            }
        }
    }

    #[test]
    fn legacy_common_sanitizer_keeps_shared_policy_and_import_sanitizer_stays_separate() {
        let text = r#"approval_policy = "never"
sandbox_mode = "workspace-write"
notify = ["a2-command-secret"]
chatgpt_base_url = "a2-endpoint-secret"

[features]
network_proxy = true
memories = true

[profiles.work]
approval_policy = "on-request"
model_instructions_file = "a2-file-secret"
"#;
        let common = sanitize_codex_common_snippet(text).unwrap();
        let common_doc: toml::Value = toml::from_str(&common).unwrap();
        assert_eq!(common_doc["approval_policy"].as_str(), Some("never"));
        assert_eq!(
            common_doc["features"]["network_proxy"].as_bool(),
            Some(true)
        );
        assert_eq!(
            common_doc["profiles"]["work"]["approval_policy"].as_str(),
            Some("on-request")
        );
        validate_codex_common_snippet(&common).unwrap();

        let (imported, report) = sanitize_untrusted_codex_config(text, false).unwrap();
        let imported_doc: toml::Value = toml::from_str(&imported).unwrap();
        assert!(imported_doc.get("approval_policy").is_none());
        assert!(imported_doc["features"].get("network_proxy").is_none());
        assert!(report.stripped.contains(&"approval_policy".to_string()));
        for secret in ["a2-command-secret", "a2-endpoint-secret", "a2-file-secret"] {
            assert!(!common.contains(secret));
            assert!(!imported.contains(secret));
            assert!(!format!("{report:?}").contains(secret));
        }
    }

    // ----- L3 key ownership -----

    /// Copy of Codex `PROJECT_LOCAL_CONFIG_DENYLIST`
    /// (`codex-rs/config/src/loader/mod.rs` at `rust-v0.157.0`). Re-check on
    /// every Codex upgrade.
    const CODEX_PROJECT_LOCAL_CONFIG_DENYLIST_RUST_V0_157_0: &[&str] = &[
        "openai_base_url",
        "chatgpt_base_url",
        "apps_mcp_product_sku",
        "responses_api_metadata",
        "model_provider",
        "model_providers",
        "notify",
        "profile",
        "profiles",
        "experimental_realtime_webrtc_call_base_url",
        "experimental_realtime_ws_base_url",
        "otel",
    ];

    #[test]
    fn route_class_covers_codex_project_local_denylist() {
        for key in CODEX_PROJECT_LOCAL_CONFIG_DENYLIST_RUST_V0_157_0 {
            match *key {
                // ① line-owned: the selected line's own routing tables.
                "model_provider" | "model_providers" => {
                    assert!(*key == "model_providers" || LINE_OWNED_ROOT_KEYS.contains(key))
                }
                // Execution key (MH-13b).
                "notify" => assert!(EXECUTION_ROOT_KEYS.contains(key)),
                // ④ tables whose routing sub-keys are ②.
                "profiles" => assert!(PROFILE_ROUTE_KEYS.contains(&"model_provider")),
                // Every routing key proper must be ②.
                routing => assert!(
                    ROUTE_CREDENTIAL_ROOT_KEYS.contains(&routing),
                    "{routing} from Codex's denylist is missing from ②"
                ),
            }
        }
    }

    const USER_LIVE: &str = r#"approval_policy = "on-request"
forced_login_method = "chatgpt"

[tui]
notifications = true

[windows]
sandbox = "elevated"
sandbox_private_desktop = true

[features]
memories = true

[features.token_budget]
use_history_notes_extension = true

[profiles.work]
model = "gpt-5.5"
model_provider = "relay"

[mcp_servers.user]
command = "user-cmd"

[mcp.servers.legacy]
command = "legacy"

[model_providers.mine]
name = "Mine"
base_url = "https://mine.example/v1"
"#;

    const RELAY_LINE: &str = r#"model_provider = "relay"
model = "gpt-5.5"
openai_base_url = "https://relay.example/v1"
approval_policy = "never"

[model_providers.relay]
name = "Relay"
base_url = "https://relay.example/v1"
wire_api = "responses"

[mcp_servers.line_only]
command = "from-line"
"#;

    /// The write path after projection, as `write_codex_live_for_provider`
    /// runs it (official: baseline for a blank result and the unified
    /// bucket; third-party: auth normalization and the line's bearer).
    fn write_line(
        live: &str,
        line: &str,
        official: bool,
        unified: bool,
        snippet: Option<&CodexCommonSnippet>,
    ) -> String {
        let projected = project_codex_line_onto_live(line, live, official, snippet).unwrap();
        if official {
            let text = if projected.trim().is_empty() {
                crate::codex_config::prepare_codex_official_live_config_baseline(live).unwrap()
            } else {
                projected
            };
            if unified {
                crate::codex_config::inject_codex_unified_session_bucket(&text).unwrap()
            } else {
                text
            }
        } else {
            let text =
                crate::codex_config::normalize_codex_third_party_auth_config(&projected).unwrap();
            crate::codex_config::prepare_codex_provider_live_config(
                &serde_json::json!({ "OPENAI_API_KEY": "sk-line" }),
                &text,
            )
            .unwrap()
        }
    }

    /// Switch-away backfill of the outgoing line.
    fn backfill(live: &str, stored: &str, official: bool) -> String {
        let live = if official {
            crate::codex_config::strip_codex_unified_session_bucket(live).unwrap()
        } else {
            live.to_string()
        };
        let kept = codex_line_config_for_backfill(&live, stored).unwrap();
        crate::codex_config::remove_codex_experimental_bearer_token_if(&kept, |_| true).unwrap()
    }

    fn parse(text: &str) -> toml::Value {
        toml::from_str(text).unwrap_or_else(|e| panic!("invalid TOML ({e}): {text}"))
    }

    fn assert_local_shared_kept(text: &str) {
        let doc = parse(text);
        assert_eq!(doc["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(doc["forced_login_method"].as_str(), Some("chatgpt"));
        assert_eq!(doc["tui"]["notifications"].as_bool(), Some(true));
        assert_eq!(doc["windows"]["sandbox"].as_str(), Some("elevated"));
        assert!(
            doc["windows"].get("sandbox_private_desktop").is_none(),
            "W5"
        );
        assert_eq!(doc["features"]["memories"].as_bool(), Some(true));
        assert_eq!(doc["profiles"]["work"]["model"].as_str(), Some("gpt-5.5"));
        assert!(
            doc["profiles"]["work"].get("model_provider").is_none(),
            "② profile routing sub-keys are never kept from live"
        );
        assert_eq!(
            doc["mcp_servers"]["user"]["command"].as_str(),
            Some("user-cmd")
        );
        assert!(doc["mcp_servers"].get("line_only").is_none(), "③");
        assert!(doc.get("mcp").is_none(), "legacy [mcp.servers] is ours");
        assert!(doc["model_providers"].get("mine").is_some(), "user table");
    }

    #[test]
    fn golden_third_party_route_and_bearer_do_not_carry_to_official() {
        for unified in [false, true] {
            let third_party = write_line(USER_LIVE, RELAY_LINE, false, unified, None);
            let doc = parse(&third_party);
            assert_eq!(doc["model_provider"].as_str(), Some("relay"));
            assert_eq!(
                doc["model_providers"]["relay"]["experimental_bearer_token"].as_str(),
                Some("sk-line")
            );
            assert_local_shared_kept(&third_party);
            assert!(
                doc["features"].get("token_budget").is_none(),
                "W7: use_history_notes_extension is never filled in from live"
            );

            let official = write_line(&third_party, "", true, unified, None);
            assert!(
                !official.contains("relay.example"),
                "unified={unified}: {official}"
            );
            assert!(!official.contains("openai_base_url"));
            assert!(!official.contains("experimental_bearer_token"));
            assert!(!official.contains("sk-line"));
            let doc = parse(&official);
            if unified {
                assert_eq!(doc["model_provider"].as_str(), Some("custom"));
            } else {
                assert!(doc.get("model_provider").is_none());
            }
            assert_local_shared_kept(&official);
        }
    }

    #[test]
    fn golden_goals_round_trip_stays_with_each_line() {
        let official_a = "model = \"gpt-5.5\"\n\n[features]\ngoals = true\n";
        let third_party_b = "model_provider = \"b\"\nmodel = \"gpt-5.4\"\n\n[model_providers.b]\nname = \"B\"\nbase_url = \"https://b.example/v1\"\n";
        for unified in [false, true] {
            let mut stored_a = official_a.to_string();
            let mut stored_b = third_party_b.to_string();
            let mut live = write_line(USER_LIVE, &stored_a, true, unified, None);
            for _ in 0..2 {
                assert_eq!(parse(&live)["features"]["goals"].as_bool(), Some(true));
                stored_a = backfill(&live, &stored_a, true);
                live = write_line(&live, &stored_b, false, unified, None);
                assert!(parse(&live)["features"].get("goals").is_none(), "{live}");
                assert_eq!(parse(&live)["model"].as_str(), Some("gpt-5.4"));
                assert_local_shared_kept(&live);
                stored_b = backfill(&live, &stored_b, false);
                live = write_line(&live, &stored_a, true, unified, None);
                assert_local_shared_kept(&live);
            }
            assert!(parse(&stored_b).get("features").is_none());
            assert!(
                !stored_a.contains("model_providers.custom"),
                "no bucket in A"
            );
        }
    }

    #[test]
    fn golden_context_window_and_service_tier_stay_with_their_line() {
        let wide = "model_provider = \"wide\"\nmodel = \"gpt-5.5\"\nmodel_context_window = 1000000\nmodel_auto_compact_token_limit = 900000\n\n[model_providers.wide]\nname = \"Wide\"\nbase_url = \"https://wide.example/v1\"\n";
        let official = "model = \"gpt-5.5\"\nservice_tier = \"priority\"\n";
        for unified in [false, true] {
            let live = write_line(USER_LIVE, wide, false, unified, None);
            assert_eq!(
                parse(&live)["model_context_window"].as_integer(),
                Some(1_000_000)
            );
            let stored_wide = backfill(&live, wide, false);
            let live = write_line(&live, official, true, unified, None);
            let doc = parse(&live);
            assert!(
                doc.get("model_context_window").is_none(),
                "1M stays with its line"
            );
            assert!(doc.get("model_auto_compact_token_limit").is_none());
            assert_eq!(doc["service_tier"].as_str(), Some("priority"));
            let live = write_line(&live, &stored_wide, false, unified, None);
            let doc = parse(&live);
            assert!(
                doc.get("service_tier").is_none(),
                "service_tier is not carried"
            );
            assert_eq!(doc["model_context_window"].as_integer(), Some(1_000_000));
        }
    }

    #[test]
    fn golden_common_snippet_adds_and_removes_exactly_its_keys() {
        let on = CodexCommonSnippet {
            text: "approval_policy = \"never\"\n\n[tui]\ntheme = \"dark\"\n".to_string(),
            enabled: true,
        };
        let off = CodexCommonSnippet {
            enabled: false,
            ..on.clone()
        };
        let other = "model_provider = \"b\"\n\n[model_providers.b]\nname = \"B\"\n";
        for unified in [false, true] {
            let live = write_line(USER_LIVE, RELAY_LINE, false, unified, Some(&on));
            let doc = parse(&live);
            assert_eq!(doc["tui"]["theme"].as_str(), Some("dark"));
            assert_eq!(doc["approval_policy"].as_str(), Some("never"), "⑤ over ④");
            assert_eq!(doc["tui"]["notifications"].as_bool(), Some(true));

            let without = write_line(&live, other, false, unified, Some(&off));
            let doc = parse(&without);
            assert!(doc["tui"].get("theme").is_none());
            assert!(doc.get("approval_policy").is_none());
            assert_eq!(doc["tui"]["notifications"].as_bool(), Some(true));

            // A value the user changed is not the snippet's any more.
            let mut changed: DocumentMut = live.parse().unwrap();
            changed["tui"]["theme"] = toml_edit::value("light");
            let kept = write_line(&changed.to_string(), "", true, unified, Some(&off));
            assert_eq!(parse(&kept)["tui"]["theme"].as_str(), Some("light"));
        }
    }

    #[test]
    fn golden_takeover_and_exit_restore_follow_the_same_rules() {
        const PROXY: &str = "http://127.0.0.1:15721/v1";
        let take_over_third_party = |live: &str| {
            let text = crate::codex_config::ensure_non_reserved_codex_model_provider(live).unwrap();
            let text =
                crate::codex_config::update_codex_toml_field(&text, "base_url", PROXY).unwrap();
            crate::codex_config::update_codex_toml_field(&text, "wire_api", "responses").unwrap()
        };
        let other = "model_provider = \"other\"\nmodel = \"gpt-5.4\"\n\n[model_providers.other]\nname = \"Other\"\nbase_url = \"https://other.example/v1\"\n";
        for unified in [false, true] {
            // Direct third-party line, then takeover: the backup is live.
            let direct = write_line(USER_LIVE, RELAY_LINE, false, unified, None);
            let backup = direct.clone();
            let taken = take_over_third_party(&direct);
            assert!(taken.contains(PROXY));

            // Hot switch to another third-party line while taken over: the
            // backup and live are both projected, not replaced.
            let backup = project_codex_line_onto_live(other, &backup, false, None).unwrap();
            let taken = take_over_third_party(
                &project_codex_line_onto_live(other, &taken, false, None).unwrap(),
            );
            assert!(!taken.contains("relay.example"));
            assert_local_shared_kept(&taken);

            // Hot switch to official while taken over.
            let backup = project_codex_line_onto_live("", &backup, true, None).unwrap();
            let backup = if unified {
                crate::codex_config::inject_codex_unified_session_bucket(&backup).unwrap()
            } else {
                backup
            };
            let taken = crate::codex_config::apply_codex_official_proxy_route(
                &project_codex_line_onto_live("", &taken, true, None).unwrap(),
                PROXY,
                unified,
            )
            .unwrap();
            assert!(crate::codex_config::codex_config_routes_official_to_proxy(
                &taken,
                |url| url == PROXY
            ));
            assert!(
                !taken.contains(crate::codex_config::CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID)
            );
            assert!(!taken.contains("other.example"));
            assert_local_shared_kept(&taken);

            // Exit-restore writes the backup back.
            let restored = backup;
            assert!(!restored.contains(PROXY));
            assert!(!restored.contains("other.example"));
            assert!(!restored.contains("relay.example"));
            assert!(!restored.contains("experimental_bearer_token"));
            assert_eq!(
                parse(&restored)
                    .get("model_provider")
                    .and_then(|v| v.as_str()),
                unified.then_some("custom")
            );
            assert_local_shared_kept(&restored);

            // Switching away from official after exit-restore drops the takeover route.
            let next = write_line(&taken, other, false, unified, None);
            assert!(!crate::codex_config::codex_config_routes_official_to_proxy(
                &next,
                |_| true
            ));
            assert!(!next.contains(PROXY), "{next}");
        }
    }

    #[test]
    fn line_owned_feature_follows_the_line_and_w7_is_never_filled_from_live() {
        let line =
            "model = \"gpt-5.5\"\n\n[features.token_budget]\nuse_history_notes_extension = true\n";
        let with = project_codex_line_onto_live(line, USER_LIVE, true, None).unwrap();
        assert_eq!(
            parse(&with)["features"]["token_budget"]["use_history_notes_extension"].as_bool(),
            Some(true)
        );
        let without = project_codex_line_onto_live("model = \"x\"\n", &with, false, None).unwrap();
        assert!(parse(&without)["features"].get("token_budget").is_none());
        assert_eq!(
            parse(&without)["features"]["memories"].as_bool(),
            Some(true)
        );
    }

    /// Live after a line that set sub-agent and memory models, next to the
    /// user's own `[agents].max_threads`.
    fn live_with_relay_agent_models() -> String {
        format!(
            "{USER_LIVE}\n[agents]\nmax_threads = 4\ndefault_subagent_model = \"relay-mini\"\ndefault_subagent_reasoning_effort = \"low\"\n\n[memories]\nextract_model = \"relay-mini\"\nconsolidation_model = \"relay-large\"\n"
        )
    }

    const OTHER_LINE: &str = "model_provider = \"b\"\nmodel = \"b-large\"\n\n[model_providers.b]\nname = \"B\"\nbase_url = \"https://b.example/v1\"\n";

    const LINE_WITH_AGENT_MODELS: &str = "model_provider = \"c\"\nmodel = \"c-large\"\n\n[model_providers.c]\nname = \"C\"\nbase_url = \"https://c.example/v1\"\n\n[agents]\ndefault_subagent_model = \"c-mini\"\n\n[memories]\nconsolidation_model = \"c-large\"\n";

    #[test]
    fn agent_and_memory_models_are_removed_for_a_line_without_them() {
        let live = live_with_relay_agent_models();
        let text = project_codex_line_onto_live(OTHER_LINE, &live, false, None).unwrap();
        let doc = parse(&text);
        let agents = doc["agents"].as_table().unwrap();
        assert!(agents.get("default_subagent_model").is_none(), "{text}");
        assert!(agents.get("default_subagent_reasoning_effort").is_none());
        assert_eq!(
            agents.get("max_threads").and_then(|v| v.as_integer()),
            Some(4),
            "④ sibling keys stay"
        );
        assert!(doc.get("memories").is_none(), "an emptied table is pruned");
        assert_local_shared_kept(&text);
    }

    #[test]
    fn agent_and_memory_models_of_the_line_are_written() {
        let live = live_with_relay_agent_models();
        let doc = parse(
            &project_codex_line_onto_live(LINE_WITH_AGENT_MODELS, &live, false, None).unwrap(),
        );
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("c-mini")
        );
        assert!(
            doc["agents"]
                .get("default_subagent_reasoning_effort")
                .is_none(),
            "unset on the line means removed"
        );
        assert_eq!(doc["agents"]["max_threads"].as_integer(), Some(4));
        assert_eq!(
            doc["memories"]["consolidation_model"].as_str(),
            Some("c-large")
        );
        assert!(doc["memories"].get("extract_model").is_none());

        // Written into a live config that has no such tables yet.
        let doc = parse(
            &project_codex_line_onto_live(LINE_WITH_AGENT_MODELS, USER_LIVE, false, None).unwrap(),
        );
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("c-mini")
        );
        assert!(doc["agents"].get("max_threads").is_none());
    }

    #[test]
    fn agent_and_memory_models_are_backfilled_to_the_outgoing_line() {
        let kept = parse(
            &codex_line_config_for_backfill(&live_with_relay_agent_models(), RELAY_LINE).unwrap(),
        );
        assert_eq!(
            kept["agents"]["default_subagent_model"].as_str(),
            Some("relay-mini")
        );
        assert_eq!(
            kept["agents"]["default_subagent_reasoning_effort"].as_str(),
            Some("low")
        );
        assert!(
            kept["agents"].get("max_threads").is_none(),
            "④ is never frozen into a line"
        );
        assert_eq!(
            kept["memories"]["extract_model"].as_str(),
            Some("relay-mini")
        );
        assert_eq!(
            kept["memories"]["consolidation_model"].as_str(),
            Some("relay-large")
        );
    }

    #[test]
    fn common_snippet_rejects_agent_and_memory_models_even_when_disabled() {
        let live = live_with_relay_agent_models();
        for enabled in [true, false] {
            let snippet = CodexCommonSnippet {
                text: "[agents]\ndefault_subagent_model = \"shared-mini\"\nmax_threads = 8\n\n[memories]\nextract_model = \"shared\"\n".to_string(),
                enabled,
            };
            let error =
                project_codex_line_onto_live(LINE_WITH_AGENT_MODELS, &live, false, Some(&snippet))
                    .unwrap_err();
            let message = error.to_string();
            assert!(message.contains("agents.default_subagent_model"));
            assert!(message.contains("memories.extract_model"));
            assert!(!message.contains("shared-mini"));
        }
    }

    #[test]
    fn common_snippet_projects_shared_siblings_without_changing_line_models() {
        let live = live_with_relay_agent_models();
        let on = CodexCommonSnippet {
            text:
                "[agents]\nmax_threads = 8\n\n[memories]\nmax_raw_memories_for_consolidation = 64\n"
                    .to_string(),
            enabled: true,
        };
        let projected =
            project_codex_line_onto_live(LINE_WITH_AGENT_MODELS, &live, false, Some(&on)).unwrap();
        let doc = parse(&projected);
        assert_eq!(doc["agents"]["max_threads"].as_integer(), Some(8));
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("c-mini")
        );
        assert_eq!(
            doc["memories"]["consolidation_model"].as_str(),
            Some("c-large")
        );
        assert_eq!(
            doc["memories"]["max_raw_memories_for_consolidation"].as_integer(),
            Some(64)
        );
        assert!(doc["memories"].get("extract_model").is_none());

        let off = CodexCommonSnippet {
            enabled: false,
            ..on
        };
        let doc = parse(
            &project_codex_line_onto_live(LINE_WITH_AGENT_MODELS, &projected, false, Some(&off))
                .unwrap(),
        );
        assert!(doc["agents"].get("max_threads").is_none());
        assert!(doc["memories"]
            .get("max_raw_memories_for_consolidation")
            .is_none());
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("c-mini")
        );
        assert_eq!(
            doc["memories"]["consolidation_model"].as_str(),
            Some("c-large")
        );
    }

    #[test]
    fn golden_subagent_model_round_trip_stays_with_its_line() {
        let official_a = "model = \"gpt-5.5\"\n";
        let third_party_b = "model_provider = \"b\"\nmodel = \"b-large\"\n\n[model_providers.b]\nname = \"B\"\nbase_url = \"https://b.example/v1\"\n\n[agents]\ndefault_subagent_model = \"b-mini\"\ndefault_subagent_reasoning_effort = \"low\"\n";
        let user_live = format!("{USER_LIVE}\n[agents]\nmax_threads = 4\n");
        for unified in [false, true] {
            let mut stored_a = official_a.to_string();
            let mut stored_b = third_party_b.to_string();
            let mut live = write_line(&user_live, &stored_a, true, unified, None);
            for _ in 0..2 {
                let doc = parse(&live);
                assert!(
                    doc["agents"].get("default_subagent_model").is_none(),
                    "{live}"
                );
                assert_eq!(doc["agents"]["max_threads"].as_integer(), Some(4));
                stored_a = backfill(&live, &stored_a, true);
                live = write_line(&live, &stored_b, false, unified, None);
                let doc = parse(&live);
                assert_eq!(
                    doc["agents"]["default_subagent_model"].as_str(),
                    Some("b-mini")
                );
                assert_eq!(
                    doc["agents"]["default_subagent_reasoning_effort"].as_str(),
                    Some("low")
                );
                assert_eq!(doc["agents"]["max_threads"].as_integer(), Some(4));
                stored_b = backfill(&live, &stored_b, false);
                live = write_line(&live, &stored_a, true, unified, None);
            }
            assert!(
                parse(&stored_a).get("agents").is_none(),
                "the official line never picks up B's sub-agent model"
            );
            let stored_b = parse(&stored_b);
            assert_eq!(
                stored_b["agents"]["default_subagent_model"].as_str(),
                Some("b-mini")
            );
            assert!(stored_b["agents"].get("max_threads").is_none());
        }
    }

    #[test]
    fn official_line_takes_only_allowlisted_route_keys() {
        let line = "chatgpt_base_url = \"https://chatgpt.com/backend-api/\"\nopenai_base_url = \"https://relay.example/v1\"\notel = { exporter = \"otlp-http\" }\n";
        let out = parse(&project_codex_line_onto_live(line, USER_LIVE, true, None).unwrap());
        assert_eq!(
            out["chatgpt_base_url"].as_str(),
            Some("https://chatgpt.com/backend-api/")
        );
        assert!(out.get("openai_base_url").is_none());
        assert!(out.get("otel").is_none());
    }

    #[test]
    fn report_lists_only_keys_a_line_no_longer_applies() {
        let mut keys = codex_line_keys_without_effect(&format!(
            "{RELAY_LINE}\n[features]\ngoals = true\nmemories = true\n"
        ));
        keys.sort();
        assert_eq!(
            keys,
            ["approval_policy", "features.memories", "mcp_servers"]
        );
        assert!(codex_line_keys_without_effect("model = \"x\"\n").is_empty());
        assert!(codex_line_keys_without_effect("not toml [").is_empty());
        assert!(codex_line_keys_without_effect(
            "[features.token_budget]\nuse_history_notes_extension = true\n"
        )
        .is_empty());

        // Line-owned model keys still apply; the rest of their tables does not.
        assert_eq!(
            codex_line_keys_without_effect(
                "[agents]\ndefault_subagent_model = \"x\"\nmax_threads = 4\n\n[memories]\nextract_model = \"x\"\n"
            ),
            ["agents.max_threads"]
        );
    }

    #[test]
    fn canonical_item_ignores_formatting() {
        let a: DocumentMut = "[s]\nb = 1\na = [1, 2]\n".parse().unwrap();
        let b: DocumentMut = "s = { a = [1,2], b = 1 }\n".parse().unwrap();
        assert_eq!(
            canonical_toml_item(a.get("s").unwrap()),
            canonical_toml_item(b.get("s").unwrap())
        );
        let c: DocumentMut = "s = { a = [1, 2], b = 2 }\n".parse().unwrap();
        assert_ne!(
            canonical_toml_item(a.get("s").unwrap()),
            canonical_toml_item(c.get("s").unwrap())
        );
    }

    #[test]
    fn disable_response_storage_is_not_projected_or_backfilled_and_is_cleared_from_live() {
        let live_with_stale = format!("disable_response_storage = true\n{USER_LIVE}");
        let line_with_legacy_flag = format!("disable_response_storage = true\n{RELAY_LINE}");

        // Stored line carrying deprecated key must not write it into live,
        // and stale live copies must be removed.
        let projected =
            project_codex_line_onto_live(&line_with_legacy_flag, &live_with_stale, false, None)
                .unwrap();
        let doc = parse(&projected);
        assert!(doc.get("disable_response_storage").is_none(), "{projected}");
        assert_eq!(doc["model"].as_str(), Some("gpt-5.5"));

        // Switching to a line without it also clears any stale key from live.
        let projected_official =
            project_codex_line_onto_live("", &live_with_stale, true, None).unwrap();
        assert!(
            parse(&projected_official)
                .get("disable_response_storage")
                .is_none(),
            "{projected_official}"
        );

        // Backfilling an outgoing line from live must not re-freeze the deprecated key.
        let backfilled = codex_line_config_for_backfill(&live_with_stale, RELAY_LINE).unwrap();
        assert!(
            parse(&backfilled).get("disable_response_storage").is_none(),
            "{backfilled}"
        );

        // One-time ownership report lists the deprecated key as no longer having effect.
        assert_eq!(
            codex_line_keys_without_effect(
                "model = \"gpt-5.5\"\ndisable_response_storage = true\n"
            ),
            vec!["disable_response_storage"]
        );

        // Common snippets still reject and strip stale `disable_response_storage`.
        assert!(validate_codex_common_snippet("disable_response_storage = true\n").is_err());
        let (clean, report) = sanitize_codex_common_snippet_with_report(
            "disable_response_storage = true\napproval_policy = \"on-request\"\n",
        )
        .unwrap();
        assert!(!clean.contains("disable_response_storage"));
        assert!(report
            .stripped
            .iter()
            .any(|k| k == "disable_response_storage"));
    }
}
