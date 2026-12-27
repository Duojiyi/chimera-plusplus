//! Live configuration operations
//!
//! Handles reading and writing live configuration files for Claude, Codex, and Gemini.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
#[cfg(not(test))]
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::app_config::AppType;
use crate::codex_config::{
    get_codex_auth_path, get_codex_config_path, get_codex_model_catalog_path,
};
use crate::config::cas::{Changeset, ChangesetError, FileSnapshot};
use crate::config::{
    delete_file, get_claude_settings_path, json_file_text, read_json_file, write_json_file,
};
use crate::database::Database;
use crate::error::AppError;
use crate::provider::Provider;
use crate::services::mcp::McpService;
use crate::store::AppState;

use super::gemini_auth::{
    detect_gemini_auth_type, ensure_google_oauth_security_flag, GeminiAuthType,
};
use super::normalize_claude_models_in_value;

/// ChatGPT's Codex backend now catalogs gpt-5.6 at a 272K context window,
/// far below the 1.05M API spec; the 372K it listed in mid-2026
/// (openai/codex#31860) is above what it accepts today. Declare the catalog
/// window for both knobs: an overstated window keeps Claude Code from
/// compacting until the upstream rejects the prompt and the turn fails, while
/// an understated one only compacts earlier.
/// Adapted from farion1231/cc-switch be0a9cf0
const CODEX_OAUTH_CLAUDE_MAX_CONTEXT_TOKENS: &str = "272000";
const CODEX_OAUTH_CLAUDE_AUTO_COMPACT_WINDOW: &str = "272000";
/// What earlier versions injected for both knobs. Still recognised as ours
/// when live settings are read back, so an old value is not saved into the
/// line as if the user had chosen it (it would then always win).
const LEGACY_CODEX_OAUTH_CLAUDE_CONTEXT_DEFAULTS: [&str; 1] = ["372000"];
const KIMI_FOR_CODING_CONTEXT_TOKENS: &str = "262144";

/// Model env keys Claude Code may route requests through. The defaults above
/// are calibrated against gpt-5.6's Codex catalog, so every configured model
/// must belong to that family before they are injected — gpt-5.5's upstream
/// catalog oscillates between 272K and 372K and must not inherit them.
const CODEX_OAUTH_MODEL_ENV_KEYS: [&str; 6] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

fn provider_env_targets_gpt56(provider_env: Option<&serde_json::Map<String, Value>>) -> bool {
    let Some(env) = provider_env else {
        return false;
    };
    let mut saw_model = false;
    for key in CODEX_OAUTH_MODEL_ENV_KEYS {
        let Some(value) = env.get(key) else {
            continue;
        };
        let Some(model) = value.as_str() else {
            return false;
        };
        let model = model.trim();
        if model.is_empty() {
            continue;
        }
        saw_model = true;
        if !model.to_ascii_lowercase().starts_with("gpt-5.6") {
            return false;
        }
    }
    saw_model
}

fn is_kimi_for_coding_provider(provider: &Provider) -> bool {
    matches!(
        provider
            .settings_config
            .pointer("/env/ANTHROPIC_BASE_URL")
            .and_then(Value::as_str)
            .map(|url| url.trim().trim_end_matches('/').to_ascii_lowercase())
            .as_deref(),
        Some("https://api.kimi.com/coding" | "https://api.kimi.ai/coding")
    )
}

/// Claude Code assigns unknown non-Claude model ids a 200K context window.
/// Codex OAuth deliberately exposes GPT ids through Claude Code, so enrich the
/// effective live settings for both newly-created and already-saved providers.
/// Explicit user values always win; the defaults are only injected when every
/// configured model targets gpt-5.6.
fn apply_codex_oauth_claude_context_defaults(settings: &mut Value, provider: &Provider) {
    if !provider.is_codex_oauth() {
        return;
    }

    // Read provider-owned values before mutably borrowing the effective
    // settings. This also deliberately prevents a legacy common-config
    // snippet from overriding model-specific context limits.
    let provider_env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object);
    let Some(root) = settings.as_object_mut() else {
        return;
    };
    let env = root.entry("env".to_string()).or_insert_with(|| json!({}));
    let Some(env) = env.as_object_mut() else {
        log::warn!(
            "Cannot apply Codex OAuth Claude context defaults for '{}': env is not an object",
            provider.id
        );
        return;
    };

    let inject_defaults = provider_env_targets_gpt56(provider_env);
    for (key, default_value) in [
        (
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            CODEX_OAUTH_CLAUDE_MAX_CONTEXT_TOKENS,
        ),
        (
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            CODEX_OAUTH_CLAUDE_AUTO_COMPACT_WINDOW,
        ),
    ] {
        match provider_env.and_then(|provider_env| provider_env.get(key)) {
            Some(value) => {
                env.insert(key.to_string(), value.clone());
            }
            None if inject_defaults => {
                env.insert(key.to_string(), Value::String(default_value.to_string()));
            }
            // 老模型不注入默认值，同时剥掉遗留共享片段可能带进来的值
            None => {
                env.remove(key);
            }
        }
    }
}

/// Kimi For Coding serves a 256K window, but Claude Code caps unknown models at
/// 200K unless `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is set — and that env is ignored
/// for `claude-`-prefixed ids, so these defaults only bite when the provider also
/// routes the endpoint's `kimi-for-coding` alias (the preset does). Keep the
/// defaults provider-owned so an old shared snippet cannot override them.
fn apply_kimi_for_coding_context_defaults(settings: &mut Value, provider: &Provider) {
    if !is_kimi_for_coding_provider(provider) {
        return;
    }

    let provider_env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object);
    let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) else {
        return;
    };

    for key in [
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    ] {
        let value = provider_env
            .and_then(|provider_env| provider_env.get(key))
            .cloned()
            .unwrap_or_else(|| Value::String(KIMI_FOR_CODING_CONTEXT_TOKENS.to_string()));
        env.insert(key.to_string(), value);
    }
}

pub(crate) fn sanitize_claude_settings_for_live(settings: &Value) -> Value {
    let mut v = settings.clone();
    if let Some(obj) = v.as_object_mut() {
        // Internal-only fields - never write to Claude Code settings.json
        obj.remove("api_format");
        obj.remove("apiFormat");
        obj.remove("openrouter_compat_mode");
        obj.remove("openrouterCompatMode");
    }
    v
}

/// Claude Code protocol selector env keys that can be unset via `""` tombstones.
/// Adapted from farion1231/cc-switch 9bc68243 (MIT).
const CLAUDE_PROTOCOL_SELECTORS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// Running Claude Code incrementally merges `settings.json`'s `env` into
/// `process.env` (`Object.assign(process.env, env)`). Keys removed from the file
/// stay alive in open sessions until explicitly blanked with `""` tombstones,
/// then swept after `CLAUDE_TOMBSTONE_TTL`.
/// Adapted from farion1231/cc-switch 9bc68243 (MIT).
const CLAUDE_HOT_UNSET_ENV: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

/// Subset of Claude provider-exclusive env keys (including `CLAUDE_CODE_SUBAGENT_MODEL_FORCE`)
/// that open Claude Code sessions drop immediately when overwritten with `""` tombstones.
/// Adapted from farion1231/cc-switch 9bc68243, cf341a8a (MIT).
const CLAUDE_HOT_UNSET_EXCLUSIVE_ENV: &[&str] = &[
    "CLAUDE_CODE_DISABLE_THINKING",
    "CLAUDE_CODE_EXTRA_BODY",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
    "CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING",
    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    "CLAUDE_CODE_DISABLE_ARTIFACT",
    "CLAUDE_CODE_AUTO_MODE_SERVER",
    "CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
];

#[cfg(not(test))]
const CLAUDE_TOMBSTONE_TTL: Duration = Duration::from_secs(10);

static CLAUDE_SETTINGS_LOCK: Mutex<()> = Mutex::new(());
static CLAUDE_LIVE_WRITES: AtomicU64 = AtomicU64::new(0);
static CLAUDE_NEXT_SWEEP: AtomicU64 = AtomicU64::new(0);
static CLAUDE_SCHEDULED_SWEEPS: Mutex<Vec<(u64, ClaudeTombstoneSweep)>> = Mutex::new(Vec::new());

struct ClaudeTombstoneSweep {
    generation: u64,
    path: PathBuf,
    keys: Vec<String>,
}

fn claude_settings_lock() -> std::sync::MutexGuard<'static, ()> {
    CLAUDE_SETTINGS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn is_claude_hot_unset_env(key: &str) -> bool {
    CLAUDE_HOT_UNSET_ENV.contains(&key)
        || CLAUDE_PROTOCOL_SELECTORS.contains(&key)
        || CLAUDE_HOT_UNSET_EXCLUSIVE_ENV.contains(&key)
}

fn has_non_empty_env_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    }
}

fn claude_scheduled_sweeps() -> std::sync::MutexGuard<'static, Vec<(u64, ClaudeTombstoneSweep)>> {
    CLAUDE_SCHEDULED_SWEEPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn sweep_claude_tombstones(sweep: &ClaudeTombstoneSweep) -> Result<(), AppError> {
    sweep_claude_tombstones_inner(
        sweep,
        #[cfg(test)]
        None,
    )
}

