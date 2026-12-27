//! 故障转移队列命令
//!
//! 管理代理模式下的故障转移队列（基于 providers 表的 in_failover_queue 字段）

use crate::database::FailoverQueueItem;
use crate::provider_dto::ProviderDto;
use crate::store::AppState;
use std::str::FromStr;
use tauri::Emitter;

/// 获取故障转移队列
#[tauri::command]
pub async fn get_failover_queue(
    state: tauri::State<'_, AppState>,
    app_type: String,
) -> Result<Vec<FailoverQueueItem>, String> {
    state
        .db
        .get_failover_queue(&app_type)
        .map_err(|e| e.to_string())
}

/// 获取可添加到故障转移队列的供应商（不在队列中的）
#[tauri::command]
pub async fn get_available_providers_for_failover(
    state: tauri::State<'_, AppState>,
    app_type: String,
) -> Result<Vec<ProviderDto>, String> {
    state
        .db
        .get_available_providers_for_failover(&app_type)
        .map(|providers| providers.into_iter().map(ProviderDto::from).collect())
        .map_err(|e| e.to_string())
}

/// 添加供应商到故障转移队列
#[tauri::command]
pub async fn add_to_failover_queue(
    state: tauri::State<'_, AppState>,
    app_type: String,
    provider_id: String,
) -> Result<(), String> {
    let _guard = state.proxy_service.lock_switch_for_app(&app_type).await;
    state
        .db
        .add_to_failover_queue(&app_type, &provider_id)
        .map_err(|e| e.to_string())
}

/// 从故障转移队列移除供应商
// Adapted from farion1231/cc-switch bd3d3880 (MIT)
#[tauri::command]
pub async fn remove_from_failover_queue(
    state: tauri::State<'_, AppState>,
    app_type: String,
    provider_id: String,
) -> Result<(), String> {
    state
        .proxy_service
        .remove_from_failover_queue(&app_type, &provider_id)
        .await
        .map_err(|e| e.to_string())
}

/// 获取指定应用的自动故障转移开关状态（从 proxy_config 表读取）
#[tauri::command]
pub async fn get_auto_failover_enabled(
    state: tauri::State<'_, AppState>,
    app_type: String,
) -> Result<bool, String> {
    state
        .db
        .get_proxy_config_for_app(&app_type)
        .await
        .map(|config| config.auto_failover_enabled)
        .map_err(|e| e.to_string())
}

/// 设置指定应用的自动故障转移开关状态（写入 proxy_config 表）
///
/// 注意：关闭故障转移时不会清除队列，队列内容会保留供下次开启时使用
#[tauri::command]
pub async fn set_auto_failover_enabled(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_type: String,
    enabled: bool,
) -> Result<(), String> {
    log::info!(
        "[Failover] Setting auto_failover_enabled: app_type='{app_type}', enabled={enabled}"
    );

    let (proxy_enabled, p1_provider_id) =
        set_auto_failover_enabled_state(&state, &app_type, enabled).await?;

    let flags = serde_json::json!({
        "appType": app_type,
        "proxyEnabled": proxy_enabled,
        "autoFailoverEnabled": enabled,
    });
    if let Err(error) = app.emit("proxy-flags-changed", flags) {
        log::error!("发射 proxy-flags-changed 事件失败: {error}");
    }

    if enabled {
        // 发射 provider-switched 事件（让前端刷新当前供应商）
        let event_data = serde_json::json!({
            "appType": app_type,
            "providerId": p1_provider_id,
            "source": "failoverEnabled"
        });
        let _ = app.emit("provider-switched", event_data);
    }

    // 刷新托盘菜单，确保状态同步
    crate::tray::refresh_tray_menu(&app);

    Ok(())
}

