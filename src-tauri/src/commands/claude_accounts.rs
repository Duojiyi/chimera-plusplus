//! Claude Code saved-login switching and Claude Desktop profiles.

use std::path::{Path, PathBuf};

use tauri::State;

use crate::claude_accounts::code::bindings::{self, BindingDto};
use crate::claude_accounts::code::browser_login::{self, LoginPoll};
use crate::claude_accounts::code::manage;
use crate::claude_accounts::code::sessions;
use crate::claude_accounts::code::transfer::{self, ImportReport};
use crate::claude_accounts::code::{
    self, CodeAccountDto, CodeAccountsDto, CodeVault, LivePaths, SwitchOutcome,
};
use crate::claude_accounts::desktop::{self, DesktopProfileDto};
use crate::claude_accounts::desktop_swap;
use crate::claude_accounts::quota::{self, DesktopQuotaDto, QuotaView};
use crate::claude_accounts::usage::{self, UsageOverview};
use crate::error::AppError;
use crate::store::AppState;

fn unfinished(_: tauri::Error) -> AppError {
    AppError::Message("后台任务未完成，请重试".to_string())
}

// ===== Claude Code =====

#[tauri::command]
pub async fn list_claude_code_accounts() -> Result<CodeAccountsDto, AppError> {
    tauri::async_runtime::spawn_blocking(|| -> Result<CodeAccountsDto, AppError> {
        let vault = CodeVault::open_default()?;
        Ok(code::list_in(&vault, &LivePaths::current()))
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn save_current_claude_code_login(
    name: Option<String>,
) -> Result<CodeAccountDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        code::save_current_in(&vault, &LivePaths::current(), name.as_deref())
    })
    .await
    .map_err(unfinished)?
}

/// `allow_running`: the user confirmed switching although a Claude Code
/// process is running (it may write the old login back).
#[tauri::command]
pub async fn switch_claude_code_account(
    id: String,
    allow_running: bool,
) -> Result<SwitchOutcome, AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    // Never overlap a token refresh of the same account.
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        code::switch_in(
            &vault,
            &LivePaths::current(),
            &id,
            allow_running,
            crate::claude_accounts::claude_code_running,
        )
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn rename_claude_code_account(id: String, name: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        code::rename_in(&vault, &id, &name)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn set_claude_account_note(id: String, note: String) -> Result<(), AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        code::set_note_in(&vault, &id, &note)
    })
    .await
    .map_err(unfinished)?
}

/// Imports logins from pasted text: a claude-swap export or a
/// `.credentials.json`.
#[tauri::command]
pub async fn import_claude_logins_text(text: String) -> Result<ImportReport, AppError> {
    if text.len() as u64 > transfer::MAX_IMPORT_BYTES {
        return Err(AppError::InvalidInput("内容太大（最多 8 MiB）".to_string()));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        transfer::import_in(&vault, &text)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn delete_claude_code_account(id: String) -> Result<(), AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    let _swap = DESKTOP_SWAP.lock().await;
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let uuid = code::account_uuid_of(&vault, &id).ok().flatten();
        code::delete_in(&vault, &id)?;
        // Its Claude Desktop sign-in goes with it; a failure here is picked up
        // by the next sweep of leftovers.
        if let Err(error) = desktop_swap::forget_account(&vault, &id, uuid.as_deref()) {
            log::warn!("删除账号后清理 Desktop 登录失败: {error}");
        }
        Ok(())
    })
    .await
    .map_err(unfinished)?
}

/// Saves a pasted setup-token (`claude setup-token`) or Console API key as an
/// account. Nothing is sent anywhere to check it.
#[tauri::command]
pub async fn add_claude_secret_account(
    name: Option<String>,
    secret: String,
) -> Result<CodeAccountDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        manage::add_secret_in(&vault, name.as_deref(), &secret)
    })
    .await
    .map_err(unfinished)?
}

/// Holds a saved login out of use, or puts it back.
#[tauri::command]
pub async fn set_claude_account_disabled(id: String, disabled: bool) -> Result<(), AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        manage::set_disabled_in(&vault, &LivePaths::current(), &id, disabled)
    })
    .await
    .map_err(unfinished)?
}

/// Puts the listed logins first, in the given order.
#[tauri::command]
pub async fn reorder_claude_accounts(ids: Vec<String>) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        manage::reorder_in(&vault, &ids)
    })
    .await
    .map_err(unfinished)?
}

/// `force`: a manual refresh; otherwise a reading less than five minutes old
/// is reused.
#[tauri::command]
pub async fn get_claude_code_account_quota(id: String, force: bool) -> Result<QuotaView, AppError> {
    quota::account_quota(id, force).await
}

// ===== Claude login files and browser authorization =====

/// What an export wrote. The file holds live tokens.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeLoginExport {
    pub path: String,
    pub count: usize,
    /// Saved logins left out because they lack the account block the format needs.
    pub skipped: usize,
}

