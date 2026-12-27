use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use crate::app_config::AppType;
use crate::error::AppError;
use crate::services::skill::{SkillStorageLocation, SyncMethod};

/// 自定义端点配置（历史兼容，实际存储在 provider.meta.custom_endpoints）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEndpoint {
    pub url: String,
    pub added_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used: Option<i64>,
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_codex_update_source() -> String {
    "auto".to_string()
}

fn default_codex_install_mode() -> String {
    "standard".to_string()
}

const CURRENT_SETTINGS_MIGRATION_VERSION: u32 = 1;

const MAX_CODEX_PORTABLE_ROOT_BYTES: usize = 4096;

fn lexical_normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn comparable_path(path: &Path) -> String {
    let mut value = lexical_normalize_path(path)
        .to_string_lossy()
        .replace('\\', "/");
    while value.len() > 1 && value.ends_with('/') {
        value.pop();
    }
    #[cfg(windows)]
    value.make_ascii_lowercase();
    value
}

fn path_within(path: &Path, root: &Path) -> bool {
    let path = comparable_path(path);
    let root = comparable_path(root);
    if path == root {
        return true;
    }

    // `str::strip_prefix("/")` returns `"child"` rather than `"/child"`.
    // Handle the POSIX root explicitly so `/tmp/...` cannot evade a root
    // overlap check by failing the separator test.
    if root == "/" {
        return path.starts_with('/');
    }

    path.strip_prefix(&root)
        .is_some_and(|remainder| remainder.starts_with('/'))
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    path_within(left, right) || path_within(right, left)
}

fn is_filesystem_root(path: &Path) -> bool {
    !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

fn validate_existing_portable_root_components(path: &Path) -> Result<(), String> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        match fs::symlink_metadata(candidate) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || is_reparse_point(&metadata) {
                    return Err(format!(
                        "Codex portable root 或其父目录不能是符号链接/junction/reparse point: {}",
                        candidate.display()
                    ));
                }
                if !metadata.is_dir() {
                    if candidate == path {
                        return Err(format!(
                            "Codex portable root 必须是目录: {}",
                            path.display()
                        ));
                    }
                    return Err(format!(
                        "Codex portable root 的父路径必须是目录: {}",
                        candidate.display()
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "无法检查 Codex portable root: {}: {error}",
                    candidate.display()
                ));
            }
        }
        current = candidate.parent();
    }
    Ok(())
}

fn protected_windows_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        [
            "WINDIR",
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "CommonProgramW6432",
            "CommonProgramFiles(x86)",
        ]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(PathBuf::from))
        .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

pub(crate) fn validate_portable_root_path(path: &Path, strict: bool) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("Codex portable root 不能为空".to_string());
    }
    if !path.is_absolute() {
        return Err(format!(
            "Codex portable root 必须是绝对路径: {}",
            path.display()
        ));
    }
    if path.to_string_lossy().len() > MAX_CODEX_PORTABLE_ROOT_BYTES {
        return Err(format!(
            "Codex portable root 路径过长（最多 {} bytes）",
            MAX_CODEX_PORTABLE_ROOT_BYTES
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "Codex portable root 不得包含 .. 路径段: {}",
            path.display()
        ));
    }

    let normalized = lexical_normalize_path(path);
    // Store packages can live on any drive, outside the known Program Files roots.
    if normalized
        .to_string_lossy()
        .split(['\\', '/'])
        .any(|component| component.eq_ignore_ascii_case("WindowsApps"))
    {
        return Err(format!(
            "Codex portable root 不能包含 WindowsApps/MSIX 路径组件，请选择可写的便携目录: {}",
            normalized.display()
        ));
    }
    if is_filesystem_root(&normalized) {
        return Err(format!(
            "Codex portable root 不能是文件系统根目录: {}",
            normalized.display()
        ));
    }

    let home = crate::config::get_home_dir();
    if comparable_path(&normalized) == comparable_path(&home) {
        return Err("Codex portable root 不能是用户主目录".to_string());
    }

    if strict {
        let config_dir = crate::config::get_app_config_dir();
        if paths_overlap(&normalized, &config_dir) {
            return Err(format!(
                "Codex portable root 不能与 Chimera++ 配置目录重叠: {}",
                config_dir.display()
            ));
        }
        let executable = std::env::current_exe().map_err(|error| {
            format!("无法确定 Chimera++ 应用目录，拒绝验证 portable root: {error}")
        })?;
        let app_dir = executable
            .parent()
            .ok_or_else(|| "无法确定 Chimera++ 应用目录，拒绝验证 portable root".to_string())?;
        if paths_overlap(&normalized, app_dir) {
            return Err(format!(
                "Codex portable root 不能与 Chimera++ 应用目录重叠: {}",
                app_dir.display()
            ));
        }
        for protected in protected_windows_roots() {
            if paths_overlap(&normalized, &protected) {
                return Err(format!(
                    "Codex portable root 不能位于 Windows 系统/Program Files 目录: {}",
                    protected.display()
                ));
            }
        }
    }

    validate_existing_portable_root_components(&normalized)?;
    Ok(normalized)
}

/// Validate a user-configured portable Codex root before it is persisted.
pub fn validate_codex_portable_root(raw: &str) -> Result<PathBuf, AppError> {
    validate_portable_root_path(Path::new(raw.trim()), true).map_err(AppError::Config)
}

/// Identify an existing Windows portable payload without modifying the installation.
pub(crate) fn detect_codex_external_portable(
    raw: &str,
) -> Result<codex_win_engine::InstalledWindowsCodex, String> {
    let root = validate_portable_root_path(Path::new(raw.trim()), false)?;
    codex_win_engine::detect_portable_install(&root).ok_or_else(|| {
        format!(
            "在 {} 找不到 Codex 便携版。请选择包含 Codex 主程序和资源的目录。",
            root.display()
        )
    })
}

/// Resolve the effective managed portable root. A configured path is never
/// silently replaced: invalid settings are returned to the caller as an error.
#[cfg(windows)]
pub fn resolve_codex_portable_root() -> Result<PathBuf, String> {
    resolve_codex_portable_root_for(get_settings().codex_portable_root.as_deref())
}

pub(crate) fn resolve_codex_portable_root_for(configured: Option<&str>) -> Result<PathBuf, String> {
    if let Some(configured) = configured {
        return validate_codex_portable_root(configured).map_err(|error| error.to_string());
    }

    if let Ok(executable) = std::env::current_exe() {
        if let Some(parent) = executable.parent() {
            let bundled = parent.join("Codex");
            match fs::symlink_metadata(&bundled) {
                Ok(_) => return validate_portable_root_path(&bundled, false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "无法检查 bundled Codex portable root: {}: {error}",
                        bundled.display()
                    ));
                }
            }
        }
    }

    if let Some(local_data) = dirs::data_local_dir() {
        return validate_portable_root_path(&local_data.join("Programs").join("Codex"), false);
    }

    validate_portable_root_path(
        &crate::config::get_app_config_dir()
            .join("codex-runtime")
            .join("portable"),
        false,
    )
}

/// 主页面显示的应用配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibleApps {
    #[serde(default = "default_false")]
    pub claude: bool,
    #[serde(
        rename = "claude-desktop",
        alias = "claudeDesktop",
        alias = "claude_desktop",
        default = "default_false"
    )]
    pub claude_desktop: bool,
    #[serde(default = "default_true")]
    pub codex: bool,
    #[serde(default = "default_false")]
    pub gemini: bool,
    #[serde(default = "default_false")]
    pub grokbuild: bool,
    #[serde(default = "default_false")]
    pub opencode: bool,
    #[serde(default)]
    pub openclaw: bool,
    #[serde(default)]
    pub hermes: bool,
    #[serde(default)]
    pub pi: bool,
    #[serde(default)]
    pub omp: bool,
    #[serde(default)]
    pub agy: bool,
    #[serde(default)]
    pub mcode: bool,
    #[serde(default)]
    pub kimi: bool,
    #[serde(default)]
    pub dsh: bool,
    #[serde(default)]
    pub copilot: bool,
    #[serde(default)]
    pub workbuddy: bool,
    #[serde(default)]
    pub codebuddy: bool,
}

