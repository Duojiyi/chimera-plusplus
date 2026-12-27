use serde_json::{json, Value};
use tokio::sync::OwnedMutexGuard;

use crate::app_config::AppType;
use crate::error::AppError;
use crate::services::provider::ProviderService;
use crate::store::AppState;

// Owned guards can move into post-sync workers, so cancellation never releases
// lifecycle/profile protection while a detached blocking sync is still writing.
pub(crate) async fn lock_import_runtime(
    state: &AppState,
) -> Result<(OwnedMutexGuard<()>, OwnedMutexGuard<()>), AppError> {
    let profile_guard = state.profile_apply_lock.clone().lock_owned().await;
    let lifecycle_guard = state.proxy_service.lock_lifecycle().await;
    if state.proxy_service.is_running().await {
        return Err(AppError::Message(
            "请先停止代理并关闭接管，再恢复、导入或同步配置；数据库尚未修改。".into(),
        ));
    }
    ensure_no_takeover(state)?;
    Ok((profile_guard, lifecycle_guard))
}

pub(crate) async fn lock_import_apps(state: &AppState) -> Vec<OwnedMutexGuard<()>> {
    let mut guards = Vec::new();
    for app in AppType::all() {
        guards.push(state.proxy_service.lock_switch_for_app(app.as_str()).await);
    }
    guards
}

// Own the shared guards inside the blocking job: cancelling the command must
// not unlock a still-running database replacement or Live write. Match the
// existing profile -> lifecycle -> per-app lock order.
pub(crate) fn with_stopped_proxy<T>(
    state: &AppState,
    operation: impl FnOnce() -> Result<T, AppError>,
) -> Result<T, AppError> {
    let _guards = futures::executor::block_on(lock_import_runtime(state))?;
    operation()
}

fn ensure_no_takeover(state: &AppState) -> Result<(), AppError> {
    state.db.validate_stopped_proxy_state()?;
    for app in AppType::all() {
        let app_id = app.as_str();
        if state
            .proxy_service
            .detect_takeover_in_live_config_for_app(&app)
        {
            return Err(AppError::Message(format!(
                "{app_id} 仍有代理接管状态。请关闭接管后重新应用当前供应商并同步 Live 配置。"
            )));
        }
    }
    Ok(())
}

pub(crate) fn replace_database(
    state: &AppState,
    replace: impl FnOnce() -> Result<String, AppError>,
) -> Result<String, AppError> {
    let _app_guards = futures::executor::block_on(lock_import_apps(state));
    ensure_no_takeover(state)?;
    // Already inside the real blocking job. Hold from before the callback's
    // snapshot until replacement completes, even if the command is cancelled.
    // Lock order: profile -> lifecycle -> apps -> session -> database.
    let _session_guard =
        futures::executor::block_on(crate::services::session_usage::session_sync_mutex().lock());
    replace()
    // Drop app/session guards before post-import sync, which may acquire app locks.
}

/// Settings key holding the pending MH-13b review (JSON `CodexImportReview`).
pub(crate) const CODEX_IMPORT_REVIEW_KEY: &str = "codex_import_review_pending";

/// MH-13b: sanitize the Codex rows and common-config snippet of a database
/// that was just imported, restored or downloaded, and record what needs the
/// user's confirmation. A new import always replaces the previous review.
/// Also drops the MCP projection ledger that came with the database: it
/// describes some machine's `config.toml`, so it must never let an imported
/// row claim a live entry here. Unchanged entries are re-adopted by content.
fn review_imported_codex_config(state: &AppState) -> Result<(), AppError> {
    state
        .db
        .delete_setting(crate::mcp::CODEX_MCP_PROJECTION_LEDGER_KEY)?;
    let mut review = state.db.sanitize_untrusted_codex_configs()?;
    if review.is_empty() {
        return state.db.delete_setting(CODEX_IMPORT_REVIEW_KEY);
    }
    log::warn!(
        "Imported Codex config needs confirmation before it reaches live: {} line(s), common config: {}",
        review.providers.len(),
        review.common_config.is_some()
    );
    assign_review_id(state, &mut review)
}

fn assign_review_id(
    state: &AppState,
    review: &mut crate::codex_key_ownership::CodexImportReview,
) -> Result<(), AppError> {
    review.review_id = uuid::Uuid::new_v4().to_string();
    let json =
        serde_json::to_string(review).map_err(|source| AppError::JsonSerialize { source })?;
    state.db.set_setting(CODEX_IMPORT_REVIEW_KEY, &json)
}

/// Read the same batch on every retry. A legacy row is upgraded exactly once.
/// Caller holds the profile lock shared by imports, restores and confirmations.
pub(crate) fn read_codex_import_review_locked(
    state: &AppState,
) -> Result<Option<crate::codex_key_ownership::CodexImportReview>, AppError> {
    let mut pending = pending_codex_import_review(state)?;
    if let Some(review) = pending.as_mut() {
        if review.review_id.trim().is_empty() {
            assign_review_id(state, review)?;
        }
    }
    Ok(pending)
}

/// Keep the record on every error. The entire compare / project / acknowledge
/// operation uses the same lock order as database replacement.
pub(crate) fn confirm_codex_review(state: &AppState, review_id: &str) -> Result<(), AppError> {
    with_stopped_proxy(state, || {
        let pending = pending_codex_import_review(state)?;
        if review_id.trim().is_empty() || pending.is_none_or(|review| review.review_id != review_id)
        {
            return Err(AppError::Config(
                "待确认的 Codex 导入批次已变化，请重新审核。".into(),
            ));
        }
        prepare_live_sync(state)?;
        crate::services::provider::sync_reviewed_codex_to_live(state)?;
        state.db.delete_setting(CODEX_IMPORT_REVIEW_KEY)
    })
}

