mod agy_config;
mod app_config;
mod app_store;
mod auto_launch;
mod builtin_templates;
mod claude_accounts;
mod claude_desktop_config;
mod claude_desktop_history;
mod claude_desktop_paths;
mod claude_mcp;
mod claude_plugin;
mod codebuddy_config;
mod codex_accounts;
mod codex_cdp;
mod codex_common_projection;
mod codex_config;
mod codex_history_migration;
mod codex_key_ownership;
mod codex_live_write;
mod codex_state_db;
mod commands;
mod config;
mod config_health;
mod copilot_config;
mod database;
mod deeplink;
mod dsh_config;
mod error;
mod gemini_config;
mod gemini_mcp;
mod gemini_session;
mod grok_config;
mod hermes_config;
mod init_status;
mod jsonc_document;
mod kimi_config;
mod kimi_session;
mod lightweight;
#[cfg(target_os = "linux")]
mod linux_fix;
mod managed_prompts;
mod mcode_config;
mod proxy_marker;

mod mcp;
mod model_capabilities;
mod oauth_callback;
mod official_account_meta;
mod omp_config;
mod openclaw_config;
mod opencode_config;
mod panic_hook;
mod pi_config;
mod process_utils;
pub mod product_policy;
mod prompt;
mod prompt_files;
mod provider;
mod provider_defaults;
mod provider_dto;
mod proxy;
mod security_limits;
mod services;
mod session_manager;
mod settings;
mod store;
mod sync_utils;
#[cfg(test)]
mod test_support;
mod tool_registry;
mod window_fit;
mod workbuddy_config;

mod tray;
#[cfg(target_os = "windows")]
mod tray_panel;
mod usage_events;
mod usage_script;

pub use app_config::{AppType, InstalledSkill, McpApps, McpServer, MultiAppConfig, SkillApps};
pub use codex_config::{get_codex_auth_path, get_codex_config_path, write_codex_live_atomic};
pub use commands::open_provider_terminal;
pub use commands::*;
pub use config::{get_claude_mcp_path, get_claude_settings_path, read_json_file};
pub use database::{Database, Profile};
pub use deeplink::{import_provider_from_deeplink, parse_deeplink_url, DeepLinkImportRequest};
pub use error::AppError;
pub use grok_config::get_grok_config_path;
pub use mcp::{
    import_from_claude, import_from_codex, import_from_gemini, import_from_grokbuild,
    remove_server_from_claude, remove_server_from_codex, remove_server_from_gemini,
    remove_server_from_grokbuild, sync_enabled_to_claude, sync_enabled_to_gemini,
    sync_single_server_to_claude, sync_single_server_to_codex, sync_single_server_to_gemini,
    sync_single_server_to_grokbuild, CodexMcpLedger,
};
pub use prompt::Prompt;
pub use provider::{Provider, ProviderMeta};
pub use services::{
    profile::{ProfilePayload, ProfileScope, ProfileService},
    provider::reapply_current_codex_official_live,
    skill::{migrate_skills_to_ssot, ImportSkillSelection},
    ConfigService, EndpointLatency, McpService, PromptService, ProviderService, ProxyService,
    SkillService, SpeedtestService,
};
pub use settings::{update_settings, AppSettings};
pub use store::AppState;
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use std::{fmt, sync::Arc};
#[cfg(target_os = "macos")]
use tauri::image::Image;
use tauri::tray::{TrayIconBuilder, TrayIconEvent};
use tauri::RunEvent;
use tauri::{Emitter, Manager};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

// Cache only E_INVALIDARG for our fixed, well-formed attribute/value pairs:
// older Windows versions do not implement every DWM attribute. Other failures
// (including transient composition/handle errors) must remain visible/retryable.
#[cfg(any(target_os = "windows", test))]
fn apply_supported_dwm_attribute(
    unsupported: &std::sync::Mutex<bool>,
    name: &str,
    apply: impl FnOnce() -> i32,
) {
    let mut unsupported = unsupported.lock().unwrap_or_else(|e| e.into_inner());
    if *unsupported {
        return;
    }
    let result = apply();
    if result == -2147024809 {
        *unsupported = true;
        log::debug!("Windows DWM 属性不受支持，停止重试 {name}: HRESULT={result}");
    } else if result < 0 {
        log::warn!("Windows DWM {name}失败: HRESULT={result}");
    }
}

#[cfg(target_os = "windows")]
fn apply_windows_rounded_corners(window: &tauri::WebviewWindow) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
        DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};

    let Ok(hwnd) = window.hwnd() else {
        log::warn!("无法取得主窗口句柄，未应用 Windows 圆角");
        return;
    };
    let preference = DWMWCP_ROUND;
    static CORNER_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&CORNER_UNSUPPORTED, "圆角设置", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&preference as *const i32).cast(),
            std::mem::size_of_val(&preference) as u32,
        )
    });

    // A transparent borderless window otherwise keeps DWM's non-client drop
    // shadow even when Tauri's `shadow` option is disabled. The window region
    // below owns the visible rounded outline, so non-client rendering is not
    // needed and would only add a dark halo outside the app surface.
    let nc_rendering_policy = DWMNCRP_DISABLED;
    static NC_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&NC_UNSUPPORTED, "关闭非客户区渲染", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_NCRENDERING_POLICY as u32,
            (&nc_rendering_policy as *const i32).cast(),
            std::mem::size_of_val(&nc_rendering_policy) as u32,
        )
    });

    let border_color = DWMWA_COLOR_NONE;
    static BORDER_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&BORDER_UNSUPPORTED, "关闭强调边框", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_BORDER_COLOR as u32,
            (&border_color as *const u32).cast(),
            std::mem::size_of_val(&border_color) as u32,
        )
    });

    // Let Tauri keep the native resize/minimize/maximize capabilities.
    // A maximized window must fill its work area without rounded clipping.
    if window.is_maximized().unwrap_or(false) {
        unsafe { SetWindowRgn(hwnd.0 as _, std::ptr::null_mut(), 1) };
        return;
    }

    // Windows 10 and some borderless/transparent window configurations ignore
    // DWMWA_WINDOW_CORNER_PREFERENCE. A real window region keeps the portable
    // build rounded on those systems as well, and is recalculated on resize.
    let Ok(size) = window.outer_size() else {
        log::warn!("无法取得主窗口尺寸，未应用 Windows 兼容圆角");
        return;
    };
    let scale_factor = window.scale_factor().unwrap_or(1.0);
    let diameter = (32.0 * scale_factor).round().max(1.0) as i32;
    // GDI excludes the right/bottom bounds. Keep the region aligned with the
    // actual viewport; adding a pixel shifts the bottom/right corner arcs.
    let region = unsafe {
        CreateRoundRectRgn(
            0,
            0,
            size.width as i32,
            size.height as i32,
            diameter,
            diameter,
        )
    };
    if region.is_null() {
        log::warn!("创建 Windows 兼容圆角区域失败");
        return;
    }

    // SetWindowRgn owns the region after success; only delete it on failure.
    if unsafe { SetWindowRgn(hwnd.0 as _, region, 1) } == 0 {
        unsafe { DeleteObject(region as _) };
        log::warn!("应用 Windows 兼容圆角区域失败");
    }
}

#[cfg(target_os = "windows")]
fn set_windows_app_user_model_id(app: &tauri::AppHandle) {
    let app_id = app.config().identifier.clone();
    let wide_app_id: Vec<u16> = app_id.encode_utf16().chain(std::iter::once(0)).collect();

    let result = unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(wide_app_id.as_ptr())
    };

    if result < 0 {
        log::warn!("设置 Windows AppUserModelID 失败: 0x{result:08X}");
    } else {
        log::debug!("Windows AppUserModelID 已设置为 {app_id}");
    }
}

pub(crate) struct RedactedUrl<'a> {
    url: &'a str,
    known_secrets: &'a [String],
}

impl fmt::Display for RedactedUrl<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&redact_url_for_log_with_secrets(
            self.url,
            self.known_secrets,
        ))
    }
}

/// 为日志提供惰性 URL 脱敏包装；只有日志实际输出时才解析和重建 URL。
pub(crate) fn url_for_log(url: &str) -> RedactedUrl<'_> {
    RedactedUrl {
        url,
        known_secrets: &[],
    }
}

/// 为持有确切认证材料的调用方提供优先精确匹配、再启发式兜底的 URL 脱敏。
pub(crate) fn url_for_log_with_secrets<'a>(
    url: &'a str,
    known_secrets: &'a [String],
) -> RedactedUrl<'a> {
    RedactedUrl { url, known_secrets }
}

/// 已知密钥参与子串脱敏的最短长度：过短的值(如 "api")当作子串会误伤无关文本，
/// 所以只对足够长、几乎不可能是普通词的值做替换。
const MIN_KNOWN_SECRET_LEN: usize = 8;

/// 唯一的密钥脱敏原语：把字符串里出现的、我们确切握有的密钥值替换为 [REDACTED]。
/// 不做任何“看起来像密钥”的形状猜测——只隐藏已知值，天然收敛、不误伤正常路径。
fn redact_known_secrets(text: &str, known_secrets: &[String]) -> String {
    let mut output = text.to_string();
    for secret in known_secrets {
        if secret.chars().count() >= MIN_KNOWN_SECRET_LEN {
            output = output.replace(secret.as_str(), "[REDACTED]");
        }
    }
    output
}

/// 无 scheme 的裸 authority 形态(如 `user:pass@host/path`)剥掉 userinfo：
/// 仅当 `@` 出现在第一个 `/`、`?` 或 `#` 之前时才视为凭据。
fn strip_bare_userinfo(input: &str) -> &str {
    // authority 在第一个 `/`、`?` 或 `#` 处结束；三者任一早于 `@` 出现即非凭据。
    let authority_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    match input[..authority_end].rfind('@') {
        Some(at) => &input[at + 1..],
        None => input,
    }
}

pub(crate) fn redact_url_for_log(url_str: &str) -> String {
    redact_url_for_log_with_secrets(url_str, &[])
}

/// 为日志脱敏 URL：剥掉 userinfo(user:pass@) 与整个 query/fragment，保留
/// scheme/host/port/path 供诊断(如 base_url 配错路径导致 404)，最后再抹掉已知密钥值。
pub(crate) fn redact_url_for_log_with_secrets(url_str: &str, known_secrets: &[String]) -> String {
    let scheme_relative = url_str.starts_with("//");
    let parsed = if scheme_relative {
        url::Url::parse(&format!("https:{url_str}"))
    } else {
        url::Url::parse(url_str)
    };

    let sanitized = match parsed {
        Ok(mut url) if url.has_host() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            let rendered = url.as_str();
            if scheme_relative {
                rendered
                    .strip_prefix("https:")
                    .unwrap_or(rendered)
                    .to_string()
            } else {
                rendered.to_string()
            }
        }
        _ => {
            // 解析失败(相对路径、含裸 userinfo 的非法 URL 等)：丢掉 query/fragment，
            // 尽力剥掉 userinfo，其余原样保留。
            let without_tail = url_str.split(['?', '#']).next().unwrap_or(url_str);
            strip_bare_userinfo(without_tail).to_string()
        }
    };

    redact_known_secrets(&sanitized, known_secrets)
}

/// 只保留 `scheme://host:port`，丢掉 path/query/userinfo。用于我们手里没有任何
/// 已知密钥可脱敏 path 的场景——凭据可能整个内嵌在 base_url 的 path 里，此时
/// 记录 path 无法保证不泄漏，只能退回到 origin。
pub(crate) fn redact_url_origin_for_log(url_str: &str) -> String {
    let scheme_relative = url_str.starts_with("//");
    let parsed = if scheme_relative {
        url::Url::parse(&format!("https:{url_str}"))
    } else {
        url::Url::parse(url_str)
    };

    match parsed {
        Ok(url) if url.has_host() => {
            let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
            if scheme_relative {
                format!("//{authority}")
            } else {
                format!("{}://{authority}", url.scheme())
            }
        }
        _ => "[invalid target]".to_string(),
    }
}

fn runtime_log_level_allows(level: log::Level, max_level: log::LevelFilter) -> bool {
    max_level.to_level().is_some_and(|maximum| level <= maximum)
}

/// 统一处理 Chimera++ 与旧版 CC Switch 深链接 URL。
///
/// - 解析 URL
/// - 向前端发射 `deeplink-import` / `deeplink-error` 事件
/// - 可选：在成功时聚焦主窗口
fn handle_deeplink_url(
    app: &tauri::AppHandle,
    url_str: &str,
    focus_main_window: bool,
    source: &str,
) -> bool {
    if !crate::product_policy::accepts_deep_link(url_str) {
        return false;
    }

    log::info!(
        "✓ Deep link URL detected from {source}: {}",
        url_for_log(url_str)
    );

    match crate::deeplink::parse_deeplink_url(url_str) {
        Ok(request) => {
            log::info!(
                "✓ Successfully parsed deep link: resource={}, app={:?}, name={:?}",
                request.resource,
                request.app,
                request.name
            );

            if let Err(error) = crate::deeplink::ensure_targets_allowed(&request) {
                log::warn!("Deep link for a tool that is not enabled was ignored: {error}");
                commands::record_deeplink_refusal(app, "DEEP_LINK_TARGET_UNAVAILABLE", url_str);
            } else if let Err(error) = commands::queue_deeplink(app, url_str, request) {
                log::error!("Failed to queue deep link: {error}");
                commands::record_deeplink_refusal(app, error, url_str);
            } else if let Err(e) = app.emit("deeplink-import", ()) {
                log::error!("✗ Failed to emit deeplink-import event: {e}");
            } else {
                log::info!("✓ Emitted deeplink-import event to frontend");
            }
        }
        Err(e) => {
            log::error!(
                "✗ Failed to parse deep link URL from {source}: {} ({e})",
                redact_url_origin_for_log(url_str)
            );

            // The frontend learns the reason code only: query, fragment and
            // embedded base64/API credentials in the link are untrusted, and a
            // redacted origin still names the site the user just came from.
            commands::record_deeplink_refusal(app, "DEEP_LINK_PARSE_FAILED", url_str);
        }
    }

    // Unconditional on the outcome: a refused link must still bring the window
    // up, otherwise the reason is told to a window nobody can see.
    if focus_main_window {
        if let Some(window) = app.get_webview_window("main") {
            #[cfg(target_os = "windows")]
            {
                let _ = window.set_skip_taskbar(false);
            }
            let _ = window.unminimize();
            window_fit::fit_to_work_area(&window);
            let _ = window.show();
            #[cfg(target_os = "windows")]
            {
                let _ = window.set_decorations(false);
                let _ = window.set_shadow(false);
                apply_windows_rounded_corners(&window);
            }
            let _ = window.set_focus();
            #[cfg(target_os = "linux")]
            {
                linux_fix::nudge_main_window(window.clone());
            }
            log::info!("✓ Window shown and focused");
        }
    }

    true
}

