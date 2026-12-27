use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(any(windows, test))]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use crate::config::cas::{Changeset, FileSnapshot as CasSnapshot};
use crate::config::get_home_dir;
use crate::config::json_file_text;
#[cfg(test)]
use crate::config::{read_json_file, write_json_file};
use crate::database::Database;
use crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID;
use crate::error::AppError;
use crate::provider::{ClaudeDesktopMode, Provider};

pub const PROFILE_ID: &str = "00000000-0000-4000-8000-000000157210";
pub const PROFILE_NAME: &str = "Chimera++";

#[cfg(any(target_os = "macos", windows, test))]
const CONFIG_FILE: &str = "claude_desktop_config.json";
#[cfg(any(target_os = "macos", windows, test))]
const CONFIG_LIBRARY_DIR: &str = "configLibrary";
const GATEWAY_TOKEN_SETTING_KEY: &str = "claude_desktop_gateway_token";
const CLAUDE_DESKTOP_PROXY_PREFIX: &str = "/claude-desktop";
const DEFAULT_CREATED_AT: &str = "2024-01-01T00:00:00Z";
const MIMO_REDACTED_THINKING_PLACEHOLDER: &str = "[redacted thinking]";
const MIMO_TOOL_CALL_THINKING_PLACEHOLDER: &str = "tool call";

/// Claude Desktop 模型菜单识别的 route ID 前缀。
pub const CLAUDE_ROUTE_PREFIX: &str = "claude-";
/// 替代前缀（与前端 `ANTHROPIC_CLAUDE_ROUTE_PREFIX` 一致）。
pub const ANTHROPIC_CLAUDE_ROUTE_PREFIX: &str = "anthropic/claude-";
/// Claude Code env 中通过 `[1m]` 后缀声明 1M 上下文能力（写侧使用官方小写 `[1m]`，
/// 读侧通过 `eq_ignore_ascii_case` 兼容旧配置 `[1M]`；Adapted from farion1231/cc-switch 5909b050 (MIT)）。
/// Claude Desktop schema 不接受此后缀，import 边界翻译为 `supports1m` 字段。
pub const ONE_M_CONTEXT_MARKER: &str = "[1m]";

const CURRENT_OPUS_ROUTE_ID: &str = "claude-opus-4-8";
const LEGACY_OPUS_ROUTE_ID: &str = "claude-opus-4-7";
const MODERN_OPUS_ROUTE_ID: &str = "claude-opus-5";
/// 映射表 Haiku 档的键（前端 `CLAUDE_DESKTOP_ROLE_ROUTE_IDS.haiku`），目标不是旧 Haiku 时
/// 发布成 [`CURRENT_HAIKU_ROUTE_ID`]。
/// Adapted from farion1231/cc-switch 54115a8c (MIT).
const LEGACY_HAIKU_ROUTE_ID: &str = "claude-haiku-4-5";
const CURRENT_HAIKU_ROUTE_ID: &str = "claude-haiku-5-5";
const PROXY_SONNET_ROUTE_ID: &str = "claude-sonnet-5";
const PROXY_FABLE_ROUTE_ID: &str = "claude-fable-5";

/// 上游是比代际别名更新的小版本（Opus / Sonnet 5.5 / 5.6、Fable 5.1 / 5.2）时，
/// Claude Desktop 目录里对应的客户端 id。
/// 每项是（路由键, 家族前缀, 小版本号, 目录 id）。
/// Adapted from farion1231/cc-switch 058aa18c (MIT).
const POINT_RELEASE_CLIENT_IDS: &[(&str, &str, &str, &str)] = &[
    // Adapted from farion1231/cc-switch 2540a2e9 (MIT). Support both stored Opus keys.
    (MODERN_OPUS_ROUTE_ID, "opus-5", "6", "claude-opus-5-6"),
    (CURRENT_OPUS_ROUTE_ID, "opus-5", "6", "claude-opus-5-6"),
    (PROXY_SONNET_ROUTE_ID, "sonnet-5", "6", "claude-sonnet-5-6"),
    (MODERN_OPUS_ROUTE_ID, "opus-5", "5", "claude-opus-5-5"),
    (CURRENT_OPUS_ROUTE_ID, "opus-5", "5", "claude-opus-5-5"),
    (PROXY_SONNET_ROUTE_ID, "sonnet-5", "5", "claude-sonnet-5-5"),
    (PROXY_FABLE_ROUTE_ID, "fable-5", "2", "claude-fable-5-2"),
    (PROXY_FABLE_ROUTE_ID, "fable-5", "1", "claude-fable-5-1"),
];

pub(crate) fn point_release_client_id(family_alias: &str, upstream: &str) -> Option<&'static str> {
    let id = strip_one_m_suffix_for_route_lookup(upstream).to_ascii_lowercase();
    POINT_RELEASE_CLIENT_IDS
        .iter()
        .filter(|(alias, _, _, _)| *alias == family_alias)
        .find(|(_, stem, minor, _)| {
            ['.', '-'].iter().any(|sep| {
                let needle = format!("{stem}{sep}{minor}");
                id.find(&needle).is_some_and(|at| {
                    let rest = &id[at + needle.len()..];
                    !rest.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                })
            })
        })
        .map(|(_, _, _, client)| *client)
}

/// 上游是 Haiku 5 之前的 Claude Haiku（`claude-haiku-4-5-20251001`、`claude-3-5-haiku` 等）。
/// Adapted from farion1231/cc-switch 54115a8c (MIT).
fn is_pre_5_claude_haiku(upstream_model: &str) -> bool {
    let id = upstream_model.to_ascii_lowercase();
    ["haiku-4", "haiku-3", "-3-haiku", "-3-5-haiku", "-3.5-haiku"]
        .iter()
        .any(|old| id.contains(old))
}

/// 发布给 Claude Desktop 的目录 route_id：
/// - 上游是小版本（Opus/Sonnet 5.5/5.6、Fable 5.1/5.2）时发布对应小版本目录 id；
/// - Haiku 档键 `claude-haiku-4-5` 当目标不是旧 Haiku 时发布 `claude-haiku-5-5`；
/// - 若目标目录 id 已被用户显式配置（在 `reserved` 中）则保留原键避免撞名。
///
/// Adapted from farion1231/cc-switch 54115a8c, 058aa18c (MIT).
fn published_route_id(
    route_id: String,
    upstream_model: &str,
    reserved: &std::collections::HashSet<String>,
) -> String {
    point_release_client_id(&route_id, upstream_model)
        .or_else(|| {
            (route_id == LEGACY_HAIKU_ROUTE_ID
                && reserved.contains(LEGACY_HAIKU_ROUTE_ID)
                && !is_pre_5_claude_haiku(upstream_model))
            .then_some(CURRENT_HAIKU_ROUTE_ID)
        })
        .filter(|catalog_id| !reserved.contains(*catalog_id))
        .map_or(route_id, str::to_string)
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeDesktopDefaultRoute {
    pub route_id: &'static str,
    pub env_key: &'static str,
    #[serde(rename = "supports1m")]
    pub supports_1m: bool,
}

pub const DEFAULT_PROXY_ROUTES: &[ClaudeDesktopDefaultRoute] = &[
    ClaudeDesktopDefaultRoute {
        route_id: "claude-sonnet-5",
        env_key: "ANTHROPIC_DEFAULT_SONNET_MODEL",
        supports_1m: true,
    },
    ClaudeDesktopDefaultRoute {
        route_id: CURRENT_OPUS_ROUTE_ID,
        env_key: "ANTHROPIC_DEFAULT_OPUS_MODEL",
        supports_1m: true,
    },
    ClaudeDesktopDefaultRoute {
        route_id: LEGACY_HAIKU_ROUTE_ID,
        env_key: "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        supports_1m: true,
    },
    // fable 置于末尾：next_catalog_safe_route_id 给非安全品牌 route 借用合法
    // 角色名时仍按 sonnet→opus→haiku 顺序分配（向后兼容既有 catalog），不会把
    // 无关品牌模型借用成 fable 顶配档名。UI 行序由前端 ROLE_ORDER 独立控制为
    // Sonnet/Opus/Fable/Haiku（所有 proxy 路径都经 normalizeProxyRows 重排），
    // 与此处物理顺序无关。
    ClaudeDesktopDefaultRoute {
        route_id: "claude-fable-5",
        env_key: "ANTHROPIC_DEFAULT_FABLE_MODEL",
        supports_1m: true,
    },
];

#[derive(Debug, Clone)]
struct ClaudeDesktopPaths {
    normal_config_path: PathBuf,
    threep_config_path: PathBuf,
    config_library_path: PathBuf,
    profile_path: PathBuf,
    meta_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectGatewayCredentials {
    pub base_url: String,
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSnapshot {
    path: PathBuf,
    content: Option<Vec<u8>>,
}

/// Opaque snapshot of every Claude Desktop file mutated by provider switching.
///
/// Keeping path resolution in this module ensures rollback covers the normal
/// deployment config, the 3P deployment config, the generated gateway profile,
/// and its metadata as one unit on both Windows and macOS.
#[derive(Debug, Clone)]
pub(crate) struct ClaudeDesktopLiveSnapshot {
    files: Vec<FileSnapshot>,
    rollback: Arc<Mutex<Vec<CommittedFile>>>,
}

#[derive(Debug, Clone)]
struct CommittedFile {
    before: FileSnapshot,
    written: Option<Vec<u8>>,
}

// The public snapshot API cannot accept a commit receipt. Weak observers bind
// it to the first matching successful transaction without retaining secrets.
// ponytail: one switch per snapshot, as required by LiveSnapshot callers; pass
// receipts explicitly if callers ever need multi-switch transactions.
static LIVE_SNAPSHOTS: Mutex<Vec<Weak<Mutex<Vec<CommittedFile>>>>> = Mutex::new(Vec::new());

impl PartialEq for ClaudeDesktopLiveSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.files == other.files
    }
}
impl Eq for ClaudeDesktopLiveSnapshot {}

impl ClaudeDesktopLiveSnapshot {
    pub(crate) fn has_live_data(&self) -> bool {
        self.files.iter().any(|snapshot| snapshot.content.is_some())
    }

    pub(crate) fn restore(&self) -> Result<(), AppError> {
        let mut observers = LIVE_SNAPSHOTS
            .lock()
            .map_err(|_| AppError::Message("Desktop snapshot lock poisoned".into()))?;
        let observer = Arc::downgrade(&self.rollback);
        observers.retain(|entry| !Weak::ptr_eq(entry, &observer));
        let receipt = self
            .rollback
            .lock()
            .map_err(|_| AppError::Message("Desktop snapshot lock poisoned".into()))?;
        restore_snapshots(&receipt)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeDesktopStatus {
    /// Best-effort executable discovery, independent of configuration presence.
    pub installation_path: Option<String>,
    pub supported: bool,
    pub configured: bool,
    pub applied_id: Option<String>,
    pub profile_path: Option<String>,
    pub config_library_path: Option<String>,
    pub mode: Option<ClaudeDesktopMode>,
    pub proxy_running: bool,
    pub stale_raw_models: bool,
    pub missing_route_mappings: bool,
    pub gateway_token_configured: bool,
    pub deployment_mode: &'static str,
    pub profile_issue: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelRoute {
    pub route_id: String,
    pub upstream_model: String,
    pub label_override: Option<String>,
    pub supports_1m: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InferenceModelSpec {
    name: String,
    label_override: Option<String>,
    supports_1m: bool,
}

pub fn apply_provider(db: &Database, provider: &Provider) -> Result<(), AppError> {
    let paths = current_platform_paths()?;
    validate_provider(provider)?;
    prepare_local_history(&paths, !is_official_provider(provider), None)?;
    apply_provider_to_paths(db, provider, &paths)
}

/// Resolve the same data roots used by the native client and account snapshots.
pub(crate) fn local_history_roots() -> Result<(PathBuf, PathBuf), AppError> {
    let paths = current_platform_paths()?;
    Ok((
        paths.normal_config_path.parent().unwrap().to_path_buf(),
        paths.threep_config_path.parent().unwrap().to_path_buf(),
    ))
}

pub(crate) fn preserve_local_history(
    seed_api: bool,
    incoming_login: Option<&Path>,
) -> Result<(), AppError> {
    prepare_local_history(&current_platform_paths()?, seed_api, incoming_login)
}

fn prepare_local_history(
    paths: &ClaudeDesktopPaths,
    seed_api: bool,
    incoming_login: Option<&Path>,
) -> Result<(), AppError> {
    crate::claude_desktop_history::prepare_switch(
        paths.normal_config_path.parent().unwrap(),
        paths.threep_config_path.parent().unwrap(),
        seed_api,
        incoming_login,
        &get_home_dir().join(".claude").join("projects"),
    )
}

pub(crate) fn capture_live_snapshot() -> Result<Option<ClaudeDesktopLiveSnapshot>, AppError> {
    if !is_supported_platform() {
        return Ok(None);
    }

    let paths = current_platform_paths()?;
    Ok(Some(capture_snapshot_at_paths(&paths)?))
}

/// The files a Claude Desktop switch may write, for per-tool live backups
/// (M2.1 ②). Empty where Claude Desktop 3P is not supported.
pub(crate) fn live_file_paths() -> Result<Vec<PathBuf>, AppError> {
    if !is_supported_platform() {
        return Ok(Vec::new());
    }
    let paths = current_platform_paths()?;
    Ok(vec![
        paths.normal_config_path,
        paths.threep_config_path,
        paths.profile_path,
        paths.meta_path,
    ])
}

// Only inspect program files; never infer installation from user configuration.
#[cfg(any(windows, target_os = "macos", test))]
fn first_program_file(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|path| path.is_file())
}

fn detect_standard_installation() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            candidates.push(local.join("Programs/Claude/Claude.exe"));
            candidates.push(local.join("AnthropicClaude/Claude.exe"));
            candidates.push(local.join("Microsoft/WindowsApps/Claude.exe"));
            if let Ok(entries) = fs::read_dir(local.join("AnthropicClaude")) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with("app-") {
                        candidates.push(entry.path().join("Claude.exe"));
                    }
                }
            }
        }
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key) {
                candidates.push(PathBuf::from(root).join("Claude/Claude.exe"));
            }
        }
        first_program_file(candidates)
            .or_else(detect_msix_installation)
            .or_else(detect_msix_execution_alias)
    }
    #[cfg(target_os = "macos")]
    {
        first_program_file([
            PathBuf::from("/Applications/Claude.app/Contents/MacOS/Claude"),
            get_home_dir().join("Applications/Claude.app/Contents/MacOS/Claude"),
        ])
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Package family suffix of Anthropic's signed Claude MSIX (Microsoft Store and
/// the MSIX installer): `Claude_<version>_<arch>__pzs8sxrjxfjjc`. Only this
/// publisher is accepted, so a look-alike package cannot pass as Claude.
#[cfg(any(windows, test))]
const CLAUDE_MSIX_PUBLISHER_SUFFIX: &str = "__pzs8sxrjxfjjc";

/// The newest registered Claude MSIX package whose `app\Claude.exe` exists.
/// `packages` are (package full name, package root folder) pairs.
#[cfg(any(windows, test))]
fn pick_msix_claude_executable(
    packages: &[(String, PathBuf)],
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let version = |name: &str| -> Vec<u64> {
        name.split('_')
            .nth(1)
            .unwrap_or_default()
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    packages
        .iter()
        .filter(|(name, _)| {
            name.starts_with("Claude_") && name.ends_with(CLAUDE_MSIX_PUBLISHER_SUFFIX)
        })
        .map(|(name, root)| (version(name), root.join("app").join("Claude.exe")))
        .filter(|(_, exe)| exists(exe))
        .max_by_key(|(version, _)| version.clone())
        .map(|(_, exe)| exe)
}

/// Store / MSIX installs live under the protected `WindowsApps` folder, which
/// the file-system candidates cannot list; the per-user package repository in
/// the registry names their install root.
#[cfg(windows)]
fn detect_msix_installation() -> Option<PathBuf> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    const PACKAGES: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
    let packages_key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PACKAGES)
        .ok()?;
    let packages: Vec<(String, PathBuf)> = packages_key
        .enum_keys()
        .flatten()
        .filter(|name| name.starts_with("Claude_"))
        .filter_map(|name| {
            let root: String = packages_key
                .open_subkey(&name)
                .ok()?
                .get_value("PackageRootFolder")
                .ok()?;
            Some((name, PathBuf::from(root)))
        })
        .collect();
    pick_msix_claude_executable(&packages, Path::is_file)
}

