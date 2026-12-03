//! Verified online Codex skin catalog and schema-v2 theme application.
//!
//! The network and package rules are adapted from Codex App Manager at the
//! pinned commit registered in THIRD_PARTY_SOURCES.md. Catalog paths are
//! resolved only below the fixed mirror; packages are size and SHA-256 gated
//! before the upstream theme importer validates their archive contents.
//!
//! Every user-visible message is plain Chinese and keeps the underlying cause
//! where it is safe to show: catalog and package URLs are public, and network
//! errors are described without echoing request URLs.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::Emitter;

use codex_theme_engine::native::NativeThemePaths;

const SKINS_BASE: &str = "https://skins.agentsmirror.com";
const CATALOG_URL: &str = "https://skins.agentsmirror.com/index.json";
const MAX_PACK_BYTES: u64 = 50 * 1024 * 1024;
/// 皮肤目录抓取超时（秒）。
const SKIN_CATALOG_TIMEOUT_SECS: u64 = 20;
/// 皮肤目录响应体积上限（防御异常响应无界读取）。
const SKIN_CATALOG_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 发送给皮肤镜像站点的标准 User-Agent。
const SKIN_CATALOG_USER_AGENT: &str = "chimera-plus-plus";
const MSIX_CUSTOM_HOME_MESSAGE: &str = "Codex 标准安装使用自定义 CODEX_HOME 时无法应用皮肤：系统激活不能同时传入调试参数和自定义目录。请恢复默认的 ~/.codex 目录，或改用免安装版 Codex。";

/// One verified catalog entry returned to the appearance gallery.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSkin {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub appearance: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub codex_verified: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub pack: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub applied: bool,
    #[serde(default = "default_platform_supported")]
    pub platform_supported: bool,
}

fn default_platform_supported() -> bool {
    cfg!(target_os = "windows")
}

#[derive(Debug, Deserialize)]
struct CatalogIndex {
    #[serde(default)]
    skins: Vec<CatalogSkin>,
}

/// Resolve a catalog-relative asset under the fixed HTTPS mirror.
pub fn catalog_asset_url(relative: &str) -> Result<String, String> {
    let valid = !relative.is_empty()
        && !relative.contains("://")
        && !relative.starts_with('/')
        && !relative.contains("..")
        && relative
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-_.".contains(&byte));
    if valid {
        Ok(format!("{SKINS_BASE}/{relative}"))
    } else {
        Err(format!(
            "皮肤目录中的资源路径不安全（{relative}），已拒绝下载。"
        ))
    }
}

/// Parse and retain only catalog entries that can be integrity-verified.
pub fn parse_catalog(json: &str) -> Result<Vec<CatalogSkin>, String> {
    let index: CatalogIndex = serde_json::from_str(json)
        .map_err(|error| format!("皮肤目录格式无效：{error}。请稍后重试。"))?;
    let mut skins = index
        .skins
        .into_iter()
        .filter(|skin| {
            !skin.id.is_empty()
                && skin
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && !skin.version.is_empty()
                && skin.bytes > 0
                && skin.bytes <= MAX_PACK_BYTES
                && skin.sha256.len() == 64
                && skin.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                && catalog_asset_url(&skin.pack).is_ok()
                && catalog_asset_url(&skin.preview).is_ok()
        })
        .collect::<Vec<_>>();
    skins.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(skins)
}

fn data_root() -> PathBuf {
    crate::config::get_app_config_dir()
}

fn themes_root() -> PathBuf {
    data_root().join("codex-skins-v2")
}

fn active_path() -> PathBuf {
    data_root().join("active-codex-skin.txt")
}

// A fixed, source-code-visible debug port here would let any other local
// process attach via CDP and control the Codex renderer for as long as the
// skin-preview relaunch keeps it open — see the identical rationale on
// `codex_cdp::codex_renderer_debug_port`. Picked once per Chimera++ process
// so the launch call and the injection client that follows it agree.
static THEME_CDP_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

fn theme_cdp_port() -> u16 {
    *THEME_CDP_PORT.get_or_init(|| {
        crate::codex_cdp::pick_ephemeral_loopback_port()
            .unwrap_or_else(|_| crate::codex_cdp::random_dynamic_port())
    })
}

fn native_paths() -> NativeThemePaths {
    NativeThemePaths {
        config: crate::codex_config::get_codex_config_path(),
        backup: data_root().join("codex-theme-native-backup.json"),
    }
}