impl Default for VisibleApps {
    fn default() -> Self {
        Self {
            claude: false,
            claude_desktop: false,
            codex: true,
            gemini: false,
            grokbuild: false,
            opencode: false,
            openclaw: false,
            hermes: false,
            pi: false,
            omp: false,
            agy: false,
            mcode: false,
            kimi: false,
            dsh: false,
            copilot: false,
            workbuddy: false,
            codebuddy: false,
        }
    }
}

impl VisibleApps {
    /// Check if the specified app is visible
    pub fn is_visible(&self, app: &AppType) -> bool {
        match app {
            AppType::Claude => self.claude,
            AppType::ClaudeDesktop => self.claude_desktop,
            AppType::Codex => self.codex,
            AppType::Gemini => self.gemini,
            AppType::GrokBuild => self.grokbuild,
            AppType::OpenCode => self.opencode,
            AppType::OpenClaw => self.openclaw,
            AppType::Hermes => self.hermes,
            AppType::Pi => self.pi,
            AppType::Omp => self.omp,
            AppType::Agy => self.agy,
            AppType::Mcode => self.mcode,
            AppType::Kimi => self.kimi,
            AppType::Dsh => self.dsh,
            AppType::Copilot => self.copilot,
            AppType::WorkBuddy => self.workbuddy,
            AppType::Codebuddy => self.codebuddy,
        }
    }
}

/// WebDAV 同步状态（持久化同步进度信息）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WebDavSyncStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_local_manifest_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_manifest_hash: Option<String>,
}

fn default_remote_root() -> String {
    "cc-switch-sync".to_string()
}
fn default_profile() -> String {
    "default".to_string()
}

/// WebDAV 同步设置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDavSyncSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub auto_sync: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_remote_root")]
    pub remote_root: String,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub status: WebDavSyncStatus,
}

impl Default for WebDavSyncSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_sync: false,
            base_url: String::new(),
            username: String::new(),
            password: String::new(),
            remote_root: default_remote_root(),
            profile: default_profile(),
            status: WebDavSyncStatus::default(),
        }
    }
}

impl WebDavSyncSettings {
    pub fn validate(&self) -> Result<(), crate::error::AppError> {
        if self.base_url.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "webdav.base_url.required",
                "WebDAV 地址不能为空",
                "WebDAV URL is required.",
            ));
        }
        if self.username.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "webdav.username.required",
                "WebDAV 用户名不能为空",
                "WebDAV username is required.",
            ));
        }
        Ok(())
    }

    pub fn normalize(&mut self) {
        self.base_url = self.base_url.trim().to_string();
        self.username = self.username.trim().to_string();
        self.remote_root = self.remote_root.trim().to_string();
        self.profile = self.profile.trim().to_string();
        if self.remote_root.is_empty() {
            self.remote_root = default_remote_root();
        }
        if self.profile.is_empty() {
            self.profile = default_profile();
        }
    }

    /// Returns true if all credential fields are blank (no config to persist).
    fn is_empty(&self) -> bool {
        self.base_url.is_empty() && self.username.is_empty() && self.password.is_empty()
    }
}

/// S3 同步设置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3SyncSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub auto_sync: bool,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_remote_root")]
    pub remote_root: String,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub status: WebDavSyncStatus,
}

impl Default for S3SyncSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_sync: false,
            region: String::new(),
            bucket: String::new(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            endpoint: String::new(),
            remote_root: default_remote_root(),
            profile: default_profile(),
            status: WebDavSyncStatus::default(),
        }
    }
}

impl S3SyncSettings {
    pub fn validate(&self) -> Result<(), crate::error::AppError> {
        if self.bucket.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "s3.bucket.required",
                "S3 存储桶不能为空",
                "S3 bucket is required.",
            ));
        }
        if self.region.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "s3.region.required",
                "S3 区域不能为空",
                "S3 region is required.",
            ));
        }
        if self.access_key_id.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "s3.access_key_id.required",
                "S3 Access Key ID 不能为空",
                "S3 Access Key ID is required.",
            ));
        }
        if self.secret_access_key.trim().is_empty() {
            return Err(crate::error::AppError::localized(
                "s3.secret_access_key.required",
                "S3 Secret Access Key 不能为空",
                "S3 Secret Access Key is required.",
            ));
        }
        Ok(())
    }

    pub fn normalize(&mut self) {
        self.region = self.region.trim().to_string();
        self.bucket = self.bucket.trim().to_string();
        self.access_key_id = self.access_key_id.trim().to_string();
        self.endpoint = self.endpoint.trim().to_string();
        self.remote_root = self.remote_root.trim().to_string();
        self.profile = self.profile.trim().to_string();
        if self.remote_root.is_empty() {
            self.remote_root = default_remote_root();
        }
        if self.profile.is_empty() {
            self.profile = default_profile();
        }
    }

    /// Returns true if all credential fields are blank (no config to persist).
    fn is_empty(&self) -> bool {
        self.bucket.is_empty()
            && self.region.is_empty()
            && self.access_key_id.is_empty()
            && self.secret_access_key.is_empty()
    }
}

