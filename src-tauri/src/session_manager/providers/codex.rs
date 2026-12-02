use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::codex_config::{get_codex_config_dir, read_codex_config_text};
use crate::codex_state_db::{
    backup_sqlite_online, codex_sqlite_homes, codex_state_db_paths, log_dir_from_codex_config,
    CodexRuntimeDb, CODEX_STATE_DB_FILENAME,
};
use crate::error::AppError;
use crate::security_limits::{is_link_or_reparse_point, read_limited, MAX_CONFIG_FILE_BYTES};
use crate::session_manager::delete_backup::{
    available_space, backup_files, human_size, manifest_entries, new_generation_name,
    prune_session_delete_backups, write_manifest, BackedUpFile, RESTORE_STAGING_PREFIX,
};
use crate::session_manager::model::{EventKind, SessionBlock};
use crate::session_manager::{SessionDeleteResult, SessionMessage, SessionMeta};

use super::blocks::{large_text_block, summary_event_block};
use super::utils::{
    extract_message_text, extract_text, parse_timestamp_to_ms, path_basename, truncate_summary,
    JsonlSpan, TITLE_MAX_CHARS,
};

use super::codex_io::{
    open_lines, read_head_tail_lines, SessionLine, SessionLines, MAX_DECODED_BYTES,
};

const PROVIDER_ID: &str = "codex";
const CODEX_SESSION_INDEX_FILENAME: &str = "session_index.jsonl";
/// Codex's typed-prompt history, recalled with the ↑ key.
const CODEX_HISTORY_FILENAME: &str = "history.jsonl";
const ARCHIVED_SESSIONS_DIR: &str = "archived_sessions";
const VSCODE_CONTEXT_PREFIX: &str = "# Context from my IDE setup:";
const CODEX_REQUEST_MARKER: &str = "my request for codex";

/// Text one `load_messages` reply may carry. The reply is materialized for
/// IPC, so the budget bounds what is kept, not how large a rollout may be.
const MAX_RETAINED_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
/// A longer tool output is cut: the rest of the conversation is worth more
/// than one command's full log.
const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
/// Role of the entries that say what the reader left out.
const NOTICE_ROLE: &str = "notice";

/// The history is rewritten in memory under its lock; a larger file is left
/// for the user to clear rather than held twice in memory.
const MAX_HISTORY_REWRITE_BYTES: u64 = 64 * 1024 * 1024;
const HISTORY_IN_USE: &str = "Codex 正在写入输入历史，请关闭 Codex 后重试";
const HISTORY_CHANGED: &str = "输入历史在清理时被改动，请关闭 Codex 后重试";
const INDEX_CHANGED: &str = "会话索引在清理时被改动，请关闭 Codex 后重试";

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .unwrap()
});

#[derive(Deserialize)]
struct SessionIndexEntry {
    id: String,
    thread_name: String,
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    let threads = load_thread_index(&get_codex_config_dir());
    scan_sessions_in_roots(&session_roots(), &threads)
}

pub fn session_roots() -> Vec<PathBuf> {
    let config_dir = get_codex_config_dir();
    vec![
        config_dir.join("sessions"),
        config_dir.join(ARCHIVED_SESSIONS_DIR),
    ]
}

/// What Codex's own stores record per thread id.
#[derive(Default)]
struct ThreadIndex {
    /// Explicit thread names; the state DB wins over `session_index.jsonl`.
    titles: HashMap<String, String>,
    /// `threads.rollout_path` and `threads.archived` from the state DB.
    rollouts: HashMap<String, ThreadRollout>,
}

struct ThreadRollout {
    path: PathBuf,
    archived: bool,
}

/// One rollout found on disk, before the copies of a thread are folded.
struct ScannedRollout {
    meta: SessionMeta,
    path: PathBuf,
    modified: Option<SystemTime>,
}

fn load_thread_index(config_dir: &Path) -> ThreadIndex {
    let config_text = read_codex_config_text().unwrap_or_default();
    let db_paths = codex_state_db_paths(config_dir, &config_text);
    ThreadIndex {
        titles: load_thread_titles_from_paths(
            &config_dir.join(CODEX_SESSION_INDEX_FILENAME),
            &db_paths,
        ),
        rollouts: db_paths
            .iter()
            .flat_map(|db_path| load_thread_rollouts_from_db(db_path, config_dir))
            .collect(),
    }
}

fn scan_sessions_in_roots(roots: &[PathBuf], threads: &ThreadIndex) -> Vec<SessionMeta> {
    let mut scanned = Vec::new();
    for root in roots {
        let archive_root = root.ends_with(ARCHIVED_SESSIONS_DIR);
        let mut files = Vec::new();
        collect_jsonl_files(root, &mut files);
        for path in files {
            let Some(mut meta) = parse_session_with_titles(&path, &threads.titles) else {
                continue;
            };
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .ok();
            // A last record longer than the tail window leaves no timestamp to
            // read; the file's write time still sorts the session correctly.
            if meta.last_active_at.is_none() {
                meta.last_active_at = modified.and_then(unix_millis);
            }
            meta.archived = archive_root
                || threads
                    .rollouts
                    .get(&meta.session_id)
                    .is_some_and(|thread| thread.archived);
            scanned.push(ScannedRollout {
                meta,
                path,
                modified,
            });
        }
    }
    keep_one_rollout_per_thread(scanned, &threads.rollouts)
}

// Adapted from yynxxxxx/Codex-X apps/desktop/src-tauri/src/sessions/storage.rs
// (`is_authoritative_rollout`) (MIT)
/// One row per thread. Rolling a thread back or forking it in place leaves
/// several rollouts with the same thread id: keep the one the state DB points
/// at, otherwise the most recently written copy. Deleting the row still
/// removes every copy (`rollout_files_for`).
fn keep_one_rollout_per_thread(
    scanned: Vec<ScannedRollout>,
    rollouts: &HashMap<String, ThreadRollout>,
) -> Vec<SessionMeta> {
    let mut kept: Vec<ScannedRollout> = Vec::with_capacity(scanned.len());
    let mut slots: HashMap<String, usize> = HashMap::new();
    for candidate in scanned {
        let existing = slots.get(&candidate.meta.session_id).copied();
        match existing {
            Some(slot) => {
                let authoritative = rollouts
                    .get(&candidate.meta.session_id)
                    .map(|thread| thread.path.as_path());
                if outranks(&candidate, &kept[slot], authoritative) {
                    kept[slot] = candidate;
                }
            }
            None => {
                slots.insert(candidate.meta.session_id.clone(), kept.len());
                kept.push(candidate);
            }
        }
    }
    kept.into_iter().map(|rollout| rollout.meta).collect()
}

fn outranks(
    candidate: &ScannedRollout,
    current: &ScannedRollout,
    authoritative: Option<&Path>,
) -> bool {
    if let Some(expected) = authoritative {
        match (
            same_file(&candidate.path, expected),
            same_file(&current.path, expected),
        ) {
            (true, false) => return true,
            (false, true) => return false,
            _ => {}
        }
    }
    candidate.modified > current.modified
}

fn same_file(left: &Path, right: &Path) -> bool {
    if let (Ok(left_real), Ok(right_real)) = (left.canonicalize(), right.canonicalize()) {
        return left_real == right_real;
    }
    // Codex keeps the logical `.jsonl` path in its state DB after compressing
    // a rollout to `.jsonl.zst`, so that path may not exist on disk.
    match (logical_rollout(left), logical_rollout(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn logical_rollout(path: &Path) -> Option<(PathBuf, String)> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(".zst").unwrap_or(name).to_string();
    Some((path.parent()?.canonicalize().ok()?, name))
}

fn unix_millis(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

fn load_thread_titles_from_paths(
    session_index_path: &Path,
    db_paths: &[PathBuf],
) -> HashMap<String, String> {
    let mut titles = load_thread_titles_from_session_index(session_index_path);
    for db_path in db_paths {
        titles.extend(load_thread_titles_from_db(db_path));
    }
    titles
}

fn load_thread_titles_from_session_index(index_path: &Path) -> HashMap<String, String> {
    let Ok(content) = crate::security_limits::read_to_string_limited(
        index_path,
        crate::security_limits::MAX_CONFIG_FILE_BYTES,
    ) else {
        return HashMap::new();
    };

    let mut titles = HashMap::new();
    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<SessionIndexEntry>(line.trim()) else {
            continue;
        };
        let id = entry.id.trim();
        let title = entry.thread_name.trim();
        if !id.is_empty() && !title.is_empty() {
            titles.insert(id.to_string(), title.to_string());
        }
    }

    titles
}

/// A state DB opened for reading, or `None` (logged) when it is missing or
/// cannot be opened.
fn open_state_db_read_only(db_path: &Path) -> Option<Connection> {
    if !db_path.exists() {
        return None;
    }

    let conn = match Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            log::warn!(
                "Failed to open Codex state database {}: {err}",
                db_path.display()
            );
            return None;
        }
    };
    // Codex keeps this DB open and write-locked while running; without a busy
    // timeout a read during a write fails immediately and titles silently drop.
    if let Err(err) = conn.busy_timeout(Duration::from_secs(2)) {
        log::warn!(
            "Failed to set Codex state database busy timeout for {}: {err}",
            db_path.display()
        );
        return None;
    }
    Some(conn)
}

fn load_thread_rollouts_from_db(
    db_path: &Path,
    config_dir: &Path,
) -> HashMap<String, ThreadRollout> {
    let Some(conn) = open_state_db_read_only(db_path) else {
        return HashMap::new();
    };
    query_thread_rollouts(&conn, config_dir).unwrap_or_else(|err| {
        log::warn!(
            "Failed to read Codex thread rollouts from {}: {err}",
            db_path.display()
        );
        HashMap::new()
    })
}

fn query_thread_rollouts(
    conn: &Connection,
    config_dir: &Path,
) -> rusqlite::Result<HashMap<String, ThreadRollout>> {
    if !has_column(conn, "threads", "rollout_path")? {
        return Ok(HashMap::new());
    }
    // A schema without the column has no archived threads.
    let archived = if has_column(conn, "threads", "archived")? {
        "archived"
    } else {
        "0"
    };
    let mut stmt = conn.prepare(&format!("SELECT id, rollout_path, {archived} FROM threads"))?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    })?;
    Ok(rows
        .flatten()
        .filter_map(|(id, path, archived)| {
            let path = PathBuf::from(path.filter(|path| !path.trim().is_empty())?);
            let path = if path.is_relative() {
                config_dir.join(path)
            } else {
                path
            };
            let archived = archived.is_some_and(|flag| flag != 0);
            Some((id, ThreadRollout { path, archived }))
        })
        .collect())
}

fn load_thread_titles_from_db(db_path: &Path) -> HashMap<String, String> {
    let Some(conn) = open_state_db_read_only(db_path) else {
        return HashMap::new();
    };

    // Mirror Codex's own `distinct_thread_metadata_title`: keep a title only
    // when it differs from the first user message. Push the comparison into SQL
    // (NULL-safe) so we never SELECT the unbounded `first_user_message` blob —
    // it can grow large enough to OOM (openai/codex#29007).
    let mut stmt = match conn.prepare(
        "SELECT id, title FROM threads \
         WHERE title <> '' \
         AND (first_user_message IS NULL OR TRIM(title) <> TRIM(first_user_message))",
    ) {
        Ok(stmt) => stmt,
        Err(err) => {
            log::warn!(
                "Failed to prepare Codex thread title query for {}: {err}",
                db_path.display()
            );
            return HashMap::new();
        }
    };

    let rows = match stmt.query_map([], |row| {
        let id: String = row.get(0)?;
        let title: String = row.get(1)?;
        Ok((id, title))
    }) {
        Ok(rows) => rows,
        Err(err) => {
            log::warn!(
                "Failed to query Codex thread titles from {}: {err}",
                db_path.display()
            );
            return HashMap::new();
        }
    };

    rows.flatten()
        .filter_map(|(id, title)| {
            let id = id.trim();
            let title = title.trim();
            if id.is_empty() || title.is_empty() {
                None
            } else {
                Some((id.to_string(), title.to_string()))
            }
        })
        .collect()
}

/// Bounds for one `load_messages` reply.
struct MessageLimits {
    retained_bytes: usize,
    tool_output_bytes: usize,
}

pub fn load_messages(path: &Path) -> Result<Vec<SessionMessage>, String> {
    let read_failed =
        |error: io::Error| format!("Failed to read session file {}: {error}", path.display());
    // Never read a zstd frame as UTF-8: decode first, within the decode caps.
    let lines = open_lines(path, MAX_DECODED_BYTES).map_err(read_failed)?;
    collect_messages(
        lines,
        MessageLimits {
            retained_bytes: MAX_RETAINED_MESSAGE_BYTES,
            tool_output_bytes: MAX_TOOL_OUTPUT_BYTES,
        },
    )
    .map_err(read_failed)
}

/// Display messages within `limits`. An oversized record and everything past
/// the budget become notices, so a large session opens instead of failing.
fn collect_messages(
    mut lines: SessionLines,
    limits: MessageLimits,
) -> io::Result<Vec<SessionMessage>> {
    let mut messages = Vec::new();
    let mut retained = 0usize;
    let mut hidden = 0usize;
    while let Some(record) = lines.next_record()? {
        let message = match record {
            SessionLine::Text { line, span } => {
                match message_from_record(&line, span, limits.tool_output_bytes) {
                    Some(message) => message,
                    None => continue,
                }
            }
            SessionLine::Oversized { bytes, prefix } => match oversized_notice(&prefix, bytes) {
                Some(message) => message,
                None => continue,
            },
        };
        if hidden == 0 && retained + message.content.len() <= limits.retained_bytes {
            retained += message.content.len();
            messages.push(message);
        } else {
            hidden += 1;
        }
    }
    if hidden > 0 {
        messages.push(notice(format!(
            "会话内容过大，后续 {hidden} 条消息未显示。"
        )));
    }
    Ok(messages)
}

fn is_codex_injected_text(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("# AGENTS.md")
        || t.starts_with("<permissions instructions>")
        || t.starts_with("<environment_context>")
        || t.starts_with("<INSTRUCTIONS>")
        || t.starts_with("<collaboration_mode>")
        || t.starts_with("<app-context>")
}

/// The message Codex shows for one rollout line, if it shows one.
fn message_from_record(
    line: &str,
    span: JsonlSpan,
    tool_output_bytes: usize,
) -> Option<SessionMessage> {
    let mut value: Value = serde_json::from_str(line).ok()?;
    let record_type = value.get("type").and_then(Value::as_str)?;
    let ts = value.get("timestamp").and_then(parse_timestamp_to_ms);

    if record_type == "compacted" {
        let summary = value
            .pointer("/payload/message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if summary.trim().is_empty() {
            return None;
        }
        let block = summary_event_block(EventKind::Compaction, summary, || {
            Some(span.content_ref("/payload/message"))
        });
        return Some(SessionMessage::from_blocks("system", ts, vec![block]));
    }

    if record_type != "response_item" {
        return None;
    }
    let payload = value.get_mut("payload")?;
    let payload_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // Codex uses separate payload types for tool interactions
    let mut blocks = Vec::new();
    let mut injected = false;
    let (role, content, truncated) = match payload_type.as_str() {
        "message" => {
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let content = payload
                .get("content")
                .map(extract_message_text)
                .unwrap_or_default();
            if let Some(items) = payload.get("content").and_then(Value::as_array) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        if text.trim().is_empty() {
                            continue;
                        }
                        if role == "developer" || is_codex_injected_text(text) {
                            if role == "developer" {
                                injected = true;
                            }
                            blocks.push(large_text_block(text.to_string(), || {
                                Some(span.content_ref(format!("/payload/content/{i}/text")))
                            }));
                        } else {
                            blocks.push(SessionBlock::text(text.to_string()));
                        }
                    }
                }
            }
            (role, content, false)
        }
        "function_call" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            ("assistant".to_string(), format!("[Tool: {name}]"), false)
        }
        "function_call_output" => {
            // A plain string, or content items that can carry images.
            let output = match payload.get_mut("output").map(Value::take) {
                Some(Value::String(text)) => text,
                Some(items) => extract_message_text(&items),
                None => String::new(),
            };
            let (output, truncated) = truncate_tool_output(output, tool_output_bytes);
            ("tool".to_string(), output, truncated)
        }
        _ => return None,
    };

    if content.trim().is_empty() {
        return None;
    }
    Some(SessionMessage {
        role,
        content,
        ts,
        injected,
        blocks,
        truncated,
        ..Default::default()
    })
}

/// What to show for a record too large to read. Codex writes each record as
/// `{"timestamp":…,"type":<kind>,"payload":{"type":<item>,…`, so the start
/// of the line says whether it is a transcript entry. Records the transcript
/// never shows stay silent: an image prompt is written twice, as the message
/// and as an `event_msg`, and only the message deserves a notice. A line that
/// cannot be classified still gets one rather than vanishing.
fn oversized_notice(prefix: &[u8], bytes: u64) -> Option<SessionMessage> {
    let prefix = String::from_utf8_lossy(prefix);
    let mut tags = prefix
        .split("\"type\":\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap_or_default());
    let what = match (tags.next(), tags.next()) {
        (Some("response_item"), Some("message")) => "消息",
        (Some("response_item"), Some("function_call")) => "工具调用",
        (Some("response_item"), Some("function_call_output")) => "工具输出",
        // Reasoning, other items and non-transcript records are never shown.
        (Some("response_item"), Some(_)) => return None,
        (Some(kind), _) if kind != "response_item" => return None,
        _ => "记录",
    };
    Some(notice(format!(
        "这里有一条约 {} 的{what}，超过单条显示上限，未显示。",
        human_size(bytes)
    )))
}

/// Keep the head of an oversized tool output, cut on a UTF-8 boundary, and
/// say how much was left out.
fn truncate_tool_output(mut output: String, limit: usize) -> (String, bool) {
    if output.len() <= limit {
        return (output, false);
    }
    let mut cut = limit;
    while !output.is_char_boundary(cut) {
        cut -= 1;
    }
    let removed = (output.len() - cut) as u64;
    output.truncate(cut);
    output.push_str(&format!("\n…[已截断 {}]", human_size(removed)));
    (output, true)
}

fn notice(content: String) -> SessionMessage {
    SessionMessage {
        role: NOTICE_ROLE.to_string(),
        content,
        ts: None,
        truncated: true,
        ..Default::default()
    }
}

/// The requested rollout is already gone. Journal the request before backing
/// up the remaining stores, so a later visit can resume even if backup fails.
fn delete_session_records(
    root: &Path,
    path: &Path,
    session_id: &str,
) -> Result<SessionDeleteResult, String> {
    Ok(
        match SessionCleanup::prepare(root, path, session_id, true)? {
            Some(cleanup) => cleanup.run_missing_source(),
            None => SessionDeleteResult::cleanup_cancelled(),
        },
    )
}

pub(crate) fn cleanup_deleted_session(
    root: &Path,
    path: &Path,
    session_id: &str,
) -> Result<SessionDeleteResult, String> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            delete_session_records(root, path, session_id)
        }
        Ok(_) => Ok(SessionDeleteResult::cleanup_cancelled()),
        Err(error) => Err(format!("无法检查会话文件：{error}")),
    }
}

pub(crate) fn delete_session(
    root: &Path,
    path: &Path,
    session_id: &str,
) -> Result<SessionDeleteResult, String> {
    // Missing rollouts are valid retries, but only after the manager validates
    // containment and rejects linked ancestors (including missing-leaf paths).
    if !path
        .try_exists()
        .map_err(|error| format!("Failed to inspect session file: {error}"))?
    {
        return delete_session_records(root, path, session_id);
    }
    let meta = parse_session(path)
        .ok_or_else(|| format!("Failed to parse Codex session metadata: {}", path.display()))?;
    if meta.session_id != session_id {
        return Err(format!(
            "Codex session ID mismatch: expected {session_id}, found {}",
            meta.session_id
        ));
    }
    let Some(mut cleanup) = SessionCleanup::prepare(root, path, session_id, false)? else {
        return Ok(SessionDeleteResult::cleanup_cancelled());
    };
    cleanup.title = meta.title.or(cleanup.title);
    // Nothing has been removed yet: a failed backup leaves the session intact.
    cleanup.backup()?;
    cleanup.persist_pending()?;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Failed to delete Codex session file {}: {error}",
                path.display()
            ))
        }
    }
    Ok(cleanup.run())
}

/// One Codex session delete: the session, every thread it spawned (sub-agent
/// sessions are hidden from the list but still own rollouts and rows), and
/// the SQLite homes that may hold them. Resolved before anything is removed.
struct SessionCleanup {
    root: PathBuf,
    config_dir: PathBuf,
    homes: Vec<PathBuf>,
    available_homes: Vec<PathBuf>,
    /// The session first, then its spawned descendants.
    thread_ids: Vec<String>,
    /// Homes whose spawn graph could not be read. Their state DB keeps its
    /// edges and thread rows so a retry can find the same subtree.
    unreadable_graph_homes: Vec<PathBuf>,
    errors: Vec<String>,
    /// Keep discovery durable across a partial delete of two SQLite homes.
    journal_path: PathBuf,
    /// Restores newer than this deletion can invalidate its cleanup.
    restore_revision: u64,
    /// Whether the pending-delete list can already recover this request.
    has_pending_entry: bool,
    /// Where this delete keeps its copies of the stores it rewrites.
    backup_dir: PathBuf,
    /// The rollout the caller asked to delete, backed up with the subtree's
    /// rollouts even if its name does not follow Codex's pattern.
    requested_rollout: PathBuf,
    /// The session's list title, kept in the backup manifest so the restore
    /// list can name it.
    title: Option<String>,
}