fn active_id() -> Option<String> {
    std::fs::read_to_string(active_path())
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 通过应用内 reqwest 客户端抓取皮肤目录，跟随全局代理设置。
///
/// 取代进程外 `codex_win_engine::fetch_text`（curl）——后者先等进程退出再读
/// stdout，Windows 匿名管道缓冲仅约 4KB，大响应会使 curl 背压死锁（与 v2.6.3
/// 历史版本目录同根因，见 docs/plans/v2.6.3-audit.md 修复 2）。
///
/// 目录决定随后下载哪个皮肤包、按哪个 SHA-256 校验，所以和皮肤包下载一样
/// 使用每一跳都必须是 HTTPS 的下载客户端。
async fn fetch_catalog_text() -> Result<String, String> {
    let client = crate::proxy::http_client::get_for_download()
        .map_err(|error| format!("无法读取皮肤目录：{error}。请检查应用代理设置后重试。"))?;
    fetch_catalog_text_from(&client, CATALOG_URL).await
}

async fn fetch_catalog_text_from(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, SKIN_CATALOG_USER_AGENT)
        .timeout(Duration::from_secs(SKIN_CATALOG_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|error| {
            format!(
                "无法读取皮肤目录：{}。当前网络：{}。请检查网络或应用代理设置后重试。",
                crate::services::bounded_download::describe_reqwest_error(&error),
                crate::proxy::http_client::describe_network_mode()
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        let detail = crate::services::model_fetch::read_upstream_error_text(response).await;
        let detail: String = detail.trim().chars().take(512).collect();
        let detail = detail.as_str();
        return Err(if detail.is_empty() {
            format!("皮肤目录服务器返回 HTTP {status}，请稍后重试。")
        } else {
            format!("皮肤目录服务器返回 HTTP {status}（{detail}），请稍后重试。")
        });
    }
    if response
        .content_length()
        .is_some_and(|len| len > SKIN_CATALOG_MAX_BYTES as u64)
    {
        return Err(catalog_too_large_message());
    }
    let bytes = crate::services::model_fetch::read_response_text_limited(
        response,
        SKIN_CATALOG_MAX_BYTES,
        "皮肤目录",
    )
    .await
    .map_err(|error| {
        if error.contains("exceeds the configured limit") {
            catalog_too_large_message()
        } else {
            format!("读取皮肤目录响应失败：{error}。请检查网络后重试。")
        }
    })?
    .into_bytes();
    if bytes.len() > SKIN_CATALOG_MAX_BYTES {
        return Err(catalog_too_large_message());
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|error| format!("皮肤目录响应不是有效的 UTF-8 文本：{error}"))
}

fn catalog_too_large_message() -> String {
    format!(
        "皮肤目录响应超过 {} MiB 上限，已拒绝读取。",
        SKIN_CATALOG_MAX_BYTES / (1024 * 1024)
    )
}

async fn fetch_catalog() -> Result<Vec<CatalogSkin>, String> {
    let text = fetch_catalog_text().await?;
    parse_catalog(&text)
}

fn catalog_skin_from_local_theme(
    theme: codex_theme_engine::theme::ThemeSummary,
    active: Option<&str>,
) -> CatalogSkin {
    let applied = active == Some(theme.id.as_str());
    let name = if theme.name.trim().is_empty() {
        theme.id.clone()
    } else {
        theme.name
    };
    let version = theme
        .meta
        .version
        .as_deref()
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .unwrap_or("0.0.0")
        .to_string();
    CatalogSkin {
        id: theme.id,
        name,
        description: theme.description,
        version,
        author: theme.meta.author.unwrap_or_default(),
        appearance: theme.meta.appearance,
        license: theme.meta.license,
        category: None,
        codex_verified: theme.meta.codex_verified,
        bytes: 0,
        sha256: String::new(),
        pack: String::new(),
        preview: String::new(),
        installed: true,
        applied,
        platform_supported: cfg!(target_os = "windows"),
    }
}

fn merge_catalog_with_local_themes(
    catalog_result: Result<Vec<CatalogSkin>, String>,
    local_themes: Vec<codex_theme_engine::theme::ThemeSummary>,
    active: Option<&str>,
) -> Result<Vec<CatalogSkin>, String> {
    let mut skins = match catalog_result {
        Ok(catalog) => catalog,
        Err(error) => {
            if local_themes.is_empty() {
                return Err(error);
            }
            log::warn!("皮肤目录拉取失败，回退显示本地已安装皮肤: {error}");
            Vec::new()
        }
    };

    let local_ids: std::collections::HashSet<&str> =
        local_themes.iter().map(|theme| theme.id.as_str()).collect();
    let mut catalog_ids = std::collections::HashSet::with_capacity(skins.len());
    for skin in &mut skins {
        skin.installed = local_ids.contains(skin.id.as_str());
        skin.applied = active == Some(skin.id.as_str());
        skin.platform_supported = cfg!(target_os = "windows");
        catalog_ids.insert(skin.id.clone());
    }

    for theme in local_themes {
        if catalog_ids.insert(theme.id.clone()) {
            skins.push(catalog_skin_from_local_theme(theme, active));
        }
    }

    Ok(skins)
}

/// Fetch the online skin marketplace and annotate local installation state.
#[tauri::command]
pub async fn list_skin_catalog() -> Result<Vec<CatalogSkin>, String> {
    let root = themes_root();
    let active = active_id();
    // 先经应用内客户端抓取目录，再在阻塞线程上枚举本地主题并与在线目录合并。
    // 若离线或镜像不可达但本地已有皮肤，则返回本地已安装皮肤以便继续查看与应用。
    let catalog_result = fetch_catalog().await;
    tauri::async_runtime::spawn_blocking(move || {
        let local_themes = codex_theme_engine::theme::list_themes(&root);
        merge_catalog_with_local_themes(catalog_result, local_themes, active.as_deref())
    })
    .await
    .map_err(|error| format!("读取皮肤目录的任务被中断：{error}"))?
}

/// Download, hash-check, and import one schema-v2 catalog skin.
#[tauri::command]
pub async fn install_catalog_skin(
    app: tauri::AppHandle,
    skin_id: String,
) -> Result<CatalogSkin, String> {
    let data_root = data_root();
    let root = themes_root();
    // 先经应用内客户端抓取目录，再在阻塞线程上执行加锁与安装。
    let catalog = fetch_catalog().await?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = super::codex_runtime::acquire_operation_lock("install_catalog_skin")?;
        let skin = catalog
            .into_iter()
            .find(|entry| entry.id == skin_id)
            .ok_or_else(|| "皮肤目录中没有找到这个皮肤，请刷新目录后重试。".to_string())?;
        let url = catalog_asset_url(&skin.pack)?;
        let staging = data_root
            .join("downloads")
            .join(format!("{}.codexskin", skin.id));
        if let Some(parent) = staging.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("无法创建皮肤下载目录：{error}"))?;
        }
        let total = skin.bytes;
        let progress_app = app.clone();
        let on_progress: crate::services::bounded_download::ProgressCallback =
            std::sync::Arc::new(move |downloaded: u64| {
                let _ = progress_app.emit(
                    "skin://download-progress",
                    serde_json::json!({ "downloaded": downloaded, "total": total }),
                );
            });
        // Same proxy as the catalog request above, with a client that refuses
        // any non-HTTPS redirect hop; this runs on the blocking thread that
        // holds the runtime operation lock.
        crate::services::bounded_download::download_to_file_blocking(
            crate::proxy::http_client::get_for_download()?,
            url,
            staging.clone(),
            total,
            crate::services::bounded_download::DownloadOptions::default(),
            on_progress,
        )
        .map_err(|error| {
            format!(
                "下载皮肤包失败：{error}。当前网络：{}。请检查网络或应用代理设置后重试。",
                crate::proxy::http_client::describe_network_mode()
            )
        })?;
        let digest = codex_win_engine::sha256_file(&staging).map_err(|error| {
            let _ = std::fs::remove_file(&staging);
            format!("无法校验下载的皮肤包：{error}")
        })?;
        if !digest.eq_ignore_ascii_case(&skin.sha256) {
            let _ = std::fs::remove_file(&staging);
            return Err("下载的皮肤包与目录中的校验值不一致，已删除。请稍后重试。".to_string());
        }
        let imported = codex_theme_engine::import::import_codexskin(&staging, &root);
        let _ = std::fs::remove_file(&staging);
        let imported = imported.map_err(|error| format!("导入皮肤包失败：{error}"))?;
        if imported.id != skin.id {
            return Err("皮肤包内容与目录中的皮肤不一致，已拒绝安装。".to_string());
        }
        let mut result = skin;
        result.installed = true;
        Ok(result)
    })
    .await
    .map_err(|error| format!("安装皮肤的任务被中断：{error}"))?
}