/// 本机自动迁移状态。
///
/// 这里记录的是本机启动时执行过的一次性迁移；标记不随数据库同步。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LocalMigrations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_third_party_history_provider_bucket_v1:
        Option<CodexThirdPartyHistoryProviderBucketMigration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_provider_template_v1: Option<CodexProviderTemplateMigration>,
    /// 统一会话开关的官方历史迁移标记。开关关闭时会被清除，
    /// 这样重新开启能把"关闭期间"落入 openai 桶的官方会话补迁进来。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_official_history_unify_v1: Option<CodexOfficialHistoryUnifyMigration>,
    /// M2.0b：缺少 `visibleApps` 的老设置已显式写为仅 Codex 可见。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_apps_codex_only_v1: Option<VisibleAppsCodexOnlyMigration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisibleAppsCodexOnlyMigration {
    pub completed_at: String,
    /// `false` when `visibleApps` was already present and left untouched.
    pub wrote_visible_apps: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexThirdPartyHistoryProviderBucketMigration {
    pub completed_at: String,
    pub target_provider_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_provider_ids: Vec<String>,
    #[serde(default)]
    pub migrated_jsonl_files: usize,
    #[serde(default)]
    pub migrated_state_rows: usize,
    #[serde(default)]
    pub scanned_history_files: bool,
    /// Legacy completion markers could have skipped active history files.
    #[serde(default)]
    pub deferred_files_checked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderTemplateMigration {
    pub completed_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migrated_provider_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexOfficialHistoryUnifyMigration {
    pub completed_at: String,
    pub target_provider_id: String,
    #[serde(default)]
    pub migrated_jsonl_files: usize,
    #[serde(default)]
    pub migrated_state_rows: usize,
    /// 迁移时的规范化 Codex 目录。标记只对同一目录生效：
    /// 切换 codex_config_dir 后旧标记不会挡住新目录的迁移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_config_dir: Option<String>,
    /// Legacy completion markers may have hidden Deferred files. Revalidate once.
    #[serde(default)]
    pub deferred_files_checked: bool,
}

impl CodexOfficialHistoryUnifyMigration {
    fn covers_directory(&self, codex_dir: &str) -> bool {
        self.deferred_files_checked && self.codex_config_dir.as_deref() == Some(codex_dir)
    }
}

/// 应用设置结构
///
/// 存储设备级别设置，保存在 Chimera++ 本地配置目录，不随数据库同步。
/// 这确保了云同步场景下多设备可以独立运作。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    // ===== 设备级 UI 设置 =====
    #[serde(default = "default_show_in_tray")]
    pub show_in_tray: bool,
    #[serde(default = "default_minimize_to_tray_on_close")]
    pub minimize_to_tray_on_close: bool,
    /// Release the frontend on close when tray mode is enabled.
    #[serde(default)]
    pub lightweight_on_close: bool,
    #[serde(default)]
    pub use_app_window_controls: bool,
    /// 是否启用 Claude 插件联动
    #[serde(default)]
    pub enable_claude_plugin_integration: bool,
    /// 是否跳过 Claude Code 初次安装确认
    #[serde(default)]
    pub skip_claude_onboarding: bool,
    /// 是否开机自启（新配置默认开启，保留已有选择）
    #[serde(default = "default_true")]
    pub launch_on_startup: bool,
    /// 静默启动（程序启动时不显示主窗口，仅托盘运行）
    #[serde(default)]
    pub silent_startup: bool,
    /// 是否在主页面启用本地代理功能（默认关闭）
    #[serde(default)]
    pub enable_local_proxy: bool,
    /// User has confirmed the local proxy first-run notice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_confirmed: Option<bool>,
    /// User has confirmed the usage query first-run notice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_confirmed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_dashboard_refresh_interval_ms: Option<u32>,
    /// Whether to show the failover toggle independently on the main page
    #[serde(default)]
    pub enable_failover_toggle: bool,
    /// 是否在首页显示当前线路余额/额度（默认关闭，需用户手动开启）
    #[serde(default)]
    pub show_provider_balance: bool,
    /// Whether to show the project profile switcher on the main page header
    #[serde(default = "default_show_profile_switcher")]
    pub show_profile_switcher: bool,
    /// Keep Codex ChatGPT login material in auth.json when switching to third-party providers.
    /// Keep Codex ChatGPT login material in auth.json when switching to third-party providers.
    /// Chimera++ migrates existing profiles to this safe mode at startup while
    /// retaining the upstream opt-in setting for isolated library consumers.
    #[serde(default = "default_preserve_codex_official_auth_on_switch")]
    pub preserve_codex_official_auth_on_switch: bool,
    /// Run official Codex providers under the shared "custom" model_provider id
    /// so official sessions share one resume-history bucket with third-party
    /// providers. New installs default to enabled; an existing serialized
    /// `false` remains an explicit user opt-out.
    #[serde(default = "default_true")]
    pub unify_codex_session_history: bool,
    /// User opted in (via the enable dialog checkbox) to migrate existing
    /// official sessions ("openai" bucket) into the shared bucket. Persisted so
    /// a failed migration retries at startup; cleared when the toggle turns off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unify_codex_migrate_existing: Option<bool>,
    /// User has confirmed the failover toggle first-run notice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_confirmed: Option<bool>,
    /// User has confirmed the first-run welcome notice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run_notice_confirmed: Option<bool>,
    /// User has confirmed the common config first-run notice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_config_confirmed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,

    // ===== 主页面显示的应用 =====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_apps: Option<VisibleApps>,

    // ===== 设备级目录覆盖 =====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_config_dir: Option<String>,
    /// Codex desktop release source: `auto` or `mirror`.
    #[serde(default = "default_codex_update_source")]
    pub codex_update_source: String,
    /// Windows install strategy: `standard` or `portable`.
    #[serde(default = "default_codex_install_mode")]
    pub codex_install_mode: String,
    /// Optional path for a manager-owned portable Codex installation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_portable_root: Option<String>,
    /// User-selected existing installation, separate from the managed install destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_external_portable_root: Option<String>,
    /// Whether the UI may request an update check after startup.
    /// The backend itself never performs the network request implicitly.
    #[serde(default = "default_true")]
    pub check_codex_updates_on_start: bool,
    /// Allow a direct retry only if an automatically detected local proxy is offline.
    #[serde(default)]
    pub codex_allow_direct_fallback: bool,
    /// Whether the frontend validates the active provider after startup.
    #[serde(default = "default_true")]
    pub check_provider_status_on_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openclaw_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hermes_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omp_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsh_config_dir: Option<String>,

    // A directory chosen on this device cannot inherit a DB-only selection
    // from the old home. A new explicit local selection still takes priority.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub directory_scoped_providers: std::collections::BTreeSet<String>,

    // ===== 当前供应商 ID（设备级）=====
    /// 当前 Claude 供应商 ID（本地存储，优先于数据库 is_current）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_claude: Option<String>,
    /// 当前 Claude Desktop 供应商 ID（本地存储，优先于数据库 is_current）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_claude_desktop: Option<String>,
    /// 当前 Codex 供应商 ID（本地存储，优先于数据库 is_current）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_codex: Option<String>,
    /// 当前 Gemini 供应商 ID（本地存储，优先于数据库 is_current）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_gemini: Option<String>,
    /// 当前 Grok Build 供应商 ID（本地存储，优先于数据库 is_current）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_grokbuild: Option<String>,
    /// 当前 OpenCode 供应商 ID（本地存储，对 OpenCode 可能无意义，但保持结构一致）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_opencode: Option<String>,

    // ===== Skill 同步设置 =====
    /// Skill 同步方式：auto（默认，优先 symlink）、symlink、copy
    #[serde(default)]
    pub skill_sync_method: SyncMethod,
    /// Skill 存储位置：cc_switch（默认）或 unified（~/.agents/skills/）
    #[serde(default)]
    pub skill_storage_location: SkillStorageLocation,

    // ===== WebDAV 同步设置 =====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webdav_sync: Option<WebDavSyncSettings>,

    // ===== S3 同步设置 =====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_sync: Option<S3SyncSettings>,

    // ===== WebDAV 备份设置（旧版，保留向后兼容）=====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webdav_backup: Option<serde_json::Value>,

    // ===== 备份策略设置 =====
    /// Auto-backup interval in hours (default 24, 0 = disabled)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_interval_hours: Option<u32>,
    /// Maximum number of backup files to retain (default 10)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_retain_count: Option<u32>,

    // ===== 终端设置 =====
    /// 首选终端应用（可选，默认使用系统默认终端）
    /// - macOS: "terminal" | "iterm2" | "warp" | "alacritty" | "kitty" | "ghostty" | "wezterm" | "kaku"
    /// - Windows: "cmd" | "powershell" | "wt" (Windows Terminal)
    /// - Linux: "gnome-terminal" | "konsole" | "xfce4-terminal" | "alacritty" | "kitty" | "ghostty"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_terminal: Option<String>,

    // ===== 本机自动迁移状态 =====
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_migrations: Option<LocalMigrations>,
    /// Version of the settings migration pass applied by Chimera++.
    #[serde(default)]
    pub settings_migration_version: u32,
}

fn default_show_in_tray() -> bool {
    true
}

fn default_minimize_to_tray_on_close() -> bool {
    true
}

fn default_show_profile_switcher() -> bool {
    true
}

fn default_preserve_codex_official_auth_on_switch() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            show_in_tray: true,
            minimize_to_tray_on_close: true,
            lightweight_on_close: false,
            use_app_window_controls: false,
            enable_claude_plugin_integration: false,
            skip_claude_onboarding: false,
            launch_on_startup: true,
            silent_startup: false,
            enable_local_proxy: false,
            proxy_confirmed: None,
            usage_confirmed: None,
            usage_dashboard_refresh_interval_ms: None,
            enable_failover_toggle: false,
            show_provider_balance: false,
            show_profile_switcher: true,
            preserve_codex_official_auth_on_switch: true,
            unify_codex_session_history: true,
            unify_codex_migrate_existing: None,
            failover_confirmed: None,
            first_run_notice_confirmed: None,
            common_config_confirmed: None,
            language: None,
            visible_apps: None,
            claude_config_dir: None,
            codex_config_dir: None,
            codex_update_source: default_codex_update_source(),
            codex_install_mode: default_codex_install_mode(),
            codex_portable_root: None,
            codex_external_portable_root: None,
            check_codex_updates_on_start: true,
            codex_allow_direct_fallback: false,
            check_provider_status_on_start: true,
            gemini_config_dir: None,
            grok_config_dir: None,
            opencode_config_dir: None,
            openclaw_config_dir: None,
            hermes_config_dir: None,
            pi_config_dir: None,
            omp_config_dir: None,
            dsh_config_dir: None,

            directory_scoped_providers: Default::default(),
            current_provider_claude: None,
            current_provider_claude_desktop: None,
            current_provider_codex: None,
            current_provider_gemini: None,
            current_provider_grokbuild: None,
            current_provider_opencode: None,

            skill_sync_method: SyncMethod::default(),
            skill_storage_location: SkillStorageLocation::default(),
            webdav_sync: None,
            s3_sync: None,
            webdav_backup: None,
            backup_interval_hours: None,
            backup_retain_count: None,
            preferred_terminal: None,
            local_migrations: None,
            settings_migration_version: CURRENT_SETTINGS_MIGRATION_VERSION,
        }
    }
}