/// 更新托盘菜单的Tauri命令
#[tauri::command]
async fn update_tray_menu(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    tray::update_tray_menu_async(&app, state.inner()).await
}

fn guard_non_main_invoke(
    handler: impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    move |invoke: tauri::ipc::Invoke<tauri::Wry>| {
        let webview = invoke.message.webview();
        let label = webview.label();
        if label != "main" {
            let allowed = matches!(
                invoke.message.command(),
                "get_tray_panel"
                    | "tray_panel_action"
                    | "switch_tray_line"
                    | "get_usage_summary"
                    | "get_usage_trends"
            );
            if !allowed {
                invoke.resolver.reject("当前窗口无权调用此命令");
                return true;
            }
        }
        handler(invoke)
    }
}

#[cfg(target_os = "macos")]
fn macos_tray_icon() -> Option<Image<'static>> {
    const ICON_BYTES: &[u8] = include_bytes!("../icons/tray/macos/statusbar_template_3x.png");

    match Image::from_bytes(ICON_BYTES) {
        Ok(icon) => Some(icon),
        Err(err) => {
            log::warn!("Failed to load macOS tray icon: {err}");
            None
        }
    }
}

/// Pi (when this build offers it) and oh-my-pi, whose AGENTS.md the prompt
/// library manages.
fn pi_family_prompt_apps() -> Vec<crate::prompt_files::PromptApp> {
    use crate::app_config::AppType;
    use crate::prompt_files::PromptApp;
    let mut apps = Vec::new();
    if product_policy::require_app(&AppType::Pi).is_ok() {
        apps.push(PromptApp::Tool(AppType::Pi));
    }
    if product_policy::require(product_policy::Capability::MultiTool).is_ok() {
        apps.push(PromptApp::Omp);
    }
    apps
}