/// Import a local schema-v2 `.codexskin` through the reference validator.
#[tauri::command]
pub async fn import_skin_package(path: String) -> Result<String, String> {
    let root = themes_root();
    let archive = PathBuf::from(path);
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = super::codex_runtime::acquire_operation_lock("import_skin_package")?;
        codex_theme_engine::import::import_codexskin(&archive, &root)
            .map(|summary| summary.id)
            .map_err(|error| format!("导入皮肤包失败：{error}"))
    })
    .await
    .map_err(|error| format!("导入皮肤的任务被中断：{error}"))?
}

fn close_and_launch(
    target: &super::codex_runtime::RuntimeTarget,
    debug_port: u16,
) -> Result<(), String> {
    if !super::codex_runtime::renderer_unlock_available(&target.installed) {
        return Err(MSIX_CUSTOM_HOME_MESSAGE.to_string());
    }
    super::codex_runtime::close_codex_for_restart(&target.installed)?;
    super::codex_runtime::launch_codex_with_config(
        target,
        codex_win_engine::LaunchOptions {
            disable_codex_self_updates: true,
            remote_debugging_port: Some(debug_port),
            ..Default::default()
        },
    )
    .map_err(|error| format!("重启 Codex 以应用皮肤失败：{error}"))
}

async fn inject_skin(root: PathBuf, skin_id: &str) -> Result<(), String> {
    let theme = codex_theme_engine::theme::resolve_theme_dir(&root, skin_id)
        .map_err(|error| format!("读取皮肤失败：{error}"))?;
    let payload = codex_theme_engine::payload::build_payload(&theme)
        .map_err(|error| format!("生成皮肤注入内容失败：{error}"))?;
    let targets =
        codex_theme_engine::cdp::connect_codex_targets(theme_cdp_port(), Duration::from_secs(45))
            .await
            .map_err(|error| {
                format!("无法连接 Codex 窗口以注入皮肤：{error}。请确认 Codex 已正常打开后重试。")
            })?;
    let mut applied = 0usize;
    for target in targets {
        if target.session.evaluate(&payload.payload).await.is_ok() {
            applied += 1;
        }
        target.session.close();
    }
    if applied == 0 {
        Err("没有 Codex 窗口接受皮肤注入。请确认 Codex 已正常打开后重试。".to_string())
    } else {
        Ok(())
    }
}

