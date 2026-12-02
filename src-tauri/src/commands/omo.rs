use tauri::State;

use crate::services::omo::{OmoLocalFileData, OmoVariant, SLIM, STANDARD};
use crate::services::OmoService;
use crate::store::AppState;

/// Disable the active OMO variant: remove the live config file BEFORE mutating DB
/// current pointers, and restore the live config on a best-effort basis if DB
/// updates fail so live and DB stay consistent.
/// Adapted from farion1231/cc-switch 9d2914ee (MIT).
fn disable_omo_variant(state: &AppState, variant: &OmoVariant) -> Result<(), String> {
    let providers = state
        .db
        .get_all_providers("opencode")
        .map_err(|e| e.to_string())?;
    let matching_ids: Vec<String> = providers
        .iter()
        .filter(|(_, p)| p.category.as_deref() == Some(variant.category))
        .map(|(id, _)| id.clone())
        .collect();

    OmoService::delete_config_file(variant).map_err(|e| e.to_string())?;
    if let Err(err) =
        state
            .db
            .clear_omo_providers_current("opencode", &matching_ids, variant.category)
    {
        if let Err(restore_err) = OmoService::write_config_to_file(state, variant) {
            log::warn!("{} 改库失败后写回配置也失败: {restore_err}", variant.label);
        }
        return Err(err.to_string());
    }
    Ok(())
}

#[tauri::command]
pub async fn read_omo_local_file() -> Result<OmoLocalFileData, String> {
    tokio::task::spawn_blocking(|| OmoService::read_local_file(&STANDARD))
        .await
        .map_err(|e| format!("读取 OMO 本地配置任务失败: {e}"))?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_current_omo_provider_id(state: State<'_, AppState>) -> Result<String, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let provider = state
            .db
            .get_current_omo_provider("opencode", "omo")
            .map_err(|e| e.to_string())?;
        Ok(provider.map(|p| p.id).unwrap_or_default())
    })
    .await
    .map_err(|e| format!("查询当前 OMO 配置任务失败: {e}"))?
}

#[tauri::command]
pub async fn disable_current_omo(state: State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || disable_omo_variant(&state, &STANDARD))
        .await
        .map_err(|e| format!("停用 OMO 任务失败: {e}"))?
}

// ── OMO Slim commands ───────────────────────────────────────

#[tauri::command]
pub async fn read_omo_slim_local_file() -> Result<OmoLocalFileData, String> {
    tokio::task::spawn_blocking(|| OmoService::read_local_file(&SLIM))
        .await
        .map_err(|e| format!("读取 OMO Slim 本地配置任务失败: {e}"))?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_current_omo_slim_provider_id(
    state: State<'_, AppState>,
) -> Result<String, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let provider = state
            .db
            .get_current_omo_provider("opencode", "omo-slim")
            .map_err(|e| e.to_string())?;
        Ok(provider.map(|p| p.id).unwrap_or_default())
    })
    .await
    .map_err(|e| format!("查询当前 OMO Slim 配置任务失败: {e}"))?
}