/// Serialises second-launch handling so rapid double-clicks cannot rebuild or
/// focus the main window concurrently.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
static SECOND_INSTANCE_WORK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What happens when the user starts Chimera++ again while it is running:
/// leave lightweight mode, hand over any deep link, and focus the window.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn handle_second_instance(
    app: &tauri::AppHandle,
    args: Vec<String>,
    #[cfg(target_os = "windows")] intent: u64,
) {
    log::info!("=== Single Instance Callback Triggered ===");
    log::debug!("Args count: {}", args.len());
    for (i, arg) in args.iter().enumerate() {
        log::debug!("  arg[{i}]: {}", url_for_log(arg));
    }

    #[cfg(target_os = "windows")]
    if let Err(error) = tray_panel::activate_main_from_worker(app, intent) {
        log::error!("打开主窗口失败: {error}");
    }
    #[cfg(not(target_os = "windows"))]
    if crate::lightweight::is_lightweight_mode() {
        if let Err(e) = crate::lightweight::show_main_window(app) {
            log::error!("退出轻量模式重建窗口失败: {e}");
        }
    }

    // Check for deep link URL in args (mainly for Windows/Linux command line)
    let mut found_deeplink = false;
    for arg in &args {
        if handle_deeplink_url(app, arg, false, "single_instance args") {
            found_deeplink = true;
        }
    }

    if !found_deeplink {
        log::info!(
            "ℹ No deep link URL found in args (this is expected on macOS when launched via system)"
        );
    }

    #[cfg(not(target_os = "windows"))]
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        window_fit::fit_to_work_area(&window);
        let _ = window.show();
        let _ = window.set_focus();
        #[cfg(target_os = "linux")]
        {
            linux_fix::nudge_main_window(window.clone());
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 设置 panic hook，在应用崩溃时记录日志到 Chimera++ 配置目录。
    panic_hook::setup_panic_hook();

    let mut builder = tauri::Builder::default()
        .manage(commands::PendingDeepLinks::default())
        .manage(commands::DeepLinkRefusals::default())
        // 后台暂存的更新包（内存态，见 commands::StagedUpdate 的说明）。注册在
        // Builder 层而不是 setup 里：数据库版本过新时 setup 会提前返回，而恢复界面
        // 的「升级应用」恰恰要用它。
        .manage(commands::StagedUpdateState(Arc::new(
            tokio::sync::Mutex::new(commands::StagedUpdate::default()),
        )));

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // On Windows this callback runs on the thread that received the
            // second launch's WM_COPYDATA message. Rebuilding a WebView2 window
            // there blocks that thread (and with it the tray), so the work moves
            // to a worker and runs one launch at a time.
            let app = app.clone();
            #[cfg(target_os = "windows")]
            let intent = tray_panel::request_main_activation();
            tauri::async_runtime::spawn_blocking(move || {
                let _serialized = SECOND_INSTANCE_WORK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                handle_second_instance(
                    &app,
                    args,
                    #[cfg(target_os = "windows")]
                    intent,
                );
            });
        }));
    }

    let builder = builder
        // 注册 deep-link 插件（处理 macOS AppleEvent 和其他平台的深链接）
        .plugin(tauri_plugin_deep_link::init())
        // 拦截窗口关闭：根据设置决定是否最小化到托盘
        .on_window_event(|window, event| {
            #[cfg(target_os = "windows")]
            if window.label() == tray_panel::LABEL {
                match event {
                    // Ignore a stale focus-loss notification if the same
                    // panel was already reopened by a subsequent click.
                    tauri::WindowEvent::Focused(false) if !window.is_focused().unwrap_or(false) => {
                        let _ = window.hide();
                    }
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        tray_panel::hide(window.app_handle());
                    }
                    _ => {}
                }
                return;
            }
            #[cfg(target_os = "windows")]
            if matches!(
                event,
                tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::ScaleFactorChanged { .. }
                    | tauri::WindowEvent::Focused(true)
            ) {
                if let Some(webview_window) = window.app_handle().get_webview_window(window.label()) {
                    apply_windows_rounded_corners(&webview_window);
                }
            }

            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // 数据库版本过新的恢复模式下没有托盘可唤回，关闭即退出，避免应用隐身后台
                let in_db_recovery = crate::init_status::get_init_error()
                    .map(|p| p.kind.as_deref() == Some("db_version_too_new"))
                    .unwrap_or(false);
                if in_db_recovery {
                    api.prevent_close();
                    window.app_handle().exit(0);
                    return;
                }

                let settings = crate::settings::get_settings();

                if settings.minimize_to_tray_on_close {
                    api.prevent_close();
                    if settings.lightweight_on_close {
                        // The frontend checks edits and active operations before destruction.
                        // If it is not ready, leave the window intact rather than lose state.
                        if let Err(error) = crate::lightweight::request_close(window.app_handle(), false) {
                            log::error!("请求轻量关闭失败: {error}");
                        }
                    } else if let Err(error) = crate::lightweight::hide_main_window(
                        window.app_handle(),
                        crate::lightweight::main_activation(),
                    ) {
                        log::error!("隐藏主窗口失败: {error}");
                    }
                } else {
                    api.prevent_close();
                    window.app_handle().exit(0);
                }
            }
        })
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(window_state_flags())
                .with_denylist(&["tray-panel"])
                .build(),
        )
        .setup(|app| {
            let _ = rustls::crypto::ring::default_provider().install_default();

            // 预先刷新 Store 覆盖配置，确保后续路径读取正确（日志/数据库等）
            app_store::refresh_app_config_dir_override(app.handle());
            panic_hook::init_app_config_dir(crate::config::get_app_config_dir());

            // 初始化日志（输出到 <app_config_dir>/logs/chimera-plus-plus.log，
            // 文件名取自 product_policy::PRODUCT_LOG_FILE）
            {
                use tauri_plugin_log::{RotationStrategy, Target, TargetKind, TimezoneStrategy};

                let log_dir = panic_hook::get_log_dir();

                // 确保日志目录存在
                if let Err(e) = std::fs::create_dir_all(&log_dir) {
                    eprintln!("创建日志目录失败: {e}");
                }

                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        // 底层保留 Trace 能力，便于加载用户配置后动态调高级别。
                        // 插件注册后会立即把全局级别收紧到 Info，避免启动阶段全量 Trace。
                        .level(log::LevelFilter::Trace)
                        // plugin-log 的前端 command 会直达 logger，绕过 log 宏的全局
                        // max_level；在分发层补一次过滤，确保动态总开关同样约束前端日志。
                        .filter(|metadata| {
                            runtime_log_level_allows(metadata.level(), log::max_level())
                        })
                        .targets([
                            Target::new(TargetKind::Stdout),
                            Target::new(TargetKind::Folder {
                                path: log_dir,
                                file_name: Some(product_policy::PRODUCT_LOG_FILE.into()),
                            }),
                        ])
                        // KeepSome(4) 保留 4 个轮转归档，加上当前文件最多约 100 MiB。
                        // 轮转仅按大小触发；跨重启继续追加，不再丢失上一次运行的日志。
                        .rotation_strategy(RotationStrategy::KeepSome(4))
                        .max_file_size(20 * 1024 * 1024)
                        .timezone_strategy(TimezoneStrategy::UseLocal)
                        .build(),
                )?;

                // 用户配置存在数据库中，数据库尚未打开时使用保守的 Info 级别。
                log::set_max_level(log::LevelFilter::Info);
                log::info!(
                    "=== {} v{} started ===",
                    product_policy::PRODUCT_NAME,
                    env!("CARGO_PKG_VERSION")
                );
            }

            // 首次读取覆盖路径时 logger 尚未可用；此处重放一次，
            // 让 Store 损坏或路径无效等启动警告能够真正落盘。
            let _ = app_store::refresh_app_config_dir_override(app.handle());

            #[cfg(target_os = "windows")]
            {
                set_windows_app_user_model_id(app.handle());
                if let Some(window) = app.get_webview_window("main") {
                    apply_windows_rounded_corners(&window);
                }
            }

            // 注册 Updater 插件（桌面端）；放在 logger 之后，确保失败可诊断。
            #[cfg(desktop)]
            if product_policy::app_update_channel_configured() {
                if let Err(e) = app
                    .handle()
                    .plugin(tauri_plugin_updater::Builder::new().build())
                {
                    // 若配置不完整（如缺少 pubkey），跳过 Updater 而不中断应用
                    log::warn!("初始化 Updater 插件失败，已跳过：{e}");
                }
            } else {
                log::info!("Chimera++ 更新源尚未配置，未加载上游更新器");
            }

            // 注入 AppHandle 给 usage_events，让无 AppHandle 持有的写日志路径
            // 也能向前端推送 `usage-log-recorded`。
            // 放在日志系统初始化之后，确保 init 的日志能正常输出。
            usage_events::init(app.handle().clone());

            // 初始化数据库
            let app_config_dir = crate::config::get_app_config_dir();
            let db_path = app_config_dir.join(product_policy::PRODUCT_DATABASE_FILE);
            let json_path = app_config_dir.join("config.json");

            // 检查是否需要从 config.json 迁移到 SQLite
            let has_json = json_path.exists();
            let has_db = db_path.exists();

            // 如果需要迁移，先验证 config.json 是否可以加载（在创建数据库之前）
            // 这样如果加载失败用户选择退出，数据库文件还没被创建，下次可以正常重试
            let migration_config = if !has_db && has_json {
                log::info!("检测到旧版配置文件，验证配置文件...");

                // 循环：支持用户重试加载配置文件
                loop {
                    match crate::app_config::MultiAppConfig::load() {
                        Ok(config) => {
                            log::info!("✓ 配置文件加载成功");
                            break Some(config);
                        }
                        Err(e) => {
                            log::error!("加载旧配置文件失败: {e}");
                            // 弹出系统对话框让用户选择
                            if !show_migration_error_dialog(app.handle(), &e.to_string()) {
                                // 用户选择退出（此时数据库还没创建，下次启动可以重试）
                                log::info!("用户选择退出程序");
                                std::process::exit(1);
                            }
                            // 用户选择重试，继续循环
                            log::info!("用户选择重试加载配置文件");
                        }
                    }
                }
            } else {
                None
            };

            // 现在创建数据库（包含 Schema 迁移）
            //
            // 说明：从 v3.8.* 升级的用户通常会走到这里的 SQLite schema 迁移，
            // 若迁移失败（数据库损坏/权限不足/user_version 过新等），需要给用户明确提示，
            // 否则表现可能只是“应用打不开/闪退”。
            //
            // 预检：数据库版本过新时，必须先于任何 schema 写操作（create_tables 内含
            // DROP/ALTER 等 DDL）进入恢复界面，避免旧应用对读不懂的更新版 DB 落写。
            match crate::database::Database::stored_user_version_exceeds_supported(&db_path) {
                Ok(Some(version)) => {
                    log::warn!("数据库版本过新（v{version}），引导用户在应用内升级应用");
                    crate::init_status::set_init_error(crate::init_status::InitErrorPayload {
                        path: db_path.display().to_string(),
                        error: format!(
                            "数据库版本过新（{version}），当前应用仅支持 {}，请升级应用后再尝试。",
                            crate::database::SCHEMA_VERSION
                        ),
                        kind: Some("db_version_too_new".to_string()),
                        db_version: Some(version),
                        supported_version: Some(crate::database::SCHEMA_VERSION),
                    });
                    // 主窗口默认 visible:false，恢复界面必须强制显示
                    if let Some(window) = app.get_webview_window("main") {
                        #[cfg(target_os = "windows")]
                        {
                            let _ = window.set_skip_taskbar(false);
                        }
                        window_fit::fit_to_work_area(&window);
                        let _ = window.show();
                        #[cfg(target_os = "windows")]
                        {
                            let _ = window.set_decorations(false);
                            let _ = window.set_shadow(false);
                            apply_windows_rounded_corners(&window);
                        }
                        let _ = window.set_focus();
                    }
                    return Ok(());
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!("预检数据库版本失败，继续正常初始化流程: {e}");
                }
            }

            let db = loop {
                match crate::database::Database::init() {
                    Ok(db) => break Arc::new(db),
                    Err(e) => {
                        log::error!("Failed to init database: {e}");

                        if !show_database_init_error_dialog(app.handle(), &db_path, &e.to_string())
                        {
                            log::info!("用户选择退出程序");
                            std::process::exit(1);
                        }

                        log::info!("用户选择重试初始化数据库");
                    }
                }
            };

            // 数据库可用后立即应用持久化日志级别，避免后续服务初始化
            // 继续使用启动阶段的 Info 回退。损坏配置显式 fail-closed 到 Info。
            match db.get_log_config() {
                Ok(log_config) => {
                    log::set_max_level(log_config.to_level_filter());
                    log::info!(
                        "已加载日志配置: enabled={}, level={}",
                        log_config.enabled,
                        log_config.level
                    );
                }
                Err(e) => {
                    log::set_max_level(log::LevelFilter::Info);
                    log::warn!("读取日志配置失败，已回退到 info: {e}");
                }
            }

            // 如果有预加载的配置，执行迁移
            if let Some(config) = migration_config {
                log::info!("开始执行数据迁移...");

                match db.migrate_from_json(&config) {
                    Ok(_) => {
                        log::info!("✓ 配置迁移成功");
                        // 归档旧配置文件（重命名而非删除，便于用户恢复）
                        let archive_path = json_path.with_extension("json.migrated");
                        if let Err(e) = std::fs::rename(&json_path, &archive_path) {
                            log::warn!("归档旧配置文件失败: {e}");
                        } else {
                            log::info!("✓ 旧配置已归档为 config.json.migrated");
                        }
                    }
                    Err(e) => {
                        // 配置加载成功但迁移失败的情况极少（磁盘满等），仅记录日志
                        log::error!("配置迁移失败: {e}，将从现有配置导入");
                    }
                }
            }

            let app_state = AppState::new(db);

            // M2.0b: pin a missing `visibleApps` to Codex-only once, before the
            // tray and the proxy restore read it.
            match crate::settings::migrate_visible_apps_to_codex_only() {
                Ok(true) => log::info!("✓ visibleApps visibility migration recorded"),
                Ok(false) => {}
                Err(e) => log::warn!("✗ Failed to migrate visibleApps: {e}"),
            }

            // 设置 AppHandle 用于代理故障转移时的 UI 更新
            app_state.proxy_service.set_app_handle(app.handle().clone());

            // ============================================================
            // 按表独立判断的导入逻辑（各类数据独立检查，互不影响）
            // ============================================================

            if product_policy::initialize_skills_on_startup() {
                // Hidden capabilities must not seed promotional/default content or
                // scan application directories unless the product enables them.
                match app_state.db.init_default_skill_repos() {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Initialized {count} default skill repositories");
                    }
                    Ok(_) => {}
                    Err(e) => log::warn!("✗ Failed to initialize default skill repos: {e}"),
                }

                match app_state.db.get_setting("skills_ssot_migration_pending") {
                    Ok(Some(flag)) if flag == "true" || flag == "1" => {
                        let has_existing = app_state
                            .db
                            .get_all_installed_skills()
                            .map(|skills| !skills.is_empty())
                            .unwrap_or(false);

                        if has_existing {
                            log::info!(
                                "Detected skills_ssot_migration_pending but skills table not empty; skipping auto import."
                            );
                            let _ = app_state
                                .db
                                .set_setting("skills_ssot_migration_pending", "false");
                        } else {
                            match crate::services::skill::migrate_skills_to_ssot(&app_state.db) {
                                Ok(count) => {
                                    log::info!("✓ Auto imported {count} skill(s) into SSOT");
                                    let _ = app_state
                                        .db
                                        .set_setting("skills_ssot_migration_pending", "false");
                                }
                                Err(e) => {
                                    log::warn!("✗ Failed to auto import legacy skills to SSOT: {e}");
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => log::warn!("✗ Failed to read skills migration flag: {e}"),
                }
            }

            // 1.5. 自动导入 live 配置。
            //
            // 把用户手动配置的 settings.json / auth.json / .env 落成默认供应商，
            // 并保留为当前项，避免升级时覆盖已有 live 配置。
            //
            // 捕获首次运行快照：所有全新装用户都会看到欢迎弹窗介绍 CC Switch 的工作方式。
            // 读失败时默认不弹，宁可漏弹也不要因为故障打扰用户。
            let first_run_already_confirmed = crate::settings::get_settings()
                .first_run_notice_confirmed
                .unwrap_or(false);
            let fresh_install_at_startup =
                app_state.db.is_providers_empty().unwrap_or(false);

            for app_type in product_policy::startup_import_apps()
                .filter(|t| !t.is_additive_mode())
            {
                if !crate::services::provider::should_import_default_config_on_startup(
                    &app_state,
                    &app_type,
                )
                .unwrap_or(false)
                {
                    log::debug!(
                        "○ {} already has providers; live import skipped",
                        app_type.as_str()
                    );
                    continue;
                }

                match crate::services::provider::import_default_config(
                    &app_state,
                    app_type.clone(),
                ) {
                    Ok(true) => log::info!(
                        "✓ Imported live config for {} as default provider",
                        app_type.as_str()
                    ),
                    Ok(false) => log::debug!(
                        "○ {} already has providers; live import skipped",
                        app_type.as_str()
                    ),
                    Err(e) => log::debug!(
                        "○ No live config to import for {}: {e}",
                        app_type.as_str()
                    ),
                }
            }

            // Keep a stable, non-promotional official Codex entry available so
            // users can return to their native ChatGPT account with one click.
            // The entry owns no credentials; the native Codex auth.json remains
            // the source of truth for the official login.
            let has_official_codex_provider = app_state
                .db
                .get_all_providers(crate::app_config::AppType::Codex.as_str())
                .map(|providers| {
                    providers
                        .values()
                        .any(|provider| provider.category.as_deref() == Some("official"))
                });
            match has_official_codex_provider {
                Ok(false) => {
                    if let Err(e) = app_state.db.ensure_official_seed_by_id(
                        crate::database::CODEX_OFFICIAL_PROVIDER_ID,
                        crate::app_config::AppType::Codex,
                    ) {
                        log::warn!("✗ Failed to ensure Codex official provider seed: {e}");
                    }
                }
                Ok(true) => {}
                Err(e) => log::warn!("✗ Failed to inspect Codex official providers: {e}"),
            }

            // Existing Chimera++ profiles were created from the upstream opt-in
            // default. Migrate them once so a third-party switch cannot destroy
            // the native ChatGPT login cache before the user gets the new
            // official-account shortcut.
            const CODEX_OFFICIAL_SWITCH_MIGRATION: &str =
                "chimera_codex_official_switch_v1";
            let migration_done = app_state
                .db
                .get_setting(CODEX_OFFICIAL_SWITCH_MIGRATION)
                .ok()
                .flatten()
                .is_some_and(|value| value == "true");
            if !migration_done {
                let already_preserving =
                    crate::settings::get_settings().preserve_codex_official_auth_on_switch;
                let mut migration_succeeded = already_preserving;
                if !already_preserving {
                    // `mutate_settings` (read-merge-write under one lock)
                    // instead of the old get-then-`update_settings` snapshot
                    // swap, for the same reason as `save_settings`: a blind
                    // overwrite here could clobber a concurrent settings
                    // writer landing between the read and the write.
                    match crate::settings::mutate_settings(|current| {
                        current.preserve_codex_official_auth_on_switch = true;
                    }) {
                        Ok(()) => migration_succeeded = true,
                        Err(e) => {
                            log::warn!(
                                "✗ Failed to migrate Codex official login preservation: {e}"
                            );
                        }
                    }
                }
                if migration_succeeded {
                    if let Err(e) = app_state
                        .db
                        .set_setting(CODEX_OFFICIAL_SWITCH_MIGRATION, "true")
                    {
                        log::warn!("✗ Failed to record Codex official switch migration: {e}");
                    }
                }
            }

            {
                let db_for_codex_history_migration = app_state.db.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    // A config.toml carrying a setting current Codex rejects makes
                    // Codex discard the whole file; repair it (with a backup) before
                    // anything else touches it this session.
                    match crate::codex_config::repair_rejected_codex_settings_at_startup() {
                        Ok(true) => log::info!("✓ Removed rejected settings from Codex config.toml"),
                        Ok(false) => {}
                        Err(e) => log::warn!("✗ Codex config.toml self-repair failed: {e}"),
                    }

                    // MH-19②: idempotent — see the DB method's own doc comment
                    // for why this is safe to run unconditionally every startup
                    // rather than only once.
                    match db_for_codex_history_migration
                        .scrub_oauth_material_from_non_official_codex_providers()
                    {
                        Ok(0) => {}
                        Ok(count) => log::info!(
                            "✓ Scrubbed OAuth login material from {count} non-official Codex provider(s)"
                        ),
                        Err(e) => log::warn!("✗ Codex non-official OAuth scrub failed: {e}"),
                    }                    // MH-8c 1.7: idempotent, like the scrub above.
                    match db_for_codex_history_migration.normalize_codex_provider_wire_apis() {
                        Ok(0) => {}
                        Ok(count) => log::info!(
                            "✓ Normalized wire_api to responses in {count} Codex provider(s)"
                        ),
                        Err(e) => log::warn!("✗ Codex wire_api normalization failed: {e}"),
                    }

                    // CPP-A1①: idempotent, see the DB method.
                    match db_for_codex_history_migration
                        .rename_non_official_openai_named_codex_provider_tables()
                    {
                        Ok(0) => {}
                        Ok(count) => log::info!(
                            "✓ Renamed leftover OpenAI-named provider tables in {count} Codex provider(s)"
                        ),
                        Err(e) => log::warn!("✗ Codex OpenAI-named table fix failed: {e}"),
                    }

                    // L3: one-time report of lines whose stored keys the key
                    // ownership rules no longer apply (names only).
                    match db_for_codex_history_migration.record_codex_key_ownership_report_once() {
                        Ok(Some(count)) if count > 0 => log::info!(
                            "Codex key ownership: {count} provider(s) carry keys that now stay in live"
                        ),
                        Ok(_) => {}
                        Err(e) => log::warn!("✗ Codex key ownership report failed: {e}"),
                    }

                    match crate::codex_history_migration::maybe_migrate_codex_third_party_history_provider_bucket(
                        &db_for_codex_history_migration,
                    ) {
                        Ok(outcome) => {
                            if outcome.deferred_jsonl_files > 0 {
                                log::info!(
                                    "Codex history migration pending: jsonl_files={}, state_rows={}, active_files={}; retry on next startup",
                                    outcome.migrated_jsonl_files,
                                    outcome.migrated_state_rows,
                                    outcome.deferred_jsonl_files
                                );
                            } else if let Some(reason) = outcome.skipped_reason {
                                log::debug!("○ Codex history provider bucket migration skipped: {reason}");
                            } else {
                                log::info!(
                                    "✓ Codex history provider bucket migration completed: sources={}, jsonl_files={}, state_rows={}",
                                    outcome.source_provider_ids.len(),
                                    outcome.migrated_jsonl_files,
                                    outcome.migrated_state_rows
                                );
                            }
                        }
                        Err(e) => {
                            log::warn!("✗ Codex history provider bucket migration failed: {e}");
                        }
                    }

                    match crate::codex_history_migration::maybe_migrate_codex_provider_template_bucket(
                        &db_for_codex_history_migration,
                    ) {
                        Ok(outcome) => {
                            if let Some(reason) = outcome.skipped_reason {
                                log::debug!("○ Codex provider template bucket migration skipped: {reason}");
                            } else if !outcome.migrated_provider_ids.is_empty() {
                                log::info!(
                                    "✓ Codex provider template bucket migration completed: providers={}",
                                    outcome.migrated_provider_ids.len()
                                );
                            }
                        }
                        Err(e) => {
                            log::warn!("✗ Codex provider template bucket migration failed: {e}");
                        }
                    }

                    // 旧版本（2.8.6 之前）官方接管记在 cc-switch-official 桶下的会话先迁回
                    // 官方当前所在的桶：live 不再选这个 id 时它们会从列表消失。必须排在
                    // 统一迁移之前，迁回 openai 的会话才能随后按正常流程进入统一账本。
                    // 函数内部自门控（live 仍选着这个 id 时跳过），无事可做时只扫描头部。
                    crate::codex_history_migration::migrate_codex_official_proxy_history_bucket_if_needed();

                    // 统一会话开关的官方历史迁移：开关开启但上次未完成（如文件被占用
                    // 中途失败）时在启动期重试；函数内部自门控，开关关闭时直接跳过。
                    match crate::codex_history_migration::maybe_migrate_codex_official_history_to_unified_bucket() {
                        Ok(outcome) => {
                            if let Some(reason) = outcome.skipped_reason {
                                log::debug!("○ Codex official history unify migration skipped: {reason}");
                            } else {
                                log::info!(
                                    "✓ Codex official history unify migration completed: jsonl_files={}, state_rows={}",
                                    outcome.migrated_jsonl_files,
                                    outcome.migrated_state_rows
                                );
                            }
                        }
                        Err(e) => {
                            log::warn!("✗ Codex official history unify migration failed: {e}");
                        }
                    }

                    // 未归档会话必须始终可见：上面两个迁移都是一次性/白名单驱动的，
                    // 覆盖不到中转商自定的桶 id（Codex 按 model_providers 表名写入，
                    // 可任意命名）。每次启动按实际数据反查一次并归拢到当前桶，
                    // 使「切换中转线路或重启后会话列表变空」不再需要用户手动干预。
                    // 无事可做时只是一次目录扫描，不写文件。
                    crate::codex_history_migration::auto_reclaim_codex_history_if_needed();
                });
            }

            // 老用户 / 已确认的路径由 `fresh_install_at_startup` 自行拦截，这里不做写入。
            // 字段只由前端在用户点击"我知道了"时 save_settings 回写，语义是"用户显式确认过"。
            if !first_run_already_confirmed && fresh_install_at_startup {
                log::info!("✓ First-run welcome notice pending");
            }
            //
            // 新 id 执行导入，已有 id 则更新 settings 和 display name，所以每次
            // 启动都跑是安全的：既保证新装用户开箱可见 live 中的供应商，也让外部
            // 修改的 live 文件能在重启后同步到数据库（与之前依赖前端"导入当前配置"
            // 按钮手动触发不同）。
            //
            // 底层 read_*_config 在文件不存在时返回默认空配置，因此新装且无
            // live 文件的用户走 Ok(0) 路径，不会产生错误日志噪音。
            if product_policy::import_extended_apps_on_startup() {
            match crate::services::provider::import_opencode_providers_from_live(&app_state) {
                Ok(count) if count > 0 => {
                    log::info!("✓ Synced {count} OpenCode provider(s) from live config");
                }
                Ok(_) => log::debug!("○ No OpenCode provider changes from live config"),
                Err(e) => log::warn!("✗ Failed to import OpenCode providers: {e}"),
            }
            }

            // 2. OMO 配置导入（当数据库中无 OMO provider 时，从本地文件导入）
            if product_policy::import_extended_apps_on_startup() {
                let has_omo = app_state
                    .db
                    .get_all_providers("opencode")
                    .map(|providers| providers.values().any(|p| p.category.as_deref() == Some("omo")))
                    .unwrap_or(false);
                if !has_omo {
                    match crate::services::OmoService::import_from_local(&app_state, &crate::services::omo::STANDARD) {
                        Ok(provider) => {
                            log::info!("✓ Imported OMO config from local as provider '{}'", provider.name);
                        }
                        Err(AppError::OmoConfigNotFound) => {
                            log::debug!("○ No OMO config to import");
                        }
                        Err(e) => {
                            log::warn!("✗ Failed to import OMO config from local: {e}");
                        }
                    }
                }
            }

            // 2.3 OMO Slim config import (when no omo-slim provider in DB, import from local)
            if product_policy::import_extended_apps_on_startup() {
                let has_omo_slim = app_state
                    .db
                    .get_all_providers("opencode")
                    .map(|providers| {
                        providers
                            .values()
                            .any(|p| p.category.as_deref() == Some("omo-slim"))
                    })
                    .unwrap_or(false);
                if !has_omo_slim {
                    match crate::services::OmoService::import_from_local(&app_state, &crate::services::omo::SLIM) {
                        Ok(provider) => {
                            log::info!(
                                "✓ Imported OMO Slim config from local as provider '{}'",
                                provider.name
                            );
                        }
                        Err(AppError::OmoConfigNotFound) => {
                            log::debug!("○ No OMO Slim config to import");
                        }
                        Err(e) => {
                            log::warn!("✗ Failed to import OMO Slim config from local: {e}");
                        }
                    }
                }
            }

            // 3. 导入 MCP 服务器配置（表空时触发）
            if product_policy::import_content_on_startup()
                && app_state.db.is_mcp_table_empty().unwrap_or(false)
            {
                log::info!("MCP table empty, importing from live configurations...");

                match crate::services::mcp::McpService::import_from_claude(&app_state) {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Imported {count} MCP server(s) from Claude");
                    }
                    Ok(_) => log::debug!("○ No Claude MCP servers found to import"),
                    Err(e) => log::warn!("✗ Failed to import Claude MCP: {e}"),
                }

                match crate::services::mcp::McpService::import_from_codex(&app_state) {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Imported {count} MCP server(s) from Codex");
                    }
                    Ok(_) => log::debug!("○ No Codex MCP servers found to import"),
                    Err(e) => log::warn!("✗ Failed to import Codex MCP: {e}"),
                }

                match crate::services::mcp::McpService::import_from_gemini(&app_state) {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Imported {count} MCP server(s) from Gemini");
                    }
                    Ok(_) => log::debug!("○ No Gemini MCP servers found to import"),
                    Err(e) => log::warn!("✗ Failed to import Gemini MCP: {e}"),
                }

                match crate::services::mcp::McpService::import_from_grokbuild(&app_state) {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Imported {count} MCP server(s) from Grok Build");
                    }
                    Ok(_) => log::debug!("○ No Grok Build MCP servers found to import"),
                    Err(e) => log::warn!("✗ Failed to import Grok Build MCP: {e}"),
                }

                match crate::services::mcp::McpService::import_from_opencode(&app_state) {
                    Ok(count) if count > 0 => {
                        log::info!("✓ Imported {count} MCP server(s) from OpenCode");
                    }
                    Ok(_) => log::debug!("○ No OpenCode MCP servers found to import"),
                    Err(e) => log::warn!("✗ Failed to import OpenCode MCP: {e}"),
                }
            }

            // 4. 导入提示词文件（表空时触发）
            if product_policy::import_content_on_startup()
                && app_state.db.is_prompts_table_empty().unwrap_or(false)
            {
                log::info!("Prompts table empty, importing from live configurations...");

                use crate::app_config::AppType;
                use crate::prompt_files::PromptApp;
                let mut prompt_apps: Vec<PromptApp> = [
                    AppType::Claude,
                    AppType::Codex,
                    AppType::Gemini,
                    AppType::GrokBuild,
                    AppType::OpenCode,
                ]
                .into_iter()
                .map(PromptApp::from)
                .collect();
                prompt_apps.extend(pi_family_prompt_apps());
                for app in prompt_apps {
                    match crate::services::prompt::PromptService::import_from_file_on_first_launch(
                        &app_state,
                        app.clone(),
                    ) {
                        Ok(count) if count > 0 => {
                            log::info!("✓ Imported {count} prompt(s) for {}", app.as_str());
                        }
                        Ok(_) => log::debug!("○ No prompt file found for {}", app.as_str()),
                        Err(e) => log::warn!("✗ Failed to import prompt for {}: {e}", app.as_str()),
                    }
                }
            }

            // Pi and oh-my-pi joined the prompt library later: bring in an
            // existing AGENTS.md once per tool, even when other tools'
            // prompts are already there.
            if product_policy::import_content_on_startup() {
                for app in pi_family_prompt_apps() {
                    let key = format!("prompt_live_imported:{}", app.as_str());
                    if app_state.db.get_setting(&key).ok().flatten().is_some() {
                        continue;
                    }
                    match crate::services::prompt::PromptService::import_from_file_on_first_launch(
                        &app_state,
                        app.clone(),
                    ) {
                        Ok(count) => {
                            if count > 0 {
                                log::info!("✓ Imported {count} prompt(s) for {}", app.as_str());
                            }
                            let _ = app_state.db.set_setting(&key, "1");
                        }
                        Err(e) => log::warn!("✗ Failed to import prompt for {}: {e}", app.as_str()),
                    }
                }
            }

            // 迁移旧的 app_config_dir 配置到 Store
            if let Err(e) = app_store::migrate_app_config_dir_from_settings(app.handle()) {
                log::warn!("迁移 app_config_dir 失败: {e}");
            }

            // 启动阶段不再无条件保存,避免意外覆盖用户配置。

            // 注册 deep-link URL 处理器（使用正确的 DeepLinkExt API）
            log::info!("=== Registering deep-link URL handler ===");

            // Linux 和 Windows 调试模式需要显式注册
            #[cfg(any(target_os = "linux", all(debug_assertions, windows)))]
            {
                #[cfg(target_os = "linux")]
                {
                    // Use Tauri's path API to get correct path (includes app identifier)
                    // tauri-plugin-deep-link writes to: ~/.local/share/com.ccswitch.desktop/applications/cc-switch-handler.desktop
                    // Only register if .desktop file doesn't exist to avoid overwriting user customizations
                    let should_register = app
                        .path()
                        .data_dir()
                        .map(|d| !d.join("applications/cc-switch-handler.desktop").exists())
                        .unwrap_or(true);

                    if should_register {
                        if let Err(e) = app.deep_link().register_all() {
                            log::error!("✗ Failed to register deep link schemes: {}", e);
                        } else {
                            log::info!("✓ Deep link schemes registered (Linux)");
                        }
                    } else {
                        log::info!("⊘ Deep link handler already exists, skipping registration");
                    }
                }

                #[cfg(all(debug_assertions, windows))]
                {
                    if let Err(e) = app.deep_link().register_all() {
                        log::error!("✗ Failed to register deep link schemes: {}", e);
                    } else {
                        log::info!("✓ Deep link schemes registered (Windows debug)");
                    }
                }
            }

            // 注册 URL 处理回调（所有平台通用）
            app.deep_link().on_open_url({
                let app_handle = app.handle().clone();
                move |event| {
                    let app = app_handle.clone();
                    let urls = event.urls();
                    #[cfg(target_os = "windows")]
                    let intent = urls.iter().any(|url| product_policy::accepts_deep_link(url.as_str()))
                        .then(tray_panel::request_main_activation);
                    let open_links = move || {
                        log::info!("=== Deep Link Event Received (on_open_url) ===");
                        log::info!("Received {} URL(s)", urls.len());

                        #[cfg(target_os = "windows")]
                        if let Some(intent) = intent {
                            if let Err(error) = tray_panel::activate_main_from_worker(&app, intent) {
                                log::error!("打开主窗口失败: {error}");
                            }
                        }
                        #[cfg(not(target_os = "windows"))]
                        if crate::lightweight::is_lightweight_mode() {
                            if let Err(e) = crate::lightweight::show_main_window(&app) {
                                log::error!("退出轻量模式重建窗口失败: {e}");
                            }
                        }

                        for (i, url) in urls.iter().enumerate() {
                            let url_str = url.as_str();
                            log::debug!("  URL[{i}]: {}", url_for_log(url_str));

                            handle_deeplink_url(&app, url_str, !cfg!(target_os = "windows"), "on_open_url");
                        }
                    };
                    #[cfg(target_os = "windows")]
                    tauri::async_runtime::spawn_blocking(open_links);
                    #[cfg(not(target_os = "windows"))]
                    open_links();
                }
            });
            log::info!("✓ Deep-link URL handler registered");
            // The plugin retains launch URLs that arrived before on_open_url.
            // Subscribe first, then read; queue deduplication covers the overlap.
            // A launch from a link always ends up with a visible window: the
            // confirmation dialog, or the reason the link was refused.
            let mut opened_by_link = false;
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    opened_by_link |=
                        handle_deeplink_url(app.handle(), url.as_str(), false, "initial URL");
                }
            }

            // Development executables must never replace the installed startup entry.
            #[cfg(not(debug_assertions))]
            if let Err(error) = crate::auto_launch::sync_saved_preference() {
                log::error!("同步开机自启动设置失败: {error}");
            }

            // 构建托盘
            #[cfg(target_os = "windows")]
            let tray_clicks = tray_panel::TrayClicks::default();
            let mut tray_builder = TrayIconBuilder::with_id(tray::TRAY_ID)
                .tooltip(product_policy::PRODUCT_NAME)
                .on_tray_icon_event(move |tray, event| {
                    #[cfg(target_os = "windows")]
                    tray_clicks.handle(tray.app_handle(), &event);

                    match event {
                        #[cfg(not(target_os = "windows"))]
                        TrayIconEvent::DoubleClick { button: tauri::tray::MouseButton::Left, .. } => {
                            tray::handle_tray_menu_event(tray.app_handle(), "show_main");
                        }
                        // 用量后台刷新遵守产品开关，内部有 10 秒节流。
                        TrayIconEvent::Enter { .. } | TrayIconEvent::Click { .. }
                            if crate::product_policy::refresh_usage_from_tray() => {
                            let app = tray.app_handle().clone();
                            tauri::async_runtime::spawn(async move {
                                crate::tray::refresh_all_usage_in_tray(&app).await;
                            });
                        }
                        _ => {}
                    }
                })
                .on_menu_event(|app, event| {
                    // Opening the main window can recreate WebView2 from
                    // lightweight mode. Keep Windows' UI thread responsive.
                    if cfg!(target_os = "windows") && matches!(event.id.0.as_str(), "show_main" | "lightweight_mode") {
                        let app = app.clone();
                        let id = event.id.0.clone();
                        tauri::async_runtime::spawn_blocking(move || tray::handle_tray_menu_event(&app, &id));
                    } else {
                        tray::handle_tray_menu_event(app, &event.id.0);
                    }
                })
                .show_menu_on_left_click(false);

            if tray::USE_NATIVE_TRAY_MENU {
                let menu = tray::create_tray_menu(app.handle(), &app_state)?;
                tray_builder = tray_builder.menu(&menu);
            }

            // 使用平台对应的托盘图标（macOS 使用模板图标适配深浅色）
            #[cfg(target_os = "macos")]
            {
                if let Some(icon) = macos_tray_icon() {
                    tray_builder = tray_builder.icon(icon).icon_as_template(true);
                } else if let Some(icon) = app.default_window_icon() {
                    log::warn!("Falling back to default window icon for tray");
                    tray_builder = tray_builder.icon(icon.clone());
                } else {
                    log::warn!("Failed to load macOS tray icon for tray");
                }
            }

            #[cfg(not(target_os = "macos"))]
            {
                // ponytail: 固定 32x32（与改动前 100% 缩放取到的默认窗口图标同尺寸），
                // 高于 200% 缩放会被系统放大；需要更清晰时再按 DPI 提供多尺寸。
                tray_builder = tray_builder.icon(tauri::include_image!("icons/tray/tray-icon.png"));
            }

            let _tray = tray_builder.build(app)?;
            if product_policy::start_cloud_sync_workers() {
                crate::services::webdav_auto_sync::start_worker(
                    app_state.db.clone(),
                    app.handle().clone(),
                );
                crate::services::s3_auto_sync::start_worker(
                    app_state.db.clone(),
                    app.handle().clone(),
                );
            }
            // 将同一个实例注入到全局状态，避免重复创建导致的不一致
            app.manage(app_state);

            // 初始化 SkillService
            let skill_service = SkillService::new();
            app.manage(commands::skill::SkillServiceState(Arc::new(skill_service)));

            // 初始化 CopilotAuthManager
            {
                use crate::proxy::providers::copilot_auth::CopilotAuthManager;
                use commands::CopilotAuthState;
                use tokio::sync::RwLock;

                let app_config_dir = crate::config::get_app_config_dir();
                let copilot_auth_manager = CopilotAuthManager::new(app_config_dir);
                app.manage(CopilotAuthState(Arc::new(RwLock::new(copilot_auth_manager))));
                log::info!("✓ CopilotAuthManager initialized");
            }

            // 初始化 CodexOAuthManager (ChatGPT Plus/Pro 反代)
            {
                use crate::proxy::providers::codex_oauth_auth::CodexOAuthManager;
                use commands::CodexOAuthState;
                use tokio::sync::RwLock;

                let app_config_dir = crate::config::get_app_config_dir();
                let codex_oauth_manager = CodexOAuthManager::new(app_config_dir);
                app.manage(CodexOAuthState(Arc::new(RwLock::new(codex_oauth_manager))));
                log::info!("✓ CodexOAuthManager initialized");
            }

            // 初始化 xAI OAuthManager (Grok API 反代)
            {
                use crate::proxy::providers::xai_oauth_auth::XaiOAuthManager;
                use commands::XaiOAuthState;
                use tokio::sync::RwLock;

                let app_config_dir = crate::config::get_app_config_dir();
                let xai_oauth_manager = XaiOAuthManager::new(app_config_dir);
                app.manage(XaiOAuthState(Arc::new(RwLock::new(xai_oauth_manager))));
                log::info!("✓ XaiOAuthManager initialized");
            }

            // 初始化全局出站代理 HTTP 客户端
            {
                let db = &app.state::<AppState>().db;
                let proxy_url = db.get_global_proxy_url().ok().flatten();

                if let Err(e) = crate::proxy::http_client::init(proxy_url.as_deref()) {
                    log::error!(
                        "[GlobalProxy] [GP-005] Failed to initialize with saved config: {e}"
                    );

                    // 清除无效的代理配置
                    if proxy_url.is_some() {
                        log::warn!(
                            "[GlobalProxy] [GP-006] Clearing invalid proxy config from database"
                        );
                        if let Err(clear_err) = db.set_global_proxy_url(None) {
                            log::error!(
                                "[GlobalProxy] [GP-007] Failed to clear invalid config: {clear_err}"
                            );
                        }
                    }

                    // 使用直连模式重新初始化
                    if let Err(fallback_err) = crate::proxy::http_client::init(None) {
                        log::error!(
                            "[GlobalProxy] [GP-008] Failed to initialize direct connection: {fallback_err}"
                        );
                    }
                }
            }

            // 异常退出恢复 + 代理状态自动恢复
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = app_handle.state::<AppState>();

                recover_product_managed_live_configs(&state).await;

                if let Err(error) =
                    crate::commands::seed_legacy_codex_common_projection_on_startup(&state).await
                {
                    log::warn!("Failed to seed the legacy Codex common-config ledger: {error}");
                }
                initialize_common_config_snippets(&state);

                // 检查 settings 表中的代理状态，自动恢复代理服务
                restore_proxy_state_on_startup(&state).await;

                // Periodic backup check (on startup)
                if let Err(e) = state.db.periodic_backup_if_needed() {
                    log::warn!("Periodic backup failed on startup: {e}");
                }

                // Periodic maintenance timer: run once per day while the app is running
                let db_for_timer = state.db.clone();
                tauri::async_runtime::spawn(async move {
                    const PERIODIC_MAINTENANCE_INTERVAL_SECS: u64 = 24 * 60 * 60;
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                        PERIODIC_MAINTENANCE_INTERVAL_SECS,
                    ));
                    interval.tick().await; // skip immediate first tick (already checked above)
                    loop {
                        interval.tick().await;
                        if let Err(e) = db_for_timer.periodic_backup_if_needed() {
                            log::warn!("Periodic maintenance timer failed: {e}");
                        }
                    }
                });

                // v2.5.0 M3（TASK-008）：启动时把上次进程内未完结的 Codex 安装
                // 事务标记为 interrupted，由运行时页提示用户恢复。只改日志文件，
                // 绝不在启动阶段自动改动安装目录。非 Windows 平台没有运行时安装，
                // 日志文件不存在，此检查是无害的空操作。
                tauri::async_runtime::spawn_blocking(|| {
                    let journal_root = crate::config::get_app_config_dir().join("codex-runtime");
                    let journal =
                        crate::services::codex_install_journal::InstallJournal::at(&journal_root);
                    match journal.mark_interrupted() {
                        Ok(entries) if !entries.is_empty() => log::warn!(
                            "[InstallJournal] 检测到 {} 个未完成的 Codex 安装事务，等待用户在运行时页处理",
                            entries.len()
                        ),
                        Ok(_) => {}
                        Err(error) => {
                            log::warn!("[InstallJournal] 启动恢复检查失败: {error}");
                        }
                    }
                });

                {
                    // 费用回填只修补本机数据库既有零成本行（不扫描外部会话文件），
                    // 即使 sync_session_usage_on_startup() 为 false 也要在启动首轮执行，
                    // 与上游 CC Switch 保持一致。
                    let db_for_session_sync = state.db.clone();
                    tauri::async_runtime::spawn(async move {
                        const SESSION_SYNC_INTERVAL_SECS: u64 = 60;

                        async fn run_session_sync(
                            db: std::sync::Arc<crate::database::Database>,
                            backfill: bool,
                            sync_sessions: bool,
                        ) {
                            let task =
                                crate::services::session_usage::run_session_sync_blocking(move || {
                                    if backfill {
                                        match db.backfill_missing_usage_costs() {
                                            Ok(updated) if updated > 0 => {
                                                crate::usage_events::notify_log_recorded();
                                            }
                                            Ok(_) => {}
                                            Err(error) => {
                                                log::warn!(
                                                    "Usage cost startup backfill failed: {error}"
                                                );
                                            }
                                        }
                                    }
                                    if !sync_sessions {
                                        return crate::services::session_usage::SessionSyncResult::default();
                                    }
                                    crate::services::session_usage::sync_all_unlocked(&db)
                                });
                            match task.await {
                                Ok(result) if !result.errors.is_empty() => {
                                    log::warn!(
                                        "Session usage sync completed with {} error(s)",
                                        result.errors.len()
                                    );
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    log::warn!("Session usage blocking task failed: {error}")
                                }
                            }
                        }

                        let sync_on_startup = product_policy::sync_session_usage_on_startup();

                        // 启动首轮始终执行费用回填；仅在策略开启时同步外部会话文件
                        run_session_sync(db_for_session_sync.clone(), true, sync_on_startup).await;
                        // 若库里仍有未知模型导致零成本记录，按 6h 节流自动查 models.dev → OpenRouter 兜底补价
                        crate::commands::sync_missing_model_pricing_if_needed(
                            db_for_session_sync.clone(),
                        )
                        .await;

                        if !sync_on_startup {
                            return;
                        }

                        // 定期同步
                        let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                            SESSION_SYNC_INTERVAL_SECS,
                        ));
                        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        interval.tick().await; // skip immediate first tick
                        loop {
                            interval.tick().await;
                            run_session_sync(db_for_session_sync.clone(), false, true).await;
                        }
                    });
                }
            });

            // Linux: 禁用 WebKitGTK 硬件加速，防止 EGL 初始化失败导致白屏
            #[cfg(target_os = "linux")]
            {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.with_webview(|webview| {
                        use webkit2gtk::{WebViewExt, SettingsExt, HardwareAccelerationPolicy};
                        let wk_webview = webview.inner();
                        if let Some(settings) = WebViewExt::settings(&wk_webview) {
                            SettingsExt::set_hardware_acceleration_policy(&settings, HardwareAccelerationPolicy::Never);
                            log::info!("已禁用 WebKitGTK 硬件加速");
                        }
                    });
                }
            }

            // 静默启动：根据设置决定是否显示主窗口
            let settings = crate::settings::get_settings();
            // Consumed on every start, so a request left by a restart or update
            // the user asked for applies to that one relaunch only.
            let shown_after_restart = crate::lightweight::take_window_on_next_start(app.handle());
            if let Some(window) = app.get_webview_window("main") {
                // 在窗口首次显示前同步装饰状态，避免前端加载后再切换导致标题栏闪烁
                // 仅 Linux 生效：解决 Wayland 下系统窗口按钮不可用的问题
                #[cfg(target_os = "linux")]
                let _ = window.set_decorations(!settings.use_app_window_controls);
                // window-state 插件恢复的位置可能压在任务栏 / Dock 下，或保留损坏的极小尺寸，
                // 首次显示（或静默启动待唤回）前统一修正并收回工作区。
                window_fit::fit_to_work_area(&window);
                if settings.silent_startup && !settings.show_in_tray {
                    log::warn!("静默启动需要托盘图标，当前已关闭托盘，改为显示主窗口");
                }
                // A launch from an import link, a start that has to explain an
                // initialization failure, and the relaunch after a restart or
                // update the user asked for must not hide the window.
                let starts_hidden = settings.starts_hidden()
                    && !opened_by_link
                    && !shown_after_restart
                    && crate::init_status::get_init_error().is_none();
                if starts_hidden {
                    // 静默启动模式：保持窗口隐藏
                    let _ = window.hide();
                    #[cfg(target_os = "windows")]
                    let _ = window.set_skip_taskbar(true);
                    #[cfg(target_os = "macos")]
                    tray::apply_tray_policy(app.handle(), false);
                    log::info!("静默启动模式：主窗口已隐藏");
                } else {
                    // 正常启动模式：显示窗口
                    let _ = window.show();
                    log::info!("正常启动模式：主窗口已显示");

                    // Linux: 解决首次启动 UI 无响应问题（Tauri #10746 + wry #637）。
                    // 启动时 webview 未获取焦点 + surface 尺寸协商失败，导致点击无效。
                    // 这里做 set_focus + 伪 resize，等价于无视觉版本的"最大化-还原"。
                    #[cfg(target_os = "linux")]
                    {
                        linux_fix::nudge_main_window(window.clone());
                    }
                }

                // Tauri's size/show operations can restore the standard
                // overlapped frame. Apply the fixed borderless region last so
                // the visible window has no transparent frame or accent edge.
                #[cfg(target_os = "windows")]
                {
                    let _ = window.set_decorations(false);
                    let _ = window.set_shadow(false);
                    apply_windows_rounded_corners(&window);
                }
            }


            Ok(())
        })
        .invoke_handler(guard_non_main_invoke(tauri::generate_handler![
            product_policy::get_product_capabilities,
            builtin_templates::get_chimerahub_template,
            tool_registry::get_tool_registry,
            commands::get_pi_document,
            commands::get_omp_models,
            commands::save_omp_models,
            commands::save_pi_document,
            commands::run_pi_plugin_action,
            commands::get_providers,
            commands::get_current_provider,
            commands::get_codex_current_provider_resolution,
            commands::add_provider,
            commands::add_and_activate_provider,
            commands::update_provider,
            commands::update_and_activate_provider,
            commands::delete_provider,
            commands::remove_provider_from_live_config,
            commands::switch_provider,
            #[cfg(target_os = "windows")]
            tray_panel::get_tray_panel,
            #[cfg(target_os = "windows")]
            tray_panel::switch_tray_line,
            #[cfg(target_os = "windows")]
            tray_panel::tray_panel_action,
            commands::list_official_accounts,
            commands::get_official_account_quota,
            commands::save_current_official_login,
            commands::start_official_device_login,
            commands::start_official_browser_login,
            commands::submit_official_browser_callback,
            commands::poll_official_device_login,
            commands::cancel_official_device_login,
            commands::remove_official_account,
            commands::remove_official_accounts,
            commands::set_official_account_tags,
            commands::set_official_account_group,
            commands::set_official_account_note,
            commands::set_official_account_disabled,
            commands::mark_official_account_used,
            commands::list_official_account_groups,
            commands::create_official_account_group,
            commands::update_official_account_group,
            commands::delete_official_account_group,
            commands::reorder_official_account_groups,
            commands::list_claude_code_accounts,
            commands::save_current_claude_code_login,
            commands::switch_claude_code_account,
            commands::rename_claude_code_account,
            commands::set_claude_account_note,
            commands::import_claude_logins_text,
            commands::delete_claude_code_account,
            commands::get_claude_code_account_quota,
            commands::add_claude_secret_account,
            commands::set_claude_account_disabled,
            commands::reorder_claude_accounts,
            commands::open_claude_session,
            commands::get_claude_session_commands,
            commands::list_claude_bindings,
            commands::set_claude_binding,
            commands::remove_claude_binding,
            commands::pick_claude_folder,
            commands::get_claude_usage_overview,
            commands::get_claude_desktop_swap_status,
            commands::capture_claude_desktop_login,
            commands::import_claude_desktop_login,
            commands::get_claude_desktop_account_quota,
            commands::save_claude_desktop_only_login,
            commands::switch_claude_desktop_account,
            commands::switch_claude_desktop_provider,
            commands::prepare_claude_desktop_login,
            commands::export_claude_logins,
            commands::import_claude_logins,
            commands::begin_claude_browser_login,
            commands::submit_claude_browser_callback,
            commands::poll_claude_browser_login,
            commands::cancel_claude_browser_login,
            commands::list_claude_desktop_profiles,
            commands::get_claude_desktop_profile_quota,
            commands::create_claude_desktop_profile,
            commands::rename_claude_desktop_profile,
            commands::delete_claude_desktop_profile,
            commands::launch_claude_desktop_profile,
            commands::get_notes,
            commands::set_notes,
            commands::get_codex_mcp_section_preview,
            commands::import_default_config,
            commands::get_claude_desktop_status,
            commands::get_claude_desktop_default_routes,
            commands::import_claude_desktop_providers_from_claude,
            commands::ensure_claude_desktop_official_provider,
            commands::ensure_grokbuild_official_provider,
            commands::get_claude_code_config_path,
            commands::get_config_dir,
            commands::open_config_folder,
            commands::pick_directory,
            commands::open_external,
            commands::get_init_error,
            commands::get_app_config_path,
            commands::open_app_config_folder,
            commands::reveal_app_log_file,
            commands::get_claude_common_config_snippet,
            commands::set_claude_common_config_snippet,
            commands::get_common_config_snippet,
            commands::set_common_config_snippet,
            commands::validate_common_config_snippet,
            commands::update_toml_common_config_snippet,
            commands::extract_common_config_snippet,
            commands::read_live_provider_settings,
            commands::get_settings,
            commands::save_settings,
            commands::patch_preferences,
            commands::patch_config_directory,
            commands::get_codex_runtime_status,
            commands::set_codex_external_portable_root,
            commands::get_codex_process_status,
            commands::probe_codex_renderer_unlock,
            commands::open_codex_runtime,
            commands::verify_codex_model_catalog,
            commands::restart_codex_for_model_catalog,
            commands::open_codex_runtime_directory,
            commands::check_codex_runtime_update,
            commands::diagnose_codex_runtime,
            commands::check_codex_config_health,
            commands::repair_codex_owned_instruction_refs,
            commands::apply_codex_runtime_update,
            commands::repair_codex_runtime,
            commands::rollback_codex_runtime,
            commands::uninstall_codex_runtime,
            commands::list_codex_runtime_releases,
            commands::plan_codex_runtime_release,
            commands::install_codex_runtime_release,
            commands::inspect_codex_runtime_package,
            commands::install_codex_runtime_offline,
            commands::get_codex_install_recovery,
            commands::acknowledge_codex_install_recovery,
            commands::list_skin_catalog,
            commands::install_catalog_skin,
            commands::import_skin_package,
            commands::apply_skin_package,
            commands::try_skin_package,
            commands::restore_skin_package,
            commands::has_codex_unify_history_backup,
            commands::restore_codex_unified_history,
            commands::get_rectifier_config,
            commands::set_rectifier_config,
            commands::get_optimizer_config,
            commands::set_optimizer_config,
            commands::get_log_config,
            commands::set_log_config,
            commands::restart_app,
            commands::install_update_and_restart,
            commands::take_unfinished_update,
            commands::stage_update_download,
            commands::check_app_update_available,
            commands::check_for_updates,
            commands::is_portable_mode,
            commands::copy_text_to_clipboard,
            commands::apply_claude_plugin_config,
            commands::apply_claude_onboarding_skip,
            commands::clear_claude_onboarding_skip,
            // Claude MCP management
            commands::get_claude_mcp_status,
            commands::read_claude_mcp_config,
            commands::upsert_claude_mcp_server,
            commands::delete_claude_mcp_server,
            commands::validate_mcp_command,
            // usage query
            commands::queryProviderUsage,
            commands::testUsageScript,
            // subscription quota
            commands::get_subscription_quota,
            commands::get_codex_oauth_quota,
            commands::get_codex_oauth_models,
            commands::get_xai_oauth_models,
            commands::get_coding_plan_quota,
            commands::get_balance,
            // New MCP via config.json (SSOT)
            commands::get_mcp_config,
            commands::upsert_mcp_server_in_config,
            commands::delete_mcp_server_in_config,
            commands::set_mcp_enabled,
            // Unified MCP management
            commands::get_mcp_servers,
            commands::upsert_mcp_server,
            commands::delete_mcp_server,
            commands::toggle_mcp_app,
            commands::import_mcp_from_apps,
            // Prompt management
            commands::get_prompts,
            commands::get_prompt_categories,
            commands::create_prompt_category,
            commands::rename_prompt_category,
            commands::delete_prompt_category,
            commands::upsert_prompt,
            commands::delete_prompt,
            commands::enable_prompt,
            commands::set_prompt_enabled,
            commands::import_prompt_from_file,
            commands::get_current_prompt_file_content,
            commands::adopt_foreign_codex_prompt,
            commands::get_codex_prompt_status,
            commands::resolve_codex_prompt_file,
            // Profile management (项目配置方案)
            commands::list_profiles,
            commands::create_profile,
            commands::update_profile,
            commands::delete_profile,
            commands::clear_current_profile,
            commands::apply_profile,
            // model list fetch (OpenAI-compatible /v1/models)
             commands::fetch_models_for_config,
            // ours: endpoint speed test + custom endpoint management
            commands::test_api_endpoints,
            commands::get_custom_endpoints,
            commands::add_custom_endpoint,
            commands::remove_custom_endpoint,
            commands::update_endpoint_last_used,
            // app_config_dir override via Store
            commands::get_app_config_dir_override,
            commands::set_app_config_dir_override,
            // provider sort order management
            commands::update_providers_sort_order,
            // theirs: config import/export and dialogs
            commands::export_config_to_file,
            commands::import_config_from_file,
            commands::webdav_test_connection,
            commands::webdav_sync_upload,
            commands::webdav_sync_force_upload,
            commands::webdav_sync_download,
            commands::webdav_sync_save_settings,
            commands::webdav_sync_fetch_remote_info,
            commands::s3_test_connection,
            commands::s3_sync_upload,
            commands::s3_sync_force_upload,
            commands::s3_sync_download,
            commands::s3_sync_save_settings,
            commands::s3_sync_fetch_remote_info,
            commands::save_file_dialog,
            commands::open_file_dialog,
            commands::open_zip_file_dialog,
            commands::open_skin_file_dialog,
            commands::create_db_backup,
            commands::list_db_backups,
            commands::restore_db_backup,
            commands::rename_db_backup,
            commands::delete_db_backup,
            commands::sync_current_providers_live,
            commands::get_codex_import_review,
            commands::confirm_codex_import_sync,
            // Per-tool live backups (M2.1 ②, `live_backups`)
            commands::list_live_backups,
            commands::open_live_backup_directory,
            commands::create_live_backup,
            commands::restore_live_backup,
            commands::delete_live_backup,
            // Deep link import
            commands::get_pending_deeplink,
            commands::dismiss_pending_deeplink,
            commands::take_deeplink_refusals,
            commands::parse_deeplink,
            commands::submit_deeplink_import,
            commands::preview_cc_switch_file,
            commands::commit_cc_switch_import,
            commands::merge_deeplink_config,
            commands::preview_deeplink_import,
            commands::import_from_deeplink_unified,
            update_tray_menu,
            // Environment variable management
            // Skill management (v3.10.0+ unified)
            commands::get_installed_skills,
            commands::get_skill_backups,
            commands::delete_skill_backup,
            commands::install_skill_unified,
            commands::uninstall_skill_unified,
            commands::restore_skill_backup,
            commands::toggle_skill_app,
            commands::scan_unmanaged_skills,
            commands::import_skills_from_apps,
            commands::discover_available_skills,
            commands::check_skill_updates,
            commands::update_skill,
            commands::migrate_skill_storage,
            // Skill management (legacy API compatibility)
            commands::get_skills,
            commands::get_skills_for_app,
            commands::install_skill,
            commands::install_skill_for_app,
            commands::uninstall_skill,
            commands::uninstall_skill_for_app,
            commands::get_skill_repos,
            commands::add_skill_repo,
            commands::remove_skill_repo,
            commands::install_skills_from_zip,
            // Auto launch
            commands::set_auto_launch,
            commands::get_auto_launch_status,
            // Proxy server management
            commands::start_proxy_server,
            commands::stop_proxy_server,
            commands::stop_proxy_with_restore,
            commands::get_proxy_takeover_status,
            commands::set_proxy_takeover_for_app,
            commands::get_proxy_status,
            commands::get_proxy_config,
            commands::update_proxy_config,
            // Global & Per-App Config
            commands::get_global_proxy_config,
            commands::update_global_proxy_config,
            commands::get_proxy_config_for_app,
            commands::update_proxy_config_for_app,
            commands::get_default_cost_multiplier,
            commands::set_default_cost_multiplier,
            commands::get_pricing_model_source,
            commands::set_pricing_model_source,
            commands::is_proxy_running,
            commands::is_live_takeover_active,
            commands::switch_proxy_provider,
            // Proxy failover commands
            commands::get_provider_health,
            commands::reset_circuit_breaker,
            commands::get_circuit_breaker_config,
            commands::update_circuit_breaker_config,
            commands::get_circuit_breaker_stats,
            // Failover queue management
            commands::get_failover_queue,
            commands::get_available_providers_for_failover,
            commands::add_to_failover_queue,
            commands::remove_from_failover_queue,
            commands::get_auto_failover_enabled,
            commands::set_auto_failover_enabled,
            // Usage statistics
            commands::get_usage_summary,
            commands::get_usage_summary_by_app,
            commands::get_usage_trends,
            commands::get_provider_stats,
            commands::get_model_stats,
            commands::get_usage_by_conversation,
            commands::get_request_logs,
            commands::get_request_detail,
            commands::get_model_pricing,
            commands::update_model_pricing,
            commands::delete_model_pricing,
            commands::check_provider_limits,
            // Session usage sync
            commands::sync_session_usage,
            commands::sync_codex_session_usage,
            commands::rebuild_codex_usage,
            commands::get_usage_data_sources,
            // Stream health check
            commands::stream_check_provider,
            commands::stream_check_all_providers,
            commands::get_stream_check_config,
            commands::save_stream_check_config,
            // Session manager
            commands::list_sessions,
            commands::get_session_messages,
            commands::export_session_file,
            commands::delete_session,
            commands::delete_sessions,
            commands::list_pending_session_deletes,
            commands::list_session_delete_backups,
            commands::restore_session_delete_backup,
            commands::clear_session_delete_backups,
            commands::reclaim_codex_history_sessions,
            commands::launch_session_terminal,
            commands::get_tool_versions,
            commands::run_tool_lifecycle_action,
            commands::probe_tool_installations,
            // Provider terminal
            commands::open_provider_terminal,
            // Universal Provider management
            commands::get_universal_providers,
            commands::get_universal_provider,
            commands::upsert_universal_provider,
            commands::delete_universal_provider,
            commands::sync_universal_provider,
            // OpenCode specific
            commands::import_opencode_providers_from_live,
            commands::get_opencode_live_provider_ids,
            // Global upstream proxy
            commands::get_global_proxy_url,
            commands::set_global_proxy_url,
            commands::test_proxy_url,
            commands::get_upstream_proxy_status,
            commands::scan_local_proxies,
            // Window theme control
            commands::set_window_theme,
            // Generic managed auth commands
            commands::auth_start_login,
            commands::auth_poll_for_account,
            commands::auth_list_accounts,
            commands::auth_get_status,
            commands::auth_remove_account,
            commands::auth_set_default_account,
            commands::auth_logout,
            // Copilot OAuth commands (multi-account support)
            commands::copilot_start_device_flow,
            commands::copilot_poll_for_auth,
            commands::copilot_poll_for_account,
            commands::copilot_list_accounts,
            commands::copilot_remove_account,
            commands::copilot_set_default_account,
            commands::copilot_get_auth_status,
            commands::copilot_logout,
            commands::copilot_is_authenticated,
            commands::copilot_get_models,
            commands::copilot_get_models_for_account,
            commands::copilot_get_usage,
            commands::copilot_get_usage_for_account,
            // OMO commands
            commands::read_omo_local_file,
            commands::get_current_omo_provider_id,
            commands::disable_current_omo,
            commands::read_omo_slim_local_file,
            commands::get_current_omo_slim_provider_id,
            commands::disable_current_omo_slim,
            // lightweight mode (for testing or low-resource environments)
            commands::hide_main_window,
            commands::show_main_window,
            commands::enter_lightweight_mode,
            commands::fetch_models_dev_catalog,
        ]));

    let app = builder
        .build(tauri::generate_context!())
        .expect("error while running tauri application");

    app.run(|app_handle, event| {
        // 处理退出请求（所有平台）
        if let RunEvent::ExitRequested { api, code, .. } = &event {
            match classify_exit_request(*code) {
                // code 为 None 表示运行时自动触发（如隐藏窗口的 WebView 被回收导致无存活窗口），
                // 此时应仅阻止退出、保持托盘后台运行。
                ExitRequestAction::StayInTray => {
                    log::info!("运行时触发退出请求（无存活窗口），阻止退出以保持托盘后台运行");
                    api.prevent_exit();
                    return;
                }
                // code 为 RESTART_EXIT_CODE：app.restart() / 自更新 relaunch 发起的重启。
                // 这条路径上 prevent_exit() 会被 Tauri 忽略，事件循环必定退出，随后由
                // Tauri 在 RunEvent::Exit 后用新二进制 re-exec（macOS 会按更新后的
                // Info.plist 解析可执行名）。
                //
                // 绝不能复用下面的异步清理任务：该任务在 tokio 线程调 save_window_state，
                // 持有 window-state 插件锁的同时向主线程查询窗口几何；而主线程此刻正在
                // 退出事件循环，并在插件自带的 RunEvent::Exit 钩子里等待同一把锁——双方
                // 互等造成进程永久卡死（更新已安装但应用冻结、不再重启，见 #3998）。
                //
                // 重启路径交还 Tauri 默认流程即可：
                //   - 窗口状态：插件 Exit 钩子在主线程保存（同线程读取窗口几何，无死锁）
                //   - 托盘图标：Tauri 内部 cleanup_before_exit 清理，正常走 Drop
                //   - 代理/Live 配置：无需恢复，重启后新实例立即接管并恢复代理状态
                //   - 100ms 落盘等待：重启前的 DB 写入均为命令驱动、此刻已完成，
                //     与所有 Tauri 应用默认重启路径的行为一致，无需额外等待
                ExitRequestAction::DeferToTauriRestart => {
                    codex_accounts::login::shutdown();
                    claude_accounts::code::browser_login::cleanup_on_exit();
                    log::info!("收到重启请求 (code={code:?})，交由 Tauri 默认重启流程 re-exec");
                    return;
                }
                // 其它 Some(_)：用户主动调用 app.exit() 退出（如托盘菜单"退出"），
                // 此时执行清理后退出。
                ExitRequestAction::CleanupAndExit => {
                    codex_accounts::login::shutdown();
                    claude_accounts::code::browser_login::cleanup_on_exit();
                }
            }

            log::info!("收到用户主动退出请求 (code={code:?})，开始清理...");
            api.prevent_exit();

            let app_handle = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                save_window_state_before_exit(&app_handle);
                let completed = run_exit_cleanup_with_timeout(
                    EXIT_CLEANUP_TIMEOUT,
                    cleanup_before_exit(&app_handle),
                )
                .await;
                // 先于 std::process::exit 显式移除托盘图标。
                // 进程直接退出时 Tauri 运行时不走正常 Drop 流程，
                // 不会向 Windows Shell 发送 NIM_DELETE，导致已退出的进程
                // 注册的图标仍残留在系统托盘（鼠标悬停 Shell 才会重绘发现进程已死）。
                remove_tray_icon_before_exit(&app_handle);
                if completed {
                    log::info!("清理完成，退出应用");
                } else {
                    log::warn!("退出清理超时，继续退出应用");
                }

                // 短暂等待确保所有 I/O 操作（如数据库写入）刷新到磁盘
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;

                // 使用 std::process::exit 避免再次触发 ExitRequested
                std::process::exit(0);
            });
            return;
        }

        #[cfg(target_os = "macos")]
        {
            match event {
                // macOS 在 Dock 图标被点击并重新激活应用时会触发 Reopen 事件，这里手动恢复主窗口
                RunEvent::Reopen { .. } => {
                    if let Some(window) = app_handle.get_webview_window("main") {
                        #[cfg(target_os = "windows")]
                        {
                            let _ = window.set_skip_taskbar(false);
                        }
                        let _ = window.unminimize();
                        window_fit::fit_to_work_area(&window);
                        let _ = window.show();
                        let _ = window.set_focus();
                        tray::apply_tray_policy(app_handle, true);
                    } else if crate::lightweight::is_lightweight_mode() {
                        if let Err(e) = crate::lightweight::show_main_window(app_handle) {
                            log::error!("退出轻量模式重建窗口失败: {e}");
                        }
                    }
                }
                // 处理通过自定义 URL 协议触发的打开事件。
                RunEvent::Opened { urls } => {
                    for url in urls {
                        let url_str = url.to_string();
                        log::info!("RunEvent::Opened with URL: {}", url_for_log(&url_str));

                        if crate::product_policy::accepts_deep_link(&url_str) {
                            if crate::lightweight::is_lightweight_mode() {
                                if let Err(e) = crate::lightweight::show_main_window(app_handle) {
                                    log::error!("退出轻量模式重建窗口失败: {e}");
                                }
                            }

                            handle_deeplink_url(app_handle, &url_str, false, "RunEvent::Opened");

                            // 确保主窗口可见
                            if let Some(window) = app_handle.get_webview_window("main") {
                                let _ = window.unminimize();
                                window_fit::fit_to_work_area(&window);
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_handle, event);
        }
    });
}

// ============================================================
// 应用退出清理
// ============================================================

/// 退出清理总看门狗上限：防止代理停止或 Live 配置恢复卡死导致应用无法退出。
const EXIT_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

async fn run_exit_cleanup_with_timeout<F>(timeout: std::time::Duration, cleanup: F) -> bool
where
    F: std::future::Future<Output = ()>,
{
    if tokio::time::timeout(timeout, cleanup).await.is_ok() {
        true
    } else {
        log::warn!(
            "应用退出清理超过 {} 秒仍未完成，已触发看门狗超时并跳过剩余清理",
            timeout.as_secs()
        );
        false
    }
}

/// 应用退出前的清理工作
///
/// 在应用退出前停止本地代理，并恢复产品策略允许管理的 Live 配置。
/// 保留每个应用的 enabled 状态，以便下次启动时按策略恢复。
pub async fn cleanup_before_exit(app_handle: &tauri::AppHandle) {
    let _ = tauri::async_runtime::spawn_blocking(|| {
        codex_accounts::login::suspend();
        claude_accounts::code::browser_login::cleanup_on_exit();
    })
    .await;
    if let Some(state) = app_handle.try_state::<store::AppState>() {
        let proxy_service = &state.proxy_service;
        let mut apps_to_restore = Vec::new();

        for app_type in product_policy::recovery_apps() {
            let app_name = app_type.as_str();
            let has_backup = match state.db.get_live_backup(app_name).await {
                Ok(backup) => backup.is_some(),
                Err(error) => {
                    log::error!("退出时检查 {app_name} Live 备份失败: {error}");
                    false
                }
            };
            let live_taken_over = proxy_service.detect_takeover_in_live_config_for_app(&app_type);
            if has_backup || live_taken_over {
                apps_to_restore.push(app_type);
            }
        }

        if proxy_service.is_running().await {
            log::info!("应用退出，正在停止本地代理...");
            if let Err(error) = proxy_service.stop().await {
                log::error!("退出时停止代理失败: {error}");
            }
        }

        for app_type in apps_to_restore {
            let app_name = app_type.as_str();
            match proxy_service
                .recover_owned_live_config_for_app(&app_type)
                .await
            {
                Ok(restored) => {
                    if let Err(error) = state.db.clear_provider_health_for_app(app_name).await {
                        log::warn!("退出时清理 {app_name} 健康状态失败: {error}");
                    }
                    if restored {
                        log::info!("退出时已恢复 {app_name} Live 配置");
                    } else {
                        log::info!("退出时保留 {app_name} 当前 Live 配置并清理孤立备份");
                    }
                }
                Err(error) => log::error!("退出时恢复 {app_name} Live 配置失败: {error}"),
            }
        }
    }
    let _ = tauri::async_runtime::spawn_blocking(services::provider::flush_claude_tombstones).await;
}

/// 主动从系统托盘移除托盘图标。
///
/// `std::process::exit` 会绕过 Tauri 运行时，触发不了 `TrayIcon::drop()`，
/// 也就不会向 Windows Shell 发 `NIM_DELETE`。结果是进程退出后托盘里
/// 仍保留一个死图标的缓存占位（Shell 不会主动重绘，需要鼠标悬停才刷新）。
///
/// 通过 `set_visible(false)` 走 `WM_USER_HIDE_TRAYICON` 消息路径，
/// 触发 tray-icon 内部的 `remove_tray_icon` → `Shell_NotifyIconW(NIM_DELETE)`，
/// 在进程结束前干净地把图标摘掉。其它平台 `set_visible(false)` 也是
/// 正常的隐藏/移除语义，作为跨平台兜底也安全。
pub(crate) fn remove_tray_icon_before_exit(app_handle: &tauri::AppHandle) {
    if let Some(tray) = app_handle.tray_by_id(tray::TRAY_ID) {
        if let Err(e) = tray.set_visible(false) {
            log::warn!("退出时移除托盘图标失败: {e}");
        } else {
            log::info!("已显式从系统托盘移除图标");
        }
    }
}

// ============================================================
// 启动时恢复代理状态
// ============================================================

/// 启动时恢复 `RECOVERY_APPS` 中残留的代理接管或 Live 备份（崩溃恢复）。
///
/// 代理接管状态本身由 [`restore_proxy_state_on_startup`] 按
/// `PROXY_AUTOSTART_APPS`（可见 + 用户曾显式接管）恢复。
async fn recover_product_managed_live_configs(state: &store::AppState) {
    for app_type in product_policy::recovery_apps() {
        let app_name = app_type.as_str();
        let has_backup = match state.db.get_live_backup(app_name).await {
            Ok(backup) => backup.is_some(),
            Err(error) => {
                log::error!("检查 {app_name} Live 备份失败: {error}");
                false
            }
        };
        let live_taken_over = state
            .proxy_service
            .detect_takeover_in_live_config_for_app(&app_type);

        if !has_backup && !live_taken_over {
            continue;
        }

        log::warn!("检测到 {app_name} 接管或备份残留，正在安全核验 Live 路由所有权...");
        match state
            .proxy_service
            .recover_owned_live_config_for_app(&app_type)
            .await
        {
            Ok(true) => log::info!("{app_name} Live 配置已恢复"),
            Ok(false) => log::info!("{app_name} 当前 Live 未被本地代理接管，已保留并清理孤立备份"),
            Err(error) => log::error!("恢复 {app_name} Live 配置失败: {error}"),
        }
    }
}

/// Apps whose recorded takeover (`proxy_config.enabled`, only ever set by an
/// explicit user action) may resume at startup: the app must be in the D5
/// autostart set and visible both to the product and in `visibleApps`.
async fn enabled_proxy_apps_on_startup(
    db: &database::Database,
    visible_apps: &crate::settings::VisibleApps,
) -> Vec<&'static str> {
    let mut apps = Vec::new();
    for app_type in product_policy::proxy_autostart_candidates() {
        let app_name = app_type.as_str();
        let taken_over = db
            .get_proxy_config_for_app(app_name)
            .await
            .is_ok_and(|config| config.enabled);
        if product_policy::should_autostart_proxy(
            app_type,
            visible_apps.is_visible(app_type),
            taken_over,
        ) {
            apps.push(app_name);
        }
    }
    apps
}