/// The pending MH-13b review, if any.
pub(crate) fn pending_codex_import_review(
    state: &AppState,
) -> Result<Option<crate::codex_key_ownership::CodexImportReview>, AppError> {
    match state.db.get_setting(CODEX_IMPORT_REVIEW_KEY)? {
        None => Ok(None),
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|_| {
            AppError::Config("待确认的 Codex 导入记录无效，请重新检查导入来源。".into())
        }),
    }
}

pub(crate) fn run_post_import_sync(state: &AppState) -> Result<(), AppError> {
    // MH-13b: nothing imported reaches live before this pass. Fail closed: if
    // it cannot run, the imported config is not synced either.
    review_imported_codex_config(state)?;
    run_live_sync(state)
}

/// Live sync after an import or on request. Leaves Codex alone while an
/// MH-13b review is pending (`confirm_codex_import_sync` clears it).
pub(crate) fn run_live_sync(state: &AppState) -> Result<(), AppError> {
    prepare_live_sync(state)?;
    let skip = pending_codex_import_review(state)?
        .is_some()
        .then_some(AppType::Codex);
    ProviderService::sync_current_to_live_except(state, skip.as_ref())
}

fn prepare_live_sync(state: &AppState) -> Result<(), AppError> {
    // Same post-import path, but never construct an isolated AppState. Reload
    // settings even when the imported DB contains takeover data we cannot apply.
    crate::settings::reload_settings()?;
    ensure_no_takeover(state)?;

    // CPP-A1①: idempotent, see the DB method.
    if let Err(e) = state
        .db
        .rename_non_official_openai_named_codex_provider_tables()
    {
        log::warn!("✗ Post-import Codex OpenAI-named table fix failed: {e}");
    }

    // MH-19②: an imported/restored DB (SQL import, .db backup restore) can
    // carry rows polluted by the same defect this scrubs at backfill time —
    // run it before syncing to live so a polluted row is never even
    // momentarily written back out. Idempotent; failure here must not block
    // the rest of the sync (see the DB method's own doc comment).
    match state
        .db
        .scrub_oauth_material_from_non_official_codex_providers()
    {
        Ok(0) => {}
        Ok(count) => log::info!(
            "✓ Scrubbed OAuth login material from {count} non-official Codex provider(s) after import"
        ),
        Err(e) => log::warn!("✗ Post-import Codex non-official OAuth scrub failed: {e}"),
    } // MH-8c 1.7: imported rows may still declare `wire_api = "chat"`.
    match state.db.normalize_codex_provider_wire_apis() {
        Ok(0) => {}
        Ok(count) => log::info!(
            "✓ Normalized wire_api to responses in {count} Codex provider(s) after import"
        ),
        Err(e) => log::warn!("✗ Post-import Codex wire_api normalization failed: {e}"),
    }

    Ok(())
}

pub(crate) fn post_import_warning(state: &AppState) -> Option<String> {
    // A panic in post-sync is still partial success: the DB is already committed.
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_post_import_sync(state)))
            .map_err(|_| {
                "后置同步任务异常退出，请重新应用当前供应商并同步 Live 配置。".to_string()
            });
    let warning = post_sync_warning_from_result(result);
    if let Some(message) = warning.as_ref() {
        log::warn!("[Import/Restore] {message}");
    }
    warning
}

fn post_sync_warning<E: std::fmt::Display>(err: E) -> String {
    AppError::localized(
        "sync.post_operation_sync_failed",
        format!("后置同步状态失败: {err}"),
        format!("Post-operation synchronization failed: {err}"),
    )
    .to_string()
}

pub(crate) fn post_sync_warning_from_result(
    result: Result<Result<(), AppError>, String>,
) -> Option<String> {
    match result {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(post_sync_warning(err)),
        Err(err) => Some(post_sync_warning(err)),
    }
}

pub(crate) fn attach_warning(mut value: Value, warning: Option<String>) -> Value {
    if let Some(message) = warning {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("warning".to_string(), Value::String(message));
        }
    }
    value
}

pub(crate) fn success_payload_with_warning(backup_id: String, warning: Option<String>) -> Value {
    attach_warning(
        json!({
            "success": true,
            "message": "SQL imported successfully",
            "backupId": backup_id
        }),
        warning,
    )
}

#[cfg(test)]
#[path = "sync_support_session_tests.rs"]
mod session_tests;

#[cfg(test)]
mod tests {
    use super::{attach_warning, post_sync_warning_from_result};
    use serde_json::json;

    #[test]
    fn post_sync_warning_from_result_returns_none_on_success() {
        let warning = post_sync_warning_from_result(Ok(Ok(())));
        assert!(warning.is_none());
    }

    #[test]
    fn post_sync_warning_from_result_returns_some_on_sync_error() {
        let warning =
            post_sync_warning_from_result(Ok(Err(crate::error::AppError::Config("boom".into()))));
        assert!(warning.is_some());
    }

    #[tokio::test]
    async fn post_sync_warning_from_result_returns_some_on_join_error() {
        let handle = tokio::spawn(async move {
            panic!("forced join error");
        });
        let join_err = handle.await.expect_err("task should panic");
        let warning = post_sync_warning_from_result(Err(join_err.to_string()));
        assert!(warning.is_some());
    }

    #[test]
    fn attach_warning_adds_warning_without_dropping_existing_fields() {
        let payload = json!({ "status": "downloaded" });
        let updated = attach_warning(payload, Some("post sync warning".to_string()));
        assert_eq!(
            updated.get("status").and_then(|v| v.as_str()),
            Some("downloaded")
        );
        assert_eq!(
            updated.get("warning").and_then(|v| v.as_str()),
            Some("post sync warning")
        );
    }
}
