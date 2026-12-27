use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

use uuid::Uuid;

use crate::error::AppError;

// The CAS changeset lives beside `atomic_write` because it is built on the
// same temp-file + replace primitive (`atomic_write_checked`), and keeping it
// in this module preserves a single implementation of symlink refusal and
// the Windows `MoveFileExW` replace. Codex live files and per-tool live backups
// use it; parts of the API (inspection accessors, explicit rollback) are for callers
// pairing a commit with a DB transaction.
#[allow(dead_code)]
pub mod cas;

/// 监听地址 + 端口拼成 SocketAddr。不能拼字符串再 parse：裸 IPv6（`::1`）拼出来是
/// `::1:15721`，`SocketAddr` 只认 `[::1]:15721`（#9743）。方括号写法也收；`localhost`
/// 是旧库可能留下的值，按 IPv4 回环处理。
// Adapted from farion1231/cc-switch 52752710 (MIT)
pub(crate) fn listen_socket_addr(
    listen_address: &str,
    port: u16,
) -> Result<std::net::SocketAddr, std::net::AddrParseError> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    let host = listen_address.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>()?
    };
    Ok(SocketAddr::new(ip, port))
}

#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn is_wsl_path(path: &Path) -> bool {
    use std::path::Prefix;
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => {
                let s = server.to_string_lossy();
                s.eq_ignore_ascii_case("wsl$") || s.eq_ignore_ascii_case("wsl.localhost")
            }
            _ => false,
        }
    } else {
        false
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub(crate) fn is_wsl_path(_path: &Path) -> bool {
    false
}

#[cfg(test)]
pub(crate) fn sqlite_unsupported_in_temp_dir() -> bool {
    let temp = std::env::temp_dir();
    let unsupported = is_wsl_path(&temp);
    if unsupported {
        eprintln!(
            "temp dir {} is a WSL share where SQLite cannot lock; skipping",
            temp.display()
        );
    }
    unsupported
}

/// 获取用户主目录，带回退和日志
///
/// ## Windows 注意事项
///
/// - `dirs::home_dir()` 在 Windows 上使用 `SHGetKnownFolderPath(FOLDERID_Profile)`，
///   返回的是真实用户目录（类似 `C:\\Users\\Alice`），与 v3.10.2 行为一致。
/// - 不要直接使用 `HOME` 环境变量：它可能由 Git/Cygwin/MSYS 等第三方工具注入，
///   且不一定等于用户目录，可能导致 `.cc-switch/cc-switch.db` 路径变化，从而“看起来像数据丢失”。
///
/// ## 测试隔离
///
/// 为了让 Windows CI/本地测试能稳定隔离真实用户数据，可通过 `CC_SWITCH_TEST_HOME`
/// 显式覆盖 home dir（仅用于测试/调试场景）。
pub fn get_home_dir() -> PathBuf {
    if let Some(path) = test_home_override() {
        return path;
    }

    dirs::home_dir().unwrap_or_else(|| {
        log::warn!("无法获取用户主目录，回退到当前目录");
        PathBuf::from(".")
    })
}

pub(crate) fn test_home_override() -> Option<PathBuf> {
    let value = std::env::var("CC_SWITCH_TEST_HOME").ok()?;
    let path = value.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// 获取 Claude Code 配置目录路径
pub fn get_claude_config_dir() -> PathBuf {
    if let Some(custom) = crate::settings::get_claude_override_dir() {
        return custom;
    }

    get_home_dir().join(".claude")
}

/// 默认 Claude MCP 配置文件路径 (~/.claude.json)
pub fn get_default_claude_mcp_path() -> PathBuf {
    get_home_dir().join(".claude.json")
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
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

fn comparable_path_key(path: &Path) -> String {
    let mut key = normalize_path_lexically(path).to_string_lossy().to_string();

    #[cfg(windows)]
    {
        key = key.replace('\\', "/");
    }

    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }

    #[cfg(windows)]
    {
        key.make_ascii_lowercase();
    }

    key
}

fn path_eq_lexical(left: &Path, right: &Path) -> bool {
    comparable_path_key(left) == comparable_path_key(right)
}

#[cfg(windows)]
fn derive_wsl_default_mcp_path(dir: &Path) -> Option<PathBuf> {
    use std::path::Prefix;

    let normalized = normalize_path_lexically(dir);
    let mut components = normalized.components();
    let prefix = match components.next()? {
        Component::Prefix(prefix) => prefix,
        _ => return None,
    };

    let server = match prefix.kind() {
        Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => server.to_string_lossy(),
        _ => return None,
    };

    if !server.eq_ignore_ascii_case("wsl$") && !server.eq_ignore_ascii_case("wsl.localhost") {
        return None;
    }

    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }

    let is_wsl_home_default =
        parts.len() == 3 && parts[0] == "home" && !parts[1].is_empty() && parts[2] == ".claude";
    let is_wsl_root_default = parts.len() == 2 && parts[0] == "root" && parts[1] == ".claude";

    if is_wsl_home_default || is_wsl_root_default {
        return normalized
            .parent()
            .map(|parent| parent.join(".claude.json"));
    }

    None
}

fn default_mcp_path_for_config_dir(dir: &Path) -> Option<PathBuf> {
    let default_config_dir = get_home_dir().join(".claude");
    if path_eq_lexical(dir, &default_config_dir) {
        return Some(get_default_claude_mcp_path());
    }

    #[cfg(windows)]
    {
        if let Some(path) = derive_wsl_default_mcp_path(dir) {
            return Some(path);
        }
    }

    None
}

fn derive_mcp_path_from_override(dir: &Path) -> PathBuf {
    dir.join(".claude.json")
}

/// 获取 Claude MCP 配置文件路径
pub fn get_claude_mcp_path() -> PathBuf {
    if let Some(custom_dir) = crate::settings::get_claude_override_dir() {
        if let Some(path) = default_mcp_path_for_config_dir(&custom_dir) {
            return path;
        }
        return derive_mcp_path_from_override(&custom_dir);
    }
    get_default_claude_mcp_path()
}

/// 获取 Claude Code 主配置文件路径
pub fn get_claude_settings_path() -> PathBuf {
    let dir = get_claude_config_dir();
    let settings = dir.join("settings.json");
    if settings.exists() {
        return settings;
    }
    // 兼容旧版命名：若存在旧文件则继续使用
    let legacy = dir.join("claude.json");
    if legacy.exists() {
        return legacy;
    }
    // 默认新建：回落到标准文件名 settings.json（不再生成 claude.json）
    settings
}

/// 获取 Chimera++ 应用配置目录路径。
pub fn get_app_config_dir() -> PathBuf {
    if let Some(custom) = crate::app_store::get_app_config_dir_override() {
        return custom;
    }

    // Never auto-adopt ~/.cc-switch. It belongs to a different product and
    // sharing it recreates the cross-application corruption Chimera++ avoids.
    get_home_dir().join(crate::product_policy::PRODUCT_DATA_DIR)
}

/// 获取应用配置文件路径
pub fn get_app_config_path() -> PathBuf {
    get_app_config_dir().join("config.json")
}

/// 清理供应商名称，确保文件名安全
#[allow(dead_code)]
pub fn sanitize_provider_name(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            _ => c,
        })
        .collect::<String>()
        .to_lowercase()
}