async fn restore_proxy_state_on_startup(state: &store::AppState) {
    // 收集需要恢复接管的应用列表（从 proxy_config.enabled 读取）
    let visible_apps = crate::settings::get_settings()
        .visible_apps
        .unwrap_or_default();
    let apps_to_restore = enabled_proxy_apps_on_startup(&state.db, &visible_apps).await;

    if apps_to_restore.is_empty() {
        log::debug!("启动时无需恢复代理状态");
        return;
    }

    log::info!("检测到上次代理状态需要恢复，应用列表: {apps_to_restore:?}");

    // 逐个恢复接管状态
    for app_type in apps_to_restore {
        match state
            .proxy_service
            .set_takeover_for_app(app_type, true)
            .await
        {
            Ok(()) => {
                log::info!("✓ 已恢复 {app_type} 的代理接管状态");
            }
            Err(e) => {
                log::error!("✗ 恢复 {app_type} 的代理接管状态失败: {e}");
                // 失败时清除该应用的状态，避免下次启动再次尝试
                if let Err(clear_err) = state
                    .proxy_service
                    .set_takeover_for_app(app_type, false)
                    .await
                {
                    log::error!("清除 {app_type} 代理状态失败: {clear_err}");
                }
            }
        }
    }
}

fn initialize_common_config_snippets(state: &store::AppState) {
    // This ownership upgrade is idempotent and independent of the historical
    // one-time usage flag, which most upgraded installations already have.
    if let Err(error) = state.db.migrate_legacy_codex_common_config() {
        log::warn!("Failed to migrate legacy Codex common-config ownership: {error}");
    }
    // Auto-extract common config snippets from clean live files when snippet is missing.
    // This must run before proxy takeover is restored on startup, otherwise we'd read
    // proxy-placeholder configs instead of the user's actual live settings.
    for app_type in product_policy::startup_import_apps() {
        if !state
            .db
            .should_auto_extract_config_snippet(app_type.as_str())
            .unwrap_or(false)
        {
            continue;
        }

        let settings = match crate::services::provider::ProviderService::read_live_settings(
            app_type.clone(),
        ) {
            Ok(s) => s,
            Err(_) => continue,
        };

        match crate::services::provider::ProviderService::extract_common_config_snippet_from_settings(
            app_type.clone(),
            &settings,
        ) {
            Ok(snippet) if !snippet.is_empty() && snippet != "{}" => {
                match state.db.set_config_snippet(app_type.as_str(), Some(snippet)) {
                    Ok(()) => {
                        let _ = state.db.set_config_snippet_cleared(app_type.as_str(), false);
                        log::info!(
                            "✓ Auto-extracted common config snippet for {}",
                            app_type.as_str()
                        );
                    }
                    Err(e) => log::warn!(
                        "✗ Failed to save config snippet for {}: {e}",
                        app_type.as_str()
                    ),
                }
            }
            Ok(_) => log::debug!(
                "○ Live config for {} has no extractable common fields",
                app_type.as_str()
            ),
            Err(e) => log::warn!(
                "✗ Failed to extract config snippet for {}: {e}",
                app_type.as_str()
            ),
        }
    }

    let should_run_legacy_migration = state
        .db
        .is_legacy_common_config_migrated()
        .map(|done| !done)
        .unwrap_or(true);

    if should_run_legacy_migration {
        for app_type in product_policy::startup_import_apps() {
            if let Err(e) = crate::services::provider::ProviderService::migrate_legacy_common_config_usage_if_needed(
                state,
                app_type.clone(),
            ) {
                log::warn!(
                    "✗ Failed to migrate legacy common-config usage for {}: {e}",
                    app_type.as_str()
                );
            }
        }

        if let Err(e) = state.db.set_legacy_common_config_migrated(true) {
            log::warn!("✗ Failed to persist legacy common-config migration flag: {e}");
        }
    }
}