impl AppSettings {
    /// Whether the main window stays hidden at launch. Silent startup needs a
    /// tray icon to bring the window back; without one the app would run with
    /// no reachable window, so the setting is ignored in that case.
    pub fn starts_hidden(&self) -> bool {
        self.silent_startup && self.show_in_tray
    }

    fn settings_path() -> Option<PathBuf> {
        // settings.json 保留用于旧版本迁移和无数据库场景
        Some(crate::config::get_app_config_dir().join("settings.json"))
    }

    fn is_allowed_preferred_terminal(value: &str) -> bool {
        #[cfg(target_os = "windows")]
        {
            matches!(value, "cmd" | "powershell" | "wt")
        }
        #[cfg(target_os = "macos")]
        {
            matches!(
                value,
                "terminal"
                    | "iterm2"
                    | "warp"
                    | "alacritty"
                    | "kitty"
                    | "ghostty"
                    | "wezterm"
                    | "kaku"
            )
        }
        #[cfg(target_os = "linux")]
        {
            matches!(
                value,
                "gnome-terminal"
                    | "konsole"
                    | "xfce4-terminal"
                    | "mate-terminal"
                    | "lxterminal"
                    | "alacritty"
                    | "kitty"
                    | "ghostty"
            )
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = value;
            false
        }
    }

    fn normalize_paths(&mut self) {
        self.claude_config_dir = self
            .claude_config_dir
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        self.codex_config_dir = self
            .codex_config_dir
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        self.codex_portable_root = self
            .codex_portable_root
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        if !matches!(self.codex_update_source.as_str(), "auto" | "mirror") {
            self.codex_update_source = default_codex_update_source();
        }
        if !matches!(self.codex_install_mode.as_str(), "standard" | "portable") {
            self.codex_install_mode = default_codex_install_mode();
        }

        self.gemini_config_dir = self
            .gemini_config_dir
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        self.grok_config_dir = self
            .grok_config_dir
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        self.opencode_config_dir = self
            .opencode_config_dir
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        for field in [
            &mut self.openclaw_config_dir,
            &mut self.hermes_config_dir,
            &mut self.pi_config_dir,
            &mut self.omp_config_dir,
            &mut self.dsh_config_dir,
        ] {
            *field = field
                .as_ref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
        }

        self.language = self
            .language
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| matches!(*s, "en" | "zh" | "zh-TW" | "ja"))
            .map(|s| s.to_string());

        self.preferred_terminal = self
            .preferred_terminal
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| Self::is_allowed_preferred_terminal(s))
            .map(|s| s.to_string());

        if let Some(sync) = &mut self.webdav_sync {
            sync.normalize();
            if sync.is_empty() {
                self.webdav_sync = None;
            }
        }

        if let Some(s3) = &mut self.s3_sync {
            s3.normalize();
            if s3.is_empty() {
                self.s3_sync = None;
            }
        }
    }

    fn load_from_file() -> Self {
        let Some(path) = Self::settings_path() else {
            return Self::default();
        };
        Self::load_from_path(&path)
    }

    /// Read `settings.json` tolerantly. A file that is unreadable or only
    /// partly understood is copied to `settings.json.broken-<time>.bak` first;
    /// if that copy fails, saving is refused until it succeeds (see
    /// [`ensure_settings_file_backed_up`]) so defaults never replace the
    /// user's file.
    // Adapted from farion1231/cc-switch 8a06838d
    fn load_from_path(path: &Path) -> Self {
        let content = match read_settings_text(path) {
            Ok(Some(content)) => content,
            Ok(None) => {
                forget_unbacked_settings_file(path);
                return Self::default();
            }
            Err(err) => {
                log::warn!(
                    "读取设置文件失败，将使用默认设置。路径: {}, 错误: {}",
                    path.display(),
                    err
                );
                protect_settings_file(path);
                return Self::default();
            }
        };
        let (mut settings, complete) = parse_settings_text(&content);
        if complete {
            forget_unbacked_settings_file(path);
        } else {
            log::warn!(
                "设置文件未能完整解析，已保留可识别的字段。路径: {}",
                path.display()
            );
            protect_settings_file(path);
        }
        settings.normalize_paths();
        settings
    }
}

const SETTINGS_READ_ATTEMPTS: usize = 3;
const SETTINGS_READ_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// Settings files whose original content was not fully loaded and could not
/// be backed up yet. Keyed by path so independent files never block each other.
static UNBACKED_SETTINGS_FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn unbacked_settings_files() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    UNBACKED_SETTINGS_FILES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn forget_unbacked_settings_file(path: &Path) {
    unbacked_settings_files().retain(|pending| pending != path);
}