/// 获取供应商配置文件路径
#[allow(dead_code)]
pub fn get_provider_config_path(provider_id: &str, provider_name: Option<&str>) -> PathBuf {
    let base_name = provider_name
        .map(sanitize_provider_name)
        .unwrap_or_else(|| sanitize_provider_name(provider_id));

    get_claude_config_dir().join(format!("settings-{base_name}.json"))
}

/// 读取 JSON 配置文件
pub fn read_json_file<T: for<'a> Deserialize<'a>>(path: &Path) -> Result<T, AppError> {
    let content = crate::security_limits::read_to_string_limited(
        path,
        crate::security_limits::MAX_CONFIG_FILE_BYTES,
    )
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::Config(format!("文件不存在: {}", path.display()))
        } else {
            AppError::io(path, error)
        }
    })?;

    // 记事本等编辑器保存的 JSON 常带 UTF-8 BOM，serde_json 不认；解析前去掉。
    // 写回时不再带 BOM。
    // Adapted from BigPizzaV3/CodexPlusPlus d0fcf52c
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    serde_json::from_str(content).map_err(|e| AppError::json(path, e))
}

/// 递归排序 JSON 对象的键（按字母顺序），确保序列化输出是确定性的
fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted_map = Map::new();
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            for key in keys {
                sorted_map.insert(key.clone(), sort_json_keys(&map[key]));
            }
            Value::Object(sorted_map)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