impl SessionCleanup {
    /// `None` means a restore superseded this absent-source cleanup.
    fn prepare(
        root: &Path,
        path: &Path,
        session_id: &str,
        source_missing: bool,
    ) -> Result<Option<Self>, String> {
        session_relative_path(root, path).ok_or("无效的 Codex 会话路径")?;
        let config_dir = root
            .parent()
            .ok_or("Codex session root has no config directory")?
            .to_path_buf();
        let primary_journal = pending_thread_ids_path(&config_dir, session_id);
        let fallback_journal = fallback_pending_delete_path(&config_dir, session_id);
        let (journal_path, journal) = match read_pending_delete(&fallback_journal)? {
            Some(entry) => (fallback_journal, Some(entry)),
            None if source_missing
                && std::fs::symlink_metadata(&primary_journal).is_ok_and(|metadata| {
                    metadata.is_dir() && !is_link_or_reparse_point(&metadata)
                }) =>
            {
                // A directory at this filename cannot contain a primary receipt.
                (fallback_journal, None)
            }
            None => {
                let entry = read_pending_delete(&primary_journal)?;
                (primary_journal, entry)
            }
        };
        let restores = RestoreProtection::read(&config_dir)?;
        let mut homes = Vec::new();
        let mut thread_ids = vec![session_id.to_string()];
        let mut title = None;
        // Without a journal we have no evidence that an absent-source request
        // was made after any restore. Only a confirmed delete of a live rollout
        // can begin a new operation at the current revision.
        let mut restore_revision = 0;
        let mut has_pending_entry = false;
        if let Some(journal) = journal {
            let ids = match journal {
                PendingDeleteFile::Current(entry) => {
                    if entry.session_id != session_id || entry.root.parent() != Some(&config_dir) {
                        return Err("会话删除记录与当前会话不匹配".into());
                    }
                    if entry.sqlite_homes.iter().any(|home| !home.is_absolute()) {
                        return Err("会话删除记录包含无效的 SQLite 目录".into());
                    }
                    restores.validate_revision(entry.restore_revision)?;
                    restore_revision = entry.restore_revision;
                    has_pending_entry = true;
                    homes = entry.sqlite_homes;
                    title = entry.title;
                    entry.thread_ids
                }
                PendingDeleteFile::Legacy(ids) => ids,
                PendingDeleteFile::RestoreGuard(_) if source_missing => {
                    return Ok(None);
                }
                PendingDeleteFile::RestoreGuard(_) => Vec::new(),
            };
            for id in ids {
                if !thread_ids.contains(&id) {
                    thread_ids.push(id);
                }
            }
        }
        if restores.protects_after(restore_revision, &thread_ids) {
            if source_missing {
                return Ok(None);
            }
            // A fresh, confirmed delete must use the current spawn graph,
            // not the descendants recorded by a cancelled operation.
            homes.clear();
            thread_ids.truncate(1);
            title = None;
        }
        if !source_missing {
            restore_revision = restores.revision;
        }

        let mut errors = Vec::new();
        let config_path = config_dir.join("config.toml");
        let config_text = match crate::security_limits::read_to_string_limited(
            &config_path,
            crate::security_limits::MAX_CONFIG_FILE_BYTES,
        ) {
            Ok(text) => match text.parse::<toml_edit::DocumentMut>() {
                Ok(_) => Some(text),
                Err(error) => {
                    errors.push(format!("{}: {error}", config_path.display()));
                    None
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
            Err(error) => {
                errors.push(format!("{}: {error}", config_path.display()));
                None
            }
        };
        let normalize_home = |home: &Path| -> Result<PathBuf, String> {
            let absolute = std::path::absolute(home)
                .map_err(|error| format!("无法解析 SQLite 目录 {}：{error}", home.display()))?;
            Ok(absolute.canonicalize().unwrap_or(absolute))
        };
        let (current_sqlite_homes, optional_log_dir) = match config_text.as_deref() {
            Some(text) => (
                codex_sqlite_homes(&config_dir, text),
                log_dir_from_codex_config(&config_dir, text),
            ),
            // With an unreadable config the external SQLite override is unknown.
            // Clean the known local stores; report the unresolved location for retry.
            None => (vec![config_dir.clone()], None),
        };

        // Keep both the configured and previously journaled stores. An offline
        // location still needs cleanup once it becomes reachable. Re-resolve it
        // on retry so that it is deduplicated with any now-resolvable aliases.
        let mut resolved_homes = Vec::new();
        for home in homes.into_iter().chain(current_sqlite_homes) {
            let resolved = normalize_home(&home)?;
            if !resolved_homes.contains(&resolved) {
                resolved_homes.push(resolved);
            }
        }
        // `log_dir` only holds optional `logs_2.sqlite`: if it does not exist yet
        // (`NotFound`), there is nothing to clean rather than an unavailable SQLite home.
        // Still fail closed on symlinks/reparse points, non-directories, or I/O errors.
        let mut missing_optional_log_dir: Option<PathBuf> = None;
        if let Some(raw_log_dir) = optional_log_dir {
            let abs_log_dir = std::path::absolute(&raw_log_dir).map_err(|error| {
                format!("无法解析 SQLite 目录 {}：{error}", raw_log_dir.display())
            })?;
            let canonical_log_dir = abs_log_dir
                .canonicalize()
                .unwrap_or_else(|_| abs_log_dir.clone());
            let already_required = resolved_homes.contains(&abs_log_dir)
                || resolved_homes.contains(&canonical_log_dir);
            if !already_required {
                match check_optional_log_dir(&abs_log_dir) {
                    Ok(true) => {
                        if !resolved_homes.contains(&canonical_log_dir) {
                            resolved_homes.push(canonical_log_dir);
                        }
                    }
                    Ok(false) => {
                        missing_optional_log_dir = Some(abs_log_dir);
                    }
                    Err(error) => {
                        errors.push(error);
                    }
                }
            } else if resolved_homes.contains(&abs_log_dir)
                && matches!(check_optional_log_dir(&abs_log_dir), Ok(false))
            {
                // A previously journaled missing `log_dir` from an older version should not
                // keep the retry stuck when `log_dir` is still absent and not a required home.
                missing_optional_log_dir = Some(abs_log_dir);
            }
        }
        if let Some(missing_log) = missing_optional_log_dir.as_ref() {
            let required_sqlite_homes: Vec<PathBuf> = match config_text.as_deref() {
                Some(text) => codex_sqlite_homes(&config_dir, text)
                    .into_iter()
                    .filter_map(|h| normalize_home(&h).ok())
                    .collect(),
                None => vec![normalize_home(&config_dir)?],
            };
            if !required_sqlite_homes.contains(missing_log) {
                resolved_homes.retain(|home| home != missing_log);
            }
        }
        let homes = resolved_homes;
        let mut available_homes = Vec::new();
        let mut unreadable_graph_homes = Vec::new();
        for home in &homes {
            // A missing database in a reachable directory is clean. A missing
            // directory from an earlier attempt may still hold pending rows.
            if let Err(error) = check_sqlite_home(home) {
                errors.push(error);
                continue;
            }
            available_homes.push(home.clone());
            let db_path = home.join(CodexRuntimeDb::State.filename());
            match read_spawned_descendants(&db_path, session_id) {
                Ok(descendants) => {
                    for id in descendants {
                        if !thread_ids.contains(&id) {
                            thread_ids.push(id);
                        }
                    }
                }
                Err(error) => {
                    errors.push(format!("{}: {error}", db_path.display()));
                    unreadable_graph_homes.push(home.clone());
                }
            }
        }

        restores.ensure_resolved(&thread_ids)?;
        let backup_dir = session_delete_backup_root(&config_dir).join(new_generation_name());
        let cleanup = Self {
            root: root.to_path_buf(),
            config_dir,
            homes,
            available_homes,
            thread_ids,
            unreadable_graph_homes,
            errors,
            journal_path,
            restore_revision,
            has_pending_entry,
            backup_dir,
            requested_rollout: path.to_path_buf(),
            title,
        };
        if source_missing && restores.protects_after(restore_revision, &cleanup.thread_ids) {
            // Save the newly discovered relationship so the list can hide the
            // cancelled retry without opening SQLite. A failed write must not
            // allow the cleanup to proceed.
            if cleanup.has_pending_entry {
                if let Err(error) = cleanup.persist_pending() {
                    log::warn!("{error}");
                }
            }
            return Ok(None);
        }
        Ok(Some(cleanup))
    }

    fn run_missing_source(mut self) -> SessionDeleteResult {
        if let Err(error) = self.persist_pending() {
            let mut errors = vec![error];
            let fallback = fallback_pending_delete_path(&self.config_dir, &self.thread_ids[0]);
            if !self.has_pending_entry && self.journal_path != fallback {
                // The rollout was already gone before this request. Keep a
                // complete retry receipt even if its primary destination is
                // blocked. Neither store is touched until a receipt is durable.
                self.journal_path = fallback;
                match self.persist_pending() {
                    Ok(()) => return self.backup_and_run(),
                    Err(error) => errors.push(error),
                }
            }
            let mut result = self.finish(errors, Vec::new());
            result.cleanup_unjournaled = !self.has_pending_entry;
            return result;
        }
        self.backup_and_run()
    }

    fn backup_and_run(self) -> SessionDeleteResult {
        if let Err(error) = self.backup() {
            return self.finish(vec![error], Vec::new());
        }
        self.run()
    }

    fn persist_pending(&self) -> Result<(), String> {
        let relative_path = session_relative_path(&self.root, &self.requested_rollout)
            .ok_or("无效的 Codex 会话路径")?;
        let entry = PendingDelete {
            session_id: self.thread_ids[0].clone(),
            root: self.root.clone(),
            relative_path: relative_path.to_path_buf(),
            title: self.title.clone(),
            thread_ids: self.thread_ids.clone(),
            sqlite_homes: self.homes.clone(),
            restore_revision: self.restore_revision,
        };
        let bytes = serde_json::to_vec(&entry).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err("待清理的 Codex 会话记录过大".into());
        }
        let parent = self.journal_path.parent().ok_or("无效的会话删除记录路径")?;
        match std::fs::symlink_metadata(parent) {
            Ok(metadata)
                if metadata.is_dir()
                    && !crate::security_limits::is_link_or_reparse_point(&metadata) => {}
            Ok(_) => return Err("会话删除记录路径不是普通目录".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("无法读取会话删除记录目录：{error}")),
        }
        crate::config::atomic_write(&self.journal_path, &bytes)
            .map_err(|error| format!("无法保存待清理的 Codex 会话：{error}"))
    }

    /// Back up every runtime DB that holds rows for these threads, with the
    /// online backup API (Codex keeps them open in WAL mode). DBs without
    /// matching rows are left out so an unrelated large log DB is not copied.
    ///
    /// The rollouts (the conversation itself, which no other store keeps) are
    /// then copied next to them and verified, and `manifest.json` is written
    /// last: a backup without a manifest is incomplete.
    fn backup(&self) -> Result<(), String> {
        let backup_dir = &self.backup_dir;
        let mut state_db_backups = Vec::new();
        for (index, home) in self.available_homes.iter().enumerate() {
            check_sqlite_home(home)?;
            for db in CodexRuntimeDb::DELETE_ORDER {
                let db_path = home.join(db.filename());
                let failed = |error: String| {
                    format!(
                        "Failed to back up {} before deleting the session: {error}",
                        db_path.display()
                    )
                };
                if !db_path
                    .try_exists()
                    .map_err(|error| failed(error.to_string()))?
                {
                    continue;
                }
                let conn = open_runtime_db(&db_path).map_err(|error| failed(error.to_string()))?;
                if tables_with_thread_rows(db, &conn, &self.thread_ids)
                    .map_err(|error| failed(error.to_string()))?
                    .is_empty()
                {
                    continue;
                }
                let target_dir = backup_dir.join(index.to_string());
                std::fs::create_dir_all(&target_dir).map_err(|error| failed(error.to_string()))?;
                backup_sqlite_online(&conn, &target_dir.join(db.filename()))
                    .map_err(|error| failed(error.to_string()))?;
                state_db_backups.push(json!({
                    "home": home.to_string_lossy(),
                    "file": format!("{index}/{}", db.filename()),
                }));
            }
            check_sqlite_home(home)?;
        }
        let rollouts = backup_files(
            &self.rollout_sources(),
            &backup_dir.join(SESSION_BACKUP_ROLLOUTS_DIR),
            available_space,
        )?;
        if !state_db_backups.is_empty() || !rollouts.is_empty() {
            self.write_backup_manifest(&state_db_backups, &rollouts)?;
        }
        if let Some(root) = backup_dir.parent() {
            prune_session_delete_backups(root, backup_dir);
        }
        // history.jsonl is copied by its rewrite, under the same lock: Codex
        // holds that lock while it appends, and Windows refuses reads of a
        // locked range.
        Ok(())
    }

    fn rollout_sources(&self) -> Vec<PathBuf> {
        let mut sources = rollout_files_for(&self.config_dir, &self.thread_ids);
        if !sources.contains(&self.requested_rollout) {
            sources.insert(0, self.requested_rollout.clone());
        }
        sources
    }

    // Adapted from BigPizzaV3/CodexPlusPlus 5126bfd
    fn write_backup_manifest(
        &self,
        state_db_backups: &[Value],
        rollouts: &[BackedUpFile],
    ) -> Result<(), String> {
        let manifest = json!({
            "version": 1,
            "createdAt": chrono::Local::now().to_rfc3339(),
            "threadIds": self.thread_ids,
            "title": self.title,
            "stateDbBackups": state_db_backups,
            "rollouts": manifest_entries(rollouts, SESSION_BACKUP_ROLLOUTS_DIR),
        });
        write_manifest(&self.backup_dir, &manifest)
    }

    fn run(self) -> SessionDeleteResult {
        let mut errors = Vec::new();

        // The subtree's rollouts, plus any second copy of the session's own
        // (an archived duplicate) that the requested path did not cover.
        let mut rollouts_removed = true;
        for path in rollout_files_for(&self.config_dir, &self.thread_ids) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    rollouts_removed = false;
                    errors.push(format!("{}: {error}", path.display()));
                }
            }
        }
        if let Err(error) = remove_sessions_from_session_index(
            &self.config_dir.join(CODEX_SESSION_INDEX_FILENAME),
            &self.thread_ids,
        ) {
            errors.push(format!("{CODEX_SESSION_INDEX_FILENAME}: {error}"));
        }
        let mut notes = Vec::new();
        let history_path = self.config_dir.join(CODEX_HISTORY_FILENAME);
        match remove_sessions_from_history(&history_path, &self.thread_ids, Some(&self.backup_dir))
        {
            Ok(cleanup) => notes.extend(cleanup.note(&history_path)),
            Err(error) => errors.push(format!("{CODEX_HISTORY_FILENAME}: {error}")),
        }

        // Do not short-circuit on one store's error: the other stores and
        // homes may be writable. Within a home, the state DB goes last and is
        // kept while anything that depends on its spawn graph is pending.
        for home in &self.available_homes {
            let mut keep_graph = !rollouts_removed || self.unreadable_graph_homes.contains(home);
            for db in CodexRuntimeDb::DELETE_ORDER {
                let db_path = home.join(db.filename());
                match db_path.try_exists() {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        errors.push(format!("{}: {error}", db_path.display()));
                        keep_graph = true;
                        continue;
                    }
                }
                if db == CodexRuntimeDb::State && keep_graph {
                    continue;
                }
                if let Err(error) = delete_thread_rows(db, &db_path, &self.thread_ids) {
                    errors.push(format!("{}: {error}", db_path.display()));
                    keep_graph = true;
                }
            }
        }

        self.verify(&mut errors, &mut notes);
        if errors.is_empty() && self.errors.is_empty() {
            match std::fs::remove_file(&self.journal_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => errors.push(format!("无法清理会话删除记录：{error}")),
            }
        }
        self.finish(errors, notes)
    }

    /// Re-read every store after the delete: a row or rollout still present
    /// keeps the request pending for a retry. What no retry can clean (a
    /// newer Codex state DB; a history that is oversized, a link or not a
    /// regular file) goes to `notes` instead.
    fn verify(&self, errors: &mut Vec<String>, notes: &mut Vec<String>) {
        for home in &self.available_homes {
            if let Err(error) = check_sqlite_home(home) {
                errors.push(error);
                continue;
            }
            for db in CodexRuntimeDb::DELETE_ORDER {
                let db_path = home.join(db.filename());
                match db_path.try_exists() {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        errors.push(format!("{}: {error}", db_path.display()));
                        continue;
                    }
                }
                let remaining = open_runtime_db(&db_path)
                    .and_then(|conn| tables_with_thread_rows(db, &conn, &self.thread_ids));
                match remaining {
                    Ok(tables) if tables.is_empty() => {}
                    Ok(tables) => errors.push(format!(
                        "{}: rows remain in {}",
                        db_path.display(),
                        tables.join(", ")
                    )),
                    Err(error) => errors.push(format!("{}: {error}", db_path.display())),
                }
            }
            for name in newer_state_dbs(home) {
                // The rollout is gone, so neither this app nor a retry can
                // list the session again; Codex can still delete the row.
                notes.push(format!(
                    "{} 由更新版本的 Codex 创建，本应用不能改写它，这个会话在其中的记录已保留。重试也无法清理；如果这个会话仍显示在 Codex 中，请在 Codex 里删除它，否则无需处理。",
                    home.join(name).display()
                ));
            }
        }
        for path in rollout_files_for(&self.config_dir, &self.thread_ids) {
            errors.push(format!("{}: rollout still present", path.display()));
        }
        let history_path = self.config_dir.join(CODEX_HISTORY_FILENAME);
        match history_left_alone(&history_path) {
            Some(left_alone) => {
                if let Some(note) = left_alone.note(&history_path) {
                    if !notes.contains(&note) {
                        notes.push(note);
                    }
                }
            }
            None => match history_mentions(&history_path, &self.thread_ids) {
                Ok(false) => {}
                Ok(true) => errors.push(format!("{CODEX_HISTORY_FILENAME}: entries remain")),
                Err(error) => errors.push(format!("{CODEX_HISTORY_FILENAME}: {error}")),
            },
        }
    }

    /// Report the result, with the problems found while preparing first.
    /// Only `errors` keep the delete pending; `notes` describe records left
    /// behind on purpose and are reported with a finished delete. Each note
    /// is complete sentences, so they are joined as they are.
    fn finish(&self, errors: Vec<String>, notes: Vec<String>) -> SessionDeleteResult {
        let errors: Vec<String> = self.errors.iter().cloned().chain(errors).collect();
        let error = (!errors.is_empty()).then(|| format!(
            "Session content has been deleted, but Codex index cleanup is incomplete. Retry this deletion to finish cleanup: {}",
            errors.join("; ")
        ));
        if let Some(error) = &error {
            log::warn!("{error}");
        }
        let cleanup_note = (!notes.is_empty()).then(|| notes.concat());
        if let Some(note) = &cleanup_note {
            log::info!("[session-delete] 会话已删除，部分记录按设计保留：{note}");
        }
        SessionDeleteResult {
            source_deleted: true,
            cleanup_pending: error.is_some(),
            cleanup_cancelled: false,
            cleanup_unjournaled: false,
            error,
            cleanup_note,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PendingDelete {
    session_id: String,
    root: PathBuf,
    relative_path: PathBuf,
    title: Option<String>,
    thread_ids: Vec<String>,
    #[serde(default)]
    sqlite_homes: Vec<PathBuf>,
    #[serde(default)]
    restore_revision: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PendingDeleteFile {
    Current(PendingDelete),
    Legacy(Vec<String>),
    RestoreGuard(RestoreGuard),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RestoreGuard {
    RestoreStarted,
}

/// One ledger per canonical Codex home. An uncertain publication defers
/// deletes of its own threads until the session directory can be read again.
#[derive(Clone, Default, Serialize, Deserialize)]
struct RestoreProtection {
    revision: u64,
    threads: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<RestoreIntent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stages_to_remove: Vec<RestoreStage>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RestoreIntent {
    #[serde(flatten)]
    stage: RestoreStage,
    thread_ids: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RestoreStage {
    target: PathBuf,
    staged_name: String,
}

impl RestoreStage {
    /// Validate the names and every existing ancestor below the canonical
    /// Codex home. None means a dated directory (or the root) moved away.
    fn checked_path(&self, config_dir: &Path) -> Result<Option<PathBuf>, String> {
        let invalid = || "会话恢复记录包含无效路径".to_string();
        let parent = self.target.parent().ok_or_else(invalid)?;
        let relative = session_relative_path(config_dir, parent).ok_or_else(invalid)?;
        let root_name = relative
            .components()
            .next()
            .ok_or_else(invalid)?
            .as_os_str();
        let nonce = self
            .staged_name
            .strip_prefix(RESTORE_STAGING_PREFIX)
            .and_then(|name| name.strip_suffix(".tmp"));
        if !["sessions", ARCHIVED_SESSIONS_DIR].iter().any(|name| {
            let name = std::ffi::OsStr::new(name);
            root_name == name || (cfg!(windows) && root_name.eq_ignore_ascii_case(name))
        }) || !nonce.is_some_and(|value| {
            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) || session_relative_path(config_dir, &self.target).is_none()
        {
            return Err(invalid());
        }
        let mut current = config_dir.to_path_buf();
        for part in relative.components() {
            current.push(part.as_os_str());
            match std::fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !is_link_or_reparse_point(&metadata) => {}
                Ok(_) => return Err(invalid()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(format!("无法读取会话恢复目录：{error}")),
            }
        }
        Ok(Some(parent.join(&self.staged_name)))
    }

    fn metadata(path: &Path) -> Result<Option<std::fs::Metadata>, String> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() && !is_link_or_reparse_point(&metadata) => {
                Ok(Some(metadata))
            }
            Ok(_) => Err("会话恢复暂存路径不是普通文件".to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("无法读取会话恢复暂存文件：{error}")),
        }
    }

    fn remove(&self, config_dir: &Path) -> Result<(), String> {
        if let Some(path) = self.checked_path(config_dir)? {
            if Self::metadata(&path)?.is_some() {
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("无法清理会话恢复暂存文件：{error}")),
                }
            }
        }
        Ok(())
    }
}

impl RestoreIntent {
    fn publication_possible(&self, config_dir: &Path) -> Result<bool, String> {
        // A missing stage can mean the rollout was published and later moved,
        // even when its entire dated directory is now gone. Protect its threads.
        let Some(path) = self.stage.checked_path(config_dir)? else {
            return Ok(true);
        };
        let Some(staged) = RestoreStage::metadata(&path)? else {
            return Ok(true);
        };
        let target = match std::fs::symlink_metadata(&self.stage.target) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("无法确认上次 Codex 会话恢复的结果：{error}")),
        };
        // The no-clobber rename consumes the stage. On Unix, the hard-link
        // fallback may publish the same inode before unlinking the stage.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(target.is_some_and(|target| {
                target.is_file() && target.dev() == staged.dev() && target.ino() == staged.ino()
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = (target, staged);
            Ok(false)
        }
    }
}

