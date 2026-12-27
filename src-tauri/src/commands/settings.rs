#![allow(non_snake_case)]

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;

/// 应用更新下载进度（通过 `update-download-progress` 事件发给前端）。
#[derive(Clone, serde::Serialize)]
struct UpdateDownloadProgress {
    downloaded: u64,
    total: Option<u64>,
    attempt: Option<String>,
    version: String,
    phase: &'static str,
    generation: Option<u32>,
}

struct TransferMeter {
    downloaded: u64,
    last: Option<std::time::Instant>,
}

impl TransferMeter {
    fn sample(&mut self, len: usize, now: std::time::Instant) -> Option<u64> {
        self.downloaded = self.downloaded.saturating_add(len as u64);
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < std::time::Duration::from_millis(250))
        {
            return None;
        }
        self.last = Some(now);
        Some(self.downloaded)
    }
}

// Keep the unscoped legacy channel exclusively for DatabaseUpgrade.
fn emit_transfer(
    app: &AppHandle,
    attempt: &Option<String>,
    version: &str,
    downloaded: u64,
    total: Option<u64>,
    phase: &'static str,
    generation: Option<u32>,
) {
    let event = if attempt.is_some() {
        "app-update-transfer"
    } else {
        "update-download-progress"
    };
    let _ = app.emit(
        event,
        UpdateDownloadProgress {
            downloaded,
            total: total.filter(|n| *n > 0 && *n >= downloaded),
            attempt: attempt.clone(),
            version: version.to_owned(),
            phase,
            generation,
        },
    );
}

fn transfer_reporter(
    app: &AppHandle,
    attempt: &Option<String>,
    version: &str,
) -> impl FnMut(usize, Option<u64>, bool) + Send + 'static {
    let app = app.clone();
    let attempt = attempt.clone();
    let version = version.to_owned();
    let mut meter = TransferMeter {
        downloaded: 0,
        last: None,
    };
    let mut generation = 0;
    move |len, total, restarted| {
        if restarted {
            generation += 1;
            meter = TransferMeter {
                downloaded: 0,
                last: None,
            };
        }
        if let Some(downloaded) = meter.sample(len, std::time::Instant::now()) {
            emit_transfer(
                &app,
                &attempt,
                &version,
                downloaded,
                total,
                "transfer",
                Some(generation),
            );
        }
    }
}

#[test]
fn transfer_meter_throttles_events_without_dropping_bytes() {
    let now = std::time::Instant::now();
    let mut meter = TransferMeter {
        downloaded: 0,
        last: None,
    };
    assert_eq!(meter.sample(5, now), Some(5));
    assert_eq!(meter.sample(7, now), None);
    assert_eq!(
        meter.sample(3, now + std::time::Duration::from_millis(250)),
        Some(15)
    );
}

fn merge_settings_for_save(
    mut incoming: crate::settings::AppSettings,
    existing: &crate::settings::AppSettings,
) -> crate::settings::AppSettings {
    if incoming.settings_migration_version < existing.settings_migration_version {
        incoming.unify_codex_session_history = existing.unify_codex_session_history;
    }
    incoming.settings_migration_version = existing
        .settings_migration_version
        .max(incoming.settings_migration_version);
    // This device-local path is changed by the Codex runtime folder selector.
    incoming.codex_external_portable_root = existing.codex_external_portable_root.clone();
    // A stale settings form may not change opt-in proxy fallback.
    incoming.codex_allow_direct_fallback = existing.codex_allow_direct_fallback;
    incoming.codex_portable_root = existing.codex_portable_root.clone();
    match (&mut incoming.webdav_sync, &existing.webdav_sync) {
        // incoming 没有 webdav → 保留现有
        (None, _) => {
            incoming.webdav_sync = existing.webdav_sync.clone();
        }
        // incoming 有 webdav 但密码为空，且现有有密码 → 填回现有密码
        // （get_settings_for_frontend 总是清空密码，所以通过 save_settings
        //   传入的空密码意味着"保持现有"而非"用户主动清空"）
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.password.is_empty() && !existing_sync.password.is_empty() =>
        {
            incoming_sync.password = existing_sync.password.clone();
        }
        _ => {}
    }
    match (&mut incoming.s3_sync, &existing.s3_sync) {
        // incoming 没有 s3 → 保留现有
        (None, _) => {
            incoming.s3_sync = existing.s3_sync.clone();
        }
        // incoming 有 s3 但密钥为空，且现有有密钥 → 填回现有密钥
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.secret_access_key.is_empty()
                && !existing_sync.secret_access_key.is_empty() =>
        {
            incoming_sync.secret_access_key = existing_sync.secret_access_key.clone();
        }
        _ => {}
    }
    // 当前供应商由后端切换、故障转移和托盘操作共同维护。前端设置页
    // 可能持有旧快照，不能让整份保存载荷把这些权威字段回写成旧值。
    incoming.directory_scoped_providers = existing.directory_scoped_providers.clone();
    incoming.current_provider_claude = existing.current_provider_claude.clone();
    incoming.current_provider_claude_desktop = existing.current_provider_claude_desktop.clone();
    incoming.current_provider_codex = existing.current_provider_codex.clone();
    incoming.current_provider_gemini = existing.current_provider_gemini.clone();
    incoming.current_provider_grokbuild = existing.current_provider_grokbuild.clone();
    incoming.current_provider_opencode = existing.current_provider_opencode.clone();

    // 配置目录只由 patch_config_directory 修改（目录面板逐项提交）。整份保存的
    // 载荷是前端某一时刻的设置快照（例如线路表单确认通用配置时带上的旧快照），
    // 可能早于刚提交的目录；按 incoming 透传会把新目录静默改回旧值。
    incoming.claude_config_dir = existing.claude_config_dir.clone();
    incoming.codex_config_dir = existing.codex_config_dir.clone();
    incoming.gemini_config_dir = existing.gemini_config_dir.clone();
    incoming.grok_config_dir = existing.grok_config_dir.clone();
    incoming.opencode_config_dir = existing.opencode_config_dir.clone();
    incoming.openclaw_config_dir = existing.openclaw_config_dir.clone();
    incoming.hermes_config_dir = existing.hermes_config_dir.clone();
    incoming.pi_config_dir = existing.pi_config_dir.clone();
    incoming.omp_config_dir = existing.omp_config_dir.clone();
    incoming.dsh_config_dir = existing.dsh_config_dir.clone();

    // local_migrations 是纯后端状态（迁移完成标记），前端没有合法的修改场景，
    // 无条件取现有值。若按 incoming 透传：后端清掉 marker（如关闭统一会话
    // 开关）后、前端 query 缓存刷新前的一次全量保存会把旧 marker 重放回来，
    // 重新开启时被"复活"的标记挡住而漏迁。
    incoming.local_migrations = existing.local_migrations.clone();
    incoming
}

/// 获取设置
#[tauri::command]
pub async fn get_settings() -> Result<crate::settings::AppSettings, String> {
    Ok(crate::settings::get_settings_for_frontend())
}

#[derive(Debug, serde::Deserialize)]
enum PreferenceLanguage {
    #[serde(rename = "zh")]
    SimplifiedChinese,
    #[serde(rename = "zh-TW")]
    TraditionalChinese,
    #[serde(rename = "en")]
    English,
    #[serde(rename = "ja")]
    Japanese,
}

impl PreferenceLanguage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::SimplifiedChinese => "zh",
            Self::TraditionalChinese => "zh-TW",
            Self::English => "en",
            Self::Japanese => "ja",
        }
    }
}

/// Only UI preferences are patchable; routing and secrets remain backend-owned.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreferencesPatch {
    language: Option<PreferenceLanguage>,
    codex_update_source: Option<String>,
    codex_install_mode: Option<String>,
    check_codex_updates_on_start: Option<bool>,
    codex_allow_direct_fallback: Option<bool>,
    check_provider_status_on_start: Option<bool>,
    show_provider_balance: Option<bool>,
    minimize_to_tray_on_close: Option<bool>,
    lightweight_on_close: Option<bool>,
    silent_startup: Option<bool>,
    /// Sent with `silent_startup`: silent startup only applies with the tray
    /// flag on (`AppSettings::starts_hidden`).
    show_in_tray: Option<bool>,
}