/// `Ok(None)` when the file does not exist. Transient errors (a sharing
/// violation while an editor or antivirus holds the file) are retried briefly.
fn read_settings_text(path: &Path) -> std::io::Result<Option<String>> {
    let mut attempt = 1;
    loop {
        match crate::security_limits::read_to_string_limited(
            path,
            crate::security_limits::MAX_CONFIG_FILE_BYTES,
        ) {
            Ok(content) => return Ok(Some(content)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err)
                if err.kind() != std::io::ErrorKind::InvalidData
                    && attempt < SETTINGS_READ_ATTEMPTS =>
            {
                log::debug!("读取设置文件失败，稍后重试: {err}");
                attempt += 1;
                std::thread::sleep(SETTINGS_READ_RETRY_DELAY);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Parse settings text: strip a UTF-8 BOM, take only the first JSON value,
/// and when the whole object does not deserialize keep every top-level field
/// that still does. The flag is false when anything was dropped or ignored.
fn parse_settings_text(content: &str) -> (AppSettings, bool) {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    if text.trim().is_empty() {
        // Nothing left to protect.
        return (AppSettings::default(), true);
    }
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    let raw = match stream.next() {
        Some(Ok(raw)) => raw,
        Some(Err(err)) => {
            log::warn!("解析设置文件失败，将使用默认设置: {err}");
            return (AppSettings::default(), false);
        }
        None => return (AppSettings::default(), true),
    };
    let trailing = !text[stream.byte_offset()..].trim().is_empty();
    let serde_json::Value::Object(fields) = raw else {
        log::warn!("设置文件不是 JSON 对象，将使用默认设置");
        return (AppSettings::default(), false);
    };

    let finish = |mut settings: AppSettings,
                  fields: &serde_json::Map<String, serde_json::Value>| {
        if !fields.contains_key("unifyCodexSessionHistory") {
            settings.unify_codex_session_history = true;
        }
        settings.settings_migration_version =
            CURRENT_SETTINGS_MIGRATION_VERSION.max(settings.settings_migration_version);
        settings
    };

    match serde_json::from_value::<AppSettings>(serde_json::Value::Object(fields.clone())) {
        Ok(settings) => (finish(settings, &fields), !trailing),
        Err(err) => {
            let mut kept = serde_json::Map::new();
            let mut dropped = Vec::new();
            for (key, value) in fields {
                let mut candidate = kept.clone();
                candidate.insert(key.clone(), value.clone());
                if serde_json::from_value::<AppSettings>(serde_json::Value::Object(candidate))
                    .is_ok()
                {
                    kept.insert(key, value);
                } else {
                    dropped.push(key);
                }
            }
            log::warn!("设置文件部分字段无效，已忽略 {dropped:?}: {err}");
            let settings =
                serde_json::from_value::<AppSettings>(serde_json::Value::Object(kept.clone()))
                    .unwrap_or_default();
            (finish(settings, &kept), false)
        }
    }
}

/// Copy `path` to `<name>.broken-<time>.bak` next to it, never overwriting an
/// earlier backup. `Ok(None)` when the file no longer exists.
fn backup_settings_file(path: &Path) -> std::io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string());
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut target = path.with_file_name(format!("{name}.broken-{stamp}.bak"));
    let mut suffix = 1;
    while fs::symlink_metadata(&target).is_ok() {
        suffix += 1;
        target = path.with_file_name(format!("{name}.broken-{stamp}-{suffix}.bak"));
    }
    fs::copy(path, &target)?;
    Ok(Some(target))
}

fn protect_settings_file(path: &Path) {
    match backup_settings_file(path) {
        Ok(Some(backup)) => {
            log::warn!("已备份原设置文件: {}", backup.display());
            forget_unbacked_settings_file(path);
        }
        Ok(None) => forget_unbacked_settings_file(path),
        Err(err) => {
            log::error!(
                "备份设置文件失败，保存设置将被拒绝以免覆盖原文件。路径: {}, 错误: {}",
                path.display(),
                err
            );
            let mut pending = unbacked_settings_files();
            if !pending.iter().any(|existing| existing == path) {
                pending.push(path.to_path_buf());
            }
        }
    }
}

/// Refuse to overwrite a settings file whose content was not fully loaded
/// until a backup of it exists. The backup is retried on every save.
fn ensure_settings_file_backed_up(path: &Path) -> Result<(), AppError> {
    let mut pending = unbacked_settings_files();
    if !pending.iter().any(|existing| existing == path) {
        return Ok(());
    }
    match backup_settings_file(path) {
        Ok(backup) => {
            if let Some(backup) = backup {
                log::warn!("已备份原设置文件: {}", backup.display());
            }
            pending.retain(|existing| existing != path);
            Ok(())
        }
        Err(err) => Err(AppError::Config(format!(
            "设置文件未能完整读取且备份失败，为避免覆盖原文件已取消保存: {} ({err})",
            path.display()
        ))),
    }
}

fn save_settings_file(settings: &AppSettings) -> Result<(), AppError> {
    let Some(path) = AppSettings::settings_path() else {
        return Err(AppError::Config("无法获取用户主目录".to_string()));
    };
    save_settings_to_path(settings, &path)
}

fn save_settings_to_path(settings: &AppSettings, path: &Path) -> Result<(), AppError> {
    ensure_settings_file_backed_up(path)?;
    let mut normalized = settings.clone();
    normalized.normalize_paths();

    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| AppError::JsonSerialize { source: e })?;
    crate::config::atomic_write(path, json.as_bytes())?;

    Ok(())
}

static SETTINGS_STORE: OnceLock<RwLock<AppSettings>> = OnceLock::new();

fn settings_store() -> &'static RwLock<AppSettings> {
    SETTINGS_STORE.get_or_init(|| RwLock::new(AppSettings::load_from_file()))
}

pub(crate) fn resolve_override_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(stripped) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    } else if let Some(stripped) = raw.strip_prefix("~\\") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }

    PathBuf::from(raw)
}

pub fn get_settings() -> AppSettings {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .clone()
}

pub fn get_settings_for_frontend() -> AppSettings {
    let mut settings = get_settings();
    if let Some(sync) = &mut settings.webdav_sync {
        sync.password.clear();
    }
    if let Some(s3) = &mut settings.s3_sync {
        s3.secret_access_key.clear();
    }
    settings.webdav_backup = None;
    settings.directory_scoped_providers.clear();
    settings
}

/// Wholesale settings replacement. Production writers that touch specific
/// fields must use [`mutate_settings`] (read-merge-write under one lock)
/// instead — a snapshot swap discards concurrent writers by design and is
/// only appropriate when the caller genuinely owns the entire value (tests,
/// full-file reload). Implemented on top of `mutate_settings` so even a
/// wholesale replacement takes the same write lock for its disk write:
/// previously this wrote the file *before* locking, so an interleaved
/// `mutate_settings` could leave disk and memory with different winners.
pub fn update_settings(new_settings: AppSettings) -> Result<(), AppError> {
    mutate_settings(|current| *current = new_settings)
}

pub(crate) fn mutate_settings<F>(mutator: F) -> Result<(), AppError>
where
    F: FnOnce(&mut AppSettings),
{
    let mut guard = settings_store().write().unwrap_or_else(|e| {
        log::warn!("设置锁已毒化，使用恢复值: {e}");
        e.into_inner()
    });
    let mut next = guard.clone();
    mutator(&mut next);
    next.normalize_paths();
    // Validate the portable root only when this write actually changes it.
    // Re-validating the already-stored value on every save means a root that
    // has become environmentally invalid AFTER being accepted (drive
    // unplugged, permissions changed, app relocated) would veto every
    // unrelated settings write — tray provider switches, sync-status
    // updates — with a confusing portable-root error. Consumers of the root
    // (`resolve_codex_portable_root`, called by every install path) still
    // re-validate at use time, so a stale-invalid root is caught where it
    // actually matters.
    if next.codex_portable_root != guard.codex_portable_root {
        if let Some(root) = next.codex_portable_root.as_deref() {
            validate_codex_portable_root(root)?;
        }
    }
    save_settings_file(&next)?;
    *guard = next;
    Ok(())
}

pub fn is_codex_third_party_history_provider_bucket_migrated() -> bool {
    get_settings()
        .local_migrations
        .as_ref()
        .and_then(|migrations| {
            migrations
                .codex_third_party_history_provider_bucket_v1
                .as_ref()
        })
        .is_some_and(|m| m.scanned_history_files && m.deferred_files_checked)
}

pub fn mark_codex_third_party_history_provider_bucket_migrated(
    migration: CodexThirdPartyHistoryProviderBucketMigration,
) -> Result<(), AppError> {
    mutate_settings(|settings| {
        let migrations = settings
            .local_migrations
            .get_or_insert_with(Default::default);
        migrations.codex_third_party_history_provider_bucket_v1 = Some(migration);
    })
}

/// M2.0b: before v2.8.0 a missing `visibleApps` key meant "use the serde
/// defaults", which showed Claude Desktop. Pin such settings explicitly to
/// Codex-only once, so later default changes or unlocking `multi_tool` never
/// make tools appear on their own. Settings that already store the key are
/// left alone. Returns whether this call recorded the migration.
fn apply_visible_apps_codex_only_migration(settings: &mut AppSettings, completed_at: &str) -> bool {
    if settings
        .local_migrations
        .as_ref()
        .is_some_and(|migrations| migrations.visible_apps_codex_only_v1.is_some())
    {
        return false;
    }
    let wrote_visible_apps = settings.visible_apps.is_none();
    if wrote_visible_apps {
        settings.visible_apps = Some(VisibleApps::default());
    }
    settings
        .local_migrations
        .get_or_insert_with(Default::default)
        .visible_apps_codex_only_v1 = Some(VisibleAppsCodexOnlyMigration {
        completed_at: completed_at.to_string(),
        wrote_visible_apps,
    });
    true
}

/// Startup entry point for [`apply_visible_apps_codex_only_migration`]; the
/// check and the write happen under the settings write lock, so it is
/// idempotent and never rewrites the file once the marker exists.
pub fn migrate_visible_apps_to_codex_only() -> Result<bool, AppError> {
    if get_settings()
        .local_migrations
        .as_ref()
        .is_some_and(|migrations| migrations.visible_apps_codex_only_v1.is_some())
    {
        return Ok(false);
    }
    let completed_at = chrono::Utc::now().to_rfc3339();
    let mut applied = false;
    mutate_settings(|settings| {
        applied = apply_visible_apps_codex_only_migration(settings, &completed_at);
    })?;
    Ok(applied)
}

pub fn is_codex_provider_template_migrated() -> bool {
    get_settings()
        .local_migrations
        .as_ref()
        .and_then(|migrations| migrations.codex_provider_template_v1.as_ref())
        .is_some()
}