// ============================================================
// 迁移错误对话框辅助函数
// ============================================================

/// 检测是否为中文环境
/// Startup failure dialogs appear before settings can be read. Only Simplified
/// Chinese is delivered (PRODUCT.md), and Windows sets none of the POSIX locale
/// variables, so they are always shown in Chinese.
fn is_chinese_locale() -> bool {
    true
}

/// 显示迁移错误对话框
/// 返回 true 表示用户选择重试，false 表示用户选择退出
fn show_migration_error_dialog(app: &tauri::AppHandle, error: &str) -> bool {
    let title = if is_chinese_locale() {
        "配置迁移失败"
    } else {
        "Migration Failed"
    };

    let message = if is_chinese_locale() {
        format!(
            "从旧版本迁移配置时发生错误：\n\n{error}\n\n\
            您的数据尚未丢失，旧配置文件仍然保留。\n\
            建议回退到旧版本 Chimera++ 以保护数据。\n\n\
            点击「重试」重新尝试迁移\n\
            点击「退出」关闭程序（可回退版本后重新打开）"
        )
    } else {
        format!(
            "An error occurred while migrating configuration:\n\n{error}\n\n\
            Your data is NOT lost - the old config file is still preserved.\n\
            Consider rolling back to an older Chimera++ version.\n\n\
            Click 'Retry' to attempt migration again\n\
            Click 'Exit' to close the program"
        )
    };

    let retry_text = if is_chinese_locale() {
        "重试"
    } else {
        "Retry"
    };
    let exit_text = if is_chinese_locale() {
        "退出"
    } else {
        "Exit"
    };

    // 使用 blocking_show 同步等待用户响应
    // OkCancelCustom: 第一个按钮（重试）返回 true，第二个按钮（退出）返回 false
    app.dialog()
        .message(&message)
        .title(title)
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCancelCustom(
            retry_text.to_string(),
            exit_text.to_string(),
        ))
        .blocking_show()
}