fn sweep_claude_tombstones_inner(
    sweep: &ClaudeTombstoneSweep,
    #[cfg(test)] before_commit: Option<&dyn Fn(&Path)>,
) -> Result<(), AppError> {
    let _guard = claude_settings_lock();
    if CLAUDE_LIVE_WRITES.load(Ordering::SeqCst) != sweep.generation {
        return Ok(());
    }
    let snapshot = FileSnapshot::read(&sweep.path)?;
    let Some(bytes) = snapshot.contents() else {
        return Ok(());
    };
    let text = std::str::from_utf8(bytes).map_err(|error| {
        AppError::Config(format!(
            "Failed to decode {}: {error}",
            sweep.path.display()
        ))
    })?;
    let mut live: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
        .map_err(|source| AppError::Json {
            path: sweep.path.display().to_string(),
            source,
        })?;
    let Some(env) = live.get_mut("env").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let mut changed = false;
    for key in &sweep.keys {
        if env.get(key.as_str()).and_then(Value::as_str) == Some("") {
            env.remove(key.as_str());
            changed = true;
        }
    }
    if changed && CLAUDE_LIVE_WRITES.load(Ordering::SeqCst) == sweep.generation {
        #[cfg(test)]
        if let Some(hook) = before_commit {
            hook(&sweep.path);
        }
        let encoded = json_file_text(&live)?.into_bytes();
        let mut changeset = Changeset::new();
        changeset.write(snapshot, encoded)?;
        match changeset.commit() {
            Ok(_) => {}
            Err(ChangesetError::Conflict { .. }) => {
                log::info!(
                    "[Claude] 跳过墓碑清理：{} 在清理前已被外部修改",
                    sweep.path.display()
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn schedule_claude_tombstone_sweep(path: PathBuf, generation: u64, keys: Vec<String>) {
    let id = CLAUDE_NEXT_SWEEP.fetch_add(1, Ordering::SeqCst);
    claude_scheduled_sweeps().push((
        id,
        ClaudeTombstoneSweep {
            generation,
            path,
            keys,
        },
    ));
    // In unit tests, skip background threads that could wake up into another test's temp dir.
    #[cfg(not(test))]
    {
        let due = Instant::now() + CLAUDE_TOMBSTONE_TTL;
        let spawned = std::thread::Builder::new()
            .name("claude-tombstone-sweep".into())
            .spawn(move || {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let sweep = {
                    let mut queue = claude_scheduled_sweeps();
                    let Some(index) = queue.iter().position(|(queued, _)| *queued == id) else {
                        return;
                    };
                    queue.remove(index).1
                };
                if let Err(error) = sweep_claude_tombstones(&sweep) {
                    log::warn!("[Claude] 清理切换留下的空值墓碑失败: {error}");
                }
            });
        if let Err(error) = spawned {
            claude_scheduled_sweeps().retain(|(queued, _)| *queued != id);
            log::warn!("[Claude] 无法安排空值墓碑清理线程: {error}");
        }
    }
}

/// Flushes any pending Claude tombstone sweeps synchronously (e.g. during app exit).
pub(crate) fn flush_claude_tombstones() {
    let sweeps: Vec<ClaudeTombstoneSweep> = std::mem::take(&mut *claude_scheduled_sweeps())
        .into_iter()
        .map(|(_, sweep)| sweep)
        .collect();
    for sweep in sweeps {
        if let Err(error) = sweep_claude_tombstones(&sweep) {
            log::warn!("[Claude] 退出前清理空值墓碑失败: {error}");
        }
    }
}

/// Executes `f` while holding `CLAUDE_SETTINGS_LOCK`. If `f` succeeds, advances
/// `CLAUDE_LIVE_WRITES` and cancels any earlier scheduled tombstone sweeps for `path`.
pub(crate) fn with_claude_settings_lock_and_invalidate<F, T>(
    path: &Path,
    f: F,
) -> Result<T, AppError>
where
    F: FnOnce() -> Result<T, AppError>,
{
    let _guard = claude_settings_lock();
    let result = f()?;
    CLAUDE_LIVE_WRITES.fetch_add(1, Ordering::SeqCst);
    claude_scheduled_sweeps().retain(|(_, sweep)| sweep.path != path);
    Ok(result)
}

/// Writes Claude live `settings.json` while serialized with provider switches and
/// tombstone sweeps, invalidating any earlier scheduled sweeps for `path`.
pub(crate) fn write_claude_settings_coordinated(
    path: &Path,
    value: &Value,
) -> Result<(), AppError> {
    with_claude_settings_lock_and_invalidate(path, || write_json_file(path, value))
}

#[cfg(test)]
pub(crate) fn claude_live_write_generation() -> u64 {
    CLAUDE_LIVE_WRITES.load(Ordering::SeqCst)
}

fn delete_claude_settings_coordinated(path: &Path) -> Result<(), AppError> {
    with_claude_settings_lock_and_invalidate(path, || {
        if path.exists() {
            delete_file(path)?;
        }
        Ok(())
    })
}

#[cfg(test)]
fn settle_claude_tombstones() -> Result<(), AppError> {
    let sweeps: Vec<ClaudeTombstoneSweep> = std::mem::take(&mut *claude_scheduled_sweeps())
        .into_iter()
        .map(|(_, sweep)| sweep)
        .collect();
    for sweep in sweeps {
        sweep_claude_tombstones(&sweep)?;
    }
    Ok(())
}

// Switching a route must not erase unrelated settings added by Claude itself
// (plugins, permissions, hooks, etc.). Routing/auth fields must come solely from
// the target provider, especially when returning to the official empty-env row.
// Removed hot-unsettable provider env keys receive temporary `""` tombstones so
// already-open Claude Code sessions immediately drop the previous provider.
// Adapted from farion1231/cc-switch 9bc68243, cf341a8a (MIT).
fn preserve_claude_local_settings_with_tombstones(
    mut target: Value,
    existing: Value,
) -> Result<(Value, Vec<String>), AppError> {
    let target_object = target.as_object_mut().ok_or_else(|| {
        AppError::Config("Claude provider settings must be a JSON object".to_string())
    })?;
    let existing_object = existing.as_object().ok_or_else(|| {
        AppError::Config("Claude settings.json must be a JSON object".to_string())
    })?;
    for (key, value) in existing_object {
        if matches!(
            key.as_str(),
            "env" | "model" | "apiKeyHelper" | "apiBaseUrl" | "primaryModel" | "smallFastModel"
        ) || super::ProviderService::is_sensitive_config_key(key)
        {
            continue;
        }
        target_object
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }

    let mut tombstones = Vec::new();
    if let Some(existing_env) = existing_object.get("env").and_then(Value::as_object) {
        let target_has_key = |key: &str| {
            target_object
                .get("env")
                .and_then(Value::as_object)
                .is_some_and(|env| env.contains_key(key))
        };
        for (key, value) in existing_env {
            if is_claude_hot_unset_env(key)
                && has_non_empty_env_value(value)
                && !target_has_key(key)
            {
                tombstones.push(key.clone());
            }
        }
        if !tombstones.is_empty() {
            let env_entry = target_object
                .entry("env".to_string())
                .or_insert_with(|| json!({}));
            if let Some(target_env) = env_entry.as_object_mut() {
                for key in &tombstones {
                    target_env.insert(key.clone(), Value::String(String::new()));
                }
            } else {
                tombstones.clear();
            }
        }
    }

    Ok((sanitize_claude_settings_for_live(&target), tombstones))
}

#[cfg(test)]
fn preserve_claude_local_settings(target: Value, existing: Value) -> Result<Value, AppError> {
    preserve_claude_local_settings_with_tombstones(target, existing).map(|(settings, _)| settings)
}

pub(crate) fn write_claude_provider_settings(target: &Value) -> Result<(), AppError> {
    write_claude_provider_settings_with_writer(target, write_json_file)
}

fn write_claude_provider_settings_with_writer<W>(target: &Value, writer: W) -> Result<(), AppError>
where
    W: FnOnce(&Path, &Value) -> Result<(), AppError>,
{
    let _guard = claude_settings_lock();
    let path = get_claude_settings_path();
    let existing = if path.exists() {
        read_json_file::<Value>(&path)?
    } else {
        json!({})
    };
    let (settings, mut tombstones) =
        preserve_claude_local_settings_with_tombstones(target.clone(), existing)?;

    // Carry forward any unswept tombstones for this path that the new target did not overwrite,
    // so rapid consecutive switches never leave orphaned `""` entries behind.
    // Read without draining first so an I/O failure in `writer` leaves earlier sweeps intact.
    let target_env_keys: HashSet<String> = target
        .get("env")
        .and_then(Value::as_object)
        .map(|env| env.keys().cloned().collect())
        .unwrap_or_default();
    let carried: Vec<String> = {
        let queue = claude_scheduled_sweeps();
        let mut keys = Vec::new();
        for (_, sweep) in queue.iter() {
            if sweep.path == path {
                for key in &sweep.keys {
                    if !target_env_keys.contains(key)
                        && !tombstones.contains(key)
                        && !keys.contains(key)
                    {
                        keys.push(key.clone());
                    }
                }
            }
        }
        keys
    };
    tombstones.extend(carried);

    writer(&path, &settings)?;
    let generation = CLAUDE_LIVE_WRITES.fetch_add(1, Ordering::SeqCst) + 1;
    claude_scheduled_sweeps().retain(|(_, sweep)| sweep.path != path);
    if !tombstones.is_empty() {
        schedule_claude_tombstone_sweep(path, generation, tombstones);
    }
    Ok(())
}

pub(crate) fn provider_exists_in_live_config(
    app_type: &AppType,
    provider_id: &str,
) -> Result<bool, AppError> {
    match app_type {
        AppType::OpenCode => crate::opencode_config::get_providers()
            .map(|providers| providers.contains_key(provider_id)),
        AppType::OpenClaw => crate::openclaw_config::get_providers()
            .map(|providers| providers.contains_key(provider_id)),
        AppType::Hermes => crate::hermes_config::get_providers()
            .map(|providers| providers.contains_key(provider_id)),
        AppType::Pi => crate::pi_config::pi_provider_exists(provider_id),
        AppType::Omp => Ok(crate::omp_config::get_providers()?.contains_key(provider_id)),
        AppType::Dsh => crate::dsh_config::provider_key_exists(provider_id),
        AppType::Kimi => crate::kimi_config::provider_key_exists(provider_id),
        AppType::Mcode => crate::mcode_config::get_providers()
            .map(|providers| providers.contains_key(provider_id)),
        AppType::Codebuddy => crate::codebuddy_config::provider_key_exists(provider_id),
        AppType::Copilot => crate::copilot_config::provider_key_exists(provider_id),
        AppType::WorkBuddy => crate::workbuddy_config::get_providers()
            .map(|providers| providers.contains_key(provider_id)),
        AppType::Claude
        | AppType::ClaudeDesktop
        | AppType::Codex
        | AppType::Gemini
        | AppType::GrokBuild
        | AppType::Agy => Ok(false),
    }
}

pub(crate) fn remove_provider_from_live(
    app_type: &AppType,
    provider_id: &str,
) -> Result<(), AppError> {
    match app_type {
        AppType::OpenCode => remove_opencode_provider_from_live(provider_id),
        AppType::OpenClaw => crate::openclaw_config::remove_provider(provider_id).map(|_| ()),
        AppType::Hermes => crate::hermes_config::remove_provider(provider_id).map(|_| ()),
        AppType::Mcode => crate::mcode_config::remove_provider(provider_id),
        AppType::Kimi => crate::kimi_config::save_and_commit(provider_id, None, false, || Ok(())),
        AppType::Dsh => crate::dsh_config::save_and_commit(provider_id, None, false, || Ok(())),
        AppType::Copilot => {
            crate::copilot_config::save_and_commit(provider_id, None, false, || Ok(()))
        }
        AppType::WorkBuddy => crate::workbuddy_config::remove_provider(provider_id),
        AppType::Codebuddy => crate::codebuddy_config::remove_provider(provider_id),
        AppType::Claude
        | AppType::ClaudeDesktop
        | AppType::Codex
        | AppType::Gemini
        | AppType::GrokBuild
        | AppType::Pi
        | AppType::Omp
        | AppType::Agy => Err(AppError::Message(format!(
            "App {} does not support remove from live config",
            app_type.as_str()
        ))),
    }
}

fn json_is_subset(target: &Value, source: &Value) -> bool {
    match source {
        Value::Object(source_map) => {
            let Some(target_map) = target.as_object() else {
                return false;
            };
            source_map.iter().all(|(key, source_value)| {
                target_map
                    .get(key)
                    .is_some_and(|target_value| json_is_subset(target_value, source_value))
            })
        }
        Value::Array(source_arr) => {
            let Some(target_arr) = target.as_array() else {
                return false;
            };
            json_array_contains_subset(target_arr, source_arr)
        }
        _ => target == source,
    }
}

fn json_array_contains_subset(target_arr: &[Value], source_arr: &[Value]) -> bool {
    let mut matched = vec![false; target_arr.len()];

    source_arr.iter().all(|source_item| {
        if let Some((index, _)) = target_arr.iter().enumerate().find(|(index, target_item)| {
            !matched[*index] && json_is_subset(target_item, source_item)
        }) {
            matched[index] = true;
            true
        } else {
            false
        }
    })
}

fn json_remove_array_items(target_arr: &mut Vec<Value>, source_arr: &[Value]) {
    for source_item in source_arr {
        if let Some(index) = target_arr
            .iter()
            .position(|target_item| json_is_subset(target_item, source_item))
        {
            target_arr.remove(index);
        }
    }
}

fn json_deep_merge(target: &mut Value, source: &Value) {
    match (target, source) {
        (Value::Object(target_map), Value::Object(source_map)) => {
            for (key, source_value) in source_map {
                match target_map.get_mut(key) {
                    Some(target_value) => json_deep_merge(target_value, source_value),
                    None => {
                        target_map.insert(key.clone(), source_value.clone());
                    }
                }
            }
        }
        (target_value, source_value) => {
            *target_value = source_value.clone();
        }
    }
}

fn json_deep_remove(target: &mut Value, source: &Value) {
    let (Some(target_map), Some(source_map)) = (target.as_object_mut(), source.as_object()) else {
        return;
    };

    for (key, source_value) in source_map {
        let mut remove_key = false;

        if let Some(target_value) = target_map.get_mut(key) {
            if source_value.is_object() && target_value.is_object() {
                json_deep_remove(target_value, source_value);
                remove_key = target_value.as_object().is_some_and(|obj| obj.is_empty());
            } else if let (Some(target_arr), Some(source_arr)) =
                (target_value.as_array_mut(), source_value.as_array())
            {
                json_remove_array_items(target_arr, source_arr);
                remove_key = target_arr.is_empty();
            } else if json_is_subset(target_value, source_value) {
                remove_key = true;
            }
        }

        if remove_key {
            target_map.remove(key);
        }
    }
}

fn toml_value_is_subset(target: &toml_edit::Value, source: &toml_edit::Value) -> bool {
    match (target, source) {
        (toml_edit::Value::String(target), toml_edit::Value::String(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Integer(target), toml_edit::Value::Integer(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Float(target), toml_edit::Value::Float(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Boolean(target), toml_edit::Value::Boolean(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Datetime(target), toml_edit::Value::Datetime(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Array(target), toml_edit::Value::Array(source)) => {
            toml_array_contains_subset(target, source)
        }
        (toml_edit::Value::InlineTable(target), toml_edit::Value::InlineTable(source)) => {
            source.iter().all(|(key, source_item)| {
                target
                    .get(key)
                    .is_some_and(|target_item| toml_value_is_subset(target_item, source_item))
            })
        }
        _ => false,
    }
}

fn toml_array_contains_subset(target: &toml_edit::Array, source: &toml_edit::Array) -> bool {
    let mut matched = vec![false; target.len()];
    let target_items: Vec<&toml_edit::Value> = target.iter().collect();

    source.iter().all(|source_item| {
        if let Some((index, _)) = target_items
            .iter()
            .enumerate()
            .find(|(index, target_item)| {
                !matched[*index] && toml_value_is_subset(target_item, source_item)
            })
        {
            matched[index] = true;
            true
        } else {
            false
        }
    })
}

fn toml_remove_array_items(target: &mut toml_edit::Array, source: &toml_edit::Array) {
    for source_item in source.iter() {
        let index = {
            let target_items: Vec<&toml_edit::Value> = target.iter().collect();
            target_items
                .iter()
                .enumerate()
                .find(|(_, target_item)| toml_value_is_subset(target_item, source_item))
                .map(|(index, _)| index)
        };

        if let Some(index) = index {
            target.remove(index);
        }
    }
}

fn toml_item_is_subset(target: &Item, source: &Item) -> bool {
    if let Some(source_table) = source.as_table_like() {
        let Some(target_table) = target.as_table_like() else {
            return false;
        };
        return source_table.iter().all(|(key, source_item)| {
            target_table
                .get(key)
                .is_some_and(|target_item| toml_item_is_subset(target_item, source_item))
        });
    }

    match (target.as_value(), source.as_value()) {
        (Some(target_value), Some(source_value)) => {
            toml_value_is_subset(target_value, source_value)
        }
        _ => false,
    }
}

fn merge_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            merge_toml_table_like(target_table, source_table);
            return;
        }
    }

    *target = source.clone();
}

fn merge_toml_table_like(target: &mut dyn TableLike, source: &dyn TableLike) {
    for (key, source_item) in source.iter() {
        match target.get_mut(key) {
            Some(target_item) => merge_toml_item(target_item, source_item),
            None => {
                target.insert(key, source_item.clone());
            }
        }
    }
}

fn remove_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            remove_toml_table_like(target_table, source_table);
            if target_table.is_empty() {
                *target = Item::None;
            }
            return;
        }
    }

    if let Some(source_value) = source.as_value() {
        let mut remove_item = false;

        if let Some(target_value) = target.as_value_mut() {
            match (target_value, source_value) {
                (toml_edit::Value::Array(target_arr), toml_edit::Value::Array(source_arr)) => {
                    toml_remove_array_items(target_arr, source_arr);
                    remove_item = target_arr.is_empty();
                }
                (target_value, source_value)
                    if toml_value_is_subset(target_value, source_value) =>
                {
                    remove_item = true;
                }
                _ => {}
            }
        }

        if remove_item {
            *target = Item::None;
        }
    }
}

fn remove_toml_table_like(target: &mut dyn TableLike, source: &dyn TableLike) {
    let keys: Vec<String> = source.iter().map(|(key, _)| key.to_string()).collect();

    for key in keys {
        let mut remove_key = false;
        if let (Some(target_item), Some(source_item)) = (target.get_mut(&key), source.get(&key)) {
            remove_toml_item(target_item, source_item);
            remove_key = target_item.is_none()
                || target_item
                    .as_table_like()
                    .is_some_and(|table_like| table_like.is_empty());
        }

        if remove_key {
            target.remove(&key);
        }
    }
}

/// 前端表单勾选/取消"使用通用配置"时，对编辑器里的 config.toml 文本做
/// 结构化合并/剥离。必须在后端用 toml_edit 做：前端 smol-toml 只能
/// parse → merge → 整文档重序列化，注释全丢、键序重排，还会生成多余的
/// 空父表头（如 `[model_providers]`）。
pub fn update_toml_common_config_snippet(
    config_toml: &str,
    snippet_toml: &str,
    enabled: bool,
) -> Result<String, AppError> {
    let trimmed = snippet_toml.trim();
    if trimmed.is_empty() {
        return Ok(config_toml.to_string());
    }

    let mut target_doc = if config_toml.trim().is_empty() {
        DocumentMut::new()
    } else {
        config_toml
            .parse::<DocumentMut>()
            .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?
    };
    let source_doc = trimmed
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex common config snippet: {e}")))?;

    if enabled {
        merge_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
    } else {
        remove_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
    }

    Ok(target_doc.to_string())
}

pub(crate) fn settings_contain_common_config(
    app_type: &AppType,
    settings: &Value,
    snippet: &str,
) -> bool {
    let trimmed = snippet.trim();
    if trimmed.is_empty() {
        return false;
    }

    match app_type {
        AppType::Claude => match serde_json::from_str::<Value>(trimmed) {
            Ok(source) if source.is_object() => json_is_subset(settings, &source),
            _ => false,
        },
        AppType::Codex => {
            let config_toml = settings.get("config").and_then(Value::as_str).unwrap_or("");
            if config_toml.trim().is_empty() {
                return false;
            }

            let target_doc = match config_toml.parse::<DocumentMut>() {
                Ok(doc) => doc,
                Err(_) => return false,
            };
            let source_doc = match trimmed.parse::<DocumentMut>() {
                Ok(doc) => doc,
                Err(_) => return false,
            };

            toml_item_is_subset(target_doc.as_item(), source_doc.as_item())
        }
        AppType::Gemini => match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(source_map)) => {
                let Some(target_map) = settings.get("env").and_then(Value::as_object) else {
                    return false;
                };
                source_map.iter().all(|(key, source_value)| {
                    target_map
                        .get(key)
                        .is_some_and(|target_value| json_is_subset(target_value, source_value))
                })
            }
            _ => false,
        },
        AppType::GrokBuild
        | AppType::OpenCode
        | AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Omp
        | AppType::Agy
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::Copilot
        | AppType::WorkBuddy
        | AppType::Codebuddy
        | AppType::ClaudeDesktop => false,
    }
}

pub(crate) fn provider_uses_common_config(
    app_type: &AppType,
    provider: &Provider,
    snippet: Option<&str>,
) -> bool {
    match provider
        .meta
        .as_ref()
        .and_then(|meta| meta.common_config_enabled)
    {
        Some(explicit) => explicit && snippet.is_some_and(|value| !value.trim().is_empty()),
        None => snippet.is_some_and(|value| {
            settings_contain_common_config(app_type, &provider.settings_config, value)
        }),
    }
}

pub(crate) fn remove_common_config_from_settings(
    app_type: &AppType,
    settings: &Value,
    snippet: &str,
) -> Result<Value, AppError> {
    let trimmed = snippet.trim();
    if trimmed.is_empty() {
        return Ok(settings.clone());
    }

    match app_type {
        AppType::Claude => {
            let source = serde_json::from_str::<Value>(trimmed)
                .map_err(|e| AppError::Message(format!("Invalid Claude common config: {e}")))?;
            let mut result = settings.clone();
            json_deep_remove(&mut result, &source);
            Ok(result)
        }
        AppType::Codex => {
            let mut result = settings.clone();
            let config_toml = settings.get("config").and_then(Value::as_str).unwrap_or("");
            let mut target_doc = if config_toml.trim().is_empty() {
                DocumentMut::new()
            } else {
                config_toml.parse::<DocumentMut>().map_err(|e| {
                    AppError::Message(format!(
                        "Invalid Codex config.toml while removing common config: {e}"
                    ))
                })?
            };
            let source_doc = trimmed.parse::<DocumentMut>().map_err(|e| {
                AppError::Message(format!("Invalid Codex common config snippet: {e}"))
            })?;

            remove_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
            if let Some(obj) = result.as_object_mut() {
                obj.insert("config".to_string(), Value::String(target_doc.to_string()));
            }
            Ok(result)
        }
        AppType::Gemini => {
            let source = serde_json::from_str::<Value>(trimmed)
                .map_err(|e| AppError::Message(format!("Invalid Gemini common config: {e}")))?;
            let mut result = settings.clone();
            if let Some(env) = result.get_mut("env") {
                json_deep_remove(env, &source);
            }
            Ok(result)
        }
        AppType::GrokBuild
        | AppType::OpenCode
        | AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Omp
        | AppType::Agy
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::Copilot
        | AppType::WorkBuddy
        | AppType::Codebuddy
        | AppType::ClaudeDesktop => Ok(settings.clone()),
    }
}

fn apply_common_config_to_settings(
    app_type: &AppType,
    settings: &Value,
    snippet: &str,
) -> Result<Value, AppError> {
    let trimmed = snippet.trim();
    if trimmed.is_empty() {
        return Ok(settings.clone());
    }

    match app_type {
        AppType::Claude => {
            let source = serde_json::from_str::<Value>(trimmed)
                .map_err(|e| AppError::Message(format!("Invalid Claude common config: {e}")))?;
            let mut result = settings.clone();
            json_deep_merge(&mut result, &source);
            Ok(result)
        }
        AppType::Codex => {
            crate::codex_key_ownership::validate_codex_common_snippet(trimmed)?;
            let mut result = settings.clone();
            let config_toml = settings.get("config").and_then(Value::as_str).unwrap_or("");
            let mut target_doc = if config_toml.trim().is_empty() {
                DocumentMut::new()
            } else {
                config_toml.parse::<DocumentMut>().map_err(|e| {
                    AppError::Message(format!(
                        "Invalid Codex config.toml while applying common config: {e}"
                    ))
                })?
            };
            let source_doc = trimmed.parse::<DocumentMut>().map_err(|e| {
                AppError::Message(format!("Invalid Codex common config snippet: {e}"))
            })?;

            merge_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
            if let Some(obj) = result.as_object_mut() {
                obj.insert("config".to_string(), Value::String(target_doc.to_string()));
            }
            Ok(result)
        }
        AppType::Gemini => {
            let source = serde_json::from_str::<Value>(trimmed)
                .map_err(|e| AppError::Message(format!("Invalid Gemini common config: {e}")))?;
            let mut result = settings.clone();
            if let Some(env) = result.get_mut("env") {
                json_deep_merge(env, &source);
            } else if let Some(obj) = result.as_object_mut() {
                obj.insert("env".to_string(), source);
            }
            Ok(result)
        }
        AppType::GrokBuild
        | AppType::OpenCode
        | AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Omp
        | AppType::Agy
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::Copilot
        | AppType::WorkBuddy
        | AppType::Codebuddy
        | AppType::ClaudeDesktop => Ok(settings.clone()),
    }
}

pub(crate) fn build_effective_settings_with_common_config(
    db: &Database,
    app_type: &AppType,
    provider: &Provider,
) -> Result<Value, AppError> {
    let snippet = db.get_config_snippet(app_type.as_str())?;
    let mut effective_settings = provider.settings_config.clone();

    if provider_uses_common_config(app_type, provider, snippet.as_deref()) {
        if let Some(snippet_text) = snippet.as_deref() {
            if matches!(app_type, AppType::Codex) {
                // Codex common leaves are applied exactly once by the tracked
                // live projection, after line-owned keys. Merging them into the
                // line here would misidentify newly applied values as originals.
                crate::codex_key_ownership::validate_codex_common_snippet(snippet_text)?;
            } else {
                effective_settings =
                    apply_common_config_to_settings(app_type, &effective_settings, snippet_text)?;
            }
        }
    }

    if matches!(app_type, AppType::Claude) {
        apply_codex_oauth_claude_context_defaults(&mut effective_settings, provider);
        apply_kimi_for_coding_context_defaults(&mut effective_settings, provider);
    }

    Ok(effective_settings)
}

pub(crate) fn write_live_with_common_config(
    db: &Database,
    app_type: &AppType,
    provider: &Provider,
) -> Result<(), AppError> {
    write_live_with_common_config_receipted(db, app_type, provider).map(|_| ())
}

/// Codex retains the successful CAS receipt through all later commit steps.
pub(crate) fn write_live_with_common_config_receipted(
    db: &Database,
    app_type: &AppType,
    provider: &Provider,
) -> Result<Option<crate::config::cas::AppliedChangeset>, AppError> {
    let mut effective_provider = provider.clone();
    effective_provider.settings_config =
        build_effective_settings_with_common_config(db, app_type, provider)?;

    if matches!(app_type, AppType::ClaudeDesktop) {
        crate::claude_desktop_config::apply_provider(db, &effective_provider)?;
        log::info!(
            "Claude Desktop 3P profile '{}' written for provider '{}'",
            crate::claude_desktop_config::PROFILE_ID,
            effective_provider.id
        );
        return Ok(None);
    }

    let codex_snippet = if matches!(app_type, AppType::Codex) {
        codex_common_snippet(db, provider)?
    } else {
        None
    };
    write_live_snapshot_receipted(app_type, &effective_provider, codex_snippet.as_ref())
}

/// ⑤ The stored Codex common config and whether `provider` uses it, for the
/// key-ownership projection (`project_codex_line_onto_live`).
pub(crate) fn codex_common_snippet(
    db: &Database,
    provider: &Provider,
) -> Result<Option<crate::codex_key_ownership::CodexCommonSnippet>, AppError> {
    let Some(text) = db
        .get_config_snippet(AppType::Codex.as_str())?
        .filter(|text| !text.trim().is_empty())
    else {
        return Ok(None);
    };
    let enabled = provider_uses_common_config(&AppType::Codex, provider, Some(&text));
    Ok(Some(crate::codex_key_ownership::CodexCommonSnippet {
        text,
        enabled,
    }))
}

pub(crate) fn strip_common_config_from_live_settings(
    db: &Database,
    app_type: &AppType,
    provider: &Provider,
    live_settings: Value,
) -> Value {
    let snippet = match db.get_config_snippet(app_type.as_str()) {
        Ok(snippet) => snippet,
        Err(err) => {
            log::warn!(
                "Failed to load common config for {} while backfilling '{}': {err}",
                app_type.as_str(),
                provider.id
            );
            return restore_live_settings_for_provider_backfill(app_type, provider, live_settings);
        }
    };

    let backfill_settings = if provider_uses_common_config(app_type, provider, snippet.as_deref()) {
        match snippet.as_deref() {
            Some(snippet_text) => {
                match remove_common_config_from_settings(app_type, &live_settings, snippet_text) {
                    Ok(settings) => settings,
                    Err(err) => {
                        log::warn!(
                            "Failed to strip common config for {} provider '{}': {err}",
                            app_type.as_str(),
                            provider.id
                        );
                        live_settings
                    }
                }
            }
            None => live_settings,
        }
    } else {
        live_settings
    };

    restore_live_settings_for_provider_backfill(app_type, provider, backfill_settings)
}

/// 与 `apply_codex_oauth_claude_context_defaults` 严格对称：注入产物只活在
/// live，切走回填时必须剥掉，否则程序默认值会固化成供应商的"用户显式值"，
/// 之后调整默认值或更换模型时旧值永远压住新默认。仅当"注入会发生且注入的
/// 就是这个值、且存储配置本来没有显式值"时才剥；用户显式存储的值和手改
/// live 成其他数字的值都保留。
fn strip_injected_codex_oauth_context_defaults(settings: &mut Value, provider: &Provider) {
    if !provider.is_codex_oauth() {
        return;
    }
    let provider_env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object);
    if !provider_env_targets_gpt56(provider_env) {
        return;
    }
    let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, default_value) in [
        (
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            CODEX_OAUTH_CLAUDE_MAX_CONTEXT_TOKENS,
        ),
        (
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            CODEX_OAUTH_CLAUDE_AUTO_COMPACT_WINDOW,
        ),
    ] {
        let stored_explicit = provider_env.is_some_and(|e| e.contains_key(key));
        if stored_explicit {
            continue;
        }
        let live_value = env.get(key).and_then(Value::as_str);
        if live_value.is_some_and(|value| {
            value == default_value || LEGACY_CODEX_OAUTH_CLAUDE_CONTEXT_DEFAULTS.contains(&value)
        }) {
            env.remove(key);
        }
    }
}