fn first_or_current(state: &AppState, app_type: &str) -> Result<String, String> {
    let queue = state
        .db
        .get_failover_queue(app_type)
        .map_err(|e| e.to_string())?;
    let first_id = match queue.first() {
        Some(first) => first.provider_id.clone(),
        None => {
            let app = crate::app_config::AppType::from_str(app_type)
                .map_err(|_| format!("无效的应用类型: {app_type}"))?;
            crate::settings::get_effective_current_provider(&state.db, &app)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    "故障转移队列为空，且未设置当前供应商，无法开启故障转移".to_string()
                })?
        }
    };
    Ok(first_id)
}

/// Tray Auto also starts the listener and takes over Live. Treat these as
/// preparation for the exact same final selection/queue/flag transaction.
pub(crate) async fn enable_auto_from_tray(
    state: &AppState,
    app: &crate::app_config::AppType,
) -> Result<String, String> {
    let _profile = state.profile_apply_lock.lock().await;
    let proxy = &state.proxy_service;
    let _life = proxy.lock_lifecycle().await;
    let _app = proxy.lock_switch_for_app(app.as_str()).await;
    let first = first_or_current(state, app.as_str())?;
    proxy
        .takeover_and_enable_failover_locked(app, &first)
        .await?;
    proxy.advance_route_revision(app.as_str());
    Ok(first)
}

pub(crate) async fn set_auto_failover_enabled_state(
    state: &AppState,
    app_type: &str,
    enabled: bool,
) -> Result<(bool, String), String> {
    let _lifecycle_guard = state.proxy_service.lock_lifecycle().await;
    let _switch_guard = state.proxy_service.lock_switch_for_app(app_type).await;
    set_auto_failover_locked(state, app_type, enabled).await
}