pub fn mark_codex_provider_template_migrated(
    migration: CodexProviderTemplateMigration,
) -> Result<(), AppError> {
    mutate_settings(|settings| {
        let migrations = settings
            .local_migrations
            .get_or_insert_with(Default::default);
        migrations.codex_provider_template_v1 = Some(migration);
    })
}

/// 统一会话迁移标记是否覆盖指定目录。标记里没记目录（不应出现的旧格式）
/// 视为不匹配——重跑迁移是幂等的，宁可重迁也不漏迁。
pub fn is_codex_official_history_unify_migrated_for_dir(codex_dir: &str) -> bool {
    get_settings()
        .local_migrations
        .as_ref()
        .and_then(|migrations| migrations.codex_official_history_unify_v1.as_ref())
        .is_some_and(|migration| migration.covers_directory(codex_dir))
}

/// 条件写入迁移完成标记：仅当此刻开关仍开启且迁移意愿仍在时才写。
/// 检查与写入在 settings 写锁内原子完成，与关闭开关路径
/// （`update_settings` / 清标记）串行，消除"迁移线程复查开关后、写标记前
/// 用户恰好关闭开关"的竞态窗口。返回是否实际写入。
pub fn mark_codex_official_history_unify_migrated_if_enabled(
    migration: CodexOfficialHistoryUnifyMigration,
) -> Result<bool, AppError> {
    let mut written = false;
    mutate_settings(|settings| {
        if settings.unify_codex_session_history
            && settings.unify_codex_migrate_existing.unwrap_or(false)
        {
            settings
                .local_migrations
                .get_or_insert_with(Default::default)
                .codex_official_history_unify_v1 = Some(migration);
            written = true;
        }
    })?;
    Ok(written)
}

pub fn clear_codex_official_history_unify_migration() -> Result<(), AppError> {
    mutate_settings(|settings| {
        if let Some(migrations) = settings.local_migrations.as_mut() {
            migrations.codex_official_history_unify_v1 = None;
        }
    })
}

pub fn unify_codex_migrate_existing_requested() -> bool {
    get_settings().unify_codex_migrate_existing.unwrap_or(false)
}

pub fn clear_codex_unify_migrate_existing() -> Result<(), AppError> {
    mutate_settings(|settings| {
        settings.unify_codex_migrate_existing = None;
    })
}

/// 从文件重新加载设置到内存缓存
/// 用于导入配置等场景，确保内存缓存与文件同步
pub fn reload_settings() -> Result<(), AppError> {
    // Read the file *inside* the write lock: reading first and locking
    // second leaves a window where a concurrent `mutate_settings` commits
    // (file + memory) between our read and our swap, and the swap would
    // then silently roll memory back to the pre-write file snapshot.
    let mut guard = settings_store().write().unwrap_or_else(|e| {
        log::warn!("设置锁已毒化，使用恢复值: {e}");
        e.into_inner()
    });
    *guard = AppSettings::load_from_file();
    Ok(())
}

pub fn get_claude_override_dir() -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    settings
        .claude_config_dir
        .as_ref()
        .map(|p| resolve_override_path(p))
}

pub fn get_codex_override_dir() -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    settings
        .codex_config_dir
        .as_ref()
        .map(|p| resolve_override_path(p))
}

pub fn get_gemini_override_dir() -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    settings
        .gemini_config_dir
        .as_ref()
        .map(|p| resolve_override_path(p))
}

pub fn get_grok_override_dir() -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    settings
        .grok_config_dir
        .as_ref()
        .map(|p| resolve_override_path(p))
}

pub fn get_opencode_override_dir() -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    settings
        .opencode_config_dir
        .as_ref()
        .map(|p| resolve_override_path(p))
}

pub fn get_override_dir(app: &AppType) -> Option<PathBuf> {
    let settings = settings_store().read().ok()?;
    let dir = match app {
        AppType::Claude => &settings.claude_config_dir,
        AppType::Codex => &settings.codex_config_dir,
        AppType::Gemini => &settings.gemini_config_dir,
        AppType::GrokBuild => &settings.grok_config_dir,
        AppType::OpenCode => &settings.opencode_config_dir,
        AppType::OpenClaw => &settings.openclaw_config_dir,
        AppType::Hermes => &settings.hermes_config_dir,
        AppType::Pi => &settings.pi_config_dir,
        AppType::Omp => &settings.omp_config_dir,
        AppType::Dsh => &settings.dsh_config_dir,
        AppType::ClaudeDesktop
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Agy
        | AppType::Copilot
        | AppType::Codebuddy
        | AppType::WorkBuddy => return None,
    };
    dir.as_deref().map(resolve_override_path)
}

pub fn preserve_codex_official_auth_on_switch() -> bool {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .preserve_codex_official_auth_on_switch
}

pub fn unify_codex_session_history() -> bool {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .unify_codex_session_history
}

// ===== 当前供应商管理函数 =====

/// Change the directory and detach the old selection in ONE local settings
/// write. Never clear the database selection shared with other devices.
pub(crate) fn detach_directory_selection(settings: &mut AppSettings, app: &AppType) {
    match app {
        AppType::Claude => settings.current_provider_claude = None,
        AppType::Codex => settings.current_provider_codex = None,
        AppType::Gemini => settings.current_provider_gemini = None,
        AppType::GrokBuild => settings.current_provider_grokbuild = None,
        _ => return,
    }
    settings
        .directory_scoped_providers
        .insert(app.as_str().into());
}

/// 获取指定应用类型的当前供应商 ID（从本地 settings 读取）
///
/// 这是设备级别的设置，不随数据库同步。
/// 如果本地没有设置，调用者应该 fallback 到数据库的 `is_current` 字段。
pub fn get_current_provider(app_type: &AppType) -> Option<String> {
    let settings = settings_store().read().ok()?;
    match app_type {
        AppType::Claude => settings.current_provider_claude.clone(),
        AppType::ClaudeDesktop => settings.current_provider_claude_desktop.clone(),
        AppType::Codex => settings.current_provider_codex.clone(),
        AppType::Gemini => settings.current_provider_gemini.clone(),
        AppType::GrokBuild => settings.current_provider_grokbuild.clone(),
        AppType::OpenCode => settings.current_provider_opencode.clone(),

        // Additive / launch-based tools: no single local current_provider override.
        AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::Agy
        | AppType::Omp
        | AppType::Copilot
        | AppType::WorkBuddy
        | AppType::Codebuddy => None,
    }
}

/// 设置指定应用类型的当前供应商 ID（保存到本地 settings）
///
/// 这是设备级别的设置，不随数据库同步。
/// 传入 `None` 会清除当前供应商设置。
pub fn set_current_provider(app_type: &AppType, id: Option<&str>) -> Result<(), AppError> {
    let id_owned = id.map(|s| s.to_string());
    mutate_settings(|settings| match app_type {
        AppType::Claude => settings.current_provider_claude = id_owned.clone(),
        AppType::ClaudeDesktop => settings.current_provider_claude_desktop = id_owned.clone(),
        AppType::Codex => settings.current_provider_codex = id_owned.clone(),
        AppType::Gemini => settings.current_provider_gemini = id_owned.clone(),
        AppType::GrokBuild => settings.current_provider_grokbuild = id_owned.clone(),
        AppType::OpenCode => settings.current_provider_opencode = id_owned.clone(),

        AppType::OpenClaw
        | AppType::Hermes
        | AppType::Pi
        | AppType::Mcode
        | AppType::Kimi
        | AppType::Dsh
        | AppType::Agy
        | AppType::Omp
        | AppType::Copilot
        | AppType::WorkBuddy
        | AppType::Codebuddy => {}
    })
}