/// Apply a skin's native settings, restart Codex with loopback CDP, and inject.
#[tauri::command]
pub async fn apply_skin_package(skin_id: String, confirm: bool) -> Result<(), String> {
    if !confirm {
        return Err("应用皮肤需要用户明确确认".to_string());
    }
    let root = themes_root();
    let native = native_paths();
    let active = active_path();
    let id = skin_id.clone();
    let apply_root = root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = super::codex_runtime::acquire_operation_lock("apply_skin_package")?;
        let target = super::codex_runtime::runtime_target_for_launch()?;
        let dir = codex_theme_engine::theme::resolve_theme_dir(&apply_root, &id)
            .map_err(|error| format!("读取皮肤失败：{error}"))?;
        let loaded = codex_theme_engine::theme::load_theme(&dir)
            .map_err(|error| format!("读取皮肤失败：{error}"))?;
        if !super::codex_runtime::renderer_unlock_available(&target.installed) {
            return Err(MSIX_CUSTOM_HOME_MESSAGE.to_string());
        }
        super::codex_runtime::close_codex_for_restart(&target.installed)?;
        if let Some(block) = loaded.codex_theme.as_ref() {
            if block.is_object() {
                let parsed = codex_theme_engine::codex_theme::parse_codex_theme(
                    block,
                    codex_theme_engine::codex_theme::ValidateOptions {
                        require_code_theme_ids: false,
                        ..Default::default()
                    },
                )
                .map_err(|e| format!("codexTheme 校验失败: {e}"))?;
                codex_theme_engine::native::backup_native_theme(&native)
                    .map_err(|e| format!("备份 Codex 原生外观设置失败：{e}"))?;
                // Derived from one observation and committed against it, so
                // a switch that writes config.toml meanwhile is not lost.
                let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                    .map_err(|e| format!("读取 Codex 配置失败：{e}"))?;
                let current = snapshots
                    .config_text()
                    .map_err(|e| format!("读取 Codex 配置失败：{e}"))?
                    .to_string();
                let planned = codex_theme_engine::native::plan_native_config(
                    &current,
                    &codex_theme_engine::native::apply_plan(&parsed),
                )
                .map_err(|e| format!("生成 Codex 外观配置失败：{e}"))?;
                crate::codex_live_write::plan_with_snapshots(
                    crate::codex_live_write::CodexLiveWrite::config_only(&planned),
                    snapshots,
                )
                .and_then(|plan| plan.commit())
                .map_err(|e| format!("写入 Codex 配置失败：{e}"))?;
            }
        }
        super::codex_runtime::launch_codex_with_config(
            &target,
            codex_win_engine::LaunchOptions {
                disable_codex_self_updates: true,
                remote_debugging_port: Some(theme_cdp_port()),
                ..Default::default()
            },
        )
        .map_err(|error| format!("重启 Codex 以应用皮肤失败：{error}"))
    })
    .await
    .map_err(|error| format!("应用皮肤的任务被中断：{error}"))??;
    inject_skin(root, &skin_id).await?;
    // Acquiring the lock can wait, so keep it off the async executor.
    tauri::async_runtime::spawn_blocking(move || {
        let _selection_guard = super::codex_runtime::acquire_operation_lock("save_active_skin")
            .map_err(|reason| format!("皮肤已应用，但保存选择失败：{reason}"))?;
        crate::config::atomic_write(&active, skin_id.as_bytes())
            .map_err(|error| format!("皮肤已应用，但保存选择失败：{error}"))
    })
    .await
    .map_err(|error| format!("保存皮肤选择的任务被中断：{error}"))?
}