/// 显示数据库初始化/Schema 迁移失败对话框
/// 返回 true 表示用户选择重试，false 表示用户选择退出
fn show_database_init_error_dialog(
    app: &tauri::AppHandle,
    db_path: &std::path::Path,
    error: &str,
) -> bool {
    let title = if is_chinese_locale() {
        "数据库初始化失败"
    } else {
        "Database Initialization Failed"
    };

    let message = if is_chinese_locale() {
        format!(
            "初始化数据库或迁移数据库结构时发生错误：\n\n{error}\n\n\
            数据库文件路径：\n{db}\n\n\
            您的数据尚未丢失，应用不会自动删除数据库文件。\n\
            常见原因包括：数据库版本过新、文件损坏、权限不足、磁盘空间不足等。\n\n\
            建议：\n\
            1) 先备份整个配置目录（包含 chimera.db）\n\
            2) 如果提示“数据库版本过新”，请升级到更新版本\n\
            3) 如果刚升级出现异常，可回退旧版本导出/备份后再升级\n\n\
            点击「重试」重新尝试初始化\n\
            点击「退出」关闭程序",
            db = db_path.display()
        )
    } else {
        format!(
            "An error occurred while initializing or migrating the database:\n\n{error}\n\n\
            Database file path:\n{db}\n\n\
            Your data is NOT lost - the app will not delete the database automatically.\n\
            Common causes include: newer database version, corrupted file, permission issues, or low disk space.\n\n\
            Suggestions:\n\
            1) Back up the entire config directory (including chimera.db)\n\
            2) If you see “database version is newer”, please upgrade Chimera++\n\
            3) If this happened right after upgrading, consider rolling back to export/backup then upgrade again\n\n\
            Click 'Retry' to attempt initialization again\n\
            Click 'Exit' to close the program",
            db = db_path.display()
        )
    };

    let retry_text = if is_chinese_locale() {
        "重试"
    } else {
        "Retry"
    };
    let exit_text = if is_chinese_locale() {
        "退出"
    } else {
        "Exit"
    };

    app.dialog()
        .message(&message)
        .title(title)
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCancelCustom(
            retry_text.to_string(),
            exit_text.to_string(),
        ))
        .blocking_show()
}