/// Fallback when the package repository cannot be read: the MSIX registers an
/// app execution alias. It is a reparse point that ordinary metadata calls
/// cannot follow, so only its presence is checked.
#[cfg(windows)]
fn detect_msix_execution_alias() -> Option<PathBuf> {
    let alias = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
        .join("Microsoft/WindowsApps/claude-desktop.exe");
    fs::symlink_metadata(&alias).ok().map(|_| alias)
}

/// Read deployment state independently of the provider list. A fresh Desktop
/// install has no deploymentMode; that is the default first-party login, not a
/// disabled account. Contradictory files must never look like an active route.
fn deployment_mode(paths: &ClaudeDesktopPaths) -> Result<&'static str, AppError> {
    let normal = read_json_or_empty(&paths.normal_config_path)?;
    let third = read_json_or_empty(&paths.threep_config_path)?;
    let modes = [normal.get("deploymentMode"), third.get("deploymentMode")];
    let mut selected = None;
    for mode in modes.into_iter().flatten() {
        let Some(value @ ("1p" | "3p")) = mode.as_str() else {
            return Ok("unknown");
        };
        if selected.is_some_and(|previous| previous != value) {
            return Ok("unknown");
        }
        selected = Some(value);
    }
    Ok(match selected {
        Some("3p") if normal.get("deploymentMode").is_none() => "unknown",
        Some("3p") => "thirdParty",
        _ => "official",
    })
}

fn profile_issue(
    db: &Database,
    provider: Option<&Provider>,
    deployment: &str,
    meta: &Value,
    profile: &Value,
    stored_token: Option<&str>,
) -> Option<&'static str> {
    let applied_id = meta.get("appliedId").and_then(Value::as_str);
    if deployment == "unknown" {
        return Some("deployment");
    }
    let Some(provider) = provider else {
        return (deployment == "thirdParty"
            && applied_id == Some(PROFILE_ID)
            && profile.get("inferenceProvider").and_then(Value::as_str) != Some("gateway"))
        .then_some("missing");
    };
    if is_official_provider(provider) {
        return (deployment != "official").then_some("deployment");
    }
    if deployment != "thirdParty" {
        return Some("deployment");
    }
    if applied_id != Some(PROFILE_ID) {
        return Some("inactive");
    }
    if profile.get("inferenceProvider").and_then(Value::as_str) != Some("gateway") {
        return Some("missing");
    }
    if validate_provider(provider).is_err() {
        return Some("invalid");
    }
    // Diagnostics must not provision a token or repair files just by opening
    // the panel. Only explicit application may create a gateway credential.
    let stored_token = stored_token.map(str::trim).filter(|t| !t.is_empty());
    if provider_mode(provider) == ClaudeDesktopMode::Proxy && stored_token.is_none() {
        return Some("auth");
    }
    let Ok(expected) = gateway_profile(db, provider, || {
        stored_token
            .map(str::to_owned)
            .ok_or_else(|| AppError::Config("missing local token".into()))
    }) else {
        return Some("invalid");
    };
    if expected.get("inferenceGatewayBaseUrl") != profile.get("inferenceGatewayBaseUrl") {
        return Some("endpoint");
    }
    if expected.get("inferenceGatewayAuthScheme") != profile.get("inferenceGatewayAuthScheme")
        || !gateway_key_matches(meta, profile, &expected)
    {
        return Some("auth");
    }
    (expected.get("inferenceModels") != profile.get("inferenceModels")).then_some("models")
}

/// Desktop can replace a key with an OS-protected value after reading it.
/// Only recognize our previous write; the marker is NOT a credential. Never
/// open the sealed value, return it over IPC, or alter HTTP authentication.
fn gateway_key_matches(meta: &Value, profile: &Value, expected: &Value) -> bool {
    const KEY: &str = "inferenceGatewayApiKey";
    let Some(actual) = profile.get(KEY).and_then(Value::as_str) else {
        return false;
    };
    let Some(opaque) = actual.strip_prefix("__sealed__:") else {
        return expected.get(KEY).and_then(Value::as_str) == Some(actual);
    };
    let Some(written_hash) = meta.get(PROFILE_HASH_KEY).and_then(Value::as_str) else {
        return false;
    };
    if opaque.trim().is_empty() {
        return false;
    }
    // Recreate the original serialized document in memory, including legacy
    // catalog IDs and policy fields. Keep reporting model drift separately.
    let mut original = profile.clone();
    original[KEY] = expected[KEY].clone();
    let matches_write = |doc: &Value| {
        json_file_text(doc).is_ok_and(|text| profile_hash(text.as_bytes()) == written_hash)
    };
    matches_write(&original) || matches_write(expected)
}

pub fn get_status(db: &Database, proxy_running: bool) -> Result<ClaudeDesktopStatus, AppError> {
    if !is_supported_platform() {
        return Ok(ClaudeDesktopStatus {
            installation_path: None,
            supported: false,
            configured: false,
            applied_id: None,
            profile_path: None,
            config_library_path: None,
            mode: None,
            proxy_running,
            stale_raw_models: false,
            missing_route_mappings: false,
            gateway_token_configured: false,
            deployment_mode: "unknown",
            profile_issue: None,
        });
    }

    let paths = current_platform_paths()?;
    let deployment = deployment_mode(&paths);
    let meta = read_json_or_empty(&paths.meta_path);
    let profile = read_json_or_empty(&paths.profile_path);
    let unreadable = deployment.is_err() || meta.is_err() || profile.is_err();
    let deployment_mode = deployment.unwrap_or("unknown");
    let meta = meta.unwrap_or_default();
    let profile = profile.unwrap_or_default();
    let applied_id = meta
        .get("appliedId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // A leftover profile is not proof of an active third-party deployment.
    // Keep even the URLs on this side of IPC: they can carry credentials.
    let owned_profile =
        deployment_mode == "thirdParty" && applied_id.as_deref() == Some(PROFILE_ID);
    let stale_raw_models = profile
        .get("inferenceModels")
        .and_then(Value::as_array)
        .map(|models| {
            models.iter().any(|item| {
                item.as_str()
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .is_some_and(|model| !is_claude_safe_model_id(model))
            })
        })
        .unwrap_or(false);
    let stored_token = db.get_setting(GATEWAY_TOKEN_SETTING_KEY)?;
    let token = stored_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let gateway_token_configured = token.is_some();
    // Unlike the switch path, a status query must not repair stale settings.
    let app = crate::app_config::AppType::ClaudeDesktop;
    let current_id = match crate::settings::get_current_provider(&app) {
        Some(id) if db.provider_exists(app.as_str(), &id)? => Some(id),
        _ => db.get_current_provider(app.as_str())?,
    };
    let current_provider = current_id
        .map(|id| db.get_provider_by_id(&id, app.as_str()))
        .transpose()?
        .flatten();
    let mode = current_provider
        .as_ref()
        .filter(|p| !is_official_provider(p))
        .map(provider_mode);
    let profile_issue = if unreadable {
        Some("unreadable")
    } else {
        profile_issue(
            db,
            current_provider.as_ref(),
            deployment_mode,
            &meta,
            &profile,
            token,
        )
    };
    let configured = owned_profile
        && profile.get("inferenceProvider").and_then(Value::as_str) == Some("gateway")
        && profile_issue.is_none();
    let missing_route_mappings = current_provider.as_ref().is_some_and(|provider| {
        matches!(provider_mode(provider), ClaudeDesktopMode::Proxy)
            && proxy_model_routes(provider).is_err()
    });

    Ok(ClaudeDesktopStatus {
        installation_path: detect_standard_installation().map(|path| path.display().to_string()),
        supported: true,
        configured,
        applied_id,
        profile_path: Some(paths.profile_path.display().to_string()),
        config_library_path: Some(paths.config_library_path.display().to_string()),
        mode,
        proxy_running,
        stale_raw_models: owned_profile && stale_raw_models,
        missing_route_mappings,
        gateway_token_configured,
        deployment_mode,
        profile_issue,
    })
}

/// Recognize the generated gateway shape without treating arbitrary
/// user-configured loopback endpoints as temporary profiles.
pub(crate) fn is_managed_gateway_profile(profile: &Value) -> bool {
    let generated_key = profile
        .get("inferenceGatewayApiKey")
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix("ccs-"))
        .is_some_and(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()));
    generated_key
        && profile.get("inferenceProvider").and_then(Value::as_str) == Some("gateway")
        && profile
            .get("inferenceGatewayBaseUrl")
            .and_then(Value::as_str)
            .and_then(|v| url::Url::parse(v).ok())
            .is_some_and(|url| {
                url.path().trim_end_matches('/') == CLAUDE_DESKTOP_PROXY_PREFIX
                    && match url.host() {
                        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
                        _ => false,
                    }
            })
}

/// An explicitly selected local 3P profile, not an inferred database default.
/// The owner of an existing shared listener may disappear while Desktop still
/// needs it. Do not depend on that owner's takeover flags.
pub(crate) fn active_local_gateway(db: &Database) -> bool {
    let app = crate::app_config::AppType::ClaudeDesktop;
    let Some(id) = crate::settings::get_current_provider(&app) else {
        return false;
    };
    let Ok(Some(provider)) = db.get_provider_by_id(&id, app.as_str()) else {
        return false;
    };
    if is_official_provider(&provider) || provider_mode(&provider) != ClaudeDesktopMode::Proxy {
        return false;
    }
    let Ok(paths) = current_platform_paths() else {
        return false;
    };
    let (Ok("thirdParty"), Ok(meta), Ok(profile), Ok(Some(token))) = (
        deployment_mode(&paths),
        read_json_or_empty(&paths.meta_path),
        read_json_or_empty(&paths.profile_path),
        db.get_setting(GATEWAY_TOKEN_SETTING_KEY),
    ) else {
        return false;
    };
    let token = token.trim();
    !token.is_empty()
        && matches!(
            profile_issue(
                db,
                Some(&provider),
                "thirdParty",
                &meta,
                &profile,
                Some(token)
            ),
            None | Some("models")
        )
}

pub fn get_config_library_path() -> Result<PathBuf, AppError> {
    Ok(current_platform_paths()?.config_library_path)
}

pub fn default_proxy_routes() -> Vec<ClaudeDesktopDefaultRoute> {
    DEFAULT_PROXY_ROUTES.to_vec()
}

pub fn is_compatible_direct_provider(provider: &Provider) -> bool {
    validate_direct_provider(provider).is_ok()
}

pub fn is_official_provider(provider: &Provider) -> bool {
    provider.id == CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID
}

pub fn provider_mode(provider: &Provider) -> ClaudeDesktopMode {
    if is_official_provider(provider) {
        return ClaudeDesktopMode::Direct;
    }
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.claude_desktop_mode.clone())
        .unwrap_or(ClaudeDesktopMode::Direct)
}

pub fn is_claude_safe_model_id(model: &str) -> bool {
    let normalized = model.trim().to_ascii_lowercase();
    if normalized.contains(ONE_M_CONTEXT_MARKER) {
        return false;
    }

    let Some(route_tail) = normalized
        .strip_prefix(ANTHROPIC_CLAUDE_ROUTE_PREFIX)
        .or_else(|| normalized.strip_prefix(CLAUDE_ROUTE_PREFIX))
    else {
        return false;
    };

    // 角色前缀后必须还有实际模型标识，拒绝 claude-sonnet- 这类退化值
    // （否则会写入 profile 并触发 Claude Desktop fail-all 拒收整组）。
    // Claude Desktop 1.12603.1+ 的 fail-all validator 角色白名单已纳入 fable
    // （app.asar 内 ["sonnet","opus","haiku","fable","mythos"]），故 claude-fable-*
    // 可安全写入 profile。mythos 官方未公开发布，暂不暴露给用户。
    ["sonnet-", "opus-", "haiku-", "fable-"]
        .iter()
        .any(|prefix| {
            route_tail
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

fn inference_model_json(spec: &InferenceModelSpec) -> Value {
    if spec.supports_1m || spec.label_override.is_some() {
        let mut item = json!({ "name": spec.name });
        if let Some(label_override) = spec.label_override.as_deref() {
            item["labelOverride"] = json!(label_override);
        }
        if spec.supports_1m {
            item["supports1m"] = json!(true);
            // Adapted from farion1231/cc-switch d4f2d4e4
            // Desktop 1.21459.0+ 读到 prefer1m 时只列一行(选中即带 [1m]),
            // 否则同一模型会出现原名和 "1M context window" 两行。
            item["prefer1m"] = json!(true);
        }
        item
    } else {
        Value::String(spec.name.clone())
    }
}

pub fn get_or_create_gateway_token(db: &Database) -> Result<String, AppError> {
    if let Some(token) = db.get_setting(GATEWAY_TOKEN_SETTING_KEY)? {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    let token = format!("ccs-{}", uuid::Uuid::new_v4().simple());
    db.set_setting(GATEWAY_TOKEN_SETTING_KEY, &token)?;
    Ok(token)
}

/// Desktop appends /v1/messages (and /v1/models) itself. Accept the
/// common pasted Anthropic endpoints without modifying the stored upstream
/// address, a custom path prefix, or the URL used by the local forwarder.
fn direct_gateway_root(input: &str) -> Result<String, AppError> {
    let invalid = || {
        AppError::localized(
        "claude_desktop.provider.base_url_invalid",
        "Claude Desktop 直连需要 HTTP(S) 基础地址，不能含账号、密码、查询参数或片段。自定义完整端点请使用模型映射。",
        "Claude Desktop needs an HTTP(S) gateway base URL without user info, query or fragment. Use model mapping for custom endpoints.",
    )
    };
    let (_, rest) = input.split_once("://").ok_or_else(invalid)?;
    if rest.starts_with('/') || input.contains('\\') || input.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    let url = url::Url::parse(input).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let path = url.path().trim_end_matches('/');
    let prefix = path
        .strip_suffix("/v1/messages")
        .or_else(|| path.strip_suffix("/v1"))
        .unwrap_or(path)
        .trim_end_matches('/');
    Ok(format!("{}{prefix}", &url[..url::Position::BeforePath]))
}

pub fn direct_gateway_credentials(
    provider: &Provider,
) -> Result<DirectGatewayCredentials, AppError> {
    let env = provider
        .settings_config
        .get("env")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.env_missing",
                "Claude Desktop 直连供应商缺少 env 配置",
                "Claude Desktop direct provider is missing env configuration",
            )
        })?;

    let base_url = env
        .get("ANTHROPIC_BASE_URL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.base_url_missing",
                "Claude Desktop 直连供应商缺少 ANTHROPIC_BASE_URL",
                "Claude Desktop direct provider is missing ANTHROPIC_BASE_URL",
            )
        })?;
    let base_url = direct_gateway_root(base_url)?;

    let api_key = env
        .get("ANTHROPIC_AUTH_TOKEN")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.auth_token_missing",
                "Claude Desktop 直连供应商缺少 ANTHROPIC_AUTH_TOKEN（Bearer Token）",
                "Claude Desktop direct provider is missing ANTHROPIC_AUTH_TOKEN (Bearer Token)",
            )
        })?
        .to_string();

    Ok(DirectGatewayCredentials { base_url, api_key })
}