impl RestoreProtection {
    fn read(config_dir: &Path) -> Result<Self, String> {
        let path = restore_protection_path(config_dir);
        let bytes = match read_limited(&path, MAX_CONFIG_FILE_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("无法读取会话恢复记录：{error}")),
        };
        let mut entry: Self = serde_json::from_slice(&bytes)
            .map_err(|error| format!("无法读取会话恢复记录：{error}"))?;
        if entry
            .threads
            .values()
            .any(|&value| value == 0 || value > entry.revision)
            || entry.pending.as_ref().is_some_and(|intent| {
                intent.thread_ids.is_empty() || intent.thread_ids.iter().any(String::is_empty)
            })
        {
            return Err("会话恢复记录包含无效版本或会话编号".into());
        }
        if let Some(intent) = &entry.pending {
            let resolution = intent
                .publication_possible(config_dir)
                .and_then(|published| entry.settle(&path, published));
            if let Err(error) = resolution {
                // Preserve the in-flight intent on ambiguous I/O. Callers can
                // still operate on unrelated threads using the last known revision.
                log::warn!("{error}");
            }
        }
        entry.remove_settled_stages(config_dir, &path);
        Ok(entry)
    }

    fn ensure_resolved(&self, thread_ids: &[String]) -> Result<(), String> {
        if self
            .pending
            .as_ref()
            .is_some_and(|intent| thread_ids.iter().any(|id| intent.thread_ids.contains(id)))
        {
            return Err("该 Codex 会话的恢复结果暂时无法确认，请检查目录后重试".into());
        }
        Ok(())
    }

    fn remove_settled_stages(&mut self, config_dir: &Path, path: &Path) {
        let before = self.stages_to_remove.len();
        self.stages_to_remove
            .retain(|stage| match stage.remove(config_dir) {
                Ok(()) => false,
                Err(error) => {
                    log::warn!("{error}");
                    true
                }
            });
        if self.stages_to_remove.len() != before {
            if let Err(error) = write_restore_protection(path, self) {
                log::warn!("{error}");
            }
        }
    }

    fn next_revision(&self) -> Result<u64, String> {
        self.revision
            .checked_add(1)
            .ok_or("会话恢复记录版本已满".into())
    }

    fn mark_restored(
        &mut self,
        thread_ids: impl IntoIterator<Item = String>,
    ) -> Result<(), String> {
        let revision = self.next_revision()?;
        self.revision = revision;
        self.threads
            .extend(thread_ids.into_iter().map(|id| (id, revision)));
        Ok(())
    }

    fn record_resolution(&mut self, published: bool) -> Result<(), String> {
        if let Some(intent) = self.pending.take() {
            if published {
                self.mark_restored(intent.thread_ids)?;
            }
            self.stages_to_remove.push(intent.stage);
        }
        Ok(())
    }

    fn settle(&mut self, path: &Path, published: bool) -> Result<(), String> {
        let mut settled = self.clone();
        settled.record_resolution(published)?;
        // Save the outcome and the cleanup obligation before unlinking the stage.
        write_restore_protection(path, &settled)?;
        *self = settled;
        Ok(())
    }

    fn validate_revision(&self, revision: u64) -> Result<(), String> {
        if revision > self.revision {
            return Err("会话恢复记录缺失或版本较旧，无法安全继续清理".into());
        }
        Ok(())
    }

    fn protects_after(&self, revision: u64, threads: &[String]) -> bool {
        threads.iter().any(|id| {
            self.threads
                .get(id)
                .is_some_and(|&restored| restored > revision)
        })
    }
}

pub(in crate::session_manager) struct RolloutRestoreGuard {
    config_dir: PathBuf,
    path: PathBuf,
    protection: RestoreProtection,
}

impl RolloutRestoreGuard {
    /// The first verified rollout protects all threads in the restored backup.
    pub(in crate::session_manager) fn prepare_publication(
        &mut self,
        thread_ids: &[&str],
    ) -> Result<(), String> {
        let mut publishing = self.protection.clone();
        let stage = publishing
            .stages_to_remove
            .pop()
            .ok_or("会话恢复暂存记录不存在")?;
        publishing.pending = Some(RestoreIntent {
            stage,
            thread_ids: thread_ids.iter().map(|&id| id.to_owned()).collect(),
        });
        // A near-full ledger must have room for the outcome and stage cleanup.
        let mut committed = publishing.clone();
        committed.record_resolution(true)?;
        encode_restore_protection(&committed)?;
        write_restore_protection(&self.path, &publishing)?;
        self.protection = publishing;
        Ok(())
    }

    pub(in crate::session_manager) fn finish(mut self, published: bool) -> Result<(), String> {
        if self.protection.pending.is_some() {
            self.protection.settle(&self.path, published)?;
        }
        self.protection
            .remove_settled_stages(&self.config_dir, &self.path);
        Ok(())
    }
}

/// Track the empty stage before copying data. The backup operation lock
/// prevents recovery from reclaiming a stage still in use by this process.
pub(in crate::session_manager) fn track_rollout_restore_stage(
    config_dir: &Path,
    target: &Path,
    staged: &Path,
) -> Result<RolloutRestoreGuard, String> {
    let path = restore_protection_path(config_dir);
    let mut protection = RestoreProtection::read(config_dir)?;
    if protection.pending.is_some() {
        return Err("上次 Codex 会话的恢复结果暂时无法确认，请检查目录后重试".into());
    }
    let staged_name = staged
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|_| staged.parent() == target.parent())
        .ok_or("无效的会话恢复暂存路径")?;
    let stage = RestoreStage {
        target: target.to_path_buf(),
        staged_name: staged_name.to_owned(),
    };
    if stage.checked_path(config_dir)?.as_deref() != Some(staged) {
        return Err("会话恢复暂存目录发生变化".into());
    }
    protection.stages_to_remove.push(stage);
    write_restore_protection(&path, &protection)?;
    Ok(RolloutRestoreGuard {
        config_dir: config_dir.to_path_buf(),
        path,
        protection,
    })
}

#[cfg(test)]
pub(in crate::session_manager) fn record_restore_for_test(config_dir: &Path, thread_ids: &[&str]) {
    let mut protection = RestoreProtection::read(config_dir).unwrap();
    protection
        .mark_restored(thread_ids.iter().map(|&id| id.to_owned()))
        .unwrap();
    write_restore_protection(&restore_protection_path(config_dir), &protection).unwrap();
}

fn encode_restore_protection(protection: &RestoreProtection) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(protection).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err("Codex 会话恢复记录过大".into());
    }
    Ok(bytes)
}

fn write_restore_protection(path: &Path, protection: &RestoreProtection) -> Result<(), String> {
    crate::config::atomic_write(path, &encode_restore_protection(protection)?)
        .map_err(|error| format!("无法保存 Codex 会话恢复记录：{error}"))
}

fn read_pending_delete(path: &Path) -> Result<Option<PendingDeleteFile>, String> {
    match read_limited(path, MAX_CONFIG_FILE_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("无法读取会话删除记录：{error}")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法读取会话删除记录：{error}")),
    }
}

fn check_sqlite_home(home: &Path) -> Result<(), String> {
    match std::fs::metadata(home) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(format!("SQLite 路径不是目录：{}", home.display())),
        Err(error) => Err(format!("SQLite 目录暂不可用：{}：{error}", home.display())),
    }
}

fn check_optional_log_dir(home: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(home) {
        Ok(metadata) => {
            if is_link_or_reparse_point(&metadata) {
                return Err(format!(
                    "SQLite 日志目录是符号链接或重解析点，已拒绝访问：{}",
                    home.display()
                ));
            }
            if metadata.is_dir() {
                Ok(true)
            } else {
                Err(format!("SQLite 路径不是目录：{}", home.display()))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("SQLite 目录暂不可用：{}：{error}", home.display())),
    }
}

fn session_relative_path<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(root).ok()?;
    (!relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))))
    .then_some(relative)
}

#[derive(Default, Serialize)]
pub struct PendingDeletes {
    pub(crate) sessions: Vec<SessionMeta>,
    pub(crate) warnings: Vec<String>,
}

/// Enumerate each receipt store independently. Never offer an entry when
/// its committed restore protection cannot be verified.
pub(crate) fn list_pending_deletes(roots: &[PathBuf]) -> PendingDeletes {
    let mut result = PendingDeletes::default();
    for root in roots {
        let canonical_root = match root.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                result
                    .warnings
                    .push(format!("无法读取 Codex 会话目录：{error}"));
                continue;
            }
        };
        let Some(config_dir) = canonical_root.parent() else {
            continue;
        };
        let restores = match RestoreProtection::read(config_dir) {
            Ok(restores) => restores,
            Err(error) => {
                result.warnings.push(error);
                continue;
            }
        };
        let mut journals = BTreeMap::new();
        // Match the retry path's precedence if two filenames overlap.
        for dir in [
            fallback_pending_delete_dir(config_dir),
            pending_delete_dir(config_dir),
        ] {
            let entries = match crate::security_limits::read_dir_without_links(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    result.warnings.push(format!(
                        "无法列出会话删除记录（{}）：{error}",
                        dir.display()
                    ));
                    continue;
                }
            };
            for file in entries {
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                    journals.entry(file.file_name()).or_insert(path);
                }
            }
        }
        for (name, path) in journals {
            let entry = match read_pending_delete(&path) {
                Ok(Some(PendingDeleteFile::Current(entry))) => entry,
                Ok(_) => continue,
                Err(error) => {
                    result
                        .warnings
                        .push(format!("{error} ({})", path.display()));
                    continue;
                }
            };
            if entry.root != canonical_root
                || pending_thread_ids_path(config_dir, &entry.session_id).file_name()
                    != Some(name.as_os_str())
                || restores.validate_revision(entry.restore_revision).is_err()
                || restores.protects_after(entry.restore_revision, &entry.thread_ids)
            {
                continue;
            }
            let source = root.join(&entry.relative_path);
            if session_relative_path(root, &source).is_none() {
                continue;
            }
            // Report the interrupted restore even if the path probe would
            // exclude this receipt from the retry list.
            if let Err(warning) = restores.ensure_resolved(&entry.thread_ids) {
                result.warnings.push(warning);
                continue;
            }
            if !matches!(
                crate::security_limits::canonicalize_within_root(&source, root),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            ) {
                continue;
            }
            result.sessions.push(SessionMeta {
                provider_id: PROVIDER_ID.into(),
                session_id: entry.session_id,
                title: entry.title,
                source_path: Some(source.to_string_lossy().into_owned()),
                archived: root.ends_with(ARCHIVED_SESSIONS_DIR),
                summary: None,
                project_dir: None,
                created_at: None,
                last_active_at: None,
                resume_command: None,
            });
        }
    }
    result
        .sessions
        .sort_by(|a, b| a.session_id.cmp(&b.session_id));
    result.warnings.sort();
    result.warnings.dedup();
    result
}

fn pending_delete_dir(config_dir: &Path) -> PathBuf {
    session_delete_backup_root(config_dir).with_file_name("codex-session-delete-pending")
}

fn fallback_pending_delete_dir(config_dir: &Path) -> PathBuf {
    session_delete_backup_root(config_dir).with_file_name("codex-session-delete-pending-recovery")
}

pub(in crate::session_manager) fn restore_protection_path(config_dir: &Path) -> PathBuf {
    // Both receipt stores depend on this ledger. Neither should lose access
    // to restore protection when the other store is obstructed.
    config_dir.join("codex-session-delete-restores.json")
}

fn pending_thread_ids_path(config_dir: &Path, session_id: &str) -> PathBuf {
    pending_delete_dir(config_dir).join(pending_delete_file_name(config_dir, session_id))
}

fn fallback_pending_delete_path(config_dir: &Path, session_id: &str) -> PathBuf {
    fallback_pending_delete_dir(config_dir).join(pending_delete_file_name(config_dir, session_id))
}

fn pending_delete_file_name(config_dir: &Path, session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(config_dir.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(session_id.as_bytes());
    format!("{:x}.json", hash.finalize())
}

#[cfg(not(test))]
fn session_delete_backup_root(_config_dir: &Path) -> PathBuf {
    crate::session_manager::delete_backup::backup_root(PROVIDER_ID)
}

/// Tests keep their backups inside the temporary Codex home.
#[cfg(test)]
fn session_delete_backup_root(config_dir: &Path) -> PathBuf {
    config_dir.join("session-delete-backups")
}

const SESSION_BACKUP_ROLLOUTS_DIR: &str = "rollouts";

/// Rollout files (active or archived) whose name carries one of `thread_ids`,
/// the way Codex names them (`rollout-<timestamp>-<thread id>.jsonl[.zst]`,
/// with `_<rollout id>` appended to a rolled-back copy).
fn rollout_files_for(config_dir: &Path, thread_ids: &[String]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in [
        config_dir.join("sessions"),
        config_dir.join(ARCHIVED_SESSIONS_DIR),
    ] {
        collect_jsonl_files(&root, &mut files);
    }
    files.retain(|path| {
        infer_session_id_from_filename(path).is_some_and(|id| thread_ids.contains(&id))
    });
    files
}

fn open_runtime_db(db_path: &Path) -> rusqlite::Result<Connection> {
    // Never create a store while cleaning a missing one. Codex keeps these
    // open (often write-locked) while running, so tolerate a brief wait.
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    Ok(conn)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )
}

fn read_spawned_descendants(db_path: &Path, thread_id: &str) -> Result<Vec<String>, String> {
    if !db_path.try_exists().map_err(|error| error.to_string())? {
        return Ok(Vec::new());
    }
    let conn = open_runtime_db(db_path).map_err(|error| error.to_string())?;
    spawned_descendants(&conn, thread_id).map_err(|error| error.to_string())
}

// Adapted from openai/codex codex-rs/state/src/runtime/threads.rs
// (`ThreadRelationFilter::DescendantsOf` & `attached_thread_parent_id` lookup)
// (Apache-2.0, modified)
/// Every thread spawned from `thread_id` (via `thread_spawn_edges`) or
/// attached as a side-chat (via `threads.attached_thread_parent_id`),
/// transitively.
fn spawned_descendants(conn: &Connection, thread_id: &str) -> rusqlite::Result<Vec<String>> {
    let has_spawn_edges = has_column(conn, "thread_spawn_edges", "parent_thread_id")?
        && has_column(conn, "thread_spawn_edges", "child_thread_id")?;
    let has_attached_parent = has_column(conn, "threads", "attached_thread_parent_id")?;
    let sql = match (has_spawn_edges, has_attached_parent) {
        (false, false) => return Ok(Vec::new()),
        (true, false) => {
            "WITH RECURSIVE subtree(id) AS (
                 SELECT child_thread_id FROM thread_spawn_edges WHERE parent_thread_id = ?1
                 UNION
                 SELECT edge.child_thread_id FROM thread_spawn_edges AS edge
                 JOIN subtree ON edge.parent_thread_id = subtree.id
             )
             SELECT id FROM subtree"
        }
        (false, true) => {
            "WITH RECURSIVE subtree(id) AS (
                 SELECT id FROM threads WHERE attached_thread_parent_id = ?1
                 UNION
                 SELECT child.id FROM threads AS child
                 JOIN subtree ON child.attached_thread_parent_id = subtree.id
             )
             SELECT id FROM subtree"
        }
        (true, true) => {
            "WITH RECURSIVE
             edges(parent_id, child_id) AS (
                 SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges
                 UNION ALL
                 SELECT attached_thread_parent_id, id FROM threads
                 WHERE attached_thread_parent_id IS NOT NULL
             ),
             subtree(id) AS (
                 SELECT child_id FROM edges WHERE parent_id = ?1
                 UNION
                 SELECT edge.child_id FROM edges AS edge
                 JOIN subtree ON edge.parent_id = subtree.id
             )
             SELECT id FROM subtree"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([thread_id], |row| row.get::<_, String>(0))?;
    let mut ids = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    // A cycle back to the root must not list the root as its own descendant.
    ids.retain(|id| id != thread_id);
    Ok(ids)
}

// Adapted from openai/codex codex-rs/state/src/runtime/threads.rs
// (`delete_threads_strict`) and codex-rs/thread-store/src/local/thread_history.rs
// (`delete_thread`) (Apache-2.0, modified)
/// Rows keyed by thread id in each runtime DB, children before parents.
/// `thread_spawn_edges` is listed for both ends, and `threads` comes last.
/// `local_thread_catalog` is deliberately absent.
fn thread_rows(db: CodexRuntimeDb) -> &'static [(&'static str, &'static str)] {
    match db {
        CodexRuntimeDb::Logs => &[("logs", "thread_id")],
        CodexRuntimeDb::Queue => &[
            ("queued_items", "thread_id"),
            // The queued_items delete trigger re-creates this row; clear it after.
            ("queued_thread_revisions", "thread_id"),
        ],
        CodexRuntimeDb::Memories | CodexRuntimeDb::MemoriesV2 => &[("stage1_outputs", "thread_id")],
        CodexRuntimeDb::Goals => &[
            ("thread_goal_continuation_deferrals", "thread_id"),
            ("thread_goals", "thread_id"),
        ],
        CodexRuntimeDb::ThreadHistory => &[
            ("thread_items", "thread_id"),
            ("thread_realtime_items", "thread_id"),
            ("thread_turns", "thread_id"),
            ("thread_history_projection_state", "thread_id"),
        ],
        CodexRuntimeDb::State => &[
            // Tables a state DB from before the 0.157 split still carries.
            ("logs", "thread_id"),
            ("stage1_outputs", "thread_id"),
            ("thread_goals", "thread_id"),
            ("thread_dynamic_tools", "thread_id"),
            ("thread_attachments", "thread_id"),
            ("thread_artifacts", "thread_id"),
            ("thread_spawn_edges", "parent_thread_id"),
            ("thread_spawn_edges", "child_thread_id"),
            // Adapted from openai/codex 0ada5d8806cdad498230d5b1b2924091e04c8feb
            // (Apache-2.0, modified): receipts have no FK cascade; delete before threads.
            ("thread_read_receipts", "thread_id"),
            // openai/codex ccf9be8cc458bd6b8336fe84d68d8893f2691a5e,
            // state migration 0063 (Apache-2.0): no foreign key cascade.
            ("session_model_ids", "session_id"),
            ("threads", "id"),
        ],
    }
}

/// Tables of one runtime DB that still hold rows for `thread_ids`.
fn tables_with_thread_rows(
    db: CodexRuntimeDb,
    conn: &Connection,
    thread_ids: &[String],
) -> rusqlite::Result<Vec<&'static str>> {
    let mut tables: Vec<&'static str> = Vec::new();
    for (table, column) in thread_rows(db) {
        if tables.contains(table) || !has_column(conn, table, column)? {
            continue;
        }
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} = ?1)");
        for thread_id in thread_ids {
            if conn.query_row(&sql, [thread_id], |row| row.get::<_, bool>(0))? {
                tables.push(*table);
                break;
            }
        }
    }
    if matches!(db, CodexRuntimeDb::Memories | CodexRuntimeDb::MemoriesV2)
        && has_column(conn, "jobs", "job_key")?
    {
        for thread_id in thread_ids {
            let pending = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE kind = ?1 AND job_key = ?2)",
                [MEMORY_STAGE1_JOB_KIND, thread_id.as_str()],
                |row| row.get::<_, bool>(0),
            )?;
            if pending {
                tables.push("jobs");
                break;
            }
        }
    }
    Ok(tables)
}