impl PreferencesPatch {
    fn apply(self, settings: &mut crate::settings::AppSettings) {
        if let Some(value) = self.language {
            settings.language = Some(value.as_str().into());
        }
        if let Some(value) = self.codex_update_source {
            settings.codex_update_source = value;
        }
        if let Some(value) = self.codex_install_mode {
            settings.codex_install_mode = value;
        }
        if let Some(value) = self.check_codex_updates_on_start {
            settings.check_codex_updates_on_start = value;
        }
        if let Some(value) = self.codex_allow_direct_fallback {
            settings.codex_allow_direct_fallback = value;
        }
        if let Some(value) = self.check_provider_status_on_start {
            settings.check_provider_status_on_start = value;
        }
        if let Some(value) = self.show_provider_balance {
            settings.show_provider_balance = value;
        }
        if let Some(value) = self.lightweight_on_close {
            settings.lightweight_on_close = value;
        }
        if let Some(value) = self.minimize_to_tray_on_close {
            settings.minimize_to_tray_on_close = value;
        }
        if let Some(value) = self.silent_startup {
            settings.silent_startup = value;
        }
        if let Some(value) = self.show_in_tray {
            settings.show_in_tray = value;
        }
    }
}

#[tauri::command]
pub async fn patch_preferences(
    patch: PreferencesPatch,
) -> Result<crate::settings::AppSettings, String> {
    crate::settings::mutate_settings(|current| patch.apply(current)).map_err(|e| e.to_string())?;
    Ok(crate::settings::get_settings_for_frontend())
}

/// A directory patch is separate from UI preferences and never replays a settings snapshot.
struct ConfigDirectoryPatch {
    field: fn(&mut crate::settings::AppSettings) -> &mut Option<String>,
    path: Option<String>,
}

impl ConfigDirectoryPatch {
    fn new(app: &str, path: Option<String>) -> Result<Self, String> {
        let field: fn(&mut crate::settings::AppSettings) -> &mut Option<String> = match app {
            "claude" => |s| &mut s.claude_config_dir,
            "codex" => |s| &mut s.codex_config_dir,
            "gemini" => |s| &mut s.gemini_config_dir,
            "grokbuild" => |s| &mut s.grok_config_dir,
            "opencode" => |s| &mut s.opencode_config_dir,
            "openclaw" => |s| &mut s.openclaw_config_dir,
            "hermes" => |s| &mut s.hermes_config_dir,
            "pi" => |s| &mut s.pi_config_dir,
            "omp" => |s| &mut s.omp_config_dir,
            "dsh" => |s| &mut s.dsh_config_dir,

            _ => return Err(format!("Unknown config directory tool: {app}")),
        };
        let path = path
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(value) = path.as_deref() {
            // Check syntax across platforms, including Windows drives and WSL UNC paths.
            let bytes = value.as_bytes();
            let drive = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/');
            let unc = value.strip_prefix("\\\\").is_some_and(|rest| {
                let mut parts = rest.split('\\');
                matches!((parts.next(), parts.next()), (Some(server), Some(share))
                    if !server.is_empty() && !share.is_empty()
                        && !matches!(server, "." | ".." | "?")
                        && !matches!(share, "." | ".."))
            });
            if value.contains('\0') || !(value.starts_with('/') || drive || unc) {
                return Err(
                    "Config directory must be an absolute path (including UNC), or empty to reset"
                        .into(),
                );
            }
        }
        Ok(Self { field, path })
    }

    fn apply(self, settings: &mut crate::settings::AppSettings) {
        *(self.field)(settings) = self.path;
    }
}

#[tauri::command]
pub async fn patch_config_directory(
    state: tauri::State<'_, crate::store::AppState>,
    app: String,
    path: Option<String>,
) -> Result<bool, String> {
    let patch = ConfigDirectoryPatch::new(&app, path)?;
    if app == "codex" {
        let guards =
            super::codex_runtime::lock_codex_data_change(&state, patch.path.as_deref()).await?;
        if crate::settings::get_settings().codex_config_dir == patch.path {
            return Ok(true);
        }
        return tauri::async_runtime::spawn_blocking(move || {
            let _guards = guards;
            let _operation = if cfg!(windows) {
                let guard = super::codex_runtime::acquire_operation_lock("codex_data_directory")?;
                let configured = crate::settings::get_settings().codex_portable_root;
                let root =
                    super::codex_runtime::portable_root_for_selection(configured.as_deref())?;
                super::codex_runtime::validate_codex_data_path(&root, patch.path.as_deref())?;
                if let Some(external) = crate::settings::get_settings().codex_external_portable_root
                {
                    super::codex_runtime::validate_codex_data_path(
                        std::path::Path::new(&external),
                        patch.path.as_deref(),
                    )?;
                }
                if super::codex_runtime::codex_desktop_is_running()? {
                    return Err("请完全关闭 Codex 后再切换数据目录。".into());
                }
                Some(guard)
            } else {
                None
            };
            crate::settings::mutate_settings(|current| {
                crate::settings::detach_directory_selection(
                    current,
                    &crate::app_config::AppType::Codex,
                );
                patch.apply(current);
            })
            .map_err(|e| e.to_string())?;
            Ok(true)
        })
        .await
        .map_err(|_| "保存 Codex 数据目录时任务中断".to_string())?;
    }
    apply_tool_directory_patch(&state, &app, patch).await
}

async fn apply_tool_directory_patch(
    state: &crate::store::AppState,
    app: &str,
    patch: ConfigDirectoryPatch,
) -> Result<bool, String> {
    let tool = app
        .parse::<crate::app_config::AppType>()
        .map_err(|e| e.to_string())?;
    let _profile = state.profile_apply_lock.lock().await;
    let _lifecycle = state.proxy_service.lock_lifecycle().await;
    let _switch = state.proxy_service.lock_switch_for_app(app).await;
    if *(patch.field)(&mut crate::settings::get_settings()) == patch.path {
        return Ok(true);
    }
    if tool.spec().local_proxy
        && (state
            .db
            .has_takeover_state(app)
            .map_err(|e| e.to_string())?
            || state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&tool))
    {
        return Err(
            "该工具仍由本地路由接管或存在待恢复的备份。请先关闭接管并完成恢复，再更换配置目录。"
                .into(),
        );
    }
    crate::settings::mutate_settings(|current| {
        crate::settings::detach_directory_selection(current, &tool);
        patch.apply(current);
    })
    .map_err(|e| e.to_string())?;
    Ok(true)
}