pub fn validate_direct_provider(provider: &Provider) -> Result<(), AppError> {
    if is_official_provider(provider) {
        return Ok(());
    }

    if !provider.settings_config.is_object() {
        return Err(AppError::localized(
            "claude_desktop.provider.settings_not_object",
            "Claude Desktop 直连供应商配置必须是 JSON 对象",
            "Claude Desktop direct provider configuration must be a JSON object",
        ));
    }

    if let Some(meta) = provider.meta.as_ref() {
        if let Some(api_format) = meta.api_format.as_deref() {
            if !api_format.trim().is_empty() && api_format != "anthropic" {
                return Err(AppError::localized(
                    "claude_desktop.provider.api_format_unsupported",
                    "Claude Desktop 直连只支持原生 Anthropic Messages API，其他协议请开启模型映射",
                    "Direct mode requires Anthropic Messages. Enable model mapping for other protocols.",
                ));
            }
        }

        if matches!(
            meta.claude_desktop_mode.as_ref(),
            Some(ClaudeDesktopMode::Proxy)
        ) {
            return Err(AppError::localized(
                "claude_desktop.provider.mode_unsupported",
                "该供应商是 Claude Desktop 本地路由模式，不能按直连模式写入",
                "This Claude Desktop provider uses proxy mode and cannot be written as direct mode",
            ));
        }

        if matches!(
            meta.provider_type.as_deref(),
            Some("github_copilot") | Some("codex_oauth") | Some("xai_oauth")
        ) {
            return Err(AppError::localized(
                "claude_desktop.provider.type_unsupported",
                "Claude Desktop 直连模式不支持需要本地代理转换的供应商",
                "Claude Desktop direct mode does not support providers that require local proxy conversion",
            ));
        }

        if meta.is_full_url == Some(true) {
            return Err(AppError::localized(
                "claude_desktop.provider.full_url_unsupported",
                "Claude Desktop 直连模式不支持完整 URL 端点配置",
                "Claude Desktop direct mode does not support full URL endpoint configuration",
            ));
        }
    }

    direct_inference_model_specs(provider)?;
    direct_gateway_credentials(provider)?;
    Ok(())
}

pub fn validate_proxy_provider(provider: &Provider) -> Result<(), AppError> {
    if is_official_provider(provider) {
        return Ok(());
    }

    if !provider.settings_config.is_object() {
        return Err(AppError::localized(
            "claude_desktop.provider.settings_not_object",
            "Claude Desktop 本地路由供应商配置必须是 JSON 对象",
            "Claude Desktop proxy provider configuration must be a JSON object",
        ));
    }

    if let Some(meta) = provider.meta.as_ref() {
        if let Some(api_format) = meta.api_format.as_deref() {
            if !matches!(
                api_format,
                "" | "anthropic" | "openai_chat" | "openai_responses" | "gemini_native"
            ) {
                return Err(AppError::localized(
                    "claude_desktop.provider.api_format_unsupported",
                    format!("Claude Desktop 本地路由模式不支持 API 格式: {api_format}"),
                    format!("Claude Desktop proxy mode does not support API format: {api_format}"),
                ));
            }
        }
    }

    proxy_model_routes(provider)?;

    if !has_proxy_base_url_and_key(provider) {
        return Err(AppError::localized(
            "claude_desktop.provider.credentials_missing",
            "Claude Desktop 本地路由供应商缺少 Base URL 或 API Key",
            "Claude Desktop proxy provider is missing Base URL or API key",
        ));
    }

    Ok(())
}

fn has_proxy_base_url_and_key(provider: &Provider) -> bool {
    let env = provider.settings_config.get("env");
    let has_base_url = env
        .and_then(|value| value.get("ANTHROPIC_BASE_URL"))
        .or_else(|| provider.settings_config.get("base_url"))
        .or_else(|| provider.settings_config.get("baseURL"))
        .or_else(|| provider.settings_config.get("apiEndpoint"))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());

    if is_managed_oauth_proxy_provider(provider) {
        return has_base_url;
    }

    // Match the forwarder's precedence: a blank Bearer placeholder must
    // not hide a populated x-api-key or a provider-specific key.
    let has_key = [
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
    ]
    .into_iter()
    .filter_map(|key| env?.get(key))
    .chain(
        provider
            .settings_config
            .get("apiKey")
            .or_else(|| provider.settings_config.get("api_key")),
    )
    .any(|value| value.as_str().is_some_and(|s| !s.trim().is_empty()));

    has_base_url && has_key
}

fn is_managed_oauth_proxy_provider(provider: &Provider) -> bool {
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        .is_some_and(|provider_type| {
            matches!(
                provider_type,
                "github_copilot" | "codex_oauth" | "xai_oauth"
            )
        })
}

pub fn validate_provider(provider: &Provider) -> Result<(), AppError> {
    if is_official_provider(provider) {
        return Ok(());
    }

    match provider_mode(provider) {
        ClaudeDesktopMode::Direct => validate_direct_provider(provider),
        ClaudeDesktopMode::Proxy => validate_proxy_provider(provider),
    }
}

fn direct_inference_model_specs(provider: &Provider) -> Result<Vec<InferenceModelSpec>, AppError> {
    let Some(routes) = provider
        .meta
        .as_ref()
        .map(|meta| &meta.claude_desktop_model_routes)
    else {
        return Ok(Vec::new());
    };

    let mut result = Vec::new();
    for (route_id, route) in routes {
        let supports_1m = route.supports_1m.unwrap_or(false);
        let route_id = route_id.trim();
        if route_id.is_empty() {
            continue;
        }
        if !is_claude_safe_model_id(route_id) {
            return Err(AppError::localized(
                "claude_desktop.provider.route_invalid",
                format!(
                    "Claude Desktop 直连模型必须使用 claude-* 或 anthropic/claude-* 名称: {route_id}"
                ),
                format!(
                    "Claude Desktop direct model must use a claude-* or anthropic/claude-* name: {route_id}"
                ),
            ));
        }
        let upstream_model = route.model.trim();
        if !upstream_model.is_empty() && upstream_model != route_id {
            return Err(AppError::localized(
                "claude_desktop.provider.direct_mapping_unsupported",
                format!(
                    "Claude Desktop 直连模式不能映射模型: {route_id} -> {upstream_model}；非 Claude 官方模型请使用本地路由模式"
                ),
                format!(
                    "Claude Desktop direct mode cannot map models: {route_id} -> {upstream_model}; use proxy mode for non-Claude official models"
                ),
            ));
        }
        result.push(InferenceModelSpec {
            name: route_id.to_string(),
            label_override: route
                .label_override
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            supports_1m,
        });
    }

    // Claude Desktop treats the first inferenceModels entry as the default
    // model, so order by tier (sonnet → opus → fable → haiku) first and by name
    // within a tier. Sort supports_1m=true first within each name so the
    // subsequent dedup_by (which keeps the first occurrence) preserves the
    // 1M-capable variant.
    // Adapted from farion1231/cc-switch 983113a1
    result.sort_by(|a, b| {
        claude_role_rank(&a.name)
            .cmp(&claude_role_rank(&b.name))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| b.supports_1m.cmp(&a.supports_1m))
    });
    result.dedup_by(|a, b| a.name == b.name);
    Ok(result)
}

pub fn proxy_model_routes(provider: &Provider) -> Result<Vec<ResolvedModelRoute>, AppError> {
    let routes = provider
        .meta
        .as_ref()
        .map(|meta| &meta.claude_desktop_model_routes)
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.routes_missing",
                "Claude Desktop 本地路由模式缺少模型路由映射",
                "Claude Desktop proxy mode is missing model route mappings",
            )
        })?;

    let reserved_route_ids = routes
        .keys()
        .map(|route_id| route_id.trim())
        .filter(|route_id| is_claude_safe_model_id(route_id))
        .map(str::to_string)
        .collect::<std::collections::HashSet<_>>();
    let mut result = Vec::new();
    let mut entries = routes.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(left, _)| *left);
    for (route_id, route) in entries {
        let supports_1m = route.supports_1m.unwrap_or(false);
        let route_id = route_id.trim();
        let upstream_model = route.model.trim();
        if route_id.is_empty() || upstream_model.is_empty() {
            continue;
        }
        let repaired_route_id = if is_claude_safe_model_id(route_id) {
            route_id.to_string()
        } else {
            next_catalog_safe_route_id(&result, &reserved_route_ids)
        };
        let published_id =
            published_route_id(repaired_route_id, upstream_model, &reserved_route_ids);
        result.push(ResolvedModelRoute {
            route_id: published_id,
            upstream_model: upstream_model.to_string(),
            label_override: route
                .label_override
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    (!is_claude_safe_model_id(route_id)).then(|| upstream_model.to_string())
                }),
            supports_1m,
        });
    }

    // Tier order first (see direct_inference_model_specs): the first route
    // becomes Claude Desktop's default model and the first /v1/models entry.
    // Repair above still walks route ids alphabetically so repaired ids stay
    // stable across versions.
    result.sort_by(|a, b| {
        claude_role_rank(&a.route_id)
            .cmp(&claude_role_rank(&b.route_id))
            .then_with(|| a.route_id.cmp(&b.route_id))
    });
    result.dedup_by(|a, b| a.route_id == b.route_id);

    if result.is_empty() {
        return Err(AppError::localized(
            "claude_desktop.provider.routes_missing",
            "Claude Desktop 本地路由模式至少需要一个模型路由映射",
            "Claude Desktop proxy mode requires at least one model route mapping",
        ));
    }

    Ok(result)
}

fn next_catalog_safe_route_id(
    existing: &[ResolvedModelRoute],
    reserved: &std::collections::HashSet<String>,
) -> String {
    if let Some(default_route) = DEFAULT_PROXY_ROUTES
        .iter()
        .map(|route| route.route_id)
        .find(|route_id| {
            // Adapted from farion1231/cc-switch 058aa18c (MIT):
            // 借来的键会被 published_route_id 换成小版本目录名（claude-fable-5 →
            // claude-fable-5-2），换了名也算占用，否则下一条会再借到它、两条撞名被去重。
            !reserved.contains(*route_id)
                && !existing.iter().any(|route| {
                    route.route_id == *route_id
                        || point_release_client_id(route_id, &route.upstream_model)
                            == Some(route.route_id.as_str())
                })
        })
    {
        return default_route.to_string();
    }

    let mut index = 2usize;
    loop {
        let route_id = format!("{}-r{index}", DEFAULT_PROXY_ROUTES[0].route_id);
        if !reserved.contains(&route_id) && !existing.iter().any(|route| route.route_id == route_id)
        {
            return route_id;
        }
        index += 1;
    }
}

pub fn model_list_response(provider: &Provider) -> Result<Value, AppError> {
    let routes = proxy_model_routes(provider)?;
    let data: Vec<Value> = routes
        .iter()
        .map(|route| {
            let model_id = route.route_id.clone();
            let mut item = json!({
                "type": "model",
                "id": model_id,
                "created_at": DEFAULT_CREATED_AT,
            });
            if route.supports_1m {
                item["supports1m"] = json!(true);
            }
            item
        })
        .collect();
    let first_id = data
        .first()
        .and_then(|item| item.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let last_id = data
        .last()
        .and_then(|item| item.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(json!({
        "data": data,
        "has_more": false,
        "first_id": first_id,
        "last_id": last_id,
    }))
}

pub fn map_proxy_request_model(mut body: Value, provider: &Provider) -> Result<Value, AppError> {
    let requested_raw = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.model_missing",
                "Claude Desktop 请求缺少 model 字段",
                "Claude Desktop request is missing the model field",
            )
        })?;
    let requested = strip_one_m_suffix_for_route_lookup(&requested_raw);

    let routes = proxy_model_routes(provider)?;
    let upstream_model = routes
        .iter()
        .find(|r| r.route_id == requested)
        .or_else(|| {
            routes
                .iter()
                .find(|r| is_compatible_opus_route_alias(&r.route_id, requested))
        })
        .map(|route| route.upstream_model.clone())
        .or_else(|| legacy_raw_route_upstream_model(provider, requested))
        .or_else(|| {
            // 角色关键词回落:Claude Desktop 的部分调用(如子 agent)会请求带发布
            // 日期后缀的完整官方名(claude-haiku-4-5-20251001),与 manifest 暴露的
            // 简短 route_id(claude-haiku-4-5)不精确相等。按 opus/haiku/fable/sonnet
            // 归类到同档已配置路由,对齐 Claude Code model_mapper 的宽松匹配。
            // 匹配前已剥离本地 [1m] 标记；这里仍只对 Claude Desktop 认可的
            // 安全模型名回落，避免非 Claude route 被误映射。
            if !is_claude_safe_model_id(requested) {
                return None;
            }
            let role = claude_role_keyword(requested)?;
            routes
                .iter()
                .find(|route| claude_role_keyword(&route.route_id) == Some(role))
                // 老用户只配了 Sonnet/Opus/Haiku 三档时，fable 请求降级到 opus 档，
                // 与官方安全分类器的降级方向一致，避免 route_unknown 硬错误。
                // 用户一旦显式配置 fable 档，上面的精确角色匹配会优先命中。
                .or_else(|| {
                    (role == "fable")
                        .then(|| {
                            routes
                                .iter()
                                .find(|route| claude_role_keyword(&route.route_id) == Some("opus"))
                        })
                        .flatten()
                })
                .map(|route| route.upstream_model.clone())
        })
        .ok_or_else(|| {
            AppError::localized(
                "claude_desktop.provider.route_unknown",
                format!("Claude Desktop 模型路由未配置: {requested_raw}"),
                format!("Claude Desktop model route is not configured: {requested_raw}"),
            )
        })?;

    body["model"] = json!(upstream_model);
    if should_normalize_mimo_anthropic_thinking_history(provider, &upstream_model) {
        normalize_mimo_anthropic_thinking_history(&mut body);
    }
    Ok(body)
}

fn strip_one_m_suffix_for_route_lookup(model: &str) -> &str {
    let trimmed = model.trim();
    let marker = ONE_M_CONTEXT_MARKER.as_bytes();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= marker.len()
        && bytes[bytes.len() - marker.len()..].eq_ignore_ascii_case(marker)
    {
        return trimmed[..trimmed.len() - marker.len()].trim_end();
    }
    trimmed
}

fn legacy_raw_route_upstream_model(provider: &Provider, requested: &str) -> Option<String> {
    provider
        .meta
        .as_ref()?
        .claude_desktop_model_routes
        .iter()
        .find(|(route_id, _)| route_id.trim() == requested)
        .and_then(|(_, route)| {
            let upstream_model = route.model.trim();
            (!upstream_model.is_empty()).then(|| upstream_model.to_string())
        })
}

fn is_compatible_opus_route_alias(route_id: &str, requested: &str) -> bool {
    matches!(
        (route_id, requested),
        (CURRENT_OPUS_ROUTE_ID, LEGACY_OPUS_ROUTE_ID)
            | (LEGACY_OPUS_ROUTE_ID, CURRENT_OPUS_ROUTE_ID)
            | (CURRENT_OPUS_ROUTE_ID, MODERN_OPUS_ROUTE_ID)
            | (MODERN_OPUS_ROUTE_ID, CURRENT_OPUS_ROUTE_ID)
    )
}

/// 按角色关键词(opus / haiku / fable / sonnet)归类一个 Claude 模型名/route_id。
/// 仅在命中明确角色词时返回 Some,未知模型返回 None(不回落,保持精确报错语义)。
/// 与前端 `routeRoleFromId` 同序(opus → haiku → fable → sonnet)。
fn claude_role_keyword(model: &str) -> Option<&'static str> {
    let normalized = model.to_ascii_lowercase();
    if normalized.contains("opus") {
        Some("opus")
    } else if normalized.contains("haiku") {
        Some("haiku")
    } else if normalized.contains("fable") {
        Some("fable")
    } else if normalized.contains("sonnet") {
        Some("sonnet")
    } else {
        None
    }
}

