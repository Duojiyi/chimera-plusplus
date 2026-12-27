use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::app_config::AppType;
use crate::config::cas::{ChangesetError, ContentHash, FileSnapshot};
use crate::error::AppError;
use crate::managed_prompts::BlockState;
use crate::prompt::Prompt;
use crate::prompt_files::{codex_override_file_path, prompt_file_path, PromptApp};
use crate::security_limits::{
    read_limited, read_to_string_limited, ResourceLimitError, MAX_CONFIG_FILE_BYTES,
};
use crate::store::AppState;

/// What Codex actually reads, compared with the enabled library entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexPromptState {
    InSync,
    /// Entries are enabled but AGENTS.md has no Chimera block.
    Missing,
    /// The Chimera block was changed by hand.
    Edited,
    /// Block markers are broken; writes are refused until they are fixed.
    Malformed,
    /// Only another tool's block is present.
    Foreign,
    /// A non-blank `AGENTS.override.md` makes Codex skip AGENTS.md.
    Overridden,
    /// AGENTS.md is a link, which Chimera++ neither reads nor writes.
    Linked,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexPromptStatus {
    pub state: CodexPromptState,
    pub enabled_count: usize,
    /// Bytes of the merged enabled entries, reported only while they are in effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_bytes: Option<u64>,
}

/// Explicit resolutions of a hand-edited (or removed) Chimera block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexPromptResolution {
    /// Write the enabled library entries back into the block, after a backup.
    Rewrite,
    /// Keep the block as edited: store it as the only enabled entry.
    KeepEdits,
}

fn limit_error(error: &std::io::Error) -> Option<&ResourceLimitError> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ResourceLimitError>())
}

/// Say why an instruction file cannot be read, without its path or bytes.
fn file_read_error(path: &Path, error: &std::io::Error) -> AppError {
    let name = path.file_name().map_or(
        std::borrow::Cow::Borrowed("指令文件"),
        std::ffi::OsStr::to_string_lossy,
    );
    match limit_error(error) {
        Some(ResourceLimitError::Symlink) => AppError::localized(
            "prompt.file.linked",
            format!("{name} 是链接文件，Chimera++ 不会跟随链接读写。"),
            format!("{name} is a link; Chimera++ does not read or write through links."),
        ),
        Some(ResourceLimitError::TooLarge { .. }) => AppError::localized(
            "prompt.file.too_large",
            format!("{name} 超过 8 MiB 上限。"),
            format!("{name} exceeds the 8 MiB limit."),
        ),
        None if error.kind() == std::io::ErrorKind::InvalidData => AppError::localized(
            "prompt.file.encoding",
            format!("{name} 必须使用 UTF-8 编码。"),
            format!("{name} must be UTF-8 encoded."),
        ),
        None => AppError::localized(
            "prompt.file.unreadable",
            format!("无法读取 {name}，请检查文件权限后重试。"),
            format!("{name} could not be read; check its permissions."),
        ),
    }
}

/// Snapshot AGENTS.md for a write; links and unreadable files keep their reason.
fn read_codex_snapshot(path: &Path) -> Result<FileSnapshot, AppError> {
    FileSnapshot::read(path).map_err(|error| match error {
        ChangesetError::App(AppError::Io { source, .. }) => file_read_error(path, &source),
        other => other.into(),
    })
}

fn snapshot_text(snapshot: &FileSnapshot) -> Result<&str, AppError> {
    std::str::from_utf8(snapshot.contents().unwrap_or_default())
        .map_err(|_| crate::managed_prompts::encoding_error())
}

fn edited_error() -> AppError {
    AppError::localized(
        "prompt.managed.edited",
        "AGENTS.md 中的 Chimera 区块已被手动修改；请先选择保留修改，或恢复为提示词库内容。",
        "The Chimera block in AGENTS.md was edited by hand; keep the edits or restore the library content first.",
    )
}

/// Codex reads `AGENTS.override.md` instead of `AGENTS.md` whenever it is a file
/// whose lossily decoded text is not blank (codex-rs rust-v0.157.0,
/// codex-home/src/instructions/mod.rs). Only blankness leaves this function, so
/// following a link here mirrors Codex without exposing the linked bytes.
fn codex_override_active(path: &Path) -> bool {
    use std::io::Read;
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_CONFIG_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    !String::from_utf8_lossy(&bytes).trim().is_empty()
}

/// 安全地获取当前 Unix 时间戳
fn get_unix_timestamp() -> Result<i64, AppError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|e| AppError::Message(format!("Failed to get system time: {e}")))
}

pub struct PromptService;

impl PromptService {
    pub fn get_prompts(
        state: &AppState,
        app: impl Into<PromptApp>,
    ) -> Result<IndexMap<String, Prompt>, AppError> {
        let app: PromptApp = app.into();
        state.db.get_prompts(app.as_str())
    }

    pub fn upsert_prompt(
        state: &AppState,
        app: impl Into<PromptApp>,
        _id: &str,
        prompt: Prompt,
    ) -> Result<(), AppError> {
        let app: PromptApp = app.into();
        Self::upsert_prompt_checked(state, app, _id, prompt, None)
    }

    /// UI edits carry the record they started from; reject stale/deleted drafts
    /// while holding the same app lock used for the eventual file write.
    pub fn upsert_prompt_checked(
        state: &AppState,
        app: impl Into<PromptApp>,
        _id: &str,
        prompt: Prompt,
        expected: Option<Prompt>,
    ) -> Result<(), AppError> {
        let app: PromptApp = app.into();
        if prompt.template_id.as_ref().is_some_and(|id| {
            id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }) {
            return Err(AppError::InvalidInput("模板来源标识无效。".into()));
        }
        if _id != prompt.id || prompt.id.trim().is_empty() {
            return Err(AppError::InvalidInput("提示词标识不一致或为空。".into()));
        }
        app.validate_content(&prompt.content, prompt.enabled)?;
        if app.is_codex() {
            return update_codex_prompts(state, |prompts| {
                check_prompt_baseline(prompts, _id, expected.as_ref())?;
                state
                    .db
                    .validate_prompt_category(app.as_str(), prompt.category_id.as_deref())?;
                prompts.insert(prompt.id.clone(), prompt);
                Ok(())
            });
        }
        let _guard =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
        state
            .db
            .validate_prompt_category(app.as_str(), prompt.category_id.as_deref())?;
        let before = state.db.get_prompts(app.as_str())?;
        check_prompt_baseline(&before, _id, expected.as_ref())?;
        let mut next = before.clone();

        if prompt.enabled {
            for saved in next.values_mut() {
                saved.enabled = false;
            }
        }
        next.insert(prompt.id.clone(), prompt);
        apply_non_codex_prompts(state, &app, &before, next, false)
    }

    /// Toggle a saved record by ID, never by a potentially stale preview body.
    pub fn set_prompt_enabled(
        state: &AppState,
        app: impl Into<PromptApp>,
        id: &str,
        enabled: bool,
    ) -> Result<(), AppError> {
        let app: PromptApp = app.into();
        if app.is_codex() {
            return update_codex_prompts(state, |prompts| {
                let prompt = prompts
                    .get_mut(id)
                    .ok_or_else(|| AppError::InvalidInput("提示词不存在，请刷新后重试。".into()))?;
                app.validate_content(&prompt.content, enabled)?;
                prompt.enabled = enabled;
                prompt.updated_at = Some(get_unix_timestamp()?);
                Ok(())
            });
        }
        let _guard =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
        let before = state.db.get_prompts(app.as_str())?;
        let mut next = before.clone();
        let prompt = next
            .get_mut(id)
            .ok_or_else(|| AppError::InvalidInput("提示词不存在，请刷新后重试。".into()))?;
        if enabled {
            app.validate_content(&prompt.content, true)?;
            for value in next.values_mut() {
                value.enabled = value.id == id;
            }
        } else {
            prompt.enabled = false;
            prompt.updated_at = Some(get_unix_timestamp()?);
        }
        apply_non_codex_prompts(state, &app, &before, next, enabled)
    }

    pub fn delete_prompt(
        state: &AppState,
        app: impl Into<PromptApp>,
        id: &str,
    ) -> Result<(), AppError> {
        let app: PromptApp = app.into();
        let _guard =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
        let prompts = state.db.get_prompts(app.as_str())?;

        if let Some(prompt) = prompts.get(id) {
            if prompt.enabled {
                return Err(AppError::InvalidInput("无法删除已启用的提示词".to_string()));
            }
        }

        state.db.delete_prompt(app.as_str(), id)?;
        Ok(())
    }