/// Try a skin live without changing native settings or the persisted selection.
#[tauri::command]
pub async fn try_skin_package(skin_id: String, confirm: bool) -> Result<(), String> {
    if !confirm {
        return Err("试穿皮肤需要用户明确确认".to_string());
    }
    let root = themes_root();
    tauri::async_runtime::spawn_blocking(move || {
        // Must take the same cross-process lock as apply/restore/install: this
        // closes and relaunches Codex, which can otherwise race an in-flight
        // runtime update/install that is mid rename-swap on the same install
        // root (the update would see its freshly-launched process holding the
        // directory open and fail, or trigger a spurious auto-rollback).
        let _guard = super::codex_runtime::acquire_operation_lock("try_skin_package")?;
        let target = super::codex_runtime::runtime_target_for_launch()?;
        close_and_launch(&target, theme_cdp_port())
    })
    .await
    .map_err(|error| format!("试穿皮肤的任务被中断：{error}"))??;
    inject_skin(root, &skin_id).await
}

/// Restore stock Codex rendering and the original native appearance settings.
#[tauri::command]
pub async fn restore_skin_package(confirm: bool) -> Result<(), String> {
    if !confirm {
        return Err("恢复 Codex 默认外观需要用户明确确认".to_string());
    }
    let native = native_paths();
    let active = active_path();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = super::codex_runtime::acquire_operation_lock("restore_skin_package")?;
        let target = super::codex_runtime::runtime_target_for_launch()?;
        super::codex_runtime::close_codex_for_restart(&target.installed)
            .map_err(|error| format!("恢复外观前无法关闭 Codex：{error}"))?;
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex 配置失败：{e}"))?;
        let current = snapshots
            .config_text()
            .map_err(|e| format!("读取 Codex 配置失败：{e}"))?
            .to_string();
        if let Some(planned) = codex_theme_engine::native::planned_restore_text(&native, &current)
            .map_err(|error| format!("生成恢复后的 Codex 配置失败：{error}"))?
        {
            crate::codex_live_write::plan_with_snapshots(
                crate::codex_live_write::CodexLiveWrite::config_only(&planned),
                snapshots,
            )
            .and_then(|plan| plan.commit())
            .map_err(|error| format!("写入 Codex 配置失败：{error}"))?;
            codex_theme_engine::native::drop_backup(&native)
                .map_err(|error| format!("清理外观备份失败：{error}"))?;
        }
        super::codex_runtime::launch_codex_with_config(
            &target,
            codex_win_engine::LaunchOptions::default(),
        )
        .map_err(|error| format!("已恢复 Codex 默认外观，但重启 Codex 失败：{error}"))?;
        if active.exists() {
            std::fs::remove_file(active)
                .map_err(|error| format!("无法清除当前皮肤选择：{error}"))?;
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("恢复外观的任务被中断：{error}"))?
}