// ============================================================
// 退出请求分类
// ============================================================

/// `RunEvent::ExitRequested` 的三类来源，处理方式必须区分。
///
/// 关键约束：重启请求（`code == RESTART_EXIT_CODE`）上 `prevent_exit()` 会被
/// Tauri 静默忽略（见 `ExitRequestApi::prevent_exit` 文档），事件循环必定继续
/// 退出并触发各插件的 `RunEvent::Exit` 钩子；任何与之并发的自定义清理任务都
/// 可能与插件退出钩子争用同一状态而死锁。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitRequestAction {
    /// `code` 为 `None`：运行时自动触发（如隐藏窗口的 WebView 被回收导致无存活
    /// 窗口），阻止退出、保持托盘后台运行。
    StayInTray,
    /// `code` 为 `RESTART_EXIT_CODE`：`app.restart()` / 自更新 relaunch 发起的
    /// 重启，不拦截、不做自定义清理，交还 Tauri 默认 re-exec 流程。
    DeferToTauriRestart,
    /// 其它 `Some(_)`：用户主动退出（托盘「退出」等），执行完整异步清理后结束进程。
    CleanupAndExit,
}

fn classify_exit_request(code: Option<i32>) -> ExitRequestAction {
    match code {
        None => ExitRequestAction::StayInTray,
        Some(tauri::RESTART_EXIT_CODE) => ExitRequestAction::DeferToTauriRestart,
        Some(_) => ExitRequestAction::CleanupAndExit,
    }
}