    pub fn enable_prompt(
        state: &AppState,
        app: impl Into<PromptApp>,
        id: &str,
    ) -> Result<(), AppError> {
        let app: PromptApp = app.into();
        if app.is_codex() {
            return update_codex_prompts(state, |prompts| {
                if !prompts.contains_key(id) {
                    return Err(AppError::InvalidInput("提示词不存在。".into()));
                }
                for prompt in prompts.values_mut() {
                    prompt.enabled = prompt.id == id;
                }
                Ok(())
            });
        }
        Self::set_prompt_enabled(state, app, id, true)
    }

    pub fn import_from_file(
        state: &AppState,
        app: impl Into<PromptApp>,
    ) -> Result<String, AppError> {
        let app: PromptApp = app.into();
        let file_path = app.file_path()?;

        if !file_path.exists() {
            return Err(AppError::Message("提示词文件不存在".to_string()));
        }

        let content = read_to_string_limited(&file_path, MAX_CONFIG_FILE_BYTES)
            .map_err(|error| file_read_error(&file_path, &error))?;
        let timestamp = get_unix_timestamp()?;

        let id = format!("imported-{}", uuid::Uuid::new_v4());
        let prompt = Prompt {
            template_id: None,
            category_id: None,
            id: id.clone(),
            name: format!(
                "导入的提示词 {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M")
            ),
            content,
            description: Some("从现有配置文件导入".to_string()),
            enabled: false,
            created_at: Some(timestamp),
            updated_at: Some(timestamp),
        };

        Self::upsert_prompt(state, app, &id, prompt)?;
        Ok(id)
    }

    /// Import a user-selected Markdown file as an inactive library entry only.
    pub fn import_markdown_file(
        state: &AppState,
        app: impl Into<PromptApp>,
        path: &std::path::Path,
    ) -> Result<String, AppError> {
        let app: PromptApp = app.into();
        if !path.is_absolute()
            || !path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("md"))
        {
            return Err(AppError::InvalidInput(
                "请选择 Markdown (.md) 文件。".into(),
            ));
        }
        let content = read_to_string_limited(path, MAX_CONFIG_FILE_BYTES).map_err(|_| {
            AppError::InvalidInput(
                "无法读取 Markdown 文件：需为不超过 8 MiB 的普通 UTF-8 文件。".into(),
            )
        })?;
        if content.trim().is_empty() {
            return Err(AppError::InvalidInput("不能导入空提示词。".into()));
        }
        app.validate_content(&content, false)?;
        if app.is_codex() {
            // Validate with the same rules as activation; importing is not takeover.
            crate::managed_prompts::project("", Some(&content), None)?;
        }
        let timestamp = get_unix_timestamp()?;
        let id = format!("imported-{}", uuid::Uuid::new_v4());
        let prompt = Prompt {
            template_id: None,
            category_id: None,
            id: id.clone(),
            name: path
                .file_stem()
                .and_then(|value| value.to_str())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("导入的提示词")
                .to_string(),
            content,
            description: Some("从 Markdown 文件导入；默认禁用".into()),
            enabled: false,
            created_at: Some(timestamp),
            updated_at: Some(timestamp),
        };
        // Import persists only the library entry on whole-file clients.
        if app.is_codex() {
            Self::upsert_prompt(state, app, &id, prompt)?;
        } else {
            let _guard =
                futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
            state.db.save_prompt(app.as_str(), &prompt)?;
        }
        Ok(id)
    }

    /// User-confirmed migration. Renderer text is an expected-state guard only,
    /// never the source of the written body or a destination path.
    pub fn adopt_foreign_codex(
        state: &AppState,
        expected_content: &str,
    ) -> Result<String, AppError> {
        use crate::config::cas::Changeset;
        if expected_content.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err(AppError::InvalidInput("确认内容超过大小上限。".into()));
        }
        let _guard = futures::executor::block_on(state.proxy_service.lock_switch_for_app("codex"));
        ensure_codex_prompt_writable(state)?;
        let snapshot = read_codex_snapshot(&prompt_file_path(&AppType::Codex)?)?;
        if snapshot.contents() != Some(expected_content.as_bytes()) {
            return Err(AppError::InvalidInput(
                "AGENTS.md 已变化，请刷新并重新确认接管。".into(),
            ));
        }
        let existing = snapshot_text(&snapshot)?;
        let (content, body) = crate::managed_prompts::adopt_foreign(existing)?;
        let before = state.db.get_prompts("codex")?;
        let mut next = before.clone();
        for prompt in next.values_mut() {
            prompt.enabled = false;
        }
        let id = format!("adopted-{}", uuid::Uuid::new_v4());
        let timestamp = get_unix_timestamp()?;
        next.insert(
            id.clone(),
            Prompt {
                template_id: None,
                category_id: None,
                id: id.clone(),
                name: "从其他工具接管的提示词".into(),
                content: body,
                description: Some("用户确认接管；原条目保留但禁用".into()),
                enabled: true,
                created_at: Some(timestamp),
                updated_at: Some(timestamp),
            },
        );
        super::live_backup::create_prompt_backup(&state.db, &snapshot)?;
        let mut changes = Changeset::new();
        changes.write(snapshot, content.into_bytes())?;
        commit_prompt_changes(state, &before, &next, changes)?;
        Ok(id)
    }

    pub fn get_current_file_content(app: impl Into<PromptApp>) -> Result<Option<String>, AppError> {
        let app: PromptApp = app.into();
        let file_path = app.file_path()?;
        match read_to_string_limited(&file_path, MAX_CONFIG_FILE_BYTES) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(file_read_error(&file_path, &error)),
        }
    }

    /// Compare the file Codex reads with the enabled entries. The caller holds
    /// the Codex switch lock so a concurrent write is never seen half-applied.
    pub fn codex_status(state: &AppState) -> Result<CodexPromptStatus, AppError> {
        let prompts = state.db.get_prompts("codex")?;
        let enabled_count = prompts.values().filter(|prompt| prompt.enabled).count();
        let content = active_content(&prompts)?;
        let expected = (enabled_count > 0).then_some(content.as_str());
        let path = prompt_file_path(&AppType::Codex)?;
        let file = match read_limited(&path, MAX_CONFIG_FILE_BYTES) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        let block = match &file {
            Err(error) if matches!(limit_error(error), Some(ResourceLimitError::Symlink)) => {
                CodexPromptState::Linked
            }
            Err(_) => CodexPromptState::Unreadable,
            Ok(None) if expected.is_some() => CodexPromptState::Missing,
            Ok(None) => CodexPromptState::InSync,
            Ok(Some(bytes)) => match std::str::from_utf8(bytes) {
                Err(_) => CodexPromptState::Unreadable,
                // Several legacy rows only block writes, which report that themselves.
                Ok(text) => match crate::managed_prompts::inspect(
                    text,
                    expected,
                    state.db.codex_legacy_prompt_hash().ok().flatten(),
                ) {
                    BlockState::InSync => CodexPromptState::InSync,
                    BlockState::Missing => CodexPromptState::Missing,
                    BlockState::Edited => CodexPromptState::Edited,
                    BlockState::Malformed => CodexPromptState::Malformed,
                    BlockState::Foreign => CodexPromptState::Foreign,
                },
            },
        };
        let effective = if codex_override_active(&codex_override_file_path()?) {
            CodexPromptState::Overridden
        } else {
            block
        };
        Ok(CodexPromptStatus {
            state: effective,
            enabled_count,
            managed_bytes: (effective == CodexPromptState::InSync && enabled_count > 0)
                .then_some(content.len() as u64),
        })
    }

    /// The only ways to settle a block that no longer matches the library; the
    /// caller holds the Codex switch lock. `Rewrite` backs up AGENTS.md and
    /// writes the enabled entries again; `KeepEdits` changes only the library,
    /// so the file stays byte-identical. Returns the id `KeepEdits` created.
    pub fn resolve_codex_file(
        state: &AppState,
        resolution: CodexPromptResolution,
    ) -> Result<Option<String>, AppError> {
        let before = state.db.get_prompts("codex")?;
        let content = active_content(&before)?;
        let body = before
            .values()
            .any(|prompt| prompt.enabled)
            .then_some(content.as_str());
        let path = prompt_file_path(&AppType::Codex)?;
        match resolution {
            CodexPromptResolution::Rewrite => {
                ensure_codex_prompt_writable(state)?;
                let snapshot = read_codex_snapshot(&path)?;
                // A whole file from an older version is adopted only on an exact
                // match; after outside edits the entries are appended as a block
                // and every byte the user wrote stays in place.
                let legacy_hash = state.db.codex_legacy_prompt_hash()?.filter(|hash| {
                    *hash == ContentHash::of(snapshot.contents().unwrap_or_default())
                });
                if crate::managed_prompts::project(snapshot_text(&snapshot)?, body, legacy_hash)?
                    .as_bytes()
                    == snapshot.contents().unwrap_or_default()
                {
                    return Ok(None);
                }
                super::live_backup::create_prompt_backup(&state.db, &snapshot)?;
                commit_prompt_changes(
                    state,
                    &before,
                    &before,
                    crate::managed_prompts::plan(snapshot, body, legacy_hash)?,
                )?;
                Ok(None)
            }
            CodexPromptResolution::KeepEdits => {
                let snapshot = read_codex_snapshot(&path)?;
                let existing = snapshot_text(&snapshot)?;
                if !crate::managed_prompts::block_edited(existing, body)? {
                    return Ok(None);
                }
                let kept = crate::managed_prompts::owned_body(existing)
                    .map_err(|error| match error {
                        // An emptied block holds nothing that could be kept.
                        AppError::InvalidInput(_) => AppError::localized(
                            "prompt.managed.empty_block",
                            "AGENTS.md 中的 Chimera 区块是空的，无法保留为提示词；请改为恢复提示词库内容。",
                            "The Chimera block in AGENTS.md is empty and cannot be kept; restore the library content instead.",
                        ),
                        other => other,
                    })?
                    .ok_or_else(edited_error)?
                    .to_string();
                let mut next = before.clone();
                for prompt in next.values_mut() {
                    prompt.enabled = false;
                }
                let id = format!("kept-{}", uuid::Uuid::new_v4());
                let timestamp = get_unix_timestamp()?;
                next.insert(
                    id.clone(),
                    Prompt {
                        template_id: None,
                        category_id: None,
                        id: id.clone(),
                        name: "AGENTS.md 中的手动修改".into(),
                        content: kept,
                        description: Some("保留文件中手动修改的区块；原启用条目已停用".into()),
                        enabled: true,
                        created_at: Some(timestamp),
                        updated_at: Some(timestamp),
                    },
                );
                state.db.commit_codex_prompts(&before, &next, false)?;
                Ok(Some(id))
            }
        }
    }

    /// 首次启动时从现有提示词文件自动导入（如果存在）
    /// 返回导入的数量
    pub fn import_from_file_on_first_launch(
        state: &AppState,
        app: impl Into<PromptApp>,
    ) -> Result<usize, AppError> {
        let app: PromptApp = app.into();
        let _guard = if !app.is_codex() {
            Some(futures::executor::block_on(
                state.proxy_service.lock_switch_for_app(app.as_str()),
            ))
        } else {
            None
        };
        // 幂等性保护：该应用已有提示词则跳过
        let existing = state.db.get_prompts(app.as_str())?;
        if !existing.is_empty() {
            return Ok(0);
        }

        let file_path = app.file_path()?;

        // 检查文件是否存在
        if !file_path.exists() {
            return Ok(0);
        }

        // 读取文件内容
        let content = match read_to_string_limited(&file_path, MAX_CONFIG_FILE_BYTES) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("读取提示词文件失败: {file_path:?}, 错误: {e}");
                return Ok(0);
            }
        };

        // 检查内容是否为空
        if content.trim().is_empty() {
            return Ok(0);
        }

        app.validate_content(&content, true)?;
        log::info!("发现提示词文件，自动导入: {file_path:?}");

        // 创建提示词对象
        let timestamp = get_unix_timestamp()?;
        let id = format!("auto-imported-{timestamp}");
        let prompt = Prompt {
            template_id: None,
            category_id: None,
            id: id.clone(),
            name: format!(
                "Auto-imported Prompt {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M")
            ),
            content,
            description: Some("Automatically imported on first launch".to_string()),
            enabled: true, // 首次导入时自动启用
            created_at: Some(timestamp),
            updated_at: Some(timestamp),
        };

        // 保存到数据库
        state.db.save_prompt(app.as_str(), &prompt)?;

        log::info!("自动导入完成: {}", app.as_str());
        Ok(1)
    }
}