/// Caller owns lifecycle -> per-app. Never await the public queue-removal
/// operation here: it would try to take the same non-reentrant lock.
pub(crate) async fn set_auto_failover_locked(
    state: &AppState,
    app_type: &str,
    enabled: bool,
) -> Result<(bool, String), String> {
    let config = state
        .db
        .get_proxy_config_for_app(app_type)
        .await
        .map_err(|e| e.to_string())?;
    if enabled && !config.enabled {
        return Err("需要先启用该应用的代理接管，再开启故障转移".to_string());
    }
    let first_id = if enabled {
        let first_id = first_or_current(state, app_type)?;
        state
            .proxy_service
            .hot_switch_with_failover_locked(app_type, &first_id, true)
            .await?;
        first_id
    } else {
        state
            .db
            .set_auto_failover_flag(app_type, false)
            .map_err(|e| e.to_string())?;
        String::new()
    };
    if config.auto_failover_enabled != enabled {
        state.proxy_service.advance_route_revision(app_type);
    }
    Ok((config.enabled, first_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app_config::AppType, database::Database, provider::Provider};
    use serial_test::serial;
    use std::{sync::Arc, time::Duration};

    #[tokio::test]
    #[serial]
    async fn tray_auto_rolls_back_listener_and_live_and_retries_cleanly() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let app = AppType::Claude;
        let mut config = db.get_global_proxy_config().await.unwrap();
        config.listen_port = 0;
        config.proxy_enabled = false;
        db.update_global_proxy_config(config).await.unwrap();
        let line = Provider::with_id(
            "a".into(),
            "Claude".into(),
            serde_json::json!({"env":{"ANTHROPIC_API_KEY":"test-only","ANTHROPIC_BASE_URL":"https://example.invalid"}}),
            None,
        );
        crate::commands::add_and_activate_provider_with_automatic_routing_state(
            state.clone(),
            app.clone(),
            line,
            true,
        )
        .await
        .unwrap();
        let path = crate::config::get_claude_settings_path();
        let before = std::fs::read(&path).unwrap();
        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER flag_failed BEFORE UPDATE OF auto_failover_enabled ON proxy_config WHEN NEW.auto_failover_enabled = 1 BEGIN SELECT RAISE(ABORT,'test flag failed'); END;"
        ).unwrap();
        let failure =
            tokio::time::timeout(Duration::from_secs(5), enable_auto_from_tray(&state, &app))
                .await
                .unwrap()
                .unwrap_err();
        assert!(failure.contains("test flag failed"), "{failure}");
        assert_eq!(db.get_proxy_flags_sync("claude"), (false, false));
        assert!(db.get_failover_queue("claude").unwrap().is_empty());
        assert!(!state.proxy_service.is_running().await);
        let global = db.get_global_proxy_config().await.unwrap();
        assert!(!global.proxy_enabled);
        assert_eq!(global.listen_port, 0);
        assert!(db.get_live_backup("claude").await.unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER flag_failed;")
            .unwrap();
        assert_eq!(enable_auto_from_tray(&state, &app).await.unwrap(), "a");
        assert_eq!(db.get_proxy_flags_sync("claude"), (true, true));
        assert_eq!(db.get_failover_queue("claude").unwrap().len(), 1);
        set_auto_failover_enabled_state(&state, "claude", false)
            .await
            .unwrap();
        state
            .proxy_service
            .set_takeover_for_app("claude", false)
            .await
            .unwrap();
        assert!(!state.proxy_service.is_running().await);
        state.proxy_service.start().await.unwrap();
        state
            .proxy_service
            .set_takeover_for_app("claude", true)
            .await
            .unwrap();
        state
            .proxy_service
            .set_takeover_for_app("claude", false)
            .await
            .unwrap();
        assert!(state.proxy_service.is_running().await);
        state.proxy_service.stop().await.unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn failed_failover_enable_releases_locks_and_keeps_previous_selection() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().unwrap();
        for empty in [true, false] {
            let db = Arc::new(Database::memory().unwrap());
            let state = AppState::new(db.clone());
            for id in ["a", "b"] {
                db.save_provider(
                    "claude",
                    &Provider::with_id(id.into(), id.into(), serde_json::json!({"env":{}}), None),
                )
                .unwrap();
            }
            db.set_current_provider("claude", "a").unwrap();
            crate::settings::set_current_provider(&AppType::Claude, Some("a")).unwrap();
            db.set_proxy_flags_sync("claude", true, false).unwrap();
            if !empty {
                db.add_to_failover_queue("claude", "b").unwrap();
            }
            db.conn.lock().unwrap().execute_batch(if empty {
                "CREATE TRIGGER switch_failed BEFORE UPDATE OF is_current ON providers WHEN NEW.is_current = 1 BEGIN SELECT RAISE(ABORT,'test switch failed'); END;"
            } else {
                "CREATE TRIGGER flag_failed BEFORE UPDATE OF auto_failover_enabled ON proxy_config WHEN NEW.auto_failover_enabled = 1 BEGIN SELECT RAISE(ABORT,'test flag failed'); END;"
            }).unwrap();
            let timeout = Duration::from_secs(3);
            let result = tokio::time::timeout(
                timeout,
                set_auto_failover_enabled_state(&state, "claude", true),
            )
            .await
            .expect("failover rollback reentered a held lock");
            assert!(result.unwrap_err().contains(if empty {
                "test switch failed"
            } else {
                "test flag failed"
            }));
            assert_eq!(
                db.get_current_provider("claude").unwrap().as_deref(),
                Some("a")
            );
            assert_eq!(
                crate::settings::get_current_provider(&AppType::Claude).as_deref(),
                Some("a")
            );
            assert_eq!(db.get_proxy_flags_sync("claude"), (true, false));
            assert_eq!(db.get_failover_queue("claude").unwrap().is_empty(), empty);
            let _life = tokio::time::timeout(timeout, state.proxy_service.lock_lifecycle())
                .await
                .unwrap();
            let _app =
                tokio::time::timeout(timeout, state.proxy_service.lock_switch_for_app("claude"))
                    .await
                    .unwrap();
        }
    }
}