/// 写入 JSON 配置文件（键按字母排序，确保确定性输出）
pub fn write_json_file<T: Serialize>(path: &Path, data: &T) -> Result<(), AppError> {
    // 确保目录存在
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }

    atomic_write(path, json_file_text(data)?.as_bytes())
}

/// The exact text [`write_json_file`] writes (sorted keys, pretty-printed).
pub(crate) fn json_file_text<T: Serialize>(data: &T) -> Result<String, AppError> {
    let value = serde_json::to_value(data).map_err(|e| AppError::JsonSerialize { source: e })?;
    serde_json::to_string_pretty(&sort_json_keys(&value))
        .map_err(|e| AppError::JsonSerialize { source: e })
}

/// 原子写入文本文件（用于 TOML/纯文本）
pub fn write_text_file(path: &Path, data: &str) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }
    atomic_write(path, data.as_bytes())
}

/// 同 [`write_text_file`]，用于含凭据的 live 文件（Unix 下 0600）。
#[allow(dead_code)]
pub fn write_text_file_private(path: &Path, data: &str) -> Result<(), AppError> {
    atomic_write_private(path, data.as_bytes())
}

/// 同 [`write_json_file`]，用于含凭据的 live 文件（Unix 下 0600）。
#[allow(dead_code)]
pub fn write_json_file_private<T: Serialize>(path: &Path, data: &T) -> Result<(), AppError> {
    let json = json_file_text(data)?;
    atomic_write_private(path, json.as_bytes())
}

/// 原子写入：写入随机临时文件、刷盘后替换目标，避免半写状态和 symlink 跟随。
///
/// 临时文件必须使用 `create_new`：可预测的临时文件名会让其他进程预先放置
/// symlink，`File::create` 随后可能把密钥写入攻击者控制的目标。Windows 使用
/// `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`，不先删除目标，避免目标文件
/// 出现可见空窗。
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), AppError> {
    atomic_write_checked(path, data, false, || Ok::<(), AppError>(()))
}

/// 原子写入包含凭据的文件。Unix 上新文件和替换文件始终使用 0600。
pub fn atomic_write_private(path: &Path, data: &[u8]) -> Result<(), AppError> {
    atomic_write_checked(path, data, true, || Ok::<(), AppError>(()))
}

/// 目标是软链接时返回它最终指向的文件（逐跳 `read_link`），否则原样返回。
#[allow(dead_code)]
pub(crate) fn resolve_symlink_target(path: &Path) -> PathBuf {
    const MAX_HOPS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_HOPS {
        let is_link = fs::symlink_metadata(&current)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            return current;
        }
        let Ok(target) = fs::read_link(&current) else {
            return current;
        };
        current = if target.is_absolute() {
            target
        } else {
            match current.parent() {
                Some(parent) => parent.join(&target),
                None => target,
            }
        };
    }
    path.to_path_buf()
}

/// 已写好、还没替换目标的临时文件，供 `copilot_config` 等需要 CAS 提交的模块使用。
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct StagedWrite {
    tmp: PathBuf,
    path: PathBuf,
}

#[allow(dead_code)]
impl StagedWrite {
    pub fn target(&self) -> &Path {
        &self.path
    }

    pub fn discard(self) {
        let _ = fs::remove_file(&self.tmp);
    }

    pub fn commit(self) -> Result<(), AppError> {
        let res = (|| -> Result<(), AppError> {
            #[cfg(windows)]
            {
                use windows_sys::Win32::Storage::FileSystem::{
                    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
                };
                let source =
                    windows_replace_path(&self.tmp).map_err(|e| AppError::io(&self.tmp, e))?;
                let destination =
                    windows_replace_path(&self.path).map_err(|e| AppError::io(&self.path, e))?;
                let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
                retry_transient_replace(
                    || {
                        let moved =
                            unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
                        if moved == 0 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    },
                    std::thread::sleep,
                )
                .map_err(|source| AppError::IoContext {
                    context: format!(
                        "原子替换失败: {} -> {}",
                        self.tmp.display(),
                        self.path.display()
                    ),
                    source,
                })?;
            }
            #[cfg(not(windows))]
            fs::rename(&self.tmp, &self.path).map_err(|e| AppError::IoContext {
                context: format!(
                    "原子替换失败: {} -> {}",
                    self.tmp.display(),
                    self.path.display()
                ),
                source: e,
            })?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&self.tmp);
        }
        res
    }
}