/// Writes saved logins (all, or the given ids) to a JSON file the user picks.
/// `None` when the save dialog was cancelled.
#[tauri::command]
pub async fn export_claude_logins<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    ids: Option<Vec<String>>,
) -> Result<Option<ClaudeLoginExport>, AppError> {
    use tauri_plugin_dialog::DialogExt;
    for id in ids.iter().flatten() {
        crate::claude_accounts::validate_account_id(id)?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let exported = transfer::export_in(&vault, &LivePaths::current(), ids.as_deref())?;
        let file_name = format!(
            "chimera-claude-logins-{}.json",
            chrono::Local::now().format("%Y%m%d")
        );
        let selected = app
            .dialog()
            .file()
            .set_title("导出 Claude 登录凭证（文件里是明文令牌）")
            .add_filter("JSON", &["json"])
            .set_file_name(&file_name)
            .blocking_save_file();
        let Some(selected) = selected else {
            return Ok(None);
        };
        let path = selected
            .into_path()
            .map_err(|e| AppError::Message(format!("无效的保存位置: {e}")))?;
        crate::config::atomic_write_checked::<AppError, _>(
            &path,
            exported.json.as_bytes(),
            true,
            || Ok(()),
        )?;
        Ok(Some(ClaudeLoginExport {
            path: path.display().to_string(),
            count: exported.count,
            skipped: exported.skipped,
        }))
    })
    .await
    .map_err(unfinished)?
}

/// Reads a login file (claude-swap's export, or Claude Code's
/// `.credentials.json`) the user picks. `None` when the dialog was cancelled.
#[tauri::command]
pub async fn import_claude_logins<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Option<ImportReport>, AppError> {
    use tauri_plugin_dialog::DialogExt;
    tauri::async_runtime::spawn_blocking(move || {
        let selected = app
            .dialog()
            .file()
            .set_title("导入 Claude 登录凭证")
            .add_filter("JSON", &["json"])
            .blocking_pick_file();
        let Some(selected) = selected else {
            return Ok(None);
        };
        let path = selected
            .into_path()
            .map_err(|e| AppError::Message(format!("无效的文件位置: {e}")))?;
        let bytes = read_chosen_file(&path, transfer::MAX_IMPORT_BYTES).map_err(|e| {
            AppError::Message(format!("无法读取这个文件（需要 8 MiB 以内的 JSON）: {e}"))
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| AppError::Message("这个文件不是 UTF-8 文本".to_string()))?;
        let vault = CodeVault::open_default()?;
        transfer::import_in(&vault, &text).map(Some)
    })
    .await
    .map_err(unfinished)?
}

/// A file the user picked in the system dialog, read up to `limit` bytes.
/// Links are followed: a file in a OneDrive folder is a reparse point too.
fn read_chosen_file(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("文件太大"));
    }
    Ok(bytes)
}

/// Opens the claude.ai authorization in the browser (and a console window for
/// the pasted login code) and returns the flow id to poll.
#[tauri::command]
pub async fn begin_claude_browser_login() -> Result<String, AppError> {
    tauri::async_runtime::spawn_blocking(|| {
        let vault = CodeVault::open_default()?;
        let cli = super::misc::resolve_path_default("claude").ok_or_else(|| {
            AppError::Message(
                "没有找到 claude 命令。请先安装 Claude Code，并确认在终端里能运行 claude。"
                    .to_string(),
            )
        })?;
        browser_login::begin(&vault, &cli)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn poll_claude_browser_login(id: String) -> Result<LoginPoll, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        browser_login::poll(&vault, &id)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn cancel_claude_browser_login(id: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        browser_login::cancel(&vault, &id)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn submit_claude_browser_callback(id: String, input: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || browser_login::submit_callback(&id, &input))
        .await
        .map_err(unfinished)?
}

// ===== Parallel sessions and bound folders =====

/// The result of starting Claude in a terminal.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLaunch {
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pub dir: Option<String>,
    /// The folder's binding chose the account.
    pub via_binding: bool,
    /// The account is the login Claude Code already uses, so a plain
    /// terminal was opened instead of a session folder.
    pub uses_default_login: bool,
    /// Things that were not shared into the session, for the user to read.
    pub warnings: Vec<String>,
}

/// How to start `claude` on a login's session folder from a shell that is
/// already open.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCommands {
    pub dir: String,
    pub cmd: String,
    pub powershell: String,
}

fn checked_folder(raw: &str) -> Result<PathBuf, AppError> {
    let (_, display) = bindings::check_path(raw)?;
    let path = PathBuf::from(display);
    if !path.is_dir() {
        return Err(AppError::InvalidInput("这个目录不存在".to_string()));
    }
    Ok(path)
}

/// In a double-quoted batch value only `%` needs care (`"` cannot be in a
/// Windows path, and delayed expansion is off).
fn batch_quoted(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

/// The batch file that starts `claude`: on a session folder (clearing what
/// would override the login and holding the lock, as the folder's launcher
/// does), or plain. It makes the folder current (the user's home when none
/// was chosen), restores the console's code page, and removes its own folder
/// when it ends.
pub(crate) fn session_script(session_dir: Option<&Path>, cwd: Option<&Path>) -> String {
    let mut lines = vec![
        "@echo off".to_string(),
        "setlocal DisableDelayedExpansion".to_string(),
        sessions::NO_CURRENT_DIR_LINE.to_string(),
        "for /f \"tokens=2 delims=:\" %%a in ('chcp') do set \"CHIMERA_CP=%%a\"".to_string(),
        "chcp 65001 >nul".to_string(),
    ];
    lines.push(match cwd {
        Some(cwd) => {
            let text = batch_quoted(cwd);
            if text.starts_with(r"\\") {
                // `cd` cannot make a UNC path current; `pushd` maps it first.
                format!("pushd \"{text}\" || goto :done")
            } else {
                format!("cd /d \"{text}\" || goto :done")
            }
        }
        // Not wherever this app happens to be running from.
        None => "cd /d \"%USERPROFILE%\" || goto :done".to_string(),
    });
    match session_dir {
        Some(dir) => lines.extend(sessions::launcher_body(dir)),
        None => lines.push("call claude".to_string()),
    }
    lines.extend([
        ":done".to_string(),
        "chcp %CHIMERA_CP% >nul".to_string(),
        "endlocal".to_string(),
        // A batch file cannot delete itself and go on; ending it with an
        // error and running the removal after it can.
        "(goto) 2>nul & rmdir /s /q \"%~dp0\"".to_string(),
    ]);
    lines.join("\r\n") + "\r\n"
}

#[cfg(windows)]
fn launch_session_script(script: &str) -> Result<(), AppError> {
    use std::io::Write;
    // A directory only this user can enter holds the script; the script
    // removes it when `claude` ends.
    let launch_dir = tempfile::Builder::new()
        .prefix("chimera-launch-")
        .tempdir()
        .map_err(|e| AppError::Message(format!("创建临时目录失败: {e}")))?
        .keep();
    let bat = launch_dir.join("session.bat");
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&bat)
        .and_then(|mut file| file.write_all(script.as_bytes()));
    let result = written
        .map_err(|e| AppError::Message(format!("写入启动脚本失败: {e}")))
        .and_then(|()| {
            super::misc::run_script_in_preferred_terminal(&bat).map_err(AppError::Message)
        });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&launch_dir);
    }
    result
}