/// 保存设置
#[tauri::command]
pub async fn save_settings(
    state: tauri::State<'_, crate::store::AppState>,
    settings: crate::settings::AppSettings,
) -> Result<bool, String> {
    // Read-then-write on a plain snapshot (the previous shape here) races
    // any concurrent backend-side write to settings — most notably the tray
    // menu / failover switching `current_provider_*` via `mutate_settings`
    // while this frontend save is in flight. The frontend's `settings`
    // payload is built from whatever `get_settings()` returned when its
    // panel last loaded, which can already be stale by the time the user
    // clicks save; merging it against a snapshot taken *now* (but still
    // outside any lock) does not fix that — a switch landing between this
    // read and the final `update_settings` write below would still be
    // silently reverted, taking the proxy's routing (which trusts settings
    // as authoritative) out of sync with what the DB/UI just switched to.
    // Do the read-merge-write inside `mutate_settings`'s write lock instead,
    // so "current" is genuinely current at the moment of merge and no
    // concurrent writer can land in between.
    let mut existing: Option<crate::settings::AppSettings> = None;
    let mut unify_codex_changed = false;
    let mut unify_codex_enabled = false;
    crate::settings::mutate_settings(|current| {
        let merged = merge_settings_for_save(settings, current);
        unify_codex_changed =
            merged.unify_codex_session_history != current.unify_codex_session_history;
        unify_codex_enabled = merged.unify_codex_session_history;
        existing = Some(current.clone());
        *current = merged;
    })
    .map_err(|e| e.to_string())?;
    let existing =
        existing.expect("mutate_settings invokes its mutator exactly once before returning Ok");

    // 统一会话开关变更时立即重写当前官方 Codex 供应商的 live 配置，
    // 不必等下一次切换才生效。
    if unify_codex_changed {
        // live 重写失败时回滚开关并把保存整体报失败：若设置保持已切换状态，
        // live 仍跑旧桶，后续的历史迁移/还原会让会话再次分裂（开启=历史
        // 迁走而新会话仍写 openai 桶；关闭=会话还原而 live 仍写 custom）。
        // 注意前端的保存载荷是完整设置表单（见 useSettings 的 saveSettings），
        // 不只是开关字段——所以这里的回滚只收窄到本代码路径真正拥有的两个
        // unify 字段，其余已合并的字段保持已提交状态（幂等，重新保存即可）。
        if let Err(err) =
            crate::services::provider::reapply_current_codex_official_live(state.inner()).await
        {
            log::warn!("统一 Codex 会话历史开关变更后重写 live 配置失败，回滚设置: {err}");
            // Revert only the fields this code path owns, inside a fresh
            // `mutate_settings` call that reads whatever is genuinely
            // current at rollback time. A blind `update_settings(existing)`
            // here would swap in the whole pre-merge snapshot and silently
            // discard any concurrent writer (tray failover, another save)
            // that landed on `settings_store` between the merge above and
            // this rollback — reintroducing the exact race this file's
            // `mutate_settings` switch was meant to close.
            let previous_unify = existing.unify_codex_session_history;
            let previous_migrate = existing.unify_codex_migrate_existing;
            if let Err(rollback_err) = crate::settings::mutate_settings(|current| {
                current.unify_codex_session_history = previous_unify;
                current.unify_codex_migrate_existing = previous_migrate;
            }) {
                log::error!("回滚统一会话开关设置失败: {rollback_err}");
            }
            return Err(format!(
                "统一 Codex 会话历史开关未生效（live 配置重写失败）: {err}"
            ));
        }

        if unify_codex_enabled {
            // 后台执行存量迁移（openai 桶 → custom 桶；仅当用户勾选了迁入既有
            // 会话，函数内部自门控）。大会话目录可能要读数秒，不能阻塞设置保存；
            // 失败时不写完成标记，下次启动自动重试。
            tauri::async_runtime::spawn_blocking(|| {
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
            });
        } else {
            // 清除标记与迁移意愿，让重新开启并再次勾选时能补迁
            // 关闭期间落入 openai 桶的官方会话。
            if let Err(err) = crate::settings::clear_codex_official_history_unify_migration() {
                log::warn!("清除统一会话迁移标记失败: {err}");
            }
            if let Err(err) = crate::settings::clear_codex_unify_migrate_existing() {
                log::warn!("清除统一会话迁移意愿失败: {err}");
            }
        }
    }
    Ok(true)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexUnifyHistoryRestoreResult {
    pub restored_jsonl_files: usize,
    pub restored_state_rows: usize,
    /// 本轮因文件疑似活跃而被推迟改写的会话文件数。成功场景下若 >0，
    /// 前端应提示"稍后重试以补齐"，而不是当作完全成功。
    pub deferred_jsonl_files: usize,
    /// 还原被跳过的原因（如当前目录没有账本），前端据此提示而非报"成功 0 项"。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
}

/// 是否存在统一会话开关的迁移备份（决定关闭弹窗里是否显示"恢复备份"勾选）。
#[tauri::command]
pub async fn has_codex_unify_history_backup() -> Result<bool, String> {
    Ok(crate::codex_history_migration::has_codex_official_history_unify_backup())
}

/// 按迁移备份账本把当时迁入共享桶的官方会话还原回 "openai" 桶。
/// 由关闭统一会话开关的确认弹窗触发；幂等，可安全重试。
#[tauri::command]
pub async fn restore_codex_unified_history() -> Result<CodexUnifyHistoryRestoreResult, String> {
    let outcome = tauri::async_runtime::spawn_blocking(|| {
        crate::codex_history_migration::restore_codex_official_history_from_backups()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Some(reason) = &outcome.skipped_reason {
        log::debug!("○ Codex official history restore skipped: {reason}");
    } else {
        log::info!(
            "✓ Codex official history restored from backups: jsonl_files={}, state_rows={}",
            outcome.restored_jsonl_files,
            outcome.restored_state_rows
        );
    }

    Ok(CodexUnifyHistoryRestoreResult {
        restored_jsonl_files: outcome.restored_jsonl_files,
        restored_state_rows: outcome.restored_state_rows,
        deferred_jsonl_files: outcome.deferred_jsonl_files,
        skipped_reason: outcome.skipped_reason,
    })
}

/// 重启应用程序（当 app_config_dir 变更后使用）
#[tauri::command]
pub async fn restart_app(app: AppHandle) -> Result<bool, String> {
    crate::save_window_state_before_exit(&app);

    // 在后台延迟重启，让函数有时间返回响应
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        // app.restart() 走 RESTART_EXIT_CODE 路径，ExitRequested 处理器会直接
        // 放行给 Tauri 默认 re-exec，不执行代理/Live 清理。但本命令用于
        // app_config_dir 变更后的重启：新实例会切到新数据库，拿不到旧库里的
        // Live 备份，无法恢复被接管的 Live 配置。因此必须趁旧实例的事件循环
        // 仍存活，在这里同步完成恢复（保留代理状态，新实例启动时自动重新接管）。
        crate::cleanup_before_exit(&app).await;
        crate::lightweight::request_window_on_next_start(&app);
        app.restart();
    });
    Ok(true)
}

/// 已下载并通过签名验证、但尚未安装的更新包。
///
/// 仅保留本次进程内的完整包。插件在下载及安装时均会校验签名。
#[derive(Default)]
pub struct StagedUpdate {
    /// 已暂存字节对应的版本号，用于安装前比对，避免装上过期的包。
    pub version: Option<String>,
    pub bytes: Option<Vec<u8>>,
}

pub struct StagedUpdateState(pub std::sync::Arc<tokio::sync::Mutex<StagedUpdate>>);

/// 取出可用于安装 `available` 版本的暂存字节；版本不符则清空暂存槽。
///
/// 版本不匹配时返回 `None`，已被取用过（`bytes` 为 `None`）时同样返回 `None`
/// ——两种情况调用方都应重新下载。抽成纯函数是为了让"绝不安装过期包"这条规则
/// 能被测试覆盖，否则它埋在需要 `AppHandle` 和网络往返的命令里无法验证。
pub(crate) fn take_staged_bytes(staged: &mut StagedUpdate, available: &str) -> Option<Vec<u8>> {
    if staged.version.as_deref() == Some(available) {
        // 命中：取走字节。版本号留着，让重复调用能区分"装过了"和"没暂存过"。
        return staged.bytes.take();
    }
    // 未命中：这份暂存已经过期，丢掉以免占着内存，也杜绝装错版本。
    *staged = StagedUpdate::default();
    None
}

/// 检查请求只取一份很小的 latest.json，总时长上限给得紧一些。
const UPDATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 建立连接的时长上限，检查与下载共用。
const UPDATE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// 连续这么久收不到任何数据就判定连接卡死；慢速但仍在传输的下载不受影响。
const UPDATE_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// 安装包下载的总时长兜底（约 13 MB）。卡死的连接由上面的空闲超时更早结束，
/// 这里只防止极慢的传输无限拖住暂存锁。
const UPDATE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const UPDATE_DOWNLOAD_TIMEOUT_MESSAGE: &str = "更新下载超时，请检查网络后重试";
const UPDATE_BLOCKED_BY_RUNTIME_MESSAGE: &str =
    "Codex 安装或皮肤操作正在进行，完成后再更新 Chimera++";

/// 传给 msiexec 的安装参数：禁止安装过程重启整机。
#[cfg(any(target_os = "windows", test))]
const WINDOWS_UPDATE_INSTALLER_ARG: &str = "REBOOT=ReallySuppress";

/// 所有应用更新请求共用的更新器：检查请求有总时长上限；检查和下载都有连接
/// 超时与空闲（读取）超时，卡住的连接会及时报错，而不是让界面一直等待。
fn bounded_updater(app: &AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    let builder = app.updater_builder();
    // Windows 上更新器以 passive 模式运行 msiexec。没有重启选项时，安装目录里有文件
    // 被占用，Windows Installer 会不经确认直接重启整机；显式传 REBOOT=ReallySuppress，
    // 被占用的文件改为下次开机时替换。旧版本更新器不带此参数，由 MSI 模板自身的
    // REBOOT 属性兜底（wix/per-user-main.wxs）。
    // Adapted from farion1231/cc-switch 1ef08d5e
    // UpdaterExt installs a default hook that clears Tauri's resource table
    // (including the single-instance mutex and tray) and hides the windows
    // BEFORE ShellExecuteW, which can still fail. Replace it, don't chain it.
    // Our Windows install path already performs reversible cleanup. On
    // successful handoff, the plugin immediately exits and Windows closes
    // the non-inheritable mutex handle before the installed app relaunches.
    #[cfg(target_os = "windows")]
    let builder = builder
        .installer_arg(WINDOWS_UPDATE_INSTALLER_ARG)
        .on_before_exit(|| {});
    builder
        .timeout(UPDATE_CHECK_TIMEOUT)
        .configure_client(|client| {
            client
                .connect_timeout(UPDATE_CONNECT_TIMEOUT)
                .read_timeout(UPDATE_STALL_TIMEOUT)
        })
        .build()
        .map_err(|e| format!("初始化更新器失败: {e}"))
}

/// 更新器错误转成中文；超时单独说明，提示用户先检查网络。
fn describe_updater_error(action: &str, error: &tauri_plugin_updater::Error) -> String {
    if matches!(error, tauri_plugin_updater::Error::Reqwest(inner) if inner.is_timeout()) {
        format!("{action}超时，请检查网络后重试")
    } else {
        format!("{action}失败: {error}")
    }
}

async fn download_native_update(
    app: &AppHandle,
    update: &tauri_plugin_updater::Update,
    on_chunk: impl FnMut(usize, Option<u64>, bool) + Send,
) -> Result<Vec<u8>, String> {
    crate::services::app_update_transfer::download_verified(
        update,
        app.path().app_cache_dir().ok(),
        UPDATE_DOWNLOAD_TIMEOUT,
        UPDATE_CONNECT_TIMEOUT,
        UPDATE_STALL_TIMEOUT,
        on_chunk,
    )
    .await
}

/// 给一次更新包下载加上外层时限。插件自身的超时之外再兜一层，保证无论下载
/// 卡在哪一步，调用方都能在时限内拿到中文错误。
async fn download_update_bytes<F>(
    deadline: std::time::Duration,
    download: F,
) -> Result<Vec<u8>, String>
where
    F: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    tokio::time::timeout(deadline, download)
        .await
        .unwrap_or_else(|_| Err(UPDATE_DOWNLOAD_TIMEOUT_MESSAGE.to_string()))
}