fn check_prompt_baseline(
    prompts: &IndexMap<String, Prompt>,
    id: &str,
    expected: Option<&Prompt>,
) -> Result<(), AppError> {
    if expected.is_some_and(|expected| prompts.get(id) != Some(expected)) {
        return Err(AppError::InvalidInput(
            "这条提示词已更新或被删除，请重新打开后编辑。当前草稿尚未保存。".into(),
        ));
    }
    Ok(())
}

/// Called under the per-app lock. Persist a unique original before touching
/// the file, so it survives even an external-write conflict during rollback.
/// A failed operation may leave this inactive recovery copy, never new active state.
fn apply_non_codex_prompts(
    state: &AppState,
    app: &PromptApp,
    before: &IndexMap<String, Prompt>,
    mut next: IndexMap<String, Prompt>,
    force_write: bool,
) -> Result<(), AppError> {
    let mut before = before.clone();
    let previous = before
        .values()
        .find(|p| p.enabled)
        .map(|p| p.content.as_str());
    let current = next
        .values()
        .find(|p| p.enabled)
        .map(|p| p.content.as_str());
    let mut changes = crate::config::cas::Changeset::new();
    // Metadata-only changes never overwrite external file edits.
    if force_write || previous != current {
        if let Some(body) = current {
            app.validate_content(body, true)?;
        }
        let content = current.unwrap_or("").to_owned();
        let snapshot = crate::config::cas::FileSnapshot::read(app.file_path()?)?;
        let live = std::str::from_utf8(snapshot.contents().unwrap_or_default())
            .map_err(|_| AppError::InvalidInput("提示词文件必须为 UTF-8。".into()))?;
        let already_preserved = next
            .values()
            .any(|p| p.content == live && before.get(&p.id).is_some_and(|old| old.content == live));
        if !live.is_empty() && live != content && !already_preserved {
            let timestamp = get_unix_timestamp()?;
            let id = format!("backup-{}", uuid::Uuid::new_v4());
            let backup = Prompt {
                id: id.clone(),
                template_id: None,
                category_id: None,
                name: format!(
                    "原始提示词 {}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M")
                ),
                content: live.to_owned(),
                description: Some("整文件修改前自动保留的原始内容".into()),
                enabled: false,
                created_at: Some(timestamp),
                updated_at: Some(timestamp),
            };
            // This insert is intentionally durable even if the later file/DB
            // operation fails. Include it in the final transaction's CAS baseline.
            state.db.save_prompt(app.as_str(), &backup)?;
            before.insert(id.clone(), backup.clone());
            next.insert(id, backup);
        }
        if snapshot.contents().is_some() || !content.is_empty() {
            changes.write(snapshot, content.into_bytes())?;
        }
    }
    commit_non_codex_prompt_changes(state, app, &before, &next, changes)
}

/// Whole-file clients use the existing per-app switch lock and file CAS rules.
/// Commit all library changes atomically; only restore our own file version on failure.
fn commit_non_codex_prompt_changes(
    state: &AppState,
    app: &PromptApp,
    before: &IndexMap<String, Prompt>,
    next: &IndexMap<String, Prompt>,
    changes: crate::config::cas::Changeset,
) -> Result<(), AppError> {
    assert!(!app.is_codex());
    let applied = changes.commit()?;
    if let Err(error) = persist_non_codex_prompts(&state.db, app.as_str(), before, next) {
        if let Err(rollback) = applied.rollback() {
            return Err(AppError::Message(format!(
                "提示词数据库提交失败: {error}; 生效文件恢复失败: {rollback}。数据库未提交，请检查生效文件后重试。"
            )));
        }
        return Err(error);
    }
    Ok(())
}