#[cfg(not(windows))]
fn launch_session_script(_script: &str) -> Result<(), AppError> {
    Err(AppError::Message(
        "并行会话目前只支持 Windows。可以用「复制启动命令」在自己的终端里使用。".to_string(),
    ))
}

/// Opens a terminal running `claude`: for a saved login (its own session
/// folder), for a folder (the login bound to it, else the default login), or
/// both. Only a login's session folder is touched, never the live login.
#[tauri::command]
pub async fn open_claude_session(
    id: Option<String>,
    dir: Option<String>,
) -> Result<SessionLaunch, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        if id.is_none() && dir.is_none() {
            return Err(AppError::InvalidInput("请选择账号或目录".to_string()));
        }
        if let Some(id) = &id {
            crate::claude_accounts::validate_account_id(id)?;
        }
        let cwd = dir.as_deref().map(checked_folder).transpose()?;
        let vault = CodeVault::open_default()?;
        let paths = LivePaths::current();
        let mut via_binding = false;
        let account_id = match (id, &cwd) {
            (Some(id), _) => Some(id),
            (None, Some(cwd)) => match bindings::resolve_in(&vault, &cwd.to_string_lossy())? {
                Some(binding) => match binding.state {
                    bindings::BindingState::Ready => {
                        via_binding = true;
                        Some(binding.account_id)
                    }
                    bindings::BindingState::Missing => {
                        return Err(AppError::Message(
                            "这个目录绑定的账号已经不在了。请重新绑定或解除绑定。".to_string(),
                        ))
                    }
                    bindings::BindingState::Disabled => {
                        return Err(AppError::Message(format!(
                            "这个目录绑定的账号「{}」已停用。请先启用它，或改绑别的账号。",
                            binding.account_name.unwrap_or_default()
                        )))
                    }
                },
                None => None,
            },
            (None, None) => None,
        };
        let uses_default_login = account_id
            .as_deref()
            .is_some_and(|id| sessions::is_live_login(&vault, &paths, id));
        let prepared = match (&account_id, uses_default_login) {
            (Some(id), false) => Some(sessions::prepare_in(&vault, &paths, id)?),
            _ => None,
        };
        let account_name = match &prepared {
            Some(prepared) => Some(prepared.name.clone()),
            None => account_id
                .as_deref()
                .and_then(|id| vault.read_slot(id).ok())
                .map(|slot| slot.name().to_string()),
        };
        let script = session_script(prepared.as_ref().map(|p| p.dir.as_path()), cwd.as_deref());
        launch_session_script(&script)?;
        Ok(SessionLaunch {
            account_id,
            account_name,
            dir: cwd.map(|dir| dir.display().to_string()),
            via_binding,
            uses_default_login,
            warnings: prepared.map(|p| p.warnings).unwrap_or_default(),
        })
    })
    .await
    .map_err(unfinished)?
}