/// Output order of Claude tiers, matching the frontend ROLE_ORDER
/// (sonnet → opus → fable → haiku); ids without a tier keyword sort last.
fn claude_role_rank(model: &str) -> usize {
    match claude_role_keyword(model) {
        Some("sonnet") => 0,
        Some("opus") => 1,
        Some("fable") => 2,
        Some("haiku") => 3,
        _ => 4,
    }
}

fn should_normalize_mimo_anthropic_thinking_history(
    provider: &Provider,
    upstream_model: &str,
) -> bool {
    if !provider_uses_anthropic_messages_format(provider) {
        return false;
    }

    is_mimo_identifier(upstream_model) || provider_has_mimo_endpoint(provider)
}

fn provider_uses_anthropic_messages_format(provider: &Provider) -> bool {
    let api_format = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("anthropic");

    api_format.is_empty() || api_format == "anthropic"
}

fn provider_has_mimo_endpoint(provider: &Provider) -> bool {
    let settings = &provider.settings_config;
    [
        settings
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(Value::as_str),
        settings.get("base_url").and_then(Value::as_str),
        settings.get("baseURL").and_then(Value::as_str),
        settings.get("apiEndpoint").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .any(is_mimo_identifier)
}

fn is_mimo_identifier(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value.contains("mimo") || value.contains("xiaomimimo")
}

fn normalize_mimo_anthropic_thinking_history(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }

        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        if !content
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        {
            continue;
        }

        let mut has_thinking = false;
        for block in content.iter_mut() {
            match block.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    let has_non_empty_thinking = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty());
                    if let Some(obj) = block.as_object_mut() {
                        obj.remove("signature");
                    }
                    if has_non_empty_thinking {
                        has_thinking = true;
                    } else if let Some(obj) = block.as_object_mut() {
                        obj.insert(
                            "thinking".to_string(),
                            json!(MIMO_TOOL_CALL_THINKING_PLACEHOLDER),
                        );
                        has_thinking = true;
                    }
                }
                Some("redacted_thinking") => {
                    *block = json!({
                        "type": "thinking",
                        "thinking": MIMO_REDACTED_THINKING_PLACEHOLDER
                    });
                    has_thinking = true;
                }
                _ => {}
            }
        }

        if !has_thinking {
            content.insert(
                0,
                json!({
                    "type": "thinking",
                    "thinking": MIMO_TOOL_CALL_THINKING_PLACEHOLDER
                }),
            );
        }
    }
}

pub fn proxy_gateway_base_url_from_db(db: &Database) -> Result<String, AppError> {
    // get_proxy_config is async-tagged but its body is fully synchronous (rusqlite
    // under a Mutex), so block_on cannot deadlock the calling thread.
    let config = futures::executor::block_on(db.get_proxy_config())?;
    if config.listen_port == 0 {
        return Err(AppError::Config(
            "Claude Desktop 代理地址需要真实监听端口；请先启动本地代理或使用固定端口".to_string(),
        ));
    }
    // Use exactly the address the listener binds. In particular, publishing
    // "localhost" would let Desktop choose ::1 for an IPv4-only listener.
    let address = crate::config::listen_socket_addr(&config.listen_address, config.listen_port)
        .map_err(|error| AppError::Config(error.to_string()))?;
    if !address.ip().is_loopback() {
        return Err(AppError::Config(
            "Claude Desktop 本地路由需要回环地址，例如 127.0.0.1".into(),
        ));
    }
    Ok(format!("http://{address}{CLAUDE_DESKTOP_PROXY_PREFIX}"))
}

fn apply_provider_to_paths(
    db: &Database,
    provider: &Provider,
    paths: &ClaudeDesktopPaths,
) -> Result<(), AppError> {
    if is_official_provider(provider) {
        return restore_official_at_paths(paths);
    }

    validate_provider(provider)?;
    let profile = gateway_profile(db, provider, || get_or_create_gateway_token(db))?;
    commit_desktop_config(paths, Some(profile))
}

fn restore_official_at_paths(paths: &ClaudeDesktopPaths) -> Result<(), AppError> {
    commit_desktop_config(paths, None)
}

fn gateway_profile(
    db: &Database,
    provider: &Provider,
    proxy_token: impl FnOnce() -> Result<String, AppError>,
) -> Result<Value, AppError> {
    let profile = match provider_mode(provider) {
        ClaudeDesktopMode::Direct => {
            let credentials = direct_gateway_credentials(provider)?;
            let model_specs = direct_inference_model_specs(provider)?;
            build_gateway_profile(
                &credentials.base_url,
                &credentials.api_key,
                (!model_specs.is_empty()).then_some(model_specs.as_slice()),
            )
        }
        ClaudeDesktopMode::Proxy => {
            let base_url = proxy_gateway_base_url_from_db(db)?;
            let api_key = proxy_token()?;
            let routes = proxy_model_routes(provider)?;
            let model_specs = routes
                .iter()
                .map(|route| InferenceModelSpec {
                    name: route.route_id.clone(),
                    label_override: route.label_override.clone(),
                    supports_1m: route.supports_1m,
                })
                .collect::<Vec<_>>();
            build_gateway_profile(&base_url, &api_key, Some(model_specs.as_slice()))
        }
    };

    Ok(profile)
}

const PROFILE_HASH_KEY: &str = "ccSwitchProfileHash";

fn profile_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn snapshot_json(snapshot: &CasSnapshot) -> Result<Value, AppError> {
    let value: Value = match snapshot.contents() {
        Some(bytes) => serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|_| {
                AppError::Message(format!(
                    "Invalid Desktop JSON: {}",
                    snapshot.path().display()
                ))
            })?,
        None => json!({}),
    };
    // Older Desktop builds initialize an empty library as []. The same
    // rule applies to diagnostics and writes, but never to other files.
    if snapshot
        .path()
        .file_name()
        .is_some_and(|name| name == "_meta.json")
    {
        if value.as_array().is_some_and(Vec::is_empty) {
            return Ok(json!({}));
        }
        if value
            .get("entries")
            .is_some_and(|entries| !entries.is_array())
        {
            return Err(AppError::Config(format!(
                "Invalid Desktop configuration library entries: {}",
                snapshot.path().display()
            )));
        }
    }
    if !value.is_object() {
        return Err(AppError::Config(format!(
            "Invalid Desktop configuration object: {}",
            snapshot.path().display()
        )));
    }
    Ok(value)
}

fn commit_desktop_config(
    paths: &ClaudeDesktopPaths,
    profile: Option<Value>,
) -> Result<(), AppError> {
    let (changes, receipt) = plan_desktop_config(paths, profile)?;
    // Serialize module commits and receipt attachment; external writers are
    // guarded by CAS, not by this process-local lock.
    let mut observers = LIVE_SNAPSHOTS
        .lock()
        .map_err(|_| AppError::Message("Desktop snapshot lock poisoned".into()))?;
    changes.commit()?;
    observers.retain(|observer| {
        let Some(observer) = observer.upgrade() else {
            return false;
        };
        let mut expected = observer.lock().unwrap_or_else(|e| e.into_inner());
        // Unconsumed observers contain their captured files as no-op receipts.
        // Roll back to the actual pre-write bytes, including edits made after capture.
        if expected
            .iter()
            .any(|old| old.before.path == paths.normal_config_path)
        {
            *expected = receipt.clone();
            return false;
        }
        true
    });
    Ok(())
}

fn plan_desktop_config(
    paths: &ClaudeDesktopPaths,
    profile: Option<Value>,
) -> Result<(Changeset, Vec<CommittedFile>), AppError> {
    let normal = CasSnapshot::read(&paths.normal_config_path)?;
    let threep = CasSnapshot::read(&paths.threep_config_path)?;
    let old_profile = CasSnapshot::read(&paths.profile_path)?;
    let meta = CasSnapshot::read(&paths.meta_path)?;
    let mut normal_value = snapshot_json(&normal)?;
    let mut threep_value = snapshot_json(&threep)?;
    let mut meta_value = snapshot_json(&meta)?;
    let mode = if profile.is_some() { "3p" } else { "1p" };
    normal_value["deploymentMode"] = json!(mode);
    threep_value["deploymentMode"] = json!(mode);
    // We never write enterpriseConfig. A matching profile/appliedId does not
    // prove ownership of any enterpriseConfig field: preserve all of them.
    let owned_bytes = old_profile.contents().is_some_and(|bytes| {
        meta_value.get(PROFILE_HASH_KEY).and_then(Value::as_str)
            == Some(profile_hash(bytes).as_str())
    });
    update_meta(&mut meta_value, profile.is_some());
    // Keep user policies (e.g. auto mode, Cowork allowlist) across switches,
    // but never carry credentials, routes or discovery over from another line.
    // A sealed or externally edited profile is not byte-owned: on 1p leave
    // it untouched and only detach the entry, as for any unowned profile.
    let write_profile = profile.is_some() || owned_bytes;
    let profile_bytes = if write_profile {
        let mut next = snapshot_json(&old_profile)?;
        let fields = next.as_object_mut().expect("profile object");
        fields.retain(|key, _| {
            !matches!(
                key.as_str(),
                "disableDeploymentModeChooser"
                    | "modelDiscoveryEnabled"
                    | "inferenceGatewayApiKey"
                    | "inferenceGatewayAuthScheme"
                    | "inferenceGatewayBaseUrl"
                    | "inferenceGatewayHeaders"
                    | "inferenceProvider"
                    | "inferenceModels"
            )
        });
        if let Some(gateway) = &profile {
            fields.extend(gateway.as_object().expect("gateway object").clone());
        }
        (!fields.is_empty())
            .then(|| json_file_text(&next))
            .transpose()?
            .map(String::into_bytes)
    } else {
        None
    };
    if let (Some(_), Some(bytes)) = (&profile, &profile_bytes) {
        meta_value[PROFILE_HASH_KEY] = json!(profile_hash(bytes));
    } else {
        meta_value
            .as_object_mut()
            .expect("object")
            .remove(PROFILE_HASH_KEY);
    }
    let mut changes = Changeset::new();
    let mut receipt = Vec::new();
    for (snapshot, bytes) in [
        (normal, Some(json_file_text(&normal_value)?.into_bytes())),
        (threep, Some(json_file_text(&threep_value)?.into_bytes())),
        (meta, Some(json_file_text(&meta_value)?.into_bytes())),
    ] {
        plan_file(&mut changes, &mut receipt, snapshot, bytes)?;
    }
    if write_profile {
        plan_file(&mut changes, &mut receipt, old_profile, profile_bytes)?;
    }
    Ok((changes, receipt))
}

fn plan_file(
    changes: &mut Changeset,
    receipt: &mut Vec<CommittedFile>,
    snapshot: CasSnapshot,
    written: Option<Vec<u8>>,
) -> Result<(), AppError> {
    if snapshot.contents() != written.as_deref() {
        receipt.push(CommittedFile {
            before: FileSnapshot {
                path: snapshot.path().to_owned(),
                content: snapshot.contents().map(<[u8]>::to_vec),
            },
            written: written.clone(),
        });
    }
    match written {
        Some(bytes) => changes.write(snapshot, bytes)?,
        None => changes.delete(snapshot)?,
    }
    Ok(())
}

fn build_gateway_profile(
    base_url: &str,
    api_key: &str,
    model_specs: Option<&[InferenceModelSpec]>,
) -> Value {
    let mut profile = json!({
        "disableDeploymentModeChooser": true,
        "inferenceGatewayApiKey": api_key,
        "inferenceGatewayAuthScheme": "bearer",
        "inferenceGatewayBaseUrl": base_url,
        "inferenceProvider": "gateway"
    });

    if let Some(model_specs) = model_specs {
        profile["inferenceModels"] =
            Value::Array(model_specs.iter().map(inference_model_json).collect());
    }

    profile
}

fn read_json_or_empty(path: &Path) -> Result<Value, AppError> {
    snapshot_json(&CasSnapshot::read(path)?)
}

fn capture_snapshot_at_paths(
    paths: &ClaudeDesktopPaths,
) -> Result<ClaudeDesktopLiveSnapshot, AppError> {
    let mut observers = LIVE_SNAPSHOTS
        .lock()
        .map_err(|_| AppError::Message("Desktop snapshot lock poisoned".into()))?;
    let files = snapshot_files(paths)?;
    let rollback = Arc::new(Mutex::new(
        files
            .iter()
            .map(|file| CommittedFile {
                before: file.clone(),
                written: file.content.clone(),
            })
            .collect(),
    ));
    observers.retain(|observer| observer.strong_count() > 0);
    observers.push(Arc::downgrade(&rollback));
    Ok(ClaudeDesktopLiveSnapshot { files, rollback })
}

fn snapshot_files(paths: &ClaudeDesktopPaths) -> Result<Vec<FileSnapshot>, AppError> {
    [
        &paths.normal_config_path,
        &paths.threep_config_path,
        &paths.profile_path,
        &paths.meta_path,
    ]
    .into_iter()
    .map(|path| {
        let snapshot = CasSnapshot::read(path)?;
        Ok(FileSnapshot {
            path: path.clone(),
            content: snapshot.contents().map(<[u8]>::to_vec),
        })
    })
    .collect()
}