// Kept local to this service: unlike Codex this writer does not change prompt ownership.
fn persist_non_codex_prompts(
    db: &crate::database::Database,
    app: &str,
    before: &IndexMap<String, Prompt>,
    next: &IndexMap<String, Prompt>,
) -> Result<(), AppError> {
    use rusqlite::params;
    let mut conn = crate::database::lock_conn!(db.conn);
    let tx = conn
        .transaction()
        .map_err(|error| AppError::Database(error.to_string()))?;
    let write = (|| -> Result<(), rusqlite::Error> {
        // CAS includes all fields visible to this writer, so bypassing our operation
        // lock (e.g. a concurrent import) cannot be overwritten by a stale snapshot.
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM prompts WHERE app_type = ?1",
            [app],
            |row| row.get(0),
        )?;
        if count != before.len() as i64 {
            return Err(rusqlite::Error::StatementChangedRows(0));
        }
        for old in before.values() {
            let matches: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM prompts WHERE app_type = ?1 AND id = ?2 AND name IS ?3
                 AND content IS ?4 AND description IS ?5 AND enabled IS ?6 AND created_at IS ?7
                 AND updated_at IS ?8 AND template_id IS ?9 AND category_id IS ?10)",
                params![
                    app,
                    old.id,
                    old.name,
                    old.content,
                    old.description,
                    old.enabled,
                    old.created_at,
                    old.updated_at,
                    old.template_id,
                    old.category_id
                ],
                |row| row.get(0),
            )?;
            if !matches {
                return Err(rusqlite::Error::StatementChangedRows(0));
            }
        }
        for prompt in next
            .values()
            .filter(|value| before.get(&value.id) != Some(*value))
        {
            tx.execute(
                "INSERT INTO prompts (id, app_type, name, content, description, enabled, created_at, updated_at, template_id, category_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id, app_type) DO UPDATE SET name=excluded.name, content=excluded.content,
                 description=excluded.description, enabled=excluded.enabled, created_at=excluded.created_at,
                 updated_at=excluded.updated_at, template_id=COALESCE(excluded.template_id, prompts.template_id), category_id=excluded.category_id",
                params![prompt.id, app, prompt.name, prompt.content, prompt.description, prompt.enabled, prompt.created_at, prompt.updated_at, prompt.template_id, prompt.category_id],
            )?;
        }
        Ok(())
    })();
    write.map_err(|error| {
        AppError::Database(format!("提示词保存失败或记录已变化，请刷新后重试: {error}"))
    })?;
    tx.commit()
        .map_err(|error| AppError::Database(error.to_string()))
}

fn active_content(prompts: &IndexMap<String, Prompt>) -> Result<String, AppError> {
    let mut active: Vec<_> = prompts.values().filter(|prompt| prompt.enabled).collect();
    let total = active.iter().fold(0usize, |total, prompt| {
        total.saturating_add(prompt.content.len()).saturating_add(2)
    });
    if total as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(AppError::InvalidInput(
            "生效提示词合计超过大小上限。".into(),
        ));
    }
    active.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    Ok(active
        .into_iter()
        .map(|prompt| prompt.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// Plan library reconciliation under the caller's Codex switch lock. Never infer
/// ownership of unmarked or foreign text, and never overwrite saved templates.
pub(crate) fn prompts_after_restore(
    before: &IndexMap<String, Prompt>,
    bytes: &[u8],
) -> Result<IndexMap<String, Prompt>, AppError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| AppError::InvalidInput("备份中的 AGENTS.md 必须为 UTF-8。".into()))?;
    let body = crate::managed_prompts::owned_body(text)?;
    if body.is_some() {
        let current = active_content(before)?;
        if !current.trim().is_empty()
            && crate::managed_prompts::project(text, Some(&current), None)
                .is_ok_and(|projected| projected == text)
        {
            return Ok(before.clone());
        }
    }
    let mut next = before.clone();
    for prompt in next.values_mut() {
        prompt.enabled = false;
    }
    if let Some(body) = body {
        // A restored aggregate may not correspond to any surviving template.
        // Keep it explicit as a recovered entry rather than guessing old IDs.
        let id = format!("restored-{}", uuid::Uuid::new_v4());
        let timestamp = get_unix_timestamp()?;
        next.insert(
            id.clone(),
            Prompt {
                template_id: None,
                category_id: None,
                id,
                name: "从 Live 备份恢复的提示词".into(),
                content: body.to_string(),
                description: Some("恢复的 Chimera 受管区块；原模板保留且已禁用".into()),
                enabled: true,
                created_at: Some(timestamp),
                updated_at: Some(timestamp),
            },
        );
    }
    Ok(next)
}