/// Prepares a login's session folder and returns the commands that use it.
#[tauri::command]
pub async fn get_claude_session_commands(id: String) -> Result<SessionCommands, AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let prepared = sessions::prepare_in(&vault, &LivePaths::current(), &id)?;
        let (cmd, powershell) = sessions::shell_commands(&prepared.launcher);
        Ok(SessionCommands {
            dir: prepared.dir.display().to_string(),
            cmd,
            powershell,
        })
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn list_claude_bindings() -> Result<Vec<BindingDto>, AppError> {
    tauri::async_runtime::spawn_blocking(|| {
        let vault = CodeVault::open_default()?;
        bindings::list_in(&vault)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn set_claude_binding(path: String, account_id: String) -> Result<BindingDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        bindings::set_in(&vault, &path, &account_id)
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn remove_claude_binding(path: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        bindings::remove_in(&vault, &path)
    })
    .await
    .map_err(unfinished)?
}

/// Lets the user pick a folder. `None` when the dialog was cancelled.
#[tauri::command]
pub async fn pick_claude_folder<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Option<String>, AppError> {
    use tauri_plugin_dialog::DialogExt;
    tauri::async_runtime::spawn_blocking(move || {
        let Some(selected) = app
            .dialog()
            .file()
            .set_title("选择目录")
            .blocking_pick_folder()
        else {
            return Ok(None);
        };
        let path = selected
            .into_path()
            .map_err(|e| AppError::Message(format!("无效的目录位置: {e}")))?;
        let (_, display) = bindings::check_path(&path.to_string_lossy())?;
        Ok(Some(display))
    })
    .await
    .map_err(unfinished)?
}

// ===== Usage overview =====

/// What a million tokens of each kind cost, applied to a count.
fn cost_of(pricing: &crate::proxy::usage::calculator::ModelPricing, tokens: &usage::Tokens) -> f64 {
    use rust_decimal::prelude::ToPrimitive;
    use rust_decimal::Decimal;
    let million = Decimal::from(1_000_000);
    // The cache-write price is the 5-minute one; the part kept for an hour
    // costs 1.6 times that, as on the usage page.
    let one_hour = tokens.cache_write_1h.min(tokens.cache_write);
    let weighted_writes = Decimal::from(tokens.cache_write - one_hour)
        + Decimal::from(one_hour) * Decimal::new(16, 1);
    let cost = Decimal::from(tokens.input) * pricing.input_cost_per_million / million
        + Decimal::from(tokens.output) * pricing.output_cost_per_million / million
        + Decimal::from(tokens.cache_read) * pricing.cache_read_cost_per_million / million
        + weighted_writes * pricing.cache_creation_cost_per_million / million;
    cost.to_f64().unwrap_or(0.0)
}

/// Tokens and estimated cost of what Claude Code has done, by day, project,
/// model and login, over the last `range_days` days (`None` for all).
#[tauri::command]
pub async fn get_claude_usage_overview(
    state: State<'_, AppState>,
    range_days: Option<u32>,
) -> Result<UsageOverview, AppError> {
    let db = state.db.clone();
    let range_days = range_days.map(|days| days.clamp(1, 3650));
    tauri::async_runtime::spawn_blocking(move || {
        db.ensure_model_pricing_seeded()?;
        let vault = CodeVault::open_default()?;
        let roots = usage::roots(&vault, crate::config::get_claude_config_dir());
        let scan = usage::scan(&roots);
        let prices = db.with_connection(|conn| {
            Ok(scan
                .models()
                .into_iter()
                .map(|model| {
                    let pricing = crate::services::usage_stats::find_model_pricing(conn, &model);
                    (model, pricing)
                })
                .collect::<std::collections::HashMap<_, _>>())
        })?;
        let price = |model: &str, tokens: &usage::Tokens| {
            prices
                .get(model)
                .and_then(Option::as_ref)
                .map(|pricing| cost_of(pricing, tokens))
        };
        Ok(usage::summarize(
            &scan,
            &roots,
            range_days,
            usage::today(),
            &price,
        ))
    })
    .await
    .map_err(unfinished)?
}

// ===== Claude Desktop =====

#[tauri::command]
pub async fn list_claude_desktop_profiles() -> Result<Vec<DesktopProfileDto>, AppError> {
    tauri::async_runtime::spawn_blocking(desktop::list)
        .await
        .map_err(unfinished)?
}

/// Plan and quota of a Claude Desktop account (`default` = the app's own
/// data folder), read with its sign-in but never refreshing it.
#[tauri::command]
pub async fn get_claude_desktop_profile_quota(
    id: String,
    force: bool,
) -> Result<DesktopQuotaDto, AppError> {
    quota::desktop_quota(id, force).await
}

#[tauri::command]
pub async fn create_claude_desktop_profile(name: String) -> Result<DesktopProfileDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || desktop::create(&name))
        .await
        .map_err(unfinished)?
}

#[tauri::command]
pub async fn rename_claude_desktop_profile(
    id: String,
    name: String,
) -> Result<DesktopProfileDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || desktop::rename(&id, &name))
        .await
        .map_err(unfinished)?
}

#[tauri::command]
pub async fn delete_claude_desktop_profile(id: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || desktop::delete(&id))
        .await
        .map_err(unfinished)?
}

#[tauri::command]
pub async fn launch_claude_desktop_profile(
    state: State<'_, AppState>,
    id: String,
) -> Result<(), AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Same installation detection as the Claude Desktop page.
        let installation = crate::claude_desktop_config::get_status(&db, false)
            .ok()
            .and_then(|status| status.installation_path)
            .map(PathBuf::from);
        if id == quota::DEFAULT_DESKTOP_ID {
            desktop::launch_default(installation)
        } else {
            desktop::launch(&id, installation)
        }
    })
    .await
    .map_err(unfinished)?
}