// ============================================================
// 在应用主动退出前显式持久化窗口状态
// ============================================================

fn window_state_flags() -> StateFlags {
    StateFlags::POSITION
}

/// 当前应用的退出路径会拦截 `ExitRequested` 并最终直接 `std::process::exit(0)`，
/// 这里需要在真正结束进程前手动落盘，避免 window-state 插件的默认退出钩子被绕过。
pub fn save_window_state_before_exit(app_handle: &tauri::AppHandle) {
    if let Err(err) = app_handle.save_window_state(window_state_flags()) {
        log::error!("退出前保存窗口状态失败: {err}");
    } else {
        log::info!("已在退出前保存窗口状态");
    }
}

/// 主动释放 single-instance 锁。
///
/// macOS single-instance 使用 `/tmp/{identifier}.sock`。我们有若干路径会直接
/// `std::process::exit(0)`，不会触发插件挂在 `RunEvent::Exit` 上的清理钩子。
/// 重启前主动 destroy 可以避免新进程误连旧 listener 后自行退出。
pub fn destroy_single_instance_lock(app_handle: &tauri::AppHandle) {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    tauri_plugin_single_instance::destroy(app_handle);
}

/// 清理托盘图标、释放 single-instance 锁后重启当前应用。
///
/// 直接走 `tauri::process::restart`（spawn 新进程 + `exit(0)`），不经过事件
/// 循环退出，因此 Tauri 内部的 `cleanup_before_exit` 和各插件的
/// `RunEvent::Exit` 钩子都不会执行。需要的清理由调用方与本函数显式补偿：
/// 窗口状态、代理/Live 恢复（调用方）；托盘图标、single-instance 锁（本函数）。
///
/// 有意不调 `AppHandle::cleanup_before_exit()`：它会在调用线程上 Drop 托盘
/// 图标，而 macOS 的 NSStatusItem 操作要求主线程；`set_visible(false)` 走
/// `run_item_main_thread` 代理，跨线程安全（见 `remove_tray_icon_before_exit`）。
pub fn restart_process(app_handle: &tauri::AppHandle) -> ! {
    codex_accounts::login::shutdown();
    remove_tray_icon_before_exit(app_handle);
    destroy_single_instance_lock(app_handle);
    tauri::process::restart(&app_handle.env());
}

#[cfg(test)]
mod tests {
    /// The database-too-new recovery screen calls `install_update_and_restart`,
    /// which needs the staged-update state. `setup` returns before registering
    /// anything in that case, so the state must be added on the Builder.
    #[test]
    fn staged_update_state_is_registered_before_setup_can_return_early() {
        let production = include_str!("lib.rs")
            .split(
                "#[cfg(test)]
mod tests {",
            )
            .next()
            .expect("source");
        assert!(production.contains(".manage(commands::StagedUpdateState("));
        assert!(
            !production.contains("app.manage(commands::StagedUpdateState"),
            "registering it inside setup breaks the recovery screen"
        );
    }

    use super::{
        classify_exit_request, enabled_proxy_apps_on_startup, redact_url_for_log,
        redact_url_for_log_with_secrets, redact_url_origin_for_log, runtime_log_level_allows,
        strip_bare_userinfo, ExitRequestAction,
    };
    use crate::database::Database;
    use crate::settings::VisibleApps;

    #[test]
    fn log_url_redaction_strips_credentials_and_query_keeps_path() {
        // userinfo 与整个 query 剥离，path 保留用于诊断 base_url 配错。
        assert_eq!(
            redact_url_for_log(
                "https://user:secret@example.com:8443/v1/models?key=top-secret&alt=sse"
            ),
            "https://example.com:8443/v1/models"
        );
        // scheme-relative 保持形态，userinfo 去掉。
        assert_eq!(
            redact_url_for_log("//user:sk-secret@gw.example.com/v1"),
            "//gw.example.com/v1"
        );
        // 无 scheme 的裸 userinfo。
        assert_eq!(
            redact_url_for_log("user:sk-secret@gw.example.com/v1"),
            "gw.example.com/v1"
        );
        // 无法解析为绝对 URL 时：丢 query，其余原样保留。
        assert_eq!(redact_url_for_log("not-a-url?token=secret"), "not-a-url");
        // 裸 userinfo 后跟 query/fragment（无 `/`）时，`@` 前、`?`/`#` 前的 userinfo 仍应被剥掉。
        assert_eq!(
            redact_url_for_log("user:secret@gw.example.com?key=1"),
            "gw.example.com"
        );
        // 不再对 path 段做“看起来像密钥”的形状猜测，正常路径完整保留。
        assert_eq!(
            redact_url_for_log("https://host.example/v1/models/gemini-2.5-pro"),
            "https://host.example/v1/models/gemini-2.5-pro"
        );
    }

    #[test]
    fn strip_bare_userinfo_treats_slash_query_and_fragment_as_authority_end() {
        // 直接调用时，`?` 和 `#` 也应视为 authority 结束；`@` 在其之前的 userinfo 仍被剥除。
        assert_eq!(strip_bare_userinfo("user:pass@host/path"), "host/path");
        assert_eq!(strip_bare_userinfo("user:pass@host?x=1"), "host?x=1");
        assert_eq!(strip_bare_userinfo("user:pass@host#frag"), "host#frag");
        // `?`/`#` 早于 `@` 出现时，`@` 属于 path/query 内容而非 userinfo，应原样保留。
        assert_eq!(strip_bare_userinfo("host/path?user@x"), "host/path?user@x");
        assert_eq!(strip_bare_userinfo("host#user@x"), "host#user@x");
        // 无 `@` 时原样返回。
        assert_eq!(strip_bare_userinfo("host/path"), "host/path");
    }

    #[test]
    fn log_url_redaction_replaces_known_secret_values() {
        // 精确匹配已知密钥值：无论它出现在 path 还是别处都被抹掉。
        let secrets = vec!["k-9f3a7c2b1e".to_string()];
        assert_eq!(
            redact_url_for_log_with_secrets("https://gw.example.com/k-9f3a7c2b1e/v1", &secrets),
            "https://gw.example.com/[REDACTED]/v1"
        );
        // 过短(<8)的已知值不参与子串脱敏，避免误伤 /v1/ 之类的正常路径。
        let short_secrets = vec!["api".to_string()];
        assert_eq!(
            redact_url_for_log_with_secrets("https://api.example.com/v1", &short_secrets),
            "https://api.example.com/v1"
        );
    }

    #[test]
    fn log_url_origin_drops_path_for_credential_in_path() {
        // 没有已知密钥可脱敏时，凭据可能整个内嵌在 path，只记 origin。
        assert_eq!(
            redact_url_origin_for_log("https://gw.example.com/k-9f3a7c2b1e/v1"),
            "https://gw.example.com"
        );
        assert_eq!(
            redact_url_origin_for_log("https://user:pass@gw.example.com:8443/secret/v1"),
            "https://gw.example.com:8443"
        );
        assert_eq!(
            redact_url_origin_for_log("//gw.example.com/secret/v1"),
            "//gw.example.com"
        );
    }

    #[test]
    fn runtime_log_filter_honors_dynamic_max_level() {
        assert!(!runtime_log_level_allows(
            log::Level::Error,
            log::LevelFilter::Off
        ));
        assert!(runtime_log_level_allows(
            log::Level::Error,
            log::LevelFilter::Info
        ));
        assert!(runtime_log_level_allows(
            log::Level::Info,
            log::LevelFilter::Info
        ));
        assert!(!runtime_log_level_allows(
            log::Level::Debug,
            log::LevelFilter::Info
        ));
    }

    #[test]
    fn no_code_keeps_app_alive_in_tray() {
        assert_eq!(classify_exit_request(None), ExitRequestAction::StayInTray);
    }

    #[test]
    fn restart_exit_code_defers_to_tauri_default_restart() {
        assert_eq!(
            classify_exit_request(Some(tauri::RESTART_EXIT_CODE)),
            ExitRequestAction::DeferToTauriRestart
        );
    }

    #[test]
    fn user_exit_codes_run_cleanup_then_exit() {
        assert_eq!(
            classify_exit_request(Some(0)),
            ExitRequestAction::CleanupAndExit
        );
        assert_eq!(
            classify_exit_request(Some(1)),
            ExitRequestAction::CleanupAndExit
        );
    }

    #[tokio::test]
    async fn exit_cleanup_watchdog_bounds_hung_cleanup_and_passes_fast_cleanup() {
        assert!(
            super::run_exit_cleanup_with_timeout(std::time::Duration::from_secs(1), async {}).await
        );
        assert!(
            !super::run_exit_cleanup_with_timeout(
                std::time::Duration::from_millis(30),
                std::future::pending::<()>(),
            )
            .await
        );
    }

    async fn enable_takeover(db: &Database, app: &str) {
        let mut config = db
            .get_proxy_config_for_app(app)
            .await
            .expect("read proxy config");
        config.enabled = true;
        db.update_proxy_config_for_app(config)
            .await
            .expect("enable proxy config");
    }

    #[tokio::test]
    async fn startup_proxy_restore_needs_autostart_set_visibility_and_takeover() {
        let db = Database::memory().expect("initialize database");
        let codex_only = VisibleApps::default();

        // Nothing was taken over: nothing resumes.
        assert!(enabled_proxy_apps_on_startup(&db, &codex_only)
            .await
            .is_empty());

        for app in ["codex", "grokbuild", "claude", "gemini"] {
            enable_takeover(&db, app).await;
        }
        assert_eq!(
            enabled_proxy_apps_on_startup(&db, &codex_only).await,
            vec!["codex"]
        );

        let everything_visible = VisibleApps {
            claude: true,
            claude_desktop: true,
            codex: true,
            gemini: true,
            grokbuild: true,
            opencode: true,
            openclaw: true,
            hermes: true,
            pi: true,
            omp: true,
            agy: true,
            mcode: true,
            kimi: true,
            dsh: true,
            copilot: true,
            workbuddy: true,
            codebuddy: true,
        };
        assert_eq!(
            enabled_proxy_apps_on_startup(&db, &everything_visible).await,
            vec!["codex", "grokbuild"]
        );

        // A hidden Codex does not auto-start either.
        let codex_hidden = VisibleApps {
            codex: false,
            ..VisibleApps::default()
        };
        assert!(enabled_proxy_apps_on_startup(&db, &codex_hidden)
            .await
            .is_empty());
    }
}

#[cfg(test)]
mod dwm_attribute_tests {
    use super::apply_supported_dwm_attribute;
    use std::sync::Mutex;

    #[test]
    fn unsupported_attribute_is_not_retried_but_other_errors_are() {
        let unsupported = Mutex::new(false);
        apply_supported_dwm_attribute(&unsupported, "test", || -2147024809);
        apply_supported_dwm_attribute(&unsupported, "test", || {
            panic!("retried unsupported attribute")
        });
        let other = Mutex::new(false);
        let mut calls = 0;
        for result in [-2147467259, 0, 0] {
            apply_supported_dwm_attribute(&other, "other", || {
                calls += 1;
                result
            });
        }
        assert_eq!(calls, 3);
        assert!(!*other.lock().unwrap());
    }
}