#[cfg(test)]
mod tests {
    #[test]
    fn catalog_errors_are_plain_chinese_and_keep_their_cause() {
        let error = super::parse_catalog("not json").expect_err("invalid JSON is rejected");
        assert!(error.starts_with("皮肤目录格式无效："), "{error}");
        assert!(
            error.contains("expected"),
            "the parser's reason is kept: {error}"
        );

        let error = super::catalog_asset_url("../escape.codexskin").expect_err("unsafe path");
        assert!(error.contains("不安全"), "{error}");
        assert!(error.contains("../escape.codexskin"), "{error}");
        assert_eq!(
            super::catalog_asset_url("packs/aurora.codexskin").as_deref(),
            Ok("https://skins.agentsmirror.com/packs/aurora.codexskin")
        );
        assert!(super::catalog_too_large_message().contains("8 MiB"));
    }

    /// The catalog picks the pack URL and its SHA-256, so a redirect through
    /// plain HTTP is refused before the hop is requested.
    #[tokio::test]
    async fn the_catalog_fetch_refuses_a_plain_http_redirect_hop() {
        use crate::proxy::http_client::download_redirect_fixture::{start, START_URL};

        let fixture = start().await;
        let error = super::fetch_catalog_text_from(&fixture.client, START_URL)
            .await
            .expect_err("a plain-HTTP hop must be refused");
        assert!(
            error.starts_with("无法读取皮肤目录：服务器重定向无效"),
            "{error}"
        );
        assert_eq!(fixture.target_hits(), 0);
    }

    #[test]
    fn skin_commands_keep_underlying_causes_and_chinese_launch_errors() {
        let source = include_str!("skin_catalog.rs")
            .split("mod tests {")
            .next()
            .expect("source before tests");
        // Every failure keeps its cause instead of replacing it wholesale.
        assert!(!source.contains("map_err(|_|"));
        // Launch-path failures from the runtime are already plain Chinese.
        assert!(source.contains("重启 Codex 以应用皮肤失败：{error}"));
        assert!(source.contains("已恢复 Codex 默认外观，但重启 Codex 失败：{error}"));
        assert!(source.contains("super::codex_runtime::close_codex_for_restart(&target.installed)"));
        for english in [
            "Could not",
            "The skin",
            "Install Codex before",
            "requires explicit confirmation",
            "was interrupted",
        ] {
            assert!(!source.contains(english), "{english}");
        }
    }

    /// Like the runtime commands, the skin commands that close and relaunch
    /// Codex first finish or undo an interrupted layout migration, under the
    /// same operation lock, before they look for the install.
    #[test]
    fn skin_relaunches_resolve_the_runtime_target_under_the_lock() {
        let source = include_str!("skin_catalog.rs")
            .split("mod tests {")
            .next()
            .expect("source before tests");
        for lock in [
            "\"apply_skin_package\"",
            "\"try_skin_package\"",
            "\"restore_skin_package\"",
        ] {
            let body = source
                .split(&format!("acquire_operation_lock({lock})?;"))
                .nth(1)
                .unwrap_or_else(|| panic!("{lock} takes the operation lock"));
            assert!(
                body.trim_start().starts_with(
                    "let target = super::codex_runtime::runtime_target_for_launch()?;"
                ),
                "{lock} must use the configured runtime target"
            );
        }
        assert!(!source.contains("detect_managed_codex("));
    }