#[tauri::command]
pub async fn disable_current_omo_slim(state: State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || disable_omo_variant(&state, &SLIM))
        .await
        .map_err(|e| format!("停用 OMO Slim 任务失败: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_config::AppType;
    use crate::database::Database;
    use crate::provider::Provider;
    use crate::services::ProviderService;
    use serial_test::serial;
    use std::sync::Arc;

    #[test]
    #[serial]
    fn disable_remove_and_delete_omo_keep_db_state_when_live_removal_fails() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let temp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("CC_SWITCH_TEST_HOME", temp.path());
        let _ = crate::settings::reload_settings();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = AppState::new(db.clone());
        let mut provider = Provider::with_id(
            "omo-current".into(),
            "OMO Current".into(),
            serde_json::json!({ "agents": {} }),
            None,
        );
        provider.category = Some("omo".into());
        db.save_provider("opencode", &provider)
            .expect("seed omo provider");
        db.set_omo_provider_current("opencode", &provider.id, "omo")
            .expect("set current omo provider");

        // Broken opencode.json causes OmoService::delete_config_file plugin sync to fail.
        let opencode_dir = crate::opencode_config::get_opencode_dir();
        std::fs::create_dir_all(&opencode_dir).expect("create opencode dir");
        std::fs::write(opencode_dir.join("opencode.json"), "{broken")
            .expect("write broken opencode.json");

        disable_omo_variant(&state, &STANDARD)
            .expect_err("disable must fail when live config removal fails");
        assert!(db
            .is_omo_provider_current("opencode", &provider.id, "omo")
            .expect("query current flag after disable"));

        ProviderService::remove_from_live_config(&state, AppType::OpenCode, &provider.id)
            .expect_err("remove_from_live_config must fail when live config removal fails");
        assert!(db
            .is_omo_provider_current("opencode", &provider.id, "omo")
            .expect("query current flag after remove"));

        ProviderService::delete(&state, AppType::OpenCode, &provider.id)
            .expect_err("delete must fail when live config removal fails");
        assert!(
            db.get_provider_by_id(&provider.id, "opencode")
                .expect("query provider row")
                .is_some(),
            "OMO row must survive failed live removal"
        );
        assert!(db
            .is_omo_provider_current("opencode", &provider.id, "omo")
            .expect("query current flag after delete"));

        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();
    }

    #[test]
    #[serial]
    fn disable_omo_rolls_back_all_db_rows_atomically_and_restores_live_file_on_db_failure() {
        let original = std::env::var_os("CC_SWITCH_TEST_HOME");
        let temp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("CC_SWITCH_TEST_HOME", temp.path());
        let _ = crate::settings::reload_settings();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = AppState::new(db.clone());
        let mut p1 = Provider::with_id(
            "omo-1".into(),
            "OMO 1".into(),
            serde_json::json!({ "agents": { "a": {} } }),
            None,
        );
        p1.category = Some("omo".into());
        let mut p2 = Provider::with_id(
            "omo-2".into(),
            "OMO 2".into(),
            serde_json::json!({ "agents": { "b": {} } }),
            None,
        );
        p2.category = Some("omo".into());
        db.save_provider("opencode", &p1).expect("seed p1");
        db.save_provider("opencode", &p2).expect("seed p2");
        // Mark both current directly and trigger a DB error on the second row's update.
        {
            let conn = db.conn.lock().expect("lock db");
            conn.execute_batch(
                "UPDATE providers SET is_current = 1 WHERE app_type = 'opencode' AND category = 'omo';
                 CREATE TRIGGER fail_second_omo_clear
                 BEFORE UPDATE OF is_current ON providers
                 WHEN NEW.id = 'omo-2' AND NEW.is_current = 0
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated mid-batch db failure');
                 END;",
            )
            .expect("setup trigger");
        }
        OmoService::write_config_to_file(&state, &STANDARD).expect("write initial live");
        let live_path = std::path::PathBuf::from(
            OmoService::read_local_file(&STANDARD)
                .expect("read live")
                .file_path,
        );
        assert!(live_path.exists());

        disable_omo_variant(&state, &STANDARD)
            .expect_err("mid-batch DB error must fail disable_omo_variant");
        // Atomic transaction rolled back the first row as well as the second.
        assert!(db
            .is_omo_provider_current("opencode", "omo-1", "omo")
            .expect("p1 must still be current"));
        assert!(db
            .is_omo_provider_current("opencode", "omo-2", "omo")
            .expect("p2 must still be current"));
        // Live config file was restored after rollback.
        assert!(live_path.exists(), "live OMO config must be restored");

        match original {
            Some(v) => std::env::set_var("CC_SWITCH_TEST_HOME", v),
            None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
        }
        let _ = crate::settings::reload_settings();
    }
}