fn strip_injected_kimi_for_coding_context_defaults(settings: &mut Value, provider: &Provider) {
    if !is_kimi_for_coding_provider(provider) {
        return;
    }
    let provider_env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object);
    let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) else {
        return;
    };
    for key in [
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    ] {
        if provider_env.is_some_and(|provider_env| provider_env.contains_key(key)) {
            continue;
        }
        if env.get(key).and_then(Value::as_str) == Some(KIMI_FOR_CODING_CONTEXT_TOKENS) {
            env.remove(key);
        }
    }
}

fn strip_unswept_claude_tombstones(settings: &mut Value, provider: &Provider) {
    let provider_env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object);
    let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) else {
        return;
    };
    let doomed: Vec<String> = env
        .iter()
        .filter(|(key, value)| {
            is_claude_hot_unset_env(key)
                && value.as_str() == Some("")
                && provider_env.and_then(|stored| stored.get(key.as_str()))
                    != Some(&Value::String(String::new()))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in doomed {
        env.remove(&key);
    }
}

fn restore_live_settings_for_provider_backfill(
    app_type: &AppType,
    provider: &Provider,
    live_settings: Value,
) -> Value {
    if matches!(app_type, AppType::Claude) {
        let mut settings = live_settings;
        strip_injected_codex_oauth_context_defaults(&mut settings, provider);
        strip_injected_kimi_for_coding_context_defaults(&mut settings, provider);
        strip_unswept_claude_tombstones(&mut settings, provider);
        return settings;
    }
    if matches!(app_type, AppType::GrokBuild) {
        let mut settings = live_settings;
        if let Err(err) = crate::grok_config::strip_grok_mcp_servers_from_settings(&mut settings) {
            log::warn!(
                "Failed to strip Grok Build mcp_servers while backfilling '{}': {err}",
                provider.id
            );
        }
        return settings;
    }
    if !matches!(app_type, AppType::Codex) {
        return live_settings;
    }

    let mut settings = live_settings;
    let restore_provider_token =
        crate::codex_config::should_restore_codex_provider_token_for_backfill(
            provider.category.as_deref(),
            &provider.settings_config,
        );
    if let Err(err) = crate::codex_config::restore_codex_settings_for_backfill(
        &mut settings,
        &provider.settings_config,
        restore_provider_token,
    ) {
        log::warn!(
            "Failed to restore Codex settings while backfilling '{}': {err}",
            provider.id
        );
    }

    // MH-19: `settings` above started as a clone of the *entire* live
    // settings.json/auth.json. That's fine for the official row (its stored
    // auth is supposed to track live), but a non-official row must never
    // keep OAuth login material that happened to still be sitting in live
    // auth.json at this exact moment — most commonly right after switching
    // away from official with preserve_codex_official_auth_on_switch on,
    // which deliberately leaves official's own auth.json untouched. Runs
    // after the restore above so a legitimately restored bearer token
    // survives unless it's actually part of the polluted shape.
    if let Some(key) = provider.official_account_key() {
        if let Some(auth) = settings.get("auth") {
            if let crate::codex_accounts::identity::LoginClass::Chatgpt(identity) =
                crate::codex_accounts::identity::classify(auth)
            {
                if identity.key() == key {
                    if let Ok(vault) = crate::codex_accounts::vault::Vault::open_default() {
                        let _ = vault.refresh_existing_slot(&identity, auth);
                    }
                }
            }
        }
        settings["auth"] = json!({});
    } else if provider.category.as_deref() != Some("official") {
        if let Some(auth) = settings.get_mut("auth") {
            if crate::codex_config::scrub_oauth_material_from_non_official_codex_auth(auth) {
                log::info!(
                    "Scrubbed OAuth login material from non-official provider '{}' during backfill",
                    provider.id
                );
            }
        }
    }

    // L3 key ownership: the line keeps only what it owns (① from live, ②
    // from its stored text). Local-shared keys and `[mcp_servers]` stay in
    // live, so a deleted MCP server can never come back with the line.
    if let Err(err) = crate::codex_config::keep_line_owned_codex_config_for_backfill(
        &mut settings,
        &provider.settings_config,
    ) {
        log::warn!(
            "Failed to reduce the backfilled Codex config of '{}': {err}",
            provider.id
        );
    }

    // 统一会话开关注入的共享 `custom` 路由只属于 live 配置；切换回填时
    // 必须剥掉，否则官方供应商的存储配置被污染，关闭开关后无法还原。
    if provider.category.as_deref() == Some("official") {
        if let Err(err) =
            crate::codex_config::strip_codex_unified_session_bucket_from_settings(&mut settings)
        {
            log::warn!(
                "Failed to strip unified session bucket while backfilling '{}': {err}",
                provider.id
            );
        }
    }

    // `modelCatalog` is a cc-switch–private field whose SSOT is the DB. Live's
    // `config.toml` only carries a lossy projection (`model_catalog_json` →
    // generated catalog file) that proxy takeover/restore cycles and Codex.app
    // config rewrites can drop, so `read_live_settings` may reconstruct it as
    // absent. Never let a switch-away backfill from Live erase the stored
    // mapping: prefer the DB provider's `modelCatalog`, falling back to whatever
    // Live reconstructed only when the DB has none.
    if let Some(stored_catalog) = provider.settings_config.get("modelCatalog") {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("modelCatalog".to_string(), stored_catalog.clone());
        }
    }

    settings
}