    #[test]
    fn merge_catalog_includes_custom_local_skins_and_falls_back_offline() {
        use codex_theme_engine::theme::{ThemeMeta, ThemeSummary};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let catalog_skin = super::CatalogSkin {
            id: "aurora".to_string(),
            name: "Aurora".to_string(),
            description: "Online skin".to_string(),
            version: "1.0.0".to_string(),
            author: "Catalog".to_string(),
            appearance: Some("dark".to_string()),
            license: Some("MIT".to_string()),
            category: Some("minimal".to_string()),
            codex_verified: Some("0.157".to_string()),
            bytes: 1024,
            sha256: "a".repeat(64),
            pack: "packs/aurora.codexskin".to_string(),
            preview: "previews/aurora.png".to_string(),
            installed: false,
            applied: false,
            platform_supported: true,
        };
        let local_catalog_theme = ThemeSummary {
            id: "aurora".to_string(),
            name: "Aurora Local".to_string(),
            description: "Local copy".to_string(),
            dir: PathBuf::from("/tmp/aurora"),
            has_native_theme: true,
            colors: BTreeMap::new(),
            preview: None,
            meta: ThemeMeta {
                version: Some("1.0.0".to_string()),
                ..Default::default()
            },
        };
        let local_custom_theme = ThemeSummary {
            id: "my-custom-skin".to_string(),
            name: "My Custom Skin".to_string(),
            description: "Imported locally".to_string(),
            dir: PathBuf::from("/tmp/my-custom-skin"),
            has_native_theme: false,
            colors: BTreeMap::new(),
            preview: None,
            meta: ThemeMeta {
                version: Some("2.1.0".to_string()),
                author: Some("Local Author".to_string()),
                appearance: Some("light".to_string()),
                license: Some("MIT".to_string()),
                ..Default::default()
            },
        };

        // 1. Online catalog + custom local skin: catalog skin marked installed, custom skin appended.
        let merged = super::merge_catalog_with_local_themes(
            Ok(vec![catalog_skin.clone()]),
            vec![local_catalog_theme.clone(), local_custom_theme.clone()],
            Some("my-custom-skin"),
        )
        .expect("merged list");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "aurora");
        assert!(merged[0].installed);
        assert!(!merged[0].applied);
        assert_eq!(merged[0].preview, "previews/aurora.png");
        assert_eq!(merged[1].id, "my-custom-skin");
        assert_eq!(merged[1].name, "My Custom Skin");
        assert_eq!(merged[1].version, "2.1.0");
        assert_eq!(merged[1].author, "Local Author");
        assert_eq!(merged[1].preview, "");
        assert!(merged[1].installed);
        assert!(merged[1].applied);

        // 2. Offline catalog failure with local themes installed returns the local skins instead of erroring.
        let offline = super::merge_catalog_with_local_themes(
            Err("无法读取皮肤目录：网络不可用".to_string()),
            vec![local_catalog_theme, local_custom_theme],
            Some("aurora"),
        )
        .expect("offline fallback returns installed themes");
        assert_eq!(offline.len(), 2);
        assert_eq!(offline[0].id, "aurora");
        assert!(offline[0].installed);
        assert!(offline[0].applied);
        assert_eq!(offline[0].preview, "");
        assert_eq!(offline[1].id, "my-custom-skin");
        assert!(offline[1].installed);
        assert!(!offline[1].applied);

        // 3. Offline catalog failure with no local skins propagates the fetch error.
        let err = super::merge_catalog_with_local_themes(
            Err("无法读取皮肤目录：网络不可用".to_string()),
            Vec::new(),
            None,
        )
        .expect_err("offline with no local themes must return fetch error");
        assert!(err.contains("网络不可用"), "{err}");

        // 4. Duplicate local theme IDs (e.g. manually copied subdirectories) are deduplicated
        //    both when merged with an online catalog and during offline fallback.
        let dup_first = ThemeSummary {
            id: "dup-local".to_string(),
            name: "First Copy".to_string(),
            description: "First".to_string(),
            dir: PathBuf::from("/tmp/dup-a"),
            has_native_theme: false,
            colors: BTreeMap::new(),
            preview: None,
            meta: ThemeMeta::default(),
        };
        let dup_second = ThemeSummary {
            id: "dup-local".to_string(),
            name: "Second Copy".to_string(),
            description: "Second".to_string(),
            dir: PathBuf::from("/tmp/dup-b"),
            has_native_theme: false,
            colors: BTreeMap::new(),
            preview: None,
            meta: ThemeMeta::default(),
        };
        let dedup_online = super::merge_catalog_with_local_themes(
            Ok(vec![catalog_skin]),
            vec![dup_first.clone(), dup_second.clone()],
            None,
        )
        .expect("online dedup");
        assert_eq!(dedup_online.len(), 2);
        assert_eq!(dedup_online[1].id, "dup-local");
        assert_eq!(dedup_online[1].name, "First Copy");

        let dedup_offline = super::merge_catalog_with_local_themes(
            Err("offline".to_string()),
            vec![dup_first, dup_second],
            Some("dup-local"),
        )
        .expect("offline dedup");
        assert_eq!(dedup_offline.len(), 1);
        assert_eq!(dedup_offline[0].id, "dup-local");
        assert_eq!(dedup_offline[0].name, "First Copy");
        assert!(dedup_offline[0].applied);
    }
}