/// 获取有效的当前供应商 ID（验证存在性）
///
/// 逻辑：
/// 1. 从本地 settings 读取当前供应商 ID
/// 2. 验证该 ID 在数据库中存在
/// 3. 如果不存在则清理本地 settings，fallback 到数据库的 is_current
///
/// 这确保了返回的 ID 一定是有效的（在数据库中存在）。
/// 多设备云同步场景下，配置导入后本地 ID 可能失效，此函数会自动修复。
pub fn get_effective_current_provider(
    db: &crate::database::Database,
    app_type: &AppType,
) -> Result<Option<String>, AppError> {
    // 1. 从本地 settings 读取
    if let Some(local_id) = get_current_provider(app_type) {
        // 2. 验证该 ID 在数据库中存在
        if db.provider_exists(app_type.as_str(), &local_id)? {
            // An unreadable row is still selected. Operations requiring its
            // configuration use the strict targeted read and surface the error.
            return Ok(Some(local_id));
        }

        // 3. 不存在，清理本地 settings
        log::warn!(
            "本地 settings 中的供应商 {} ({}) 在数据库中不存在，将清理并 fallback 到数据库",
            local_id,
            app_type.as_str()
        );
        let _ = set_current_provider(app_type, None);
    }

    // Local ownership does not follow a directory override. In particular
    // the first switch must not backfill a new file into the old provider.
    if settings_store()
        .read()
        .map_err(|_| AppError::Message("无法核对本机配置目录归属".into()))?
        .directory_scoped_providers
        .contains(app_type.as_str())
    {
        return Ok(None);
    }
    db.get_current_provider(app_type.as_str())
}

// ===== Skill 同步方式管理函数 =====

/// 获取 Skill 同步方式配置
pub fn get_skill_sync_method() -> SyncMethod {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .skill_sync_method
}

// ===== Skill 存储位置管理函数 =====

/// 获取 Skill 存储位置配置
pub fn get_skill_storage_location() -> SkillStorageLocation {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .skill_storage_location
}

/// 设置 Skill 存储位置
pub fn set_skill_storage_location(location: SkillStorageLocation) -> Result<(), AppError> {
    mutate_settings(|s| {
        s.skill_storage_location = location;
    })
}

// ===== 备份策略管理函数 =====

/// Get the effective auto-backup interval in hours (default 24)
pub fn effective_backup_interval_hours() -> u32 {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .backup_interval_hours
        .unwrap_or(24)
}

/// Get the effective backup retain count (default 10, minimum 1)
pub fn effective_backup_retain_count() -> usize {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .backup_retain_count
        .map(|n| (n as usize).max(1))
        .unwrap_or(10)
}

// ===== 终端设置管理函数 =====

/// 获取首选终端应用
pub fn get_preferred_terminal() -> Option<String> {
    settings_store()
        .read()
        .unwrap_or_else(|e| {
            log::warn!("设置锁已毒化，使用恢复值: {e}");
            e.into_inner()
        })
        .preferred_terminal
        .clone()
}

// ===== WebDAV 同步设置管理函数 =====

/// 获取 WebDAV 同步设置
pub fn get_webdav_sync_settings() -> Option<WebDavSyncSettings> {
    settings_store().read().ok()?.webdav_sync.clone()
}

/// 保存 WebDAV 同步设置
pub fn set_webdav_sync_settings(settings: Option<WebDavSyncSettings>) -> Result<(), AppError> {
    mutate_settings(|current| {
        current.webdav_sync = settings;
    })
}

/// 仅更新 WebDAV 同步状态，避免覆写 credentials/root/profile 等字段
pub fn update_webdav_sync_status(status: WebDavSyncStatus) -> Result<(), AppError> {
    mutate_settings(|current| {
        if let Some(sync) = current.webdav_sync.as_mut() {
            sync.status = status;
        }
    })
}

// ===== S3 同步设置管理函数 =====

pub fn get_s3_sync_settings() -> Option<S3SyncSettings> {
    settings_store().read().ok()?.s3_sync.clone()
}

pub fn set_s3_sync_settings(settings: Option<S3SyncSettings>) -> Result<(), AppError> {
    mutate_settings(|current| {
        current.s3_sync = settings;
    })
}