/// 持暂存槽锁下载并暂存 `version` 的更新包；该版本已暂存时不会开始下载。
///
/// 锁只在本函数内持有：成功、失败或超时返回时都会释放，卡死的下载因此不会
/// 让"立即更新"无限等待。下载 future 与时限由调用方注入，便于测试。
async fn stage_update_bytes<F>(
    slot: &tokio::sync::Mutex<StagedUpdate>,
    version: &str,
    deadline: std::time::Duration,
    download: F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let mut guard = slot.lock().await;
    if guard.version.as_deref() == Some(version) && guard.bytes.is_some() {
        return Ok(());
    }
    let bytes = download_update_bytes(deadline, download).await?;
    guard.version = Some(version.to_string());
    guard.bytes = Some(bytes);
    Ok(())
}

/// 应用自更新会结束当前进程。Codex 安装或皮肤操作若正处于目录交换中途，被
/// 打断后只能靠安装日志在下次启动时提示恢复，所以更新前先取得同一把运行时
/// 操作锁，并一直持有到进程退出。
async fn acquire_runtime_lock_for_update() -> Result<chimera_platform::lock::LockGuard, String> {
    let acquired = tauri::async_runtime::spawn_blocking(|| {
        super::codex_runtime::acquire_operation_lock("app_self_update")
    })
    .await;
    match acquired {
        Ok(Ok(guard)) => Ok(guard),
        Ok(Err(reason)) => {
            log::warn!("应用更新未取得 Codex 运行时操作锁: {reason}");
            Err(UPDATE_BLOCKED_BY_RUNTIME_MESSAGE.to_string())
        }
        Err(error) => {
            log::warn!("等待 Codex 运行时操作锁的任务中断: {error}");
            Err(UPDATE_BLOCKED_BY_RUNTIME_MESSAGE.to_string())
        }
    }
}

/// 后台下载更新包并暂存，让用户点"立即更新"时可以直接安装、不必等下载。
///
/// 返回已暂存的版本号；无更新或未配置更新源时返回 `None`。整个下载过程持锁：
/// 这样如果用户在暂存途中点了安装，`install_update_and_restart` 会等到这里
/// 完成、直接复用这份字节，而不是并行再下一份。下载有连接、空闲和总时长上限，
/// 超时会释放锁并返回中文错误。
#[tauri::command]
pub async fn stage_update_download(
    app: AppHandle,
    staged: tauri::State<'_, StagedUpdateState>,
    attempt: Option<String>,
    expected_version: Option<String>,
) -> Result<Option<String>, String> {
    // An older renderer must not pre-download an unusable installer either.
    if super::misc::is_portable_mode().await?
        || !crate::product_policy::app_update_channel_configured()
    {
        return Ok(None);
    }

    let updater = bounded_updater(&app)?;

    let Some(mut update) = updater
        .check()
        .await
        .map_err(|e| describe_updater_error("检查更新", &e))?
    else {
        // 已是最新：清掉可能残留的旧暂存，否则它会一直占着内存。
        *staged.0.lock().await = StagedUpdate::default();
        return Ok(None);
    };
    if expected_version
        .as_deref()
        .is_some_and(|expected| expected != update.version)
    {
        return Err("app-update-version-changed".to_string());
    }
    update.timeout = Some(UPDATE_DOWNLOAD_TIMEOUT);

    // future 是惰性的：版本已暂存时 stage_update_bytes 直接返回，不会开始下载。
    let download = async {
        log::info!("后台暂存应用更新: {}", update.version);
        let bytes = download_native_update(
            &app,
            &update,
            transfer_reporter(&app, &attempt, &update.version),
        )
        .await?;
        log::info!("✓ 更新包已暂存: {} ({} 字节)", update.version, bytes.len());
        Ok::<Vec<u8>, String>(bytes)
    };
    stage_update_bytes(
        &staged.0,
        &update.version,
        UPDATE_DOWNLOAD_TIMEOUT,
        download,
    )
    .await?;
    Ok(Some(update.version.clone()))
}

/// 下载并安装应用更新，然后由后端直接重启应用。
///
/// macOS 更新会原地替换 `.app` bundle。如果先返回前端、再让旧 WebView 调
/// `process.relaunch()`，旧进程可能已经处在 bundle 被替换后的不稳定窗口期。
/// 这里把退出清理、安装和重启串在同一个后端流程中，避免依赖旧前端继续执行。
#[tauri::command]
pub async fn install_update_and_restart(
    app: AppHandle,
    staged: tauri::State<'_, StagedUpdateState>,
    attempt: Option<String>,
    expected_version: Option<String>,
) -> Result<bool, String> {
    // 便携版（绿色版）没有 updater 安装器，直接安装会把正在运行的可执行
    // 文件替换掉。这里在后端兜底拒绝，前端再负责把用户引导到发布页。
    if super::misc::is_portable_mode().await? {
        return Err("便携版无法自动更新，请到 GitHub 发布页下载新版".to_string());
    }
    if !crate::product_policy::app_update_channel_configured() {
        return Err("Chimera++ update source is not configured".to_string());
    }

    let updater = bounded_updater(&app)?;

    let Some(mut update) = updater
        .check()
        .await
        .map_err(|e| describe_updater_error("检查更新", &e))?
    else {
        return Ok(false);
    };
    if expected_version
        .as_deref()
        .is_some_and(|expected| expected != update.version)
    {
        return Err("app-update-version-changed".to_string());
    }
    update.timeout = Some(UPDATE_DOWNLOAD_TIMEOUT);

    // 复用后台暂存的字节（如果版本对得上）。持锁等待意味着：若暂存正在进行，
    // 这里会等它下完再直接用，而不是并行下载第二份；暂存下载有时限，不会无限等待。
    let mut guard = staged.0.lock().await;
    let staged_bytes = take_staged_bytes(&mut guard, &update.version);

    let bytes = match staged_bytes.filter(|bytes| update.verify(bytes).is_ok()) {
        Some(bytes) => {
            log::info!(
                "复用已暂存的更新包: {} ({} 字节)，跳过下载",
                update.version,
                bytes.len()
            );
            bytes
        }
        None => {
            log::info!("开始下载应用更新: {}", update.version);
            let on_chunk = transfer_reporter(&app, &attempt, &update.version);
            let download = download_native_update(&app, &update, on_chunk);
            download_update_bytes(UPDATE_DOWNLOAD_TIMEOUT, download).await?
        }
    };

    drop(guard);
    let size = bytes.len() as u64;
    emit_transfer(
        &app,
        &attempt,
        &update.version,
        size,
        Some(size),
        "preparing",
        None,
    );

    // 安装会结束当前进程：先取得 Codex 运行时操作锁并持有到进程退出，避免打断
    // 正在交换目录的 Codex 安装或皮肤操作。锁在安装包就绪后才取，下载期间不会
    // 挡住“打开 Codex”等操作。取锁失败时尚未做任何退出清理；已验证的安装包放回
    // 暂存槽，操作结束后重试无需重新下载。
    let _runtime_guard = match acquire_runtime_lock_for_update().await {
        Ok(guard) => guard,
        Err(message) => {
            let mut slot = staged.0.lock().await;
            slot.version = Some(update.version.clone());
            slot.bytes = Some(bytes);
            return Err(message);
        }
    };

    log::info!("开始安装应用更新: {}", update.version);
    // The installer (or the re-exec below) relaunches the app: show the window
    // then even with silent startup on, since the user started this update.
    crate::lightweight::request_window_on_next_start(&app);

    #[cfg(target_os = "windows")]
    {
        // Windows updater 会在 install() 内启动安装器并直接退出当前进程
        // （插件内部 std::process::exit(0)，绕过 TrayIcon::drop、不发
        // NIM_DELETE，会残留死图标——与托盘"退出"路径相同的问题）。
        // 因此清理只能放在 install 前执行，且必须显式移除托盘图标。
        crate::save_window_state_before_exit(&app);
        crate::cleanup_before_exit(&app).await;
        // Keep the single-instance resource alive through all fallible steps,
        // including installer extraction and shell dispatch (see bounded_updater).
        crate::remove_tray_icon_before_exit(&app);
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        // With REBOOT=ReallySuppress a file in use is replaced only at the
        // next Windows restart while the installer relaunches the old app;
        // the marker lets that next start say so instead of looking like a
        // failed update.
        write_pending_update(&update.version);
        update.install(bytes).map_err(|e| {
            clear_pending_update();
            crate::codex_accounts::login::resume_after_failed_shutdown();
            // The installer never took over, so no relaunch follows.
            crate::lightweight::take_window_on_next_start(&app);
            // 安装器没有接手，进程会继续运行：把退出前摘掉的托盘图标放回来。
            if let Some(tray) = app.tray_by_id(crate::tray::TRAY_ID) {
                if let Err(error) = tray.set_visible(true) {
                    log::warn!("更新安装失败后恢复托盘图标失败: {error}");
                }
            }
            format!(
                "Windows 更新安装失败: {e}。已执行退出前清理，代理或 Live 接管可能已暂停；请重启应用或重新开启代理后再试。"
            )
        })?;
        Ok(true)
    }

    #[cfg(not(target_os = "windows"))]
    {
        // macOS/Linux install() 会返回；先安装，避免安装失败时误停代理/撤回接管。
        update.install(bytes).map_err(|e| {
            // Not installed, so no relaunch follows.
            crate::lightweight::take_window_on_next_start(&app);
            format!("安装更新失败: {e}")
        })?;

        crate::save_window_state_before_exit(&app);
        crate::cleanup_before_exit(&app).await;

        log::info!("应用更新安装完成，正在重启应用");
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        crate::restart_process(&app);
    }
}