#[allow(dead_code)]
pub(crate) fn stage_write(
    path: &Path,
    data: &[u8],
    unix_mode: Option<u32>,
    durable: bool,
) -> Result<StagedWrite, AppError> {
    #[cfg(not(unix))]
    let _ = unix_mode;

    let resolved = resolve_symlink_target(path);
    let path = resolved.as_path();
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config("无效的路径".to_string()))?;
    fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;

    let file_name = path
        .file_name()
        .ok_or_else(|| AppError::Config("无效的文件名".to_string()))?
        .to_string_lossy();
    let tmp = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4()));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(unix_mode.unwrap_or(0o600));
    }
    let mut file = options.open(&tmp).map_err(|e| AppError::io(&tmp, e))?;
    let written = file
        .write_all(data)
        .and_then(|_| file.flush())
        .and_then(|_| if durable { file.sync_all() } else { Ok(()) });
    if let Err(source) = written {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(AppError::io(&tmp, source));
    }
    drop(file);

    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        if let Err(source) = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)) {
            let _ = fs::remove_file(&tmp);
            return Err(AppError::io(&tmp, source));
        }
    }

    Ok(StagedWrite {
        tmp,
        path: path.to_path_buf(),
    })
}

/// [`atomic_write`] 的底层实现，供 CAS 变更集（[`cas`]）复用。
///
/// - `private`：Unix 上把结果文件强制设为 0600（否则沿用已有文件的权限，
///   新文件默认 0600）；其它平台忽略。
/// - `pre_commit`：临时文件写完并刷盘后、替换目标之前调用；返回错误时放弃
///   替换并删除临时文件，目标文件保持原样。CAS 用它在替换前的最后一刻
///   复查目标内容，把"读取后被外部改写"的竞态窗口收窄到一次替换调用。
pub(crate) fn atomic_write_checked<E, F>(
    path: &Path,
    data: &[u8],
    private: bool,
    pre_commit: F,
) -> Result<(), E>
where
    E: From<AppError>,
    F: FnOnce() -> Result<(), E>,
{
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config("无效的路径".to_string()))?;
    fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;

    #[cfg(unix)]
    let existing_mode: Option<u32> = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(
                    AppError::Config(format!("拒绝写入符号链接目标: {}", path.display())).into(),
                );
            }
            use std::os::unix::fs::PermissionsExt;
            Some(meta.permissions().mode() & 0o7777)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(AppError::io(path, error).into()),
    };
    #[cfg(unix)]
    let target_mode: Option<u32> = if private { Some(0o600) } else { existing_mode };

    #[cfg(not(unix))]
    let _ = private;

    #[cfg(not(unix))]
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(
                AppError::Config(format!("拒绝写入符号链接目标: {}", path.display())).into(),
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(AppError::io(path, error).into()),
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| AppError::Config("无效的文件名".to_string()))?
        .to_string_lossy();
    let tmp = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4()));

    let result = (|| -> Result<(), E> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(target_mode.unwrap_or(0o600));

        let mut file = options.open(&tmp).map_err(|e| AppError::io(&tmp, e))?;
        file.write_all(data).map_err(|e| AppError::io(&tmp, e))?;
        file.flush().map_err(|e| AppError::io(&tmp, e))?;
        file.sync_all().map_err(|e| AppError::io(&tmp, e))?;
        drop(file);

        #[cfg(unix)]
        if let Some(mode) = target_mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
                .map_err(|e| AppError::io(&tmp, e))?;
        }

        // Resolve Win32 long-path names before the final CAS check.
        #[cfg(windows)]
        let source = windows_replace_path(&tmp).map_err(|e| AppError::io(&tmp, e))?;
        #[cfg(windows)]
        let destination = windows_replace_path(path).map_err(|e| AppError::io(path, e))?;

        pre_commit()?;

        #[cfg(windows)]
        {
            use windows_sys::Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            };
            let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
            retry_transient_replace(
                || {
                    let moved =
                        unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
                    if moved == 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                },
                std::thread::sleep,
            )
            .map_err(|source| AppError::IoContext {
                context: format!("原子替换失败: {} -> {}", tmp.display(), path.display()),
                source,
            })?;
        }

        #[cfg(not(windows))]
        fs::rename(&tmp, path).map_err(|e| AppError::IoContext {
            context: format!("原子替换失败: {} -> {}", tmp.display(), path.display()),
            source: e,
        })?;

        #[cfg(unix)]
        if let Err(error) = fs::File::open(parent).and_then(|directory| directory.sync_all()) {
            // rename 已经完成；不要把已提交的写入报告成失败，但记录无法提供
            // 目录级持久化保证的文件系统错误，便于诊断断电恢复问题。
            log::warn!(
                "配置文件已替换，但父目录刷盘失败 ({}): {error}",
                parent.display()
            );
        }

        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Raw Win32 replacement needs an absolute extended path to support filenames