pub fn update_s3_sync_status(status: WebDavSyncStatus) -> Result<(), AppError> {
    mutate_settings(|current| {
        if let Some(s3) = current.s3_sync.as_mut() {
            s3.status = status;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_root_rejects_windowsapps_components_in_all_modes() {
        let temp = tempfile::tempdir().unwrap();
        for relative in [
            "WindowsApps",
            "windowsapps/Codex",
            "store/WiNdOwSaPpS/Codex",
        ] {
            for strict in [false, true] {
                let error = validate_portable_root_path(&temp.path().join(relative), strict)
                    .expect_err("WindowsApps must never be a portable root");
                assert!(error.contains("WindowsApps/MSIX"), "{error}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn portable_root_rejects_cross_drive_and_unc_windowsapps() {
        for raw in [
            r"D:\WindowsApps\OpenAI.Codex",
            r"E:\store\wInDoWsApPs\Codex",
            r"F:/WindowsApps/Codex",
            r"G:\store/WindowsApps\Codex",
            r"\\?\D:\WindowsApps\Codex",
            r"\\server\share\WindowsApps\Codex",
            r"\\?\UNC\server\share\WindowsApps\Codex",
        ] {
            for strict in [false, true] {
                let error = validate_portable_root_path(Path::new(raw), strict)
                    .expect_err("cross-drive and UNC Store packages must be rejected");
                assert!(error.contains("WindowsApps/MSIX"), "{raw}: {error}");
            }
        }
    }

    #[test]
    fn portable_root_allows_windowsapps_substrings() {
        let temp = tempfile::tempdir().unwrap();
        // macOS temp paths can start at /var, itself a symlink to /private/var.
        #[cfg(windows)]
        let root = temp.path().to_path_buf();
        #[cfg(not(windows))]
        let root = std::fs::canonicalize(temp.path()).unwrap();
        for relative in ["WindowsApps-backup/Codex", "MyWindowsApps/Codex", "Codex"] {
            let path = root.join(relative);
            assert_eq!(
                validate_portable_root_path(&path, false).unwrap(),
                lexical_normalize_path(&path)
            );
        }
    }

    #[test]
    fn startup_defaults_enabled_but_preserves_explicit_false() {
        assert!(AppSettings::default().launch_on_startup);
        let mut value = serde_json::to_value(AppSettings::default()).unwrap();
        value.as_object_mut().unwrap().remove("launchOnStartup");
        assert!(
            serde_json::from_value::<AppSettings>(value.clone())
                .unwrap()
                .launch_on_startup
        );
        value["launchOnStartup"] = serde_json::json!(false);
        assert!(
            !serde_json::from_value::<AppSettings>(value)
                .unwrap()
                .launch_on_startup
        );
    }

    fn backups_in(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("settings.json.broken-") && name.ends_with(".bak")
                    })
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn settings_with_utf8_bom_load_completely_without_backup() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, "\u{feff}{\"language\":\"zh\",\"showInTray\":false}").unwrap();

        let settings = AppSettings::load_from_path(&path);

        assert_eq!(settings.language.as_deref(), Some("zh"));
        assert!(!settings.show_in_tray);
        assert!(backups_in(temp.path()).is_empty());
    }

    #[test]
    fn settings_with_trailing_bytes_keep_the_first_object_and_back_up() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let original = "{\"language\":\"zh\",\"showInTray\":false}\n}\"stale\": true}";
        fs::write(&path, original).unwrap();

        let settings = AppSettings::load_from_path(&path);

        assert_eq!(settings.language.as_deref(), Some("zh"));
        assert!(!settings.show_in_tray);
        let backups = backups_in(temp.path());
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), original);
    }

    #[test]
    fn settings_with_one_invalid_field_keep_the_other_fields() {
        let (settings, complete) = parse_settings_text(
            r#"{"language":"zh","showInTray":"not-a-bool","currentProviderCodex":"line-a"}"#,
        );
        assert!(!complete);
        assert_eq!(settings.language.as_deref(), Some("zh"));
        assert_eq!(settings.current_provider_codex.as_deref(), Some("line-a"));
        // The invalid field falls back to its serde default.
        assert!(settings.show_in_tray);
        // Missing keys keep their load-time defaults.
        assert!(settings.unify_codex_session_history);
    }

    #[test]
    fn valid_settings_parse_completely() {
        let (settings, complete) =
            parse_settings_text(r#"{"language":"zh","unifyCodexSessionHistory":false}"#);
        assert!(complete);
        assert!(!settings.unify_codex_session_history);
        assert_eq!(
            settings.settings_migration_version,
            CURRENT_SETTINGS_MIGRATION_VERSION
        );
        let (_, empty_complete) = parse_settings_text("  \n");
        assert!(empty_complete);
        let (_, garbage_complete) = parse_settings_text("{\"language\":");
        assert!(!garbage_complete);
    }

    #[test]
    fn unreadable_settings_without_backup_refuse_to_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        // A directory can be neither read as settings nor copied as a backup.
        fs::create_dir(&path).unwrap();

        let settings = AppSettings::load_from_path(&path);
        assert!(settings.show_in_tray, "defaults are used in memory");
        assert!(save_settings_to_path(&settings, &path).is_err());
        assert!(path.is_dir(), "the unreadable entry is left alone");

        // Once the entry is gone there is nothing left to protect.
        fs::remove_dir(&path).unwrap();
        save_settings_to_path(&settings, &path).expect("save after the entry is gone");
        assert!(path.is_file());
        assert!(backups_in(temp.path()).is_empty());
    }

    #[test]
    fn failed_backup_is_retried_before_the_next_save() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::create_dir(&path).unwrap();
        let _ = AppSettings::load_from_path(&path);

        // The entry becomes a readable file again: the next save backs it up
        // before replacing it.
        fs::remove_dir(&path).unwrap();
        fs::write(&path, "{\"language\":\"zh\"").unwrap();
        save_settings_to_path(&AppSettings::default(), &path).expect("backup then save");

        let backups = backups_in(temp.path());
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read_to_string(&backups[0]).unwrap(),
            "{\"language\":\"zh\""
        );
    }

    #[test]
    fn silent_startup_is_ignored_without_a_tray_icon() {
        let mut settings = AppSettings::default();
        assert!(!settings.starts_hidden());
        settings.silent_startup = true;
        assert!(settings.starts_hidden());
        // No tray icon means no way to reopen the window: show it instead.
        settings.show_in_tray = false;
        assert!(!settings.starts_hidden());
    }

    use crate::app_config::AppType;

    #[test]
    fn visible_apps_old_settings_default_claude_desktop_hidden() {
        let visible: VisibleApps = serde_json::from_value(serde_json::json!({
            "claude": true, "codex": true, "gemini": true, "opencode": true,
            "pi": true
        }))
        .expect("visible apps");
        assert!(!visible.is_visible(&AppType::ClaudeDesktop));
        assert!(!visible.omp);
        let empty: VisibleApps = serde_json::from_value(serde_json::json!({})).unwrap();
        let visible_apps: Vec<_> = AppType::all().filter(|app| empty.is_visible(app)).collect();
        assert_eq!(visible_apps, vec![AppType::Codex]);
        assert!(!empty.omp);
        assert!(!VisibleApps::default().omp);
    }

    #[test]
    fn visible_apps_accepts_claude_desktop_aliases() {
        for key in ["claude-desktop", "claudeDesktop", "claude_desktop"] {
            for enabled in [false, true] {
                let visible: VisibleApps =
                    serde_json::from_value(serde_json::json!({ (key): enabled })).unwrap();
                assert_eq!(visible.is_visible(&AppType::ClaudeDesktop), enabled);
                let saved = serde_json::to_value(visible).unwrap();
                assert_eq!(saved["claude-desktop"], enabled);
                assert!(saved.get("claudeDesktop").is_none());
                assert!(saved.get("claude_desktop").is_none());
            }
        }
    }

    #[test]
    fn omp_visibility_round_trips_independently_of_pi() {
        for pi in [false, true] {
            for omp in [false, true] {
                let settings: AppSettings = serde_json::from_value(serde_json::json!({
                    "visibleApps": { "pi": pi, "omp": omp }
                }))
                .unwrap();
                let saved = serde_json::to_value(&settings).unwrap();
                assert_eq!(saved["visibleApps"]["omp"], omp);
                let restored: AppSettings = serde_json::from_value(saved).unwrap();
                let visible = restored.visible_apps.unwrap();
                assert_eq!(visible.omp, omp);
                assert_eq!(visible.is_visible(&AppType::Pi), pi);
            }
        }
    }

    #[test]
    fn visible_apps_migration_pins_missing_key_to_codex_only_once() {
        let mut settings = AppSettings::default();
        assert!(settings.visible_apps.is_none());

        assert!(apply_visible_apps_codex_only_migration(
            &mut settings,
            "2026-10-01T00:00:00Z"
        ));
        let visible = settings.visible_apps.clone().expect("written explicitly");
        assert!(!visible.omp);
        let shown: Vec<_> = AppType::all()
            .filter(|app| visible.is_visible(app))
            .collect();
        assert_eq!(shown, vec![AppType::Codex]);
        let marker = settings
            .local_migrations
            .as_ref()
            .and_then(|m| m.visible_apps_codex_only_v1.as_ref())
            .expect("marker recorded");
        assert!(marker.wrote_visible_apps);

        // Idempotent: a second run changes nothing, even if the key was
        // later cleared by a full settings save.
        settings.visible_apps = None;
        assert!(!apply_visible_apps_codex_only_migration(
            &mut settings,
            "2026-10-02T00:00:00Z"
        ));
        assert!(settings.visible_apps.is_none());
        assert_eq!(
            settings
                .local_migrations
                .as_ref()
                .and_then(|m| m.visible_apps_codex_only_v1.as_ref())
                .map(|m| m.completed_at.as_str()),
            Some("2026-10-01T00:00:00Z")
        );

        // The marker survives a JSON round trip, so the next start skips it.
        let mut restored: AppSettings =
            serde_json::from_value(serde_json::to_value(&settings).unwrap()).unwrap();
        assert!(!apply_visible_apps_codex_only_migration(
            &mut restored,
            "2026-10-03T00:00:00Z"
        ));
    }

    #[test]
    fn visible_apps_migration_keeps_an_existing_choice() {
        let mut settings = AppSettings {
            visible_apps: Some(VisibleApps {
                claude: true,
                omp: true,
                ..VisibleApps::default()
            }),
            ..AppSettings::default()
        };
        assert!(apply_visible_apps_codex_only_migration(
            &mut settings,
            "2026-10-01T00:00:00Z"
        ));
        assert!(settings
            .visible_apps
            .as_ref()
            .is_some_and(|visible| visible.claude && visible.codex && visible.omp && !visible.pi));
        assert!(
            !settings
                .local_migrations
                .as_ref()
                .and_then(|m| m.visible_apps_codex_only_v1.as_ref())
                .expect("marker recorded")
                .wrote_visible_apps
        );
    }

    #[test]
    fn legacy_official_history_marker_requires_deferred_revalidation() {
        let mut marker: CodexOfficialHistoryUnifyMigration = serde_json::from_value(serde_json::json!({
            "completedAt": "2026-06-12T00:00:00Z", "targetProviderId": "custom", "codexConfigDir": "/codex"
        })).unwrap();
        assert!(!marker.covers_directory("/codex"));
        marker.deferred_files_checked = true;
        assert!(marker.covers_directory("/codex"));
        assert!(!marker.covers_directory("/another-codex"));
        let restored: CodexOfficialHistoryUnifyMigration =
            serde_json::from_value(serde_json::to_value(marker).unwrap()).unwrap();
        assert!(restored.covers_directory("/codex"));
    }

    #[test]
    fn legacy_third_party_history_marker_requires_deferred_revalidation() {
        let marker: CodexThirdPartyHistoryProviderBucketMigration = serde_json::from_value(serde_json::json!({
            "completedAt": "2026-06-12T00:00:00Z", "targetProviderId": "custom", "scannedHistoryFiles": true
        })).unwrap();
        assert!(marker.scanned_history_files);
        assert!(!marker.deferred_files_checked);
    }
}