// ===== Default Claude Desktop =====

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopSwapState {
    Done,
    /// Claude Desktop has to be closed first and was not allowed to be.
    DesktopRunning,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSwapOutcome {
    pub status: DesktopSwapState,
    /// It was running and was closed for this.
    pub was_running: bool,
    /// ...and has been opened again.
    pub restarted: bool,
    /// The sign-in that was replaced was kept as this login's snapshot.
    pub saved_outgoing_for: Option<String>,
    /// The sign-in that was replaced matched no saved login and was stashed.
    pub stashed_outgoing: bool,
}

impl DesktopSwapOutcome {
    fn running() -> Self {
        Self {
            status: DesktopSwapState::DesktopRunning,
            was_running: false,
            restarted: false,
            saved_outgoing_for: None,
            stashed_outgoing: false,
        }
    }
}

/// One change of the default Desktop's sign-in at a time: they all work on the
/// same data folder, whatever login they are for.
static DESKTOP_SWAP: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

fn desktop_main_dir() -> Result<PathBuf, AppError> {
    desktop_swap::main_data_dir().ok_or_else(|| {
        AppError::Message(
            "未找到 Claude Desktop 的数据目录，默认 Desktop 切换目前只支持 Windows".to_string(),
        )
    })
}

/// Reopens the default Desktop after it was closed for a swap.
fn reopen_desktop(db: &crate::database::Database) -> bool {
    let installation = crate::claude_desktop_config::get_status(db, false)
        .ok()
        .and_then(|status| status.installation_path)
        .map(PathBuf::from);
    match desktop::launch_default(installation) {
        Ok(()) => true,
        Err(error) => {
            log::warn!("重新打开 Claude Desktop 失败: {error}");
            false
        }
    }
}

/// Reopens Desktop unless a swap was left unfinished: opened on a folder
/// that is half one login and half another, it takes it for a different
/// person and resets what it keeps for the old one.
fn reopen_if_whole(db: &crate::database::Database, vault: &CodeVault) -> bool {
    if desktop_swap::needs_recovery(vault) {
        return false;
    }
    reopen_desktop(db)
}

fn desktop_running(main: &Path) -> bool {
    desktop_swap::data_locked(main)
        || crate::claude_desktop_config::local_history_roots()
            .is_ok_and(|(_, api)| desktop_swap::data_locked(&api))
}

/// Closes the running Desktop. When that fails, what was ended is not known
/// to the caller, so the error says so.
fn close_desktop_for_swap(main: &Path) -> Result<bool, AppError> {
    let roots = crate::claude_desktop_config::local_history_roots().ok();
    let locked = roots
        .as_ref()
        .map(|(_, api)| api.as_path())
        .filter(|api| desktop_swap::data_locked(api));
    desktop_swap::close_main_desktop(locked.unwrap_or(main)).map_err(|error| {
        AppError::Message(format!(
            "{error}（Chimera 已经尝试结束它；如果它的窗口不见了，请手动重新打开）"
        ))
    })
}

/// A failed swap that had closed Desktop says what became of it.
fn after_close(error: AppError, was_running: bool, restarted: bool) -> AppError {
    if !was_running {
        return error;
    }
    AppError::Message(format!(
        "{error}（Claude Desktop 已被关闭{}）",
        if restarted {
            "，已重新打开"
        } else {
            "，请手动打开"
        }
    ))
}

/// Use the provider service's compensated file/selection transaction after the
/// auth swap, while Desktop is closed. The outer swap restores auth on failure.
fn activate_official_desktop(state: &AppState) -> Result<(), AppError> {
    use crate::app_config::AppType;
    use crate::services::ProviderService;
    let providers = ProviderService::list(state, AppType::ClaudeDesktop)?;
    let id = if let Some(provider) = providers
        .values()
        .find(|provider| crate::claude_desktop_config::is_official_provider(provider))
    {
        provider.id.clone()
    } else {
        let id = crate::database::CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID;
        state
            .db
            .ensure_official_seed_by_id(id, AppType::ClaudeDesktop)?;
        let provider = state
            .db
            .get_provider_by_id(id, AppType::ClaudeDesktop.as_str())?
            .ok_or_else(|| AppError::Message("无法创建官方登录线路".into()))?;
        if !crate::claude_desktop_config::is_official_provider(&provider) {
            return Err(AppError::Message(
                "官方线路标识已被其他配置占用，请先添加官方线路。".into(),
            ));
        }
        id.to_string()
    };
    ProviderService::switch(state, AppType::ClaudeDesktop, &id)?;
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopProviderSwitchOutcome {
    status: DesktopSwapState,
    was_running: bool,
    restarted: bool,
    warnings: Vec<String>,
}

/// Keep provider transactions, history preparation and the close/reopen flow in
/// one command. The first call only asks for consent when Desktop is running.
#[tauri::command]
pub async fn switch_claude_desktop_provider(
    state: State<'_, AppState>,
    id: String,
    provider: Option<crate::provider::Provider>,
    close_desktop: bool,
) -> Result<DesktopProviderSwitchOutcome, String> {
    let _swap = DESKTOP_SWAP.lock().await;
    let selected = if let Some(ref provider) = provider {
        if provider.id != id {
            return Err("线路标识不一致".into());
        }
        provider.clone()
    } else {
        crate::services::ProviderService::list(
            state.inner(),
            crate::app_config::AppType::ClaudeDesktop,
        )
        .map_err(|error| error.to_string())?
        .get(&id)
        .cloned()
        .ok_or_else(|| "未找到要切换的线路".to_string())?
    };
    crate::claude_desktop_config::validate_provider(&selected)
        .map_err(|error| error.to_string())?;
    let roots =
        crate::claude_desktop_config::local_history_roots().map_err(|error| error.to_string())?;
    let was_running =
        tauri::async_runtime::spawn_blocking(move || -> Result<Option<bool>, AppError> {
            let running =
                desktop_swap::data_locked(&roots.0) || desktop_swap::data_locked(&roots.1);
            if running && !close_desktop {
                return Ok(None);
            }
            if running {
                #[cfg(windows)]
                {
                    close_desktop_for_swap(&roots.0)?;
                }
                #[cfg(target_os = "macos")]
                {
                    close_macos_claude_desktop(&roots.0, &roots.1)?;
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                {
                    return Err(AppError::Message(
                        "请先退出 Claude Desktop 后再切换线路。".into(),
                    ));
                }
                #[cfg(any(windows, target_os = "macos"))]
                if desktop_swap::data_locked(&roots.0) || desktop_swap::data_locked(&roots.1) {
                    return Err(AppError::Message(
                        "Claude Desktop 尚未完全退出，已取消切换。".into(),
                    ));
                }
            }
            Ok(Some(running))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let Some(was_running) = was_running else {
        return Ok(DesktopProviderSwitchOutcome {
            status: DesktopSwapState::DesktopRunning,
            was_running: true,
            restarted: false,
            warnings: Vec::new(),
        });
    };
    let db = state.db.clone();
    let switched = if let Some(provider) = provider {
        super::provider::add_and_activate_provider(
            state,
            "claude-desktop".into(),
            provider,
            Some(true),
            None,
        )
        .await
        .map(|_| Vec::new())
    } else {
        super::provider::switch_provider_with_automatic_routing_state(
            state.inner().clone(),
            crate::app_config::AppType::ClaudeDesktop,
            id,
        )
        .await
        .map(|result| result.warnings)
    };
    // Existing service transactions restore config/DB/proxy on failure. Reopen
    // the restored route too, so an aborted switch leaves the app usable.
    let restarted = if was_running {
        tauri::async_runtime::spawn_blocking(move || reopen_desktop(&db))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    let warnings = switched.map_err(|error| {
        after_close(AppError::Message(error), was_running, restarted).to_string()
    })?;
    Ok(DesktopProviderSwitchOutcome {
        status: DesktopSwapState::Done,
        was_running,
        restarted,
        warnings,
    })
}

/// Which logins have a Claude Desktop sign-in saved, and who Desktop is
/// signed in as.
#[tauri::command]
pub async fn get_claude_desktop_swap_status() -> Result<desktop_swap::SwapStatus, AppError> {
    tauri::async_runtime::spawn_blocking(|| {
        let vault = CodeVault::open_default()?;
        Ok(desktop_swap::status_in(
            &vault,
            desktop_swap::main_data_dir().as_deref(),
        ))
    })
    .await
    .map_err(unfinished)?
}

/// Saves the account the default Desktop is signed in as, when no saved
/// login has it, as a Desktop-only login (no Claude Code tokens). Its
/// Desktop sign-in is then captured with `capture_claude_desktop_login`.
/// `email` is only the name shown for it.
#[tauri::command]
pub async fn save_claude_desktop_only_login(
    email: Option<String>,
) -> Result<CodeAccountDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let main = desktop_main_dir()?;
        let login = desktop_swap::login_of(&main);
        let uuid = login
            .account_uuid
            .filter(|_| login.signed_in)
            .ok_or_else(|| {
                AppError::Message("本机的 Claude Desktop 没有登录，没有可导入的账号".to_string())
            })?;
        code::save_desktop_only_in(&vault, &uuid, email.as_deref())
    })
    .await
    .map_err(unfinished)?
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopImportOutcome {
    #[serde(flatten)]
    pub outcome: DesktopSwapOutcome,
    pub account: Option<CodeAccountDto>,
}

/// Checks before creating an account; cancelling the close prompt leaves no partial import.
#[tauri::command]
pub async fn import_claude_desktop_login(
    state: State<'_, AppState>,
    expected_account_uuid: String,
    email: Option<String>,
    close_desktop: bool,
) -> Result<DesktopImportOutcome, AppError> {
    let _swap = DESKTOP_SWAP.lock().await;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let main = desktop_main_dir()?;
        desktop_swap::check_import(&main, &expected_account_uuid)?;
        let running = desktop_running(&main);
        if running && !close_desktop {
            return Ok(DesktopImportOutcome {
                outcome: DesktopSwapOutcome::running(),
                account: None,
            });
        }
        let was_running = running && close_desktop_for_swap(&main)?;
        let imported =
            desktop_swap::import_in(&vault, &main, &expected_account_uuid, email.as_deref());
        let restarted = was_running && reopen_if_whole(&db, &vault);
        let account = imported.map_err(|error| after_close(error, was_running, restarted))?;
        quota::forget_default_desktop(&vault);
        Ok(DesktopImportOutcome {
            outcome: DesktopSwapOutcome {
                status: DesktopSwapState::Done,
                was_running,
                restarted,
                saved_outgoing_for: None,
                stashed_outgoing: false,
            },
            account: Some(account),
        })
    })
    .await
    .map_err(unfinished)?
}

#[tauri::command]
pub async fn get_claude_desktop_account_quota(
    id: String,
    force: bool,
) -> Result<quota::DesktopQuotaDto, AppError> {
    quota::desktop_account_quota(id, force).await
}

/// Saves the default Desktop's current sign-in for a saved login. With
/// `close_desktop`, a running Desktop is closed first and reopened after.
#[tauri::command]
pub async fn capture_claude_desktop_login(
    state: State<'_, AppState>,
    id: String,
    close_desktop: bool,
) -> Result<DesktopSwapOutcome, AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    let _swap = DESKTOP_SWAP.lock().await;
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let vault = CodeVault::open_default()?;
        let main = desktop_main_dir()?;
        // The cheap checks come before Desktop is closed for them.
        desktop_swap::check_capture(&vault, &main, &id)?;
        let running = desktop_running(&main);
        if running && !close_desktop {
            return Ok(DesktopSwapOutcome::running());
        }
        let was_running = running && close_desktop_for_swap(&main)?;
        let captured = desktop_swap::capture_in(&vault, &main, &id);
        let restarted = was_running && reopen_if_whole(&db, &vault);
        captured.map_err(|error| after_close(error, was_running, restarted))?;
        quota::forget_default_desktop(&vault);
        Ok(DesktopSwapOutcome {
            status: DesktopSwapState::Done,
            was_running,
            restarted,
            saved_outgoing_for: None,
            stashed_outgoing: false,
        })
    })
    .await
    .map_err(unfinished)?
}

