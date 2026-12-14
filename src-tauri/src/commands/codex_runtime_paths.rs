//! Program files are replaced wholesale during an upgrade; CODEX_HOME is not.
//! A new install destination never implicitly adopts an existing installation.
use super::{
    acquire_operation_lock, codex_desktop_is_running, interrupted_portable_rollback,
    normalized_windows_path, path_within_root, portable_root_for_selection, require_windows,
    resolve_existing_ancestor, runtime_root,
};
use crate::settings;
use std::path::Path;

/// Match provider transactions' lock order. The caller moves these owned
/// guards into its blocking worker so cancellation cannot release them early.
pub(crate) async fn lock_codex_data_change(
    state: &crate::store::AppState,
    requested: Option<&str>,
) -> Result<[tokio::sync::OwnedMutexGuard<()>; 3], String> {
    let guards = [
        state.profile_apply_lock.clone().lock_owned().await,
        state.proxy_service.lock_lifecycle().await,
        state.proxy_service.lock_switch_for_app("codex").await,
    ];
    let requested = requested.map(str::trim).filter(|value| !value.is_empty());
    if settings::get_settings().codex_config_dir.as_deref() != requested {
        ensure_codex_data_unowned(state).await?;
    }
    Ok(guards)
}

async fn ensure_codex_data_unowned(state: &crate::store::AppState) -> Result<(), String> {
    let enabled = state
        .db
        .get_proxy_config_for_app("codex")
        .await
        .map_err(|e| format!("无法确认 Codex 代理状态：{e}"))?
        .enabled;
    let backed_up = state
        .db
        .get_live_backup("codex")
        .await
        .map_err(|e| format!("无法确认 Codex 代理备份：{e}"))?
        .is_some();
    if enabled
        || backed_up
        || state
            .proxy_service
            .detect_takeover_in_live_config_for_app(&crate::app_config::AppType::Codex)
    {
        return Err(
            "Codex 正处于代理接管状态或仍有待恢复的备份。请先关闭接管并完成恢复，再切换数据目录。"
                .into(),
        );
    }
    Ok(())
}

/// Resolve existing aliases and compare whole components on both sides, including
/// missing leaf directories. Protect the engine's sibling backup and layout names
/// too: a rollback or cleanup can rename or remove those directories.
pub(crate) fn ensure_separate_codex_paths(program: &Path, data: &Path) -> Result<(), String> {
    // Win32 normalizes trailing periods/spaces in plain paths. Reject
    // ambiguous missing components before canonicalization can miss an alias.
    #[cfg(windows)]
    for path in [program, data] {
        for part in path.components() {
            if let std::path::Component::Normal(name) = part {
                let name = name.to_string_lossy();
                if name.ends_with(['.', ' ']) || name.contains(':') {
                    return Err("目录名称不能包含冒号，或以句点、空格结尾。".into());
                }
            }
        }
    }
    let program = resolve_existing_ancestor(program)?;
    let data = resolve_existing_ancestor(data)?;
    let program_key = normalized_windows_path(&program);
    let data_key = normalized_windows_path(&data);
    let reserved = program.parent().is_some_and(|parent| {
        let prefix = format!("{}\\", normalized_windows_path(parent));
        data_key.strip_prefix(&prefix).is_some_and(|name| {
            name.split('\\').next() == Some(codex_win_engine::PORTABLE_STAGING_DIR_NAME)
                || name.starts_with("codex.rollback-")
                || name.starts_with("codex.replaced-")
                || name.starts_with("codex.staging-")
        })
    });
    if program_key == data_key
        || path_within_root(&data, &program)
        || path_within_root(&program, &data)
        || data_key.starts_with(&format!("{program_key}.layout-"))
        || reserved
    {
        return Err(
            "程序目录与数据目录、备份或恢复目录不能相同或互相包含。请选择独立的目录。".into(),
        );
    }
    Ok(())
}

pub(crate) fn validate_codex_data_path(program: &Path, raw: Option<&str>) -> Result<(), String> {
    let default = crate::config::get_home_dir().join(".codex");
    ensure_separate_codex_paths(program, &default)?;
    if let Some(raw) = raw {
        let data = settings::resolve_override_path(raw);
        if !data.is_absolute()
            || data
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("Codex 数据目录必须是绝对路径，不能包含 .. 路径段。".into());
        }
        ensure_separate_codex_paths(program, &data)?;
    }
    Ok(())
}