pub(crate) fn normalize_provider_common_config_for_storage(
    db: &Database,
    app_type: &AppType,
    provider: &mut Provider,
) -> Result<(), AppError> {
    let uses_common_config = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.common_config_enabled)
        .unwrap_or(false);

    if !uses_common_config {
        return Ok(());
    }

    let Some(snippet) = db.get_config_snippet(app_type.as_str())? else {
        return Ok(());
    };

    if snippet.trim().is_empty() {
        return Ok(());
    }

    match remove_common_config_from_settings(app_type, &provider.settings_config, &snippet) {
        Ok(settings) => provider.settings_config = settings,
        Err(err) => {
            log::warn!(
                "Failed to normalize common config before saving {} provider '{}': {err}",
                app_type.as_str(),
                provider.id
            );
        }
    }

    Ok(())
}

/// Live configuration snapshot for backup/restore
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) enum LiveSnapshot {
    Claude {
        settings: Option<Value>,
    },
    ClaudeDesktop {
        snapshot: crate::claude_desktop_config::ClaudeDesktopLiveSnapshot,
    },
    Codex {
        auth: Option<Value>,
        config: Option<String>,
        model_catalog: Option<String>,
        common_projection: Option<String>,
    },
    Gemini {
        env: Option<HashMap<String, String>>,
        config: Option<Value>,
    },
    GrokBuild {
        config: Option<Value>,
    },
}

impl LiveSnapshot {
    /// Whether at least one physical Live file existed when this snapshot was
    /// captured. `capture()` returns `Some` for every supported app even when
    /// all of its files are absent, because that empty snapshot is still needed
    /// to roll back a failed write by deleting newly-created files.
    pub(crate) fn has_live_data(&self) -> bool {
        match self {
            Self::Claude { settings } => settings.is_some(),
            Self::ClaudeDesktop { snapshot } => snapshot.has_live_data(),
            Self::Codex {
                auth,
                config,
                model_catalog,
                common_projection,
            } => {
                auth.is_some()
                    || config.is_some()
                    || model_catalog.is_some()
                    || common_projection.is_some()
            }
            Self::Gemini { env, config } => env.is_some() || config.is_some(),
            Self::GrokBuild { config } => config.is_some(),
        }
    }

    pub(crate) fn capture(app_type: &AppType) -> Result<Option<Self>, AppError> {
        match app_type {
            AppType::Claude => {
                let path = get_claude_settings_path();
                let settings = path.exists().then(|| read_json_file(&path)).transpose()?;
                Ok(Some(Self::Claude { settings }))
            }
            AppType::ClaudeDesktop => Ok(crate::claude_desktop_config::capture_live_snapshot()?
                .map(|snapshot| Self::ClaudeDesktop { snapshot })),
            AppType::Codex => {
                let auth_path = get_codex_auth_path();
                let config_path = get_codex_config_path();
                let model_catalog_path = get_codex_model_catalog_path();
                let auth = auth_path
                    .exists()
                    .then(|| read_json_file(&auth_path))
                    .transpose()?;
                let config = config_path
                    .exists()
                    .then(|| {
                        std::fs::read_to_string(&config_path)
                            .map_err(|e| AppError::io(&config_path, e))
                    })
                    .transpose()?;
                let model_catalog = model_catalog_path
                    .exists()
                    .then(|| {
                        std::fs::read_to_string(&model_catalog_path)
                            .map_err(|e| AppError::io(&model_catalog_path, e))
                    })
                    .transpose()?;
                let ledger_path = crate::codex_common_projection::ledger_path();
                let common_projection = match std::fs::read_to_string(&ledger_path) {
                    Ok(text) => Some(text),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(AppError::io(&ledger_path, error)),
                };
                Ok(Some(Self::Codex {
                    auth,
                    config,
                    model_catalog,
                    common_projection,
                }))
            }
            AppType::Gemini => {
                use crate::gemini_config::{
                    get_gemini_env_path, get_gemini_settings_path, read_gemini_env,
                };
                let env_path = get_gemini_env_path();
                let settings_path = get_gemini_settings_path();
                let env = env_path.exists().then(read_gemini_env).transpose()?;
                let config = settings_path
                    .exists()
                    .then(|| read_json_file(&settings_path))
                    .transpose()?;
                Ok(Some(Self::Gemini { env, config }))
            }
            AppType::GrokBuild => {
                let path = crate::grok_config::get_grok_config_path();
                let config = path
                    .exists()
                    .then(crate::grok_config::read_grok_live_settings)
                    .transpose()?;
                Ok(Some(Self::GrokBuild { config }))
            }
            _ => Ok(None),
        }
    }

    /// The CAS write that puts a Codex snapshot back; `None` for other apps.
    pub(crate) fn codex_restore_write(
        &self,
    ) -> Option<crate::codex_live_write::CodexLiveWrite<'_>> {
        use crate::codex_live_write::{CodexLiveWrite, LiveFile};
        let Self::Codex {
            auth,
            config,
            model_catalog,
            common_projection,
        } = self
        else {
            return None;
        };
        Some(CodexLiveWrite {
            auth: LiveFile::restore(auth.as_ref()),
            config: LiveFile::restore(config.as_deref()),
            model_catalog: LiveFile::restore(model_catalog.as_deref()),
            common_projection: LiveFile::restore(common_projection.as_deref()),
        })
    }

    /// No write receipt means a changed Codex file cannot be claimed as ours.
    /// This check is read-only; an external edit must never authorize restore.
    pub(crate) fn restore_after_failed_write(&self) -> Result<(), AppError> {
        if let Self::Codex {
            auth,
            config,
            model_catalog,
            common_projection,
        } = self
        {
            let Some(Self::Codex {
                auth: now_auth,
                config: now_config,
                model_catalog: now_catalog,
                common_projection: now_projection,
            }) = Self::capture(&AppType::Codex)?
            else {
                return Err(AppError::Config("无法检查 Codex Live 回滚状态".into()));
            };
            return if *auth == now_auth
                && *config == now_config
                && *model_catalog == now_catalog
                && *common_projection == now_projection
            {
                Ok(())
            } else {
                Err(AppError::Config(
                    "Codex Live 回滚冲突：缺少本次写入凭据，已保留当前文件，请检查配置".into(),
                ))
            };
        }
        self.restore()
    }

    #[allow(dead_code)]
    pub(crate) fn restore(&self) -> Result<(), AppError> {
        match self {
            LiveSnapshot::Claude { settings } => {
                let path = get_claude_settings_path();
                if let Some(value) = settings {
                    write_claude_settings_coordinated(&path, value)?;
                } else {
                    delete_claude_settings_coordinated(&path)?;
                }
            }
            LiveSnapshot::ClaudeDesktop { snapshot } => {
                snapshot.restore()?;
            }
            LiveSnapshot::Codex { .. } => {
                // One CAS changeset: all three files come back or none do,
                // and auth.json is restored from the bytes held in memory.
                if let Some(write) = self.codex_restore_write() {
                    crate::codex_live_write::write_codex_live_files(write).map_err(|error| {
                        AppError::Message(format!("恢复 Codex Live 快照失败: {error}"))
                    })?;
                }
            }
            LiveSnapshot::Gemini { env, .. } => {
                use crate::gemini_config::{
                    get_gemini_env_path, get_gemini_settings_path, write_gemini_env_atomic,
                };
                let path = get_gemini_env_path();
                if let Some(env_map) = env {
                    write_gemini_env_atomic(env_map)?;
                } else if path.exists() {
                    delete_file(&path)?;
                }

                let settings_path = get_gemini_settings_path();
                match self {
                    LiveSnapshot::Gemini {
                        config: Some(cfg), ..
                    } => {
                        write_json_file(&settings_path, cfg)?;
                    }
                    LiveSnapshot::Gemini { config: None, .. } if settings_path.exists() => {
                        delete_file(&settings_path)?;
                    }
                    _ => {}
                }
            }
            LiveSnapshot::GrokBuild { config } => {
                let path = crate::grok_config::get_grok_config_path();
                if let Some(config) = config {
                    crate::grok_config::write_grok_live_settings(config)?;
                } else if path.exists() {
                    delete_file(&path)?;
                }
            }
        }
        Ok(())
    }
}

fn write_live_snapshot_receipted(
    app_type: &AppType,
    provider: &Provider,
    codex_snippet: Option<&crate::codex_key_ownership::CodexCommonSnippet>,
) -> Result<Option<crate::config::cas::AppliedChangeset>, AppError> {
    match app_type {
        AppType::Claude => {
            write_claude_provider_settings(&provider.settings_config)?;
        }
        AppType::ClaudeDesktop => {
            return Err(AppError::localized(
                "claude_desktop.live.requires_db_context",
                "Claude Desktop 配置写入需要通过供应商切换流程执行",
                "Claude Desktop configuration must be written through the provider switch flow",
            ));
        }
        AppType::Codex => {
            let obj = provider
                .settings_config
                .as_object()
                .ok_or_else(|| AppError::Config("Codex 供应商配置必须是 JSON 对象".to_string()))?;
            let mut auth = obj
                .get("auth")
                .ok_or_else(|| AppError::Config("Codex 供应商配置缺少 'auth' 字段".to_string()))?
                .clone();

            // Codex may have rotated the saved account it still holds in
            // auth.json while a third-party line was active; keep that login
            // before this write can replace it (U4 A2).
            crate::codex_accounts::refresh_slot_before_live_write(
                &crate::codex_config::get_codex_config_dir(),
            );

            if let Some(key) = provider.official_account_key() {
                let vault = crate::codex_accounts::vault::Vault::open_default()?;
                let slot = vault.applicable_slot(key)?;
                auth = slot.auth;
            }

            let config_str = obj.get("config").and_then(|v| v.as_str());

            // Native (direct) Responses and Anthropic providers must suppress Codex's
            // freeform apply_patch custom tool via the generated catalog; chat/proxy
            // providers keep the default tool set. Uses the same Anthropic detection as
            // the proxy router (apiFormat meta/settings + TOML wire_api).
            let profile = crate::proxy::providers::resolve_codex_catalog_tool_profile(provider);

            return crate::codex_config::write_codex_provider_live_with_catalog(
                &provider.settings_config,
                provider.category.as_deref(),
                &auth,
                config_str,
                codex_snippet,
                profile,
            )
            .map(Some);
        }
        AppType::Gemini => {
            // Delegate to write_gemini_live which handles env file writing correctly
            write_gemini_live(provider)?;
        }
        AppType::GrokBuild => {
            crate::grok_config::write_grok_provider_live(provider)?;
        }
        AppType::OpenCode => {
            // OpenCode uses additive mode - write provider to config
            use crate::opencode_config;
            use crate::provider::OpenCodeProviderConfig;

            // Defensive check: if settings_config is a full config structure, extract provider fragment
            let config_to_write = if let Some(obj) = provider.settings_config.as_object() {
                // Detect full config structure (has $schema or top-level provider field)
                if obj.contains_key("$schema") || obj.contains_key("provider") {
                    log::warn!(
                        "OpenCode provider '{}' has full config structure in settings_config, attempting to extract fragment",
                        provider.id
                    );
                    // Try to extract from provider.{id}
                    obj.get("provider")
                        .and_then(|p| p.get(&provider.id))
                        .cloned()
                        .unwrap_or_else(|| provider.settings_config.clone())
                } else {
                    provider.settings_config.clone()
                }
            } else {
                provider.settings_config.clone()
            };

            // Convert settings_config to OpenCodeProviderConfig
            let opencode_config_result =
                serde_json::from_value::<OpenCodeProviderConfig>(config_to_write.clone());

            match opencode_config_result {
                Ok(config) => {
                    opencode_config::set_typed_provider(&provider.id, &config)?;
                    log::info!("OpenCode provider '{}' written to live config", provider.id);
                }
                Err(e) => {
                    log::warn!(
                        "Failed to parse OpenCode provider config for '{}': {}",
                        provider.id,
                        e
                    );
                    // Only write if config looks like a valid provider fragment
                    if config_to_write.get("npm").is_some()
                        || config_to_write.get("options").is_some()
                    {
                        opencode_config::set_provider(&provider.id, config_to_write)?;
                        log::info!(
                            "OpenCode provider '{}' written as raw JSON to live config",
                            provider.id
                        );
                    } else {
                        return Err(AppError::Message(format!(
                            "OpenCode provider '{}' has invalid config structure for live config (must contain 'npm' or 'options')",
                            provider.id
                        )));
                    }
                }
            }
        }

        AppType::OpenClaw => {
            use crate::openclaw_config;
            use crate::openclaw_config::OpenClawProviderConfig;

            match serde_json::from_value::<OpenClawProviderConfig>(provider.settings_config.clone())
            {
                Ok(config) => {
                    openclaw_config::set_typed_provider(&provider.id, &config)?;
                }
                Err(_) => {
                    if provider.settings_config.get("baseUrl").is_some()
                        || provider.settings_config.get("api").is_some()
                        || provider.settings_config.get("models").is_some()
                    {
                        openclaw_config::set_provider(
                            &provider.id,
                            provider.settings_config.clone(),
                        )?;
                    } else {
                        return Err(AppError::Message(format!(
                            "OpenClaw provider '{}' has invalid config structure for live config (must contain 'baseUrl', 'api', or 'models')",
                            provider.id
                        )));
                    }
                }
            }
        }
        AppType::Hermes => {
            crate::hermes_config::set_provider(&provider.id, provider.settings_config.clone())?;
        }
        AppType::Dsh => {
            crate::dsh_config::set_provider(&provider.id, provider.settings_config.clone())?;
        }
        AppType::Kimi => {
            crate::kimi_config::set_provider(&provider.id, provider.settings_config.clone())?;
        }
        AppType::Mcode => {
            crate::mcode_config::set_provider(&provider.id, provider.settings_config.clone())?;
        }
        AppType::WorkBuddy => {
            if !crate::workbuddy_config::is_official_provider(provider) {
                crate::workbuddy_config::set_provider(&provider.id, &provider.settings_config)?;
            }
        }
        AppType::Codebuddy => {
            if !crate::codebuddy_config::is_official_provider(provider) {
                crate::codebuddy_config::set_provider(
                    &provider.id,
                    provider.settings_config.clone(),
                )?;
            }
        }
        AppType::Agy => {
            crate::agy_config::write_live_settings(&provider.settings_config)?;
        }
        AppType::Omp => {
            return Err(AppError::InvalidInput(
                "Oh My Pi providers use the Oh My Pi provider service".to_string(),
            ));
        }
        AppType::Copilot => {
            if crate::copilot_config::is_byok_settings(&provider.settings_config) {
                crate::copilot_config::save_and_commit(
                    &provider.id,
                    Some(&provider.settings_config),
                    false,
                    || Ok(()),
                )?;
            }
        }
        AppType::Pi => {
            return Err(AppError::InvalidInput(
                "Pi providers use the Pi provider service".to_string(),
            ));
        }
    }
    Ok(None)
}