/// Delete every row of `thread_ids` from one runtime DB in one transaction.
/// Foreign keys are on so cascades (thread attachments, goal deferrals)
/// follow their parent; `secure_delete` zeroes the freed pages.
fn delete_thread_rows(
    db: CodexRuntimeDb,
    db_path: &Path,
    thread_ids: &[String],
) -> Result<(), String> {
    let mut conn = open_runtime_db(db_path).map_err(|error| error.to_string())?;
    conn.execute("PRAGMA foreign_keys = ON", [])
        .map_err(|error| error.to_string())?;
    // Setting secure_delete echoes the new value as a row.
    conn.query_row("PRAGMA secure_delete = ON", [], |row| row.get::<_, i64>(0))
        .map_err(|error| error.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    for thread_id in thread_ids {
        if matches!(db, CodexRuntimeDb::Memories | CodexRuntimeDb::MemoriesV2) {
            delete_thread_memory(&tx, thread_id).map_err(|error| error.to_string())?;
        }
        for (table, column) in thread_rows(db) {
            if has_column(&tx, table, column).map_err(|error| error.to_string())? {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE {column} = ?1"),
                    [thread_id],
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
    tx.commit().map_err(|error| error.to_string())?;
    // Move the zeroed pages out of the WAL too. Best effort: the rows are
    // already gone and Codex checkpoints on its own.
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    Ok(())
}

// Adapted from openai/codex codex-rs/state/src/runtime/memories.rs
// (`delete_thread_memory`, `enqueue_global_consolidation_with_executor`) (Apache-2.0, modified)
const MEMORY_STAGE1_JOB_KIND: &str = "memory_stage1";
const MEMORY_CONSOLIDATE_JOB_KIND: &str = "memory_consolidate_global";
const MEMORY_CONSOLIDATE_JOB_KEY: &str = "global";
const MEMORY_JOB_RETRY_REMAINING: i64 = 3;

/// Drop a thread's stage-1 memory and its job. When that memory fed the
/// global phase-2 summary, queue a re-consolidation so the summary stops
/// reflecting the deleted thread, as Codex does.
fn delete_thread_memory(conn: &Connection, thread_id: &str) -> rusqlite::Result<()> {
    if !has_column(conn, "stage1_outputs", "selected_for_phase2")?
        || !has_column(conn, "jobs", "job_key")?
    {
        return Ok(());
    }
    let was_selected = conn
        .query_row(
            "SELECT selected_for_phase2 FROM stage1_outputs WHERE thread_id = ?1",
            [thread_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|selected| selected != 0);
    let deleted = conn.execute(
        "DELETE FROM stage1_outputs WHERE thread_id = ?1",
        [thread_id],
    )?;
    conn.execute(
        "DELETE FROM jobs WHERE kind = ?1 AND job_key = ?2",
        [MEMORY_STAGE1_JOB_KIND, thread_id],
    )?;
    if deleted > 0 && was_selected {
        conn.execute(
            "INSERT INTO jobs (
                 kind, job_key, status, worker_id, ownership_token, started_at, finished_at,
                 lease_until, retry_at, retry_remaining, last_error, input_watermark,
                 last_success_watermark
             ) VALUES (?1, ?2, 'pending', NULL, NULL, NULL, NULL, NULL, NULL, ?3, NULL, ?4, 0)
             ON CONFLICT(kind, job_key) DO UPDATE SET
                 status = CASE WHEN jobs.status = 'running' THEN 'running' ELSE 'pending' END,
                 retry_at = CASE WHEN jobs.status = 'running' THEN jobs.retry_at ELSE NULL END,
                 retry_remaining = max(jobs.retry_remaining, excluded.retry_remaining),
                 input_watermark = CASE
                     WHEN excluded.input_watermark > COALESCE(jobs.input_watermark, 0)
                         THEN excluded.input_watermark
                     ELSE COALESCE(jobs.input_watermark, 0) + 1
                 END",
            params![
                MEMORY_CONSOLIDATE_JOB_KIND,
                MEMORY_CONSOLIDATE_JOB_KEY,
                MEMORY_JOB_RETRY_REMAINING,
                chrono::Utc::now().timestamp()
            ],
        )?;
    }
    Ok(())
}

/// Drop the JSONL lines whose `key` names one of `ids` and keep every other
/// byte: lines split on `\n` with any `\r` left in place, unparsable lines kept
/// as they are, nothing re-serialized. `None` when no line matched, so an
/// untouched file is never rewritten.
fn without_lines_for(content: &[u8], key: &str, ids: &[String]) -> Option<Vec<u8>> {
    let mut kept = Vec::with_capacity(content.len());
    let mut removed = false;
    for line in content.split_inclusive(|&byte| byte == b'\n') {
        if line_names_one_of(line, key, ids) {
            removed = true;
        } else {
            kept.extend_from_slice(line);
        }
    }
    removed.then_some(kept)
}

fn line_names_one_of(line: &[u8], key: &str, ids: &[String]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    value
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|id| ids.iter().any(|candidate| candidate.as_str() == id))
}

/// A planned rewrite: the bytes it was based on and the bytes to write.
struct LinesRewrite {
    original: Vec<u8>,
    rewritten: Vec<u8>,
}

/// Rewrites `session_index.jsonl` without the lines whose `id` is one of
/// `session_ids`. A no-op when the file doesn't exist or has no matching line:
/// deleting a session Codex never indexed is not an error.
fn remove_sessions_from_session_index(
    index_path: &Path,
    session_ids: &[String],
) -> Result<(), String> {
    match plan_index_rewrite(index_path, session_ids)? {
        Some(plan) => commit_index_rewrite(index_path, plan),
        None => Ok(()),
    }
}

fn plan_index_rewrite(
    index_path: &Path,
    session_ids: &[String],
) -> Result<Option<LinesRewrite>, String> {
    let original = match read_limited(index_path, MAX_CONFIG_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let Some(rewritten) = without_lines_for(&original, "id", session_ids) else {
        return Ok(None);
    };
    Ok(Some(LinesRewrite {
        original,
        rewritten,
    }))
}

/// Replace the index atomically, but only if it still holds the bytes the
/// plan was made from: Codex appends a line whenever a thread is renamed.
fn commit_index_rewrite(index_path: &Path, plan: LinesRewrite) -> Result<(), String> {
    crate::config::atomic_write_checked(index_path, &plan.rewritten, false, || {
        match read_limited(index_path, MAX_CONFIG_FILE_BYTES) {
            Ok(current) if current == plan.original => Ok(()),
            Ok(_) => Err(AppError::Conflict(INDEX_CHANGED.to_string())),
            Err(error) => Err(AppError::io(index_path, error)),
        }
    })
    .map_err(|error: AppError| error.to_string())
}

/// Removes the prompts typed in these sessions from Codex's input history.
/// Codex appends to the file under an exclusive advisory lock and reopens it
/// for every append (`codex-rs/message-history`), so the rewrite happens in
/// place under the same lock instead of by replacing the file. A held lock or
/// a file that changed underneath is reported for a retry with Codex closed.
/// With `backup_dir`, the bytes about to be replaced are copied there first,
/// so a crash mid-write cannot lose prompts.
///
/// A history above [`MAX_HISTORY_REWRITE_BYTES`], a link or reparse point
/// (never followed) and a path that is not a regular file are left untouched
/// and reported as such: retrying cannot change them, so they must not keep
/// the delete pending.
fn remove_sessions_from_history(
    history_path: &Path,
    session_ids: &[String],
    backup_dir: Option<&Path>,
) -> Result<HistoryCleanup, String> {
    let mut file = match open_history_for_rewrite(history_path) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(HistoryCleanup::Done),
        // The open refuses links and non-regular files by design.
        Err(error) => return history_left_alone(history_path).ok_or_else(|| error.to_string()),
    };
    if file.metadata().map_err(|error| error.to_string())?.len() > MAX_HISTORY_REWRITE_BYTES {
        return Ok(HistoryCleanup::TooLarge);
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(HISTORY_IN_USE.to_string()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.to_string()),
    }
    let result = plan_history_rewrite(&mut file, session_ids).and_then(|plan| match plan {
        Some(plan) => {
            if let Some(dir) = backup_dir {
                std::fs::create_dir_all(dir)
                    .and_then(|_| {
                        std::fs::write(dir.join(CODEX_HISTORY_FILENAME), &plan.1.original)
                    })
                    .map_err(|error| format!("备份输入历史失败，未清理其中的记录: {error}"))?;
            }
            commit_history_rewrite(&mut file, plan)
        }
        None => Ok(()),
    });
    // Closing the handle would release the lock too; do it now so a waiting
    // Codex append can proceed.
    let _ = file.unlock();
    result.map(|()| HistoryCleanup::Done)
}

/// What [`remove_sessions_from_history`] did with the history.
#[derive(Debug, PartialEq, Eq)]
enum HistoryCleanup {
    /// The sessions' prompts are gone, or there were none.
    Done,
    /// The history is above the rewrite limit and was left as it is.
    TooLarge,
    /// The history is a symbolic link or another reparse point. It is never
    /// followed, so neither it nor its target was read or written.
    Link,
    /// The history path is not a regular file (a directory, for one).
    NotRegularFile,
}

impl HistoryCleanup {
    /// What a finished delete tells the user about a history it left alone:
    /// why, that a retry cannot help, and what the user can do instead.
    fn note(&self, history_path: &Path) -> Option<String> {
        let path = history_path.display();
        match self {
            Self::Done => None,
            Self::TooLarge => Some(format!(
                "{path} 超过 {} MB，本应用不改写它，这个会话输入过的提示词仍留在其中。重试也无法清理；如需清除，请关闭 Codex 后手动删除或清空该文件。",
                MAX_HISTORY_REWRITE_BYTES / (1024 * 1024)
            )),
            Self::Link => Some(format!(
                "{path} 是符号链接或重解析点，本应用不跟随链接读写，没有清理这个会话输入过的提示词，它们可能仍在链接指向的文件中。重试也无法清理；如需清除，请关闭 Codex 后在原文件中手动删除。"
            )),
            Self::NotRegularFile => Some(format!(
                "{path} 不是普通文件，本应用不读写它，没有从中清理这个会话输入过的提示词。重试也无法清理；请关闭 Codex 后检查这个路径，Codex 的输入历史应是一个普通文件。"
            )),
        }
    }
}

/// Why the history must be left as it is, whatever a retry does: a link or
/// reparse point, not a regular file, or above the rewrite limit. Read
/// without following a link. `None` for a missing or ordinary history; the
/// normal read reports anything else and keeps the retry.
fn history_left_alone(history_path: &Path) -> Option<HistoryCleanup> {
    let metadata = std::fs::symlink_metadata(history_path).ok()?;
    if crate::security_limits::is_link_or_reparse_point(&metadata) {
        Some(HistoryCleanup::Link)
    } else if !metadata.is_file() {
        Some(HistoryCleanup::NotRegularFile)
    } else if metadata.len() > MAX_HISTORY_REWRITE_BYTES {
        Some(HistoryCleanup::TooLarge)
    } else {
        None
    }
}

/// The history opened for reading and writing, or `None` when Codex has not
/// written one.
///
/// The same link policy as every other Codex file read here, applied to the
/// handle that is then read and rewritten: a separate check-then-open would
/// let a link swapped in between redirect the rewrite to its target.
fn open_history_for_rewrite(history_path: &Path) -> io::Result<Option<File>> {
    match crate::security_limits::open_regular_file_no_symlink_rw(history_path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// Read the locked history and work out the rewrite, if any line matches.
fn plan_history_rewrite(
    file: &mut File,
    session_ids: &[String],
) -> Result<Option<(FileStamp, LinesRewrite)>, String> {
    let stamp = FileStamp::of(file).map_err(|error| error.to_string())?;
    if stamp.len > MAX_HISTORY_REWRITE_BYTES {
        return Err(format!(
            "输入历史超过 {} MB，未清理其中的记录",
            MAX_HISTORY_REWRITE_BYTES / (1024 * 1024)
        ));
    }
    let mut original = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| {
            (&mut *file)
                .take(MAX_HISTORY_REWRITE_BYTES + 1)
                .read_to_end(&mut original)
        })
        .map_err(|error| error.to_string())?;
    if original.len() as u64 != stamp.len {
        return Err(HISTORY_CHANGED.to_string());
    }
    let Some(rewritten) = without_lines_for(&original, "session_id", session_ids) else {
        return Ok(None);
    };
    Ok(Some((
        stamp,
        LinesRewrite {
            original,
            rewritten,
        },
    )))
}

/// Write the planned history through the locked handle. If the file changed
/// since it was read, nothing is written; if writing fails, the original
/// bytes are put back before the error is returned.
fn commit_history_rewrite(
    file: &mut File,
    (stamp, plan): (FileStamp, LinesRewrite),
) -> Result<(), String> {
    // Codex waits for the lock, but a writer that ignores it may not have.
    if FileStamp::of(file).map_err(|error| error.to_string())? != stamp {
        return Err(HISTORY_CHANGED.to_string());
    }
    if let Err(error) = overwrite_in_place(file, &plan.rewritten) {
        return Err(match overwrite_in_place(file, &plan.original) {
            Ok(()) => error.to_string(),
            Err(restore_error) => {
                format!("{error}; restoring the original history failed: {restore_error}")
            }
        });
    }
    Ok(())
}

fn overwrite_in_place(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

/// Whether the history still holds a line for one of `session_ids`.
fn history_mentions(history_path: &Path, session_ids: &[String]) -> io::Result<bool> {
    match read_limited(history_path, MAX_HISTORY_REWRITE_BYTES) {
        Ok(content) => Ok(content
            .split_inclusive(|&byte| byte == b'\n')
            .any(|line| line_names_one_of(line, "session_id", session_ids))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// `state_N.sqlite` files newer than the one this build knows. Codex moves
/// to a new file when it changes the schema; rows there cannot be cleaned by
/// this build, and no retry changes that, so they are reported as a note on a
/// finished delete rather than keeping it pending.
fn newer_state_dbs(home: &Path) -> Vec<String> {
    let Some(known) = state_db_version(CODEX_STATE_DB_FILENAME) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let mut newer: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| state_db_version(name).is_some_and(|version| version > known))
        .collect();
    newer.sort();
    newer
}

fn state_db_version(file_name: &str) -> Option<u32> {
    file_name
        .strip_prefix("state_")?
        .strip_suffix(".sqlite")?
        .parse()
        .ok()
}

fn parse_session(path: &Path) -> Option<SessionMeta> {
    parse_session_with_titles(path, &HashMap::new())
}

fn parse_session_with_titles(
    path: &Path,
    thread_titles: &HashMap<String, String>,
) -> Option<SessionMeta> {
    let (head, tail) = match read_head_tail_lines(path, 10, 30) {
        Ok(lines) => lines,
        Err(error) => {
            log::warn!(
                "Failed to read Codex session metadata {}: {error}",
                path.display()
            );
            return None;
        }
    };

    let mut session_id: Option<String> = None;
    let mut project_dir: Option<String> = None;
    let mut created_at: Option<i64> = None;
    let mut first_user_message: Option<String> = None;
    let mut meta_seen = false;

    // Extract metadata and first user message from head lines
    for line in &head {
        let value: Value = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => continue,
        };
        if created_at.is_none() {
            created_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        // Only the rollout's own (first) metadata record counts: a fork or a
        // rollback replays its parent's records, and that parent may be a
        // sub-agent while the fork is the user's.
        if !meta_seen && value.get("type").and_then(Value::as_str) == Some("session_meta") {
            meta_seen = true;
            if let Some(payload) = value.get("payload") {
                if is_internal_session(payload) {
                    return None;
                }
                session_id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                project_dir = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                if let Some(ts) = payload.get("timestamp").and_then(parse_timestamp_to_ms) {
                    created_at.get_or_insert(ts);
                }
            }
        }
        // Extract first user message as title candidate
        if first_user_message.is_none()
            && value.get("type").and_then(Value::as_str) == Some("response_item")
        {
            if let Some(payload) = value.get("payload") {
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                {
                    let text = payload.get("content").map(extract_text).unwrap_or_default();
                    if let Some(title) = title_candidate_from_user_message(&text) {
                        first_user_message = Some(title);
                    }
                }
            }
        }
        if session_id.is_some()
            && project_dir.is_some()
            && created_at.is_some()
            && first_user_message.is_some()
        {
            break;
        }
    }

    // Extract last_active_at and summary from tail lines (reverse order)
    let mut last_active_at: Option<i64> = None;
    let mut summary: Option<String> = None;

    for line in tail.iter().rev() {
        let value: Value = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => continue,
        };
        if last_active_at.is_none() {
            last_active_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if summary.is_none() && value.get("type").and_then(Value::as_str) == Some("response_item") {
            if let Some(payload) = value.get("payload") {
                if payload.get("type").and_then(Value::as_str) == Some("message") {
                    let text = payload.get("content").map(extract_text).unwrap_or_default();
                    if !text.trim().is_empty() {
                        summary = Some(text);
                    }
                }
            }
        }
        if last_active_at.is_some() && summary.is_some() {
            break;
        }
    }

    let session_id = session_id.or_else(|| infer_session_id_from_filename(path));
    let session_id = session_id?;

    let title = thread_titles
        .get(&session_id)
        .map(|t| truncate_summary(t, TITLE_MAX_CHARS))
        .or_else(|| first_user_message.map(|t| truncate_summary(&t, TITLE_MAX_CHARS)))
        .or_else(|| {
            project_dir
                .as_deref()
                .and_then(path_basename)
                .map(|v| v.to_string())
        });

    let summary = summary.map(|text| truncate_summary(&text, 160));

    Some(SessionMeta {
        provider_id: PROVIDER_ID.to_string(),
        session_id: session_id.clone(),
        title,
        summary,
        project_dir,
        created_at,
        last_active_at,
        source_path: Some(path.to_string_lossy().to_string()),
        resume_command: super::utils::is_uuid(&session_id)
            .then(|| super::utils::resume_command("codex resume", &session_id))
            .flatten(),
        archived: false,
    })
}

// Adapted from yynxxxxx/Codex-X apps/desktop/src-tauri/src/sessions/storage.rs
// (`source_value_is_subagent`, `thread_source_is_internal`) (MIT)
/// Codex's own threads (sub-agents, guardian reviews, memory consolidation)
/// stay out of the list the way Codex keeps them out of its own; deleting
/// their parent still removes them.
fn is_internal_session(payload: &Value) -> bool {
    let internal_source = match payload.get("source") {
        Some(Value::Object(source)) => {
            source.contains_key("subagent") || source.contains_key("internal")
        }
        Some(Value::String(source)) => {
            let source = source.trim().to_ascii_lowercase();
            source == "subagent"
                || source == "internal"
                || source.starts_with("subagent_")
                || source.starts_with("internal_")
        }
        _ => false,
    };
    internal_source
        || payload
            .get("thread_source")
            .and_then(Value::as_str)
            .is_some_and(|source| {
                matches!(
                    source.trim().to_ascii_lowercase().as_str(),
                    "subagent" | "guardian_review" | "memory_consolidation"
                )
            })
}

fn title_candidate_from_user_message(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("# AGENTS.md")
        || trimmed.starts_with("<environment_context>")
    {
        return None;
    }

    if trimmed.starts_with(VSCODE_CONTEXT_PREFIX) {
        return extract_codex_prompt_from_ide_context(trimmed);
    }

    Some(trimmed.to_string())
}

fn extract_codex_prompt_from_ide_context(text: &str) -> Option<String> {
    let normalized = text.replace("\r\n", "\n");
    let lines = normalized.lines().collect::<Vec<_>>();

    // VS Code injects the real prompt as the LAST "## My request for Codex:"
    // section, so keep the final matching heading. Earlier matches can be
    // headings that live inside the active selection / open file content.
    // Trade-off: if the request body itself repeats the heading, the title
    // truncates to its trailing part (rare; covered by tests below).
    let mut prompt: Option<String> = None;
    for (index, line) in lines.iter().enumerate() {
        let Some(inline_prompt) = codex_request_heading_payload(line) else {
            continue;
        };

        if !inline_prompt.is_empty() {
            prompt = Some(inline_prompt.to_string());
            continue;
        }

        let following_prompt = lines[index + 1..].join("\n").trim().to_string();
        prompt = (!following_prompt.is_empty()).then_some(following_prompt);
    }

    prompt
}

fn codex_request_heading_payload(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with('#') {
        return None;
    }

    let heading = trimmed.trim_start_matches('#').trim_start();
    let lowered = heading.to_ascii_lowercase();
    if !lowered.starts_with(CODEX_REQUEST_MARKER) {
        return None;
    }

    let suffix = heading[CODEX_REQUEST_MARKER.len()..].trim_start();
    if suffix.is_empty() {
        return Some("");
    }

    let Some(separator) = suffix.chars().next() else {
        return Some("");
    };
    if !matches!(separator, ':' | '：' | '-' | '—') {
        return None;
    }

    Some(
        suffix
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '-' | '—'))
            .trim(),
    )
}

fn infer_session_id_from_filename(path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_string_lossy();
    UUID_RE.find(&file_name).map(|mat| mat.as_str().to_string())
}

fn collect_jsonl_files(root: &Path, files: &mut Vec<PathBuf>) {
    collect_jsonl_files_at_depth(root, files, 0);
}

fn collect_jsonl_files_at_depth(root: &Path, files: &mut Vec<PathBuf>, depth: usize) {
    if depth > crate::security_limits::MAX_SESSION_SCAN_DEPTH {
        log::warn!(
            "Skipping Codex session directory beyond scan depth: {}",
            root.display()
        );
        return;
    }
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(_) => return,
    };
    if metadata.file_type().is_symlink() {
        return;
    }

    let entries = match crate::security_limits::read_dir_without_links(root) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_jsonl_files_at_depth(&path, files, depth + 1);
        } else if metadata.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        {
            // No whole-file size gate here: `parse_session_with_titles` only
            // ever reads a bounded head/tail slice of the file (see
            // `read_head_tail_lines`), so a large rollout costs nothing
            // extra to look at. Filtering it out here used to make it
            // vanish from the session list entirely instead of just being
            // slower to index.
            files.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::codex_io::open_lines_with_limits;
    use super::*;
    use crate::session_manager::delete_backup::BACKUP_MANIFEST as SESSION_BACKUP_MANIFEST;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::fs::OpenOptions;
    use tempfile::tempdir;

    fn write_codex_session(path: &Path, session_id: &str, message: &str) {
        std::fs::write(
            path,
            format!(
                "{{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"cwd\":\"/tmp/project\"}}}}\n\
                 {{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{message}\"}}}}\n",
            ),
        )
        .expect("write session");
    }

    #[test]
    fn a_compressed_rollout_matches_its_logical_state_db_path() {
        let temp = tempdir().expect("tempdir");
        let compressed = temp.path().join("rollout-a.jsonl.zst");
        let other = temp.path().join("rollout-b.jsonl");
        std::fs::write(&compressed, b"").expect("write");
        std::fs::write(&other, b"").expect("write");
        let logical = temp.path().join("rollout-a.jsonl");

        assert!(same_file(&compressed, &logical));
        assert!(!same_file(&other, &logical));
        assert!(same_file(&other, &other));
    }

    #[test]
    fn scan_sessions_in_roots_includes_active_and_archived_files() {
        let temp = tempdir().expect("tempdir");
        let active = temp.path().join("sessions");
        let archived = temp.path().join("archived_sessions");
        std::fs::create_dir_all(&active).expect("active dir");
        std::fs::create_dir_all(&archived).expect("archived dir");

        write_codex_session(&active.join("active.jsonl"), "active-id", "Active session");
        write_codex_session(
            &archived.join("archived.jsonl"),
            "archived-id",
            "Archived session",
        );

        let sessions = scan_sessions_in_roots(&[active, archived], &ThreadIndex::default());
        let archived_by_id = sessions
            .into_iter()
            .map(|session| (session.session_id, session.archived))
            .collect::<HashMap<_, _>>();

        assert_eq!(archived_by_id.get("active-id"), Some(&false));
        assert_eq!(archived_by_id.get("archived-id"), Some(&true));
    }

    #[test]
    fn delete_session_removes_jsonl_file() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            format!("sqlite_home = '{}'\n", temp.path().display()),
        )
        .unwrap();
        let path =
            root.join("rollout-2026-03-06T21-50-12-019cc369-bd7c-7891-b371-7b20b4fe0b18.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"019cc369-bd7c-7891-b371-7b20b4fe0b18\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n"
            ),
        )
        .expect("write session");

        delete_session(&root, &path, "019cc369-bd7c-7891-b371-7b20b4fe0b18")
            .expect("delete session");

        assert!(!path.exists());
    }

    #[test]
    fn delete_session_also_cleans_session_index_and_state_db() {
        let temp = tempdir().expect("tempdir");
        let config_dir = temp.path();
        let sessions_root = config_dir.join("sessions");
        std::fs::create_dir_all(&sessions_root).expect("create sessions dir");
        std::fs::write(
            config_dir.join("config.toml"),
            format!("sqlite_home = '{}'\n", config_dir.display()),
        )
        .unwrap();

        let session_id = "019cc369-bd7c-7891-b371-7b20b4fe0b18";
        let other_id = "029cc369-bd7c-7891-b371-7b20b4fe0b19";
        let path = sessions_root.join(format!("rollout-2026-03-06T21-50-12-{session_id}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"cwd\":\"/tmp/project\"}}}}\n"
            ),
        )
        .expect("write session");

        // session_index.jsonl: one matching line to be removed, one other
        // thread's line that must survive byte-for-byte.
        let other_line = format!(r#"{{"id":"{other_id}","thread_name":"Keep me"}}"#);
        std::fs::write(
            config_dir.join(CODEX_SESSION_INDEX_FILENAME),
            format!("{{\"id\":\"{session_id}\",\"thread_name\":\"Delete me\"}}\n{other_line}\n"),
        )
        .expect("write session_index.jsonl");

        // state_5.sqlite: one matching row to be removed, one other row that
        // must survive.
        let db_path = config_dir.join(crate::codex_state_db::CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db_path).expect("open state db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, first_user_message TEXT);",
        )
        .expect("create threads table");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, 'Delete me', NULL)",
            [session_id],
        )
        .expect("insert target row");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, 'Keep me', NULL)",
            [other_id],
        )
        .expect("insert other row");
        drop(conn);

        delete_session(&sessions_root, &path, session_id).expect("delete session");

        assert!(!path.exists());

        let index_content =
            std::fs::read_to_string(config_dir.join(CODEX_SESSION_INDEX_FILENAME)).unwrap();
        assert!(!index_content.contains(session_id));
        assert!(index_content.contains(&other_line));

        let conn = Connection::open(&db_path).expect("reopen state db");
        let remaining: Vec<String> = conn
            .prepare("SELECT id FROM threads")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(remaining, vec![other_id.to_string()]);
    }

    #[test]
    fn parse_session_uses_first_user_message_as_title() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"How do I deploy?\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Here is how...\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("How do I deploy?"));
    }

    #[test]
    fn parse_session_prefers_thread_title() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"How do I deploy?\"}}\n"
            ),
        )
        .expect("write");

        let mut thread_titles = HashMap::new();
        thread_titles.insert(
            "test-id".to_string(),
            "Renamed deployment thread".to_string(),
        );

        let meta = parse_session_with_titles(&path, &thread_titles).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Renamed deployment thread"));
    }

    #[test]
    fn load_thread_titles_from_state_db_trims_and_filters_titles() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db_path).expect("open sqlite db");
        conn.execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT NOT NULL, first_user_message TEXT NOT NULL)",
            [],
        )
        .expect("create threads table");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-1", "  Renamed Codex thread  ", "First prompt"),
        )
        .expect("insert renamed thread");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-2", "   ", "First prompt"),
        )
        .expect("insert blank thread");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-3", "  First prompt  ", "First prompt"),
        )
        .expect("insert first-message title");
        drop(conn);

        let titles = load_thread_titles_from_db(&db_path);

        assert_eq!(
            titles.get("thread-1").map(String::as_str),
            Some("Renamed Codex thread")
        );
        assert!(!titles.contains_key("thread-2"));
        assert!(!titles.contains_key("thread-3"));
    }

    #[test]
    fn load_thread_titles_from_state_db_keeps_title_when_first_user_message_null() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db_path).expect("open sqlite db");
        // Codex stores first_user_message as a nullable column (Option<String>);
        // a renamed thread can have a title before any first message is synced.
        conn.execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT NOT NULL, first_user_message TEXT)",
            [],
        )
        .expect("create threads table");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, NULL)",
            ("thread-1", "Renamed thread"),
        )
        .expect("insert renamed thread without first message");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-2", "First prompt", "First prompt"),
        )
        .expect("insert first-message title");
        drop(conn);

        let titles = load_thread_titles_from_db(&db_path);

        // Kept: title present and no first message to compare against.
        assert_eq!(
            titles.get("thread-1").map(String::as_str),
            Some("Renamed thread")
        );
        // Filtered: title equals the first user message.
        assert!(!titles.contains_key("thread-2"));
    }

    #[test]
    fn load_thread_titles_from_session_index_uses_latest_name() {
        let temp = tempdir().expect("tempdir");
        let index_path = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::write(
            &index_path,
            concat!(
                "{\"id\":\"thread-1\",\"thread_name\":\"Old name\",\"updated_at\":\"2026-07-01T00:00:00Z\"}\n",
                "{\"id\":\"thread-2\",\"thread_name\":\"   \",\"updated_at\":\"2026-07-01T00:00:00Z\"}\n",
                "not json\n",
                "{\"id\":\"thread-1\",\"thread_name\":\"  New name  \",\"updated_at\":\"2026-07-02T00:00:00Z\"}\n"
            ),
        )
        .expect("write session index");

        let titles = load_thread_titles_from_session_index(&index_path);

        assert_eq!(titles.get("thread-1").map(String::as_str), Some("New name"));
        assert!(!titles.contains_key("thread-2"));
    }

    #[test]
    fn load_thread_titles_prefers_state_db_explicit_title_over_session_index() {
        let temp = tempdir().expect("tempdir");
        let index_path = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::write(
            &index_path,
            concat!(
                "{\"id\":\"thread-1\",\"thread_name\":\"Legacy name\",\"updated_at\":\"2026-07-01T00:00:00Z\"}\n",
                "{\"id\":\"thread-2\",\"thread_name\":\"Legacy fallback\",\"updated_at\":\"2026-07-01T00:00:00Z\"}\n"
            ),
        )
        .expect("write session index");

        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db_path).expect("open sqlite db");
        conn.execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT NOT NULL, first_user_message TEXT NOT NULL)",
            [],
        )
        .expect("create threads table");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-1", "SQLite name", "First prompt"),
        )
        .expect("insert sqlite title");
        conn.execute(
            "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
            ("thread-2", "First prompt", "First prompt"),
        )
        .expect("insert first-message sqlite title");
        drop(conn);

        let titles = load_thread_titles_from_paths(&index_path, &[db_path]);

        assert_eq!(
            titles.get("thread-1").map(String::as_str),
            Some("SQLite name")
        );
        assert_eq!(
            titles.get("thread-2").map(String::as_str),
            Some("Legacy fallback")
        );
    }

    #[test]
    fn parse_session_skips_agents_md_injection() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"developer\",\"content\":\"<permissions>\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# AGENTS.md instructions for /tmp/project\\n<INSTRUCTIONS>Do stuff</INSTRUCTIONS>\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Fix the login bug\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        // Should skip AGENTS.md injection and use the real user message
        assert_eq!(meta.title.as_deref(), Some("Fix the login bug"));
    }

    #[test]
    fn parse_session_skips_subagent_sessions() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-04-28T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"subagent-id\",\"cwd\":\"/tmp/project\",\"originator\":\"codex-tui\",\"source\":{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"parent-id\",\"depth\":1,\"agent_role\":\"explorer\"}}}}}\n",
                "{\"timestamp\":\"2026-04-28T10:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Inspect the project\"}}\n"
            ),
        )
        .expect("write");

        assert!(parse_session(&path).is_none());
    }

    #[test]
    fn parse_session_skips_environment_context_injection() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"<environment_context>\\n  <cwd>/tmp/project</cwd>\\n</environment_context>\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Fix the login bug\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        // Should skip environment_context injection and use the real user message
        assert_eq!(meta.title.as_deref(), Some("Fix the login bug"));
    }

    #[test]
    fn parse_session_extracts_vscode_ide_request_as_title() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## Active file: src/main.ts\\n\\n## My request for Codex:\\nFix the session title preview\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Fix the session title preview"));
    }

    #[test]
    fn parse_session_extracts_inline_vscode_ide_request_as_title() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## My request for Codex: Fix the TOC preview\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Fix the TOC preview"));
    }

    #[test]
    fn parse_session_ignores_marker_mentions_before_request_heading() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## Active selection:\\nMy request for Codex: not the prompt\\n\\n## My request for Codex:\\nUse the real request heading\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Use the real request heading"));
    }

    #[test]
    fn parse_session_uses_last_request_heading_when_selection_has_one() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## Active selection: docs/codex-format.md\\n## My request for Codex:\\nselected document content, not the real request\\n\\n## My request for Codex:\\nUse the last request heading\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Use the last request heading"));
    }

    // Known limitation: the IDE marker is matched purely by text, so a
    // "## My request for Codex:" line inside the real request body is treated as
    // a new boundary and only the trailing part is kept. This pins the
    // best-effort behavior; fully fixing it needs structured IDE section data
    // that the Codex VS Code context does not provide.
    #[test]
    fn parse_session_keeps_trailing_part_when_request_body_repeats_heading() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## Active file: foo.ts\\n\\n## My request for Codex:\\nDocument the format, for example:\\n## My request for Codex:\\nand the rest follows.\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("and the rest follows."));
    }

    #[test]
    fn parse_session_skips_vscode_ide_context_without_request() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"# Context from my IDE setup:\\n\\n## Active file: src/main.ts\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Fix the login bug\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Fix the login bug"));
    }

    #[test]
    fn parse_session_falls_back_to_dir_basename() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp/my-project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Hello\"}}\n"
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        // No user message → falls back to dir basename
        assert_eq!(meta.title.as_deref(), Some("my-project"));
    }

    #[test]
    fn parse_session_truncates_long_title() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        let long_msg = "a".repeat(200);
        std::fs::write(
            &path,
            format!(
                "{{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"test-id\",\"cwd\":\"/tmp/p\"}}}}\n\
                 {{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{long_msg}\"}}}}\n",
            ),
        )
        .expect("write");

        let meta = parse_session(&path).unwrap();
        let title = meta.title.unwrap();
        assert!(title.len() <= TITLE_MAX_CHARS + 3); // +3 for "..."
        assert!(title.ends_with("..."));
    }

    #[test]
    fn load_messages_includes_function_call_and_output() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"test-id\",\"cwd\":\"/tmp\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"list files\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":[\\\"ls\\\"]}\",\"call_id\":\"call_1\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:15Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call_1\",\"output\":\"file1.txt\\nfile2.txt\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:16Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Done.\"}]}}\n",
            ),
        )
        .expect("write");

        let msgs = load_messages(&path).expect("load");
        assert_eq!(msgs.len(), 4);

        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content, "list files");

        assert_eq!(msgs[1].role, "assistant");
        assert!(msgs[1].content.contains("[Tool: shell]"));

        assert_eq!(msgs[2].role, "tool");
        assert!(msgs[2].content.contains("file1.txt"));

        assert_eq!(msgs[3].role, "assistant");
        assert_eq!(msgs[3].content, "Done.");
    }

    #[test]
    fn unsafe_metadata_id_stays_readable_and_deletable_without_resume() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("rollout.jsonl");
        std::fs::write(
            temp.path().join("config.toml"),
            format!("sqlite_home = '{}'\n", temp.path().display()),
        )
        .unwrap();
        let id = "bad;echo injected";
        write_codex_session(&path, id, "Still readable");
        let meta = parse_session(&path).unwrap();
        assert_eq!(meta.session_id, id);
        assert!(meta.resume_command.is_none());
        assert!(!load_messages(&path).unwrap().is_empty());
        assert!(delete_session(&root, &path, id).unwrap().source_deleted);
        assert!(!path.exists());
    }

    #[test]
    fn compressed_sessions_load_metadata_messages_and_filename_uuid() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir_all(&root).unwrap();
        let id = "019cc369-bd7c-7891-b371-7b20b4fe0b18";
        let plain = root.join("fixture.jsonl");
        write_codex_session(&plain, id, "压缩会话");
        let content = std::fs::read(&plain).unwrap();
        std::fs::remove_file(&plain).unwrap();
        let path = root.join(format!("rollout-{id}.jsonl.zst"));
        std::fs::write(&path, zstd::stream::encode_all(&content[..], 1).unwrap()).unwrap();
        let sessions = scan_sessions_in_roots(&[root], &ThreadIndex::default());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, id);
        assert_eq!(sessions[0].title.as_deref(), Some("压缩会话"));
        assert_eq!(load_messages(&path).unwrap()[0].content, "压缩会话");

        // Older rollouts may have no session_meta; filename UUID is still valid
        // only after the compressed stream was successfully read and validated.
        let message_only = content.split(|byte| *byte == b'\n').nth(1).unwrap();
        std::fs::write(&path, zstd::stream::encode_all(message_only, 1).unwrap()).unwrap();
        assert_eq!(parse_session(&path).unwrap().session_id, id);
        assert_eq!(load_messages(&path).unwrap().len(), 1);
        std::fs::write(&path, b"invalid zstd").unwrap();
        assert!(parse_session(&path).is_none());
        assert!(load_messages(&path)
            .unwrap_err()
            .contains("Failed to read session file"));
    }

    #[test]
    fn delete_reports_locked_database_as_partial_and_missing_rollout_retry_finishes() {
        let temp = tempdir().unwrap();
        let config_dir = temp.path();
        let root = config_dir.join("sessions");
        std::fs::create_dir(&root).unwrap();
        let sqlite_home = config_dir.join("sqlite-home");
        std::fs::create_dir(&sqlite_home).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!("sqlite_home = '{}'\n", sqlite_home.display()),
        )
        .unwrap();
        let other_db = Connection::open(sqlite_home.join(CODEX_STATE_DB_FILENAME)).unwrap();
        other_db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY); INSERT INTO threads VALUES ('locked-session');").unwrap();
        let id = "locked-session";
        let path = root.join("rollout.jsonl");
        write_codex_session(&path, id, "hello");
        let index = config_dir.join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::write(
            &index,
            format!("{{\"id\":\"{id}\",\"thread_name\":\"delete\"}}\n"),
        )
        .unwrap();
        let conn = Connection::open(config_dir.join(CODEX_STATE_DB_FILENAME)).unwrap();
        conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY); INSERT INTO threads VALUES ('locked-session'); BEGIN IMMEDIATE;").unwrap();
        let partial = delete_session(&root, &path, id).unwrap();
        assert!(partial.source_deleted);
        assert!(partial.cleanup_pending);
        assert!(partial
            .error
            .as_deref()
            .unwrap()
            .contains("content has been deleted"));
        assert!(!path.exists());
        assert!(!std::fs::read_to_string(&index).unwrap().contains(id));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM threads", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            other_db
                .query_row("SELECT COUNT(*) FROM threads", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0,
            "one locked DB must not prevent cleaning another"
        );
        conn.execute_batch("ROLLBACK").unwrap();
        let retried = delete_session(&root, &path, id).unwrap();
        assert!(retried.source_deleted && !retried.cleanup_pending);
        assert!(retried.error.is_none());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM threads", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn delete_attempts_database_cleanup_even_when_index_is_unreadable() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            format!("sqlite_home = '{}'\n", temp.path().display()),
        )
        .unwrap();
        let index = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::create_dir(&index).unwrap();
        let conn = Connection::open(temp.path().join(CODEX_STATE_DB_FILENAME)).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY); INSERT INTO threads VALUES ('s1');",
        )
        .unwrap();
        let missing = root.join("missing.jsonl");
        let partial = delete_session(&root, &missing, "s1").unwrap();
        assert!(partial.source_deleted && partial.cleanup_pending);
        assert!(partial
            .error
            .unwrap()
            .contains(CODEX_SESSION_INDEX_FILENAME));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM threads", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        std::fs::remove_dir(&index).unwrap();
        assert!(
            !delete_session(&root, &missing, "s1")
                .unwrap()
                .cleanup_pending
        );
    }

    #[test]
    fn invalid_config_still_cleans_default_stores_but_reports_unknown_sqlite_location() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(temp.path().join("config.toml"), "sqlite_home = [").unwrap();
        let index = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::write(&index, "{\"id\":\"s1\"}\n").unwrap();
        let result = delete_session_records(&root, &root.join("missing.jsonl"), "s1").unwrap();
        assert!(result.source_deleted && result.cleanup_pending);
        assert!(result.error.unwrap().contains("config.toml"));
        assert!(std::fs::read_to_string(index).unwrap().is_empty());
    }

    // Codex 0.157 DDL from codex-rs/state/*migrations; `threads` is trimmed to
    // the columns a delete touches, everything else is verbatim.
    const STATE_SCHEMA: &str = "
        CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, title TEXT NOT NULL);
        CREATE TABLE thread_dynamic_tools (
            thread_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            name TEXT NOT NULL,
            description TEXT NOT NULL,
            input_schema TEXT NOT NULL,
            PRIMARY KEY(thread_id, position),
            FOREIGN KEY(thread_id) REFERENCES threads(id) ON DELETE CASCADE
        );
        CREATE TABLE thread_spawn_edges (
            parent_thread_id TEXT NOT NULL,
            child_thread_id TEXT NOT NULL PRIMARY KEY,
            status TEXT NOT NULL
        );
        CREATE TABLE thread_attachments (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            attachment_type TEXT NOT NULL,
            identity_key TEXT NOT NULL,
            payload TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            UNIQUE (thread_id, attachment_type, identity_key)
        );
        CREATE TABLE local_thread_catalog (thread_id TEXT PRIMARY KEY);
    ";
    const LOGS_SCHEMA: &str = "
        CREATE TABLE logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            ts_nanos INTEGER NOT NULL,
            level TEXT NOT NULL,
            target TEXT NOT NULL,
            feedback_log_body TEXT,
            module_path TEXT,
            file TEXT,
            line INTEGER,
            thread_id TEXT,
            process_uuid TEXT,
            estimated_bytes INTEGER NOT NULL DEFAULT 0
        );
    ";
    const QUEUE_SCHEMA: &str = "
        CREATE TABLE queued_items (
            id TEXT PRIMARY KEY NOT NULL,
            thread_id TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            queue_order INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE queued_thread_revisions (
            revision INTEGER PRIMARY KEY AUTOINCREMENT,
            thread_id TEXT NOT NULL UNIQUE
        );
        CREATE TRIGGER queued_items_revision_after_insert
        AFTER INSERT ON queued_items
        BEGIN
            INSERT INTO queued_thread_revisions (thread_id)
            VALUES (NEW.thread_id)
            ON CONFLICT(thread_id) DO UPDATE
            SET revision = (SELECT COALESCE(MAX(revision), 0) + 1 FROM queued_thread_revisions);
        END;
        CREATE TRIGGER queued_items_revision_after_delete
        AFTER DELETE ON queued_items
        BEGIN
            INSERT INTO queued_thread_revisions (thread_id)
            VALUES (OLD.thread_id)
            ON CONFLICT(thread_id) DO UPDATE
            SET revision = (SELECT COALESCE(MAX(revision), 0) + 1 FROM queued_thread_revisions);
        END;
    ";
    const MEMORIES_SCHEMA: &str = "
        CREATE TABLE stage1_outputs (
            thread_id TEXT PRIMARY KEY,
            source_updated_at INTEGER NOT NULL,
            raw_memory TEXT NOT NULL,
            rollout_summary TEXT NOT NULL,
            rollout_slug TEXT,
            generated_at INTEGER NOT NULL,
            usage_count INTEGER,
            last_usage INTEGER,
            selected_for_phase2 INTEGER NOT NULL DEFAULT 0,
            selected_for_phase2_source_updated_at INTEGER
        );
        CREATE TABLE jobs (
            kind TEXT NOT NULL,
            job_key TEXT NOT NULL,
            status TEXT NOT NULL,
            worker_id TEXT,
            ownership_token TEXT,
            started_at INTEGER,
            finished_at INTEGER,
            lease_until INTEGER,
            retry_at INTEGER,
            retry_remaining INTEGER NOT NULL,
            last_error TEXT,
            input_watermark INTEGER,
            last_success_watermark INTEGER,
            PRIMARY KEY (kind, job_key)
        );
    ";
    const GOALS_SCHEMA: &str = "
        CREATE TABLE thread_goals (
            thread_id TEXT PRIMARY KEY NOT NULL,
            goal_id TEXT NOT NULL,
            objective TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN (
                'active', 'paused', 'blocked', 'usage_limited', 'budget_limited', 'complete'
            )),
            token_budget INTEGER,
            tokens_used INTEGER NOT NULL DEFAULT 0,
            time_used_seconds INTEGER NOT NULL DEFAULT 0,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE thread_goal_continuation_deferrals (
            thread_id TEXT PRIMARY KEY NOT NULL REFERENCES thread_goals(thread_id) ON DELETE CASCADE
        );
    ";
    const THREAD_HISTORY_SCHEMA: &str = "
        CREATE TABLE thread_turns (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            status TEXT NOT NULL,
            error_json TEXT,
            started_at INTEGER,
            completed_at INTEGER,
            duration_ms INTEGER,
            first_user_item_id TEXT,
            final_agent_item_id TEXT,
            PRIMARY KEY (thread_id, turn_id)
        );
        CREATE TABLE thread_items (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            item_json TEXT NOT NULL,
            PRIMARY KEY (thread_id, turn_id, item_id)
        );
        CREATE TABLE thread_history_projection_state (
            thread_id TEXT PRIMARY KEY,
            next_rollout_byte_offset INTEGER NOT NULL,
            next_rollout_ordinal INTEGER NOT NULL
        );
        CREATE TABLE thread_realtime_items (
            thread_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            item_type TEXT NOT NULL,
            item_json TEXT NOT NULL,
            PRIMARY KEY (thread_id, item_id)
        );
        CREATE TRIGGER thread_realtime_items_projection_cleanup
            AFTER DELETE ON thread_history_projection_state
        BEGIN
            DELETE FROM thread_realtime_items WHERE thread_id = OLD.thread_id;
        END;
    ";

    /// Every per-thread table the delete must clear, per runtime DB.
    const THREAD_TABLES: &[(CodexRuntimeDb, &str, &str)] = &[
        (CodexRuntimeDb::Logs, "logs", "thread_id"),
        (CodexRuntimeDb::Queue, "queued_items", "thread_id"),
        (
            CodexRuntimeDb::Queue,
            "queued_thread_revisions",
            "thread_id",
        ),
        (CodexRuntimeDb::Memories, "stage1_outputs", "thread_id"),
        (CodexRuntimeDb::Memories, "jobs", "job_key"),
        (CodexRuntimeDb::Goals, "thread_goals", "thread_id"),
        (
            CodexRuntimeDb::Goals,
            "thread_goal_continuation_deferrals",
            "thread_id",
        ),
        (CodexRuntimeDb::ThreadHistory, "thread_turns", "thread_id"),
        (CodexRuntimeDb::ThreadHistory, "thread_items", "thread_id"),
        (
            CodexRuntimeDb::ThreadHistory,
            "thread_realtime_items",
            "thread_id",
        ),
        (
            CodexRuntimeDb::ThreadHistory,
            "thread_history_projection_state",
            "thread_id",
        ),
        (CodexRuntimeDb::State, "threads", "id"),
        (CodexRuntimeDb::State, "thread_dynamic_tools", "thread_id"),
        (CodexRuntimeDb::State, "thread_attachments", "thread_id"),
        (
            CodexRuntimeDb::State,
            "thread_spawn_edges",
            "child_thread_id",
        ),
    ];

    fn create_runtime_dbs(home: &Path, dbs: &[CodexRuntimeDb]) {
        for db in dbs {
            let schema = match db {
                CodexRuntimeDb::Logs => LOGS_SCHEMA,
                CodexRuntimeDb::Queue => QUEUE_SCHEMA,
                CodexRuntimeDb::Memories | CodexRuntimeDb::MemoriesV2 => MEMORIES_SCHEMA,
                CodexRuntimeDb::Goals => GOALS_SCHEMA,
                CodexRuntimeDb::ThreadHistory => THREAD_HISTORY_SCHEMA,
                CodexRuntimeDb::State => STATE_SCHEMA,
            };
            let conn = Connection::open(home.join(db.filename())).unwrap();
            // Codex runs its stores in WAL mode.
            let _: String = conn
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .unwrap();
            conn.execute_batch(schema).unwrap();
        }
    }

    /// One row per per-thread table for `id`, like a thread Codex has used.
    fn seed_thread(home: &Path, id: &str, parent: Option<&str>) {
        let open = |db: CodexRuntimeDb| Connection::open(home.join(db.filename())).unwrap();
        let state = open(CodexRuntimeDb::State);
        state
            .execute(
                "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                [id],
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO thread_dynamic_tools VALUES (?1, 0, 'tool', 'd', '{}')",
                [id],
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO thread_attachments VALUES (?1 || '-a', ?1, 'image', 'k', '{}', 0)",
                [id],
            )
            .unwrap();
        state
            .execute("INSERT INTO local_thread_catalog VALUES (?1)", [id])
            .unwrap();
        if let Some(parent) = parent {
            state
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'running')",
                    [parent, id],
                )
                .unwrap();
        }
        open(CodexRuntimeDb::Logs)
            .execute(
                "INSERT INTO logs (ts, ts_nanos, level, target, thread_id) VALUES (0, 0, 'INFO', 't', ?1)",
                [id],
            )
            .unwrap();
        open(CodexRuntimeDb::Queue)
            .execute(
                "INSERT INTO queued_items VALUES (?1 || '-q', ?1, '{}', 0, 0, 0)",
                [id],
            )
            .unwrap();
        let memories = open(CodexRuntimeDb::Memories);
        memories
            .execute(
                "INSERT INTO stage1_outputs (thread_id, source_updated_at, raw_memory, rollout_summary, generated_at, selected_for_phase2) VALUES (?1, 0, 'm', 's', 0, 1)",
                [id],
            )
            .unwrap();
        memories
            .execute(
                "INSERT INTO jobs (kind, job_key, status, retry_remaining) VALUES ('memory_stage1', ?1, 'done', 0)",
                [id],
            )
            .unwrap();
        let goals = open(CodexRuntimeDb::Goals);
        goals
            .execute(
                "INSERT INTO thread_goals (thread_id, goal_id, objective, status, created_at_ms, updated_at_ms) VALUES (?1, 'g', 'o', 'active', 0, 0)",
                [id],
            )
            .unwrap();
        goals
            .execute(
                "INSERT INTO thread_goal_continuation_deferrals VALUES (?1)",
                [id],
            )
            .unwrap();
        let history = open(CodexRuntimeDb::ThreadHistory);
        history
            .execute_batch(&format!(
                "INSERT INTO thread_turns (thread_id, turn_id, rollout_ordinal, status) VALUES ('{id}', 't', 0, 'done');
                 INSERT INTO thread_items VALUES ('{id}', 't', 'i', 0, 0, '{{}}');
                 INSERT INTO thread_realtime_items VALUES ('{id}', 'r', 0, 0, 'x', '{{}}');
                 INSERT INTO thread_history_projection_state VALUES ('{id}', 0, 0);"
            ))
            .unwrap();
    }

    fn count_rows(home: &Path, db: CodexRuntimeDb, table: &str, column: &str, id: &str) -> i64 {
        let conn = Connection::open(home.join(db.filename())).unwrap();
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn codex_home_with_sessions(temp: &Path) -> (PathBuf, PathBuf) {
        let sessions = temp.join("sessions");
        let archived = temp.join("archived_sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived).unwrap();
        std::fs::write(
            temp.join("config.toml"),
            format!("sqlite_home = '{}'\n", temp.display()),
        )
        .unwrap();
        (sessions, archived)
    }

    const ROOT_ID: &str = "019cc369-bd7c-7891-b371-7b20b4fe0b18";
    const CHILD_ID: &str = "029cc369-bd7c-7891-b371-7b20b4fe0b19";
    const GRANDCHILD_ID: &str = "039cc369-bd7c-7891-b371-7b20b4fe0b1a";
    const OTHER_ID: &str = "049cc369-bd7c-7891-b371-7b20b4fe0b1b";
    const OTHER_CHILD_ID: &str = "059cc369-bd7c-7891-b371-7b20b4fe0b1c";

    fn rollout_name(id: &str, extension: &str) -> String {
        format!("rollout-2026-03-06T21-50-12-{id}.{extension}")
    }

    // Stable Codex rust-v0.169.0 migration 0061, from openai/codex
    // 0ada5d8806cdad498230d5b1b2924091e04c8feb (Apache-2.0).
    // Keep STATE_SCHEMA unchanged to retain coverage of older databases.
    const READ_RECEIPTS_SCHEMA: &str = "
        CREATE TABLE thread_read_receipts (
            thread_id TEXT PRIMARY KEY NOT NULL,
            first_unread_turn TEXT,
            revision TEXT NOT NULL,
            last_published_turn TEXT
        );
    ";

    // Codex migration 0063 (Apache-2.0); the new table has no cascade.
    const SESSION_MODEL_IDS_SCHEMA: &str = "
        CREATE TABLE session_model_ids (
            session_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            external_key TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            initial_state TEXT,
            PRIMARY KEY (session_id, kind, external_key),
            UNIQUE (session_id, kind, ordinal),
            CHECK ((ordinal = 0) = (initial_state IS NOT NULL))
        );
    ";

    const STATE_SESSION_ROW_TABLES: &[(&str, &str)] = &[
        ("threads", "id"),
        ("thread_read_receipts", "thread_id"),
        ("session_model_ids", "session_id"),
    ];

    fn insert_session_model_id(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO session_model_ids VALUES (?1, 'test-kind', 'test-key', 0, 'initial')",
            [id],
        )
        .unwrap();
    }

    fn state_with_session_metadata(home: &Path, ids: &[&str]) -> Connection {
        create_runtime_dbs(home, &[CodexRuntimeDb::State]);
        let conn = Connection::open(home.join(CODEX_STATE_DB_FILENAME)).unwrap();
        conn.execute_batch(READ_RECEIPTS_SCHEMA).unwrap();
        conn.execute_batch(SESSION_MODEL_IDS_SCHEMA).unwrap();
        for id in ids {
            conn.execute(
                "INSERT INTO threads (id, rollout_path, title) VALUES (?1, 'rollout.jsonl', 'keep title')",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO thread_read_receipts VALUES (?1, 'unread-turn', 'revision-1', 'published-turn')",
                [id],
            )
            .unwrap();
            insert_session_model_id(&conn, id);
        }
        conn
    }

    #[test]
    fn codex_session_metadata_deletes_target_and_preserves_unrelated_state() {
        let temp = tempdir().unwrap();
        let conn = state_with_session_metadata(temp.path(), &[ROOT_ID, OTHER_ID]);
        let ids = vec![ROOT_ID.to_string()];
        assert_eq!(
            tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids).unwrap(),
            ["thread_read_receipts", "session_model_ids", "threads"]
        );

        delete_thread_rows(
            CodexRuntimeDb::State,
            &temp.path().join(CODEX_STATE_DB_FILENAME),
            &ids,
        )
        .unwrap();
        assert!(tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids)
            .unwrap()
            .is_empty());
        for &(table, column) in STATE_SESSION_ROW_TABLES {
            assert_eq!(
                count_rows(temp.path(), CodexRuntimeDb::State, table, column, ROOT_ID),
                0
            );
            assert_eq!(
                count_rows(temp.path(), CodexRuntimeDb::State, table, column, OTHER_ID),
                1
            );
        }
        let preserved: (String, String, String, String, String) = conn
            .query_row(
                "SELECT threads.title, first_unread_turn, revision, last_published_turn, initial_state
             FROM threads JOIN thread_read_receipts ON thread_id = id
             JOIN session_model_ids ON session_id = id WHERE id = ?1",
                [OTHER_ID],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            preserved,
            (
                "keep title".to_string(),
                "unread-turn".to_string(),
                "revision-1".to_string(),
                "published-turn".to_string(),
                "initial".to_string(),
            )
        );
    }

    #[test]
    fn codex_session_metadata_detects_and_cleans_orphans_without_thread_row() {
        let temp = tempdir().unwrap();
        let conn = state_with_session_metadata(temp.path(), &[OTHER_ID]);
        conn.execute(
            "INSERT INTO thread_read_receipts VALUES (?1, NULL, 'orphan-revision', NULL)",
            [ROOT_ID],
        )
        .unwrap();
        insert_session_model_id(&conn, ROOT_ID);
        let ids = vec![ROOT_ID.to_string()];
        assert_eq!(
            tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids).unwrap(),
            ["thread_read_receipts", "session_model_ids"]
        );

        delete_thread_rows(
            CodexRuntimeDb::State,
            &temp.path().join(CODEX_STATE_DB_FILENAME),
            &ids,
        )
        .unwrap();
        assert!(tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids)
            .unwrap()
            .is_empty());
        assert_eq!(
            count_rows(
                temp.path(),
                CodexRuntimeDb::State,
                "thread_read_receipts",
                "thread_id",
                OTHER_ID
            ),
            1
        );
    }

    #[test]
    fn codex_session_metadata_legacy_database_without_table_still_deletes() {
        let temp = tempdir().unwrap();
        create_runtime_dbs(temp.path(), &[CodexRuntimeDb::State]);
        let conn = Connection::open(temp.path().join(CODEX_STATE_DB_FILENAME)).unwrap();
        assert!(!has_column(&conn, "thread_read_receipts", "thread_id").unwrap());
        assert!(!has_column(&conn, "session_model_ids", "session_id").unwrap());
        for id in [ROOT_ID, OTHER_ID] {
            conn.execute(
                "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                [id],
            )
            .unwrap();
        }
        let ids = vec![ROOT_ID.to_string()];
        delete_thread_rows(
            CodexRuntimeDb::State,
            &temp.path().join(CODEX_STATE_DB_FILENAME),
            &ids,
        )
        .unwrap();
        assert!(tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids)
            .unwrap()
            .is_empty());
        assert_eq!(
            count_rows(
                temp.path(),
                CodexRuntimeDb::State,
                "threads",
                "id",
                OTHER_ID
            ),
            1
        );
        assert!(!has_column(&conn, "thread_read_receipts", "thread_id").unwrap());
        assert!(!has_column(&conn, "session_model_ids", "session_id").unwrap());
    }

    #[test]
    fn codex_session_metadata_batch_failure_rolls_back_and_can_retry() {
        let temp = tempdir().unwrap();
        let conn = state_with_session_metadata(temp.path(), &[ROOT_ID, CHILD_ID, OTHER_ID]);
        conn.execute_batch(&format!(
            "CREATE TRIGGER reject_child_delete BEFORE DELETE ON threads
             WHEN OLD.id = '{CHILD_ID}' BEGIN
                 SELECT RAISE(ABORT, 'blocked child delete');
             END;"
        ))
        .unwrap();
        let ids = vec![ROOT_ID.to_string(), CHILD_ID.to_string()];
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        let error = delete_thread_rows(CodexRuntimeDb::State, &db_path, &ids).unwrap_err();
        assert!(error.contains("blocked child delete"), "{error}");
        for &(table, column) in STATE_SESSION_ROW_TABLES {
            for id in [ROOT_ID, CHILD_ID, OTHER_ID] {
                assert_eq!(
                    count_rows(temp.path(), CodexRuntimeDb::State, table, column, id),
                    1
                );
            }
        }
        assert_eq!(
            tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids).unwrap(),
            ["thread_read_receipts", "session_model_ids", "threads"]
        );

        conn.execute_batch("DROP TRIGGER reject_child_delete")
            .unwrap();
        delete_thread_rows(CodexRuntimeDb::State, &db_path, &ids).unwrap();
        assert!(tables_with_thread_rows(CodexRuntimeDb::State, &conn, &ids)
            .unwrap()
            .is_empty());
        for &(table, column) in STATE_SESSION_ROW_TABLES {
            for id in [ROOT_ID, CHILD_ID] {
                assert_eq!(
                    count_rows(temp.path(), CodexRuntimeDb::State, table, column, id),
                    0
                );
            }
            assert_eq!(
                count_rows(temp.path(), CodexRuntimeDb::State, table, column, OTHER_ID),
                1
            );
        }
    }

    #[test]
    fn delete_clears_the_spawned_subtree_from_every_runtime_db_after_backing_them_up() {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let (sessions, archived) = codex_home_with_sessions(home);
        let all_dbs = [
            CodexRuntimeDb::Logs,
            CodexRuntimeDb::Queue,
            CodexRuntimeDb::Memories,
            CodexRuntimeDb::Goals,
            CodexRuntimeDb::ThreadHistory,
            CodexRuntimeDb::State,
        ];
        create_runtime_dbs(home, &all_dbs);
        // Like a running-then-closed Codex, keep a writer open so the seeded
        // rows are still in the -wal file when the backup is taken.
        let wal_writer = Connection::open(home.join(CODEX_STATE_DB_FILENAME)).unwrap();
        seed_thread(home, ROOT_ID, None);
        seed_thread(home, CHILD_ID, Some(ROOT_ID));
        seed_thread(home, GRANDCHILD_ID, Some(CHILD_ID));
        seed_thread(home, OTHER_ID, None);
        seed_thread(home, OTHER_CHILD_ID, Some(OTHER_ID));

        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
        write_codex_session(&child, CHILD_ID, "child");
        let grandchild = archived.join(rollout_name(GRANDCHILD_ID, "jsonl.zst"));
        std::fs::write(&grandchild, b"compressed").unwrap();
        let other = sessions.join(rollout_name(OTHER_ID, "jsonl"));
        write_codex_session(&other, OTHER_ID, "other");
        let other_line = format!(r#"{{"id":"{OTHER_ID}","thread_name":"Keep"}}"#);
        std::fs::write(
            home.join(CODEX_SESSION_INDEX_FILENAME),
            format!(
                "{{\"id\":\"{ROOT_ID}\",\"thread_name\":\"Root\"}}\n{{\"id\":\"{CHILD_ID}\",\"thread_name\":\"Child\"}}\n{other_line}\n"
            ),
        )
        .unwrap();

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "{:?}",
            result.error
        );

        for (db, table, column) in THREAD_TABLES {
            for id in [ROOT_ID, CHILD_ID, GRANDCHILD_ID] {
                assert_eq!(
                    count_rows(home, *db, table, column, id),
                    0,
                    "{table} still holds {id}"
                );
            }
            for id in [OTHER_ID, OTHER_CHILD_ID] {
                assert_eq!(
                    count_rows(home, *db, table, column, id),
                    if *table == "thread_spawn_edges" && id == OTHER_ID {
                        0
                    } else {
                        1
                    },
                    "{table} lost unrelated {id}"
                );
            }
        }
        // Left alone until it has been verified on a real machine.
        assert_eq!(
            count_rows(
                home,
                CodexRuntimeDb::State,
                "local_thread_catalog",
                "thread_id",
                ROOT_ID
            ),
            1
        );
        // The deleted memories fed phase 2, so a re-consolidation is queued.
        assert_eq!(
            count_rows(
                home,
                CodexRuntimeDb::Memories,
                "jobs",
                "kind",
                "memory_consolidate_global"
            ),
            1
        );

        assert!(!main.exists() && !child.exists() && !grandchild.exists());
        assert!(other.exists());
        let index = std::fs::read_to_string(home.join(CODEX_SESSION_INDEX_FILENAME)).unwrap();
        assert_eq!(index, format!("{other_line}\n"));

        let generations: Vec<_> = std::fs::read_dir(home.join("session-delete-backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(generations.len(), 1);
        for db in all_dbs {
            assert!(
                generations[0].join("0").join(db.filename()).is_file(),
                "{} was not backed up",
                db.filename()
            );
        }
        let backup =
            Connection::open(generations[0].join("0").join(CODEX_STATE_DB_FILENAME)).unwrap();
        let backed_up: i64 = backup
            .query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(backed_up, 5);
        drop(backup);
        drop(wal_writer);
    }

    #[test]
    fn a_failed_store_keeps_the_spawn_graph_until_a_retry_finishes() {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let (sessions, _) = codex_home_with_sessions(home);
        create_runtime_dbs(
            home,
            &[
                CodexRuntimeDb::Logs,
                CodexRuntimeDb::Queue,
                CodexRuntimeDb::Memories,
                CodexRuntimeDb::Goals,
                CodexRuntimeDb::ThreadHistory,
                CodexRuntimeDb::State,
            ],
        );
        seed_thread(home, ROOT_ID, None);
        seed_thread(home, CHILD_ID, Some(ROOT_ID));
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
        write_codex_session(&child, CHILD_ID, "child");

        let locker = Connection::open(home.join(CodexRuntimeDb::Logs.filename())).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let partial = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(partial.source_deleted && partial.cleanup_pending);
        assert!(partial.error.unwrap().contains("logs_2.sqlite"));
        assert!(!main.exists() && !child.exists());
        // Threads and edges stay so the retry can rediscover the child.
        assert_eq!(
            count_rows(home, CodexRuntimeDb::State, "threads", "id", CHILD_ID),
            1
        );
        assert_eq!(
            count_rows(
                home,
                CodexRuntimeDb::State,
                "thread_spawn_edges",
                "child_thread_id",
                CHILD_ID
            ),
            1
        );

        locker.execute_batch("ROLLBACK;").unwrap();
        let retried = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            retried.source_deleted && !retried.cleanup_pending,
            "{:?}",
            retried.error
        );
        for (db, table, column) in THREAD_TABLES {
            for id in [ROOT_ID, CHILD_ID] {
                assert_eq!(
                    count_rows(home, *db, table, column, id),
                    0,
                    "{table} still holds {id}"
                );
            }
        }
    }

    #[test]
    fn first_delete_records_an_offline_sqlite_home_until_it_reconnects() {
        let temp = tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let (sessions, _) = codex_home_with_sessions(&home);
        let secondary = home.join("secondary");
        let offline = home.join("disconnected");
        std::fs::create_dir(&offline).unwrap();
        create_runtime_dbs(&offline, &[CodexRuntimeDb::State]);
        let conn = Connection::open(offline.join(CODEX_STATE_DB_FILENAME)).unwrap();
        for id in [ROOT_ID, OTHER_ID] {
            conn.execute(
                "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                [id],
            )
            .unwrap();
        }
        drop(conn);
        let config = home.join("config.toml");
        std::fs::write(
            &config,
            format!("sqlite_home = '{}'\n", secondary.display()),
        )
        .unwrap();
        let source = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&source, ROOT_ID, "root");

        let first = delete_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(first.source_deleted && first.cleanup_pending, "{first:?}");
        assert!(!source.exists());
        let journal = pending_thread_ids_path(&home, ROOT_ID);
        let Some(PendingDeleteFile::Current(entry)) = read_pending_delete(&journal).unwrap() else {
            panic!("expected a durable retry");
        };
        assert!(entry.sqlite_homes.contains(&secondary));

        // The user can select another directory while this one is offline.
        std::fs::write(&config, format!("sqlite_home = '{}'\n", home.display())).unwrap();
        let pending = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(pending.cleanup_pending, "{pending:?}");
        assert!(!pending.cleanup_unjournaled);
        std::fs::rename(&offline, &secondary).unwrap();
        let completed = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(
            completed.source_deleted && !completed.cleanup_pending,
            "{completed:?}"
        );
        assert!(!journal.exists());
        assert_eq!(
            count_rows(&secondary, CodexRuntimeDb::State, "threads", "id", ROOT_ID),
            0
        );
        assert_eq!(
            count_rows(&secondary, CodexRuntimeDb::State, "threads", "id", OTHER_ID),
            1
        );
    }

    #[test]
    fn a_failed_secondary_home_retries_with_the_persisted_home_and_child_ids() {
        let temp = tempdir().unwrap();
        let config_dir = temp.path();
        let (sessions, _) = codex_home_with_sessions(config_dir);
        let secondary = config_dir.join("secondary");
        std::fs::create_dir(&secondary).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!("sqlite_home = '{}'\n", secondary.display()),
        )
        .unwrap();
        create_runtime_dbs(config_dir, &[CodexRuntimeDb::State]);
        create_runtime_dbs(&secondary, &[CodexRuntimeDb::State]);
        let primary = Connection::open(config_dir.join(CODEX_STATE_DB_FILENAME)).unwrap();
        primary
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'running')",
                [ROOT_ID, CHILD_ID],
            )
            .unwrap();
        let external = Connection::open(secondary.join(CODEX_STATE_DB_FILENAME)).unwrap();
        for id in [CHILD_ID, OTHER_ID] {
            external
                .execute(
                    "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                    [id],
                )
                .unwrap();
        }
        external
            .execute_batch(&format!(
                "CREATE TRIGGER fail_child_delete BEFORE DELETE ON threads
             WHEN OLD.id = '{CHILD_ID}' BEGIN SELECT RAISE(ABORT, 'blocked child'); END;"
            ))
            .unwrap();
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");

        let partial = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(partial.source_deleted && partial.cleanup_pending);
        assert!(partial.error.unwrap().contains("blocked child"));
        assert!(spawned_descendants(&primary, ROOT_ID).unwrap().is_empty());
        let pending = pending_thread_ids_path(config_dir, ROOT_ID);
        assert!(pending.is_file());

        // A config change during a partial delete must not abandon the first
        // SQLite home, even if the current graph no longer names this child.
        let replacement = config_dir.join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!("sqlite_home = '{}'\n", replacement.display()),
        )
        .unwrap();
        create_runtime_dbs(&replacement, &[CodexRuntimeDb::State]);
        let replacement_db = Connection::open(replacement.join(CODEX_STATE_DB_FILENAME)).unwrap();
        replacement_db
            .execute(
                "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                [ROOT_ID],
            )
            .unwrap();

        let still_pending = cleanup_deleted_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(still_pending.cleanup_pending);
        assert!(still_pending.error.unwrap().contains("blocked child"));
        assert!(pending.is_file());
        assert_eq!(
            count_rows(
                &replacement,
                CodexRuntimeDb::State,
                "threads",
                "id",
                ROOT_ID
            ),
            0
        );
        external
            .execute_batch("DROP TRIGGER fail_child_delete")
            .unwrap();
        drop(external);
        let disconnected = config_dir.join("disconnected");
        std::fs::rename(&secondary, &disconnected).unwrap();
        let offline = cleanup_deleted_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(offline.cleanup_pending);
        assert!(offline.error.unwrap().contains("SQLite 目录暂不可用"));
        assert!(pending.is_file());
        std::fs::rename(disconnected, &secondary).unwrap();
        let retried = cleanup_deleted_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(!retried.cleanup_pending, "{:?}", retried.error);
        assert_eq!(
            count_rows(&secondary, CodexRuntimeDb::State, "threads", "id", CHILD_ID),
            0
        );
        assert_eq!(
            count_rows(&secondary, CodexRuntimeDb::State, "threads", "id", OTHER_ID),
            1
        );
        assert!(!pending_thread_ids_path(config_dir, ROOT_ID).exists());
    }

    fn add_spawned_child(config_dir: &Path, child: &Path) {
        write_codex_session(child, CHILD_ID, "child");
        let db = Connection::open(config_dir.join(CODEX_STATE_DB_FILENAME)).unwrap();
        db.execute(
            "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'running')",
            [ROOT_ID, CHILD_ID],
        )
        .unwrap();
    }

    #[test]
    fn failure_to_write_either_receipt_preserves_the_missing_rollout_retry() {
        for restore_child in [false, true] {
            let temp = tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let (sessions, _) = codex_home_with_sessions(&home);
            create_runtime_dbs(&home, &[CodexRuntimeDb::State]);
            let source = sessions.join(rollout_name(ROOT_ID, "jsonl"));
            let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
            add_spawned_child(&home, &child);
            let cleanup = SessionCleanup::prepare(&sessions, &source, ROOT_ID, true)
                .unwrap()
                .unwrap();
            let journal = cleanup.journal_path.clone();
            let fallback = fallback_pending_delete_path(&home, ROOT_ID);
            std::fs::create_dir_all(&journal).unwrap();
            std::fs::create_dir_all(&fallback).unwrap();
            let failure = cleanup.run_missing_source();
            assert!(
                failure.source_deleted && failure.cleanup_pending && failure.cleanup_unjournaled
            );
            assert!(child.is_file());
            assert!(!home.join("session-delete-backups").exists());
            std::fs::remove_dir(&journal).unwrap();
            std::fs::remove_dir(&fallback).unwrap();

            if restore_child {
                record_restore_for_test(&home, &[CHILD_ID]);
                let result = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
                assert!(result.cleanup_cancelled && !result.cleanup_pending);
                assert!(child.is_file());
            } else {
                let result = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
                assert!(!result.cleanup_pending, "{:?}", result.error);
                assert!(!child.exists());
            }
            assert!(!journal.exists());
        }
    }

    #[test]
    fn fallback_receipt_survives_reopen_and_respects_later_restores() {
        for restore_child in [false, true] {
            let temp = tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let (sessions, _) = codex_home_with_sessions(&home);
            let roots = std::slice::from_ref(&sessions);
            create_runtime_dbs(&home, &[CodexRuntimeDb::State]);
            let source = sessions.join(rollout_name(ROOT_ID, "jsonl"));
            let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
            add_spawned_child(&home, &child);
            let journal = pending_thread_ids_path(&home, ROOT_ID);
            std::fs::create_dir_all(&journal).unwrap();
            // Filesystem obstruction prevents backup after the fallback is saved.
            let blocked_backup = session_delete_backup_root(&home);
            std::fs::write(&blocked_backup, b"temporarily blocked").unwrap();
            let pending = delete_session(&sessions, &source, ROOT_ID).unwrap();
            assert!(pending.cleanup_pending && !pending.cleanup_unjournaled);
            assert!(child.is_file());
            let fallback = fallback_pending_delete_path(&home, ROOT_ID);
            assert!(fallback.is_file());
            assert_eq!(list_pending_deletes(roots).sessions[0].session_id, ROOT_ID);

            std::fs::remove_file(&blocked_backup).unwrap();
            if restore_child {
                record_restore_for_test(&home, &[CHILD_ID]);
            }
            let retried = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
            assert!(!retried.cleanup_pending, "{:?}", retried.error);
            assert_eq!(retried.cleanup_cancelled, restore_child);
            assert_eq!(child.is_file(), restore_child);
            assert!(list_pending_deletes(roots).sessions.is_empty());
            assert!(
                journal.is_dir(),
                "must not remove the obstructing directory"
            );
            assert_eq!(fallback.is_file(), restore_child);
        }
    }

    #[test]
    fn blocked_primary_receipt_directory_does_not_hide_a_readable_fallback() {
        let temp = tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let (sessions, _) = codex_home_with_sessions(&home);
        let source = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
        create_runtime_dbs(&home, &[CodexRuntimeDb::State]);
        add_spawned_child(&home, &child);
        record_restore_for_test(&home, &[OTHER_ID]);

        // Fail the cleanup after recording a durable fallback, then make the
        // primary directory itself unreadable as a receipt store.
        let primary = pending_thread_ids_path(&home, ROOT_ID);
        std::fs::create_dir_all(&primary).unwrap();
        let blocked_backup = session_delete_backup_root(&home);
        std::fs::write(&blocked_backup, b"temporarily blocked").unwrap();
        let pending = delete_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(pending.cleanup_pending && !pending.cleanup_unjournaled);
        std::fs::remove_dir(&primary).unwrap();
        let primary_dir = pending_delete_dir(&home);
        std::fs::remove_dir(&primary_dir).unwrap();
        std::fs::write(&primary_dir, b"not a directory").unwrap();

        let roots = std::slice::from_ref(&sessions);
        let pending = list_pending_deletes(roots);
        assert_eq!(pending.sessions.len(), 1);
        assert_eq!(pending.sessions[0].session_id, ROOT_ID);
        assert_eq!(pending.warnings.len(), 1);
        assert!(pending.warnings[0].contains("无法列出会话删除记录"));

        std::fs::remove_file(blocked_backup).unwrap();
        let result = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(
            !result.cleanup_pending && !result.cleanup_cancelled,
            "{:?}",
            result.error
        );
        assert!(!child.exists());
        assert!(list_pending_deletes(roots).sessions.is_empty());
        assert!(primary_dir.is_file());
    }

    #[test]
    fn retry_checks_restores_against_rediscovered_descendants() {
        let temp = tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let (sessions, _) = codex_home_with_sessions(&home);
        let source = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
        SessionCleanup::prepare(&sessions, &source, ROOT_ID, true)
            .unwrap()
            .unwrap()
            .persist_pending()
            .unwrap();
        create_runtime_dbs(&home, &[CodexRuntimeDb::State]);
        add_spawned_child(&home, &child);
        record_restore_for_test(&home, &[CHILD_ID]);
        let roots = [sessions.clone()];
        assert_eq!(list_pending_deletes(&roots).sessions.len(), 1);
        let result = cleanup_deleted_session(&sessions, &source, ROOT_ID).unwrap();
        assert!(result.cleanup_cancelled && !result.cleanup_pending);
        assert!(child.is_file());
        assert!(list_pending_deletes(&roots).sessions.is_empty());
    }

    #[test]
    fn retries_accept_legacy_journals_without_a_sqlite_home_list() {
        for legacy_array in [false, true] {
            let temp = tempdir().unwrap();
            let (sessions, _) = codex_home_with_sessions(temp.path());
            let path = sessions.join(rollout_name(ROOT_ID, "jsonl"));
            let child = sessions.join(rollout_name(CHILD_ID, "jsonl"));
            write_codex_session(&child, CHILD_ID, "child");
            let journal = if legacy_array {
                json!([ROOT_ID, CHILD_ID])
            } else {
                json!({
                    "session_id": ROOT_ID,
                    "root": sessions,
                    "relative_path": path.strip_prefix(&sessions).unwrap(),
                    "title": "original delete",
                    "thread_ids": [ROOT_ID, CHILD_ID],
                })
            };
            let pending = pending_thread_ids_path(temp.path(), ROOT_ID);
            crate::config::atomic_write(&pending, &serde_json::to_vec(&journal).unwrap()).unwrap();
            let retried = cleanup_deleted_session(&sessions, &path, ROOT_ID).unwrap();
            assert!(!retried.cleanup_pending, "{:?}", retried.error);
            assert!(!pending.exists());
            assert!(!child.exists());
        }
    }

    fn session_backup_generations(home: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(home.join("session-delete-backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn delete_backs_up_every_rollout_with_a_verified_manifest() {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let (sessions, archived) = codex_home_with_sessions(home);
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        // A compressed archived copy of the same session is backed up too.
        let archived_copy = archived.join(rollout_name(ROOT_ID, "jsonl.zst"));
        std::fs::write(&archived_copy, b"\x28\xb5\x2f\xfdarchived").unwrap();
        let main_bytes = std::fs::read(&main).unwrap();
        let expected_title = parse_session(&main).and_then(|meta| meta.title);
        assert!(expected_title.is_some());

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(!result.cleanup_pending, "{:?}", result.error);
        assert!(!main.exists() && !archived_copy.exists());

        let generations = session_backup_generations(home);
        assert_eq!(generations.len(), 1);
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(generations[0].join(SESSION_BACKUP_MANIFEST)).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["version"], json!(1));
        assert_eq!(manifest["threadIds"], json!([ROOT_ID]));
        // The restore list names the session by its title.
        assert_eq!(manifest["title"], json!(expected_title));
        let rollouts = manifest["rollouts"].as_array().unwrap();
        assert_eq!(rollouts.len(), 2);
        let main_entry = rollouts
            .iter()
            .find(|entry| entry["originalPath"] == json!(main.to_string_lossy()))
            .expect("main rollout in manifest");
        let copy = generations[0].join(main_entry["backupFile"].as_str().unwrap());
        assert_eq!(std::fs::read(&copy).unwrap(), main_bytes);
        assert_eq!(main_entry["size"], json!(main_bytes.len()));
        assert_eq!(
            main_entry["sha256"],
            json!(format!("{:x}", Sha256::digest(&main_bytes)))
        );
        assert!(rollouts.iter().any(|entry| entry["backupFile"]
            .as_str()
            .is_some_and(|file| file.ends_with(".jsonl.zst"))));
    }

    #[test]
    fn a_failed_backup_deletes_nothing() {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let (sessions, _) = codex_home_with_sessions(home);
        create_runtime_dbs(home, &[CodexRuntimeDb::State]);
        Connection::open(home.join(CODEX_STATE_DB_FILENAME))
            .unwrap()
            .execute(
                "INSERT INTO threads VALUES (?1, 'rollout.jsonl', 'title')",
                [ROOT_ID],
            )
            .unwrap();
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        // A file where the backup directory has to go.
        std::fs::write(home.join("session-delete-backups"), b"").unwrap();

        let error = delete_session(&sessions, &main, ROOT_ID).unwrap_err();
        assert!(error.contains("Failed to back up"), "{error}");
        assert!(main.exists());
        assert_eq!(
            count_rows(home, CodexRuntimeDb::State, "threads", "id", ROOT_ID),
            1
        );
    }

    fn meta_line(id: &str) -> String {
        json!({
            "timestamp": "2026-03-06T21:50:12Z",
            "type": "session_meta",
            "payload": {"id": id, "cwd": "/tmp/project"}
        })
        .to_string()
    }

    fn message_line(role: &str, content: Value) -> String {
        json!({
            "timestamp": "2026-03-06T21:50:13Z",
            "type": "response_item",
            "payload": {"type": "message", "role": role, "content": content}
        })
        .to_string()
    }

    fn tool_output_line(output: Value) -> String {
        json!({
            "timestamp": "2026-03-06T21:50:14Z",
            "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call_1", "output": output}
        })
        .to_string()
    }

    fn write_rollout(path: &Path, lines: &[String]) {
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    fn generous_limits() -> MessageLimits {
        MessageLimits {
            retained_bytes: 1 << 20,
            tool_output_bytes: 1 << 20,
        }
    }

    fn set_modified(path: &Path, seconds: u64) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn a_rollout_far_larger_than_the_decode_caps_loads_to_its_last_message() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout.jsonl");
        let lines: Vec<String> = (0..50)
            .map(|index| message_line("user", json!(format!("message {index}"))))
            .collect();
        write_rollout(&path, &lines);
        let file_len = std::fs::metadata(&path).unwrap().len();
        // Input and decoded caps far below the file size only bind zstd streams.
        let lines = open_lines_with_limits(&path, file_len / 4, file_len / 4, 1024).unwrap();
        let messages = collect_messages(lines, generous_limits()).unwrap();
        assert_eq!(messages.len(), 50);
        assert_eq!(messages[49].content, "message 49");
        assert!(messages.iter().all(|message| !message.truncated));
    }

    #[test]
    fn an_oversized_record_becomes_a_notice_and_the_rest_still_loads() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout.jsonl");
        // Codex writes an image prompt twice: as the message and as an event.
        let event = json!({
            "timestamp": "2026-03-06T21:50:13Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "x", "images": ["y".repeat(400)]}
        });
        write_rollout(
            &path,
            &[
                message_line("user", json!("before")),
                message_line("user", json!("x".repeat(400))),
                event.to_string(),
                format!("{{\"unknown\":\"{}\"}}", "z".repeat(400)),
                message_line("assistant", json!("after")),
            ],
        );
        let lines = open_lines_with_limits(&path, u64::MAX, u64::MAX, 256).unwrap();
        let messages = collect_messages(lines, generous_limits()).unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message.role.as_str())
            .collect();
        assert_eq!(roles, ["user", NOTICE_ROLE, NOTICE_ROLE, "assistant"]);
        assert!(messages[1].truncated);
        assert!(
            messages[1]
                .content
                .contains("的消息，超过单条显示上限，未显示"),
            "{}",
            messages[1].content
        );
        // A line that cannot be classified is reported, not dropped.
        assert!(
            messages[2].content.contains("的记录"),
            "{}",
            messages[2].content
        );
        assert_eq!(messages[3].content, "after");
    }

    #[test]
    fn the_retained_budget_bounds_the_reply_and_counts_what_it_hides() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout.jsonl");
        let lines: Vec<String> = (0..10)
            .map(|index| message_line("user", json!(format!("0123456789ABCDEFGHIJ{index}"))))
            .collect();
        write_rollout(&path, &lines);
        let lines = open_lines_with_limits(&path, u64::MAX, u64::MAX, 1024).unwrap();
        let messages = collect_messages(
            lines,
            MessageLimits {
                retained_bytes: 50,
                tool_output_bytes: 1024,
            },
        )
        .unwrap();
        let (notice, shown) = messages.split_last().unwrap();
        assert_eq!(shown.len(), 2);
        let shown_bytes: usize = shown.iter().map(|message| message.content.len()).sum();
        assert!(shown_bytes <= 50);
        assert_eq!(notice.role, NOTICE_ROLE);
        assert!(notice.truncated);
        assert!(
            notice.content.contains("后续 8 条消息未显示"),
            "{}",
            notice.content
        );
    }

    #[test]
    fn a_long_tool_output_keeps_its_head_on_a_char_boundary() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout.jsonl");
        write_rollout(&path, &[tool_output_line(json!("你好世界".repeat(10)))]);
        let lines = open_lines_with_limits(&path, u64::MAX, u64::MAX, 1024).unwrap();
        let messages = collect_messages(
            lines,
            MessageLimits {
                retained_bytes: 1 << 20,
                tool_output_bytes: 10,
            },
        )
        .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "tool");
        assert!(messages[0].truncated);
        // 10 bytes falls inside the fourth character; the cut moves back to 9.
        assert_eq!(messages[0].content, "你好世\n…[已截断 111 字节]");
    }

    #[test]
    fn images_leave_a_placeholder_instead_of_vanishing() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout.jsonl");
        let image = json!({"type": "input_image", "image_url": "data:image/png;base64,AAAA"});
        write_rollout(
            &path,
            &[
                message_line(
                    "user",
                    json!([{"type": "input_text", "text": "看看这个"}, image.clone()]),
                ),
                message_line("user", json!([image.clone()])),
                tool_output_line(json!([{"type": "input_text", "text": "截图如下"}, image])),
            ],
        );
        let contents: Vec<String> = load_messages(&path)
            .unwrap()
            .into_iter()
            .map(|message| message.content)
            .collect();
        assert_eq!(contents, ["看看这个\n[图片]", "[图片]", "截图如下\n[图片]"]);
    }

    #[test]
    fn an_oversized_record_keeps_the_session_listed_and_dated_by_its_file() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        let path = root.join(rollout_name(ROOT_ID, "jsonl"));
        // The last record is over the per-line cap and longer than the tail
        // window, so it can supply neither metadata nor a timestamp.
        write_rollout(
            &path,
            &[
                meta_line(ROOT_ID),
                message_line("user", json!("Keep me listed")),
                tool_output_line(json!("z".repeat(16 * 1024 * 1024))),
            ],
        );
        let modified = unix_millis(std::fs::metadata(&path).unwrap().modified().unwrap());
        let sessions = scan_sessions_in_roots(&[root], &ThreadIndex::default());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("Keep me listed"));
        assert!(modified.is_some());
        assert_eq!(sessions[0].last_active_at, modified);
    }

    #[test]
    fn rollback_copies_fold_into_the_rollout_the_state_db_names() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        std::fs::create_dir(&root).unwrap();
        let original = root.join(rollout_name(ROOT_ID, "jsonl"));
        let rolled_back = root.join(format!(
            "rollout-2026-03-07T09-00-00-{ROOT_ID}_{OTHER_ID}.jsonl"
        ));
        write_codex_session(&original, ROOT_ID, "original");
        write_codex_session(&rolled_back, ROOT_ID, "rolled back");
        set_modified(&original, 1_000_000);
        set_modified(&rolled_back, 2_000_000);

        let mut threads = ThreadIndex::default();
        threads.rollouts.insert(
            ROOT_ID.to_string(),
            ThreadRollout {
                path: original.clone(),
                archived: false,
            },
        );
        let sessions = scan_sessions_in_roots(std::slice::from_ref(&root), &threads);
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].source_path.as_deref().map(PathBuf::from),
            Some(original)
        );

        // Without the state DB, the most recently written copy wins.
        let sessions = scan_sessions_in_roots(&[root], &ThreadIndex::default());
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].source_path.as_deref().map(PathBuf::from),
            Some(rolled_back)
        );
    }

    #[test]
    fn deleting_a_folded_row_removes_every_copy() {
        let temp = tempdir().unwrap();
        let (sessions, archived) = codex_home_with_sessions(temp.path());
        let original = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        let rolled_back = sessions.join(format!(
            "rollout-2026-03-07T09-00-00-{ROOT_ID}_{OTHER_ID}.jsonl"
        ));
        let archived_copy = archived.join(rollout_name(ROOT_ID, "jsonl"));
        for path in [&original, &rolled_back, &archived_copy] {
            write_codex_session(path, ROOT_ID, "copy");
        }
        let result = delete_session(&sessions, &rolled_back, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "{:?}",
            result.error
        );
        assert!(!original.exists() && !rolled_back.exists() && !archived_copy.exists());
    }

    #[test]
    fn archived_comes_from_the_archive_folder_or_the_state_db() {
        let temp = tempdir().unwrap();
        let (active, archived) = codex_home_with_sessions(temp.path());
        let in_archive = archived.join(rollout_name(ROOT_ID, "jsonl"));
        let flagged = active.join(rollout_name(CHILD_ID, "jsonl"));
        let plain = active.join(rollout_name(OTHER_ID, "jsonl"));
        write_codex_session(&in_archive, ROOT_ID, "in archive");
        write_codex_session(&flagged, CHILD_ID, "flagged");
        write_codex_session(&plain, OTHER_ID, "plain");
        let mut threads = ThreadIndex::default();
        threads.rollouts.insert(
            CHILD_ID.to_string(),
            ThreadRollout {
                path: flagged,
                archived: true,
            },
        );
        let archived_by_id: HashMap<String, bool> =
            scan_sessions_in_roots(&[active, archived], &threads)
                .into_iter()
                .map(|session| (session.session_id, session.archived))
                .collect();
        assert!(archived_by_id[ROOT_ID]);
        assert!(archived_by_id[CHILD_ID]);
        assert!(!archived_by_id[OTHER_ID]);
    }

    #[test]
    fn thread_rollouts_come_from_the_state_db_and_tolerate_other_schemas() {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0, title TEXT NOT NULL);
                 INSERT INTO threads VALUES ('active', 'sessions/a.jsonl', 0, 't');
                 INSERT INTO threads VALUES ('stored', 'archived_sessions/b.jsonl', 1, 't');",
            )
            .unwrap();
        let rollouts = load_thread_rollouts_from_db(&db_path, temp.path());
        assert_eq!(
            rollouts["active"].path,
            temp.path().join("sessions/a.jsonl")
        );
        assert!(!rollouts["active"].archived);
        assert!(rollouts["stored"].archived);

        let trimmed = temp.path().join("trimmed.sqlite");
        Connection::open(&trimmed)
            .unwrap()
            .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT);")
            .unwrap();
        assert!(load_thread_rollouts_from_db(&trimmed, temp.path()).is_empty());
    }

    #[test]
    fn a_fork_replaying_a_sub_agent_record_stays_listed() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("fork.jsonl");
        let replayed_parent = json!({
            "timestamp": "2026-03-06T21:50:12Z",
            "type": "session_meta",
            "payload": {
                "id": "parent-id",
                "cwd": "/tmp/project",
                "source": {"subagent": {"thread_spawn": {"parent_thread_id": "root", "depth": 1}}}
            }
        });
        write_rollout(
            &path,
            &[
                meta_line("fork-id"),
                replayed_parent.to_string(),
                message_line("user", json!("My own fork")),
            ],
        );
        let meta = parse_session(&path).expect("the user's fork is listed");
        assert_eq!(meta.session_id, "fork-id");
        assert_eq!(meta.title.as_deref(), Some("My own fork"));
    }

    #[test]
    fn guardian_and_memory_threads_are_hidden_like_sub_agents() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("internal.jsonl");
        for payload in [
            json!({"id": "g", "cwd": "/tmp", "thread_source": "guardian_review"}),
            json!({"id": "m", "cwd": "/tmp", "thread_source": "memory_consolidation"}),
            json!({"id": "i", "cwd": "/tmp", "source": {"internal": "memory_consolidation"}}),
            json!({"id": "s", "cwd": "/tmp", "source": {"subagent": "review"}}),
        ] {
            let meta = json!({
                "timestamp": "2026-03-06T21:50:12Z",
                "type": "session_meta",
                "payload": payload.clone()
            });
            write_rollout(
                &path,
                &[
                    meta.to_string(),
                    message_line("user", json!("internal prompt")),
                ],
            );
            assert!(parse_session(&path).is_none(), "{payload}");
        }
        // A thread the user started is not internal.
        let user = json!({"id": "u", "cwd": "/tmp", "source": "vscode", "thread_source": "user"});
        assert!(!is_internal_session(&user));
    }

    const HISTORY_FIXTURE: &str = concat!(
        "{\"session_id\":\"keep\",\"ts\":1,\"text\":\"a\"}\r\n",
        "{\"session_id\":\"drop\",\"ts\":2,\"text\":\"b\"}\r\n",
        "not json at all\n",
        "{\"session_id\":\"drop-child\",\"ts\":3,\"text\":\"c\"}\n",
        "{\"session_id\":\"keep\",\"ts\":4,\"text\":\"d\"}",
    );

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn history_cleanup_removes_only_those_sessions_and_keeps_every_other_byte() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(CODEX_HISTORY_FILENAME);
        std::fs::write(&path, HISTORY_FIXTURE).unwrap();

        assert_eq!(
            remove_sessions_from_history(&path, &ids(&["drop", "drop-child"]), None).unwrap(),
            HistoryCleanup::Done
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            concat!(
                "{\"session_id\":\"keep\",\"ts\":1,\"text\":\"a\"}\r\n",
                "not json at all\n",
                "{\"session_id\":\"keep\",\"ts\":4,\"text\":\"d\"}",
            )
        );
        assert!(!history_mentions(&path, &ids(&["drop", "drop-child"])).unwrap());
        assert!(history_mentions(&path, &ids(&["keep"])).unwrap());

        // A missing history means Codex never saved one: nothing to clean.
        let missing = temp.path().join("missing").join(CODEX_HISTORY_FILENAME);
        remove_sessions_from_history(&missing, &ids(&["drop"]), None).unwrap();
        assert!(!history_mentions(&missing, &ids(&["drop"])).unwrap());
    }

    #[test]
    fn history_cleanup_writes_nothing_when_the_file_changed_after_it_was_read() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(CODEX_HISTORY_FILENAME);
        std::fs::write(&path, HISTORY_FIXTURE).unwrap();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let plan = plan_history_rewrite(&mut file, &ids(&["drop"]))
            .unwrap()
            .expect("a line to remove");
        // A writer that ignores the lock appends a prompt in between.
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"\n{\"session_id\":\"late\",\"ts\":5,\"text\":\"e\"}\n")
            .unwrap();
        let error = commit_history_rewrite(&mut file, plan).unwrap_err();
        assert!(error.contains("请关闭 Codex 后重试"), "{error}");
        drop(file);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with(HISTORY_FIXTURE) && content.contains("late"));
    }

    #[test]
    fn history_cleanup_asks_to_close_codex_while_the_file_is_locked() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(CODEX_HISTORY_FILENAME);
        std::fs::write(&path, HISTORY_FIXTURE).unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        holder.try_lock().unwrap();
        let error = remove_sessions_from_history(&path, &ids(&["drop"]), None).unwrap_err();
        assert!(error.contains("请关闭 Codex 后重试"), "{error}");
        drop(holder);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HISTORY_FIXTURE);
    }

    #[test]
    fn delete_also_clears_the_subtrees_prompts_from_history() {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let (sessions, _) = codex_home_with_sessions(home);
        create_runtime_dbs(
            home,
            &[
                CodexRuntimeDb::Logs,
                CodexRuntimeDb::Queue,
                CodexRuntimeDb::Memories,
                CodexRuntimeDb::Goals,
                CodexRuntimeDb::ThreadHistory,
                CodexRuntimeDb::State,
            ],
        );
        seed_thread(home, ROOT_ID, None);
        seed_thread(home, CHILD_ID, Some(ROOT_ID));
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let history = home.join(CODEX_HISTORY_FILENAME);
        let other_line = format!("{{\"session_id\":\"{OTHER_ID}\",\"ts\":3,\"text\":\"keep\"}}\n");
        std::fs::write(
            &history,
            format!(
                "{{\"session_id\":\"{ROOT_ID}\",\"ts\":1,\"text\":\"root prompt\"}}\n{{\"session_id\":\"{CHILD_ID}\",\"ts\":2,\"text\":\"child prompt\"}}\n{other_line}"
            ),
        )
        .unwrap();

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "{:?}",
            result.error
        );
        assert_eq!(std::fs::read_to_string(&history).unwrap(), other_line);

        // The rewrite is in place, so the original was copied aside first.
        let backups: Vec<_> = std::fs::read_dir(home.join("session-delete-backups"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path().join(CODEX_HISTORY_FILENAME))
            .filter(|path| path.exists())
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        let saved = std::fs::read_to_string(&backups[0]).unwrap();
        assert!(saved.contains("root prompt") && saved.contains("child prompt"));
    }

    #[test]
    fn a_locked_history_keeps_the_delete_pending_until_codex_is_closed() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let history = temp.path().join(CODEX_HISTORY_FILENAME);
        std::fs::write(
            &history,
            format!("{{\"session_id\":\"{ROOT_ID}\",\"ts\":1,\"text\":\"root prompt\"}}\n"),
        )
        .unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&history)
            .unwrap();
        holder.try_lock().unwrap();

        let partial = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(partial.source_deleted && partial.cleanup_pending);
        assert!(partial.error.unwrap().contains("请关闭 Codex 后重试"));
        assert!(!main.exists());

        drop(holder);
        let retried = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(!retried.cleanup_pending, "{:?}", retried.error);
        assert!(std::fs::read_to_string(&history).unwrap().is_empty());
    }

    #[test]
    fn index_cleanup_keeps_crlf_and_unparsable_lines_byte_for_byte() {
        let temp = tempdir().unwrap();
        let index = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        std::fs::write(
            &index,
            "{\"id\":\"drop\",\"thread_name\":\"x\"}\r\n{\"id\":\"keep\",\"thread_name\":\"y\"}\r\nnot json\r\n",
        )
        .unwrap();
        remove_sessions_from_session_index(&index, &ids(&["drop"])).unwrap();
        assert_eq!(
            std::fs::read_to_string(&index).unwrap(),
            "{\"id\":\"keep\",\"thread_name\":\"y\"}\r\nnot json\r\n"
        );
    }

    #[test]
    fn index_cleanup_does_not_overwrite_a_line_appended_after_reading() {
        let temp = tempdir().unwrap();
        let index = temp.path().join(CODEX_SESSION_INDEX_FILENAME);
        let original = "{\"id\":\"drop\",\"thread_name\":\"x\"}\n";
        std::fs::write(&index, original).unwrap();
        let plan = plan_index_rewrite(&index, &ids(&["drop"]))
            .unwrap()
            .expect("a line to remove");
        let appended = "{\"id\":\"renamed\",\"thread_name\":\"new name\"}\n";
        OpenOptions::new()
            .append(true)
            .open(&index)
            .unwrap()
            .write_all(appended.as_bytes())
            .unwrap();
        let error = commit_index_rewrite(&index, plan).unwrap_err();
        assert!(error.contains("请关闭 Codex 后重试"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&index).unwrap(),
            format!("{original}{appended}")
        );
    }

    #[test]
    fn a_newer_state_db_finishes_the_delete_with_a_note() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        std::fs::write(temp.path().join("state_6.sqlite"), b"").unwrap();
        // An older leftover is not a store Codex still reads.
        std::fs::write(temp.path().join("state_4.sqlite"), b"").unwrap();

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "a retry cannot clean a newer store: {:?}",
            result.error
        );
        assert_eq!(result.error, None);
        let note = result.cleanup_note.expect("the user is told what stayed");
        assert!(
            note.contains("state_6.sqlite") && !note.contains("state_4.sqlite"),
            "{note}"
        );
        assert!(note.contains("重试也无法清理"), "{note}");
        // The session is no longer listed once its rollout is gone, so the
        // note cannot ask for another delete here; Codex can still delete
        // the row it shows.
        assert!(!note.contains("再删除一次"), "{note}");
        assert!(note.contains("请在 Codex 里删除它"), "{note}");
        assert!(note.ends_with('。'), "{note}");
        // The newer store itself is never touched.
        assert!(std::fs::read(temp.path().join("state_6.sqlite"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn an_oversized_history_finishes_the_delete_with_a_note_and_stays_untouched() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let history = temp.path().join(CODEX_HISTORY_FILENAME);
        let line = format!("{{\"session_id\":\"{ROOT_ID}\",\"ts\":1,\"text\":\"a\"}}\n");
        let mut file = File::create(&history).unwrap();
        file.write_all(line.as_bytes()).unwrap();
        // Sparse past the limit: the length is what the limit checks.
        file.set_len(MAX_HISTORY_REWRITE_BYTES + 1).unwrap();
        drop(file);

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "a retry cannot shrink the history: {:?}",
            result.error
        );
        assert_eq!(result.error, None);
        let note = result.cleanup_note.expect("the user is told what stayed");
        assert!(
            note.contains(CODEX_HISTORY_FILENAME) && note.contains("64 MB"),
            "{note}"
        );
        assert_eq!(
            std::fs::metadata(&history).unwrap().len(),
            MAX_HISTORY_REWRITE_BYTES + 1
        );
        assert_eq!(
            remove_sessions_from_history(&history, &ids(&[ROOT_ID]), None).unwrap(),
            HistoryCleanup::TooLarge
        );
    }

    /// A linked history is never followed: the delete finishes with a note
    /// saying why the prompts were not cleaned, instead of staying pending,
    /// and the link's target keeps every byte.
    #[test]
    fn a_linked_history_finishes_the_delete_with_a_note_and_is_not_followed() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let target = temp.path().join("elsewhere.jsonl");
        let line = format!("{{\"session_id\":\"{ROOT_ID}\",\"ts\":1,\"text\":\"root prompt\"}}\n");
        std::fs::write(&target, &line).unwrap();
        let history = temp.path().join(CODEX_HISTORY_FILENAME);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &history);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &history);
        if let Err(error) = linked {
            eprintln!("skipping: cannot create a symlink here: {error}");
            return;
        }

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "a retry cannot change a link: {:?}",
            result.error
        );
        assert_eq!(result.error, None);
        let note = result.cleanup_note.expect("the user is told what stayed");
        assert!(note.contains(&history.display().to_string()), "{note}");
        assert!(note.contains("符号链接或重解析点"), "{note}");
        assert!(note.contains("重试也无法清理"), "{note}");
        assert!(note.ends_with('。'), "{note}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), line);
        assert!(std::fs::symlink_metadata(&history)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            remove_sessions_from_history(&history, &ids(&[ROOT_ID]), None).unwrap(),
            HistoryCleanup::Link
        );
    }

    /// Something other than a regular file at the history path gets the same
    /// treatment: a finished delete with a note, never a retry that cannot help.
    #[test]
    fn a_history_path_that_is_not_a_file_finishes_the_delete_with_a_note() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        let history = temp.path().join(CODEX_HISTORY_FILENAME);
        std::fs::create_dir(&history).unwrap();

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "{:?}",
            result.error
        );
        let note = result.cleanup_note.expect("the user is told what stayed");
        assert!(note.contains("不是普通文件"), "{note}");
        assert!(note.ends_with('。'), "{note}");
        assert!(history.is_dir());
        assert_eq!(
            remove_sessions_from_history(&history, &ids(&[ROOT_ID]), None).unwrap(),
            HistoryCleanup::NotRegularFile
        );
    }

    /// Several notes read as consecutive sentences: each one ends with "。"
    /// and nothing is glued in between.
    #[test]
    fn several_cleanup_notes_are_complete_sentences_in_a_row() {
        let temp = tempdir().unwrap();
        let (sessions, _) = codex_home_with_sessions(temp.path());
        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        write_codex_session(&main, ROOT_ID, "root");
        std::fs::write(temp.path().join("state_6.sqlite"), b"").unwrap();
        std::fs::create_dir(temp.path().join(CODEX_HISTORY_FILENAME)).unwrap();

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(!result.cleanup_pending, "{:?}", result.error);
        let note = result.cleanup_note.expect("both stores are explained");
        assert!(
            note.contains("state_6.sqlite") && note.contains("不是普通文件"),
            "{note}"
        );
        assert!(note.ends_with('。'), "{note}");
        assert!(!note.contains("。；") && !note.contains("。。"), "{note}");
        assert_eq!(note.matches("重试也无法清理").count(), 2, "{note}");
    }

    #[test]
    fn delete_cascades_attached_side_chats_and_cleans_log_dir_logs_db() {
        const SIDE_CHAT_ID: &str = "019c1111-1111-7111-8111-000000000010";
        const NESTED_SIDE_CHAT_ID: &str = "019c1111-1111-7111-8111-000000000011";
        const SIDE_CHAT_SPAWN_ID: &str = "019c1111-1111-7111-8111-000000000012";

        let temp = tempdir().unwrap();
        let config_dir = temp.path();
        let (sessions, _) = codex_home_with_sessions(config_dir);
        let log_dir = config_dir.join("custom-logs");
        std::fs::create_dir(&log_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!("log_dir = '{}'\n", log_dir.display()),
        )
        .unwrap();

        create_runtime_dbs(config_dir, &[CodexRuntimeDb::State]);
        create_runtime_dbs(&log_dir, &[CodexRuntimeDb::Logs]);

        let state = Connection::open(config_dir.join(CODEX_STATE_DB_FILENAME)).unwrap();
        state
            .execute_batch("ALTER TABLE threads ADD COLUMN attached_thread_parent_id TEXT;")
            .unwrap();
        // Root -> spawned CHILD_ID -> attached NESTED_SIDE_CHAT_ID
        // Root -> attached SIDE_CHAT_ID -> spawned SIDE_CHAT_SPAWN_ID
        // Plus cycle edge back to ROOT_ID and an unrelated OTHER_ID.
        state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'running')",
                [ROOT_ID, CHILD_ID],
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'running')",
                [SIDE_CHAT_ID, SIDE_CHAT_SPAWN_ID],
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO threads (id, rollout_path, title, attached_thread_parent_id) VALUES (?1, 'r', 'root', ?2)",
                [ROOT_ID, NESTED_SIDE_CHAT_ID],
            )
            .unwrap();
        for (id, parent) in [
            (CHILD_ID, None),
            (SIDE_CHAT_ID, Some(ROOT_ID)),
            (NESTED_SIDE_CHAT_ID, Some(CHILD_ID)),
            (SIDE_CHAT_SPAWN_ID, None),
            (OTHER_ID, None),
        ] {
            state
                .execute(
                    "INSERT INTO threads (id, rollout_path, title, attached_thread_parent_id) VALUES (?1, 'r', 't', ?2)",
                    params![id, parent],
                )
                .unwrap();
        }
        let mut descendants = spawned_descendants(&state, ROOT_ID).unwrap();
        descendants.sort();
        let mut expected = vec![
            CHILD_ID.to_string(),
            SIDE_CHAT_ID.to_string(),
            NESTED_SIDE_CHAT_ID.to_string(),
            SIDE_CHAT_SPAWN_ID.to_string(),
        ];
        expected.sort();
        assert_eq!(descendants, expected);
        drop(state);

        let logs = Connection::open(log_dir.join(CodexRuntimeDb::Logs.filename())).unwrap();
        for id in [ROOT_ID, SIDE_CHAT_ID, NESTED_SIDE_CHAT_ID, OTHER_ID] {
            logs.execute(
                "INSERT INTO logs (ts, ts_nanos, level, target, thread_id) VALUES (1, 0, 'INFO', 'test', ?1)",
                [id],
            )
            .unwrap();
        }
        drop(logs);

        let main = sessions.join(rollout_name(ROOT_ID, "jsonl"));
        let side = sessions.join(rollout_name(SIDE_CHAT_ID, "jsonl"));
        let nested_side = sessions.join(rollout_name(NESTED_SIDE_CHAT_ID, "jsonl"));
        let side_spawn = sessions.join(rollout_name(SIDE_CHAT_SPAWN_ID, "jsonl"));
        let other = sessions.join(rollout_name(OTHER_ID, "jsonl"));
        for (path, id) in [
            (&main, ROOT_ID),
            (&side, SIDE_CHAT_ID),
            (&nested_side, NESTED_SIDE_CHAT_ID),
            (&side_spawn, SIDE_CHAT_SPAWN_ID),
            (&other, OTHER_ID),
        ] {
            write_codex_session(path, id, id);
        }

        let result = delete_session(&sessions, &main, ROOT_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "{:?}",
            result.error
        );
        assert!(!main.exists());
        assert!(!side.exists());
        assert!(!nested_side.exists());
        assert!(!side_spawn.exists());
        assert!(other.is_file());

        for id in [
            ROOT_ID,
            CHILD_ID,
            SIDE_CHAT_ID,
            NESTED_SIDE_CHAT_ID,
            SIDE_CHAT_SPAWN_ID,
        ] {
            assert_eq!(
                count_rows(config_dir, CodexRuntimeDb::State, "threads", "id", id),
                0,
                "thread {id} should be deleted from state_5.sqlite"
            );
            assert_eq!(
                count_rows(&log_dir, CodexRuntimeDb::Logs, "logs", "thread_id", id),
                0,
                "logs for {id} should be deleted from log_dir/logs_2.sqlite"
            );
        }
        assert_eq!(
            count_rows(config_dir, CodexRuntimeDb::State, "threads", "id", OTHER_ID),
            1
        );
        assert_eq!(
            count_rows(
                &log_dir,
                CodexRuntimeDb::Logs,
                "logs",
                "thread_id",
                OTHER_ID
            ),
            1
        );
    }

    #[test]
    fn spawned_descendants_handles_attached_only_schema_without_spawn_edges_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, attached_thread_parent_id TEXT);
             INSERT INTO threads VALUES ('root', NULL), ('s1', 'root'), ('s2', 's1'), ('other', NULL);",
        )
        .unwrap();
        let mut ids = spawned_descendants(&conn, "root").unwrap();
        ids.sort();
        assert_eq!(ids, vec!["s1".to_string(), "s2".to_string()]);
    }

    #[test]
    fn delete_session_succeeds_when_configured_log_dir_does_not_exist_yet() {
        const SESSION_ID: &str = "019a0000-0000-7000-8000-000000000077";
        let temp = tempdir().unwrap();
        let config_dir = temp.path();
        let sessions = config_dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // Point `log_dir` to a directory that Codex has not created yet.
        std::fs::write(
            config_dir.join("config.toml"),
            "log_dir = 'not-created-logs'\n",
        )
        .unwrap();

        let main = sessions.join(rollout_name(SESSION_ID, "jsonl"));
        write_codex_session(&main, SESSION_ID, "missing-log-dir");

        let result = delete_session(&sessions, &main, SESSION_ID).unwrap();
        assert!(
            result.source_deleted && !result.cleanup_pending,
            "missing log_dir must not stick in cleanup_pending: {:?}",
            result.error
        );
        assert!(!main.exists());

        // A non-directory file at `log_dir` must still fail closed.
        const SESSION_ID_2: &str = "019a0000-0000-7000-8000-000000000078";
        std::fs::write(config_dir.join("not-created-logs"), b"not-a-dir").unwrap();
        let second = sessions.join(rollout_name(SESSION_ID_2, "jsonl"));
        write_codex_session(&second, SESSION_ID_2, "file-log-dir");
        let failed = delete_session(&sessions, &second, SESSION_ID_2).unwrap();
        assert!(
            failed.cleanup_pending,
            "regular file at log_dir must still fail closed"
        );
    }
}