/// Account swaps and provider switches share a listener, but account swaps
/// can ask for confirmation or roll back. Keep the listener in those cases.
/// The caller holds DESKTOP_SWAP and the profile lock through this operation.
async fn run_official_desktop_swap(
    state: &AppState,
    operation: impl FnOnce() -> Result<DesktopSwapOutcome, AppError> + Send + 'static,
) -> Result<DesktopSwapOutcome, AppError> {
    let outcome = tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(unfinished)??;
    if outcome.status == DesktopSwapState::Done {
        let _lifecycle = state.proxy_service.lock_lifecycle().await;
        state.proxy_service.release_desktop_gateway_inner().await;
    }
    Ok(outcome)
}

/// Makes the default Desktop sign in as this saved login, from its snapshot.
#[tauri::command]
pub async fn switch_claude_desktop_account(
    state: State<'_, AppState>,
    id: String,
    close_desktop: bool,
) -> Result<DesktopSwapOutcome, AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    let _swap = DESKTOP_SWAP.lock().await;
    let _profile = state.profile_apply_lock.lock().await;
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    let switch_state = state.inner().clone();
    let db = state.db.clone();
    run_official_desktop_swap(state.inner(), move || {
        let vault = CodeVault::open_default()?;
        let main = desktop_main_dir()?;
        desktop_swap::check_switch(&vault, &main, &id)?;
        let running = desktop_running(&main);
        if running && !close_desktop {
            return Ok(DesktopSwapOutcome::running());
        }
        let was_running = running && close_desktop_for_swap(&main)?;
        let switched = (|| {
            let incoming = desktop_swap::snapshot_dir(&vault, &id)?;
            crate::claude_desktop_config::preserve_local_history(false, Some(&incoming))?;
            desktop_swap::switch_in(&vault, &main, &id, || {
                activate_official_desktop(&switch_state)
            })
        })();
        // Reopen even when the swap failed, as long as the old sign-in was put back.
        let restarted = was_running && reopen_if_whole(&db, &vault);
        let result = switched.map_err(|error| after_close(error, was_running, restarted))?;
        quota::forget_default_desktop(&vault);
        Ok(DesktopSwapOutcome {
            status: DesktopSwapState::Done,
            was_running,
            restarted,
            saved_outgoing_for: result.saved_outgoing_for,
            stashed_outgoing: result.stashed_outgoing,
        })
    })
    .await
}