const PENDING_UPDATE_FILE: &str = "pending-update.json";
/// An older marker is stale (the user installed something else meanwhile).
const PENDING_UPDATE_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;

fn pending_update_path() -> std::path::PathBuf {
    crate::config::get_app_config_dir().join(PENDING_UPDATE_FILE)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn write_pending_update(version: &str) {
    let marker = serde_json::json!({
        "version": version,
        "at": chrono::Utc::now().timestamp(),
    });
    if let Err(error) =
        crate::config::atomic_write(&pending_update_path(), marker.to_string().as_bytes())
    {
        log::warn!("记录待完成的更新失败: {error}");
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn clear_pending_update() {
    let _ = std::fs::remove_file(pending_update_path());
}

/// `a.b.c` as numbers; a pre-release suffix is ignored.
fn version_triple(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// The version an earlier in-app update installed but that is not running:
/// the installer could not replace a file in use and Windows finishes the
/// replacement at the next restart. Read once; the marker is removed.
pub(crate) fn unfinished_update(marker: &str, current: &str, now_secs: i64) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(marker).ok()?;
    let version = value.get("version")?.as_str()?;
    let at = value.get("at")?.as_i64()?;
    if !(0..PENDING_UPDATE_MAX_AGE_SECS).contains(&(now_secs - at)) {
        return None;
    }
    (version_triple(current)? < version_triple(version)?).then(|| version.to_string())
}

#[tauri::command]
pub async fn take_unfinished_update(app: AppHandle) -> Result<Option<String>, String> {
    let path = pending_update_path();
    let Ok(marker) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let _ = std::fs::remove_file(&path);
    Ok(unfinished_update(
        &marker,
        &app.package_info().version.to_string(),
        chrono::Utc::now().timestamp(),
    ))
}

/// 检查是否有可用的应用更新，返回可用的新版本号（无更新时返回 None）。
///
/// 数据库版本过新的恢复界面用它判断：升级应用能否解决问题。若返回 None，说明
/// 已是最新版本，但数据库仍不兼容（通常由第三方客户端或更高版本创建），应提示用户
/// 升级无法解决，而不是让其反复尝试。
#[tauri::command]
pub async fn check_app_update_available(app: AppHandle) -> Result<Option<String>, String> {
    if !crate::product_policy::app_update_channel_configured() {
        return Ok(None);
    }

    let updater = bounded_updater(&app)?;
    let update = updater
        .check()
        .await
        .map_err(|e| describe_updater_error("检查更新", &e))?;
    Ok(update.map(|u| u.version))
}

#[cfg(test)]
mod update_tests {
    use super::{download_update_bytes, stage_update_bytes, unfinished_update, StagedUpdate};
    use std::time::Duration;

    #[test]
    fn an_update_still_on_the_old_version_is_reported_once_fresh() {
        let marker = r#"{"version":"2.8.8","at":1000}"#;
        assert_eq!(
            unfinished_update(marker, "2.8.7", 2000).as_deref(),
            Some("2.8.8")
        );
        // Installed: nothing to say.
        assert_eq!(unfinished_update(marker, "2.8.8", 2000), None);
        assert_eq!(unfinished_update(marker, "2.9.0", 2000), None);
        // Stale or damaged markers are ignored.
        assert_eq!(
            unfinished_update(marker, "2.8.7", 1000 + 8 * 24 * 3600),
            None
        );
        assert_eq!(unfinished_update("{", "2.8.7", 2000), None);
        assert_eq!(
            unfinished_update(r#"{"version":"x","at":1000}"#, "2.8.7", 2000),
            None
        );
    }

    #[tokio::test]
    async fn a_stalled_staging_download_times_out_and_releases_the_slot() {
        let slot = tokio::sync::Mutex::new(StagedUpdate::default());
        let error = stage_update_bytes(
            &slot,
            "2.8.5",
            Duration::from_millis(50),
            std::future::pending::<Result<Vec<u8>, String>>(),
        )
        .await
        .expect_err("a download that never completes must time out");
        assert_eq!(error, super::UPDATE_DOWNLOAD_TIMEOUT_MESSAGE);
        let guard = slot
            .try_lock()
            .expect("the staging lock is released after the timeout");
        assert!(guard.version.is_none() && guard.bytes.is_none());
    }

    #[tokio::test]
    async fn staging_stores_new_bytes_and_skips_an_already_staged_version() {
        let slot = tokio::sync::Mutex::new(StagedUpdate::default());
        stage_update_bytes(
            &slot,
            "2.8.5",
            Duration::from_secs(5),
            std::future::ready(Ok::<Vec<u8>, String>(vec![1, 2, 3])),
        )
        .await
        .expect("the download completes");
        // A second call for the same version must not use its download at all.
        stage_update_bytes(
            &slot,
            "2.8.5",
            Duration::from_secs(5),
            std::future::ready(Err::<Vec<u8>, String>(
                "the download must not run".to_string(),
            )),
        )
        .await
        .expect("an already staged version is reused");
        let guard = slot.try_lock().expect("the staging lock is released");
        assert_eq!(guard.version.as_deref(), Some("2.8.5"));
        assert_eq!(guard.bytes.as_deref(), Some(&[1_u8, 2, 3][..]));
    }

    #[tokio::test]
    async fn download_failures_and_timeouts_surface_as_chinese_errors() {
        let error = download_update_bytes(
            Duration::from_millis(50),
            std::future::pending::<Result<Vec<u8>, String>>(),
        )
        .await
        .expect_err("a stalled download times out");
        assert_eq!(error, "更新下载超时，请检查网络后重试");
        let slot = tokio::sync::Mutex::new(StagedUpdate::default());
        let error = stage_update_bytes(
            &slot,
            "2.8.5",
            Duration::from_secs(5),
            std::future::ready(Err::<Vec<u8>, String>("下载更新失败: 404".to_string())),
        )
        .await
        .expect_err("a failed download is reported");
        assert_eq!(error, "下载更新失败: 404");
        assert!(slot.try_lock().is_ok_and(|guard| guard.bytes.is_none()));
    }

    #[test]
    fn self_update_takes_the_codex_runtime_lock_before_any_exit_step() {
        let body = include_str!("settings.rs")
            .split("pub async fn install_update_and_restart(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("install_update_and_restart body");
        let position = |step: &str| {
            body.find(step)
                .unwrap_or_else(|| panic!("missing step {step:?}"))
        };
        let lock = position("let _runtime_guard = match acquire_runtime_lock_for_update().await {");
        // The lock is taken once the bytes are ready, so a slow download never
        // blocks Codex runtime operations, and before every exit step.
        assert!(position("take_staged_bytes(") < lock);
        assert!(position("download_native_update(") < lock);
        for step in [
            "save_window_state_before_exit(",
            "cleanup_before_exit(",
            "remove_tray_icon_before_exit(",
            ".install(bytes)",
            "restart_process(",
        ] {
            assert!(
                lock < position(step),
                "{step:?} must come after the runtime lock"
            );
        }
        // A busy lock returns before any cleanup and keeps the verified bytes.
        let refusal = &body[lock..position("log::info!(\"开始安装应用更新")];
        assert!(refusal.contains("slot.bytes = Some(bytes);"));
        assert!(refusal.contains("return Err(message);"));
        assert!(body.contains("UPDATE_DOWNLOAD_TIMEOUT"));
        assert!(body.contains("bounded_updater(&app)?"));
    }

    #[test]
    fn windows_update_does_not_release_single_instance_before_fallible_shell_dispatch() {
        // Both routes must stay disabled: the explicit unlock and the
        // updater plugin's default before-exit resource-table cleanup.
        let source = include_str!("settings.rs");
        let builder = source
            .split("fn bounded_updater(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("bounded_updater body");
        assert!(builder.contains(".on_before_exit(|| {})"));
        let install = source
            .split("pub async fn install_update_and_restart(")
            .nth(1)
            .and_then(|rest| rest.split("#[cfg(not(target_os = \"windows\"))]").next())
            .expect("Windows installation path");
        assert!(install.contains("bounded_updater(&app)?"));
        assert!(!install.contains("destroy_single_instance_lock("));
        assert!(!install.contains(".cleanup_before_exit("));
        let recovery = install
            .split("update.install(bytes).map_err(")
            .nth(1)
            .expect("installer error recovery");
        for required in [
            "clear_pending_update()",
            "resume_after_failed_shutdown()",
            "take_window_on_next_start(&app)",
            "tray.set_visible(true)",
        ] {
            assert!(recovery.contains(required), "missing recovery: {required}");
        }
    }

    #[test]
    fn windows_updates_never_restart_the_machine() {
        assert_eq!(super::WINDOWS_UPDATE_INSTALLER_ARG, "REBOOT=ReallySuppress");
        let updater = include_str!("settings.rs")
            .split("fn bounded_updater(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("bounded_updater body");
        assert!(updater.contains("#[cfg(target_os = \"windows\")]"));
        assert!(updater.contains(".installer_arg(WINDOWS_UPDATE_INSTALLER_ARG)"));
        // Updaters from older releases do not pass the argument, so the MSI
        // itself must carry the property as well.
        let wix = include_str!("../../wix/per-user-main.wxs");
        assert!(wix.contains(r#"<Property Id="REBOOT" Value="ReallySuppress" />"#));
    }

    #[test]
    fn busy_runtime_lock_message_is_plain_chinese() {
        assert_eq!(
            super::UPDATE_BLOCKED_BY_RUNTIME_MESSAGE,
            "Codex 安装或皮肤操作正在进行，完成后再更新 Chimera++"
        );
    }
}

/// 获取已保存的 app_config_dir 覆盖配置 (从 Store)。它在下次启动后生效，
/// 读取它不会改变本次运行正在使用的目录。
#[tauri::command]
pub async fn get_app_config_dir_override(app: AppHandle) -> Result<Option<String>, String> {
    Ok(crate::app_store::saved_app_config_dir_override(&app)
        .map(|p| p.to_string_lossy().to_string()))
}

/// 设置 app_config_dir 覆盖配置 (到 Store)
#[tauri::command]
pub async fn set_app_config_dir_override(
    app: AppHandle,
    path: Option<String>,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _operation = if cfg!(windows) {
            Some(super::codex_runtime::acquire_operation_lock(
                "app_data_directory",
            )?)
        } else {
            None
        };
        let raw = path.as_deref().map(str::trim).filter(|raw| !raw.is_empty());
        let candidate = raw.map(crate::app_store::resolve_path).unwrap_or_else(|| {
            crate::config::get_home_dir().join(crate::product_policy::PRODUCT_DATA_DIR)
        });
        let codex_home = crate::codex_config::get_codex_config_dir();
        let codex_canonical = codex_home.canonicalize().unwrap_or(codex_home);
        let candidate = candidate.canonicalize().unwrap_or(candidate);
        if cfg!(windows) {
            let settings = crate::settings::get_settings();
            let managed = super::codex_runtime::portable_root_for_selection(
                settings.codex_portable_root.as_deref(),
            )?;
            let unchanged_default = raw.is_none()
                && settings.codex_portable_root.is_none()
                && crate::app_store::saved_app_config_dir_override(&app).is_none();
            if !unchanged_default {
                super::codex_runtime::ensure_separate_codex_paths(&managed, &candidate)?;
            }
        }
        if candidate.starts_with(&codex_canonical) {
            return Err("应用数据目录不能放在 Codex 数据目录里。".to_string());
        }
        crate::app_store::set_app_config_dir_to_store(&app, raw).map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|_| "保存应用数据目录时任务中断".to_string())?
}

/// 设置开机自启
#[tauri::command]
pub async fn set_auto_launch(enabled: bool) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || crate::auto_launch::set_preference(enabled))
        .await
        .map_err(|e| format!("自启动任务失败: {e}"))?
        .map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{merge_settings_for_save, take_staged_bytes, StagedUpdate};
    use crate::settings::{
        AppSettings, CodexOfficialHistoryUnifyMigration, CodexProviderTemplateMigration,
        CodexThirdPartyHistoryProviderBucketMigration, LocalMigrations, S3SyncSettings,
        VisibleAppsCodexOnlyMigration, WebDavSyncSettings,
    };

    #[tokio::test]
    #[serial_test::serial]
    async fn directory_patch_refuses_active_or_pending_takeover_without_changing_location() {
        use super::{apply_tool_directory_patch, ConfigDirectoryPatch};
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().unwrap();
        let db = std::sync::Arc::new(crate::database::Database::memory().unwrap());
        let state = crate::store::AppState::new(db.clone());
        let before = crate::settings::get_settings();
        for app in ["claude", "gemini", "grokbuild"] {
            let next = || ConfigDirectoryPatch::new(app, Some("/test/new".to_string())).unwrap();
            db.set_proxy_flags_sync(app, true, false).unwrap();
            assert!(apply_tool_directory_patch(&state, app, next())
                .await
                .is_err());
            db.set_proxy_flags_sync(app, false, false).unwrap();
            db.save_live_backup(app, "{}").await.unwrap();
            assert!(apply_tool_directory_patch(&state, app, next())
                .await
                .is_err());
            db.delete_live_backup(app).await.unwrap();
        }
        let after = crate::settings::get_settings();
        assert_eq!(before.claude_config_dir, after.claude_config_dir);
        assert_eq!(before.gemini_config_dir, after.gemini_config_dir);
        assert_eq!(before.grok_config_dir, after.grok_config_dir);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn directory_patch_does_not_backfill_a_new_homes_settings_into_the_old_line() {
        use super::{apply_tool_directory_patch, ConfigDirectoryPatch};
        use crate::{
            app_config::AppType,
            provider::Provider,
            services::{live_backup, ProviderService},
        };
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().unwrap();
        let db = std::sync::Arc::new(crate::database::Database::memory().unwrap());
        let state = crate::store::AppState::new(db.clone());
        let app = AppType::Claude;
        for id in ["old", "new"] {
            let p = Provider::with_id(
                id.into(),
                id.into(),
                serde_json::json!({"env":{"ANTHROPIC_BASE_URL":format!("https://{id}.invalid"),"ANTHROPIC_API_KEY":"sample"}}),
                None,
            );
            db.save_provider("claude", &p).unwrap();
        }
        ProviderService::switch(&state, app.clone(), "old").unwrap();
        let original = db
            .get_provider_by_id("old", "claude")
            .unwrap()
            .unwrap()
            .settings_config;
        let original_path = crate::config::get_claude_settings_path();
        let old_bytes = std::fs::read(&original_path).unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let foreign = r#"{"env":{"ANTHROPIC_BASE_URL":"https://separate.invalid","ANTHROPIC_API_KEY":"separate"}}"#;
        let file = new_dir.path().join("settings.json");
        std::fs::write(&file, foreign).unwrap();
        let next =
            ConfigDirectoryPatch::new("claude", Some(new_dir.path().to_string_lossy().to_string()))
                .unwrap();
        apply_tool_directory_patch(&state, "claude", next)
            .await
            .unwrap();
        crate::settings::reload_settings().unwrap();
        assert_eq!(crate::config::get_claude_settings_path(), file);
        let detached = ProviderService::current(&state, app.clone()).unwrap();
        let prior = live_backup::list_backups(&app).unwrap().len();
        ProviderService::switch(&state, app.clone(), "new").unwrap();
        assert_eq!(
            db.get_provider_by_id("old", "claude")
                .unwrap()
                .unwrap()
                .settings_config,
            original
        );
        assert!(detached.is_empty());
        assert_eq!(std::fs::read(original_path).unwrap(), old_bytes);
        assert_eq!(
            ProviderService::current(&state, app.clone()).unwrap(),
            "new"
        );
        assert!(live_backup::list_backups(&app).unwrap().len() > prior);
        assert!(std::fs::read_to_string(file)
            .unwrap()
            .contains("new.invalid"));
    }

    #[test]
    fn stale_full_save_cannot_reset_managed_portable_directory() {
        let existing = AppSettings {
            codex_portable_root: Some("D:/Apps/Codex".into()),
            ..Default::default()
        };
        let merged = merge_settings_for_save(AppSettings::default(), &existing);
        assert_eq!(merged.codex_portable_root, existing.codex_portable_root);
    }

    // In-memory isolation: no HOME changes, settings store, or filesystem writes.
    #[test]
    fn directory_patches_preserve_concurrent_preferences_routing_and_other_directories() {
        for (app, key) in [
            ("claude", "claudeConfigDir"),
            ("codex", "codexConfigDir"),
            ("gemini", "geminiConfigDir"),
            ("grokbuild", "grokConfigDir"),
            ("opencode", "opencodeConfigDir"),
        ] {
            let patch = super::ConfigDirectoryPatch::new(app, Some("/config/new".into())).unwrap();
            let mut current = AppSettings {
                claude_config_dir: Some("/config/claude".into()),
                codex_config_dir: Some("/config/codex".into()),
                gemini_config_dir: Some("/config/gemini".into()),
                grok_config_dir: Some("/config/grok".into()),
                opencode_config_dir: Some("/config/opencode".into()),
                ..Default::default()
            };
            // Changes committed after the directory request was prepared must survive.
            let prefs: super::PreferencesPatch = serde_json::from_value(serde_json::json!({
                "showProviderBalance": true, "language": "ja", "lightweightOnClose": true
            }))
            .unwrap();
            prefs.apply(&mut current);
            current.current_provider_codex = Some("new-route".into());
            let mut expected = serde_json::to_value(&current).unwrap();
            expected[key] = serde_json::json!("/config/new");
            patch.apply(&mut current);
            assert_eq!(serde_json::to_value(&current).unwrap(), expected, "{app}");
            for reset in [None, Some(String::new()), Some("  ".into())] {
                let mut expected = current.clone();
                *(super::ConfigDirectoryPatch::new(app, None).unwrap().field)(&mut expected) = None;
                super::ConfigDirectoryPatch::new(app, reset)
                    .unwrap()
                    .apply(&mut current);
                assert_eq!(
                    serde_json::to_value(&current).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
            }
            assert!(
                serde_json::from_value::<super::PreferencesPatch>(serde_json::json!({
                    key: "/config/not-a-preference"
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn the_silent_startup_switch_sets_both_flags_it_needs() {
        // A legacy "silent startup without the tray flag" setting, which the
        // backend ignores; the switch sends both flags to turn it on.
        let mut current = AppSettings {
            launch_on_startup: true,
            silent_startup: true,
            show_in_tray: false,
            ..Default::default()
        };
        assert!(!current.starts_hidden());
        let before = serde_json::to_value(&current).unwrap();
        let patch: super::PreferencesPatch = serde_json::from_value(
            serde_json::json!({ "silentStartup": true, "showInTray": true }),
        )
        .unwrap();
        patch.apply(&mut current);
        assert!(current.starts_hidden());
        let mut expected = before;
        expected["showInTray"] = serde_json::json!(true);
        assert_eq!(serde_json::to_value(&current).unwrap(), expected);
    }

    #[test]
    fn directory_patch_validates_paths_without_accessing_the_filesystem() {
        for path in [
            "/config/tool",
            "C:\\config\\tool",
            "D:/config/tool",
            "\\\\server\\share",
            "\\\\wsl.localhost\\Ubuntu\\home\\user\\.codex",
        ] {
            let patch =
                super::ConfigDirectoryPatch::new("codex", Some(format!("  {path}  "))).unwrap();
            assert_eq!(patch.path.as_deref(), Some(path));
        }
        for path in [
            "relative",
            "../tool",
            "C:tool",
            "\\tool",
            "\\\\server",
            "\\\\server\\",
            "\\\\\\share",
            "\\\\?\\C:\\tool",
            "/bad\0path",
        ] {
            assert!(
                super::ConfigDirectoryPatch::new("codex", Some(path.into())).is_err(),
                "{path:?}"
            );
        }
        for app in ["", "unknown", "Codex", "claude-desktop", "app"] {
            assert!(super::ConfigDirectoryPatch::new(app, Some("/config/tool".into())).is_err());
            assert!(super::ConfigDirectoryPatch::new(app, None).is_err());
        }
    }

    /// A full save built from an older snapshot (directory D1, or none) must not
    /// undo the directory D2 committed through the directory patch; that patch
    /// remains the way to change it.
    #[test]
    fn full_save_keeps_directories_owned_by_directory_patches() {
        for app in ["claude", "codex", "gemini", "grokbuild", "opencode"] {
            let field = super::ConfigDirectoryPatch::new(app, None).unwrap().field;
            let mut existing = AppSettings::default();
            *field(&mut existing) = Some("/config/d2".into());

            for stale in [Some("/config/d1".to_string()), None] {
                let mut incoming = AppSettings {
                    show_provider_balance: !existing.show_provider_balance,
                    ..Default::default()
                };
                *field(&mut incoming) = stale;

                let mut merged = merge_settings_for_save(incoming, &existing);
                assert_eq!(field(&mut merged).as_deref(), Some("/config/d2"), "{app}");
                // The rest of the payload still applies.
                assert_eq!(
                    merged.show_provider_balance, !existing.show_provider_balance,
                    "{app}"
                );

                super::ConfigDirectoryPatch::new(app, Some("/config/d3".into()))
                    .unwrap()
                    .apply(&mut merged);
                assert_eq!(field(&mut merged).as_deref(), Some("/config/d3"), "{app}");
            }
        }
    }

    #[test]
    fn preference_patches_preserve_other_fields_and_reject_authoritative_keys() {
        let mut current = AppSettings {
            current_provider_codex: Some("active".into()),
            ..Default::default()
        };
        let first: super::PreferencesPatch = serde_json::from_value(serde_json::json!({
            "checkCodexUpdatesOnStart": false
        }))
        .unwrap();
        let second: super::PreferencesPatch = serde_json::from_value(serde_json::json!({
            "showProviderBalance": true
        }))
        .unwrap();
        first.apply(&mut current);
        second.apply(&mut current);
        assert!(!current.check_codex_updates_on_start);
        assert!(current.show_provider_balance);
        assert_eq!(current.current_provider_codex.as_deref(), Some("active"));
        assert!(
            serde_json::from_value::<super::PreferencesPatch>(serde_json::json!({
                "currentProviderCodex": "stale"
            }))
            .is_err()
        );
    }

    #[test]
    fn codex_direct_fallback_is_opt_in_and_survives_an_unrelated_save() {
        let mut current = AppSettings::default();
        let stale = current.clone();
        assert!(!current.codex_allow_direct_fallback);
        let opt_in: super::PreferencesPatch =
            serde_json::from_value(serde_json::json!({ "codexAllowDirectFallback": true }))
                .unwrap();
        opt_in.apply(&mut current);
        assert!(merge_settings_for_save(stale, &current).codex_allow_direct_fallback);
        let opt_out: super::PreferencesPatch =
            serde_json::from_value(serde_json::json!({ "codexAllowDirectFallback": false }))
                .unwrap();
        opt_out.apply(&mut current);
        assert!(!current.codex_allow_direct_fallback);
    }

    #[test]
    fn language_patch_accepts_only_bundled_locales_and_preserves_other_preferences() {
        let mut current = AppSettings {
            current_provider_codex: Some("active".into()),
            check_codex_updates_on_start: false,
            ..Default::default()
        };
        for language in ["zh", "zh-TW", "en", "ja"] {
            let patch: super::PreferencesPatch =
                serde_json::from_value(serde_json::json!({ "language": language })).unwrap();
            patch.apply(&mut current);
            assert_eq!(current.language.as_deref(), Some(language));
            assert_eq!(current.current_provider_codex.as_deref(), Some("active"));
            assert!(!current.check_codex_updates_on_start);
        }
        for language in ["", "fr", "../en", "EN"] {
            assert!(serde_json::from_value::<super::PreferencesPatch>(
                serde_json::json!({ "language": language })
            )
            .is_err());
        }
        super::PreferencesPatch::default().apply(&mut current);
        assert_eq!(current.language.as_deref(), Some("ja"));
    }

    fn staged(version: &str, bytes: &[u8]) -> StagedUpdate {
        StagedUpdate {
            version: Some(version.to_string()),
            bytes: Some(bytes.to_vec()),
        }
    }

    #[test]
    fn staged_bytes_are_reused_when_the_version_matches() {
        let mut slot = staged("2.3.0", b"msi");
        assert_eq!(take_staged_bytes(&mut slot, "2.3.0"), Some(b"msi".to_vec()));
    }

    /// The rule worth protecting: a stale package must never be installed. If
    /// the release moved on between staging and install, those bytes are the
    /// wrong build and reusing them would silently install the older version.
    #[test]
    fn stale_staged_bytes_are_discarded_rather_than_installed() {
        let mut slot = staged("2.3.0", b"old");
        assert_eq!(take_staged_bytes(&mut slot, "2.4.0"), None);
        // And the slot is cleared, so the bytes cannot be picked up later.
        assert!(slot.bytes.is_none());
        assert!(slot.version.is_none());
    }

    #[test]
    fn an_empty_slot_reports_no_bytes() {
        let mut slot = StagedUpdate::default();
        assert_eq!(take_staged_bytes(&mut slot, "2.3.0"), None);
    }

    /// Taking twice must not hand out the same bytes again — the second caller
    /// has to download, or it would install from a slot already consumed.
    #[test]
    fn bytes_are_handed_out_only_once() {
        let mut slot = staged("2.3.0", b"msi");
        assert!(take_staged_bytes(&mut slot, "2.3.0").is_some());
        assert_eq!(take_staged_bytes(&mut slot, "2.3.0"), None);
    }

    /// A consumed slot keeps its version, so a later mismatched request still
    /// takes the discard path rather than looking like a fresh empty slot.
    #[test]
    fn a_consumed_slot_still_discards_on_version_mismatch() {
        let mut slot = staged("2.3.0", b"msi");
        take_staged_bytes(&mut slot, "2.3.0");
        assert_eq!(slot.version.as_deref(), Some("2.3.0"));
        assert_eq!(take_staged_bytes(&mut slot, "2.4.0"), None);
        assert!(slot.version.is_none());
    }

    #[test]
    fn save_settings_should_preserve_existing_webdav_when_payload_omits_it() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "secret".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.webdav_sync.is_some());
        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.base_url.as_str()),
            Some("https://dav.example.com")
        );
    }

    #[test]
    fn save_settings_should_keep_incoming_webdav_when_present() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.old.example.com".to_string(),
                username: "old".to_string(),
                password: "old-pass".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.new.example.com".to_string(),
                username: "new".to_string(),
                password: "new-pass".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.base_url.as_str()),
            Some("https://dav.new.example.com")
        );
    }

    /// Regression test: frontend always receives empty password from
    /// get_settings_for_frontend(). If a component accidentally spreads
    /// the full settings object into save_settings, the empty password
    /// must NOT overwrite the existing one.
    #[test]
    fn save_settings_should_preserve_password_when_incoming_has_empty_password() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "secret".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        // Simulate frontend sending settings with cleared password
        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.password.as_str()),
            Some("secret"),
            "empty password from frontend must not overwrite existing password"
        );
    }

    /// When both incoming and existing have no password, merge should
    /// work without panicking and keep the empty state.
    #[test]
    fn save_settings_should_handle_both_empty_passwords() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.password.as_str()),
            Some("")
        );
    }

    #[test]
    fn save_settings_should_preserve_existing_s3_when_payload_omits_it() {
        let existing = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "secret".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.s3_sync.is_some());
        assert_eq!(
            merged
                .s3_sync
                .as_ref()
                .map(|v| v.secret_access_key.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn save_settings_should_preserve_s3_secret_when_incoming_has_empty_secret() {
        let existing = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "secret".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged
                .s3_sync
                .as_ref()
                .map(|v| v.secret_access_key.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn save_settings_should_preserve_local_migrations_when_payload_omits_it() {
        let existing = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_third_party_history_provider_bucket_v1: Some(
                    CodexThirdPartyHistoryProviderBucketMigration {
                        completed_at: "2026-05-20T00:00:00Z".to_string(),
                        target_provider_id: "custom".to_string(),
                        source_provider_ids: vec!["rightcode".to_string()],
                        migrated_jsonl_files: 2,
                        migrated_state_rows: 3,
                        scanned_history_files: true,
                        deferred_files_checked: true,
                    },
                ),
                codex_provider_template_v1: Some(CodexProviderTemplateMigration {
                    completed_at: "2026-05-20T00:01:00Z".to_string(),
                    migrated_provider_ids: vec!["legacy".to_string()],
                }),
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 5,
                    migrated_state_rows: 7,
                    codex_config_dir: None,
                    deferred_files_checked: true,
                }),
                visible_apps_codex_only_v1: Some(VisibleAppsCodexOnlyMigration {
                    completed_at: "2026-10-01T00:00:00Z".to_string(),
                    wrote_visible_apps: true,
                }),
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        let migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| {
                migrations
                    .codex_third_party_history_provider_bucket_v1
                    .as_ref()
            })
            .expect("local migration marker should be preserved");
        assert_eq!(migration.target_provider_id, "custom");
        assert_eq!(migration.migrated_jsonl_files, 2);
        assert_eq!(migration.migrated_state_rows, 3);

        let template_migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_provider_template_v1.as_ref())
            .expect("template migration marker should be preserved");
        assert_eq!(
            template_migration.migrated_provider_ids,
            vec!["legacy".to_string()]
        );

        let unify_migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_official_history_unify_v1.as_ref())
            .expect("official unify migration marker should be preserved");
        assert_eq!(unify_migration.migrated_jsonl_files, 5);
        assert_eq!(unify_migration.migrated_state_rows, 7);

        // A frontend save must not replay the visibility migration.
        assert!(merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.visible_apps_codex_only_v1.as_ref())
            .is_some_and(|marker| marker.wrote_visible_apps));
    }

    /// incoming 带有 local_migrations（哪怕是空的）也不能覆盖后端维护的标记。
    #[test]
    fn save_settings_should_keep_backend_migration_markers_over_incoming() {
        let existing = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_third_party_history_provider_bucket_v1: None,
                codex_provider_template_v1: None,
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 1,
                    migrated_state_rows: 2,
                    codex_config_dir: None,
                    deferred_files_checked: true,
                }),
                visible_apps_codex_only_v1: None,
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            local_migrations: Some(LocalMigrations::default()),
            ..AppSettings::default()
        };
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_official_history_unify_v1.as_ref())
            .is_some());
    }

    /// 后端清掉 marker 后（如关闭统一会话开关）、前端缓存刷新前的全量保存
    /// 会携带旧 marker；merge 必须忽略它，否则被"复活"的标记会让重新开启
    /// 时误判已迁移而漏迁。
    #[test]
    fn save_settings_should_ignore_stale_incoming_migration_markers() {
        let existing = AppSettings::default();

        let incoming = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 1,
                    migrated_state_rows: 2,
                    codex_config_dir: None,
                    deferred_files_checked: true,
                }),
                ..LocalMigrations::default()
            }),
            ..AppSettings::default()
        };
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.local_migrations.is_none());
    }
}