fn clean(path: Option<String>) -> Option<String> {
    path.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn require_empty_destination(root: &Path) -> Result<(), String> {
    match std::fs::read_dir(root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法读取目标目录：{e}")),
        Ok(mut entries) => {
            if entries.next().is_none() {
                Ok(())
            } else {
                Err("请为新安装选择独立的空目录；使用已有安装请选“选择便携版目录”。".into())
            }
        }
    }
}

fn ensure_writable(directory: &Path) -> Result<(), String> {
    std::fs::create_dir_all(directory)
        .map_err(|e| format!("无法创建 {}：{e}", directory.display()))?;
    tempfile::Builder::new()
        .prefix(".chimera-check-")
        .tempfile_in(directory)
        .map_err(|e| format!("目录不可写 {}：{e}", directory.display()))?;
    Ok(())
}

/// Save both choices in one settings write, independently of full UI snapshots.
/// The lock also serializes the existing Settings → Codex directory editor.
pub(super) fn save_paths(
    program: Option<String>,
    data: Option<String>,
    expected_program: Option<String>,
    expected_data: Option<String>,
    app: &tauri::AppHandle,
) -> Result<(), String> {
    require_windows()?;
    let _guard = acquire_operation_lock("codex_runtime_paths")?;
    let previous = settings::get_settings();
    if previous.codex_external_portable_root.is_some() {
        return Err("请先清除自备便携版目录，再更改托管安装位置。".into());
    }
    if previous.codex_portable_root != expected_program
        || previous.codex_config_dir != expected_data
    {
        return Err("目录已经变更，请重新打开 Codex 管理后再试。".into());
    }
    let program = clean(program);
    let data = clean(data);
    if previous.codex_portable_root == program && previous.codex_config_dir == data {
        return Ok(());
    }
    if codex_desktop_is_running()? {
        return Err("请完全关闭 Codex 后再切换程序或数据目录。".into());
    }
    let root = portable_root_for_selection(program.as_deref())?;
    if program.is_some() {
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if name == codex_win_engine::PORTABLE_STAGING_DIR_NAME
            || [
                "codex.rollback-",
                "codex.replaced-",
                "codex.staging-",
                "codex.layout-",
            ]
            .iter()
            .any(|p| name.starts_with(p))
        {
            return Err("请勿把备份或恢复目录设为安装位置。".into());
        }
        ensure_separate_codex_paths(&root, &crate::config::get_app_config_dir())?;
    }
    validate_codex_data_path(&root, data.as_deref())?;
    if let Some(next) = crate::app_store::saved_app_config_dir_override(app) {
        ensure_separate_codex_paths(&root, &next)?;
    } else if program.is_some() {
        let default_app =
            crate::config::get_home_dir().join(crate::product_policy::PRODUCT_DATA_DIR);
        ensure_separate_codex_paths(&root, &default_app)?;
    }
    if let Ok(old) = portable_root_for_selection(previous.codex_portable_root.as_deref()) {
        validate_codex_data_path(&old, data.as_deref())?;
        if normalized_windows_path(&old) != normalized_windows_path(&root)
            && (codex_win_engine::detect_portable_install(&old).is_some()
                || crate::services::codex_portable_layout::migration_interrupted(&old)
                || interrupted_portable_rollback(
                    &crate::services::codex_install_journal::InstallJournal::at(&runtime_root()),
                    &old,
                )
                .is_some())
        {
            return Err(
                "已存在托管安装或未完成的恢复。请先完成恢复或卸载程序；不会自动搬移旧目录。".into(),
            );
        }
    }
    let root_changed = previous.codex_portable_root != program;
    if root_changed {
        validate_codex_data_path(&root, previous.codex_config_dir.as_deref())?;
        require_empty_destination(&root)?;
    }
    if previous.codex_config_dir != data {
        if let Some(path) = data.as_deref() {
            let directory = settings::validate_portable_root_path(Path::new(path), true)
                .map_err(|e| format!("Codex 数据目录不可用：{e}"))?;
            ensure_writable(&directory)?;
        }
    }
    if root_changed {
        // The engine stages next to the program, not inside it.
        ensure_writable(root.parent().ok_or("请选择非根目录")?)?;
        require_empty_destination(&root)?;
    }
    settings::mutate_settings(|current| {
        current.codex_portable_root = program;
        current.codex_config_dir = data;
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enabled_takeover_or_pending_backup_prevents_changing_data_directory() {
        let db = std::sync::Arc::new(crate::database::Database::memory().unwrap());
        let state = crate::store::AppState::new(db.clone());
        db.save_live_backup("codex", "{}").await.unwrap();
        assert!(ensure_codex_data_unowned(&state)
            .await
            .unwrap_err()
            .contains("备份"));
        db.delete_live_backup("codex").await.unwrap();
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        assert!(ensure_codex_data_unowned(&state)
            .await
            .unwrap_err()
            .contains("接管"));
    }

    #[test]
    fn data_cannot_be_replaced_or_swept_by_the_installer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Codex");
        for path in [
            root.clone(),
            root.join("data"),
            temp.path().to_path_buf(),
            temp.path().join("Codex.layout-9-7/data"),
            temp.path().join("Codex.rollback-123/user"),
            temp.path().join("Codex.replaced-123"),
            temp.path()
                .join(codex_win_engine::PORTABLE_STAGING_DIR_NAME)
                .join("data"),
        ] {
            assert!(
                ensure_separate_codex_paths(&root, &path).is_err(),
                "{path:?}"
            );
        }
        assert!(ensure_separate_codex_paths(&root, &temp.path().join("Codex Data")).is_ok());
    }

    #[test]
    fn new_destination_must_be_empty_and_unrelated_files_survive() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("新建目录");
        require_empty_destination(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        require_empty_destination(&root).unwrap();
        std::fs::write(root.join("notes"), "keep").unwrap();
        assert!(require_empty_destination(&root).is_err());
        assert_eq!(std::fs::read_to_string(root.join("notes")).unwrap(), "keep");
    }
}