/// Takes the default Desktop back to its sign-in page, so this saved login
/// can be signed in there and then saved. The sign-in that was in use is kept
/// first and nobody is signed out; Desktop is opened again at the sign-in page.
#[tauri::command]
pub async fn prepare_claude_desktop_login(
    state: State<'_, AppState>,
    id: String,
    close_desktop: bool,
) -> Result<DesktopSwapOutcome, AppError> {
    crate::claude_accounts::validate_account_id(&id)?;
    let _swap = DESKTOP_SWAP.lock().await;
    let _profile = state.profile_apply_lock.lock().await;
    let lock = code::account_lock(&id);
    let _guard = lock.lock().await;
    let switch_state = state.inner().clone();
    let db = state.db.clone();
    run_official_desktop_swap(state.inner(), move || {
        let vault = CodeVault::open_default()?;
        let main = desktop_main_dir()?;
        desktop_swap::check_prepare(&vault, &main, &id)?;
        let running = desktop_running(&main);
        if running && !close_desktop {
            return Ok(DesktopSwapOutcome::running());
        }
        let was_running = running && close_desktop_for_swap(&main)?;
        let prepared = (|| {
            crate::claude_desktop_config::preserve_local_history(false, None)?;
            desktop_swap::prepare_login_in(&vault, &main, &id, || {
                activate_official_desktop(&switch_state)
            })
        })();
        // Desktop is opened either way: the sign-in page is what this is for.
        let restarted = reopen_if_whole(&db, &vault);
        let result = prepared.map_err(|error| after_close(error, was_running, restarted))?;
        quota::forget_default_desktop(&vault);
        Ok(DesktopSwapOutcome {
            status: DesktopSwapState::Done,
            was_running,
            restarted,
            saved_outgoing_for: result.saved_outgoing_for,
            stashed_outgoing: result.stashed_outgoing,
        })
    })
    .await
}