/// The only Codex prompt projection path; kept separate from whole-file clients.
/// File work happens outside the DB mutex; the short final transaction verifies
/// observed rows, and any DB failure rolls back the file with the same CAS rules.
fn update_codex_prompts(
    state: &AppState,
    update: impl FnOnce(&mut IndexMap<String, Prompt>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let _guard = futures::executor::block_on(state.proxy_service.lock_switch_for_app("codex"));
    let before = state.db.get_prompts("codex")?;
    let mut next = before.clone();
    update(&mut next)?;
    let previous_content = active_content(&before)?;
    let content = active_content(&next)?;
    if next
        .values()
        .any(|prompt| prompt.enabled && prompt.content.trim().is_empty())
    {
        return Err(AppError::InvalidInput("启用的提示词不能为空。".into()));
    }
    // Saving/importing an inactive row must never touch a hand-written file.
    if previous_content == content {
        return state.db.commit_codex_prompts(&before, &next, false);
    }
    ensure_codex_prompt_writable(state)?;
    let snapshot = read_codex_snapshot(&prompt_file_path(&AppType::Codex)?)?;
    let legacy_hash = state.db.codex_legacy_prompt_hash()?;
    let body = next
        .values()
        .any(|prompt| prompt.enabled)
        .then_some(content.as_str());
    // Validate before creating a backup. The subsequent plan uses this same snapshot.
    let existing = snapshot_text(&snapshot)?;
    // Hand edits inside our block are only discarded through an explicit
    // `resolve_codex_file(Rewrite)`, never as a side effect of a toggle.
    let previous = before
        .values()
        .any(|prompt| prompt.enabled)
        .then_some(previous_content.as_str());
    if crate::managed_prompts::block_edited(existing, previous)? {
        return Err(edited_error());
    }
    crate::managed_prompts::project(existing, body, legacy_hash)?;
    super::live_backup::create_prompt_backup(&state.db, &snapshot)?;
    commit_prompt_changes(
        state,
        &before,
        &next,
        crate::managed_prompts::plan(snapshot, body, legacy_hash)?,
    )
}

fn ensure_codex_prompt_writable(state: &AppState) -> Result<(), AppError> {
    if futures::executor::block_on(state.db.get_live_backup("codex"))
        .map_err(|_| AppError::Message("无法检查代理接管状态。".into()))?
        .is_some()
        || state
            .proxy_service
            .detect_takeover_in_live_config_for_app(&AppType::Codex)
    {
        return Err(AppError::InvalidInput(
            "请先关闭 Codex 代理接管，再修改生效提示词。".into(),
        ));
    }
    Ok(())
}

fn commit_prompt_changes(
    state: &AppState,
    before: &IndexMap<String, Prompt>,
    next: &IndexMap<String, Prompt>,
    changes: crate::config::cas::Changeset,
) -> Result<(), AppError> {
    let applied = changes.commit()?;
    if let Err(error) = state.db.commit_codex_prompts(before, next, true) {
        if applied.rollback().is_err() {
            return Err(AppError::Message(
                "提示词保存失败且文件已被外部修改，无法自动回滚；请检查 Live 备份。".into(),
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod managed_tests {
    use super::*;
    use crate::database::Database;
    use crate::services::live_backup::{self, tests::TempHome};
    use serial_test::serial;
    use std::{fs, sync::Arc};

    fn prompt(id: &str, content: &str, enabled: bool) -> Prompt {
        Prompt {
            template_id: None,
            category_id: None,
            id: id.into(),
            name: id.into(),
            content: content.into(),
            description: None,
            enabled,
            created_at: Some(1),
            updated_at: Some(1),
        }
    }
    fn setup() -> (TempHome, AppState, std::path::PathBuf) {
        let home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let path = prompt_file_path(&AppType::Codex).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        (home, state, path)
    }

    #[test]
    #[serial]
    fn invalid_template_metadata_does_not_write_library_or_live_file() {
        let (_home, state, path) = setup();
        for id in [
            String::new(),
            "x".repeat(129),
            "../template".into(),
            "bad\nname".into(),
        ] {
            let mut value = prompt("copy", "Rules", false);
            value.template_id = Some(id);
            assert!(PromptService::upsert_prompt(&state, AppType::Codex, "copy", value).is_err());
            assert!(state.db.get_prompts("codex").unwrap().is_empty());
            assert!(!path.exists());
        }
    }

    #[test]
    #[serial]
    fn foreign_takeover_preserves_original_rows_and_rejects_stale_confirmation() {
        let (_home, state, path) = setup();
        let source = "User  \n<!-- CODEX-X:INSTRUCTIONS:BEGIN -->\nForeign\n<!-- CODEX-X:INSTRUCTIONS:END -->\nTail";
        fs::write(&path, source).unwrap();
        state
            .db
            .save_prompt("codex", &prompt("old", "Old rules", true))
            .unwrap();
        assert!(PromptService::adopt_foreign_codex(&state, "stale").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        assert!(live_backup::list_backups(&AppType::Codex)
            .unwrap()
            .is_empty());
        let id = PromptService::adopt_foreign_codex(&state, source).unwrap();
        let rows = state.db.get_prompts("codex").unwrap();
        assert!(!rows["old"].enabled);
        assert_eq!(rows["old"].content, "Old rules");
        assert!(rows[&id].enabled);
        assert_eq!(rows[&id].content, "Foreign\n");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            source.replace("CODEX-X:", "CHIMERA:")
        );
        assert_eq!(live_backup::list_backups(&AppType::Codex).unwrap().len(), 1);
        assert!(PromptService::adopt_foreign_codex(&state, source).is_err());
        assert_eq!(state.db.get_prompts("codex").unwrap().len(), 2);
    }

    #[test]
    #[serial]
    fn foreign_takeover_database_failure_rolls_back_original_markers() {
        let (_home, state, path) = setup();
        let source =
            "<!-- CODEX-X:INSTRUCTIONS:BEGIN -->\nForeign\n<!-- CODEX-X:INSTRUCTIONS:END -->";
        fs::write(&path, source).unwrap();
        state.db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_adoption BEFORE INSERT ON prompts BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
        ).unwrap();
        assert!(PromptService::adopt_foreign_codex(&state, source).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        assert!(state.db.get_prompts("codex").unwrap().is_empty());
    }

    #[test]
    #[serial]
    fn inactive_save_preserves_user_file_and_activation_only_owns_one_block() {
        let (_home, state, path) = setup();
        let user = "User-owned rules  \n";
        fs::write(&path, user).unwrap();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", false),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), user);
        PromptService::enable_prompt(&state, AppType::Codex, "a").unwrap();
        let live = fs::read_to_string(&path).unwrap();
        assert!(live.starts_with(user));
        assert_eq!(live.matches(crate::managed_prompts::BEGIN).count(), 1);
        let backups = live_backup::list_backups(&AppType::Codex).unwrap();
        assert!(backups.iter().any(|backup| backup.reason
            == live_backup::LiveBackupReason::PrePrompt
            && backup.files == vec![path.display().to_string()]));
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", false),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), user);
        assert!(!state.db.get_prompts("codex").unwrap()["a"].enabled);
    }

    #[test]
    #[serial]
    fn legacy_activation_adopts_only_a_matching_whole_file() {
        let (_home, state, path) = setup();
        state
            .db
            .save_prompt("codex", &prompt("old", "Legacy", true))
            .unwrap();
        state
            .db
            .save_prompt("codex", &prompt("new", "Replacement", false))
            .unwrap();
        fs::write(&path, "External edit").unwrap();
        assert!(PromptService::enable_prompt(&state, AppType::Codex, "new").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "External edit");
        assert!(state.db.get_prompts("codex").unwrap()["old"].enabled);
        fs::write(&path, "Legacy").unwrap();
        PromptService::enable_prompt(&state, AppType::Codex, "new").unwrap();
        let live = fs::read_to_string(&path).unwrap();
        assert!(!live.contains("Legacy"));
        assert!(live.contains("Replacement"));
        assert!(state.db.codex_legacy_prompt_hash().unwrap().is_none());
    }

    #[test]
    #[serial]
    fn database_failure_rolls_file_back_and_does_not_change_enabled_state() {
        let (_home, state, path) = setup();
        fs::write(&path, "User rules\n").unwrap();
        PromptService::upsert_prompt(&state, AppType::Codex, "a", prompt("a", "Managed", false))
            .unwrap();
        state.db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_prompt BEFORE UPDATE ON prompts BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
        ).unwrap();
        assert!(PromptService::enable_prompt(&state, AppType::Codex, "a").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "User rules\n");
        assert!(!state.db.get_prompts("codex").unwrap()["a"].enabled);
    }

    #[test]
    #[serial]
    fn concurrent_library_update_is_not_overwritten() {
        let (_home, state, _path) = setup();
        let observed = state.db.get_prompts("codex").unwrap();
        state
            .db
            .save_prompt("codex", &prompt("external", "New library entry", false))
            .unwrap();
        assert!(state
            .db
            .commit_codex_prompts(&observed, &observed, false)
            .is_err());
        assert!(state
            .db
            .get_prompts("codex")
            .unwrap()
            .contains_key("external"));
    }

    #[test]
    #[serial]
    fn prompt_backup_uses_observed_bytes_not_a_later_read() {
        use base64::Engine;
        let (_home, state, path) = setup();
        fs::write(&path, "Observed bytes").unwrap();
        let snapshot = crate::config::cas::FileSnapshot::read(&path).unwrap();
        fs::write(&path, "Later external edit").unwrap();
        let backup = live_backup::create_prompt_backup(&state.db, &snapshot)
            .unwrap()
            .unwrap();
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(backup.path).unwrap()).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(record["files"][0]["contents"].as_str().unwrap())
            .unwrap();
        assert_eq!(bytes, b"Observed bytes");
        assert_eq!(fs::read_to_string(path).unwrap(), "Later external edit");
    }

    #[test]
    #[serial]
    fn deletion_only_removes_disabled_entries_and_never_changes_live_file() {
        let (_home, state, path) = setup();
        fs::write(&path, "User rules").unwrap();
        PromptService::upsert_prompt(&state, AppType::Codex, "a", prompt("a", "Managed", true))
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(PromptService::delete_prompt(&state, AppType::Codex, "a").is_err());
        // The DAO also rejects enabled rows even when callers bypass the service check.
        assert!(state.db.delete_prompt("codex", "a").is_err());
        assert!(state.db.get_prompts("codex").unwrap().contains_key("a"));
        assert_eq!(fs::read(&path).unwrap(), before);
        PromptService::upsert_prompt(&state, AppType::Codex, "b", prompt("b", "Inactive", false))
            .unwrap();
        PromptService::delete_prompt(&state, AppType::Codex, "b").unwrap();
        assert!(!state.db.get_prompts("codex").unwrap().contains_key("b"));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(PromptService::delete_prompt(&state, AppType::Codex, "b").is_err());
    }

    #[test]
    #[serial]
    fn markdown_import_preserves_bytes_without_changing_live_file() {
        let (_home, state, live) = setup();
        fs::write(&live, "User-owned live content").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("rules.MD");
        let body = "# Rules\r\n  Preserve whitespace  \r\n";
        fs::write(&source, body).unwrap();
        let id = PromptService::import_markdown_file(&state, AppType::Codex, &source).unwrap();
        let prompts = state.db.get_prompts("codex").unwrap();
        assert_eq!(prompts[&id].name, "rules");
        assert_eq!(prompts[&id].content, body);
        assert!(!prompts[&id].enabled);
        assert_eq!(fs::read_to_string(live).unwrap(), "User-owned live content");
    }

    #[test]
    #[serial]
    fn markdown_import_rejects_invalid_sources_without_persisting() {
        let (_home, state, live) = setup();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("rules.md");
        for content in [
            "   ",
            "<!-- CODEX-X:INSTRUCTIONS:BEGIN -->",
            "<!-- CHIMERA:INSTRUCTIONS:END -->",
        ] {
            fs::write(&source, content).unwrap();
            assert!(PromptService::import_markdown_file(&state, AppType::Codex, &source).is_err());
        }
        fs::write(&source, [0xff, 0xfe]).unwrap();
        assert!(PromptService::import_markdown_file(&state, AppType::Codex, &source).is_err());
        assert!(PromptService::import_markdown_file(
            &state,
            AppType::Codex,
            std::path::Path::new("relative.md")
        )
        .is_err());
        let wrong_extension = directory.path().join("rules.txt");
        fs::write(&wrong_extension, "Valid text").unwrap();
        assert!(
            PromptService::import_markdown_file(&state, AppType::Codex, &wrong_extension).is_err()
        );
        assert!(state.db.get_prompts("codex").unwrap().is_empty());
        assert!(!live.exists());
    }

    #[test]
    #[serial]
    fn markdown_import_rejects_oversized_file_without_persisting() {
        let (_home, state, live) = setup();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("oversized.md");
        fs::File::create(&source)
            .unwrap()
            .set_len(MAX_CONFIG_FILE_BYTES + 1)
            .unwrap();
        assert!(PromptService::import_markdown_file(&state, AppType::Codex, &source).is_err());
        assert!(state.db.get_prompts("codex").unwrap().is_empty());
        assert!(!live.exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn markdown_import_rejects_symlinks_without_persisting() {
        let (_home, state, live) = setup();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.md");
        let link = directory.path().join("link.md");
        fs::write(&source, "Content").unwrap();
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(PromptService::import_markdown_file(&state, AppType::Codex, &link).is_err());
        assert!(state.db.get_prompts("codex").unwrap().is_empty());
        assert!(!live.exists());
    }

    #[test]
    #[serial]
    fn repeated_imports_keep_distinct_disabled_entries_and_leave_live_file_unchanged() {
        let (_home, state, path) = setup();
        fs::write(&path, "First imported content").unwrap();
        let first = PromptService::import_from_file(&state, AppType::Codex).unwrap();
        fs::write(&path, "Second imported content").unwrap();
        let second = PromptService::import_from_file(&state, AppType::Codex).unwrap();
        assert_ne!(first, second);
        let prompts = state.db.get_prompts("codex").unwrap();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[&first].content, "First imported content");
        assert_eq!(prompts[&second].content, "Second imported content");
        assert!(prompts.values().all(|prompt| !prompt.enabled));
        assert_eq!(fs::read_to_string(path).unwrap(), "Second imported content");
    }

    #[test]
    #[serial]
    fn invalid_id_and_empty_enabled_content_do_not_touch_disk_or_database() {
        let (_home, state, path) = setup();
        assert!(PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "wrong",
            prompt("a", "Managed", true)
        )
        .is_err());
        assert!(
            PromptService::upsert_prompt(&state, AppType::Codex, "a", prompt("a", "", true))
                .is_err()
        );
        assert!(!path.exists());
        assert!(state.db.get_prompts("codex").unwrap().is_empty());
    }

    fn status(state: &AppState) -> CodexPromptState {
        PromptService::codex_status(state).unwrap().state
    }

    fn code_of(error: AppError) -> &'static str {
        match error {
            AppError::Localized { key, .. } => key,
            other => panic!("expected a coded error, got {other}"),
        }
    }

    #[test]
    #[serial]
    fn status_in_sync_reports_the_written_entries() {
        let (_home, state, path) = setup();
        assert_eq!(status(&state), CodexPromptState::InSync);
        fs::write(&path, "User rules\n").unwrap();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", true),
        )
        .unwrap();
        let report = PromptService::codex_status(&state).unwrap();
        assert_eq!(report.state, CodexPromptState::InSync);
        assert_eq!(report.enabled_count, 1);
        assert_eq!(report.managed_bytes, Some("Managed rules".len() as u64));
    }

    #[test]
    #[serial]
    fn status_missing_when_the_block_is_removed_and_rewrite_restores_it() {
        let (_home, state, path) = setup();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", true),
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(status(&state), CodexPromptState::Missing);
        fs::write(&path, "User rules only\n").unwrap();
        assert_eq!(status(&state), CodexPromptState::Missing);
        assert_eq!(
            PromptService::resolve_codex_file(&state, CodexPromptResolution::Rewrite).unwrap(),
            None
        );
        let live = fs::read_to_string(&path).unwrap();
        assert!(live.starts_with("User rules only\n"));
        assert!(live.contains("Managed rules"));
        assert_eq!(status(&state), CodexPromptState::InSync);
    }

    #[test]
    #[serial]
    fn status_edited_blocks_silent_overwrites_until_the_edits_are_kept() {
        let (_home, state, path) = setup();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", true),
        )
        .unwrap();
        PromptService::upsert_prompt(&state, AppType::Codex, "b", prompt("b", "Other", false))
            .unwrap();
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("Managed rules", "Hand-tuned rules");
        fs::write(&path, &edited).unwrap();
        assert_eq!(status(&state), CodexPromptState::Edited);
        let error =
            PromptService::set_prompt_enabled(&state, AppType::Codex, "b", true).unwrap_err();
        assert_eq!(code_of(error), "prompt.managed.edited");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(!state.db.get_prompts("codex").unwrap()["b"].enabled);

        let kept = PromptService::resolve_codex_file(&state, CodexPromptResolution::KeepEdits)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        let rows = state.db.get_prompts("codex").unwrap();
        assert!(!rows["a"].enabled);
        assert!(rows[&kept].enabled);
        assert_eq!(rows[&kept].content, "Hand-tuned rules\n");
        assert_eq!(status(&state), CodexPromptState::InSync);
        PromptService::set_prompt_enabled(&state, AppType::Codex, "b", true).unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("Hand-tuned rules"));
    }

    #[test]
    #[serial]
    fn rewrite_replaces_a_hand_edited_block_only_after_a_backup() {
        let (_home, state, path) = setup();
        fs::write(&path, "User rules\n").unwrap();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", true),
        )
        .unwrap();
        let synced = fs::read_to_string(&path).unwrap();
        fs::write(&path, synced.replace("Managed rules", "Hand edit")).unwrap();
        let backups = live_backup::list_backups(&AppType::Codex).unwrap().len();
        PromptService::resolve_codex_file(&state, CodexPromptResolution::Rewrite).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), synced);
        assert_eq!(
            live_backup::list_backups(&AppType::Codex).unwrap().len(),
            backups + 1
        );
        assert_eq!(status(&state), CodexPromptState::InSync);
    }

    #[test]
    #[serial]
    fn status_malformed_when_markers_are_broken() {
        let (_home, state, path) = setup();
        state
            .db
            .save_prompt("codex", &prompt("a", "Managed", false))
            .unwrap();
        let broken = format!("User\n{}\nDangling\n", crate::managed_prompts::BEGIN);
        fs::write(&path, &broken).unwrap();
        assert_eq!(status(&state), CodexPromptState::Malformed);
        let error =
            PromptService::set_prompt_enabled(&state, AppType::Codex, "a", true).unwrap_err();
        assert_eq!(code_of(error), "prompt.managed.unbalanced");
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    #[serial]
    fn status_foreign_when_only_another_tools_block_exists() {
        let (_home, state, path) = setup();
        fs::write(
            &path,
            "<!-- CODEX-X:INSTRUCTIONS:BEGIN -->\nForeign\n<!-- CODEX-X:INSTRUCTIONS:END -->\n",
        )
        .unwrap();
        assert_eq!(status(&state), CodexPromptState::Foreign);
    }

    #[test]
    #[serial]
    fn status_overridden_follows_the_codex_override_rule() {
        let (_home, state, path) = setup();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "a",
            prompt("a", "Managed rules", true),
        )
        .unwrap();
        let override_path = crate::prompt_files::codex_override_file_path().unwrap();
        // Codex trims the override and falls back to AGENTS.md when it is blank.
        fs::write(&override_path, " \r\n\t").unwrap();
        assert_eq!(status(&state), CodexPromptState::InSync);
        fs::write(&override_path, "Override rules").unwrap();
        let report = PromptService::codex_status(&state).unwrap();
        assert_eq!(report.state, CodexPromptState::Overridden);
        assert_eq!(report.managed_bytes, None);
        fs::remove_file(&override_path).unwrap();
        fs::create_dir(&override_path).unwrap();
        assert_eq!(status(&state), CodexPromptState::InSync);
        assert!(fs::read_to_string(&path).unwrap().contains("Managed rules"));
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn status_linked_and_writes_refuse_link_files() {
        let (_home, state, path) = setup();
        let target = path.with_file_name("dotfiles-agents.md");
        fs::write(&target, "Linked rules\n").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        state
            .db
            .save_prompt("codex", &prompt("a", "Managed", false))
            .unwrap();
        assert_eq!(status(&state), CodexPromptState::Linked);
        let error = PromptService::get_current_file_content(AppType::Codex).unwrap_err();
        assert_eq!(code_of(error), "prompt.file.linked");
        let error =
            PromptService::set_prompt_enabled(&state, AppType::Codex, "a", true).unwrap_err();
        assert_eq!(code_of(error), "prompt.file.linked");
        assert_eq!(fs::read_to_string(&target).unwrap(), "Linked rules\n");
        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    #[serial]
    fn status_unreadable_when_agents_md_is_not_a_regular_file() {
        let (_home, state, path) = setup();
        fs::create_dir(&path).unwrap();
        assert_eq!(status(&state), CodexPromptState::Unreadable);
        let error = PromptService::get_current_file_content(AppType::Codex).unwrap_err();
        assert_eq!(code_of(error), "prompt.file.unreadable");
    }
}

#[cfg(test)]
mod audit_a03_tests {
    use super::*;
    use crate::config::cas::{Changeset, FileSnapshot};
    use crate::database::Database;
    use crate::services::live_backup::tests::TempHome;
    use serial_test::serial;
    use std::{fs, path::PathBuf, sync::Arc};

    fn prompt(id: &str, content: &str, enabled: bool) -> Prompt {
        Prompt {
            id: id.into(),
            name: id.into(),
            content: content.into(),
            description: None,
            enabled,
            template_id: None,
            category_id: None,
            created_at: Some(1),
            updated_at: Some(1),
        }
    }

    fn setup(app: &AppType) -> (TempHome, AppState, PathBuf) {
        let home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let path = prompt_file_path(app).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        (home, state, path)
    }

    #[test]
    #[serial]
    fn pi_and_omp_prompts_write_their_agents_md() {
        for app in [PromptApp::Tool(AppType::Pi), PromptApp::Omp] {
            let _home = TempHome::new();
            crate::settings::reload_settings().unwrap();
            let state = AppState::new(Arc::new(Database::memory().unwrap()));
            let path = app.file_path().unwrap();
            assert_eq!(path.file_name().unwrap(), "AGENTS.md");
            PromptService::upsert_prompt(
                &state,
                app.clone(),
                "rules",
                prompt("rules", "Be brief.", false),
            )
            .unwrap();
            assert!(!path.exists(), "an inactive prompt writes nothing");
            PromptService::enable_prompt(&state, app.clone(), "rules").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "Be brief.");
            assert!(state.db.get_prompts(app.as_str()).unwrap()["rules"].enabled);
            assert_eq!(
                PromptService::get_current_file_content(app.clone())
                    .unwrap()
                    .as_deref(),
                Some("Be brief.")
            );
        }
    }

    #[test]
    #[serial]
    fn category_only_edits_never_touch_live_instructions() {
        for app in [AppType::Codex, AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            state.db.get_prompt_categories(app.as_str()).unwrap();
            let mut value = prompt("rules", "saved", true);
            state.db.save_prompt(app.as_str(), &value).unwrap();
            fs::write(&path, b"external edits\r\n").unwrap();
            value.category_id = Some("writing".into());
            PromptService::upsert_prompt(&state, app.clone(), "rules", value.clone()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"external edits\r\n");
            assert_eq!(state.db.get_prompts(app.as_str()).unwrap()["rules"], value);
            value.category_id = None;
            PromptService::upsert_prompt(&state, app.clone(), "rules", value.clone()).unwrap();
            assert_eq!(state.db.get_prompts(app.as_str()).unwrap()["rules"], value);
            value.category_id = Some("missing".into());
            assert!(PromptService::upsert_prompt(&state, app.clone(), "rules", value).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"external edits\r\n");
        }
    }

    #[test]
    #[serial]
    fn live_file_failure_preserves_enabled_body_and_flags() {
        for app in [AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            state
                .db
                .save_prompt(app.as_str(), &prompt("old", "saved", true))
                .unwrap();
            let before = state.db.get_prompts(app.as_str()).unwrap();
            // Portable file fault, without permissions or any user configuration.
            fs::create_dir(&path).unwrap();
            for enabled in [true, false] {
                assert!(PromptService::upsert_prompt(
                    &state,
                    app.clone(),
                    "old",
                    prompt("old", "edited", enabled)
                )
                .is_err());
                assert_eq!(state.db.get_prompts(app.as_str()).unwrap(), before);
                assert!(path.is_dir());
            }
        }
    }

    #[test]
    #[serial]
    fn database_failure_rolls_back_file_and_every_enabled_flag() {
        let (_home, state, path) = setup(&AppType::Claude);
        state
            .db
            .save_prompt("claude", &prompt("old", "saved", true))
            .unwrap();
        state
            .db
            .save_prompt("claude", &prompt("new", "replacement", false))
            .unwrap();
        fs::write(&path, b"local edits\r\n").unwrap();
        let before = state.db.get_prompts("claude").unwrap();
        state.db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_new BEFORE UPDATE ON prompts WHEN NEW.id = 'new' BEGIN SELECT RAISE(ABORT, 'injected'); END;"
        ).unwrap();
        assert!(PromptService::enable_prompt(&state, AppType::Claude, "new").is_err());
        let after = state.db.get_prompts("claude").unwrap();
        for (id, original) in &before {
            assert_eq!(&after[id], original);
        }
        assert_eq!(after.len(), before.len() + 1);
        assert!(after
            .values()
            .any(|p| !p.enabled && p.content == "local edits\r\n"));
        assert_eq!(fs::read(&path).unwrap(), b"local edits\r\n");
        assert!(PromptService::upsert_prompt(
            &state,
            AppType::Claude,
            "new",
            prompt("new", "edited", true)
        )
        .is_err());
        let after = state.db.get_prompts("claude").unwrap();
        for (id, original) in &before {
            assert_eq!(&after[id], original);
        }
        assert_eq!(after.len(), before.len() + 1);
        assert!(after
            .values()
            .any(|p| !p.enabled && p.content == "local edits\r\n"));
        assert_eq!(fs::read(&path).unwrap(), b"local edits\r\n");
    }

    #[test]
    #[serial]
    fn failed_insert_restores_missing_live_file() {
        let (_home, state, path) = setup(&AppType::Gemini);
        state.db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_insert BEFORE INSERT ON prompts BEGIN SELECT RAISE(ABORT, 'injected'); END;"
        ).unwrap();
        assert!(PromptService::upsert_prompt(
            &state,
            AppType::Gemini,
            "new",
            prompt("new", "body", true)
        )
        .is_err());
        assert!(!path.exists());
        assert!(state.db.get_prompts("gemini").unwrap().is_empty());
    }

    #[test]
    #[serial]
    fn inactive_edit_and_enable_preserve_both_saved_and_live_versions() {
        let (_home, state, path) = setup(&AppType::Claude);
        state
            .db
            .save_prompt("claude", &prompt("old", "saved", true))
            .unwrap();
        fs::write(&path, "local edits").unwrap();
        PromptService::upsert_prompt(
            &state,
            AppType::Claude,
            "new",
            prompt("new", "replacement", false),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "local edits");
        PromptService::enable_prompt(&state, AppType::Claude, "new").unwrap();
        let rows = state.db.get_prompts("claude").unwrap();
        assert!(!rows["old"].enabled);
        assert_eq!(rows["old"].content, "saved");
        assert!(rows
            .values()
            .any(|p| !p.enabled && p.content == "local edits"));
        assert!(rows["new"].enabled);
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
        PromptService::upsert_prompt(
            &state,
            AppType::Claude,
            "new",
            prompt("new", "replacement", false),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert!(state
            .db
            .get_prompts("claude")
            .unwrap()
            .values()
            .all(|p| !p.enabled));
    }

    #[test]
    #[serial]
    fn stale_file_or_database_snapshot_cannot_overwrite_newer_edits() {
        let (_home, state, path) = setup(&AppType::Claude);
        state
            .db
            .save_prompt("claude", &prompt("old", "saved", true))
            .unwrap();
        let before = state.db.get_prompts("claude").unwrap();
        let mut next = before.clone();
        next.get_mut("old").unwrap().content = "replacement".into();
        fs::write(&path, "original").unwrap();
        let mut changes = Changeset::new();
        changes
            .write(FileSnapshot::read(&path).unwrap(), b"replacement".to_vec())
            .unwrap();
        fs::write(&path, "external edit").unwrap();
        assert!(commit_non_codex_prompt_changes(
            &state,
            &AppType::Claude.into(),
            &before,
            &next,
            changes
        )
        .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external edit");
        assert_eq!(state.db.get_prompts("claude").unwrap(), before);
        let mut changes = Changeset::new();
        changes
            .write(FileSnapshot::read(&path).unwrap(), b"replacement".to_vec())
            .unwrap();
        state
            .db
            .save_prompt("claude", &prompt("old", "newer DB", true))
            .unwrap();
        assert!(commit_non_codex_prompt_changes(
            &state,
            &AppType::Claude.into(),
            &before,
            &next,
            changes
        )
        .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external edit");
        assert_eq!(
            state.db.get_prompts("claude").unwrap()["old"].content,
            "newer DB"
        );
    }

    #[test]
    #[serial]
    fn checked_saves_reject_stale_and_deleted_drafts_before_file_changes() {
        for app in [AppType::Codex, AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            let baseline = prompt("rules", "opened body", true);
            let newer = prompt("rules", "newer body", true);
            state.db.save_prompt(app.as_str(), &newer).unwrap();
            fs::write(&path, b"external file\r\n").unwrap();
            let mut draft = baseline.clone();
            draft.name = "edited name".into();
            assert!(PromptService::upsert_prompt_checked(
                &state,
                app.clone(),
                "rules",
                draft.clone(),
                Some(baseline.clone())
            )
            .is_err());
            assert_eq!(state.db.get_prompts(app.as_str()).unwrap()["rules"], newer);
            assert_eq!(fs::read(&path).unwrap(), b"external file\r\n");
            state
                .db
                .conn
                .lock()
                .unwrap()
                .execute("DELETE FROM prompts WHERE app_type = ?1", [app.as_str()])
                .unwrap();
            assert!(PromptService::upsert_prompt_checked(
                &state,
                app.clone(),
                "rules",
                draft,
                Some(baseline)
            )
            .is_err());
            assert!(state.db.get_prompts(app.as_str()).unwrap().is_empty());
            assert_eq!(fs::read(&path).unwrap(), b"external file\r\n");
        }
    }

    #[test]
    #[serial]
    fn state_only_toggle_preserves_latest_codex_body_and_other_enabled_entries() {
        let (_home, state, path) = setup(&AppType::Codex);
        let latest = prompt("rules", "latest body", false);
        state.db.save_prompt("codex", &latest).unwrap();
        PromptService::upsert_prompt(
            &state,
            AppType::Codex,
            "other",
            prompt("other", "other body", true),
        )
        .unwrap();
        PromptService::set_prompt_enabled(&state, AppType::Codex, "rules", true).unwrap();
        let rows = state.db.get_prompts("codex").unwrap();
        assert_eq!(rows["rules"].content, latest.content);
        assert!(rows["rules"].enabled && rows["other"].enabled);
        let live = fs::read_to_string(&path).unwrap();
        assert!(live.contains("latest body") && live.contains("other body"));
    }

    #[test]
    #[serial]
    fn whole_file_edit_and_clear_keep_exact_originals_without_duplicates() {
        for app in [AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            state
                .db
                .save_prompt(app.as_str(), &prompt("rules", "saved", true))
                .unwrap();
            let original = "  external edits\r\n";
            fs::write(&path, original).unwrap();
            PromptService::upsert_prompt(
                &state,
                app.clone(),
                "rules",
                prompt("rules", "replacement", true),
            )
            .unwrap();
            let rows = state.db.get_prompts(app.as_str()).unwrap();
            assert!(rows.values().any(|p| !p.enabled && p.content == original));
            assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
            fs::write(&path, original).unwrap();
            PromptService::set_prompt_enabled(&state, app.clone(), "rules", false).unwrap();
            let rows = state.db.get_prompts(app.as_str()).unwrap();
            assert_eq!(rows.values().filter(|p| p.content == original).count(), 1);
            assert!(rows.values().all(|p| !p.enabled));
            assert_eq!(fs::read(&path).unwrap(), b"");
            PromptService::set_prompt_enabled(&state, app.clone(), "rules", true).unwrap();
            fs::write(&path, "new external body before clearing").unwrap();
            PromptService::set_prompt_enabled(&state, app.clone(), "rules", false).unwrap();
            assert!(state
                .db
                .get_prompts(app.as_str())
                .unwrap()
                .values()
                .any(|p| !p.enabled && p.content == "new external body before clearing"));
        }
    }

    #[test]
    #[serial]
    fn mcode_checks_utf8_bytes_before_any_import_save_or_reactivation() {
        let (home, state, path) = setup(&AppType::Mcode);
        assert!(path.starts_with(home.path()));
        let exact = format!("{}ab", "中".repeat(10_922));
        assert_eq!(exact.len(), 32_768);
        let large = format!("{exact}x");
        fs::write(&path, &large).unwrap();
        assert!(PromptService::import_from_file_on_first_launch(&state, AppType::Mcode).is_err());
        assert!(PromptService::import_from_file(&state, AppType::Mcode).is_err());
        assert!(PromptService::import_markdown_file(&state, AppType::Mcode, &path).is_err());
        for enabled in [false, true] {
            assert!(PromptService::upsert_prompt(
                &state,
                AppType::Mcode,
                "bad",
                prompt("bad", &large, enabled)
            )
            .is_err());
        }
        assert!(state.db.get_prompts("mcode").unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), large);
        fs::write(&path, "").unwrap();
        PromptService::upsert_prompt(&state, AppType::Mcode, "ok", prompt("ok", &exact, true))
            .unwrap();
        state
            .db
            .save_prompt("mcode", &prompt("legacy", &large, false))
            .unwrap();
        let before = state.db.get_prompts("mcode").unwrap();
        assert!(PromptService::enable_prompt(&state, AppType::Mcode, "legacy").is_err());
        assert_eq!(state.db.get_prompts("mcode").unwrap(), before);
        assert_eq!(fs::read_to_string(&path).unwrap(), exact);
        // Other tools keep their existing file-size budget.
        PromptService::upsert_prompt(&state, AppType::Pi, "large", prompt("large", &large, false))
            .unwrap();
    }

    #[test]
    #[serial]
    fn invalid_legacy_body_cannot_be_enabled_or_clear_the_live_file() {
        for app in [AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            for content in [
                "   ".to_string(),
                "x".repeat(MAX_CONFIG_FILE_BYTES as usize + 1),
            ] {
                state
                    .db
                    .save_prompt(app.as_str(), &prompt("invalid", &content, false))
                    .unwrap();
                fs::write(&path, "keep live").unwrap();
                let before = state.db.get_prompts(app.as_str()).unwrap();
                assert!(PromptService::enable_prompt(&state, app.clone(), "invalid").is_err());
                assert!(
                    PromptService::set_prompt_enabled(&state, app.clone(), "invalid", true)
                        .is_err()
                );
                assert_eq!(state.db.get_prompts(app.as_str()).unwrap(), before);
                assert_eq!(fs::read_to_string(&path).unwrap(), "keep live");
            }
        }
    }

    #[test]
    #[serial]
    fn original_backup_failure_aborts_before_edit_or_clear() {
        for enabled in [true, false] {
            let (_home, state, path) = setup(&AppType::Claude);
            state
                .db
                .save_prompt("claude", &prompt("rules", "saved", true))
                .unwrap();
            fs::write(&path, b"external original\r\n").unwrap();
            let before = state.db.get_prompts("claude").unwrap();
            state.db.conn.lock().unwrap().execute_batch(
                "CREATE TRIGGER reject_backup BEFORE INSERT ON prompts WHEN NEW.id LIKE 'backup-%' BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ).unwrap();
            assert!(PromptService::upsert_prompt(
                &state,
                AppType::Claude,
                "rules",
                prompt("rules", "replacement", enabled)
            )
            .is_err());
            assert_eq!(state.db.get_prompts("claude").unwrap(), before);
            assert_eq!(fs::read(&path).unwrap(), b"external original\r\n");
        }
    }

    #[test]
    #[serial]
    fn durable_original_survives_database_failure_and_external_rollback_conflict() {
        for app in [AppType::Claude, AppType::Gemini] {
            let (_home, state, path) = setup(&app);
            state
                .db
                .save_prompt(app.as_str(), &prompt("rules", "saved", true))
                .unwrap();
            fs::write(&path, b"unique original\r\n").unwrap();
            let target = path.clone();
            // The backup insert commits while the file is still original. Veto
            // the later user-edit commit and simulate an external file writer.
            state
                .db
                .conn
                .lock()
                .unwrap()
                .commit_hook(Some(move || {
                    if fs::read(&target).ok().as_deref() == Some(b"replacement".as_slice()) {
                        fs::write(&target, b"replacement\nexternal").unwrap();
                        true
                    } else {
                        false
                    }
                }))
                .unwrap();
            assert!(PromptService::upsert_prompt(
                &state,
                app.clone(),
                "rules",
                prompt("rules", "replacement", true)
            )
            .is_err());
            state
                .db
                .conn
                .lock()
                .unwrap()
                .commit_hook(None::<fn() -> bool>)
                .unwrap();
            let after = state.db.get_prompts(app.as_str()).unwrap();
            assert_eq!(after["rules"], prompt("rules", "saved", true));
            assert!(after
                .values()
                .any(|p| !p.enabled && p.content == "unique original\r\n"));
            assert_eq!(fs::read(&path).unwrap(), b"replacement\nexternal");
        }
    }
}