/// 获取开机自启状态
#[tauri::command]
pub async fn get_auto_launch_status() -> Result<bool, String> {
    crate::auto_launch::is_auto_launch_enabled().map_err(|e| format!("获取开机自启状态失败: {e}"))
}

/// 获取整流器配置
#[tauri::command]
pub async fn get_rectifier_config(
    state: tauri::State<'_, crate::AppState>,
) -> Result<crate::proxy::types::RectifierConfig, String> {
    state.db.get_rectifier_config().map_err(|e| e.to_string())
}

/// 设置整流器配置
#[tauri::command]
pub async fn set_rectifier_config(
    state: tauri::State<'_, crate::AppState>,
    config: crate::proxy::types::RectifierConfig,
) -> Result<bool, String> {
    state
        .db
        .set_rectifier_config(&config)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// 获取优化器配置
#[tauri::command]
pub async fn get_optimizer_config(
    state: tauri::State<'_, crate::AppState>,
) -> Result<crate::proxy::types::OptimizerConfig, String> {
    state.db.get_optimizer_config().map_err(|e| e.to_string())
}

/// 设置优化器配置
#[tauri::command]
pub async fn set_optimizer_config(
    state: tauri::State<'_, crate::AppState>,
    config: crate::proxy::types::OptimizerConfig,
) -> Result<bool, String> {
    state
        .db
        .set_optimizer_config(&config)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// 获取日志配置
#[tauri::command]
pub async fn get_log_config(
    state: tauri::State<'_, crate::AppState>,
) -> Result<crate::proxy::types::LogConfig, String> {
    state.db.get_log_config().map_err(|e| e.to_string())
}

/// 设置日志配置
#[tauri::command]
pub async fn set_log_config(
    state: tauri::State<'_, crate::AppState>,
    config: crate::proxy::types::LogConfig,
) -> Result<bool, String> {
    state
        .db
        .set_log_config(&config)
        .map_err(|e| e.to_string())?;
    log::set_max_level(config.to_level_filter());
    log::info!(
        "日志配置已更新: enabled={}, level={}",
        config.enabled,
        config.level
    );
    Ok(true)
}