#[cfg(target_os = "macos")]
fn close_macos_claude_desktop(
    normal: &std::path::Path,
    api: &std::path::Path,
) -> Result<(), AppError> {
    use std::time::{Duration, Instant};

    let mut command = std::process::Command::new("osascript");
    command.args(["-e", "tell application \"Claude\" to quit"]);
    let _ = crate::process_utils::output_with_timeout(
        command,
        Duration::from_secs(5),
        crate::security_limits::MAX_PROCESS_OUTPUT_BYTES,
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if !desktop_swap::data_locked(normal) && !desktop_swap::data_locked(api) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if !desktop_swap::data_locked(normal) && !desktop_swap::data_locked(api) {
        return Ok(());
    }
    Err(AppError::Message(
        "未能自动退出 Claude Desktop，请手动退出（Command+Q）后再切换。".into(),
    ))
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn the_session_script_runs_claude_on_the_session_folder_from_the_chosen_folder_and_removes_itself(
    ) {
        let dir = Path::new(r"C:\Users\me\v\100%\sessions\a^1");
        let script = session_script(Some(dir), Some(Path::new(r"D:\work\100%")));
        let mut expected = vec![
            "@echo off".to_string(),
            "setlocal DisableDelayedExpansion".to_string(),
            // Not the folder it is opened in: that is a project the user may not trust.
            "set \"NoDefaultCurrentDirectoryInExePath=1\"".to_string(),
            "for /f \"tokens=2 delims=:\" %%a in ('chcp') do set \"CHIMERA_CP=%%a\"".to_string(),
            "chcp 65001 >nul".to_string(),
            "cd /d \"D:\\work\\100%%\" || goto :done".to_string(),
        ];
        // The launcher's lines are inline: `call` would read the `%` and `^`
        // of the path a second time.
        expected.extend(sessions::launcher_body(dir));
        expected.extend([
            ":done".to_string(),
            "chcp %CHIMERA_CP% >nul".to_string(),
            "endlocal".to_string(),
            "(goto) 2>nul & rmdir /s /q \"%~dp0\"".to_string(),
        ]);
        assert_eq!(script, expected.join("\r\n") + "\r\n");
        assert!(
            script.contains("set \"CLAUDE_CONFIG_DIR=C:\\Users\\me\\v\\100%%\\sessions\\a^1\"\r\n")
        );
        assert!(!script.contains("call \""), "nothing is called by path");
        // Lines are CRLF only, as cmd expects.
        assert!(!script.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn a_plain_launch_calls_claude_and_unc_folders_use_pushd() {
        let script = session_script(None, Some(Path::new(r"\\srv\share\repo")));
        assert!(script.contains("pushd \"\\\\srv\\share\\repo\" || goto :done\r\n"));
        assert!(script.contains("call claude\r\n"));
        assert!(script.contains("set \"NoDefaultCurrentDirectoryInExePath=1\"\r\n"));
        // No folder chosen: the user's home, not wherever this app runs from.
        let no_folder = session_script(Some(Path::new(r"C:\l\sessions\a1")), None);
        assert!(no_folder.contains("cd /d \"%USERPROFILE%\" || goto :done\r\n"));
        assert!(!no_folder.contains("pushd"));
    }

    #[test]
    fn a_folder_must_exist_and_be_a_plain_absolute_path() {
        assert!(checked_folder("relative").is_err());
        assert!(checked_folder("C:\\no\\such\\folder\\anywhere-123456").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(checked_folder(&dir.path().to_string_lossy()).is_ok());
    }

    #[test]
    fn usage_costs_match_the_usage_page_including_one_hour_cache_writes() {
        use crate::proxy::usage::calculator::{CostCalculator, ModelPricing};
        use crate::proxy::usage::parser::TokenUsage;
        use rust_decimal::prelude::ToPrimitive;
        let pricing = ModelPricing::from_strings("4", "20", "0.2", "5").unwrap();
        for (input, output, read, write, one_hour) in [
            (
                1_000_000_u64,
                500_000_u64,
                2_000_000_u64,
                300_000_u64,
                0_u64,
            ),
            (10, 20, 30, 1_000_000, 400_000),
            (0, 0, 0, 1_000_000, 1_000_000),
            (5, 5, 5, 100, 900),
        ] {
            let tokens = usage::Tokens {
                input,
                output,
                cache_read: read,
                cache_write: write,
                cache_write_1h: one_hour,
            };
            let page = CostCalculator::calculate(
                &TokenUsage {
                    input_tokens: input as u32,
                    output_tokens: output as u32,
                    cache_read_tokens: read as u32,
                    cache_creation_tokens: write as u32,
                    cache_creation_1h_tokens: one_hour as u32,
                    model: None,
                    message_id: None,
                },
                &pricing,
                rust_decimal::Decimal::ONE,
            )
            .total_cost
            .to_f64()
            .unwrap();
            assert!(
                (cost_of(&pricing, &tokens) - page).abs() < 1e-9,
                "{input} {output} {read} {write} {one_hour}"
            );
        }
    }

    #[tokio::test]
    async fn desktop_official_swap_releases_only_a_committed_exclusive_listener() {
        let db = std::sync::Arc::new(crate::database::Database::memory().unwrap());
        let mut config = db.get_global_proxy_config().await.unwrap();
        config.listen_port = 0;
        db.update_global_proxy_config(config).await.unwrap();
        let state = AppState::new(db);
        let proxy = &state.proxy_service;
        {
            let _lifecycle = proxy.lock_lifecycle().await;
            let _app = proxy.lock_switch_for_app("claude-desktop").await;
            proxy
                .with_desktop_gateway(Some(crate::provider::ClaudeDesktopMode::Proxy), async {
                    Ok(())
                })
                .await
                .unwrap();
        }
        run_official_desktop_swap(&state, || Ok(DesktopSwapOutcome::running()))
            .await
            .unwrap();
        assert!(proxy.is_running().await);
        assert!(
            run_official_desktop_swap(&state, || Err(AppError::Message("rollback".into())))
                .await
                .is_err()
        );
        assert!(proxy.is_running().await);
        let done = || {
            Ok(DesktopSwapOutcome {
                status: DesktopSwapState::Done,
                ..DesktopSwapOutcome::running()
            })
        };
        run_official_desktop_swap(&state, done).await.unwrap();
        assert!(!proxy.is_running().await);
        proxy.start().await.unwrap();
        run_official_desktop_swap(&state, done).await.unwrap();
        assert!(proxy.is_running().await);
        proxy.stop().await.unwrap();
    }

    #[test]
    fn a_swap_that_closed_desktop_says_what_became_of_it() {
        let error = after_close(AppError::Message("登录文件被占用".to_string()), true, true);
        assert_eq!(
            error.to_string(),
            "登录文件被占用（Claude Desktop 已被关闭，已重新打开）"
        );
        let error = after_close(AppError::Message("登录文件被占用".to_string()), true, false);
        assert!(error.to_string().ends_with("，请手动打开）"));
        let untouched = after_close(AppError::Message("x".to_string()), false, false);
        assert_eq!(untouched.to_string(), "x");
    }
}