fn restore_snapshots(files: &[CommittedFile]) -> Result<(), AppError> {
    let mut errors = Vec::new();
    for file in files {
        if file.before.content == file.written {
            continue;
        }
        let result = (|| -> Result<(), AppError> {
            let current = CasSnapshot::read(&file.before.path)?;
            if current.contents() != file.written.as_deref() {
                return Err(AppError::Message(format!(
                    "Desktop rollback conflict: {}",
                    file.before.path.display()
                )));
            }
            let mut changes = Changeset::new();
            match &file.before.content {
                Some(bytes) => changes.write(current, bytes.clone())?,
                None => changes.delete(current)?,
            }
            changes.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            errors.push(error.to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(AppError::Message(format!(
            "Failed to restore Claude Desktop snapshot: {}",
            errors.join("; ")
        )))
    }
}

/// Adapted from farion1231/cc-switch 8bd49eb5993e (MIT). Keep the existing
/// profile's position and any annotations added by Desktop or the user.
/// snapshot_json validates the library shape before we plan any writes.
fn update_meta(value: &mut Value, apply: bool) {
    let obj = value.as_object_mut().expect("validated library object");
    let ours = |entry: &Value| entry.get("id").and_then(Value::as_str) == Some(PROFILE_ID);
    if apply {
        let entries = obj
            .entry("entries")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("validated library entries");
        if let Some(entry) = entries.iter_mut().find(|entry| ours(entry)) {
            entry["name"] = json!(PROFILE_NAME);
        } else {
            entries.push(json!({"id": PROFILE_ID, "name": PROFILE_NAME}));
        }
        obj.insert("appliedId".into(), json!(PROFILE_ID));
        return;
    }

    let fallback = obj
        .get_mut("entries")
        .and_then(Value::as_array_mut)
        .and_then(|entries| {
            entries.retain(|entry| !ours(entry));
            entries
                .iter()
                .find_map(|entry| entry.get("id")?.as_str().map(str::to_owned))
        });
    if obj.get("appliedId").and_then(Value::as_str) == Some(PROFILE_ID) {
        if let Some(id) = fallback {
            obj.insert("appliedId".into(), Value::String(id));
        } else {
            obj.remove("appliedId");
        }
    }
}

fn is_supported_platform() -> bool {
    cfg!(any(target_os = "macos", windows))
}

#[allow(clippy::needless_return)]
fn current_platform_paths() -> Result<ClaudeDesktopPaths, AppError> {
    #[cfg(target_os = "macos")]
    {
        return Ok(macos_paths_from_home(&get_home_dir()));
    }

    #[cfg(windows)]
    {
        let local_app_data = windows_local_app_data_dir();
        let fallback = windows_paths_from_local_app_data(&local_app_data);
        return Ok(paths_from_dirs(
            crate::claude_desktop_paths::default_user_data_dir()
                .unwrap_or_else(|| fallback.normal_config_path.parent().unwrap().to_path_buf()),
            local_app_data.join("Claude-3p"),
        ));
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(unsupported_platform_error())
    }
}

#[cfg(target_os = "macos")]
fn macos_paths_from_home(home: &Path) -> ClaudeDesktopPaths {
    let app_support = home.join("Library").join("Application Support");
    paths_from_dirs(app_support.join("Claude"), app_support.join("Claude-3p"))
}

#[cfg(windows)]
fn windows_local_app_data_dir() -> PathBuf {
    if let Some(path) = crate::config::test_home_override() {
        return path.join("AppData/Local");
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| get_home_dir().join("AppData").join("Local"))
}

#[cfg(any(windows, test))]
fn windows_paths_from_local_app_data(local_app_data: &Path) -> ClaudeDesktopPaths {
    let packaged =
        crate::security_limits::read_dir_without_links(&local_app_data.join("Claude-Data"))
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("claude_"))
            .filter_map(|entry| {
                let path = entry.path();
                let modified = std::fs::metadata(path.join("config.json"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((modified, path))
            })
            .max_by_key(|(modified, _)| *modified)
            .map(|(_, path)| path);
    paths_from_dirs(
        packaged.unwrap_or_else(|| local_app_data.join("Claude")),
        local_app_data.join("Claude-3p"),
    )
}

#[cfg(any(target_os = "macos", windows, test))]
fn paths_from_dirs(normal_dir: PathBuf, threep_dir: PathBuf) -> ClaudeDesktopPaths {
    let config_library_path = threep_dir.join(CONFIG_LIBRARY_DIR);
    let profile_path = config_library_path.join(format!("{PROFILE_ID}.json"));
    let meta_path = config_library_path.join("_meta.json");

    ClaudeDesktopPaths {
        normal_config_path: normal_dir.join(CONFIG_FILE),
        threep_config_path: threep_dir.join(CONFIG_FILE),
        config_library_path,
        profile_path,
        meta_path,
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn unsupported_platform_error() -> AppError {
    AppError::localized(
        "claude_desktop.unsupported_platform",
        "当前平台暂不支持 Claude Desktop 3P 配置。第一阶段仅支持 macOS 和 Windows。",
        "Claude Desktop 3P configuration is not supported on this platform yet. Phase 1 only supports macOS and Windows.",
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_paths_resolve_packaged_user_data_instead_of_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let native = dir.path().join("Claude-Data").join("claude_testpublisher");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("config.json"), "{}").unwrap();
        let paths = windows_paths_from_local_app_data(dir.path());
        assert_eq!(paths.normal_config_path, native.join(CONFIG_FILE));
        assert_eq!(
            paths.threep_config_path,
            dir.path().join("Claude-3p").join(CONFIG_FILE)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_current_paths_respect_isolated_home() {
        // Run the environment-override path in its own process so that
        // parallel tests can keep their independent profiles.
        const CHILD_HOME: &str = "CHIMERA_CLAUDE_PATHS_REGRESSION_HOME";
        let Some(isolated_home) = std::env::var_os(CHILD_HOME).map(PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::windows_current_paths_respect_isolated_home"
                    )
                    .split_once("::")
                    .unwrap()
                    .1,
                ])
                .env(CHILD_HOME, dir.path())
                .env("CC_SWITCH_TEST_HOME", dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        };

        let local = isolated_home.join("AppData/Local");
        let assert_paths = |normal: &Path| {
            let paths = current_platform_paths().unwrap();
            assert_eq!(paths.normal_config_path, normal.join(CONFIG_FILE));
            assert_eq!(
                paths.threep_config_path,
                local.join("Claude-3p").join(CONFIG_FILE)
            );
        };
        assert_paths(&local.join("Claude"));
        for (order, candidate) in [
            isolated_home.join("AppData/Roaming/Claude"),
            local.join("Claude-Data/claude_testpublisher"),
            local.join("Packages/Claude_testpublisher/LocalCache/Roaming/Claude"),
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::create_dir_all(&candidate).unwrap();
            let file = std::fs::File::create(candidate.join("config.json")).unwrap();
            file.set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_700_000_000 + order as u64),
            )
            .unwrap();
            assert_paths(&candidate);
        }
    }

    #[test]
    fn msix_detection_takes_the_newest_signed_claude_package() {
        let packages = vec![
            (
                "Claude_4.4212.0.0_x64__pzs8sxrjxfjjc".to_string(),
                PathBuf::from("C:/WindowsApps/Claude_4.4212.0.0_x64__pzs8sxrjxfjjc"),
            ),
            (
                "Claude_4.10.0.0_x64__pzs8sxrjxfjjc".to_string(),
                PathBuf::from("C:/WindowsApps/Claude_4.10.0.0_x64__pzs8sxrjxfjjc"),
            ),
            // Same name, other publisher: never accepted.
            (
                "Claude_9.0.0.0_x64__someoneelse01".to_string(),
                PathBuf::from("C:/WindowsApps/Claude_9.0.0.0_x64__someoneelse01"),
            ),
        ];
        let newest = PathBuf::from("C:/WindowsApps/Claude_4.4212.0.0_x64__pzs8sxrjxfjjc")
            .join("app")
            .join("Claude.exe");
        assert_eq!(
            pick_msix_claude_executable(&packages, |_| true),
            Some(newest.clone())
        );
        // A registered package whose files are gone is skipped.
        assert_eq!(
            pick_msix_claude_executable(&packages, |path| path != newest.as_path()),
            Some(
                PathBuf::from("C:/WindowsApps/Claude_4.10.0.0_x64__pzs8sxrjxfjjc")
                    .join("app")
                    .join("Claude.exe")
            )
        );
        assert_eq!(pick_msix_claude_executable(&packages[2..], |_| true), None);
    }

    #[test]
    fn installation_detection_requires_a_program_file_not_configuration() {
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("Claude.exe");
        std::fs::write(home.path().join("claude_desktop_config.json"), "{}").unwrap();
        assert!(super::first_program_file([program.clone()]).is_none());
        std::fs::create_dir(&program).unwrap();
        assert!(super::first_program_file([program.clone()]).is_none());
        std::fs::remove_dir(&program).unwrap();
        std::fs::write(&program, "test fixture").unwrap();
        assert_eq!(super::first_program_file([program.clone()]), Some(program));
    }

    use super::*;
    use crate::database::Database;
    use crate::provider::{ClaudeDesktopModelRoute, ProviderMeta};
    use serde_json::json;
    use tempfile::TempDir;

    fn test_paths(home: &Path) -> ClaudeDesktopPaths {
        paths_from_dirs(
            home.join("Library")
                .join("Application Support")
                .join("Claude"),
            home.join("Library")
                .join("Application Support")
                .join("Claude-3p"),
        )
    }

    fn test_db() -> Database {
        Database::memory().expect("memory db")
    }

    fn set_proxy_port(db: &Database, port: u16) {
        let config = crate::proxy::types::ProxyConfig {
            listen_port: port,
            ..Default::default()
        };
        futures::executor::block_on(db.update_proxy_config(config)).expect("update proxy config");
    }

    fn direct_provider(id: &str) -> Provider {
        let mut provider = Provider::with_id(
            id.to_string(),
            "Direct".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example.com",
                    "ANTHROPIC_AUTH_TOKEN": "test-token",
                    "ANTHROPIC_MODEL": "ignored-by-desktop"
                }
            }),
            Some("https://example.com".to_string()),
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("anthropic".to_string()),
            ..Default::default()
        });
        provider
    }

    #[test]
    fn desktop_gateway_uses_the_bound_ip_not_the_clients_dns_preference() {
        let db = test_db();
        for (listen, expected) in [
            ("localhost", "127.0.0.1"),
            (" LOCALHOST ", "127.0.0.1"),
            ("[::1]", "[::1]"),
            ("::1", "[::1]"),
        ] {
            let config = crate::proxy::types::ProxyConfig {
                listen_address: listen.to_string(),
                listen_port: 19171,
                ..Default::default()
            };
            futures::executor::block_on(db.update_proxy_config(config)).unwrap();
            assert_eq!(
                proxy_gateway_base_url_from_db(&db).unwrap(),
                format!("http://{expected}:19171/claude-desktop")
            );
        }
    }

    #[test]
    fn proxy_gateway_base_url_rejects_unresolved_ephemeral_port() {
        let db = test_db();
        set_proxy_port(&db, 0);

        let err = proxy_gateway_base_url_from_db(&db)
            .expect_err("unresolved ephemeral port should not produce a :0 URL");
        assert!(
            err.to_string().contains("真实监听端口"),
            "unexpected error: {err}"
        );
    }

    fn official_provider() -> Provider {
        let mut provider = Provider::with_id(
            CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID.to_string(),
            "Claude Desktop Official".to_string(),
            json!({"env": {}}),
            Some("https://claude.ai/download".to_string()),
        );
        provider.category = Some("official".to_string());
        provider
    }

    fn proxy_provider(id: &str) -> Provider {
        let mut provider = direct_provider(id);
        provider.name = "Proxy".to_string();
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
            api_format: Some("openai_chat".to_string()),
            claude_desktop_model_routes: std::collections::HashMap::from([(
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "kimi-k2".to_string(),
                    label_override: Some("Kimi K2".to_string()),
                    supports_1m: Some(true),
                },
            )]),
            ..Default::default()
        });
        provider
    }

    fn mimo_anthropic_proxy_provider(id: &str) -> Provider {
        let mut provider = direct_provider(id);
        provider.name = "MiMo Proxy".to_string();
        provider.settings_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.xiaomimimo.com/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "test-token"
            }
        });
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
            api_format: Some("anthropic".to_string()),
            claude_desktop_model_routes: std::collections::HashMap::from([(
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "mimo-v2.5-pro".to_string(),
                    label_override: Some("MiMo v2.5 Pro".to_string()),
                    supports_1m: Some(true),
                },
            )]),
            ..Default::default()
        });
        provider
    }

    fn oauth_proxy_provider(id: &str, provider_type: &str, api_format: &str) -> Provider {
        let mut provider = Provider::with_id(
            id.to_string(),
            "OAuth Proxy".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://oauth-upstream.example.com"
                }
            }),
            Some("https://example.com".to_string()),
        );
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
            api_format: Some(api_format.to_string()),
            provider_type: Some(provider_type.to_string()),
            claude_desktop_model_routes: std::collections::HashMap::from([(
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "gpt-5.4".to_string(),
                    label_override: Some("GPT-5.4".to_string()),
                    supports_1m: Some(false),
                },
            )]),
            ..Default::default()
        });
        provider
    }

    fn direct_provider_with_models(id: &str) -> Provider {
        let mut provider = direct_provider(id);
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Direct),
            api_format: Some("anthropic".to_string()),
            claude_desktop_model_routes: std::collections::HashMap::from([(
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "claude-sonnet-4-6".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            )]),
            ..Default::default()
        });
        provider
    }

    #[test]
    fn claude_desktop_apply_writes_3p_profile_and_meta() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let provider = direct_provider("direct");
        let db = test_db();

        apply_provider_to_paths(&db, &provider, &paths).expect("apply provider");

        let normal: Value = read_json_file(&paths.normal_config_path).expect("read normal config");
        let threep: Value = read_json_file(&paths.threep_config_path).expect("read 3p config");
        let profile: Value = read_json_file(&paths.profile_path).expect("read profile");
        let meta: Value = read_json_file(&paths.meta_path).expect("read meta");

        assert_eq!(normal["deploymentMode"], json!("3p"));
        assert_eq!(threep["deploymentMode"], json!("3p"));
        assert_eq!(profile["inferenceProvider"], json!("gateway"));
        assert_eq!(
            profile["inferenceGatewayBaseUrl"],
            json!("https://gateway.example.com")
        );
        assert_eq!(profile["inferenceGatewayApiKey"], json!("test-token"));
        assert_eq!(profile["inferenceGatewayAuthScheme"], json!("bearer"));
        assert_eq!(profile["disableDeploymentModeChooser"], json!(true));
        assert!(profile.get("coworkEgressAllowedHosts").is_none());
        assert!(profile.get("inferenceModels").is_none());
        assert_eq!(meta["appliedId"], json!(PROFILE_ID));
        assert!(meta["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .any(|entry| entry["id"] == json!(PROFILE_ID) && entry["name"] == json!(PROFILE_NAME)));
    }

    #[test]
    fn claude_desktop_direct_can_write_optional_safe_model_ids() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let provider = direct_provider_with_models("direct-models");
        let db = test_db();

        apply_provider_to_paths(&db, &provider, &paths).expect("apply provider");

        let profile: Value = read_json_file(&paths.profile_path).expect("read profile");
        assert_eq!(
            profile["inferenceGatewayBaseUrl"],
            json!("https://gateway.example.com")
        );
        assert_eq!(
            profile["inferenceModels"],
            json!([{ "name": "claude-sonnet-4-6", "supports1m": true, "prefer1m": true }])
        );
    }

    fn tier_routes(
        ids: &[&str],
        upstream: impl Fn(&str) -> String,
    ) -> std::collections::HashMap<String, ClaudeDesktopModelRoute> {
        ids.iter()
            .map(|route_id| {
                (
                    route_id.to_string(),
                    ClaudeDesktopModelRoute {
                        model: upstream(route_id),
                        label_override: None,
                        supports_1m: Some(false),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn claude_desktop_direct_writes_inference_models_in_tier_order() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let mut provider = direct_provider("direct-tier-order");
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Direct),
            api_format: Some("anthropic".to_string()),
            claude_desktop_model_routes: tier_routes(
                &[
                    "claude-haiku-4-5",
                    "claude-sonnet-4-6",
                    "claude-fable-5",
                    "claude-opus-4-8",
                    "claude-sonnet-4-5",
                ],
                str::to_string,
            ),
            ..Default::default()
        });
        let db = test_db();

        apply_provider_to_paths(&db, &provider, &paths).expect("apply provider");

        let profile: Value = read_json_file(&paths.profile_path).expect("read profile");
        let names: Vec<&str> = profile["inferenceModels"]
            .as_array()
            .expect("inferenceModels")
            .iter()
            // Plain entries are bare strings; ones with options are objects.
            .map(|item| {
                item.as_str()
                    .or_else(|| item["name"].as_str())
                    .expect("model name")
            })
            .collect();
        // Tier first, then name within the same tier.
        assert_eq!(
            names,
            vec![
                "claude-sonnet-4-5",
                "claude-sonnet-4-6",
                "claude-opus-4-8",
                "claude-fable-5",
                "claude-haiku-4-5",
            ]
        );
    }

    #[test]
    fn claude_desktop_proxy_routes_and_model_list_use_tier_order() {
        let mut provider = proxy_provider("proxy-tier-order");
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
            api_format: Some("openai_chat".to_string()),
            claude_desktop_model_routes: tier_routes(
                &[
                    "claude-haiku-4-5",
                    "claude-fable-5",
                    "claude-sonnet-5",
                    "claude-opus-4-8",
                ],
                |route_id| format!("upstream-{route_id}"),
            ),
            ..Default::default()
        });

        let route_ids: Vec<String> = proxy_model_routes(&provider)
            .expect("routes")
            .into_iter()
            .map(|route| route.route_id)
            .collect();
        assert_eq!(
            route_ids,
            vec![
                "claude-sonnet-5",
                "claude-opus-4-8",
                "claude-fable-5",
                "claude-haiku-4-5",
            ]
        );

        let models = model_list_response(&provider).expect("model list");
        assert_eq!(models["first_id"], json!("claude-sonnet-5"));
        assert_eq!(models["last_id"], json!("claude-haiku-4-5"));
    }

    #[test]
    fn claude_desktop_direct_rejects_model_mapping_to_non_claude_upstream() {
        let mut provider = direct_provider_with_models("direct-non-claude");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes
            .get_mut("claude-sonnet-4-6")
            .expect("route")
            .model = "mimo-v2.5-pro".to_string();

        let err = validate_provider(&provider).expect_err("direct mapping should fail");
        assert!(err.to_string().contains("本地路由模式"));
    }

    #[test]
    fn claude_desktop_proxy_apply_writes_local_gateway_profile_with_safe_models() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let provider = proxy_provider("proxy");
        let db = test_db();

        apply_provider_to_paths(&db, &provider, &paths).expect("apply proxy provider");

        let profile: Value = read_json_file(&paths.profile_path).expect("read profile");
        assert_eq!(
            profile["inferenceGatewayBaseUrl"],
            json!("http://127.0.0.1:15721/claude-desktop")
        );
        assert_eq!(profile["inferenceGatewayAuthScheme"], json!("bearer"));
        assert!(profile.get("coworkEgressAllowedHosts").is_none());
        assert_ne!(profile["inferenceGatewayApiKey"], json!("test-token"));
        assert!(profile["inferenceGatewayApiKey"]
            .as_str()
            .expect("gateway token")
            .starts_with("ccs-"));
        assert_eq!(
            profile["inferenceModels"],
            json!([{
                "name": "claude-sonnet-4-6",
                "labelOverride": "Kimi K2",
                "supports1m": true,
                "prefer1m": true
            }])
        );
        assert!(!profile.to_string().contains("kimi-k2"));
    }

    #[test]
    fn desktop_proxy_ignores_blank_auth_placeholders_like_the_forwarder() {
        let mut provider = proxy_provider("key-header");
        provider.settings_config = json!({"env": {
            "ANTHROPIC_BASE_URL":"https://example.invalid",
            "ANTHROPIC_AUTH_TOKEN":" ",
            "ANTHROPIC_API_KEY":"test-only"
        }});
        validate_proxy_provider(&provider).unwrap();
        provider.settings_config["env"]["ANTHROPIC_API_KEY"] = json!(" ");
        assert!(validate_proxy_provider(&provider).is_err());
    }

    #[test]
    fn claude_desktop_proxy_accepts_managed_oauth_providers_without_static_key() {
        for (provider_type, api_format) in [
            ("github_copilot", "openai_chat"),
            ("codex_oauth", "openai_responses"),
            ("xai_oauth", "openai_responses"),
        ] {
            let provider = oauth_proxy_provider(provider_type, provider_type, api_format);
            validate_proxy_provider(&provider).expect("oauth proxy provider should validate");

            let temp = TempDir::new().expect("tempdir");
            let paths = test_paths(temp.path());
            let db = test_db();
            apply_provider_to_paths(&db, &provider, &paths).expect("apply oauth proxy provider");

            let profile: Value = read_json_file(&paths.profile_path).expect("read profile");
            assert_eq!(
                profile["inferenceGatewayBaseUrl"],
                json!("http://127.0.0.1:15721/claude-desktop")
            );
            assert_eq!(
                profile["inferenceModels"],
                json!([{ "name": "claude-sonnet-4-6", "labelOverride": "GPT-5.4" }])
            );
        }
    }

    #[test]
    fn claude_desktop_proxy_maps_known_route_and_rejects_unknown_route() {
        let provider = proxy_provider("proxy");

        let mapped = map_proxy_request_model(
            json!({"model": "claude-sonnet-4-6", "messages": []}),
            &provider,
        )
        .expect("map route");
        assert_eq!(mapped["model"], json!("kimi-k2"));

        let models = model_list_response(&provider).expect("model list");
        assert_eq!(models["data"][0]["id"], json!("claude-sonnet-4-6"));
        assert_eq!(models["data"][0]["supports1m"], json!(true));

        let err = map_proxy_request_model(json!({"model": "claude-opus-4-8"}), &provider)
            .expect_err("unknown route should fail");
        assert!(err.to_string().contains("claude-opus-4-8"));
    }

    #[test]
    fn claude_desktop_proxy_maps_dated_role_alias_via_keyword() {
        // 复现反馈：Claude Desktop 子 agent 请求带发布日期后缀的完整官方名
        // （claude-haiku-4-5-20251001），与 manifest 的简短 route_id（claude-haiku-4-5）
        // 不精确相等，旧逻辑会报 route_unknown。角色关键词回落应将其映射到 Haiku 档。
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            (
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "deepseek-v4-pro".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
            (
                "claude-opus-4-8".to_string(),
                ClaudeDesktopModelRoute {
                    model: "deepseek-v4-pro".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
            (
                "claude-haiku-4-5".to_string(),
                ClaudeDesktopModelRoute {
                    model: "deepseek-v4-flash".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
        ]);

        let mapped = map_proxy_request_model(
            json!({"model": "claude-haiku-4-5-20251001", "messages": []}),
            &provider,
        )
        .expect("dated Haiku alias should map via role keyword");
        assert_eq!(mapped["model"], json!("deepseek-v4-flash"));

        let mapped_sonnet = map_proxy_request_model(
            json!({"model": "claude-sonnet-4-5-20250101", "messages": []}),
            &provider,
        )
        .expect("dated Sonnet alias should map via role keyword");
        assert_eq!(mapped_sonnet["model"], json!("deepseek-v4-pro"));

        // 不含任何角色关键词的模型仍然报错，避免被误映射。
        let err = map_proxy_request_model(json!({"model": "gpt-5"}), &provider)
            .expect_err("model without a role keyword should still fail");
        assert!(err.to_string().contains("gpt-5"));
    }

    #[test]
    fn claude_desktop_proxy_maps_fable_to_opus_tier() {
        // issue #4026/#4049：老用户只配 Sonnet/Opus/Haiku 三档、未显式配置
        // fable 档时，fable 请求按官方分类器降级方向回落到 opus 档兜底。
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            (
                "claude-opus-4-8".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-opus".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
            (
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-sonnet".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
        ]);

        let mapped = map_proxy_request_model(
            json!({"model": "claude-fable-5", "messages": []}),
            &provider,
        )
        .expect("fable should fall back to the opus tier");
        assert_eq!(mapped["model"], json!("upstream-opus"));

        // 带 [1m] 标记与日期后缀的形态也应命中同一回落。
        let mapped_one_m = map_proxy_request_model(
            json!({"model": "claude-fable-5[1m]", "messages": []}),
            &provider,
        )
        .expect("fable with [1m] marker should fall back to the opus tier");
        assert_eq!(mapped_one_m["model"], json!("upstream-opus"));

        let mapped_dated = map_proxy_request_model(
            json!({"model": "claude-fable-5-20260609", "messages": []}),
            &provider,
        )
        .expect("dated fable alias should fall back to the opus tier");
        assert_eq!(mapped_dated["model"], json!("upstream-opus"));
    }

    #[test]
    fn claude_desktop_proxy_fable_without_opus_route_still_errors() {
        // 没有 opus 档可回落时保持精确报错语义，不静默落到其他档。
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([(
            "claude-sonnet-4-6".to_string(),
            ClaudeDesktopModelRoute {
                model: "upstream-sonnet".to_string(),
                label_override: None,
                supports_1m: Some(true),
            },
        )]);

        let err = map_proxy_request_model(
            json!({"model": "claude-fable-5", "messages": []}),
            &provider,
        )
        .expect_err("fable without an opus route should fail");
        assert!(err.to_string().contains("claude-fable-5"));
    }

    #[test]
    fn claude_desktop_proxy_maps_fable_to_dedicated_route() {
        // Desktop 1.12603.1+ fail-all 校验已放行 claude-fable-5，用户可显式配置
        // 独立 fable 档；此时 fable 请求精确命中 fable 档，不再降级到 opus。
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            (
                "claude-opus-4-8".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-opus".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
            (
                "claude-fable-5".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-fable".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
        ]);

        // 精确匹配优先命中 fable 档
        let mapped = map_proxy_request_model(
            json!({"model": "claude-fable-5", "messages": []}),
            &provider,
        )
        .expect("explicit fable route should match");
        assert_eq!(mapped["model"], json!("upstream-fable"));

        // 带日期后缀经角色关键词回落仍归 fable 档，而非降级 opus
        let mapped_dated = map_proxy_request_model(
            json!({"model": "claude-fable-5-20260609", "messages": []}),
            &provider,
        )
        .expect("dated fable alias should map via fable role keyword");
        assert_eq!(mapped_dated["model"], json!("upstream-fable"));
    }

    #[test]
    fn claude_desktop_proxy_accepts_opus_4_7_4_8_alias_during_rollout() {
        let mut provider = proxy_provider("proxy");
        let current_routes = std::collections::HashMap::from([(
            "claude-opus-4-8".to_string(),
            ClaudeDesktopModelRoute {
                model: "upstream-opus-new".to_string(),
                label_override: None,
                supports_1m: Some(true),
            },
        )]);
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = current_routes;

        let mapped = map_proxy_request_model(
            json!({"model": "claude-opus-4-7", "messages": []}),
            &provider,
        )
        .expect("legacy Opus route should map to current route");
        assert_eq!(mapped["model"], json!("upstream-opus-new"));

        let legacy_routes = std::collections::HashMap::from([(
            "claude-opus-4-7".to_string(),
            ClaudeDesktopModelRoute {
                model: "upstream-opus-legacy".to_string(),
                label_override: None,
                supports_1m: Some(true),
            },
        )]);
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = legacy_routes;

        let mapped = map_proxy_request_model(
            json!({"model": "claude-opus-4-8", "messages": []}),
            &provider,
        )
        .expect("current Opus route should map to legacy saved route");
        assert_eq!(mapped["model"], json!("upstream-opus-legacy"));
    }

    #[test]
    fn claude_desktop_mimo_anthropic_rewrites_redacted_thinking_for_tool_history() {
        let provider = mimo_anthropic_proxy_provider("mimo");

        let mapped = map_proxy_request_model(
            json!({
                "model": "claude-sonnet-4-6",
                "messages": [{
                    "role": "assistant",
                    "content": [
                        {"type": "redacted_thinking", "data": "opaque"},
                        {"type": "tool_use", "id": "call_1", "name": "read_file", "input": {"path": "README.md"}}
                    ]
                }]
            }),
            &provider,
        )
        .expect("map MiMo route");

        assert_eq!(mapped["model"], json!("mimo-v2.5-pro"));
        assert_eq!(
            mapped["messages"][0]["content"][0]["type"],
            json!("thinking")
        );
        assert_eq!(
            mapped["messages"][0]["content"][0]["thinking"],
            json!("[redacted thinking]")
        );
        assert_eq!(
            mapped["messages"][0]["content"][1]["type"],
            json!("tool_use")
        );
    }

    #[test]
    fn claude_desktop_mimo_anthropic_injects_thinking_for_tool_history_without_one() {
        let provider = mimo_anthropic_proxy_provider("mimo");

        let mapped = map_proxy_request_model(
            json!({
                "model": "claude-sonnet-4-6",
                "messages": [{
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call_1", "name": "read_file", "input": {"path": "README.md"}}
                    ]
                }]
            }),
            &provider,
        )
        .expect("map MiMo route");

        assert_eq!(
            mapped["messages"][0]["content"][0]["type"],
            json!("thinking")
        );
        assert_eq!(
            mapped["messages"][0]["content"][0]["thinking"],
            json!("tool call")
        );
        assert_eq!(
            mapped["messages"][0]["content"][1]["type"],
            json!("tool_use")
        );
    }

    #[test]
    fn claude_desktop_mimo_anthropic_keeps_thinking_text_but_drops_signature() {
        let provider = mimo_anthropic_proxy_provider("mimo");

        let mapped = map_proxy_request_model(
            json!({
                "model": "claude-sonnet-4-6",
                "messages": [{
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Need to inspect the file.", "signature": "anthropic-signature"},
                        {"type": "tool_use", "id": "call_1", "name": "read_file", "input": {"path": "README.md"}}
                    ]
                }]
            }),
            &provider,
        )
        .expect("map MiMo route");

        assert_eq!(
            mapped["messages"][0]["content"][0]["thinking"],
            json!("Need to inspect the file.")
        );
        assert!(mapped["messages"][0]["content"][0]
            .get("signature")
            .is_none());
    }

    #[test]
    fn claude_desktop_proxy_repairs_legacy_unsafe_route_without_colliding() {
        let mut provider = proxy_provider("proxy");
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(ClaudeDesktopMode::Proxy),
            api_format: Some("openai_chat".to_string()),
            claude_desktop_model_routes: std::collections::HashMap::from([
                (
                    "claude-deepseek-v4-pro".to_string(),
                    ClaudeDesktopModelRoute {
                        model: "deepseek-v4-pro".to_string(),
                        label_override: None,
                        supports_1m: Some(true),
                    },
                ),
                (
                    "claude-old".to_string(),
                    ClaudeDesktopModelRoute {
                        model: "legacy-upstream".to_string(),
                        label_override: None,
                        supports_1m: Some(false),
                    },
                ),
                (
                    "claude-sonnet-5".to_string(),
                    ClaudeDesktopModelRoute {
                        model: "claude-sonnet-5".to_string(),
                        label_override: None,
                        supports_1m: Some(false),
                    },
                ),
            ]),
            ..Default::default()
        });

        let routes = proxy_model_routes(&provider).expect("routes");
        assert_eq!(routes.len(), 3);
        let repaired = routes
            .iter()
            .find(|route| route.upstream_model == "deepseek-v4-pro")
            .expect("repaired route");
        assert_eq!(repaired.route_id, "claude-opus-4-8");
        assert_eq!(repaired.label_override.as_deref(), Some("deepseek-v4-pro"));
        assert!(repaired.supports_1m);
        let repaired_old = routes
            .iter()
            .find(|route| route.upstream_model == "legacy-upstream")
            .expect("legacy route should be repaired");
        assert_eq!(repaired_old.route_id, "claude-haiku-4-5");
        assert_eq!(
            repaired_old.label_override.as_deref(),
            Some("legacy-upstream")
        );

        let mapped = map_proxy_request_model(
            json!({"model": "claude-opus-4-8", "messages": []}),
            &provider,
        )
        .expect("map repaired route");
        assert_eq!(mapped["model"], json!("deepseek-v4-pro"));

        let legacy_mapped =
            map_proxy_request_model(json!({"model": "claude-old", "messages": []}), &provider)
                .expect("map stale profile route");
        assert_eq!(legacy_mapped["model"], json!("legacy-upstream"));
    }

    #[test]
    fn claude_desktop_proxy_strips_1m_suffix_before_route_lookup() {
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            (
                "claude-sonnet-4-6".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-sonnet".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
            (
                "claude-opus-4-8".to_string(),
                ClaudeDesktopModelRoute {
                    model: "upstream-opus".to_string(),
                    label_override: None,
                    supports_1m: Some(true),
                },
            ),
        ]);

        let mapped = map_proxy_request_model(
            json!({"model": "claude-opus-4-8[1m]", "messages": []}),
            &provider,
        )
        .expect("compact 1M suffix should map to Opus route");
        assert_eq!(mapped["model"], json!("upstream-opus"));

        let mapped = map_proxy_request_model(
            json!({"model": "claude-sonnet-4-6 [1M]", "messages": []}),
            &provider,
        )
        .expect("spaced uppercase 1M suffix should map to Sonnet route");
        assert_eq!(mapped["model"], json!("upstream-sonnet"));

        let err = map_proxy_request_model(json!({"model": "gpt-5[1m]", "messages": []}), &provider)
            .expect_err("non-Claude route should still fail after stripping 1M suffix");
        assert!(err.to_string().contains("gpt-5[1m]"));
    }

    #[test]
    fn claude_desktop_rejects_1m_suffix_as_model_id() {
        assert!(!is_claude_safe_model_id("claude-sonnet-4-6 [1m]"));
        assert!(!is_claude_safe_model_id("  claude-sonnet-4-6  [1M]  "));
        assert!(!is_claude_safe_model_id("claude-old"));
        assert!(!is_claude_safe_model_id("claude-3-5-sonnet-20241022"));
        assert!(!is_claude_safe_model_id("claude-deepseek-v4-pro"));
        assert!(!is_claude_safe_model_id("claude-gpt-5-4"));
        assert!(!is_claude_safe_model_id("claude-"));
        assert!(!is_claude_safe_model_id("anthropic/claude-"));
        assert!(!is_claude_safe_model_id("sonnet"));
        assert!(!is_claude_safe_model_id("sonnet-"));
        // 角色前缀后无实际标识的退化值必须拒绝
        assert!(!is_claude_safe_model_id("claude-sonnet-"));
        assert!(!is_claude_safe_model_id("claude-opus-"));
        assert!(!is_claude_safe_model_id("anthropic/claude-haiku-"));
        assert!(is_claude_safe_model_id("  claude-sonnet-4-6  "));
        assert!(is_claude_safe_model_id("anthropic/claude-opus-4-8"));
    }

    #[test]
    fn claude_desktop_snapshot_restore_attempts_later_files_after_first_error() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let originals = [
            (
                &paths.normal_config_path,
                br#"{"deploymentMode":"1p","normal":"old"}"#.as_slice(),
            ),
            (
                &paths.threep_config_path,
                br#"{"deploymentMode":"1p","threep":"old"}"#.as_slice(),
            ),
            (&paths.profile_path, br#"{"profile":"old"}"#.as_slice()),
            (&paths.meta_path, br#"{"appliedId":"old"}"#.as_slice()),
        ];

        for (path, content) in originals {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create snapshot parent");
            }
            fs::write(path, content).expect("write original snapshot file");
        }
        let snapshots = snapshot_files(&paths).expect("capture original files");

        for path in [
            &paths.normal_config_path,
            &paths.threep_config_path,
            &paths.profile_path,
            &paths.meta_path,
        ] {
            fs::write(path, br#"{"state":"new"}"#).expect("write target provider file");
        }

        // Make the first restore fail deterministically. The other three files
        // must still be attempted and restored to their original bytes.
        fs::remove_file(&paths.normal_config_path).expect("remove normal config");
        fs::create_dir(&paths.normal_config_path).expect("block normal config restore with dir");

        let receipt: Vec<_> = snapshots
            .into_iter()
            .map(|before| CommittedFile {
                before,
                written: Some(br#"{"state":"new"}"#.to_vec()),
            })
            .collect();
        let error = restore_snapshots(&receipt).expect_err("first file restore must fail");
        assert!(error
            .to_string()
            .contains(&paths.normal_config_path.display().to_string()));
        assert!(paths.normal_config_path.is_dir());
        assert_eq!(
            fs::read(&paths.threep_config_path).expect("read restored 3P config"),
            br#"{"deploymentMode":"1p","threep":"old"}"#
        );
        assert_eq!(
            fs::read(&paths.profile_path).expect("read restored profile"),
            br#"{"profile":"old"}"#
        );
        assert_eq!(
            fs::read(&paths.meta_path).expect("read restored metadata"),
            br#"{"appliedId":"old"}"#
        );
    }

    #[test]
    fn claude_desktop_apply_rolls_back_when_profile_write_fails() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let provider = direct_provider("direct");
        let db = test_db();

        write_json_file(
            &paths.normal_config_path,
            &json!({"deploymentMode": "1p", "normal": true}),
        )
        .expect("write normal");
        write_json_file(
            &paths.threep_config_path,
            &json!({"deploymentMode": "1p", "threep": true}),
        )
        .expect("write 3p");
        fs::write(&paths.config_library_path, "not a directory").expect("block profile parent");

        apply_provider_to_paths(&db, &provider, &paths).expect_err("apply should fail");

        let normal: Value = read_json_file(&paths.normal_config_path).expect("read normal config");
        let threep: Value = read_json_file(&paths.threep_config_path).expect("read 3p config");

        assert_eq!(normal, json!({"deploymentMode": "1p", "normal": true}));
        assert_eq!(threep, json!({"deploymentMode": "1p", "threep": true}));
        assert!(!paths.profile_path.exists());
    }

    #[test]
    fn official_preserves_unowned_enterprise_config_and_profile() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let enterprise = json!({
            "disableDeploymentModeChooser": true,
            "inferenceGatewayApiKey": "enterprise-test-key",
            "inferenceGatewayAuthScheme": "bearer",
            "inferenceGatewayBaseUrl": "https://enterprise.invalid",
            "inferenceProvider": "gateway", "other": {"keep": true}
        });
        for path in [&paths.normal_config_path, &paths.threep_config_path] {
            write_json_file(
                path,
                &json!({"deploymentMode": "3p", "enterpriseConfig": enterprise, "other": 7}),
            )
            .unwrap();
        }
        write_json_file(&paths.profile_path, &json!({"foreign": true})).unwrap();
        let profile = fs::read(&paths.profile_path).unwrap();
        // Neither a reserved filename nor an appliedId proves ownership.
        for meta in [
            json!({}),
            json!({"appliedId": PROFILE_ID, "entries": [{"id": PROFILE_ID}]}),
        ] {
            write_json_file(&paths.meta_path, &meta).unwrap();
            restore_official_at_paths(&paths).unwrap();
            assert_eq!(fs::read(&paths.profile_path).unwrap(), profile);
            for path in [&paths.normal_config_path, &paths.threep_config_path] {
                let value: Value = read_json_file(path).unwrap();
                assert_eq!(value["deploymentMode"], "1p");
                assert_eq!(value["enterpriseConfig"], enterprise);
                assert_eq!(value["other"], 7);
            }
        }
    }

    #[test]
    fn official_preserves_edited_owned_profile_and_copied_enterprise_fields() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths).unwrap();
        let mut profile: Value = read_json_file(&paths.profile_path).unwrap();
        let mut threep: Value = read_json_file(&paths.threep_config_path).unwrap();
        threep["enterpriseConfig"] = profile.clone();
        write_json_file(&paths.threep_config_path, &threep).unwrap();
        profile["inferenceGatewayApiKey"] = json!("external-new-key");
        write_json_file(&paths.profile_path, &profile).unwrap();
        restore_official_at_paths(&paths).unwrap();
        assert_eq!(
            read_json_file::<Value>(&paths.profile_path).unwrap(),
            profile
        );
        assert_eq!(
            read_json_file::<Value>(&paths.threep_config_path).unwrap()["enterpriseConfig"],
            threep["enterpriseConfig"]
        );
        assert!(read_json_file::<Value>(&paths.meta_path)
            .unwrap()
            .get(PROFILE_HASH_KEY)
            .is_none());
    }

    #[test]
    fn desktop_plan_rejects_external_edit_or_creation_before_commit() {
        for existed in [false, true] {
            let temp = TempDir::new().unwrap();
            let paths = test_paths(temp.path());
            if existed {
                write_json_file(&paths.threep_config_path, &json!({"old": true})).unwrap();
            }
            let (changes, _) = plan_desktop_config(&paths, None).unwrap();
            write_json_file(&paths.threep_config_path, &json!({"external": true})).unwrap();
            assert!(changes.commit().is_err());
            assert_eq!(
                read_json_file::<Value>(&paths.threep_config_path).unwrap(),
                json!({"external": true})
            );
            assert!(!paths.normal_config_path.exists());
            assert!(!paths.meta_path.exists());
        }
    }

    #[test]
    fn desktop_snapshot_only_restores_committed_files_and_reports_external_edits() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        write_json_file(&paths.normal_config_path, &json!({"original": true})).unwrap();
        let original = fs::read(&paths.normal_config_path).unwrap();
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths).unwrap();
        fs::write(&paths.threep_config_path, b"external-new-content").unwrap();
        let error = snapshot.restore().unwrap_err();
        assert!(error.to_string().contains("rollback conflict"));
        assert_eq!(
            fs::read(&paths.threep_config_path).unwrap(),
            b"external-new-content"
        );
        assert_eq!(fs::read(&paths.normal_config_path).unwrap(), original);
        assert!(!paths.profile_path.exists());
        assert!(!paths.meta_path.exists());
    }

    #[test]
    fn desktop_snapshot_without_commit_leaves_external_new_files_alone() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        write_json_file(&paths.profile_path, &json!({"external": true})).unwrap();
        snapshot.restore().unwrap();
        assert_eq!(
            read_json_file::<Value>(&paths.profile_path).unwrap(),
            json!({"external": true})
        );
    }

    #[test]
    fn desktop_rollback_preserves_external_recreation_after_owned_delete() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths).unwrap();
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        restore_official_at_paths(&paths).unwrap();
        assert!(!paths.profile_path.exists());
        fs::write(&paths.profile_path, b"external-recreated-profile").unwrap();
        assert!(snapshot.restore().is_err());
        assert_eq!(
            fs::read(&paths.profile_path).unwrap(),
            b"external-recreated-profile"
        );
        assert_eq!(
            read_json_file::<Value>(&paths.normal_config_path).unwrap()["deploymentMode"],
            "3p"
        );
    }

    #[test]
    fn desktop_rollback_uses_prewrite_bytes_not_stale_capture() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        write_json_file(
            &paths.normal_config_path,
            &json!({"external": "before our write"}),
        )
        .unwrap();
        let external = fs::read(&paths.normal_config_path).unwrap();
        restore_official_at_paths(&paths).unwrap();
        snapshot.restore().unwrap();
        assert_eq!(fs::read(&paths.normal_config_path).unwrap(), external);
        assert!(!paths.threep_config_path.exists());
    }

    #[test]
    fn desktop_rollback_preserves_external_deletion_of_preexisting_file() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        write_json_file(&paths.normal_config_path, &json!({"old": true})).unwrap();
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        restore_official_at_paths(&paths).unwrap();
        fs::remove_file(&paths.normal_config_path).unwrap();
        assert!(snapshot.restore().is_err());
        assert!(!paths.normal_config_path.exists());
        assert!(!paths.threep_config_path.exists());
    }

    #[test]
    fn desktop_noop_switch_consumes_snapshot_without_claiming_next_write() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        restore_official_at_paths(&paths).unwrap();
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        restore_official_at_paths(&paths).unwrap(); // no bytes changed
        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths).unwrap();
        snapshot.restore().unwrap();
        assert_eq!(
            read_json_file::<Value>(&paths.normal_config_path).unwrap()["deploymentMode"],
            "3p"
        );
    }

    #[test]
    fn desktop_snapshot_does_not_claim_a_later_switch() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let snapshot = capture_snapshot_at_paths(&paths).unwrap();
        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths).unwrap();
        restore_official_at_paths(&paths).unwrap();
        let official = fs::read(&paths.normal_config_path).unwrap();
        assert!(snapshot.restore().is_err());
        assert_eq!(fs::read(&paths.normal_config_path).unwrap(), official);
    }

    #[test]
    fn claude_desktop_recovers_empty_library_but_preserves_unknown_data() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        if let Some(parent) = paths.meta_path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&paths.meta_path, "[]").expect("write empty library");
        assert_eq!(read_json_or_empty(&paths.meta_path).unwrap(), json!({}));
        assert_eq!(fs::read_to_string(&paths.meta_path).unwrap(), "[]");

        apply_provider_to_paths(&test_db(), &direct_provider("direct"), &paths)
            .expect("recover empty meta");

        let meta: Value = read_json_file(&paths.meta_path).expect("read meta");
        assert_eq!(meta["appliedId"], json!(PROFILE_ID));
        assert!(meta["entries"].as_array().is_some());
        let db = test_db();
        for invalid in [
            r#"[{"id":"external"}]"#,
            "false",
            "{",
            r#"{"entries":{"old":1}}"#,
            r#"{"entries":null}"#,
        ] {
            fs::write(&paths.meta_path, invalid).unwrap();
            let snapshot = || {
                [
                    &paths.normal_config_path,
                    &paths.threep_config_path,
                    &paths.profile_path,
                    &paths.meta_path,
                ]
                .map(|path| fs::read(path).unwrap())
            };
            let previous = snapshot();
            assert!(read_json_or_empty(&paths.meta_path).is_err());
            assert!(apply_provider_to_paths(&db, &direct_provider("direct"), &paths).is_err());
            assert_eq!(snapshot(), previous);
            assert!(restore_official_at_paths(&paths).is_err());
            assert_eq!(snapshot(), previous);
        }
    }

    #[test]
    fn desktop_reapply_preserves_library_order_and_custom_fields() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let db = test_db();
        let first = json!({"id":"other", "color":"red"});
        let last = json!({"id":"last", "name":"Last"});
        write_json_file(
            &paths.meta_path,
            &json!({
                "entries":[first, {"id":PROFILE_ID, "name":"previous", "notes":"keep"}, last],
                "appliedId":"last", "locale":"zh"
            }),
        )
        .unwrap();
        for _ in 0..2 {
            apply_provider_to_paths(&db, &direct_provider("direct"), &paths).unwrap();
            let meta: Value = read_json_file(&paths.meta_path).unwrap();
            assert_eq!(meta["appliedId"], PROFILE_ID);
            assert_eq!(
                meta["entries"],
                json!([first, {"id":PROFILE_ID, "name":PROFILE_NAME, "notes":"keep"}, last])
            );
            assert_eq!(meta["locale"], "zh");
        }
        restore_official_at_paths(&paths).unwrap();
        let meta: Value = read_json_file(&paths.meta_path).unwrap();
        assert_eq!(meta["entries"], json!([first, last]));
        assert_eq!(meta["appliedId"], "other");
        assert_eq!(meta["locale"], "zh");
    }

    #[test]
    fn claude_desktop_restore_switches_to_1p_and_removes_cc_switch_profile() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let provider = direct_provider("direct");
        let db = test_db();

        apply_provider_to_paths(&db, &provider, &paths).expect("apply provider");
        restore_official_at_paths(&paths).expect("restore official");

        let normal: Value = read_json_file(&paths.normal_config_path).expect("read normal config");
        let threep: Value = read_json_file(&paths.threep_config_path).expect("read 3p config");
        let meta: Value = read_json_file(&paths.meta_path).expect("read meta");

        assert_eq!(normal["deploymentMode"], json!("1p"));
        assert_eq!(threep["deploymentMode"], json!("1p"));
        assert!(!paths.profile_path.exists());
        assert!(meta.get("appliedId").is_none());
        assert!(!meta["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .any(|entry| entry["id"] == json!(PROFILE_ID)));
    }

    #[test]
    fn claude_desktop_official_provider_restores_1p_mode() {
        let temp = TempDir::new().expect("tempdir");
        let paths = test_paths(temp.path());
        let direct = direct_provider("direct");
        let db = test_db();

        apply_provider_to_paths(&db, &direct, &paths).expect("apply direct provider");
        apply_provider_to_paths(&db, &official_provider(), &paths)
            .expect("restore official provider");

        let normal: Value = read_json_file(&paths.normal_config_path).expect("read normal config");
        let threep: Value = read_json_file(&paths.threep_config_path).expect("read 3p config");
        let meta: Value = read_json_file(&paths.meta_path).expect("read meta");

        assert_eq!(normal["deploymentMode"], json!("1p"));
        assert_eq!(threep["deploymentMode"], json!("1p"));
        assert!(!paths.profile_path.exists());
        assert!(meta.get("appliedId").is_none());
    }

    #[test]
    fn claude_desktop_compatibility_filters_non_direct_providers() {
        let direct = direct_provider("direct");
        assert!(is_compatible_direct_provider(&direct));

        let mut claude_official = Provider::with_id(
            "claude-official".to_string(),
            "Claude Official".to_string(),
            json!({"env": {}}),
            Some("https://www.anthropic.com/claude-code".to_string()),
        );
        claude_official.category = Some("official".to_string());
        assert!(!is_compatible_direct_provider(&claude_official));

        let mut openai_format = direct_provider("openai");
        openai_format.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        assert!(!is_compatible_direct_provider(&openai_format));

        let mut copilot = direct_provider("copilot");
        copilot.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });
        assert!(!is_compatible_direct_provider(&copilot));

        let mut full_url = direct_provider("full_url");
        full_url.meta = Some(ProviderMeta {
            is_full_url: Some(true),
            ..Default::default()
        });
        assert!(!is_compatible_direct_provider(&full_url));

        let missing_bearer = Provider::with_id(
            "x-api-key".to_string(),
            "x-api-key".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example.com",
                    "ANTHROPIC_API_KEY": "sk-ant"
                }
            }),
            None,
        );
        assert!(!is_compatible_direct_provider(&missing_bearer));
    }

    #[test]
    fn desktop_publishes_56_without_mistaking_other_minor_versions() {
        for (alias, name) in [
            (MODERN_OPUS_ROUTE_ID, "opus"),
            (CURRENT_OPUS_ROUTE_ID, "opus"),
            (PROXY_SONNET_ROUTE_ID, "sonnet"),
        ] {
            let published = format!("claude-{name}-5-6");
            for target in [
                format!("anthropic/claude-{name}-5.6[1M]"),
                format!("claude-{name}-5-6-20261221"),
            ] {
                assert_eq!(
                    point_release_client_id(alias, &target),
                    Some(published.as_str())
                );
            }
            assert_eq!(
                point_release_client_id(alias, &format!("{published}0")),
                None
            );
        }
    }

    #[test]
    fn desktop_direct_profile_expects_a_gateway_root_not_the_messages_path() {
        let db = test_db();
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        for (input, expected) in [
            ("http://127.0.0.1:18472/v1", "http://127.0.0.1:18472"),
            ("https://v1/", "https://v1"),
            ("https://v1/v1/messages/", "https://v1"),
            ("http://[::1]:8080/team/v1///", "http://[::1]:8080/team"),
            (
                "https://relay.invalid/a%2Fb/v1/messages",
                "https://relay.invalid/a%2Fb",
            ),
            (
                "https://relay.invalid/v1beta",
                "https://relay.invalid/v1beta",
            ),
            ("https://relay.invalid/v10", "https://relay.invalid/v10"),
            (
                "https://relay.invalid/v1/compat/",
                "https://relay.invalid/v1/compat",
            ),
        ] {
            let mut provider = direct_provider("direct");
            provider.settings_config["env"]["ANTHROPIC_BASE_URL"] = json!(input);
            apply_provider_to_paths(&db, &provider, &paths).unwrap();
            let meta = read_json_or_empty(&paths.meta_path).unwrap();
            let mut profile = read_json_or_empty(&paths.profile_path).unwrap();
            assert_eq!(profile["inferenceGatewayBaseUrl"], expected, "{input}");
            assert_eq!(provider.settings_config["env"]["ANTHROPIC_BASE_URL"], input);
            let issue =
                |doc: &Value| profile_issue(&db, Some(&provider), "thirdParty", &meta, doc, None);
            assert_eq!(issue(&profile), None);
            profile["inferenceGatewayBaseUrl"] = json!(format!("{expected}/v1"));
            assert_eq!(issue(&profile), Some("endpoint"));
        }
        assert!(db.get_setting(GATEWAY_TOKEN_SETTING_KEY).unwrap().is_none());
        let mut mapped = proxy_provider("proxy");
        mapped.settings_config["env"]["ANTHROPIC_BASE_URL"] = json!("https://upstream.invalid/v1");
        let profile = gateway_profile(&db, &mapped, || Ok("local".into())).unwrap();
        assert_eq!(
            profile["inferenceGatewayBaseUrl"],
            proxy_gateway_base_url_from_db(&db).unwrap()
        );
        assert_eq!(
            mapped.settings_config["env"]["ANTHROPIC_BASE_URL"],
            "https://upstream.invalid/v1"
        );
    }

    #[test]
    fn desktop_direct_invalid_urls_do_not_touch_files_or_echo_credentials() {
        let db = test_db();
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        for input in [
            "not a url",
            "/v1",
            "file:///private",
            "https:///v1",
            "https://user:secret@example.org",
            "https://example.org/v1?api_key=secret",
            "https://example.org/#secret",
            "http://host\\secret",
            "https://host/a\nb",
        ] {
            let mut provider = direct_provider("direct");
            provider.settings_config["env"]["ANTHROPIC_BASE_URL"] = json!(input);
            let err = apply_provider_to_paths(&db, &provider, &paths)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("secret"));
            assert!(!paths.normal_config_path.exists());
            assert!(!paths.threep_config_path.exists());
            assert!(!paths.profile_path.exists());
            assert!(!paths.meta_path.exists());
        }
    }

    #[test]
    fn desktop_reports_deployment_mismatches_without_provisioning_credentials() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let db = test_db();
        let provider = proxy_provider("read-only");
        assert_eq!(deployment_mode(&paths).unwrap(), "official");
        let issue = |mode, id: Option<&str>, profile: &Value, token| {
            profile_issue(
                &db,
                Some(&provider),
                mode,
                &json!({"appliedId":id}),
                profile,
                token,
            )
        };
        assert_eq!(
            issue("official", None, &json!({}), None),
            Some("deployment")
        );
        write_json_file(&paths.threep_config_path, &json!({"deploymentMode":"3p"})).unwrap();
        assert_eq!(deployment_mode(&paths).unwrap(), "unknown");
        write_json_file(&paths.normal_config_path, &json!({"deploymentMode":"3p"})).unwrap();
        assert_eq!(deployment_mode(&paths).unwrap(), "thirdParty");
        let mut profile = gateway_profile(&db, &provider, || Ok("local-only".into())).unwrap();
        assert_eq!(
            issue("thirdParty", Some("external"), &profile, None),
            Some("inactive")
        );
        assert_eq!(
            issue("thirdParty", Some(PROFILE_ID), &json!({}), None),
            Some("missing")
        );
        assert_eq!(
            issue("thirdParty", Some(PROFILE_ID), &profile, None),
            Some("auth")
        );
        let check =
            |profile: &Value| issue("thirdParty", Some(PROFILE_ID), profile, Some("local-only"));
        assert_eq!(check(&profile), None);
        profile["inferenceModels"] = json!([]);
        assert_eq!(check(&profile), Some("models"));
        profile["inferenceGatewayAuthScheme"] = json!("other");
        assert_eq!(check(&profile), Some("auth"));
        profile["inferenceGatewayBaseUrl"] = json!("https://example.invalid/?key=hidden");
        assert_eq!(check(&profile), Some("endpoint"));
        assert!(db.get_setting(GATEWAY_TOKEN_SETTING_KEY).unwrap().is_none());
        assert!(!paths.profile_path.exists());
    }

    #[test]
    fn desktop_recognizes_client_sealing_only_for_a_matching_managed_write() {
        let db = test_db();
        for provider in [proxy_provider("mapped"), direct_provider("direct")] {
            let mut doc = gateway_profile(&db, &provider, || Ok("test-only".into())).unwrap();
            let mut meta = json!({"appliedId": PROFILE_ID});
            let check = |meta: &Value, doc: &Value, token| {
                profile_issue(&db, Some(&provider), "thirdParty", meta, doc, token)
            };
            let token = Some("test-only");
            let hash = profile_hash(json_file_text(&doc).unwrap().as_bytes());
            doc["inferenceGatewayApiKey"] = json!("__sealed__:test-only-opaque");
            assert_eq!(check(&meta, &doc, token), Some("auth"));
            meta[PROFILE_HASH_KEY] = json!("invalid");
            assert_eq!(check(&meta, &doc, token), Some("auth"));
            meta[PROFILE_HASH_KEY] = json!(hash);
            assert_eq!(check(&meta, &doc, token), None);
            if provider_mode(&provider) == ClaudeDesktopMode::Proxy {
                for bad in [None, Some(""), Some("  "), Some("other")] {
                    assert_eq!(check(&meta, &doc, bad), Some("auth"));
                }
            }
            for bad in [
                json!("__sealed__:"),
                json!("__sealed__:  "),
                json!("different"),
                Value::Null,
            ] {
                let mut invalid = doc.clone();
                invalid["inferenceGatewayApiKey"] = bad;
                assert_eq!(check(&meta, &invalid, token), Some("auth"));
            }
            let mut other = meta.clone();
            other["appliedId"] = json!("another");
            assert_eq!(check(&other, &doc, token), Some("inactive"));
            doc["inferenceGatewayBaseUrl"] = json!("https://other.invalid");
            assert_eq!(check(&meta, &doc, token), Some("endpoint"));
        }
    }

    #[test]
    fn desktop_sealed_legacy_catalog_can_resume_but_still_reports_model_drift() {
        let db = test_db();
        let p = proxy_provider("mapped");
        let mut doc = gateway_profile(&db, &p, || Ok("test".into())).unwrap();
        doc["inferenceModels"] = json!(["claude-sonnet-5-5"]);
        doc["coworkEgressAllowedHosts"] = json!(["*"]);
        let hash = profile_hash(json_file_text(&doc).unwrap().as_bytes());
        let meta = json!({"appliedId":PROFILE_ID, (PROFILE_HASH_KEY):hash});
        doc["inferenceGatewayApiKey"] = json!("__sealed__:opaque");
        assert_eq!(
            profile_issue(&db, Some(&p), "thirdParty", &meta, &doc, Some("test")),
            Some("models")
        );
    }

    #[test]
    fn desktop_keeps_policy_without_copying_old_gateway_settings() {
        let temp = TempDir::new().unwrap();
        let paths = test_paths(temp.path());
        let db = test_db();
        apply_provider_to_paths(&db, &proxy_provider("m"), &paths).unwrap();
        let mut doc = read_json_or_empty(&paths.profile_path).unwrap();
        let policy = json!({"userAutoMode":true,"coworkEgressAllowedHosts":["example.org"],"inferenceTimeoutMs":1234});
        doc.as_object_mut()
            .unwrap()
            .extend(policy.as_object().unwrap().clone());
        doc["inferenceGatewayApiKey"] = json!("__sealed__:previous");
        doc["modelDiscoveryEnabled"] = json!(true);
        doc["inferenceGatewayHeaders"] = json!({"X-Test":"stale"});
        write_json_file(&paths.profile_path, &doc).unwrap();
        apply_provider_to_paths(&db, &direct_provider("d"), &paths).unwrap();
        let next = read_json_or_empty(&paths.profile_path).unwrap();
        assert_eq!(next["userAutoMode"], true);
        assert_eq!(
            next["coworkEgressAllowedHosts"],
            policy["coworkEgressAllowedHosts"]
        );
        assert!(next.get("inferenceModels").is_none());
        assert!(next.get("modelDiscoveryEnabled").is_none());
        assert!(next.get("inferenceGatewayHeaders").is_none());
        assert_eq!(next["inferenceGatewayApiKey"], "test-token");
        restore_official_at_paths(&paths).unwrap();
        assert_eq!(read_json_or_empty(&paths.profile_path).unwrap(), policy);
    }

    #[test]
    fn claude_desktop_proxy_publishes_current_haiku_and_point_releases() {
        let route = |model: &str| ClaudeDesktopModelRoute {
            model: model.to_string(),
            label_override: None,
            supports_1m: None,
        };
        let mut provider = proxy_provider("proxy-catalog");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            (
                "claude-sonnet-5".to_string(),
                route("anthropic/claude-sonnet-5-5-20261001"),
            ),
            ("claude-opus-5".to_string(), route("claude-opus-5.5")),
            ("claude-fable-5".to_string(), route("claude-fable-5.2[1M]")),
            ("claude-haiku-4-5".to_string(), route("glm-5")),
        ]);

        let names: Vec<String> = proxy_model_routes(&provider)
            .expect("routes")
            .into_iter()
            .map(|r| r.route_id)
            .collect();
        assert_eq!(
            names,
            [
                "claude-sonnet-5-5",
                "claude-opus-5-5",
                "claude-fable-5-2",
                "claude-haiku-5-5",
            ]
        );

        for (requested, expected_upstream) in [
            ("claude-opus-5-5", "claude-opus-5.5"),
            ("claude-opus-5-5-20261001[1m]", "claude-opus-5.5"),
            ("claude-sonnet-5-5", "anthropic/claude-sonnet-5-5-20261001"),
            ("claude-fable-5-2", "claude-fable-5.2[1M]"),
            ("claude-fable-5", "claude-fable-5.2[1M]"),
            ("claude-haiku-5-5", "glm-5"),
            ("claude-haiku-4-5", "glm-5"),
            ("claude-haiku-4-5-20251001", "glm-5"),
        ] {
            let mapped =
                map_proxy_request_model(json!({ "model": requested }), &provider).expect(requested);
            assert_eq!(mapped["model"], json!(expected_upstream), "{requested}");
        }

        // Legacy Claude Haiku targets stay on claude-haiku-4-5
        for old_haiku in [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "anthropic/claude-haiku-4.5",
            "claude-3-5-haiku-20241022",
        ] {
            provider
                .meta
                .as_mut()
                .expect("meta")
                .claude_desktop_model_routes = std::collections::HashMap::from([
                ("claude-sonnet-5".to_string(), route("glm-5")),
                ("claude-haiku-4-5".to_string(), route(old_haiku)),
            ]);
            let haiku = proxy_model_routes(&provider)
                .expect("routes")
                .into_iter()
                .find(|r| r.route_id.contains("haiku"))
                .expect("haiku route");
            assert_eq!(haiku.route_id, "claude-haiku-4-5", "{old_haiku}");
        }

        // Fable 5.1 maps to claude-fable-5-1, while 5.25 does not falsely match 5.2
        assert_eq!(
            point_release_client_id("claude-fable-5", "claude-fable-5.1"),
            Some("claude-fable-5-1")
        );
        assert_eq!(
            point_release_client_id("claude-fable-5", "claude-fable-5.25"),
            None
        );

        // Explicit claude-haiku-5-5 route prevents renaming claude-haiku-4-5
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            ("claude-sonnet-5".to_string(), route("glm-5")),
            ("claude-haiku-4-5".to_string(), route("glm-5")),
            ("claude-haiku-5-5".to_string(), route("minimax-m3")),
        ]);
        let names: Vec<String> = proxy_model_routes(&provider)
            .expect("routes")
            .into_iter()
            .map(|r| r.route_id)
            .collect();
        assert_eq!(
            names,
            ["claude-sonnet-5", "claude-haiku-4-5", "claude-haiku-5-5"]
        );
    }

    #[test]
    fn claude_desktop_proxy_borrowed_point_release_routes_do_not_collide() {
        let route = |model: &str| ClaudeDesktopModelRoute {
            model: model.to_string(),
            label_override: None,
            supports_1m: None,
        };
        let mut provider = proxy_provider("proxy");
        provider
            .meta
            .as_mut()
            .expect("meta")
            .claude_desktop_model_routes = std::collections::HashMap::from([
            ("claude-sonnet-5".to_string(), route("glm-5")),
            ("claude-opus-4-8".to_string(), route("glm-5.1")),
            ("claude-haiku-4-5".to_string(), route("glm-4.7-air")),
            ("legacy-a".to_string(), route("claude-fable-5.2")),
            ("legacy-b".to_string(), route("anthropic/claude-fable-5.2")),
        ]);

        let routes = proxy_model_routes(&provider).expect("routes");
        assert_eq!(routes.len(), 5, "{routes:?}");
        assert!(routes.iter().any(|r| r.route_id == "claude-fable-5-2"));
    }
}