/// Sync all providers to live configuration (for additive mode apps)
///
/// Writes all providers from the database to the live configuration file.
/// Used for OpenCode and other additive mode applications.
fn sync_all_providers_to_live(state: &AppState, app_type: &AppType) -> Result<(), AppError> {
    // Pi / Oh My Pi models.json is the source of truth
    // for membership: a restore/import never re-adds entries removed there.
    if matches!(app_type, AppType::Pi | AppType::Omp) {
        return Ok(());
    }
    let providers = state.db.get_all_providers(app_type.as_str())?;
    let mut synced_count = 0usize;
    let mut failures = Vec::new();

    for provider in providers.values() {
        if provider
            .meta
            .as_ref()
            .and_then(|meta| meta.live_config_managed)
            == Some(false)
        {
            continue;
        }

        if let Err(e) = write_live_with_common_config(state.db.as_ref(), app_type, provider) {
            log::warn!(
                "Failed to sync {:?} provider '{}' to live: {e}",
                app_type,
                provider.id
            );
            failures.push(format!("{}: {e}", provider.id));
            continue;
        }
        synced_count += 1;
    }

    log::info!("Synced {synced_count} {app_type:?} providers to live config");
    live_sync_outcome(failures)
}

pub(crate) fn sync_current_provider_for_app_to_live(
    state: &AppState,
    app_type: &AppType,
) -> Result<(), AppError> {
    if app_type.is_additive_mode() {
        sync_all_providers_to_live(state, app_type)?;
    } else {
        let current_id = match crate::settings::get_effective_current_provider(&state.db, app_type)?
        {
            Some(id) => id,
            None => return Ok(()),
        };

        let providers = state.db.get_all_providers(app_type.as_str())?;
        if let Some(provider) = providers.get(&current_id) {
            write_live_with_common_config(state.db.as_ref(), app_type, provider)?;
        }
    }

    // 本函数语义是"把这个应用同步到 live"，MCP 重投影也只针对该应用；
    // 全量 sync_all_enabled 会把无关应用的 live 损坏牵连进来。投影失败
    // 上抛（不降级）：这里没有已变更的 DB 状态需要保护，调用方重试即可。
    McpService::sync_enabled_for_app(state, app_type)?;

    Ok(())
}

/// Restore/import is not an explicit switch. Do not publish a local URL
/// without its listener, nor copy a mapped protocol into a native client.
async fn ensure_live_route_ready(
    state: &AppState,
    app_type: &AppType,
    provider: &Provider,
) -> Result<(), AppError> {
    if matches!(app_type, AppType::ClaudeDesktop)
        && crate::claude_desktop_config::provider_mode(provider)
            != crate::provider::ClaudeDesktopMode::Direct
    {
        let local = crate::settings::get_current_provider(app_type);
        if local.as_deref() != Some(provider.id.as_str()) || !state.proxy_service.is_running().await
        {
            return Err(AppError::Message(
                "Claude Desktop 的映射线路需要本机路由，未更改桌面配置。请在本机重新应用该线路。"
                    .into(),
            ));
        }
    }
    if super::provider_requires_automatic_routing(app_type, provider)
        && !(state.proxy_service.is_running().await
            && state
                .proxy_service
                .live_takeover_matches_current_proxy(app_type)
                .await
                .unwrap_or(false))
    {
        return Err(AppError::Message(format!(
            "{} 的线路需要本机路由，未写入直连配置。请在本机重新应用该线路。",
            app_type.as_str()
        )));
    }
    Ok(())
}

fn sync_current_provider_for_app_respecting_takeover(
    state: &AppState,
    app_type: &AppType,
) -> Result<(), AppError> {
    let current_id = match crate::settings::get_effective_current_provider(&state.db, app_type)? {
        Some(id) => id,
        None => return Ok(()),
    };

    let current = state
        .db
        .get_provider_by_id(&current_id, app_type.as_str())?
        .ok_or_else(|| AppError::Config("当前线路已变更，请重新读取后再同步。".into()))?;
    let provider = &current;

    // Keep the synchronous writers outside the executor: some of them
    // resolve the listener address via their own synchronous bridge.
    futures::executor::block_on(ensure_live_route_ready(state, app_type, provider))?;
    let has_takeover_state = state.db.has_takeover_state(app_type.as_str())?;
    let live_taken_over = state
        .proxy_service
        .detect_takeover_in_live_config_for_app(app_type);

    // `enabled` is set only after takeover writes complete. During that
    // activation window, backup/live placeholders are the authoritative signal
    // that normal provider sync must not rewrite the managed live file.
    if has_takeover_state || live_taken_over {
        if matches!(app_type, AppType::ClaudeDesktop) {
            write_live_with_common_config(state.db.as_ref(), app_type, provider)?;
        } else {
            futures::executor::block_on(
                state
                    .proxy_service
                    .update_live_backup_from_provider(app_type.as_str(), provider),
            )
            .map_err(|e| AppError::Message(format!("更新 Live 备份失败: {e}")))?;
        }
        return Ok(());
    }

    write_live_with_common_config(state.db.as_ref(), app_type, provider)
}

/// Sync current provider to live configuration
///
/// 使用有效的当前供应商 ID（验证过存在性）。
/// 优先从本地 settings 读取，验证后 fallback 到数据库的 is_current 字段。
/// 这确保了配置导入后无效 ID 会自动 fallback 到数据库。
///
/// For additive mode apps (OpenCode), all providers are synced instead of just the current one.
pub fn sync_current_to_live(state: &AppState) -> Result<(), AppError> {
    sync_current_to_live_except(state, None)
}

/// `sync_current_to_live`, leaving the provider live config of `skip`
/// untouched. MH-13b: while an imported Codex config waits for the user's
/// confirmation, the post-import sync must not write it to live.
pub fn sync_current_to_live_except(
    state: &AppState,
    skip: Option<&AppType>,
) -> Result<(), AppError> {
    // M2.1: an import or restore projects only the tools the user has
    // enabled. A hidden tool's live files are not ours to rewrite just
    // because the imported database happens to carry rows for it.
    let visible_apps = crate::settings::get_settings()
        .visible_apps
        .unwrap_or_default();
    let apps: Vec<AppType> = AppType::all()
        .filter(|app| {
            skip != Some(app) && crate::product_policy::is_tool_enabled(app, &visible_apps)
        })
        .collect();
    sync_selected_apps(state, &apps)
}

/// Confirmation is not another import. Do not touch another tool’s config,
/// MCP servers or skills, even if the user has enabled that tool since then.
pub(crate) fn sync_reviewed_codex_to_live(state: &AppState) -> Result<(), AppError> {
    let visible = crate::settings::get_settings()
        .visible_apps
        .unwrap_or_default();
    if !crate::product_policy::is_tool_enabled(&AppType::Codex, &visible) {
        return Err(AppError::Config(
            "请先在工具管理中显示 Codex，再确认同步。".into(),
        ));
    }
    sync_selected_apps(state, &[AppType::Codex])
}

fn sync_selected_apps(state: &AppState, apps: &[AppType]) -> Result<(), AppError> {
    let mut failures = Vec::new();
    for app_type in apps {
        let will_write = if app_type.is_additive_mode() {
            state
                .db
                .get_all_providers(app_type.as_str())
                .map(|p| !p.is_empty())
        } else {
            crate::settings::get_effective_current_provider(&state.db, app_type)
                .map(|p| p.is_some())
        };
        match will_write {
            Err(error) => {
                failures.push(format!("{app_type:?} provider: {error}"));
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }

        // First-switch protection: the first write of a tool's live config
        // is preceded by a backup of what the user had there.
        let result =
            super::first_write::backup_before_first_live_write(state, app_type).and_then(|()| {
                if app_type.is_additive_mode() {
                    sync_all_providers_to_live(state, app_type)
                } else {
                    sync_current_provider_for_app_respecting_takeover(state, app_type)
                }
            });
        if let Err(error) = result {
            failures.push(format!("{app_type:?} provider: {error}"));
        }
    }
    // Best effort must still report partial failure after attempting every
    // projection. Otherwise restore/import callers incorrectly report success.
    for app_type in apps {
        if let Err(error) = McpService::sync_enabled_for_app(state, app_type) {
            failures.push(format!("{app_type:?} MCP: {error}"));
        }
    }
    for app_type in apps {
        if let Err(error) = crate::services::skill::SkillService::sync_to_app(&state.db, app_type) {
            failures.push(format!("{app_type:?} Skill: {error}"));
        }
    }
    live_sync_outcome(failures)
}

fn live_sync_outcome(failures: Vec<String>) -> Result<(), AppError> {
    if failures.is_empty() {
        Ok(())
    } else {
        let message = format!("部分 Live 配置同步失败: {}", failures.join("; "));
        log::warn!("{message}");
        Err(AppError::Message(message))
    }
}

/// Populate newly encountered DSH profiles with managed providers and enabled MCP servers.
pub(crate) fn initialize_dsh_profiles(state: &AppState) -> Result<(), AppError> {
    let providers_res = state.db.get_all_providers(AppType::Dsh.as_str());
    let server_rows = state.db.get_mcp_server_rows()?;
    let dsh_server_ids = state.db.mcp_server_ids_enabled_for(&AppType::Dsh)?;
    let blocking_mcp = server_rows
        .unreadable
        .iter()
        .find(|entry| dsh_server_ids.contains(&entry.id));

    let providers_map = match providers_res {
        Ok(map) => map,
        Err(err) => {
            if crate::dsh_config::has_uninitialized_profiles()? {
                return Err(err);
            }
            return Ok(());
        }
    };

    if let Some(entry) = blocking_mcp {
        if crate::dsh_config::has_uninitialized_profiles()? {
            return Err(AppError::Database(entry.error.clone()));
        }
        return Ok(());
    }

    let providers = providers_map
        .into_iter()
        .filter(|(_, provider)| {
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.live_config_managed)
                == Some(true)
        })
        .map(|(id, provider)| (id, provider.settings_config))
        .collect();
    let servers = server_rows
        .readable
        .into_iter()
        .filter(|(_, server)| server.apps.dsh)
        .map(|(id, server)| (id, server.server))
        .collect();
    crate::dsh_config::initialize_profiles(&providers, &servers)
}

/// Read current live settings for an app type
pub fn read_live_settings(app_type: AppType) -> Result<Value, AppError> {
    match app_type {
        AppType::Codex => {
            let mut result = crate::codex_config::read_codex_live_settings()?;
            // `modelCatalog` is a cc-switch private field that lives only in
            // the DB SSOT plus the `cc-switch-model-catalog.json` projection
            // file — it is never inlined into `auth.json` or `config.toml`.
            // Reverse-parse the projection so the edit form for the active
            // Codex provider doesn't see an empty mapping table.
            if let Ok(Some(model_catalog)) =
                crate::codex_config::read_codex_model_catalog_simplified_from_live()
            {
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("modelCatalog".to_string(), model_catalog);
                }
            }
            Ok(result)
        }
        AppType::Claude => {
            let path = get_claude_settings_path();
            if !path.exists() {
                return Err(AppError::localized(
                    "claude.live.missing",
                    "Claude Code 配置文件不存在",
                    "Claude settings file is missing",
                ));
            }
            read_json_file(&path)
        }
        AppType::ClaudeDesktop => Err(AppError::localized(
            "claude_desktop.live.read_unsupported",
            "Claude Desktop 3P 配置不支持作为通用 live 配置导入，请使用“从 Claude 导入兼容供应商”。",
            "Claude Desktop 3P configuration cannot be imported as a generic live config. Use 'Import compatible providers from Claude' instead.",
        )),
        AppType::Gemini => {
            use crate::gemini_config::{
                env_to_json, get_gemini_env_path, get_gemini_settings_path, read_gemini_env,
            };

            // Read .env file (environment variables)
            let env_path = get_gemini_env_path();
            if !env_path.exists() {
                return Err(AppError::localized(
                    "gemini.env.missing",
                    "Gemini .env 文件不存在",
                    "Gemini .env file not found",
                ));
            }

            let env_map = read_gemini_env()?;
            let env_json = env_to_json(&env_map);
            let env_obj = env_json.get("env").cloned().unwrap_or_else(|| json!({}));

            // Read settings.json file (MCP config etc.)
            let settings_path = get_gemini_settings_path();
            let config_obj = if settings_path.exists() {
                read_json_file(&settings_path)?
            } else {
                json!({})
            };

            // Return complete structure: { "env": {...}, "config": {...} }
            Ok(json!({
                "env": env_obj,
                "config": config_obj
            }))
        }
        AppType::OpenCode => {
            use crate::opencode_config::{get_opencode_config_path, read_opencode_config};

            let config_path = get_opencode_config_path();
            if !config_path.exists() {
                return Err(AppError::localized(
                    "opencode.config.missing",
                    "OpenCode 配置文件不存在",
                    "OpenCode configuration file not found",
                ));
            }

            let config = read_opencode_config()?;
            Ok(config)
        }
        AppType::GrokBuild => crate::grok_config::read_grok_live_settings(),
        AppType::OpenClaw => {
            use crate::openclaw_config::{get_openclaw_config_path, read_openclaw_config};

            let config_path = get_openclaw_config_path();
            if !config_path.exists() {
                return Err(AppError::localized(
                    "openclaw.config.missing",
                    "OpenClaw 配置文件不存在",
                    "OpenClaw configuration file not found",
                ));
            }
            read_openclaw_config()
        }
        AppType::Hermes => {
            let config_path = crate::hermes_config::get_hermes_config_path();
            if !config_path.exists() {
                return Err(AppError::localized(
                    "hermes.config.missing",
                    "Hermes 配置文件不存在",
                    "Hermes configuration file not found",
                ));
            }
            let yaml_config = crate::hermes_config::read_hermes_config()?;
            crate::hermes_config::yaml_to_json(&yaml_config)
        }
        AppType::Mcode => Ok(json!(crate::mcode_config::get_providers()?)),
        AppType::Kimi => Ok(json!(crate::kimi_config::get_providers()?)),
        AppType::Dsh => Ok(json!(crate::dsh_config::get_providers()?)),
        AppType::WorkBuddy => Ok(json!(crate::workbuddy_config::get_providers()?)),
        AppType::Codebuddy => Ok(json!(crate::codebuddy_config::get_providers()?)),
        AppType::Agy => crate::agy_config::read_live_settings(),
        AppType::Copilot => crate::copilot_config::read_live_settings(),
        AppType::Omp => Err(AppError::InvalidInput(
            "Oh My Pi providers are read from Oh My Pi's native models file".to_string(),
        )),
        AppType::Pi => Err(AppError::InvalidInput(
            "Pi providers are read from Pi's native models file".to_string(),
        )),

    }
}