/// beyond MAX_PATH even when the running executable is not long-path aware.
#[cfg(windows)]
fn windows_replace_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::path::{Component, Prefix};

    let absolute = std::path::absolute(path)?;
    let encoded = absolute.as_os_str().encode_wide();
    let mut wide: Vec<u16> = match absolute.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(_, _) => r"\\?\UNC\".encode_utf16().chain(encoded.skip(2)).collect(),
            Prefix::Disk(_) => r"\\?\".encode_utf16().chain(encoded).collect(),
            // Already verbatim, or a device namespace: retain its semantics.
            _ => encoded.collect(),
        },
        _ => encoded.collect(),
    };
    wide.push(0);
    Ok(wide)
}

/// Windows 替换目标被短暂占用时的最多尝试次数。
#[cfg(any(windows, test))]
const REPLACE_MAX_ATTEMPTS: u32 = 6;

/// 替换失败是否属于"目标文件被短暂占用"：拒绝访问（5）、共享冲突（32）、
/// 锁冲突（33）。杀毒软件、索引器或 Codex 自身持有目标的读句柄时，
/// `MoveFileExW` 会以这几类错误失败，稍等即可成功；其它错误立即上抛。
#[cfg(any(windows, test))]
fn is_transient_replace_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// 对一次文件替换做有限次短退避重试（50ms、100ms … 逐次递增），只重试
/// [`is_transient_replace_error`] 认定的占用类错误；最后一次失败原样返回。
// Adapted from BigPizzaV3/CodexPlusPlus 7fe01311
#[cfg(any(windows, test))]
fn retry_transient_replace<R, S>(mut replace: R, mut sleep: S) -> std::io::Result<()>
where
    R: FnMut() -> std::io::Result<()>,
    S: FnMut(std::time::Duration),
{
    let mut attempt = 1;
    loop {
        match replace() {
            Ok(()) => return Ok(()),
            Err(error) if attempt < REPLACE_MAX_ATTEMPTS && is_transient_replace_error(&error) => {
                sleep(std::time::Duration::from_millis(50 * u64::from(attempt)));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_json_file_accepts_a_utf8_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "\u{feff}{\"a\":1}").unwrap();
        let value: Value = read_json_file(&path).expect("BOM-prefixed JSON parses");
        assert_eq!(value, serde_json::json!({ "a": 1 }));

        // Only a leading BOM is stripped; other invalid input still fails.
        fs::write(&path, "{\"a\":1}\u{feff}").unwrap();
        assert!(read_json_file::<Value>(&path).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_supports_long_paths_for_creation_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir
            .path()
            .join("long-directory-".repeat(12))
            .join("nested-directory-".repeat(5))
            .join("settings.json");
        assert!(target.as_os_str().encode_wide().count() > 260);
        for content in [b"first".as_slice(), b"replacement".as_slice()] {
            atomic_write(&target, content).unwrap();
            assert_eq!(fs::read(&target).unwrap(), content);
            assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        }
        let before = fs::read(&target).unwrap();
        atomic_write_checked(&target, b"rejected", false, || {
            Err(AppError::Config("injected pre-commit failure".into()))
        })
        .unwrap_err();
        assert_eq!(fs::read(&target).unwrap(), before);
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn transient_replace_errors_are_retried_with_short_backoff() {
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let result = retry_transient_replace(
            || {
                calls += 1;
                if calls < 3 {
                    Err(std::io::Error::from_raw_os_error(32))
                } else {
                    Ok(())
                }
            },
            |delay| sleeps.push(delay.as_millis()),
        );
        assert!(result.is_ok());
        assert_eq!(calls, 3);
        assert_eq!(sleeps, vec![50, 100]);
    }

    #[test]
    fn transient_replace_retry_is_bounded_and_returns_the_last_error() {
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let error = retry_transient_replace(
            || {
                calls += 1;
                Err(std::io::Error::from_raw_os_error(5))
            },
            |delay| sleeps.push(delay.as_millis()),
        )
        .expect_err("a file that stays locked still fails");
        assert_eq!(error.raw_os_error(), Some(5));
        assert_eq!(calls, REPLACE_MAX_ATTEMPTS);
        assert_eq!(sleeps, vec![50, 100, 150, 200, 250]);
    }

    #[test]
    fn non_transient_replace_errors_fail_immediately() {
        for error in [
            std::io::Error::from_raw_os_error(2),
            std::io::Error::from_raw_os_error(112),
            std::io::Error::other("not an OS error"),
        ] {
            let kind = error.kind();
            let mut error = Some(error);
            let mut calls = 0;
            let result = retry_transient_replace(
                || {
                    calls += 1;
                    Err(error.take().expect("called once"))
                },
                |_| panic!("must not wait before a non-transient error"),
            );
            assert_eq!(result.expect_err("error is returned").kind(), kind);
            assert_eq!(calls, 1);
        }
        assert!(is_transient_replace_error(
            &std::io::Error::from_raw_os_error(33)
        ));
    }

    #[test]
    fn derive_mcp_path_from_override_uses_config_dir_for_custom_path() {
        let override_dir = PathBuf::from("/tmp/profile/.claude");
        let derived = derive_mcp_path_from_override(&override_dir);
        assert_eq!(derived, PathBuf::from("/tmp/profile/.claude/.claude.json"));
    }

    #[test]
    fn derive_mcp_path_from_override_uses_config_dir_for_non_hidden_folder() {
        let override_dir = PathBuf::from("/data/claude-config");
        let derived = derive_mcp_path_from_override(&override_dir);
        assert_eq!(derived, PathBuf::from("/data/claude-config/.claude.json"));
    }

    #[test]
    fn derive_mcp_path_from_override_supports_relative_rootless_dir() {
        let override_dir = PathBuf::from("claude");
        let derived = derive_mcp_path_from_override(&override_dir);
        assert_eq!(derived, PathBuf::from("claude/.claude.json"));
    }

    #[test]
    fn derive_mcp_path_from_root_like_dir_uses_root_file() {
        let override_dir = PathBuf::from("/");
        let derived = derive_mcp_path_from_override(&override_dir);
        assert_eq!(derived, PathBuf::from("/.claude.json"));
    }

    #[test]
    fn derive_mcp_path_from_override_preserves_leading_parent_dirs() {
        let override_dir = PathBuf::from("../../profiles/work/.claude");
        let derived = derive_mcp_path_from_override(&override_dir);
        assert_eq!(derived, override_dir.join(".claude.json"));
    }

    #[cfg(windows)]
    #[test]
    fn wsl_unc_home_default_uses_split_mcp_path() {
        let override_dir = PathBuf::from(r"\\wsl$\Ubuntu\home\travis\.claude");
        let derived = default_mcp_path_for_config_dir(&override_dir)
            .expect("WSL home default should use split MCP path");
        assert_eq!(
            derived,
            PathBuf::from(r"\\wsl$\Ubuntu\home\travis\.claude.json")
        );
    }

    #[cfg(windows)]
    #[test]
    fn wsl_unc_root_default_uses_split_mcp_path() {
        let override_dir = PathBuf::from(r"\\wsl.localhost\Ubuntu\root\.claude");
        let derived = default_mcp_path_for_config_dir(&override_dir)
            .expect("WSL root default should use split MCP path");
        assert_eq!(
            derived,
            PathBuf::from(r"\\wsl.localhost\Ubuntu\root\.claude.json")
        );
    }

    #[cfg(windows)]
    #[test]
    fn wsl_unc_custom_dir_uses_nested_mcp_path() {
        let override_dir = PathBuf::from(r"\\wsl$\Ubuntu\opt\claude\.claude");
        assert!(default_mcp_path_for_config_dir(&override_dir).is_none());
        assert_eq!(
            derive_mcp_path_from_override(&override_dir),
            PathBuf::from(r"\\wsl$\Ubuntu\opt\claude\.claude\.claude.json")
        );
    }

    #[test]
    fn sort_json_keys_sorts_top_level_object() {
        let input = serde_json::json!({
            "z": 1,
            "a": 2,
            "m": 3,
        });
        let sorted = sort_json_keys(&input);
        let serialized = serde_json::to_string(&sorted).unwrap();
        assert_eq!(serialized, r#"{"a":2,"m":3,"z":1}"#);
    }

    #[test]
    fn sort_json_keys_recurses_into_nested_objects() {
        let input = serde_json::json!({
            "outer_b": {"z": 1, "a": 2},
            "outer_a": {"y": 3, "b": 4},
        });
        let sorted = sort_json_keys(&input);
        let serialized = serde_json::to_string(&sorted).unwrap();
        assert_eq!(
            serialized,
            r#"{"outer_a":{"b":4,"y":3},"outer_b":{"a":2,"z":1}}"#
        );
    }

    #[test]
    fn sort_json_keys_preserves_array_order() {
        let input = serde_json::json!([3, 1, 2]);
        let sorted = sort_json_keys(&input);
        let serialized = serde_json::to_string(&sorted).unwrap();
        assert_eq!(serialized, "[3,1,2]");
    }

    #[test]
    fn sort_json_keys_sorts_objects_inside_arrays_but_keeps_array_order() {
        let input = serde_json::json!([
            {"z": 1, "a": 2},
            {"y": 3, "b": 4},
        ]);
        let sorted = sort_json_keys(&input);
        let serialized = serde_json::to_string(&sorted).unwrap();
        assert_eq!(serialized, r#"[{"a":2,"z":1},{"b":4,"y":3}]"#);
    }

    #[test]
    fn sort_json_keys_passes_through_primitives() {
        let cases = vec![
            serde_json::json!("hello"),
            serde_json::json!(42),
            serde_json::json!(3.5),
            serde_json::json!(true),
            serde_json::json!(null),
        ];
        for value in cases {
            let sorted = sort_json_keys(&value);
            assert_eq!(sorted, value);
        }
    }

    #[test]
    fn sort_json_keys_handles_empty_collections() {
        let empty_obj = serde_json::json!({});
        assert_eq!(
            serde_json::to_string(&sort_json_keys(&empty_obj)).unwrap(),
            "{}"
        );

        let empty_arr = serde_json::json!([]);
        assert_eq!(
            serde_json::to_string(&sort_json_keys(&empty_arr)).unwrap(),
            "[]"
        );
    }

    #[test]
    fn sort_json_keys_produces_identical_output_for_different_insertion_orders() {
        // 核心保证：同一逻辑配置无论键的插入顺序如何，写出的字节序列必须一致。
        let mut a = Map::new();
        a.insert("env".to_string(), serde_json::json!({"PATH": "/usr/bin"}));
        a.insert("model".to_string(), serde_json::json!("claude-sonnet-4-5"));
        a.insert("permissions".to_string(), serde_json::json!({"allow": []}));

        let mut b = Map::new();
        b.insert("permissions".to_string(), serde_json::json!({"allow": []}));
        b.insert("model".to_string(), serde_json::json!("claude-sonnet-4-5"));
        b.insert("env".to_string(), serde_json::json!({"PATH": "/usr/bin"}));

        let sorted_a = sort_json_keys(&Value::Object(a));
        let sorted_b = sort_json_keys(&Value::Object(b));

        assert_eq!(
            serde_json::to_string(&sorted_a).unwrap(),
            serde_json::to_string(&sorted_b).unwrap(),
        );
    }
}

/// 复制文件
pub fn copy_file(from: &Path, to: &Path) -> Result<(), AppError> {
    fs::copy(from, to).map_err(|e| AppError::IoContext {
        context: format!("复制文件失败 ({} -> {})", from.display(), to.display()),
        source: e,
    })?;
    Ok(())
}

/// 删除文件
pub fn delete_file(path: &Path) -> Result<(), AppError> {
    if path.exists() {
        fs::remove_file(path).map_err(|e| AppError::io(path, e))?;
    }
    Ok(())
}

/// 检查 Claude Code 配置状态
#[derive(Serialize, Deserialize)]
pub struct ConfigStatus {
    pub exists: bool,
    pub path: String,
}

/// 获取 Claude Code 配置状态
pub fn get_claude_config_status() -> ConfigStatus {
    let path = get_claude_settings_path();
    ConfigStatus {
        exists: path.exists(),
        path: path.to_string_lossy().to_string(),
    }
}