/// Import default configuration from live files
///
/// Returns `Ok(true)` if a provider was actually imported,
/// `Ok(false)` if skipped (providers already exist for this app).
pub fn import_default_config(state: &AppState, app_type: AppType) -> Result<bool, AppError> {
    // import_xxx_providers_from_live functions, not this generic default config import
    if app_type.is_additive_mode() {
        return Ok(false);
    }

    // 允许 "只有官方 seed 预设" 的情况下继续导入 live：
    // - 启动编排顺序是先 import 后 seed，新用户启动时 providers 为空，导入照常
    // - 老用户已有非 seed provider，跳过导入（正确）
    // - 用户手动点 ProviderEmptyState 的导入按钮时，与官方 seed 共存而不被阻塞
    if state.db.has_non_official_seed_provider(app_type.as_str())? {
        return Ok(false);
    }

    // 拒绝把"被代理接管的 Live"导入为供应商：接管期间 Live 里只有
    // PROXY_MANAGED 占位符和本地代理地址，不是用户的真实配置。一旦导入，
    // 它会成为 current provider（SSOT），后续"无备份恢复"路径会把占位符
    // 当真实配置写回 Live，永久卡在已失效的本地代理上。
    // 典型触发场景：代理接管开启时切换 app_config_dir 并重启，新数据库首启导入。
    if state
        .proxy_service
        .detect_takeover_in_live_config_for_app(&app_type)
    {
        return Err(AppError::localized(
            "provider.import.live_taken_over",
            "Live 配置当前处于代理接管状态（包含占位符），不能导入为供应商。请先关闭代理接管或恢复 Live 配置后重试。",
            "The live config is currently taken over by the proxy (contains placeholders) and cannot be imported as a provider. Disable proxy takeover or restore the live config first.",
        ));
    }

    let settings_config = match app_type {
        AppType::Codex => crate::codex_config::read_codex_live_settings()?,
        AppType::GrokBuild => {
            let mut settings = crate::grok_config::read_grok_live_settings()?;
            let config = settings
                .get("config")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // 官方登录态（无自定义模型表）在这里必须报错：本函数也被启动
            // 自动导入调用，而全项目惯例是"启动自动导入只产出 default，
            // 从不产出官方条目"——否则删掉的官方条目每次重启都会复活。
            // 官方态的成功导入（补官方条目并激活）只挂在手动导入的命令层
            // （`import_default_config_internal`）。
            crate::grok_config::validate_config_toml(config)?;
            crate::grok_config::strip_grok_mcp_servers_from_settings(&mut settings)?;
            settings
        }
        AppType::Claude => {
            let settings_path = get_claude_settings_path();
            if !settings_path.exists() {
                return Err(AppError::localized(
                    "claude.live.missing",
                    "Claude Code 配置文件不存在",
                    "Claude settings file is missing",
                ));
            }
            let mut v = read_json_file::<Value>(&settings_path)?;
            let _ = normalize_claude_models_in_value(&mut v);
            v
        }
        AppType::ClaudeDesktop => {
            return Err(AppError::localized(
                "claude_desktop.import_unsupported",
                "Claude Desktop 3P 配置不能通过通用导入读取，请使用“从 Claude 导入兼容供应商”。",
                "Claude Desktop 3P config cannot be imported through the generic import flow. Use 'Import compatible providers from Claude' instead.",
            ));
        }
        AppType::Gemini => {
            use crate::gemini_config::{
                env_to_json, get_gemini_env_path, get_gemini_settings_path, read_gemini_env,
            };

            // Read .env file (environment variables)
            let env_path = get_gemini_env_path();
            if !env_path.exists() {
                return Err(AppError::localized(
                    "gemini.live.missing",
                    "Gemini 配置文件不存在",
                    "Gemini configuration file is missing",
                ));
            }

            let env_map = read_gemini_env()?;
            let env_json = env_to_json(&env_map);
            let env_obj = env_json.get("env").cloned().unwrap_or_else(|| json!({}));

            // Read settings.json file (MCP config etc.)
            let settings_path = get_gemini_settings_path();
            let config_obj = if settings_path.exists() {
                read_json_file(&settings_path)?
            } else {
                json!({})
            };

            // Return complete structure: { "env": {...}, "config": {...} }
            json!({
                "env": env_obj,
                "config": config_obj
            })
        }
        AppType::Agy => {
            let live = crate::agy_config::read_live_settings()?;
            if !crate::agy_config::has_managed_content(&live) {
                return Ok(false);
            }
            live
        }
        AppType::Copilot => {
            if !crate::copilot_config::settings_path().exists() {
                return Ok(false);
            }
            let live = crate::copilot_config::read_live_settings()?;
            if !crate::copilot_config::has_managed_content(&live) {
                return Ok(false);
            }
            live
        }
        AppType::OpenCode
        | AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Omp
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::WorkBuddy
        | AppType::Codebuddy => {
            unreachable!("additive mode apps are handled by early return")
        }
    };

    let mut provider = Provider::with_id(
        "default".to_string(),
        "default".to_string(),
        settings_config,
        None,
    );
    provider.category = Some(
        if matches!(app_type, AppType::Codex) {
            let config_text = provider
                .settings_config
                .get("config")
                .and_then(Value::as_str);
            let has_provider_key = crate::codex_config::extract_codex_api_key(
                provider.settings_config.get("auth"),
                config_text,
            )
            .is_some();
            let has_login_material = provider
                .settings_config
                .get("auth")
                .is_some_and(crate::codex_config::codex_auth_has_login_material);

            if has_login_material && !has_provider_key {
                "official"
            } else {
                "custom"
            }
        } else {
            "custom"
        }
        .to_string(),
    );

    state.db.save_provider(app_type.as_str(), &provider)?;
    state
        .db
        .set_current_provider(app_type.as_str(), &provider.id)?;
    crate::settings::set_current_provider(&app_type, Some(provider.id.as_str()))?;

    // 初次导入已有配置时随手补出官方入口，对齐其它应用"首启动 = 导入 default
    // + 播种官方条目"的观感。grokbuild 种子晚于 `official_providers_seeded`
    // flag 引入，存量库的主播种不会再跑，只能挂在导入动作上补。
    // 只在导入成功时执行；live 完全不可导入（文件缺失/语法错误/残缺配置）
    // 不会到达这里。失败只 warn。
    if matches!(app_type, AppType::GrokBuild) {
        if let Err(e) = state.db.ensure_official_seed_by_id(
            crate::database::GROKBUILD_OFFICIAL_PROVIDER_ID,
            AppType::GrokBuild,
        ) {
            log::warn!("Failed to ensure grokbuild-official seed after import: {e}");
        }
    }

    Ok(true) // 真正导入了
}

/// Decide whether startup should auto-import the current live config as `default`.
///
/// This is intentionally stricter than the manual import path:
/// if the app already has any provider row at all (including official seeds),
/// startup must skip auto-import to avoid recreating `default` on each launch.
pub fn should_import_default_config_on_startup(
    state: &AppState,
    app_type: &AppType,
) -> Result<bool, AppError> {
    if app_type.is_additive_mode() {
        return Ok(false);
    }

    Ok(!state.db.has_any_provider_for_app(app_type.as_str())?)
}

/// Write Gemini live configuration with authentication handling
pub(crate) fn write_gemini_live(provider: &Provider) -> Result<(), AppError> {
    use crate::gemini_config::{
        get_gemini_settings_path, json_to_env, validate_gemini_settings_strict,
        write_gemini_env_atomic,
    };

    // One-time auth type detection to avoid repeated detection
    let auth_type = detect_gemini_auth_type(provider);

    let env_map = json_to_env(&provider.settings_config)?;

    // Prepare config to write to ~/.gemini/settings.json
    // Behavior:
    // - config is object: use it (merge with existing to preserve mcpServers etc.)
    // - config is null or absent: preserve existing file content
    let settings_path = get_gemini_settings_path();
    let mut config_to_write: Option<Value> = None;

    if let Some(config_value) = provider.settings_config.get("config") {
        if config_value.is_object() {
            // Merge with existing settings to preserve mcpServers and other fields
            let mut merged = if settings_path.exists() {
                read_json_file::<Value>(&settings_path)?
            } else {
                json!({})
            };

            if !merged.is_object() {
                return Err(AppError::Config(
                    "Gemini settings.json must be a JSON object".to_string(),
                ));
            }

            // Merge provider config into existing settings
            if let (Some(merged_obj), Some(config_obj)) =
                (merged.as_object_mut(), config_value.as_object())
            {
                for (k, v) in config_obj {
                    merged_obj.insert(k.clone(), v.clone());
                }
            }
            config_to_write = Some(merged);
        } else if !config_value.is_null() {
            return Err(AppError::localized(
                "gemini.validation.invalid_config",
                "Gemini 配置格式错误: config 必须是对象或 null",
                "Gemini config invalid: config must be an object or null",
            ));
        }
        // config is null: don't modify existing settings.json (preserve mcpServers etc.)
    }

    // If no config specified or config is null, preserve existing file
    if config_to_write.is_none() && settings_path.exists() {
        config_to_write = Some(read_json_file(&settings_path)?);
    }

    match auth_type {
        GeminiAuthType::GoogleOfficial => {
            // Google Official uses OAuth, no API key validation needed.
            // Write user's env vars as-is (e.g. GEMINI_MODEL, custom vars).
            write_gemini_env_atomic(&env_map)?;
        }
        GeminiAuthType::Packycode | GeminiAuthType::Generic => {
            // API Key mode -- require GEMINI_API_KEY
            validate_gemini_settings_strict(&provider.settings_config)?;
            write_gemini_env_atomic(&env_map)?;
        }
    }

    if let Some(config_value) = config_to_write {
        write_json_file(&settings_path, &config_value)?;
    }

    // Set security.auth.selectedType based on auth type
    // - Google Official: OAuth mode
    // - All others: API Key mode
    match auth_type {
        GeminiAuthType::GoogleOfficial => ensure_google_oauth_security_flag(provider)?,
        GeminiAuthType::Packycode | GeminiAuthType::Generic => {
            crate::gemini_config::write_packycode_settings()?;
        }
    }

    Ok(())
}

/// Remove an OpenCode provider from the live configuration
///
/// This is specific to OpenCode's additive mode - removing a provider
/// from the opencode.json file.
pub(crate) fn remove_opencode_provider_from_live(provider_id: &str) -> Result<(), AppError> {
    use crate::opencode_config;

    // Check if OpenCode config directory exists
    if !opencode_config::get_opencode_dir().exists() {
        log::debug!("OpenCode config directory doesn't exist, skipping removal of '{provider_id}'");
        return Ok(());
    }

    opencode_config::remove_provider(provider_id)?;
    log::info!("OpenCode provider '{provider_id}' removed from live config");

    Ok(())
}

/// Import all providers from OpenCode live config to database
///
/// This imports existing providers from ~/.config/opencode/opencode.json
/// into the CC Switch database. Each provider found will be added to the
/// database with is_current set to false.
pub fn import_opencode_providers_from_live(state: &AppState) -> Result<usize, AppError> {
    use crate::opencode_config;

    let providers = opencode_config::get_typed_providers()?;
    if providers.is_empty() {
        return Ok(0);
    }

    let mut imported = 0;
    let mut updated = 0;
    let existing_ids = state.db.get_provider_ids("opencode")?;

    for (id, config) in providers {
        // Convert to Value for settings_config
        let settings_config = match serde_json::to_value(&config) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("Failed to serialize OpenCode provider '{id}': {e}");
                continue;
            }
        };

        if existing_ids.contains(&id) {
            match state.db.get_provider_by_id(&id, "opencode") {
                Ok(Some(existing)) => {
                    let display_name = config.name.clone().unwrap_or_else(|| existing.name.clone());
                    if existing.settings_config != settings_config || existing.name != display_name
                    {
                        let mut provider = existing;
                        provider.name = display_name;
                        provider.settings_config = settings_config;
                        if let Err(e) = state.db.save_provider("opencode", &provider) {
                            log::warn!(
                                "Failed to update OpenCode provider '{id}' from live config: {e}"
                            );
                        } else {
                            updated += 1;
                            log::info!("Updated OpenCode provider '{id}' from live config");
                        }
                    }
                }
                Ok(None) => {
                    log::warn!("OpenCode provider '{id}' disappeared while importing live config")
                }
                Err(e) => log::warn!("Failed to look up OpenCode provider '{id}': {e}"),
            }
            continue;
        }

        // Create provider
        let display_name = config.name.clone().unwrap_or_else(|| id.clone());
        let mut provider = Provider::with_id(id.clone(), display_name, settings_config, None);
        provider.meta = Some(crate::provider::ProviderMeta {
            live_config_managed: Some(true),
            ..Default::default()
        });

        // Save to database
        if let Err(e) = state.db.save_provider("opencode", &provider) {
            log::warn!("Failed to import OpenCode provider '{id}': {e}");
            continue;
        }

        imported += 1;
        log::info!("Imported OpenCode provider '{id}' from live config");
    }

    Ok(imported + updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn additive_sync_does_not_hide_invalid_provider_failures() {
        let state = AppState::new(std::sync::Arc::new(Database::memory().unwrap()));
        // Invalid fragments fail before any filesystem access.
        for id in ["bad-one", "bad-two"] {
            let provider = Provider::with_id(id.into(), id.into(), Value::Null, None);
            state.db.save_provider("opencode", &provider).unwrap();
        }
        let error = sync_all_providers_to_live(&state, &AppType::OpenCode)
            .unwrap_err()
            .to_string();
        assert!(error.contains("bad-one"), "{error}");
        assert!(error.contains("bad-two"), "{error}");
    }

    #[test]
    fn claude_switch_preserves_local_settings_without_previous_route_or_secrets() {
        let existing = json!({
            "enabledPlugins": { "test-plugin": true },
            "permissions": { "allow": ["Read"] },
            "hooks": { "Stop": [] },
            "env": {
                "ANTHROPIC_BASE_URL": "https://old.invalid",
                "ANTHROPIC_AUTH_TOKEN": "old",
                "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                "AWS_REGION": "us-east-1",
                "OPENROUTER_API_KEY": "sk-or-old"
            },
            "model": "old-model", "apiKeyHelper": "old-helper", "apiKey": "old-secret",
            "api_format": "openai_chat"
        });
        let (result, tombstones) =
            preserve_claude_local_settings_with_tombstones(json!({"env": {}}), existing.clone())
                .unwrap();
        for field in ["enabledPlugins", "permissions", "hooks"] {
            assert_eq!(result[field], existing[field]);
        }
        assert_eq!(
            result["env"],
            json!({
                "ANTHROPIC_BASE_URL": "",
                "ANTHROPIC_AUTH_TOKEN": "",
                "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": ""
            }),
            "removed hot-unsettable routing/auth/exclusive keys receive empty-string tombstones; AWS/OPENROUTER are dropped"
        );
        assert!(tombstones.contains(&"ANTHROPIC_BASE_URL".to_string()));
        assert!(tombstones.contains(&"ANTHROPIC_AUTH_TOKEN".to_string()));
        assert!(tombstones.contains(&"CLAUDE_CODE_SUBAGENT_MODEL_FORCE".to_string()));
        assert!(!tombstones.contains(&"AWS_REGION".to_string()));
        assert!(!tombstones.contains(&"OPENROUTER_API_KEY".to_string()));
        assert!(CLAUDE_HOT_UNSET_EXCLUSIVE_ENV.contains(&"CLAUDE_CODE_SUBAGENT_MODEL_FORCE"));
        for field in ["model", "apiKeyHelper", "apiKey", "api_format"] {
            assert!(result.get(field).is_none(), "{field}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn claude_tombstone_write_sweep_and_backfill_roundtrip() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let temp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("CC_SWITCH_TEST_HOME", temp.path());
        let _ = crate::settings::reload_settings();
        claude_scheduled_sweeps().clear();

        let path = get_claude_settings_path();
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-old",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_USE_BEDROCK": "1",
                    "AWS_REGION": "us-east-1"
                },
                "permissions": { "allow": ["Read"] }
            }),
        )
        .expect("seed live");

        // Switch to official empty env: writes empty-string tombstones for hot-unset keys.
        write_claude_provider_settings(&json!({ "env": {} })).expect("write official");
        let live: Value = read_json_file(&path).expect("read live");
        assert_eq!(
            live["env"],
            json!({
                "ANTHROPIC_BASE_URL": "",
                "ANTHROPIC_AUTH_TOKEN": "",
                "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "",
                "CLAUDE_CODE_USE_BEDROCK": ""
            })
        );
        assert_eq!(live["permissions"], json!({ "allow": ["Read"] }));

        // Backfill before sweep must strip unswept tombstones so DB rows stay clean.
        let official_provider = Provider::with_id(
            "official".into(),
            "Official".into(),
            json!({ "env": {} }),
            None,
        );
        let backfilled = restore_live_settings_for_provider_backfill(
            &AppType::Claude,
            &official_provider,
            live.clone(),
        );
        assert_eq!(backfilled["env"], json!({}));

        // User re-populates one key before sweep; sweep must preserve it and remove only empty tombstones.
        let mut edited = live;
        edited["env"]["ANTHROPIC_BASE_URL"] = json!("https://user.example");
        write_json_file(&path, &edited).expect("write user edit");
        settle_claude_tombstones().expect("sweep");

        let after_sweep: Value = read_json_file(&path).expect("read after sweep");
        assert_eq!(
            after_sweep["env"],
            json!({ "ANTHROPIC_BASE_URL": "https://user.example" })
        );

        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();
    }

    #[test]
    fn claude_switch_honors_explicit_target_settings_and_rejects_invalid_live() {
        let target = json!({"env": {"ANTHROPIC_MODEL": "new"}, "enabledPlugins": {}});
        let result = preserve_claude_local_settings(
            target.clone(),
            json!({"enabledPlugins": {"old": true}}),
        )
        .unwrap();
        assert_eq!(result, target);
        assert!(preserve_claude_local_settings(target, json!([])).is_err());
        assert!(preserve_claude_local_settings(json!(null), json!({})).is_err());
    }

    #[test]
    fn live_sync_reports_all_failed_projections() {
        assert!(live_sync_outcome(Vec::new()).is_ok());
        let error = live_sync_outcome(vec![
            "OpenCode provider: write failed".into(),
            "MCP: write failed".into(),
            "Codex Skill: write failed".into(),
        ])
        .unwrap_err()
        .to_string();
        for expected in ["OpenCode provider", "MCP", "Codex Skill"] {
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_snapshot_restore_is_all_or_nothing_when_auth_is_unwritable() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let home = tempfile::tempdir().expect("create test home");
        std::env::set_var("CC_SWITCH_TEST_HOME", home.path());
        let auth_path = get_codex_auth_path();
        let catalog_path = get_codex_model_catalog_path();
        write_json_file(&auth_path, &json!({"OPENAI_API_KEY": "old-test-key"})).expect("seed auth");
        crate::config::write_text_file(&catalog_path, "catalog-a").expect("seed A");
        let snapshot = LiveSnapshot::capture(&AppType::Codex)
            .expect("capture")
            .expect("supported");
        crate::config::write_text_file(&catalog_path, "catalog-b").expect("seed B");
        std::fs::remove_file(&auth_path).expect("remove auth");
        std::fs::create_dir_all(&auth_path).expect("block auth write");
        let error = snapshot.restore().expect_err("auth restore fails");
        assert!(error.to_string().contains("auth.json"));
        // Nothing is half-restored: the catalog keeps the newer state that
        // matches the rest of live.
        assert_eq!(
            std::fs::read_to_string(&catalog_path).expect("catalog"),
            "catalog-b"
        );
        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_snapshot_restore_aborts_cleanly_on_conflict_and_rolls_auth_back_from_memory() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let home = tempfile::tempdir().expect("create test home");
        std::env::set_var("CC_SWITCH_TEST_HOME", home.path());
        let auth_path = get_codex_auth_path();
        let config_path = get_codex_config_path();
        let old_auth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "old"}});
        write_json_file(&auth_path, &old_auth).expect("seed auth");
        crate::config::write_text_file(&config_path, "model = \"old\"\n").expect("seed config");
        let snapshot = LiveSnapshot::capture(&AppType::Codex)
            .expect("capture")
            .expect("supported");

        // A switch writes new files; auth.json is not copied anywhere.
        write_json_file(&auth_path, &json!({"OPENAI_API_KEY": "new"})).expect("new auth");
        crate::config::write_text_file(&config_path, "model = \"new\"\n").expect("new config");
        let entries = std::fs::read_dir(auth_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(entries
            .iter()
            .all(|name| !name.contains("auth") || name == "auth.json"));

        // Another program changes config.toml between plan and commit: the
        // restore aborts before touching anything.
        let planned = crate::codex_live_write::plan(snapshot.codex_restore_write().unwrap())
            .expect("plan restore");
        std::fs::write(&config_path, "model = \"external\"\n").expect("external write");
        assert!(planned.commit().is_err());
        assert_eq!(
            read_json_file::<Value>(&auth_path).expect("auth"),
            json!({"OPENAI_API_KEY": "new"})
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "model = \"external\"\n"
        );

        // Without interference the rollback restores auth.json from memory.
        snapshot.restore().expect("restore");
        assert_eq!(read_json_file::<Value>(&auth_path).expect("auth"), old_auth);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "model = \"old\"\n"
        );

        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
    }

    #[test]
    fn kimi_for_coding_effective_settings_backfill_256k_context() {
        let db = Database::memory().expect("create memory db");
        let provider = Provider::with_id(
            "kimi-for-coding".to_string(),
            "Kimi For Coding".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.kimi.com/coding/",
                    "ANTHROPIC_MODEL": "kimi-for-coding",
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "262144"
                }
            }),
            None,
        );

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("262144")
        );
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("262144")
        );
    }

    #[test]
    fn kimi_for_coding_context_defaults_preserve_user_overrides() {
        let db = Database::memory().expect("create memory db");
        let provider = Provider::with_id(
            "kimi-for-coding".to_string(),
            "Kimi For Coding".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.kimi.com/coding",
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "300000",
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "250000"
                }
            }),
            None,
        );

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("300000")
        );
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("250000")
        );
    }

    #[test]
    fn kimi_for_coding_backfill_strips_only_injected_context_default() {
        let db = Database::memory().expect("create memory db");
        let provider = Provider::with_id(
            "kimi-for-coding".to_string(),
            "Kimi For Coding".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.kimi.com/coding/",
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "262144"
                }
            }),
            None,
        );

        let live = build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
            .expect("build effective settings");
        let backfilled =
            strip_common_config_from_live_settings(&db, &AppType::Claude, &provider, live);
        assert!(backfilled["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
        assert_eq!(
            backfilled["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("262144")
        );
    }

    #[test]
    fn codex_oauth_effective_settings_backfill_gpt_context_defaults() {
        let db = Database::memory().expect("create memory db");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_MODEL": "gpt-5.6"
                }
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("272000")
        );
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("272000")
        );
    }

    #[test]
    fn codex_oauth_context_defaults_preserve_user_overrides() {
        let db = Database::memory().expect("create memory db");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "500000",
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "350000"
                }
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("500000")
        );
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("350000")
        );
    }

    #[test]
    fn codex_oauth_context_defaults_ignore_legacy_common_config_values() {
        let db = Database::memory().expect("create memory db");
        db.set_config_snippet(
            AppType::Claude.as_str(),
            Some(
                json!({
                    "env": {
                        "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "262144",
                        "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "262144"
                    }
                })
                .to_string(),
            ),
        )
        .expect("save legacy common config");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({ "env": { "ANTHROPIC_MODEL": "gpt-5.6" } }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            common_config_enabled: Some(true),
            ..Default::default()
        });

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("272000")
        );
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("272000")
        );
    }

    #[test]
    fn codex_oauth_context_defaults_skip_non_gpt56_models() {
        let db = Database::memory().expect("create memory db");
        db.set_config_snippet(
            AppType::Claude.as_str(),
            Some(
                json!({
                    "env": {
                        "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "262144",
                        "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "262144"
                    }
                })
                .to_string(),
            ),
        )
        .expect("save legacy common config");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_MODEL": "gpt-5.5",
                    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "300000"
                }
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            common_config_enabled: Some(true),
            ..Default::default()
        });

        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        // 旧模型不注入上下文默认值，遗留共享片段带进来的值也要剥掉
        assert!(effective["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
        // 用户显式写在供应商配置里的值仍然生效
        assert_eq!(
            effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("300000")
        );
    }

    /// 往返不动点：注入产物只活在 live，切走回灌后存储配置必须与注入前一致，
    /// 否则程序默认值固化成"用户显式值"，之后调默认值永远压不动。
    #[test]
    fn codex_oauth_backfill_strips_injected_context_defaults() {
        let db = Database::memory().expect("create memory db");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({ "env": { "ANTHROPIC_MODEL": "gpt-5.6" } }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        // 模拟写 live：注入了两个上下文默认值
        let live = build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
            .expect("build effective settings");
        assert_eq!(
            live["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("272000")
        );

        // 模拟切走回灌：注入产物被剥掉，其余字段原样保留
        let backfilled =
            strip_common_config_from_live_settings(&db, &AppType::Claude, &provider, live);
        assert!(backfilled["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
        assert!(backfilled["env"]
            .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .is_none());
        assert_eq!(backfilled["env"]["ANTHROPIC_MODEL"], json!("gpt-5.6"));
    }

    /// 旧版本写进 live 的 372K 也是注入产物：升级后第一次切走回灌时若不认它，
    /// 它会作为"用户显式值"存进线路，从此一直压过新的 272K 默认值。
    #[test]
    fn codex_oauth_backfill_strips_the_old_372k_default() {
        let db = Database::memory().expect("create memory db");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({ "env": { "ANTHROPIC_MODEL": "gpt-5.6" } }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let live = json!({
            "env": {
                "ANTHROPIC_MODEL": "gpt-5.6",
                "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "372000",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "372000"
            }
        });
        let backfilled =
            strip_common_config_from_live_settings(&db, &AppType::Claude, &provider, live);
        assert!(backfilled["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
        assert!(backfilled["env"]
            .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .is_none());

        // 再写 live 时用的是新默认值
        provider.settings_config = backfilled;
        let effective =
            build_effective_settings_with_common_config(&db, &AppType::Claude, &provider)
                .expect("build effective settings");
        assert_eq!(
            effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("272000")
        );
    }

    #[test]
    fn codex_oauth_backfill_keeps_user_context_values() {
        let db = Database::memory().expect("create memory db");
        let mut provider = Provider::with_id(
            "codex-oauth".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_MODEL": "gpt-5.6",
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "500000"
                }
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        // live 里：MAX 是用户显式值；ACW 被用户手改成了非默认数字
        let live = json!({
            "env": {
                "ANTHROPIC_MODEL": "gpt-5.6",
                "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "500000",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "300000"
            }
        });
        let backfilled =
            strip_common_config_from_live_settings(&db, &AppType::Claude, &provider, live);
        assert_eq!(
            backfilled["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            json!("500000")
        );
        assert_eq!(
            backfilled["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
            json!("300000")
        );
    }

    /// C5 回归锁：前端表单的合并/剥离必须走 toml_edit 文档模型。
    /// smol-toml 的 parse→merge→stringify 整文档重序列化会丢注释、
    /// 按字母序重排键、并为 dotted 表生成多余的空父表头。
    #[test]
    fn update_toml_common_config_snippet_preserves_comments_and_key_order() {
        // 刻意非字母序的键序 + 注释，模拟用户手写格式
        let config = r#"# my precious comment
model = "gpt-5.5"
model_provider = "aprov"
disable_response_storage = true

[model_providers.aprov]
# provider comment
name = "A Prov"
base_url = "https://a.example/v1"
"#;
        let snippet = "[tui]\nnotifications = true\n";

        let merged = update_toml_common_config_snippet(config, snippet, true).unwrap();
        assert!(merged.contains("# my precious comment"));
        assert!(merged.contains("# provider comment"));
        let model_pos = merged.find("model = ").unwrap();
        let provider_pos = merged.find("model_provider = ").unwrap();
        let disable_pos = merged.find("disable_response_storage").unwrap();
        assert!(
            model_pos < provider_pos && provider_pos < disable_pos,
            "merge must not reorder user keys, got: {merged}"
        );
        assert!(merged.contains("[tui]"));
        assert!(merged.contains("notifications = true"));
        assert!(
            !merged.contains("[model_providers]\n"),
            "merge must not synthesize an empty parent table header, got: {merged}"
        );

        let removed = update_toml_common_config_snippet(&merged, snippet, false).unwrap();
        assert!(!removed.contains("[tui]"), "snippet keys must be stripped");
        assert!(removed.contains("# my precious comment"));
        assert!(removed.contains("disable_response_storage = true"));
    }

    /// 合并时标量=片段覆盖供应商值（与 Claude 侧 deepMerge 一致）；
    /// 剥离按值匹配：用户改过的值不删（与 strip 路径的
    /// toml_value_is_subset 语义一致）。
    #[test]
    fn update_toml_common_config_snippet_scalar_override_and_value_matched_removal() {
        let snippet = "[tui]\nnotifications = true\n";

        let merged =
            update_toml_common_config_snippet("[tui]\nnotifications = false\n", snippet, true)
                .unwrap();
        assert!(
            merged.contains("notifications = true"),
            "snippet scalar should override provider value, got: {merged}"
        );

        let removed =
            update_toml_common_config_snippet("[tui]\nnotifications = false\n", snippet, false)
                .unwrap();
        assert!(
            removed.contains("notifications = false"),
            "user-modified value must survive removal, got: {removed}"
        );
    }

    #[test]
    fn codex_common_merge_preserves_transport_and_nested_settings() {
        let config = r#"
model = "old"
[mcp_servers.node_repl]
command = "node"
[mcp_servers.node_repl.env]
CODEX_HOME = "/home/test/.codex"
[windows]
sandbox = "elevated"
[features]
multi_agent = true
"#;
        let snippet = r#"
model = "new"
[mcp_servers.node_repl]
cwd = "/tmp"
[mcp_servers]
"#;
        let merged = update_toml_common_config_snippet(config, snippet, true).unwrap();
        let doc: toml::Value = merged.parse().unwrap();
        assert_eq!(doc["model"].as_str(), Some("new"));
        assert_eq!(
            doc["mcp_servers"]["node_repl"]["command"].as_str(),
            Some("node")
        );
        assert_eq!(
            doc["mcp_servers"]["node_repl"]["cwd"].as_str(),
            Some("/tmp")
        );
        assert_eq!(
            doc["mcp_servers"]["node_repl"]["env"]["CODEX_HOME"].as_str(),
            Some("/home/test/.codex")
        );
        assert_eq!(doc["windows"]["sandbox"].as_str(), Some("elevated"));
        assert_eq!(doc["features"]["multi_agent"].as_bool(), Some(true));
    }

    #[test]
    fn claude_common_config_apply_and_remove_roundtrip_for_non_overlapping_fields() {
        let settings = json!({
            "env": {
                "ANTHROPIC_API_KEY": "sk-test"
            }
        });
        let snippet = r#"{
  "includeCoAuthoredBy": false,
  "env": {
    "CLAUDE_CODE_USE_BEDROCK": "1"
  }
}"#;

        let applied =
            apply_common_config_to_settings(&AppType::Claude, &settings, snippet).unwrap();
        assert_eq!(applied["includeCoAuthoredBy"], json!(false));
        assert_eq!(applied["env"]["CLAUDE_CODE_USE_BEDROCK"], json!("1"));

        let stripped =
            remove_common_config_from_settings(&AppType::Claude, &applied, snippet).unwrap();
        assert_eq!(stripped, settings);
    }

    #[test]
    fn codex_common_config_apply_and_remove_roundtrip_for_non_overlapping_fields() {
        let settings = json!({
            "auth": {
                "OPENAI_API_KEY": "sk-test"
            },
            "config": "model_provider = \"openai\"\n[general]\nmodel = \"gpt-5\"\n"
        });
        let snippet = "[shared]\nreasoning = \"medium\"\n";

        let applied = apply_common_config_to_settings(&AppType::Codex, &settings, snippet).unwrap();
        let applied_config = applied["config"].as_str().unwrap_or_default();
        assert!(applied_config.contains("[shared]"));
        assert!(applied_config.contains("reasoning = \"medium\""));

        let stripped =
            remove_common_config_from_settings(&AppType::Codex, &applied, snippet).unwrap();
        assert_eq!(stripped, settings);
    }

    #[test]
    fn explicit_common_config_flag_overrides_legacy_subset_detection() {
        let mut provider = Provider::with_id(
            "claude-test".to_string(),
            "Claude Test".to_string(),
            json!({
                "includeCoAuthoredBy": false
            }),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            common_config_enabled: Some(false),
            ..Default::default()
        });

        assert!(
            !provider_uses_common_config(
                &AppType::Claude,
                &provider,
                Some(r#"{ "includeCoAuthoredBy": false }"#),
            ),
            "explicit false should win over legacy subset detection"
        );
    }

    #[test]
    fn claude_common_config_array_subset_detection_and_strip_preserve_extra_items() {
        let settings = json!({
            "allowedTools": ["tool1", "tool2"]
        });
        let snippet = r#"{
  "allowedTools": ["tool1"]
}"#;

        assert!(
            settings_contain_common_config(&AppType::Claude, &settings, snippet),
            "array subset should be detected for legacy providers"
        );

        let stripped =
            remove_common_config_from_settings(&AppType::Claude, &settings, snippet).unwrap();
        assert_eq!(
            stripped,
            json!({
                "allowedTools": ["tool2"]
            })
        );
    }

    #[test]
    fn codex_common_config_array_subset_detection_and_strip_preserve_extra_items() {
        let settings = json!({
            "auth": {},
            "config": "allowed_tools = [\"tool1\", \"tool2\"]\n"
        });
        let snippet = "allowed_tools = [\"tool1\"]\n";

        assert!(
            settings_contain_common_config(&AppType::Codex, &settings, snippet),
            "TOML array subset should be detected for legacy providers"
        );

        let stripped =
            remove_common_config_from_settings(&AppType::Codex, &settings, snippet).unwrap();
        assert_eq!(stripped["auth"], json!({}));
        let stripped_config = stripped["config"].as_str().unwrap_or_default();
        let parsed = stripped_config
            .parse::<DocumentMut>()
            .expect("stripped codex config should remain valid TOML");
        let allowed_tools = parsed["allowed_tools"]
            .as_array()
            .expect("allowed_tools should remain an array");
        let values: Vec<&str> = allowed_tools
            .iter()
            .map(|value| value.as_str().expect("tool id should be string"))
            .collect();
        assert_eq!(values, vec!["tool2"]);
    }

    #[test]
    fn codex_switch_backfill_preserves_stored_model_catalog_when_live_lacks_it() {
        // Reproduces the data-loss bug: switching away from a Codex provider
        // backfills the outgoing provider from Live, but Live's config.toml had
        // already lost its `model_catalog_json` projection (proxy cycle /
        // Codex.app rewrite), so `read_live_settings` reconstructs no catalog.
        // The stored mapping must survive the backfill.
        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "sk-deepseek" },
                "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-pro\"\n",
                "modelCatalog": {
                    "models": [
                        { "model": "deepseek-v4-pro", "contextWindow": 1_000_000 }
                    ]
                }
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());

        // Live snapshot as captured during switch: no `modelCatalog` field.
        let live_settings = json!({
            "auth": { "OPENAI_API_KEY": "sk-deepseek" },
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-pro\"\n"
        });

        let result =
            restore_live_settings_for_provider_backfill(&AppType::Codex, &provider, live_settings);

        assert_eq!(
            result.get("modelCatalog"),
            provider.settings_config.get("modelCatalog"),
            "switch-away backfill must keep the DB-stored modelCatalog when Live has none"
        );
    }

    #[test]
    fn codex_switch_backfill_keeps_live_catalog_when_db_has_none() {
        // When the DB provider has no stored catalog, a catalog reconstructed
        // from Live (if any) should be left intact — the DB-preference overlay
        // must not wipe it.
        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "sk-deepseek" },
                "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-pro\"\n"
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());

        let live_settings = json!({
            "auth": { "OPENAI_API_KEY": "sk-deepseek" },
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-pro\"\n",
            "modelCatalog": { "models": [ { "model": "deepseek-v4-pro" } ] }
        });

        let result = restore_live_settings_for_provider_backfill(
            &AppType::Codex,
            &provider,
            live_settings.clone(),
        );

        assert_eq!(
            result.get("modelCatalog"),
            live_settings.get("modelCatalog"),
            "backfill must keep the Live-reconstructed catalog when the DB has none"
        );
    }

    #[test]
    fn codex_switch_backfill_strips_synced_mcp_servers() {
        // Live 里的 [mcp_servers] 是 MCP 同步的投影（SSOT 在 DB 表），
        // 回填进供应商存储配置会让已删除的服务器随快照复活。
        let provider = Provider::with_id(
            "prov".to_string(),
            "Prov".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "sk-test" },
                "config": "model = \"gpt-5.5\"\n"
            }),
            None,
        );

        let live_settings = json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "config": "model = \"gpt-5.5\"\n\n[mcp_servers.echo]\ntype = \"stdio\"\ncommand = \"echo\"\n"
        });

        let result =
            restore_live_settings_for_provider_backfill(&AppType::Codex, &provider, live_settings);

        let config_text = result
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config text");
        assert!(
            !config_text.contains("mcp_servers"),
            "backfill must strip synced [mcp_servers] from the stored provider config, got: {config_text}"
        );
        assert!(
            config_text.contains("model = \"gpt-5.5\""),
            "non-MCP content must survive the strip"
        );
    }

    #[test]
    fn grok_switch_backfill_strips_synced_mcp_servers() {
        let provider = Provider::with_id(
            "grok".to_string(),
            "Grok".to_string(),
            json!({
                "config": "[models]\ndefault = \"grok-4.5\"\n\n[model.\"grok-4.5\"]\nmodel = \"grok-4.5\"\nbase_url = \"https://example.com/v1\"\nname = \"Example\"\napi_key = \"secret\"\napi_backend = \"responses\"\ncontext_window = 500000\n"
            }),
            None,
        );
        let live_settings = json!({
            "config": "[models]\ndefault = \"grok-4.5\"\n\n[model.\"grok-4.5\"]\nmodel = \"grok-4.5\"\nbase_url = \"https://example.com/v1\"\nname = \"Example\"\napi_key = \"secret\"\napi_backend = \"responses\"\ncontext_window = 500000\n\n[mcp_servers.echo]\ncommand = \"echo\"\n"
        });

        let result = restore_live_settings_for_provider_backfill(
            &AppType::GrokBuild,
            &provider,
            live_settings,
        );
        let config_text = result
            .get("config")
            .and_then(Value::as_str)
            .expect("config text");

        assert!(!config_text.contains("mcp_servers"));
        assert!(config_text.contains("model = \"grok-4.5\""));
    }

    #[test]
    fn kimi_for_coding_provider_matches_cn_and_global_endpoints() {
        for url in [
            "https://api.kimi.com/coding",
            "https://api.kimi.com/coding/",
            "https://api.kimi.ai/coding",
            "https://api.kimi.ai/coding/",
            " https://API.KIMI.AI/coding/ ",
        ] {
            let provider = Provider::with_id(
                "kimi".into(),
                "Kimi".into(),
                json!({ "env": { "ANTHROPIC_BASE_URL": url } }),
                None,
            );
            assert!(
                is_kimi_for_coding_provider(&provider),
                "expected {url} to match Kimi for Coding"
            );
            let mut effective = json!({ "env": { "ANTHROPIC_BASE_URL": url } });
            apply_kimi_for_coding_context_defaults(&mut effective, &provider);
            assert_eq!(
                effective["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
                KIMI_FOR_CODING_CONTEXT_TOKENS
            );
            assert_eq!(
                effective["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"],
                KIMI_FOR_CODING_CONTEXT_TOKENS
            );
        }

        let other = Provider::with_id(
            "other".into(),
            "Other".into(),
            json!({ "env": { "ANTHROPIC_BASE_URL": "https://api.kimi.ai/v1" } }),
            None,
        );
        assert!(!is_kimi_for_coding_provider(&other));
    }

    #[test]
    #[serial_test::serial]
    fn claude_tombstone_coordinated_write_flush_and_cas_conflict_protection() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let temp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("CC_SWITCH_TEST_HOME", temp.path());
        let _ = crate::settings::reload_settings();
        claude_scheduled_sweeps().clear();

        let path = get_claude_settings_path();
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-old"
                }
            }),
        )
        .expect("seed live");

        // 1. Coordinated write cancels pending sweep so stale sweep never overwrites proxy/restore write.
        write_claude_provider_settings(&json!({ "env": {} })).expect("switch to empty");
        let pending = claude_scheduled_sweeps()
            .first()
            .expect("pending sweep")
            .1
            .generation;
        let stale_sweep = ClaudeTombstoneSweep {
            generation: pending,
            path: path.clone(),
            keys: vec!["ANTHROPIC_BASE_URL".into(), "ANTHROPIC_AUTH_TOKEN".into()],
        };
        write_claude_settings_coordinated(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                    "ANTHROPIC_AUTH_TOKEN": ""
                }
            }),
        )
        .expect("coordinated write");
        assert!(claude_scheduled_sweeps().is_empty());
        sweep_claude_tombstones(&stale_sweep).expect("stale sweep is a no-op");
        let live: Value = read_json_file(&path).expect("read after stale sweep");
        assert_eq!(live["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:15721");
        assert_eq!(
            live["env"]["ANTHROPIC_AUTH_TOKEN"], "",
            "stale sweep must not mutate file written by coordinated writer"
        );

        // 2. Concurrent external edit during sweep triggers CAS conflict and is preserved.
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example"
                }
            }),
        )
        .expect("reseed");
        write_claude_provider_settings(&json!({ "env": {} })).expect("switch for cas test");
        let sweep = claude_scheduled_sweeps().remove(0).1;
        sweep_claude_tombstones_inner(
            &sweep,
            Some(&|target: &Path| {
                write_json_file(
                    target,
                    &json!({
                        "env": {
                            "ANTHROPIC_BASE_URL": "https://external-edit.example"
                        },
                        "customExternalKey": true
                    }),
                )
                .expect("external edit");
            }),
        )
        .expect("cas conflict handled without clobbering");
        let after_conflict: Value = read_json_file(&path).expect("read after conflict");
        assert_eq!(
            after_conflict["env"]["ANTHROPIC_BASE_URL"],
            "https://external-edit.example"
        );
        assert_eq!(after_conflict["customExternalKey"], true);

        // 3. flush_claude_tombstones clears pending tombstones synchronously on exit.
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example"
                }
            }),
        )
        .expect("reseed for flush");
        write_claude_provider_settings(&json!({ "env": {} })).expect("switch for flush");
        flush_claude_tombstones();
        let after_flush: Value = read_json_file(&path).expect("read after flush");
        assert_eq!(after_flush["env"], json!({}));

        // 4. Failed write_claude_provider_settings must preserve earlier pending sweeps and generation.
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-old"
                }
            }),
        )
        .expect("reseed for write error");
        write_claude_provider_settings(&json!({ "env": {} })).expect("switch leaving tombstones");
        let gen_before_err = claude_live_write_generation();
        let sweeps_before_err = claude_scheduled_sweeps().len();
        assert_eq!(sweeps_before_err, 1);

        let err = write_claude_provider_settings_with_writer(&json!({ "env": {} }), |_, _| {
            Err(AppError::Message("simulated disk error".to_string()))
        });
        assert!(err.is_err());
        assert_eq!(claude_live_write_generation(), gen_before_err);
        assert_eq!(claude_scheduled_sweeps().len(), 1);

        // 5. Failed with_claude_settings_lock_and_invalidate preserves pending sweeps; success clears them.
        let lock_err: Result<(), AppError> =
            with_claude_settings_lock_and_invalidate(&path, || {
                Err(AppError::Message("simulated restore failure".to_string()))
            });
        assert!(lock_err.is_err());
        assert_eq!(claude_live_write_generation(), gen_before_err);
        assert_eq!(claude_scheduled_sweeps().len(), 1);

        // Pending sweep from step 4 is still valid and sweeps the unchanged file cleanly.
        flush_claude_tombstones();
        let after_err_flush: Value = read_json_file(&path).expect("read after err flush");
        assert_eq!(after_err_flush["env"], json!({}));

        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();
    }
}
