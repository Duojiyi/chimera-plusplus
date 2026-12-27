//! Codex 会话日志使用追踪
//!
//! 从 ~/.codex/sessions/ 下的 JSONL 会话文件中提取精确 token 使用数据，
//! 替代原有的 state_5.sqlite 估算方案。
//!
//! ## 数据流
//! ```text
//! ~/.codex/sessions/YYYY/MM/DD/*.jsonl → 增量解析 → delta 计算 → 费用计算 → proxy_request_logs 表
//! ```
//!
//! ## 解析的事件类型
//! - `session_meta` → 提取唯一 thread_id（子代理的 session_id 指向父线程）
//! - `turn_context` / `event_msg` (type=thread_settings_applied) → 提取当前 model
//! - `event_msg` (type=token_count) → 提取累计 token 用量，计算 delta
//! - `token_usage_record` → 紧随其后的 token_count 的 last 全 0 时（远程压缩），
//!   补记这次请求的用量

use crate::codex_config::get_codex_config_dir;
use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::proxy::usage::calculator::{CostCalculator, ModelPricing};
use crate::proxy::usage::parser::TokenUsage;
use crate::security_limits::{
    collect_files_with_extensions, open_regular_file_no_symlink, MAX_SESSION_SCAN_DEPTH,
};
use crate::services::session_usage::{metadata_modified_nanos, SessionSyncResult};
use crate::services::usage_stats::{
    effective_usage_log_filter, find_model_pricing, has_suspected_codex_session_duplicate,
    should_skip_session_insert, DedupKey,
};
use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
};

pub(crate) mod conversations;

pub(crate) use crate::services::usage_stats::CODEX_THREAD_REQUEST_ID_PREFIX;

/// Maximum buffered plaintext line. Compressed files additionally have a hard
/// total decoded-byte budget, including skipped/oversized lines.
pub(super) const MAX_SESSION_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Read one line from a buffered reader, bounded to `max_len` bytes.
///
/// Returns `Ok(None)` once there is nothing left to read. Otherwise returns
/// `Ok(Some((bytes, truncated, terminated)))`: `bytes` holds the line's content (without
/// its terminator) when `truncated` is `false`; when `truncated` is `true`
/// the line exceeded `max_len` and everything up to (and including) the
/// next `\n` was drained without being buffered, so `bytes` is empty and
/// the reader is already positioned at the start of the next line.
/// `terminated` distinguishes a newline from a possibly still-being-written EOF tail.
pub(super) fn read_capped_line(
    reader: &mut impl BufRead,
    max_len: usize,
) -> io::Result<Option<(Vec<u8>, bool, bool)>> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut saw_any_bytes = false;

    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        saw_any_bytes = true;

        if let Some(pos) = buf.iter().position(|&byte| byte == b'\n') {
            if !truncated && out.len().saturating_add(pos) <= max_len {
                out.extend_from_slice(&buf[..pos]);
            } else {
                // Once truncated, `bytes` must stay empty per this
                // function's contract (see doc comment above) — without
                // this `clear()`, bytes already accumulated from earlier
                // `fill_buf` chunks (this only overflows across chunks for
                // a real `BufReader`; a single-shot `Cursor`, as used by
                // this module's own tests, never exercises the gap)
                // survive into the truncated return, silently violating it.
                truncated = true;
                out.clear();
            }
            reader.consume(pos + 1);
            if !truncated && out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(Some((out, truncated, true)));
        }

        if !truncated && out.len().saturating_add(buf.len()) <= max_len {
            out.extend_from_slice(buf);
        } else {
            truncated = true;
            out.clear();
        }
        let consumed = buf.len();
        reader.consume(consumed);
    }

    if !saw_any_bytes {
        return Ok(None);
    }
    Ok(Some((out, truncated, false)))
}

/// 累计 token 用量（跟踪 total_token_usage 字段）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CumulativeTokens {
    input: u64,
    cached_input: u64,
    cache_write_input: u64,
    output: u64,
}

impl CumulativeTokens {
    fn saturating_add(&self, other: &CumulativeTokens) -> CumulativeTokens {
        CumulativeTokens {
            input: self.input.saturating_add(other.input),
            cached_input: self.cached_input.saturating_add(other.cached_input),
            cache_write_input: self
                .cache_write_input
                .saturating_add(other.cache_write_input),
            output: self.output.saturating_add(other.output),
        }
    }
}

/// 单次 API 调用的 token 增量
#[derive(Debug, Default)]
struct DeltaTokens {
    input: u32,
    cached_input: u32,
    cache_write_input: u32,
    output: u32,
}

impl DeltaTokens {
    fn is_zero(&self) -> bool {
        self.input == 0 && self.cached_input == 0 && self.cache_write_input == 0 && self.output == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TokenCountersSignature {
    input: Option<u64>,
    cached_input: Option<u64>,
    cache_write_input: Option<u64>,
    output: Option<u64>,
    reasoning_output: Option<u64>,
    total: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TokenUsageSignature {
    total: Option<TokenCountersSignature>,
    last: Option<TokenCountersSignature>,
}

#[derive(Debug)]
struct ParsedTokenEvent {
    line_offset: i64,
    signature: TokenUsageSignature,
    delta: DeltaTokens,
    event_index: Option<u32>,
    model: String,
    timestamp: Option<String>,
    /// The event had no valid timestamp of its own; `timestamp` is the
    /// nearest earlier one in the file, or the session start.
    undated: bool,
}

/// Usage Codex wrote only as a `token_usage_record`: a remote compaction
/// records the request there, then sends a `token_count` whose
/// `last_token_usage` is all zero (`Session::recompute_token_usage`), so the
/// count alone would bill it as nothing. It takes no `event_index`, so the
/// request ids of every later count stay what earlier syncs stored.
#[derive(Debug)]
struct UsageRecordEvent {
    line_offset: i64,
    /// Both native per-request counters were present (not defaulted to zero).
    exact_request_counters: bool,
    /// `usage:<response_id>` (or `usage:line<N>` without one).
    request_suffix: String,
    delta: DeltaTokens,
    model: String,
    timestamp: Option<String>,
    undated: bool,
}

/// A `token_usage_record` waiting for the `token_count` that follows it.
struct PendingUsageRecord {
    event: UsageRecordEvent,
    usage: CumulativeTokens,
}

fn same_request_counters(left: &CumulativeTokens, right: &CumulativeTokens) -> bool {
    left.input == right.input
        && left.cached_input == right.cached_input
        && left.cache_write_input == right.cache_write_input
        && left.output == right.output
}

fn counters_are_zero(usage: &CumulativeTokens) -> bool {
    same_request_counters(usage, &CumulativeTokens::default())
}

/// Cache reads cannot exceed the input, cache writes the fresh input.
fn clamp_cache_counters(delta: DeltaTokens) -> DeltaTokens {
    DeltaTokens {
        cached_input: delta.cached_input.min(delta.input),
        cache_write_input: delta
            .cache_write_input
            .min(delta.input.saturating_sub(delta.cached_input)),
        ..delta
    }
}

#[derive(Debug)]
enum ParentResolution {
    None,
    /// `forked` is true for `forked_from_id`, the only link Codex writes for
    /// a thread that starts from its parent's history. A bare
    /// `thread_spawn.parent_thread_id` only records which thread owns it.
    Parent {
        id: String,
        forked: bool,
    },
    Deferred(String),
}

#[derive(Debug)]
struct ParsedCodexFile {
    root_thread_id: Option<String>,
    meta_thread_id: Option<String>,
    source_session_id: Option<String>,
    root_meta_seen: bool,
    /// `session_meta.payload.history_base`: a fork that references its parent's
    /// records by byte range and ordinal instead of copying them.
    bounded_history: Option<serde_json::Value>,
    /// The child starts at the parent cutoff without copying the parent records.
    starts_at_fork_ordinal: bool,
    has_fork_provenance: bool,
    root_timestamp: Option<DateTime<Utc>>,
    parent: ParentResolution,
    token_events: Vec<ParsedTokenEvent>,
    usage_record_events: Vec<UsageRecordEvent>,
    line_offset: i64,
    has_billable_tokens: bool,
    incomplete_tail: bool,
    /// Complete lines that were oversized, not UTF-8 or not JSON.
    skipped_lines: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingReason {
    MissingParent(String),
    Stable(String),
    Retryable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingEntry {
    modified: i64,
    size: u64,
    reason: PendingReason,
}

const MAX_REPLAY_CACHE_ENTRIES: usize = 2048;

#[derive(Debug, Default)]
struct CodexReplayCaches {
    parent_signatures: HashMap<(PathBuf, i64), (ParentFileStamp, ParentSnapshot)>,
    fork_evidence: HashMap<PathBuf, Arc<ForkFileEvidence>>,
    replay_prefixes: HashMap<PathBuf, (i64, u64, usize)>,
    pending: HashMap<PathBuf, PendingEntry>,
}

static CODEX_REPLAY_CACHES: OnceLock<Mutex<CodexReplayCaches>> = OnceLock::new();

fn replay_caches() -> &'static Mutex<CodexReplayCaches> {
    let caches = CODEX_REPLAY_CACHES.get_or_init(|| Mutex::new(CodexReplayCaches::default()));
    // These are pure caches; a panic while holding the lock must not disable
    // them forever. Under edition 2021 an `if let Ok(..) = lock() { } else { }`
    // keeps the poisoned guard alive through the `else` arm, so a nested
    // re-lock there would self-deadlock the sync thread.
    if caches.is_poisoned() {
        caches.clear_poison();
    }
    caches
}

pub(crate) fn clear_codex_replay_caches() {
    if let Ok(mut caches) = replay_caches().lock() {
        *caches = CodexReplayCaches::default();
    }
}

fn trim_cache_map<K, V>(map: &mut HashMap<K, V>, max_entries: usize) {
    if map.len() > max_entries {
        let mut kept = 0usize;
        map.retain(|_, _| {
            if kept < max_entries {
                kept += 1;
                true
            } else {
                false
            }
        });
    }
}

fn prune_codex_replay_caches(files: &[PathBuf], rollout_index: &RolloutIndex, max_entries: usize) {
    if let Ok(mut caches) = replay_caches().lock() {
        prune_replay_cache_maps(&mut caches, files, rollout_index, max_entries);
    }
}

fn prune_replay_cache_maps(
    caches: &mut CodexReplayCaches,
    files: &[PathBuf],
    rollout_index: &RolloutIndex,
    max_entries: usize,
) {
    let mut live_paths: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    for paths in rollout_index.values() {
        for path in paths {
            live_paths.insert(path.as_path());
        }
    }
    caches
        .parent_signatures
        .retain(|(path, _), _| live_paths.contains(path.as_path()));
    caches
        .fork_evidence
        .retain(|path, _| live_paths.contains(path.as_path()));
    caches
        .replay_prefixes
        .retain(|path, _| live_paths.contains(path.as_path()));
    caches
        .pending
        .retain(|path, _| live_paths.contains(path.as_path()));
    trim_cache_map(&mut caches.parent_signatures, max_entries);
    trim_cache_map(&mut caches.fork_evidence, max_entries);
    trim_cache_map(&mut caches.replay_prefixes, max_entries);
    trim_cache_map(&mut caches.pending, max_entries);
}

fn is_rollout_filename(file_name: &str) -> bool {
    if !file_name.starts_with("rollout-") {
        return false;
    }
    // Codex may archive older rollouts as `.jsonl.zst`; both forms are the
    // same JSONL payload to usage aggregation.
    let stem = file_name.strip_suffix(".jsonl.zst").unwrap_or_else(|| {
        if file_name.ends_with(".jsonl") {
            file_name.trim_end_matches(".jsonl")
        } else {
            file_name
        }
    });
    if stem == file_name {
        return false;
    }
    stem.get(stem.len().saturating_sub(36)..)
        .is_some_and(|candidate| uuid::Uuid::parse_str(candidate).is_ok())
}

fn is_codex_cursor_path(file_path: &str, codex_dir: &Path) -> bool {
    let path = Path::new(file_path);
    let file_name = file_path.rsplit(['/', '\\']).next().unwrap_or_default();
    if !is_rollout_filename(file_name) {
        return false;
    }

    if path.starts_with(codex_dir.join("sessions"))
        || path.starts_with(codex_dir.join("archived_sessions"))
    {
        return true;
    }

    // 兼容用户改过 CODEX_HOME 后遗留、且源文件已不存在的 cursor。只接受
    // 明确目录段 + Codex rollout UUID 文件名，避免宽 codex_dir 误删其他 importer。
    file_path
        .replace('\\', "/")
        .split('/')
        .any(|segment| matches!(segment, "sessions" | "archived_sessions"))
}

fn sqlite_table_exists(conn: &rusqlite::Connection, table: &str) -> Result<bool, AppError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
    .map_err(|error| AppError::Database(format!("查询表 {table} 失败: {error}")))
}

fn sqlite_column_exists(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> Result<bool, AppError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        rusqlite::params![table, column],
        |row| row.get(0),
    )
    .map_err(|error| AppError::Database(format!("查询列 {table}.{column} 失败: {error}")))
}

pub(crate) fn reset_codex_usage_on_conn(
    conn: &rusqlite::Connection,
    codex_dir: &Path,
) -> Result<(), AppError> {
    if sqlite_table_exists(conn, "proxy_request_logs")?
        && sqlite_column_exists(conn, "proxy_request_logs", "data_source")?
    {
        conn.execute(
            "DELETE FROM proxy_request_logs WHERE data_source = 'codex_session'",
            [],
        )
        .map_err(|error| AppError::Database(format!("清理 Codex 会话明细失败: {error}")))?;
    }
    if sqlite_table_exists(conn, "usage_rollup_dedup")? {
        conn.execute(
            "DELETE FROM usage_rollup_dedup WHERE data_source = 'codex_session'",
            [],
        )
        .map_err(|error| AppError::Database(format!("清理 Codex 归档凭据失败: {error}")))?;
    }
    if sqlite_table_exists(conn, "usage_daily_rollups")?
        && sqlite_column_exists(conn, "usage_daily_rollups", "provider_id")?
    {
        conn.execute(
            "DELETE FROM usage_daily_rollups WHERE provider_id = '_codex_session'",
            [],
        )
        .map_err(|error| AppError::Database(format!("清理 Codex 用量汇总失败: {error}")))?;
    }
    if sqlite_table_exists(conn, "session_log_sync")?
        && sqlite_column_exists(conn, "session_log_sync", "file_path")?
    {
        let paths = {
            let mut statement = conn
                .prepare("SELECT file_path FROM session_log_sync")
                .map_err(|error| {
                    AppError::Database(format!("读取会话同步 cursor 失败: {error}"))
                })?;
            let paths = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| AppError::Database(format!("查询会话同步 cursor 失败: {error}")))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| {
                    AppError::Database(format!("解析会话同步 cursor 失败: {error}"))
                })?;
            paths
        };
        for file_path in paths
            .into_iter()
            .filter(|path| is_codex_cursor_path(path, codex_dir))
        {
            conn.execute(
                "DELETE FROM session_log_sync WHERE file_path = ?1",
                [file_path],
            )
            .map_err(|error| AppError::Database(format!("清理 Codex 同步 cursor 失败: {error}")))?;
        }
    }
    Ok(())
}

fn non_empty_string(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn rollout_file_stem(path: &Path) -> Option<&str> {
    let file_name = path.file_name()?.to_str()?;
    // `file_stem` would leave `<uuid>.jsonl` for a compressed rollout.
    match file_name.strip_suffix(".jsonl.zst") {
        Some(stem) => Some(stem),
        None => path.file_stem()?.to_str(),
    }
}

fn thread_id_from_filename(path: &Path) -> Option<String> {
    let stem = rollout_file_stem(path)?;
    let candidate = stem.get(stem.len().checked_sub(36)?..)?;
    uuid::Uuid::parse_str(candidate)
        .ok()
        .map(|value| value.hyphenated().to_string())
}

/// Codex Desktop continues a long (paginated) or resumed thread in a new page
/// named `rollout-<time>-<threadId>_<rolloutId>.jsonl`. Returns the thread's
/// (leading) UUID of such a page; plain rollouts return `None`.
fn leading_thread_id_from_filename(path: &Path) -> Option<String> {
    let stem = rollout_file_stem(path)?;
    let len = stem.len();
    // Tail layout: …<uuidA>_<uuidB>; uuidB is 36 characters after the '_'.
    if !stem.get(len.checked_sub(37)?..)?.starts_with('_') {
        return None;
    }
    let candidate = stem.get(len.checked_sub(73)?..len - 37)?;
    uuid::Uuid::parse_str(candidate)
        .ok()
        .map(|value| value.hyphenated().to_string())
}

fn explicit_parent_from_meta(payload: &serde_json::Value) -> ParentResolution {
    let fork_parent = non_empty_string(payload.get("forked_from_id"));
    let spawn_parent = payload
        .get("source")
        .and_then(|source| source.get("subagent"))
        .and_then(|subagent| subagent.get("thread_spawn"))
        .and_then(|spawn| non_empty_string(spawn.get("parent_thread_id")));

    match (fork_parent, spawn_parent) {
        (None, None) => ParentResolution::None,
        (Some(parent), None) => ParentResolution::Parent {
            id: parent,
            forked: true,
        },
        (None, Some(parent)) => ParentResolution::Parent {
            id: parent,
            forked: false,
        },
        (Some(fork_parent), Some(spawn_parent)) if fork_parent == spawn_parent => {
            ParentResolution::Parent {
                id: fork_parent,
                forked: true,
            }
        }
        (Some(fork_parent), Some(spawn_parent)) => ParentResolution::Deferred(format!(
            "forked_from_id ({fork_parent}) 与 thread_spawn.parent_thread_id ({spawn_parent}) 不一致"
        )),
    }
}

fn parse_timestamp(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(serde_json::Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

fn parse_signature_counters(value: Option<&serde_json::Value>) -> Option<TokenCountersSignature> {
    let value = value?.as_object()?;
    Some(TokenCountersSignature {
        input: value
            .get("input_tokens")
            .and_then(serde_json::Value::as_u64),
        cached_input: value
            .get("cached_input_tokens")
            .or_else(|| value.get("cache_read_input_tokens"))
            .and_then(serde_json::Value::as_u64),
        cache_write_input: value
            .get("cache_write_input_tokens")
            .and_then(serde_json::Value::as_u64),
        output: value
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64),
        reasoning_output: value
            .get("reasoning_output_tokens")
            .and_then(serde_json::Value::as_u64),
        total: value
            .get("total_tokens")
            .and_then(serde_json::Value::as_u64),
    })
}

fn parse_token_signature(info: &serde_json::Value) -> Option<TokenUsageSignature> {
    let total = parse_signature_counters(info.get("total_token_usage"));
    let last = parse_signature_counters(info.get("last_token_usage"));
    (total.is_some() || last.is_some()).then_some(TokenUsageSignature { total, last })
}

fn get_codex_sync_state(
    db: &Database,
    file_path: &Path,
) -> Result<(i64, i64, Option<u64>), AppError> {
    let file_path_str = file_path.to_string_lossy().to_string();
    let state = lock_conn!(db.conn)
        .query_row(
            "SELECT last_modified, last_line_offset, last_file_size
             FROM session_log_sync WHERE file_path = ?1",
            [&file_path_str],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .unwrap_or((0, 0, None));
    if state != (0, 0, None)
        || file_path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            != Some("archived_sessions")
    {
        return Ok(state);
    }

    let Some(file_name) = file_path.file_name().and_then(|name| name.to_str()) else {
        return Ok(state);
    };
    let slash_suffix = format!("/{file_name}");
    let backslash_suffix = format!("\\{file_name}");
    let conn = lock_conn!(db.conn);
    let inherited = conn.query_row(
        "SELECT last_modified, last_line_offset, last_file_size
         FROM session_log_sync
         WHERE file_path <> ?1
           AND (substr(file_path, -length(?2)) = ?2
                OR substr(file_path, -length(?3)) = ?3)
         ORDER BY last_line_offset DESC, last_modified DESC
         LIMIT 1",
        rusqlite::params![file_path_str, slash_suffix, backslash_suffix],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<u64>>(2)?,
            ))
        },
    );
    drop(conn);

    match inherited {
        Ok(inherited) => {
            update_codex_sync_state(db, &file_path_str, inherited.0, inherited.1, inherited.2)?;
            Ok(inherited)
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(state),
        Err(error) => Err(AppError::Database(format!(
            "查询 Codex 归档文件同步状态失败: {error}"
        ))),
    }
}

fn update_codex_sync_state(
    db: &Database,
    file_path: &str,
    last_modified: i64,
    last_offset: i64,
    last_file_size: Option<u64>,
) -> Result<(), AppError> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    lock_conn!(db.conn).execute(
        "INSERT OR REPLACE INTO session_log_sync
         (file_path, last_modified, last_line_offset, last_synced_at, last_file_size)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![file_path, last_modified, last_offset, now, last_file_size],
    )?;
    Ok(())
}

/// 归一化 Codex 模型名
///
/// 处理规则（按顺序）：
/// 1. 转小写：`GLM-4.6` → `glm-4.6`
/// 2. 剥离 provider 前缀：`openai/gpt-5.4` → `gpt-5.4`
/// 3. 剥离 ISO 日期后缀：`gpt-5.4-2026-03-05` → `gpt-5.4`
/// 4. 剥离紧凑日期后缀：`gpt-5.4-20260305` → `gpt-5.4`
fn normalize_codex_model(raw: &str) -> String {
    // Step 1: 小写
    let mut name = raw.to_lowercase();

    // Step 2: 剥离 "provider/" 前缀（如 openai/, azure/）
    if let Some(pos) = name.rfind('/') {
        name = name[pos + 1..].to_string();
    }

    // Step 3: 剥离 ISO 日期后缀 -YYYY-MM-DD（正好 11 字符）
    if name.len() > 11 && name.is_char_boundary(name.len() - 11) {
        let suffix = &name[name.len() - 11..];
        if suffix.is_ascii()
            && suffix.as_bytes()[0] == b'-'
            && suffix[1..5].chars().all(|c| c.is_ascii_digit())
            && suffix.as_bytes()[5] == b'-'
            && suffix[6..8].chars().all(|c| c.is_ascii_digit())
            && suffix.as_bytes()[8] == b'-'
            && suffix[9..11].chars().all(|c| c.is_ascii_digit())
        {
            name.truncate(name.len() - 11);
        }
    }

    // Step 4: 剥离紧凑日期后缀 -YYYYMMDD（正好 9 字符）
    if name.len() > 9 {
        let parts: Vec<&str> = name.rsplitn(2, '-').collect();
        if parts.len() == 2 {
            if let Some(suffix) = parts.first() {
                if suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_digit()) {
                    name = parts[1].to_string();
                }
            }
        }
    }

    name
}

/// Token counts are stored as u32; a larger value is clamped, never wrapped.
fn saturating_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// The counters of one request (`last_token_usage`) as a delta.
fn request_delta(request: &CumulativeTokens) -> DeltaTokens {
    DeltaTokens {
        input: saturating_u32(request.input),
        cached_input: saturating_u32(request.cached_input),
        cache_write_input: saturating_u32(request.cache_write_input),
        output: saturating_u32(request.output),
    }
}

/// 计算两次累计值之间的 delta
fn compute_delta(prev: &Option<CumulativeTokens>, current: &CumulativeTokens) -> DeltaTokens {
    match prev {
        None => request_delta(current),
        Some(p) => DeltaTokens {
            input: saturating_u32(current.input.saturating_sub(p.input)),
            cached_input: saturating_u32(current.cached_input.saturating_sub(p.cached_input)),
            cache_write_input: saturating_u32(
                current
                    .cache_write_input
                    .saturating_sub(p.cache_write_input),
            ),
            output: saturating_u32(current.output.saturating_sub(p.output)),
        },
    }
}

/// 从 JSON Value 中提取累计 token 用量
fn parse_cumulative_tokens(total_usage: &serde_json::Value) -> Option<CumulativeTokens> {
    if total_usage.is_null() || !total_usage.is_object() {
        return None;
    }
    Some(CumulativeTokens {
        input: total_usage
            .get("input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cached_input: total_usage
            .get("cached_input_tokens")
            .or_else(|| total_usage.get("cache_read_input_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cache_write_input: total_usage
            .get("cache_write_input_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        output: total_usage
            .get("output_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    })
}

type RolloutIndex = HashMap<String, Vec<PathBuf>>;

#[derive(Debug, Default)]
struct CodexFileSyncResult {
    imported: u32,
    skipped: u32,
    suspected_duplicates: u32,
    deferred: bool,
    skipped_lines: u32,
    undated_events: u32,
}

/// A Codex sync or rebuild: the shared counters plus what it could only use
/// in part. The extra counts are surfaced by the usage rebuild.
#[derive(Debug, Clone, Default)]
pub(crate) struct CodexSyncReport {
    pub sync: SessionSyncResult,
    /// Imported usage records whose event had no valid timestamp; they are
    /// dated from the nearest earlier timestamp in their file.
    pub undated_events: u32,
}

/// 同步 Codex 使用数据（从 JSONL 会话日志）
pub fn sync_codex_usage(db: &Database) -> Result<SessionSyncResult, AppError> {
    let codex_dir = get_codex_config_dir();
    let files = collect_codex_session_files(&codex_dir)?;
    sync_codex_files(db, &files, false).map(|report| report.sync)
}

fn sync_codex_files(
    db: &Database,
    files: &[PathBuf],
    strict: bool,
) -> Result<CodexSyncReport, AppError> {
    let rollout_index = build_rollout_index(files);

    let mut report = CodexSyncReport {
        sync: SessionSyncResult {
            files_scanned: u32::try_from(files.len()).unwrap_or(u32::MAX),
            ..SessionSyncResult::default()
        },
        ..CodexSyncReport::default()
    };

    for file_path in files {
        match sync_single_codex_file(db, file_path, &rollout_index, strict) {
            Ok(file_result) => {
                let result = &mut report.sync;
                result.imported = result.imported.saturating_add(file_result.imported);
                result.skipped = result.skipped.saturating_add(file_result.skipped);
                result.suspected_duplicates = result
                    .suspected_duplicates
                    .saturating_add(file_result.suspected_duplicates);
                if file_result.deferred {
                    result.deferred_files = result.deferred_files.saturating_add(1);
                }
                result.skipped_lines = result
                    .skipped_lines
                    .saturating_add(file_result.skipped_lines);
                report.undated_events = report
                    .undated_events
                    .saturating_add(file_result.undated_events);
            }
            Err(e) => {
                let msg = format!("Codex 会话文件解析失败 {}: {e}", file_path.display());
                log::warn!("[CODEX-SYNC] {msg}");
                report.sync.errors.push(msg);
            }
        }
    }

    prune_codex_replay_caches(files, &rollout_index, MAX_REPLAY_CACHE_ENTRIES);

    let result = &report.sync;
    if result.imported > 0 || result.deferred_files > 0 {
        log::info!(
            "[CODEX-SYNC] 同步完成: 导入 {} 条, 跳过 {} 条, deferred {} 个, 扫描 {} 个文件",
            result.imported,
            result.skipped,
            result.deferred_files,
            result.files_scanned
        );
    }

    Ok(report)
}

/// Prepare independently, then replace only Codex-owned rows in one transaction.
/// The caller holds session_sync_mutex; unrelated live proxy records are preserved.
pub(crate) fn rebuild_codex_usage(db: &Database) -> Result<CodexSyncReport, AppError> {
    rebuild_codex_usage_from_dir(db, &get_codex_config_dir())
}

fn rebuild_codex_usage_from_dir(
    db: &Database,
    codex_dir: &Path,
) -> Result<CodexSyncReport, AppError> {
    let files = collect_codex_session_files(codex_dir)?;
    if files.is_empty() {
        return Err(AppError::Config(
            "未找到可重建的 Codex 会话文件，原统计未修改".into(),
        ));
    }
    let source_state = || -> Result<Vec<(u64, i64)>, AppError> {
        files
            .iter()
            .map(|file| {
                let meta = fs::metadata(file)
                    .map_err(|e| AppError::Config(format!("读取会话来源失败: {e}")))?;
                Ok((meta.len(), metadata_modified_nanos(&meta)))
            })
            .collect()
    };
    let before = source_state()?;
    let mut staging =
        rusqlite::Connection::open_in_memory().map_err(|e| AppError::Database(e.to_string()))?;
    {
        let conn = lock_conn!(db.conn);
        crate::database::backup::run_backup_to_completion(
            &conn,
            &mut staging,
            "复制用量暂存数据库失败",
        )?;
    }
    reset_codex_usage_on_conn(&staging, codex_dir)?;
    let staging = Database {
        conn: Mutex::new(staging),
    };
    clear_codex_replay_caches();
    let report = sync_codex_files(&staging, &files, true);
    clear_codex_replay_caches();
    let mut report = report?;
    if report.sync.skipped_lines > 0 {
        log::warn!(
            "[CODEX-SYNC] 重建跳过 {} 行无法解析的记录（超长、非 UTF-8 或非 JSON）",
            report.sync.skipped_lines
        );
    }
    let result = &mut report.sync;
    if !result.errors.is_empty() || result.deferred_files > 0 {
        return Err(AppError::Message(format!(
            "会话导入不完整，原统计未修改：{} 个错误，{} 个待处理文件。{}",
            result.errors.len(),
            result.deferred_files,
            result.errors.join("; ")
        )));
    }
    if result.imported == 0 && result.skipped == 0 {
        return Err(AppError::Message("未导入可用会话记录，原统计未修改".into()));
    }
    if files != collect_codex_session_files(codex_dir)? || before != source_state()? {
        return Err(AppError::Message(
            "会话文件在重建期间发生变化，请稍后重试；原统计未修改".into(),
        ));
    }
    let source = lock_conn!(staging.conn);
    let mut conn = lock_conn!(db.conn);
    let tx = conn
        .transaction()
        .map_err(|e| AppError::Database(e.to_string()))?;
    reset_codex_usage_on_conn(&tx, codex_dir)?;
    for (table, filter) in [
        ("proxy_request_logs", "data_source = 'codex_session'"),
        ("session_log_sync", "1 = 1"),
    ] {
        let mut stmt = source
            .prepare(&format!("SELECT * FROM {table} WHERE {filter}"))
            .map_err(|e| AppError::Database(e.to_string()))?;
        let columns = stmt.column_count();
        let path_column = if table == "session_log_sync" {
            Some(
                stmt.column_index("file_path")
                    .map_err(|e| AppError::Database(e.to_string()))?,
            )
        } else {
            None
        };
        let rows = stmt
            .query_map([], |row| {
                (0..columns)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| AppError::Database(e.to_string()))?;
        let placeholders = vec!["?"; columns].join(",");
        for row in rows {
            let values = row.map_err(|e| AppError::Database(e.to_string()))?;
            if let Some(index) = path_column {
                let rusqlite::types::Value::Text(path) = &values[index] else {
                    continue;
                };
                if !is_codex_cursor_path(path, codex_dir) {
                    continue;
                }
            }
            tx.execute(
                &format!("INSERT INTO {table} VALUES ({placeholders})"),
                rusqlite::params_from_iter(values),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }
    // Proxy traffic/archival can advance while the in-memory replay runs.
    // Recheck against live receipts inside the replacement transaction.
    let effective_filter = effective_usage_log_filter(&tx, "proxy_request_logs")?;
    let newly_skipped = tx.execute(
        &format!("DELETE FROM proxy_request_logs WHERE data_source = 'codex_session' AND NOT ({effective_filter})"),
        [],
    ).map_err(|e| AppError::Database(format!("校验重建用量去重失败: {e}")))?;
    let newly_skipped = u32::try_from(newly_skipped).unwrap_or(u32::MAX);
    result.imported = result.imported.saturating_sub(newly_skipped);
    result.skipped = result.skipped.saturating_add(newly_skipped);
    tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
    Ok(report)
}

/// 收集所有 Codex 会话 JSONL 文件
fn collect_codex_session_files(codex_dir: &Path) -> Result<Vec<PathBuf>, AppError> {
    let mut files = Vec::new();
    for name in ["sessions", "archived_sessions"] {
        let dir = codex_dir.join(name);
        match fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AppError::Config(format!(
                    "无法读取 {}: {error}",
                    dir.display()
                )))
            }
            Ok(_) => {}
        }
        files.extend(
            collect_files_with_extensions(&dir, &["jsonl", "zst"], MAX_SESSION_SCAN_DEPTH)
                .map_err(|error| {
                    AppError::Config(format!("无法扫描 {}: {error}", dir.display()))
                })?,
        );
    }
    files.sort();
    Ok(files)
}

fn build_rollout_index(files: &[PathBuf]) -> RolloutIndex {
    let mut index = RolloutIndex::new();
    for path in files {
        if let Some(thread_id) = thread_id_from_filename(path) {
            index.entry(thread_id).or_default().push(path.clone());
        }
        // A continuation page is also a segment of its thread: a child forked
        // after the page turn names the thread, and resolving its parent must
        // see the pages after the (now frozen) first one.
        // Adapted from farion1231/cc-switch c05906bb
        if let Some(thread_id) = leading_thread_id_from_filename(path) {
            index.entry(thread_id).or_default().push(path.clone());
        }
    }
    for paths in index.values_mut() {
        paths.sort();
        paths.dedup();
    }
    index
}

const MAX_CODEX_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CODEX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// Unlike Read::take, exhausting a budget is an error, not a successful EOF.
/// Probe at most one extra byte so an exact-size stream can still finish.
struct RolloutByteLimit<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for RolloutByteLimit<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = (buf.len() as u64).min(self.remaining.saturating_add(1)) as usize;
        let count = self.inner.read(&mut buf[..len])?;
        if count as u64 > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Codex 压缩输入或解压输出超过大小限制",
            ));
        }
        self.remaining -= count as u64;
        Ok(count)
    }
}

fn bounded_zstd_reader<R: Read>(
    reader: R,
    compressed_limit: u64,
    decompressed_limit: u64,
) -> io::Result<impl BufRead> {
    let mut decoder = zstd::stream::read::Decoder::new(RolloutByteLimit {
        inner: reader,
        remaining: compressed_limit,
    })?;
    // Bound the decoder's internal history too, before it reads frame headers.
    decoder.window_log_max(26)?; // 64 MiB, independent of the output buffer.
    Ok(BufReader::new(RolloutByteLimit {
        inner: decoder,
        remaining: decompressed_limit,
    }))
}

/// Open a rollout for the capped line reader. A `.jsonl.zst` archive is
/// streamed through the decoder under the same input and output budgets;
/// both fail closed, so no partial file is imported or acknowledged.
fn open_rollout_reader(path: &Path) -> Result<Box<dyn BufRead>, String> {
    let file = open_regular_file_no_symlink(path).map_err(|e| format!("无法打开文件: {e}"))?;
    open_rollout_reader_from_file(path, file)
}

fn open_rollout_reader_from_file(path: &Path, file: fs::File) -> Result<Box<dyn BufRead>, String> {
    if !path.to_string_lossy().ends_with(".jsonl.zst") {
        return Ok(Box::new(BufReader::new(file)));
    }
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size > MAX_CODEX_COMPRESSED_BYTES {
        return Err("压缩 Codex 会话超过输入大小限制".to_string());
    }
    let reader = bounded_zstd_reader(
        file,
        MAX_CODEX_COMPRESSED_BYTES,
        MAX_CODEX_DECOMPRESSED_BYTES,
    )
    .map_err(|e| format!("无法解压 Codex 会话文件: {e}"))?;
    Ok(Box::new(reader))
}

/// Whether anything follows the line just read. A damaged line with more
/// input after it is an isolated bad record; at the very end it is where an
/// interrupted write stops.
fn has_more_input(reader: &mut impl BufRead) -> Result<bool, AppError> {
    reader
        .fill_buf()
        .map(|buf| !buf.is_empty())
        .map_err(|e| AppError::Config(format!("读取文件失败: {e}")))
}

/// The line's own timestamp, when it is valid RFC 3339.
fn valid_timestamp(value: &serde_json::Value) -> Option<String> {
    value
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .filter(|timestamp| DateTime::parse_from_rfc3339(timestamp).is_ok())
        .map(str::to_owned)
}

fn parse_codex_file(
    file_path: &Path,
    root_thread_id: Option<String>,
    strict: bool,
) -> Result<ParsedCodexFile, AppError> {
    let mut reader = open_rollout_reader(file_path).map_err(AppError::Config)?;
    let mut source_session_id = root_thread_id.clone();
    let mut root_meta_seen = false;
    let mut bounded_history = None;
    let mut starts_at_fork_ordinal = false;
    let mut has_fork_provenance = false;
    let mut root_timestamp = None;
    let mut meta_thread_id = None;
    let mut parent = ParentResolution::None;
    let mut current_model = "unknown".to_string();
    let mut prev_total: Option<CumulativeTokens> = None;
    let mut previous_signature: Option<TokenUsageSignature> = None;
    let mut latest_timestamp: Option<String> = None;
    let mut event_index = 0u32;
    let mut token_events = Vec::new();
    let mut usage_record_events = Vec::new();
    let mut pending_usage: Option<PendingUsageRecord> = None;
    let mut line_offset = 0i64;
    let mut has_billable_tokens = false;
    let mut incomplete_tail = false;
    let mut skipped_lines = 0u32;

    while let Some((raw_line, truncated, terminated)) =
        read_capped_line(&mut reader, MAX_SESSION_LINE_BYTES)
            .map_err(|e| AppError::Config(format!("读取文件失败: {e}")))?
    {
        // A writer may still be appending this JSONL tail. Never acknowledge
        // an incomplete line; a complete JSON value without a newline is valid.
        if !terminated
            && (truncated || serde_json::from_slice::<serde_json::Value>(&raw_line).is_err())
        {
            incomplete_tail = true;
            break;
        }
        line_offset += 1;
        // The strict rebuild skips and counts a damaged line with more lines
        // after it (a huge image record, a stray write), so one bad record
        // cannot block it forever; damage on the final line still stops it.
        if truncated {
            if strict && !has_more_input(&mut reader)? {
                return Err(AppError::Config(format!(
                    "第 {line_offset} 行超过大小限制，重建已取消"
                )));
            }
            skipped_lines = skipped_lines.saturating_add(1);
            log::warn!(
                "[CODEX-SYNC] 跳过超长行（>{MAX_SESSION_LINE_BYTES} 字节，可能是畸形数据）: {} 第 {line_offset} 行",
                file_path.display()
            );
            continue;
        }
        let Ok(line) = String::from_utf8(raw_line) else {
            if strict && !has_more_input(&mut reader)? {
                return Err(AppError::Config(format!(
                    "第 {line_offset} 行不是有效 UTF-8"
                )));
            }
            skipped_lines = skipped_lines.saturating_add(1);
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }

        let validated: Option<serde_json::Value> = if strict {
            match serde_json::from_str(&line) {
                Ok(value) => Some(value),
                Err(e) => {
                    if !has_more_input(&mut reader)? {
                        return Err(AppError::Config(format!(
                            "第 {line_offset} 行 JSON 无效: {e}"
                        )));
                    }
                    skipped_lines = skipped_lines.saturating_add(1);
                    log::warn!(
                        "[CODEX-SYNC] 重建跳过无法解析的行: {} 第 {line_offset} 行",
                        file_path.display()
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let is_event_msg = line.contains("\"event_msg\"");
        let is_turn_context = line.contains("\"turn_context\"");
        let is_session_meta = line.contains("\"session_meta\"");
        let is_usage_record = line.contains("\"token_usage_record\"");
        if !is_event_msg && !is_turn_context && !is_session_meta && !is_usage_record {
            continue;
        }
        if is_event_msg
            && !line.contains("\"token_count\"")
            && !line.contains("\"thread_settings_applied\"")
        {
            continue;
        }

        let value: serde_json::Value = if let Some(value) = validated {
            value
        } else {
            match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(_) => {
                    skipped_lines = skipped_lines.saturating_add(1);
                    continue;
                }
            }
        };
        let Some(event_type) = value.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        // Only lines both sync modes read move the clock, so the incremental
        // sync and the rebuild date an undated event the same way.
        let line_timestamp = valid_timestamp(&value);
        if let Some(timestamp) = &line_timestamp {
            latest_timestamp = Some(timestamp.clone());
        }

        match event_type {
            "session_meta" if !root_meta_seen => {
                root_meta_seen = true;
                root_timestamp = parse_timestamp(value.get("timestamp"));
                let payload = value.get("payload").unwrap_or(&serde_json::Value::Null);
                parent = explicit_parent_from_meta(payload);
                bounded_history = payload.get("history_base").cloned();
                starts_at_fork_ordinal = payload
                    .get("forked_from_ordinal_exclusive")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|cutoff| {
                        cutoff > 0
                            && value.get("ordinal").and_then(serde_json::Value::as_u64)
                                == Some(cutoff)
                    });

                let parsed_meta_thread_id = non_empty_string(
                    payload
                        .get("id")
                        .or_else(|| payload.get("thread_id"))
                        .or_else(|| payload.get("threadId")),
                );
                if let Some(meta_id) = parsed_meta_thread_id.as_ref() {
                    source_session_id = Some(meta_id.clone());
                    meta_thread_id = uuid::Uuid::parse_str(meta_id)
                        .ok()
                        .map(|value| value.hyphenated().to_string())
                        .or_else(|| Some(meta_id.clone()));
                }
                // Codex's revert/resume writes a fresh rollout whose file name
                // carries a new UUID while `session_meta.id` keeps the thread's
                // original id. Those files were deferred as "inconsistent" and,
                // since neither id ever changes, deferred forever — every token
                // the resumed thread spent from then on went unrecorded. The
                // file's own UUID stays the accounting key (its events are new,
                // so nothing is double counted against the original rollout).
                // The metadata ID, not the file UUID, is the shared proxy/session
                // identity used for cross-source matching on resumed rollouts.
                if let (Some(filename_id), Some(meta_id)) = (&root_thread_id, parsed_meta_thread_id)
                {
                    if filename_id != &meta_id {
                        log::debug!(
                            "[CODEX-SYNC] rollout {} continues thread {meta_id} under file id {filename_id} (revert/resume)",
                            file_path.display()
                        );
                    }
                }

                if let ParentResolution::Parent { id: parent_id, .. } = &mut parent {
                    match uuid::Uuid::parse_str(parent_id) {
                        Ok(value) => *parent_id = value.hyphenated().to_string(),
                        Err(_) => {
                            parent = ParentResolution::Deferred(format!(
                                "显式 parent_thread_id 不是有效 UUID: {parent_id}"
                            ));
                        }
                    }
                }
                if matches!((&root_thread_id, &parent), (Some(root), ParentResolution::Parent { id: parent_id, .. }) if root == parent_id)
                {
                    parent = ParentResolution::Deferred(
                        "parent_thread_id 与 root_thread_id 相同".to_string(),
                    );
                }
            }
            "turn_context" => {
                if let Some(payload) = value.get("payload") {
                    if let Some(model) = payload
                        .get("model")
                        .or_else(|| payload.get("info").and_then(|info| info.get("model")))
                        .and_then(serde_json::Value::as_str)
                    {
                        current_model = normalize_codex_model(model);
                    }
                }
            }
            "event_msg" => {
                let Some(payload) = value.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(serde_json::Value::as_str)
                    == Some("thread_settings_applied")
                {
                    // A thread can switch models mid-session (Desktop, resumed
                    // threads) without writing another turn_context. Only the
                    // attribution changes; the cumulative baseline and replay
                    // signatures still belong to the file.
                    if let Some(model) = payload
                        .get("thread_settings")
                        .and_then(|settings| settings.get("model"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                    {
                        current_model = normalize_codex_model(model);
                    }
                    continue;
                }
                if payload.get("type").and_then(serde_json::Value::as_str) != Some("token_count") {
                    continue;
                }
                let Some(info) = payload.get("info").filter(|info| !info.is_null()) else {
                    continue;
                };
                let Some(signature) = parse_token_signature(info) else {
                    continue;
                };

                if let Some(model) = info
                    .get("model")
                    .or_else(|| info.get("model_name"))
                    .or_else(|| payload.get("model"))
                    .and_then(serde_json::Value::as_str)
                {
                    current_model = normalize_codex_model(model);
                }

                let total = info
                    .get("total_token_usage")
                    .and_then(parse_cumulative_tokens);
                let last = info
                    .get("last_token_usage")
                    .and_then(parse_cumulative_tokens);
                // Adapted from farion1231/cc-switch 8cfe5644
                if let Some(pending) = pending_usage.take() {
                    // A matching `last` bills the request below. An all-zero
                    // `last` is the empty count after a remote compaction,
                    // which recorded its usage only in the record. Any other
                    // mismatch is left alone rather than billed twice.
                    let covered = last
                        .as_ref()
                        .is_some_and(|last| same_request_counters(last, &pending.usage));
                    if !covered && last.as_ref().is_some_and(counters_are_zero) {
                        has_billable_tokens = true;
                        usage_record_events.push(pending.event);
                    }
                }
                // Codex sends the unchanged count again whenever it refreshes
                // rate limits (`update_rate_limits`): the same (total, last)
                // pair is the same request.
                let duplicate = total.is_some() && previous_signature.as_ref() == Some(&signature);
                previous_signature = Some(signature.clone());
                let delta = if duplicate {
                    DeltaTokens::default()
                } else if let Some(last) = last.as_ref() {
                    // The exact counters of this request. The cumulative total
                    // is no safe base: a forked or paginated thread starts it
                    // from its parent's or earlier segment's history, which
                    // would be billed again.
                    request_delta(last)
                } else if let Some(total) = total.as_ref() {
                    // Older rollouts record only the cumulative total.
                    compute_delta(&prev_total, total)
                } else {
                    continue;
                };
                if let Some(total) = total {
                    prev_total = Some(total);
                } else if let Some(last) = last.as_ref() {
                    // A count without its total still advances the baseline,
                    // so a later total-only count does not bill it again.
                    prev_total = Some(prev_total.unwrap_or_default().saturating_add(last));
                }
                let delta = clamp_cache_counters(delta);
                let nonzero_index = if delta.is_zero() {
                    None
                } else {
                    has_billable_tokens = true;
                    event_index = event_index.saturating_add(1);
                    Some(event_index)
                };

                token_events.push(ParsedTokenEvent {
                    line_offset,
                    signature,
                    delta,
                    event_index: nonzero_index,
                    model: current_model.clone(),
                    undated: line_timestamp.is_none(),
                    timestamp: line_timestamp.or_else(|| latest_timestamp.clone()),
                });
            }
            "token_usage_record" => {
                // Only the record right before a count can be the one it
                // reports on.
                pending_usage = None;
                let Some(payload) = value.get("payload") else {
                    continue;
                };
                let Some(usage) = payload.get("usage").and_then(parse_cumulative_tokens) else {
                    continue;
                };
                let delta = clamp_cache_counters(request_delta(&usage));
                if delta.is_zero() {
                    continue;
                }
                let response_id = payload
                    .get("response_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                has_fork_provenance |= !response_id.trim().is_empty()
                    && non_empty_string(payload.get("thread_id")).is_some();
                let key = {
                    let trimmed = response_id.trim();
                    if trimmed.is_empty() {
                        format!("line{line_offset}")
                    } else {
                        trimmed.to_string()
                    }
                };
                pending_usage = Some(PendingUsageRecord {
                    event: UsageRecordEvent {
                        line_offset,
                        exact_request_counters: payload.get("usage").is_some_and(|usage| {
                            usage
                                .get("input_tokens")
                                .and_then(serde_json::Value::as_u64)
                                .is_some()
                                && usage
                                    .get("output_tokens")
                                    .and_then(serde_json::Value::as_u64)
                                    .is_some()
                        }),
                        request_suffix: format!("usage:{key}"),
                        delta,
                        model: current_model.clone(),
                        undated: line_timestamp.is_none(),
                        timestamp: line_timestamp.or_else(|| latest_timestamp.clone()),
                    },
                    usage,
                });
            }
            _ => {}
        }
    }

    // An undated count before any dated line falls back to the session
    // start, never to the time of the sync.
    if let Some(started) = root_timestamp {
        for event in token_events
            .iter_mut()
            .filter(|event| event.timestamp.is_none())
        {
            event.timestamp = Some(started.to_rfc3339());
        }
        for event in usage_record_events
            .iter_mut()
            .filter(|event| event.timestamp.is_none())
        {
            event.timestamp = Some(started.to_rfc3339());
        }
    }

    Ok(ParsedCodexFile {
        root_thread_id,
        meta_thread_id,
        source_session_id,
        root_meta_seen,
        bounded_history,
        starts_at_fork_ordinal,
        has_fork_provenance,
        root_timestamp,
        parent,
        token_events,
        usage_record_events,
        line_offset,
        has_billable_tokens,
        incomplete_tail,
        skipped_lines,
    })
}

/// One rollout file of a parent thread, as seen from a child's fork time.
#[derive(Debug, Clone)]
struct ParentSnapshot {
    /// Token signatures written at or before the cutoff, in file order.
    signatures: Vec<TokenUsageSignature>,
    /// The latest timestamp in the file, however far past the cutoff.
    max_timestamp: Option<DateTime<Utc>>,
    /// Every record decoded successfully and the file stamp stayed unchanged.
    /// Required before treating an archived, idle parent as a complete snapshot.
    verified_snapshot: bool,
}

/// File stamp combining modification time, size, and platform file identity.
// Adapted from farion1231/cc-switch 506f3cf8 (MIT)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParentFileStamp {
    modified_nanos: i64,
    size: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    /// 卷序列号 + 文件 ID。`None`：文件系统不提供文件 ID（Windows 访问
    /// `\\wsl.localhost\...` 的 9P 共享时返回 ERROR_NOT_SUPPORTED），只凭
    /// 修改时间和大小判断文件变没变，否则 WSL 上的父 rollout 永远验证不了。
    #[cfg(windows)]
    identity: Option<(u64, [u8; 16])>,
}

impl ParentFileStamp {
    fn from_file(file: &fs::File) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        #[cfg(windows)]
        let identity = windows_file_identity(file).ok()?;
        Some(Self {
            modified_nanos: metadata_modified_nanos(&metadata),
            size: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(windows)]
            identity,
        })
    }

    fn from_path(path: &Path) -> Option<Self> {
        let file = open_regular_file_no_symlink(path).ok()?;
        Self::from_file(&file)
    }
}

/// `Ok(None)`：文件系统不支持查询文件 ID；其他失败照常报错。
// Adapted from farion1231/cc-switch 506f3cf8 (MIT)
#[cfg(windows)]
fn windows_file_identity(file: &fs::File) -> std::io::Result<Option<(u64, [u8; 16])>> {
    let mut information = FILE_ID_INFO::default();
    // SAFETY: `file` owns a live handle for this call, and `information` is a
    // valid writable FILE_ID_INFO buffer of the size passed to Windows.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileIdInfo,
            std::ptr::addr_of_mut!(information).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0;
    if succeeded {
        return Ok(Some((
            information.VolumeSerialNumber,
            information.FileId.Identifier,
        )));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER) => Ok(None),
        _ => Err(error),
    }
}

fn cache_parent_snapshot(
    cache_key: (PathBuf, i64),
    stamp: Option<ParentFileStamp>,
    after_stamp: Option<ParentFileStamp>,
    snapshot: &ParentSnapshot,
) {
    // A failed final metadata read is transient, not a stable invalid snapshot.
    if stamp.is_some() && stamp == after_stamp {
        if let (Some(stamp), Ok(mut caches)) = (stamp, replay_caches().lock()) {
            caches
                .parent_signatures
                .insert(cache_key, (stamp, snapshot.clone()));
        }
    }
}

fn parent_snapshot_before(
    parent_path: &Path,
    cutoff: DateTime<Utc>,
) -> Result<ParentSnapshot, String> {
    let cache_key = (parent_path.to_path_buf(), cutoff.timestamp_micros());
    let file = open_regular_file_no_symlink(parent_path).map_err(|error| {
        format!(
            "父 rollout {}: 无法打开文件: {error}",
            parent_path.display()
        )
    })?;
    let stamp = ParentFileStamp::from_file(&file);
    if let Ok(caches) = replay_caches().lock() {
        if let Some((cached_stamp, snapshot)) = caches.parent_signatures.get(&cache_key) {
            // Signatures up to a cutoff the file already reached never change as
            // it grows. An earlier page of a paginated thread stops growing short
            // of a later child's fork time; reuse it while the file is unchanged.
            let reached = snapshot
                .max_timestamp
                .is_some_and(|timestamp| timestamp >= cutoff);
            if reached || stamp == Some(*cached_stamp) {
                return Ok(snapshot.clone());
            }
        }
    }

    // A compressed parent is read through the same bounded decoder.
    let mut reader = open_rollout_reader_from_file(parent_path, file)
        .map_err(|error| format!("父 rollout {}: {error}", parent_path.display()))?;
    let mut signatures = Vec::new();
    let mut max_timestamp: Option<DateTime<Utc>> = None;
    let mut complete_records = true;

    // 必须扫描完整父文件并逐行应用 cutoff，不能在首个未来时间戳处 break：
    // rollout 写入顺序不承诺时间戳严格单调。
    while let Some((raw_line, truncated, terminated)) =
        read_capped_line(&mut reader, MAX_SESSION_LINE_BYTES)
            .map_err(|error| format!("读取父 rollout {} 失败: {error}", parent_path.display()))?
    {
        if !terminated
            && (truncated || serde_json::from_slice::<serde_json::Value>(&raw_line).is_err())
        {
            return Err(format!(
                "父 rollout {} 的尾行尚未写完",
                parent_path.display()
            ));
        }
        if truncated {
            complete_records = false;
            log::warn!(
                "[CODEX-SYNC] 跳过父 rollout 超长行（>{MAX_SESSION_LINE_BYTES} 字节）: {}",
                parent_path.display()
            );
            continue;
        }
        let Ok(line) = String::from_utf8(raw_line) else {
            complete_records = false;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            complete_records = false;
            continue;
        };
        let timestamp = parse_timestamp(value.get("timestamp"));
        if let Some(timestamp) = timestamp {
            max_timestamp = Some(max_timestamp.map_or(timestamp, |current| current.max(timestamp)));
        }
        if value.get("type").and_then(serde_json::Value::as_str) != Some("event_msg")
            || value
                .get("payload")
                .and_then(|payload| payload.get("type"))
                .and_then(serde_json::Value::as_str)
                != Some("token_count")
        {
            continue;
        }
        let Some(info) = value
            .get("payload")
            .and_then(|payload| payload.get("info"))
            .filter(|info| !info.is_null())
        else {
            continue;
        };
        let Some(signature) = parse_token_signature(info) else {
            continue;
        };
        let Some(timestamp) = timestamp else {
            return Err(format!(
                "父 rollout {} 的 token_count 缺少有效 timestamp",
                parent_path.display()
            ));
        };
        if timestamp <= cutoff {
            signatures.push(signature);
        }
    }

    let after_stamp = ParentFileStamp::from_path(parent_path);
    let snapshot = ParentSnapshot {
        signatures,
        max_timestamp,
        verified_snapshot: complete_records && stamp.is_some() && stamp == after_stamp,
    };
    cache_parent_snapshot(cache_key, stamp, after_stamp, &snapshot);
    Ok(snapshot)
}

fn resolve_parent_signatures(
    parent_id: &str,
    cutoff: DateTime<Utc>,
    rollout_index: &RolloutIndex,
    child: &ParsedCodexFile,
) -> Result<Vec<TokenUsageSignature>, String> {
    let Some(candidates) = rollout_index.get(parent_id) else {
        return Err(format!("找不到父 rollout: {parent_id}"));
    };

    // One thread id can name several files. Copies of one rollout (sessions/
    // and archived_sessions/) must agree up to the cutoff and each must reach
    // it; continuation pages (`<parent_id>_<rolloutId>`) are later segments of
    // the thread. Once a page fills up the first one stops growing, so the
    // segments are joined in file-name (start time) order before checking that
    // the thread was written up to the child's fork time.
    // Adapted from farion1231/cc-switch c05906bb + 34734871 (MIT)
    let mut ordered: Vec<&PathBuf> = candidates.iter().collect();
    ordered.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    let mut segments: Vec<(Option<String>, ParentSnapshot)> = Vec::new();
    let mut all_verified_archived = true;
    for candidate in ordered {
        let snapshot = parent_snapshot_before(candidate, cutoff)?;
        // Any live copy or malformed/unstable archive retains the timestamp guard.
        all_verified_archived &= snapshot.verified_snapshot
            && candidate
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "archived_sessions");
        let rollout_id = thread_id_from_filename(candidate);
        if let Some((_, segment)) = segments.iter_mut().find(|(id, _)| *id == rollout_id) {
            if segment.signatures != snapshot.signatures {
                return Err(format!(
                    "父 rollout UUID {parent_id} 对应多个内容不一致的文件"
                ));
            }
            // A segment counts only as far as its shortest copy was written.
            segment.max_timestamp = match (segment.max_timestamp, snapshot.max_timestamp) {
                (Some(current), Some(other)) => Some(current.min(other)),
                _ => None,
            };
            continue;
        }
        segments.push((rollout_id, snapshot));
    }
    if segments.is_empty() {
        return Err(format!("找不到父 rollout: {parent_id}"));
    }

    let written_until = segments
        .iter()
        .filter_map(|(_, segment)| segment.max_timestamp)
        .max();
    // Legacy forks copy token snapshots and may rewrite their timestamps to the
    // fork time, without recording ordinal/history_base boundaries. An archived
    // parent will never advance to that time. Use its verified snapshot only
    // when we can identify a copied prefix and all child events have exact
    // request usage after the fork. Keep prefix stripping and native request IDs.
    if all_verified_archived
        && written_until.is_some_and(|timestamp| timestamp < cutoff)
        && child.bounded_history.is_none()
    {
        let signatures: Vec<TokenUsageSignature> = segments
            .iter()
            .flat_map(|(_, segment)| segment.signatures.iter().cloned())
            .collect();
        let prefix = matching_replay_prefix(&child.token_events, &signatures);
        if let Some(last_replayed) = prefix
            .checked_sub(1)
            .and_then(|index| child.token_events.get(index))
        {
            if child
                .usage_record_events
                .iter()
                .all(|event| event.line_offset > last_replayed.line_offset)
                && child_events_after_replay(child, prefix).is_some()
                && child.token_events[prefix..]
                    .iter()
                    .all(|event| !signatures.contains(&event.signature))
            {
                return Ok(signatures);
            }
        }
    }
    if written_until.is_none_or(|timestamp| timestamp < cutoff) {
        return Err(format!("父 rollout {parent_id} 尚未写到 child fork 时刻"));
    }
    Ok(segments
        .into_iter()
        .flat_map(|(_, segment)| segment.signatures)
        .collect())
}

fn matching_replay_prefix(child: &[ParsedTokenEvent], parent: &[TokenUsageSignature]) -> usize {
    let mut parent_offset = 0usize;
    let mut matched = 0usize;
    for event in child {
        let Some(relative_match) = parent[parent_offset..]
            .iter()
            .position(|signature| signature == &event.signature)
        else {
            break;
        };
        parent_offset += relative_match + 1;
        matched += 1;
    }
    matched
}

fn mark_deferred(
    file_path: &Path,
    modified: i64,
    size: u64,
    reason: PendingReason,
) -> CodexFileSyncResult {
    let entry = PendingEntry {
        modified,
        size,
        reason,
    };
    let should_warn = replay_caches()
        .lock()
        .ok()
        .and_then(|mut caches| {
            caches
                .pending
                .insert(file_path.to_path_buf(), entry.clone())
        })
        .as_ref()
        != Some(&entry);
    if should_warn {
        let reason = match &entry.reason {
            PendingReason::MissingParent(parent) => format!("找不到父 rollout {parent}"),
            PendingReason::Stable(reason) | PendingReason::Retryable(reason) => reason.clone(),
        };
        log::warn!("[CODEX-SYNC] deferred {}: {reason}", file_path.display());
    }
    CodexFileSyncResult {
        deferred: true,
        ..CodexFileSyncResult::default()
    }
}

/// Copied legacy snapshots are verified by prefix alignment, so their original
/// timestamps and cumulative-only usage must not constrain the child's requests.
// Adapted from farion1231/cc-switch 34734871 (MIT)
fn child_events_after_replay(parsed: &ParsedCodexFile, prefix: usize) -> Option<()> {
    let cutoff = parsed.root_timestamp?;
    let replay_end = if prefix == 0 {
        0
    } else {
        parsed.token_events.get(prefix - 1)?.line_offset
    };
    let after_fork = |timestamp: &Option<String>, undated: bool| -> Option<()> {
        let at = DateTime::parse_from_rfc3339(timestamp.as_deref()?).ok()?;
        (!undated && at.with_timezone(&Utc) > cutoff).then_some(())
    };
    for event in parsed.token_events.get(prefix..)? {
        let last = event.signature.last.as_ref()?;
        last.input?;
        last.output?;
        after_fork(&event.timestamp, event.undated)?;
    }
    for event in parsed
        .usage_record_events
        .iter()
        .filter(|event| event.line_offset > replay_end)
    {
        if !event.exact_request_counters {
            return None;
        }
        after_fork(&event.timestamp, event.undated)?;
    }
    Some(())
}

/// Adapted from CC Switch (MIT), commit 457f898c771cc142cd2219037b8107e225deda6b.
/// Codex 0.167+ can start a fork at the parent's cutoff ordinal without copying
/// history. Accept only explicit fork edges and exact, dated child requests;
/// spawn ownership, copied history and incomplete counters keep the old path.
fn verified_ordinal_fork(parsed: &ParsedCodexFile) -> Option<()> {
    if !matches!(parsed.parent, ParentResolution::Parent { forked: true, .. })
        || !parsed.starts_at_fork_ordinal
        || parsed.token_events.is_empty()
    {
        return None;
    }
    child_events_after_replay(parsed, 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForkRequestEvidence {
    response_id: String,
    thread_id: String,
    usage: CumulativeTokens,
}

#[derive(Debug)]
struct ForkFileEvidence {
    requests: HashMap<String, (DateTime<Utc>, ForkRequestEvidence)>,
    token_lines: HashMap<i64, ForkRequestEvidence>,
    stamp: ParentFileStamp,
}

/// Legacy copied history retains response IDs and the original request owner,
/// even when every envelope timestamp is rewritten. Read a complete, stable
/// snapshot and pair records exactly as the ordinary token parser does.
// Adapted from farion1231/cc-switch 34734871 (MIT)
fn read_fork_file_evidence(path: &Path) -> Option<Arc<ForkFileEvidence>> {
    let file = open_regular_file_no_symlink(path).ok()?;
    let stamp = ParentFileStamp::from_file(&file)?;
    if let Some(cached) = replay_caches().lock().ok().and_then(|caches| {
        caches
            .fork_evidence
            .get(path)
            .filter(|entry| entry.stamp == stamp)
            .cloned()
    }) {
        return Some(cached);
    }
    let mut reader = open_rollout_reader_from_file(path, file).ok()?;
    let mut requests: HashMap<String, (DateTime<Utc>, ForkRequestEvidence)> = HashMap::new();
    let mut token_lines = HashMap::new();
    let mut pending: Option<ForkRequestEvidence> = None;
    let mut line_offset = 0i64;
    while let Some((raw_line, truncated, terminated)) =
        read_capped_line(&mut reader, MAX_SESSION_LINE_BYTES).ok()?
    {
        if truncated {
            return None;
        }
        line_offset += 1;
        let line = std::str::from_utf8(&raw_line).ok()?;
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        if !terminated && value.is_null() {
            return None;
        }
        let kind = value.get("type").and_then(serde_json::Value::as_str);
        if kind == Some("token_usage_record") {
            pending = None;
            let payload = value.get("payload")?;
            let usage = payload.get("usage").and_then(parse_cumulative_tokens)?;
            if counters_are_zero(&usage) {
                continue;
            }
            let response_id = non_empty_string(payload.get("response_id"))?;
            let owner = non_empty_string(payload.get("thread_id"))?;
            let thread_id = uuid::Uuid::parse_str(&owner).ok()?.hyphenated().to_string();
            if let Some(session_id) = payload
                .get("session_id")
                .and_then(serde_json::Value::as_str)
            {
                if uuid::Uuid::parse_str(session_id)
                    .ok()?
                    .hyphenated()
                    .to_string()
                    != thread_id
                {
                    return None;
                }
            }
            let evidence = ForkRequestEvidence {
                response_id: response_id.clone(),
                thread_id,
                usage,
            };
            let timestamp = parse_timestamp(value.get("timestamp"))?;
            if let Some((previous_ts, previous)) = requests.get_mut(&response_id) {
                if previous != &evidence {
                    return None;
                }
                *previous_ts = (*previous_ts).max(timestamp);
            } else {
                requests.insert(response_id, (timestamp, evidence.clone()));
            }
            pending = Some(evidence);
        } else if kind == Some("event_msg")
            && value
                .get("payload")
                .and_then(|payload| payload.get("type"))
                .and_then(serde_json::Value::as_str)
                == Some("token_count")
        {
            let Some(info) = value
                .get("payload")
                .and_then(|payload| payload.get("info"))
                .filter(|info| !info.is_null())
                .filter(|info| parse_token_signature(info).is_some())
            else {
                continue;
            };
            if let Some(evidence) = pending.take() {
                let last = info
                    .get("last_token_usage")
                    .and_then(parse_cumulative_tokens);
                // Total-only copied history can be paired too: the caller checks
                // its computed delta. New child requests still require exact last.
                if last.as_ref().is_none_or(|last| {
                    same_request_counters(last, &evidence.usage) || counters_are_zero(last)
                }) {
                    token_lines.insert(line_offset, evidence);
                }
            }
        }
    }
    if ParentFileStamp::from_path(path)? != stamp {
        return None;
    }
    let evidence = Arc::new(ForkFileEvidence {
        requests,
        token_lines,
        stamp,
    });
    if let Ok(mut caches) = replay_caches().lock() {
        caches
            .fork_evidence
            .insert(path.to_path_buf(), Arc::clone(&evidence));
    }
    Some(evidence)
}

/// A non-archived parent can remain idle forever too. Do not waive the time
/// guard based on idleness alone: verify each copied response against its parent
/// and require explicit child ownership for every new billable request.
// Adapted from farion1231/cc-switch 34734871 (MIT)
fn verified_owned_fork_prefix(
    parsed: &ParsedCodexFile,
    child_path: &Path,
    index: &RolloutIndex,
    child_file: Option<ParentFileStamp>,
) -> Option<usize> {
    let ParentResolution::Parent { id: parent_id, .. } = &parsed.parent else {
        return None;
    };
    if parsed.bounded_history.is_some() || !parsed.has_fork_provenance {
        return None;
    }
    let candidates = index.get(parent_id)?;
    // Multiple copies/pages need their existing resolution and conflict checks.
    if candidates.len() != 1 {
        return None;
    }
    let parent_path = &candidates[0];
    let cutoff = parsed.root_timestamp?;
    let snapshot = parent_snapshot_before(parent_path, cutoff).ok()?;
    if !snapshot.verified_snapshot {
        return None;
    }
    // Recovery is only needed for the idle-parent timestamp failure. Normal
    // forks must not trigger a second read/decompression of either rollout.
    if snapshot.max_timestamp.is_none_or(|last| last >= cutoff) {
        return None;
    }
    let prefix = matching_replay_prefix(&parsed.token_events, &snapshot.signatures);
    let replay_end = parsed.token_events.get(prefix.checked_sub(1)?)?.line_offset;
    child_events_after_replay(parsed, prefix)?;
    let child_id = parsed.meta_thread_id.as_deref()?;
    let parent = read_fork_file_evidence(parent_path)?;
    let child = read_fork_file_evidence(child_path)?;
    if Some(child.stamp) != child_file {
        return None;
    }
    for event in parsed
        .token_events
        .iter()
        .filter(|event| event.event_index.is_some())
    {
        let evidence = child.token_lines.get(&event.line_offset)?;
        let delta = clamp_cache_counters(request_delta(&evidence.usage));
        if (
            delta.input,
            delta.cached_input,
            delta.cache_write_input,
            delta.output,
        ) != (
            event.delta.input,
            event.delta.cached_input,
            event.delta.cache_write_input,
            event.delta.output,
        ) {
            return None;
        }
        if event.line_offset <= replay_end {
            if evidence.thread_id == child_id {
                return None;
            }
            let (timestamp, inherited) = parent.requests.get(&evidence.response_id)?;
            if *timestamp > cutoff || inherited != evidence {
                return None;
            }
        } else if evidence.thread_id != child_id
            || parent.requests.contains_key(&evidence.response_id)
        {
            return None;
        }
    }
    for event in &parsed.usage_record_events {
        // Fallback records have a separate insertion path; copied fallbacks
        // must stay deferred until that path can also strip them safely.
        if event.line_offset <= replay_end {
            return None;
        }
        // `usage_record_events` record the line_offset of the `token_usage_record`;
        // match it against the paired `token_count` line or direct child request.
        let matching_evidence = child.token_lines.iter().find_map(|(&token_line, ev)| {
            (token_line > event.line_offset
                && same_request_counters(
                    &ev.usage,
                    &CumulativeTokens {
                        input: u64::from(event.delta.input),
                        cached_input: u64::from(event.delta.cached_input),
                        cache_write_input: u64::from(event.delta.cache_write_input),
                        output: u64::from(event.delta.output),
                    },
                ))
            .then_some(ev)
        })?;
        if matching_evidence.thread_id != child_id
            || parent.requests.contains_key(&matching_evidence.response_id)
        {
            return None;
        }
    }
    // The parent must still be the same snapshot used for the identity checks.
    if ParentFileStamp::from_path(parent_path)? != parent.stamp {
        return None;
    }
    Some(prefix)
}

/// Called only on a replay-cache miss. Successful normal alignment needs no
/// request-evidence scan; an idle-parent recovery shares the same prefix cache.
fn resolve_parent_replay_prefix(
    parent_id: &str,
    cutoff: DateTime<Utc>,
    index: &RolloutIndex,
    parsed: &ParsedCodexFile,
    child_path: &Path,
    child_file: Option<ParentFileStamp>,
) -> Result<usize, String> {
    match resolve_parent_signatures(parent_id, cutoff, index, parsed) {
        Ok(signatures) => Ok(matching_replay_prefix(&parsed.token_events, &signatures)),
        Err(reason) => {
            verified_owned_fork_prefix(parsed, child_path, index, child_file).ok_or(reason)
        }
    }
}

/// Largest parent prefix a bounded reference may ask to be verified.
const MAX_BOUNDED_HISTORY_BYTES: u64 = 64 * 1024 * 1024;

/// A bounded-reference fork stores only its own requests. Accept it only with a
/// complete physical parent prefix (byte range, consecutive ordinals) and an
/// exact inherited counter baseline; otherwise the existing replay/deferred
/// path applies. Rollout files are never rewritten.
///
/// Without this a parent that went idle before the fork was deferred forever,
/// because the replay logic waits for the parent to be written past the fork
/// time, and a strict rebuild failed on the deferred file.
fn verified_bounded_fork(parsed: &ParsedCodexFile, index: &RolloutIndex) -> Option<()> {
    let ParentResolution::Parent { id: parent_id, .. } = &parsed.parent else {
        return None;
    };
    let reference = parsed.bounded_history.as_ref()?;
    if reference.get("thread_id")?.as_str()? != parent_id {
        return None;
    }
    let end = reference.get("end_byte_offset")?.as_u64()?;
    let count = reference.get("end_ordinal_exclusive")?.as_u64()?;
    if end == 0 || end > MAX_BOUNDED_HISTORY_BYTES || count == 0 {
        return None;
    }
    let cutoff = parsed.root_timestamp?;
    let first = parsed.token_events.first()?;

    // Reject copied or replayed history, cumulative-only accounting and
    // missing timestamps: every request of this file must be newer than the fork.
    let after_fork = |timestamp: &Option<String>, undated: bool| -> Option<()> {
        let at = DateTime::parse_from_rfc3339(timestamp.as_deref()?).ok()?;
        (!undated && at.with_timezone(&Utc) > cutoff).then_some(())
    };
    for event in &parsed.token_events {
        let last = event.signature.last.as_ref()?;
        last.input?;
        last.output?;
        after_fork(&event.timestamp, event.undated)?;
    }
    for event in &parsed.usage_record_events {
        after_fork(&event.timestamp, event.undated)?;
    }

    // The first count is the inherited total plus the child's own request.
    let total = first.signature.total.as_ref()?;
    let last = first.signature.last.as_ref()?;
    let counter_baseline = |total: Option<u64>, last: Option<u64>| match (total, last) {
        (Some(total), Some(last)) => total.checked_sub(last).map(Some),
        (None, None) => Some(None),
        _ => None,
    };
    let baseline = TokenCountersSignature {
        input: Some(total.input?.checked_sub(last.input?)?),
        cached_input: Some(total.cached_input?.checked_sub(last.cached_input?)?),
        cache_write_input: counter_baseline(total.cache_write_input, last.cache_write_input)?,
        output: Some(total.output?.checked_sub(last.output?)?),
        reasoning_output: Some(
            total
                .reasoning_output?
                .checked_sub(last.reasoning_output?)?,
        ),
        total: Some(total.total?.checked_sub(last.total?)?),
    };

    let mut verified = false;
    for path in index.get(parent_id)? {
        // The reference names one physical rollout, not every page of the thread.
        if thread_id_from_filename(path).as_deref() != Some(parent_id) {
            continue;
        }
        let file = open_regular_file_no_symlink(path).ok()?;
        let before = ParentFileStamp::from_file(&file)?;
        let mut reader = open_rollout_reader_from_file(path, file).ok()?;
        let mut used = 0u64;
        let mut ordinal = 0u64;
        let mut first_record = true;
        let mut parent_total = None;
        while used < end {
            let mut line = Vec::new();
            let read = reader
                .by_ref()
                .take(end - used)
                .read_until(b'\n', &mut line)
                .ok()?;
            if read == 0 || line.last() != Some(&b'\n') {
                return None;
            }
            used += read as u64;
            let value: serde_json::Value = serde_json::from_slice(&line).ok()?;
            if first_record {
                ordinal = value.get("ordinal")?.as_u64()?;
                let inherited = value
                    .pointer("/payload/history_base/end_ordinal_exclusive")
                    .and_then(|ordinal| ordinal.as_u64())
                    .unwrap_or(0);
                if ordinal != inherited
                    || value.get("type")?.as_str()? != "session_meta"
                    || value.pointer("/payload/id")?.as_str()? != parent_id
                {
                    return None;
                }
                first_record = false;
            }
            if value.get("ordinal")?.as_u64()? != ordinal {
                return None;
            }
            ordinal = ordinal.checked_add(1)?;
            if value.get("type").and_then(|kind| kind.as_str()) == Some("event_msg")
                && value
                    .pointer("/payload/type")
                    .and_then(|kind| kind.as_str())
                    == Some("token_count")
            {
                if let Some(total) = value.pointer("/payload/info/total_token_usage") {
                    parent_total = parse_signature_counters(Some(total));
                }
            }
        }
        // The prefix must not have changed while it was verified.
        if ParentFileStamp::from_path(path)? != before {
            return None;
        }
        if used != end || ordinal != count || parent_total.as_ref() != Some(&baseline) {
            return None;
        }
        verified = true;
    }
    verified.then_some(())
}

/// 同步单个 Codex JSONL 文件。
fn sync_single_codex_file(
    db: &Database,
    file_path: &Path,
    rollout_index: &RolloutIndex,
    strict: bool,
) -> Result<CodexFileSyncResult, AppError> {
    let file_path_str = file_path.to_string_lossy().to_string();

    // 获取文件元数据
    let metadata = fs::metadata(file_path)
        .map_err(|e| AppError::Config(format!("无法读取文件元数据: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_size = metadata.len();

    // 检查同步状态
    let (last_modified, last_offset, last_file_size) = get_codex_sync_state(db, file_path)?;

    // 文件未变化则跳过
    if file_modified == last_modified && last_file_size == Some(file_size) {
        return Ok(CodexFileSyncResult::default());
    }

    if let Ok(mut caches) = replay_caches().lock() {
        if let Some(pending) = caches.pending.get(file_path).cloned() {
            if pending.modified == file_modified && pending.size == file_size {
                match &pending.reason {
                    PendingReason::MissingParent(parent) if !rollout_index.contains_key(parent) => {
                        return Ok(CodexFileSyncResult {
                            deferred: true,
                            ..CodexFileSyncResult::default()
                        });
                    }
                    PendingReason::Stable(_) => {
                        return Ok(CodexFileSyncResult {
                            deferred: true,
                            ..CodexFileSyncResult::default()
                        });
                    }
                    PendingReason::Retryable(_) => {
                        caches.pending.remove(file_path);
                    }
                    _ => {
                        caches.pending.remove(file_path);
                    }
                }
            }
        }
    }

    let child_file = ParentFileStamp::from_path(file_path);
    let parsed = parse_codex_file(file_path, thread_id_from_filename(file_path), strict)?;
    // Retry unfinished tails even if the writer's timestamp has coarse resolution.
    let acknowledged_modified = if parsed.incomplete_tail {
        0
    } else {
        file_modified
    };
    let acknowledged_size = (!parsed.incomplete_tail).then_some(file_size);
    if !parsed.has_billable_tokens {
        update_codex_sync_state(
            db,
            &file_path_str,
            acknowledged_modified,
            parsed.line_offset,
            acknowledged_size,
        )?;
        return Ok(CodexFileSyncResult {
            deferred: parsed.incomplete_tail,
            skipped_lines: parsed.skipped_lines,
            ..Default::default()
        });
    }
    let Some(root_thread_id) = parsed.root_thread_id.as_deref() else {
        return Ok(mark_deferred(
            file_path,
            file_modified,
            file_size,
            PendingReason::Stable("文件名缺少有效的尾部 UUID".to_string()),
        ));
    };
    if !parsed.root_meta_seen {
        return Ok(mark_deferred(
            file_path,
            file_modified,
            file_size,
            PendingReason::Stable("含计费 token 但尚无 session_meta".to_string()),
        ));
    }

    let replay_prefix = match &parsed.parent {
        ParentResolution::None => 0,
        ParentResolution::Deferred(reason) => {
            return Ok(mark_deferred(
                file_path,
                file_modified,
                file_size,
                PendingReason::Stable(reason.clone()),
            ));
        }
        // A spawn edge records ownership, not copied history. With the
        // parent's rollout gone there is nothing to recognise as a replay, so
        // the sub-agent's usage is imported rather than deferred forever,
        // which would also block every strict rebuild.
        ParentResolution::Parent { id, forked: false } if !rollout_index.contains_key(id) => 0,
        // A bounded-reference fork has no replayed prefix to skip once its
        // parent baseline is verified.
        ParentResolution::Parent { .. }
            if verified_ordinal_fork(&parsed).is_some()
                || verified_bounded_fork(&parsed, rollout_index).is_some() =>
        {
            0
        }
        ParentResolution::Parent { id: parent_id, .. } => {
            let Some(cutoff) = parsed.root_timestamp else {
                return Ok(mark_deferred(
                    file_path,
                    file_modified,
                    file_size,
                    PendingReason::Stable(
                        "parented rollout 的 root meta 缺少有效 timestamp".to_string(),
                    ),
                ));
            };
            if let Ok(caches) = replay_caches().lock() {
                if let Some(&(cached_modified, cached_size, prefix)) =
                    caches.replay_prefixes.get(file_path)
                {
                    if cached_modified == file_modified && cached_size == file_size {
                        prefix
                    } else {
                        drop(caches);
                        let prefix = match resolve_parent_replay_prefix(
                            parent_id,
                            cutoff,
                            rollout_index,
                            &parsed,
                            file_path,
                            child_file,
                        ) {
                            Ok(prefix) => prefix,
                            Err(reason) => {
                                let pending_reason = if rollout_index.contains_key(parent_id) {
                                    PendingReason::Retryable(reason)
                                } else {
                                    PendingReason::MissingParent(parent_id.clone())
                                };
                                return Ok(mark_deferred(
                                    file_path,
                                    file_modified,
                                    file_size,
                                    pending_reason,
                                ));
                            }
                        };
                        if let Ok(mut caches) = replay_caches().lock() {
                            caches.replay_prefixes.insert(
                                file_path.to_path_buf(),
                                (file_modified, file_size, prefix),
                            );
                        }
                        prefix
                    }
                } else {
                    drop(caches);
                    let prefix = match resolve_parent_replay_prefix(
                        parent_id,
                        cutoff,
                        rollout_index,
                        &parsed,
                        file_path,
                        child_file,
                    ) {
                        Ok(prefix) => prefix,
                        Err(reason) => {
                            let pending_reason = if rollout_index.contains_key(parent_id) {
                                PendingReason::Retryable(reason)
                            } else {
                                PendingReason::MissingParent(parent_id.clone())
                            };
                            return Ok(mark_deferred(
                                file_path,
                                file_modified,
                                file_size,
                                pending_reason,
                            ));
                        }
                    };
                    if let Ok(mut caches) = replay_caches().lock() {
                        caches
                            .replay_prefixes
                            .insert(file_path.to_path_buf(), (file_modified, file_size, prefix));
                    }
                    prefix
                }
            } else {
                resolve_parent_replay_prefix(
                    parent_id,
                    cutoff,
                    rollout_index,
                    &parsed,
                    file_path,
                    child_file,
                )
                .map_err(AppError::Config)?
            }
        }
    };

    if let Ok(mut caches) = replay_caches().lock() {
        caches.pending.remove(file_path);
    }

    let mut result = CodexFileSyncResult {
        deferred: parsed.incomplete_tail,
        skipped_lines: parsed.skipped_lines,
        ..Default::default()
    };
    // 整个文件共用一次锁 + 单事务批量提交（v2.5.0 G7）：旧实现每个 token
    // 事件独立取 Mutex 并隐式提交，大历史库导入时明显拖慢并阻塞 UI 查询。
    let conn = lock_conn!(db.conn);
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| AppError::Database(format!("开启导入事务失败: {e}")))?;
    for (token_offset, event) in parsed.token_events.iter().enumerate() {
        let Some(event_index) = event.event_index else {
            continue;
        };
        if token_offset < replay_prefix {
            if event.line_offset > last_offset {
                result.skipped = result.skipped.saturating_add(1);
            }
            continue;
        }
        if event.line_offset <= last_offset {
            continue;
        }

        let request_id = format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{root_thread_id}:{event_index}");
        match insert_codex_session_entry(
            &tx,
            &request_id,
            &event.delta,
            &event.model,
            parsed.source_session_id.as_deref(),
            event.timestamp.as_deref(),
            &mut result.suspected_duplicates,
        ) {
            Ok(true) => {
                result.imported = result.imported.saturating_add(1);
                if event.undated {
                    result.undated_events = result.undated_events.saturating_add(1);
                }
            }
            Ok(false) => result.skipped = result.skipped.saturating_add(1),
            Err(e) => return Err(e),
        }
    }
    // Records inside the history a fork replays belong to the parent.
    let replayed_through = replay_prefix
        .checked_sub(1)
        .and_then(|last| parsed.token_events.get(last))
        .map_or(0, |event| event.line_offset);
    for event in &parsed.usage_record_events {
        if event.line_offset <= last_offset || event.line_offset <= replayed_through {
            continue;
        }
        let request_id = format!(
            "{CODEX_THREAD_REQUEST_ID_PREFIX}:{root_thread_id}:{}",
            event.request_suffix
        );
        match insert_codex_session_entry(
            &tx,
            &request_id,
            &event.delta,
            &event.model,
            parsed.source_session_id.as_deref(),
            event.timestamp.as_deref(),
            &mut result.suspected_duplicates,
        ) {
            Ok(true) => {
                result.imported = result.imported.saturating_add(1);
                if event.undated {
                    result.undated_events = result.undated_events.saturating_add(1);
                }
            }
            Ok(false) => result.skipped = result.skipped.saturating_add(1),
            Err(e) => return Err(e),
        }
    }
    tx.commit()
        .map_err(|e| AppError::Database(format!("提交导入事务失败: {e}")))?;
    drop(conn);

    update_codex_sync_state(
        db,
        &file_path_str,
        acknowledged_modified,
        parsed.line_offset,
        acknowledged_size,
    )?;
    Ok(result)
}

/// 插入单条 Codex 会话记录到 proxy_request_logs
///
/// 调用方负责持锁并（可选地）套事务：批量导入路径传入同一个
/// `Transaction`（Deref 到 `Connection`），单元测试可直接传裸连接。
fn insert_codex_session_entry(
    conn: &rusqlite::Connection,
    request_id: &str,
    delta: &DeltaTokens,
    model: &str,
    session_id: Option<&str>,
    timestamp: Option<&str>,
    suspected_duplicates: &mut u32,
) -> Result<bool, AppError> {
    let created_at = timestamp
        .and_then(|ts| {
            chrono::DateTime::parse_from_rfc3339(ts)
                .ok()
                .map(|dt| dt.timestamp())
        })
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        });

    let dedup_key = DedupKey {
        session_id,
        app_type: "codex",
        model,
        input_tokens: delta.input,
        output_tokens: delta.output,
        cache_read_tokens: delta.cached_input,
        cache_creation_tokens: delta.cache_write_input,
        created_at,
    };
    if should_skip_session_insert(conn, request_id, &dedup_key)? {
        return Ok(false);
    }
    if has_suspected_codex_session_duplicate(conn, request_id, &dedup_key)? {
        *suspected_duplicates = suspected_duplicates.saturating_add(1);
        log::warn!(
            "[CODEX-SYNC] 疑似重复会话用量: request_id={request_id}, model={model}, input={}, output={}, cache_read={}",
            delta.input,
            delta.output,
            delta.cached_input
        );
    }

    // 计算费用
    let usage = TokenUsage {
        input_tokens: delta.input,
        output_tokens: delta.output,
        cache_read_tokens: delta.cached_input,
        cache_creation_tokens: delta.cache_write_input,
        cache_creation_1h_tokens: 0,
        model: Some(model.to_string()),
        message_id: None,
    };

    let pricing = find_codex_pricing(conn, model);
    let multiplier = Decimal::from(1);
    let (input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost) = match pricing
    {
        Some(p) => {
            let cost = CostCalculator::calculate_for_app("codex", &usage, &p, multiplier);
            (
                cost.input_cost.to_string(),
                cost.output_cost.to_string(),
                cost.cache_read_cost.to_string(),
                cost.cache_creation_cost.to_string(),
                cost.total_cost.to_string(),
            )
        }
        None => (
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        ),
    };

    let inserted_rows = conn
        .execute(
            "INSERT OR IGNORE INTO proxy_request_logs (
            request_id, provider_id, app_type, model, request_model,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
            latency_ms, first_token_ms, status_code, error_message, session_id,
            provider_type, is_streaming, cost_multiplier, created_at, data_source
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
            rusqlite::params![
                request_id,
                "_codex_session",    // provider_id
                "codex",             // app_type
                model,
                model,               // request_model = model
                delta.input,
                delta.output,
                delta.cached_input,
                delta.cache_write_input,
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                0i64,                // latency_ms
                Option::<i64>::None, // first_token_ms
                200i64,              // status_code
                Option::<String>::None, // error_message
                session_id.map(|s| s.to_string()),
                Some("codex_session"), // provider_type
                1i64,                // is_streaming
                "1.0",               // cost_multiplier
                created_at,
                "codex_session",     // data_source
            ],
        )
        .map_err(|e| AppError::Database(format!("插入 Codex 会话日志失败: {e}")))?;

    Ok(inserted_rows > 0)
}

/// 查找 Codex 模型定价（带归一化）
fn find_codex_pricing(conn: &rusqlite::Connection, model_id: &str) -> Option<ModelPricing> {
    find_model_pricing(conn, &normalize_codex_model(model_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::session_usage::{get_sync_state, update_sync_state};
    use std::io::Write;
    use tempfile::tempdir;

    const PARENT_ID: &str = "00000000-0000-4000-8000-000000000001";
    const CHILD_A_ID: &str = "00000000-0000-4000-8000-000000000002";
    const CHILD_B_ID: &str = "00000000-0000-4000-8000-000000000003";
    const PARENT_PAGE_ID: &str = "00000000-0000-4000-8000-000000000004";

    fn write_jsonl(path: &Path, values: &[serde_json::Value]) {
        let contents = values
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(path, contents).unwrap();
    }

    fn rollout_path(dir: &Path, thread_id: &str) -> PathBuf {
        dir.join(format!("rollout-2026-07-10T03-00-00-{thread_id}.jsonl"))
    }

    fn session_meta_at(
        thread_id: &str,
        forked_from_id: Option<&str>,
        spawned_from_id: Option<&str>,
        timestamp: &str,
    ) -> serde_json::Value {
        let source = spawned_from_id.map_or_else(
            || serde_json::Value::String("cli".to_string()),
            |parent| {
                serde_json::json!({
                    "subagent": {
                        "thread_spawn": { "parent_thread_id": parent }
                    }
                })
            },
        );
        serde_json::json!({
            "timestamp": timestamp,
            "type": "session_meta",
            "payload": {
                "id": thread_id,
                "forked_from_id": forked_from_id,
                "source": source
            }
        })
    }

    fn session_meta(thread_id: &str) -> serde_json::Value {
        session_meta_at(thread_id, None, None, "2026-07-10T03:00:00Z")
    }

    fn turn_context_at(timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": timestamp,
            "type": "turn_context",
            "payload": { "model": "gpt-5.6-sol" }
        })
    }

    fn turn_context() -> serde_json::Value {
        turn_context_at("2026-07-10T03:00:01Z")
    }

    fn token_count_at(input: u64, cached: u64, output: u64, timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": timestamp,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": { "total_token_usage": {
                    "input_tokens": input,
                    "cached_input_tokens": cached,
                    "output_tokens": output,
                    "reasoning_output_tokens": 0,
                    "total_tokens": input + output
                }}
            }
        })
    }

    fn token_count(input: u64, cached: u64, output: u64) -> serde_json::Value {
        token_count_at(input, cached, output, "2026-07-10T03:00:02Z")
    }

    /// A count as current Codex writes it: the cumulative total plus the
    /// counters of the request that produced it (`[input, cached, output]`).
    fn token_count_with_last_at(
        total: [u64; 3],
        last: [u64; 3],
        timestamp: &str,
    ) -> serde_json::Value {
        let counters = |[input, cached, output]: [u64; 3]| {
            serde_json::json!({
                "input_tokens": input,
                "cached_input_tokens": cached,
                "output_tokens": output,
                "reasoning_output_tokens": 0,
                "total_tokens": input + output
            })
        };
        serde_json::json!({
            "timestamp": timestamp,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": counters(total),
                    "last_token_usage": counters(last)
                }
            }
        })
    }

    /// `(input, cache_read, output)` of every imported row, by request id.
    fn imported_usage(db: &Database) -> Result<Vec<(String, i64, i64, i64)>, AppError> {
        let conn = lock_conn!(db.conn);
        let mut statement = conn.prepare(
            "SELECT request_id, input_tokens, cache_read_tokens, output_tokens
             FROM proxy_request_logs WHERE data_source = 'codex_session' ORDER BY request_id",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn request_id(thread: &str, index: u32) -> String {
        format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{thread}:{index}")
    }

    fn turn_context_for_model_at(model: &str, timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": timestamp,
            "type": "turn_context",
            "payload": { "model": model }
        })
    }

    fn thread_settings_at(model: serde_json::Value, timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": timestamp,
            "type": "event_msg",
            "payload": {
                "type": "thread_settings_applied",
                "thread_settings": { "model": model }
            }
        })
    }

    fn sync_test_file(
        db: &Database,
        file: &Path,
        all_files: &[&Path],
    ) -> Result<CodexFileSyncResult, AppError> {
        let files = all_files
            .iter()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>();
        sync_single_codex_file(db, file, &build_rollout_index(&files), false)
    }

    #[test]
    fn cache_write_counters_participate_in_deltas_and_replay_signatures() {
        let counters = |writes| {
            serde_json::json!({
                "input_tokens": 100, "cached_input_tokens": 20,
                "cache_write_input_tokens": writes, "output_tokens": 5
            })
        };
        let first = parse_cumulative_tokens(&counters(30)).unwrap();
        assert_eq!(compute_delta(&None, &first).cache_write_input, 30);
        let next = parse_cumulative_tokens(&counters(50)).unwrap();
        let delta = compute_delta(&Some(first.clone()), &next);
        assert_eq!(delta.cache_write_input, 20);
        assert!(!delta.is_zero());
        assert_eq!(
            compute_delta(&Some(next.clone()), &first).cache_write_input,
            0
        );
        assert!(compute_delta(&Some(next.clone()), &next).is_zero());
        assert_ne!(
            parse_signature_counters(Some(&counters(30))),
            parse_signature_counters(Some(&counters(50)))
        );
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(-1),
            serde_json::json!("30"),
        ] {
            let mut value = counters(30);
            value["cache_write_input_tokens"] = invalid;
            assert_eq!(
                parse_cumulative_tokens(&value).unwrap().cache_write_input,
                0
            );
        }
        assert_eq!(
            parse_cumulative_tokens(&serde_json::json!({"input_tokens": 100}))
                .unwrap()
                .cache_write_input,
            0
        );
    }

    #[test]
    fn rollout_cache_writes_reach_storage_and_costs_for_total_and_last_usage(
    ) -> Result<(), AppError> {
        use std::str::FromStr;
        for (last_only, reported_writes, expected_writes) in [
            (false, 30, 30),
            (true, 30, 30),
            (false, 100, 80),
            (true, 100, 80),
        ] {
            let db = Database::memory()?;
            {
                let conn = lock_conn!(db.conn);
                conn.execute("INSERT OR REPLACE INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million, cache_read_cost_per_million, cache_creation_cost_per_million) VALUES ('gpt-5.6-sol', 'Test', '1', '0', '0', '2')", [])?;
            }
            let temp = tempdir().unwrap();
            let file = rollout_path(temp.path(), PARENT_ID);
            let mut first = token_count(100, 20, 0);
            first["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] =
                serde_json::json!(reported_writes);
            let mut values = vec![session_meta(PARENT_ID), turn_context()];
            if last_only {
                let counters = first["payload"]["info"]
                    .as_object_mut()
                    .unwrap()
                    .remove("total_token_usage")
                    .unwrap();
                first["payload"]["info"]["last_token_usage"] = counters;
                values.push(first);
            } else {
                let mut second = token_count_at(200, 40, 0, "2026-07-10T03:00:03Z");
                second["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] =
                    serde_json::json!(reported_writes * 2);
                values.extend([first, second.clone(), second]);
            }
            write_jsonl(&file, &values);
            let expected = if last_only { 1 } else { 2 };
            assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, expected);
            assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);
            let conn = lock_conn!(db.conn);
            let mut stmt = conn.prepare("SELECT input_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, cache_creation_cost_usd, total_cost_usd FROM proxy_request_logs WHERE data_source = 'codex_session'")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?;
            let mut count = 0;
            for row in rows {
                let (input, read, write, input_cost, write_cost, total) = row?;
                assert_eq!((input, read, write), (100, 20, expected_writes));
                assert_eq!(
                    Decimal::from_str(&input_cost).unwrap(),
                    Decimal::from(80 - expected_writes) / Decimal::from(1_000_000)
                );
                assert_eq!(
                    Decimal::from_str(&write_cost).unwrap(),
                    Decimal::from(expected_writes * 2) / Decimal::from(1_000_000)
                );
                assert_eq!(
                    Decimal::from_str(&total).unwrap(),
                    Decimal::from(80 + expected_writes) / Decimal::from(1_000_000)
                );
                count += 1;
            }
            assert_eq!(count, expected);
        }
        Ok(())
    }

    #[test]
    fn same_mtime_append_imports_only_new_usage() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(100, 50, 10),
            ],
        );
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        let before = get_codex_sync_state(&db, &file)?;
        let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(writer, "{}", token_count(200, 100, 20)).unwrap();
        writer.set_modified(modified).unwrap();
        assert_eq!(
            metadata_modified_nanos(&fs::metadata(&file).unwrap()),
            before.0
        );
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);
        let after = get_codex_sync_state(&db, &file)?;
        assert_eq!(after.1, 4);
        assert_eq!(after.2, Some(fs::metadata(&file).unwrap().len()));
        assert!(after.2 > before.2);
        let totals: (i64, i64, i64, i64) = lock_conn!(db.conn).query_row(
            "SELECT COUNT(*), SUM(input_tokens), SUM(cache_read_tokens), SUM(output_tokens)
             FROM proxy_request_logs WHERE data_source = 'codex_session'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(totals, (2, 200, 100, 20));
        Ok(())
    }

    #[test]
    fn archived_rollout_preserves_size_and_detects_same_mtime_growth() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let archived = temp.path().join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let source = rollout_path(&sessions, PARENT_ID);
        let target = rollout_path(&archived, PARENT_ID);
        write_jsonl(
            &source,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(100, 50, 10),
            ],
        );
        assert_eq!(sync_test_file(&db, &source, &[&source])?.imported, 1);
        let state = get_codex_sync_state(&db, &source)?;
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        fs::rename(&source, &target).unwrap();
        assert_eq!(get_codex_sync_state(&db, &target)?, state);
        assert_eq!(sync_test_file(&db, &target, &[&target])?.imported, 0);
        let mut writer = fs::OpenOptions::new().append(true).open(&target).unwrap();
        writeln!(writer, "{}", token_count(200, 100, 20)).unwrap();
        writer.set_modified(modified).unwrap();
        assert_eq!(sync_test_file(&db, &target, &[&target])?.imported, 1);
        assert_eq!(sync_test_file(&db, &target, &[&target])?.imported, 0);
        assert_eq!(get_codex_sync_state(&db, &target)?.1, 4);
        Ok(())
    }

    #[test]
    fn legacy_null_size_rescans_once_preserving_cursor() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(100, 50, 10),
                token_count(200, 100, 20),
            ],
        );
        let modified = metadata_modified_nanos(&fs::metadata(&file).unwrap());
        update_sync_state(&db, &file.to_string_lossy(), modified, 3)?;
        assert_eq!(get_codex_sync_state(&db, &file)?.2, None);
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        assert_eq!(
            get_codex_sync_state(&db, &file)?,
            (modified, 4, Some(fs::metadata(&file).unwrap().len()))
        );
        lock_conn!(db.conn).execute(
            "UPDATE session_log_sync SET last_synced_at = -1 WHERE file_path = ?1",
            [file.to_string_lossy().as_ref()],
        )?;
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);
        let synced: i64 = lock_conn!(db.conn).query_row(
            "SELECT last_synced_at FROM session_log_sync WHERE file_path = ?1",
            [file.to_string_lossy().as_ref()],
            |row| row.get(0),
        )?;
        assert_eq!(synced, -1);
        Ok(())
    }

    #[test]
    fn incomplete_tail_is_retried_when_completed() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        let header = format!("{}\n{}\n", session_meta(PARENT_ID), turn_context());
        let event = token_count(1000, 300, 50).to_string();
        fs::write(&file, format!("{header}{}", &event[..event.len() / 2])).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);
        assert_eq!(get_codex_sync_state(&db, &file)?.1, 2);
        assert_eq!(get_codex_sync_state(&db, &file)?.2, None);
        assert!(sync_test_file(&db, &file, &[&file])?.deferred);
        let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(writer, "{}", &event[event.len() / 2..]).unwrap();
        writer.set_modified(modified).unwrap();
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        assert_eq!(
            get_codex_sync_state(&db, &file)?.2,
            Some(fs::metadata(&file).unwrap().len())
        );
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);
        Ok(())
    }

    #[test]
    fn rebuild_failure_preserves_existing_usage() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let old = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &old,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(1000, 300, 50),
            ],
        );
        assert_eq!(sync_test_file(&db, &old, &[&old])?.imported, 1);
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        // A non-directory sessions path must propagate the discovery error.
        fs::write(temp.path().join("sessions"), "not a directory").unwrap();
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        let count: i64 = lock_conn!(db.conn)
            .query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[test]
    fn rebuild_import_error_does_not_replace_rows() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let file = rollout_path(&sessions, PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(1000, 300, 50),
            ],
        );
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        fs::write(sessions.join("broken.jsonl.zst"), "invalid zstd").unwrap();
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        let count: i64 = lock_conn!(db.conn)
            .query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        assert_eq!(count, 1);
        fs::remove_file(sessions.join("broken.jsonl.zst")).unwrap();
        let valid = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{valid}not JSON\n")).unwrap();
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        fs::write(&file, format!("{valid}{{\"type\":")).unwrap();
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 1);
        conn.execute_batch("INSERT INTO proxy_request_logs (
            request_id, provider_id, app_type, model, input_tokens, output_tokens,
            cache_read_tokens, latency_ms, status_code, created_at, data_source
        ) VALUES ('unrelated', '_gemini_session', 'gemini', 'gemini', 1, 1, 0, 0, 200, 1, 'gemini_session');")?;
        drop(conn);
        fs::write(&file, valid).unwrap();
        assert_eq!(
            rebuild_codex_usage_from_dir(&db, temp.path())?
                .sync
                .imported,
            1
        );
        let unrelated: i64 = lock_conn!(db.conn).query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE request_id = 'unrelated'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(unrelated, 1);
        Ok(())
    }

    #[test]
    fn compressed_reader_enforces_input_output_and_line_budgets() {
        let plain = b"{}\n".repeat(4096);
        let compressed = zstd::stream::encode_all(plain.as_slice(), 3).unwrap();
        assert!(compressed.len() < 1024);
        let mut reader = bounded_zstd_reader(compressed.as_slice(), 1024, 1024).unwrap();
        let mut accepted = 0;
        loop {
            match read_capped_line(&mut reader, 16) {
                Ok(Some((line, false, true))) => accepted += line.len() + 1,
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    break;
                }
                other => panic!("expected a hard decoded-byte error, got {other:?}"),
            }
        }
        assert!(
            accepted <= 1024,
            "do not drain the rest of an expansion bomb"
        );

        let mut exact = bounded_zstd_reader(
            compressed.as_slice(),
            compressed.len() as u64,
            plain.len() as u64,
        )
        .unwrap();
        let mut output = Vec::new();
        exact.read_to_end(&mut output).unwrap();
        assert_eq!(output, plain);
        let mut short = bounded_zstd_reader(
            compressed.as_slice(),
            compressed.len() as u64 - 1,
            plain.len() as u64,
        )
        .unwrap();
        assert!(short.read_to_end(&mut Vec::new()).is_err());

        // A huge single line must also obey the total budget while it is being
        // drained by read_capped_line, not only after a newline is found.
        let long_line = zstd::stream::encode_all(&vec![b'x'; 4096][..], 3).unwrap();
        let mut reader = bounded_zstd_reader(long_line.as_slice(), 1024, 1024).unwrap();
        assert!(read_capped_line(&mut reader, 16).is_err());
        let mut reader = bounded_zstd_reader(long_line.as_slice(), 1024, 4096).unwrap();
        assert_eq!(
            read_capped_line(&mut reader, 16).unwrap(),
            Some((Vec::new(), true, false))
        );

        // Concatenated zstd frames share the same output budget.
        let doubled = [compressed.as_slice(), compressed.as_slice()].concat();
        let mut reader = bounded_zstd_reader(doubled.as_slice(), 2048, plain.len() as u64).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn rebuild_rejects_legacy_proxy_identity_without_replacing_usage_or_cursor(
    ) -> Result<(), AppError> {
        for archived in [false, true] {
            let db = Database::memory()?;
            let timestamp = "2020-01-01T12:00:00Z";
            let ts = DateTime::parse_from_rfc3339(timestamp).unwrap().timestamp();
            {
                let conn = lock_conn!(db.conn);
                // Actual pre-provenance table shape, then startup's additive upgrade.
                conn.execute_batch(
                    "ALTER TABLE proxy_request_logs DROP COLUMN session_id_trusted;
                     ALTER TABLE usage_rollup_dedup DROP COLUMN session_id_trusted;",
                )?;
                conn.execute(
                    "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                     input_tokens, output_tokens, cache_read_tokens, latency_ms, status_code, created_at, session_id)
                     VALUES ('legacy-proxy', 'provider', 'codex', 'gpt-5.6-sol', 1000, 50, 300, 1, 200, ?1, 'codex_generated-uuid')",
                    [ts],
                )?;
                Database::create_tables_on_conn(&conn)?;
            }
            if archived {
                assert_eq!(db.rollup_and_prune(30)?, 1);
            }
            let temp = tempdir().unwrap();
            let sessions = temp.path().join("sessions");
            fs::create_dir(&sessions).unwrap();
            let file = rollout_path(&sessions, PARENT_ID);
            let write_usage = |input| {
                write_jsonl(
                    &file,
                    &[
                        session_meta_at(PARENT_ID, None, None, timestamp),
                        turn_context_at(timestamp),
                        token_count_at(input, 300, 50, timestamp),
                    ],
                )
            };
            write_usage(2000);
            assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
            let cursor = get_codex_sync_state(&db, &file)?;
            let before = db.get_usage_summary(None, None, Some("codex"), None, None)?;
            write_usage(1000);
            for _ in 0..2 {
                let error = rebuild_codex_usage_from_dir(&db, temp.path()).unwrap_err();
                assert!(error.to_string().contains("session_id 来源不明"));
                assert_eq!(get_codex_sync_state(&db, &file)?, cursor);
                let after = db.get_usage_summary(None, None, Some("codex"), None, None)?;
                assert_eq!(after.total_requests, before.total_requests);
                assert_eq!(after.real_total_tokens, before.real_total_tokens);
            }
            let conn = lock_conn!(db.conn);
            assert_eq!(conn.query_row(
                "SELECT input_tokens FROM proxy_request_logs WHERE data_source = 'codex_session'",
                [], |row| row.get::<_, i64>(0),
            )?, 2000);
            let table = if archived {
                "usage_rollup_dedup"
            } else {
                "proxy_request_logs"
            };
            let provenance: (String, i64) = conn.query_row(
                &format!("SELECT session_id, session_id_trusted FROM {table} WHERE request_id = 'legacy-proxy'"),
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(provenance, ("codex_generated-uuid".to_string(), 0));
        }
        Ok(())
    }

    #[test]
    fn rebuild_after_proxy_pruning_is_idempotent_and_keeps_direct_sessions() -> Result<(), AppError>
    {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let timestamp = "2020-01-01T12:00:00Z";
        let ts = DateTime::parse_from_rfc3339(timestamp).unwrap().timestamp();
        for thread in [PARENT_ID, CHILD_A_ID] {
            let mut usage = token_count(1000, 300, 50);
            usage["timestamp"] = timestamp.into();
            write_jsonl(
                &rollout_path(&sessions, thread),
                &[
                    session_meta_at(thread, None, None, timestamp),
                    turn_context_at(timestamp),
                    usage,
                ],
            );
        }
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                 input_tokens, output_tokens, cache_read_tokens, latency_ms, status_code, created_at, session_id, session_id_trusted)
                 VALUES ('archived-proxy', 'provider', 'codex', 'gpt-5.6-sol', 1000, 50, 300, 1, 200, ?1, ?2, 1)",
                rusqlite::params![ts, format!("codex_{PARENT_ID}")],
            )?;
        }
        assert_eq!(db.rollup_and_prune(30)?, 1);
        // An all-proxy replay is a successful no-op, even with no imported rows.
        let direct_file = rollout_path(&sessions, CHILD_A_ID);
        let direct_content = fs::read(&direct_file).unwrap();
        fs::remove_file(&direct_file).unwrap();
        let all_proxy = rebuild_codex_usage_from_dir(&db, temp.path())?.sync;
        assert_eq!((all_proxy.imported, all_proxy.skipped), (0, 1));
        fs::write(&direct_file, direct_content).unwrap();
        for _ in 0..3 {
            let result = rebuild_codex_usage_from_dir(&db, temp.path())?.sync;
            assert_eq!(
                result.imported, 1,
                "only the independent direct session is new"
            );
            assert_eq!(result.skipped, 1);
            let summary = db.get_usage_summary(None, None, Some("codex"), None, None)?;
            assert_eq!(summary.total_requests, 2);
            assert_eq!(summary.real_total_tokens, 2100);
            assert_eq!(summary.total_cache_read_tokens, 600);
            assert_eq!(db.rollup_and_prune(30)?, 1);
            assert_eq!(
                db.get_usage_summary(None, None, Some("codex"), None, None)?
                    .total_requests,
                2
            );
        }
        // Old releases have aggregates but no identity receipts. Never guess
        // which direct session belongs to them or destroy that history.
        lock_conn!(db.conn).execute(
            "DELETE FROM usage_rollup_dedup WHERE data_source = 'proxy'",
            [],
        )?;
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        assert_eq!(
            db.get_usage_summary(None, None, Some("codex"), None, None)?
                .total_requests,
            2
        );
        Ok(())
    }

    #[test]
    fn test_delta_first_event() {
        let prev = None;
        let current = CumulativeTokens {
            input: 17934,
            cached_input: 9600,
            cache_write_input: 0,
            output: 454,
        };
        let delta = compute_delta(&prev, &current);
        assert_eq!(delta.input, 17934);
        assert_eq!(delta.cached_input, 9600);
        assert_eq!(delta.output, 454);
        assert!(!delta.is_zero());
    }

    #[test]
    fn test_delta_subsequent_event() {
        let prev = Some(CumulativeTokens {
            input: 17934,
            cached_input: 9600,
            cache_write_input: 0,
            output: 454,
        });
        let current = CumulativeTokens {
            input: 36722,
            cached_input: 27904,
            cache_write_input: 0,
            output: 804,
        };
        let delta = compute_delta(&prev, &current);
        assert_eq!(delta.input, 36722 - 17934);
        assert_eq!(delta.cached_input, 27904 - 9600);
        assert_eq!(delta.output, 804 - 454);
    }

    #[test]
    fn test_delta_zero_at_task_boundary() {
        let prev = Some(CumulativeTokens {
            input: 58346,
            cached_input: 46976,
            cache_write_input: 0,
            output: 1045,
        });
        // task 边界：相同的累计值
        let current = CumulativeTokens {
            input: 58346,
            cached_input: 46976,
            cache_write_input: 0,
            output: 1045,
        };
        let delta = compute_delta(&prev, &current);
        assert!(delta.is_zero());
    }

    #[test]
    fn test_delta_saturating_sub() {
        // 异常情况：当前值小于前值（不应发生，但需防护）
        let prev = Some(CumulativeTokens {
            input: 100,
            cached_input: 50,
            cache_write_input: 0,
            output: 30,
        });
        let current = CumulativeTokens {
            input: 80,
            cached_input: 40,
            cache_write_input: 0,
            output: 20,
        };
        let delta = compute_delta(&prev, &current);
        assert_eq!(delta.input, 0);
        assert_eq!(delta.cached_input, 0);
        assert_eq!(delta.output, 0);
        assert!(delta.is_zero());
    }

    #[test]
    fn test_parse_cumulative_tokens_valid() {
        let json: serde_json::Value = serde_json::json!({
            "input_tokens": 17934,
            "cached_input_tokens": 9600,
            "output_tokens": 454,
            "reasoning_output_tokens": 233,
            "total_tokens": 18388
        });
        let tokens = parse_cumulative_tokens(&json).unwrap();
        assert_eq!(tokens.input, 17934);
        assert_eq!(tokens.cached_input, 9600);
        assert_eq!(tokens.output, 454);
    }

    #[test]
    fn test_parse_cumulative_tokens_null() {
        let json = serde_json::Value::Null;
        assert!(parse_cumulative_tokens(&json).is_none());
    }

    #[test]
    fn test_parse_cumulative_tokens_alt_field_names() {
        // 某些版本可能使用 cache_read_input_tokens 而非 cached_input_tokens
        let json: serde_json::Value = serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 500,
            "output_tokens": 200
        });
        let tokens = parse_cumulative_tokens(&json).unwrap();
        assert_eq!(tokens.cached_input, 500);
    }

    #[test]
    fn test_collect_codex_session_files_nonexistent() {
        let files = collect_codex_session_files(Path::new("/nonexistent/path")).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_thread_spawn_parent_strips_replay_and_keeps_live_usage() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:01Z"),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, None, Some(PARENT_ID), "2026-07-10T03:00:05Z"),
                turn_context(),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:06Z"),
                token_count_at(1_300, 1_050, 150, "2026-07-10T03:00:07Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 1, false)
        );

        let conn = lock_conn!(db.conn);
        let usage: (i64, i64, i64) = conn.query_row(
            "SELECT input_tokens, cache_read_tokens, output_tokens
             FROM proxy_request_logs WHERE request_id = ?1",
            [format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_A_ID}:2")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(usage, (300, 150, 50));
        Ok(())
    }

    #[test]
    fn test_filtered_parent_events_use_subsequence_prefix_alignment() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(100, 50, 10, "2026-07-10T03:00:01Z"),
                token_count_at(200, 100, 20, "2026-07-10T03:00:02Z"),
                token_count_at(300, 150, 30, "2026-07-10T03:00:03Z"),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_at(100, 50, 10, "2026-07-10T03:00:06Z"),
                token_count_at(300, 150, 30, "2026-07-10T03:00:07Z"),
                token_count_at(450, 220, 45, "2026-07-10T03:00:08Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!((result.imported, result.skipped), (1, 2));
        Ok(())
    }

    #[test]
    fn test_empty_fork_imports_no_parent_usage() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(100, 50, 10, "2026-07-10T03:00:01Z"),
                token_count_at(200, 100, 20, "2026-07-10T03:00:02Z"),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_at(100, 50, 10, "2026-07-10T03:00:06Z"),
                token_count_at(200, 100, 20, "2026-07-10T03:00:07Z"),
                serde_json::json!({
                    "timestamp": "2026-07-10T03:00:08Z",
                    "type": "event_msg",
                    "payload": { "type": "thread_settings_applied" }
                }),
            ],
        );

        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (0, 2, false)
        );
        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn test_thread_settings_model_switch_imports_correct_usage_and_cost() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            // Explicit prices keep the expected costs independent of the seed table.
            let conn = lock_conn!(db.conn);
            for (model, input, output, cache_read, cache_write) in [
                ("gpt-6-astra", "10", "50", "1", "12.5"),
                ("gpt-6.1-sol", "2", "10", "0.20", "2.50"),
            ] {
                conn.execute(
                    "INSERT OR REPLACE INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million, cache_read_cost_per_million, cache_creation_cost_per_million) VALUES (?1, ?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![model, input, output, cache_read, cache_write],
                )?;
            }
        }
        let dir = tempdir().unwrap();
        let file = rollout_path(dir.path(), PARENT_ID);
        let first_usage = token_count_at(100, 50, 10, "2026-07-10T03:00:02Z");
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context_for_model_at("gpt-6-astra", "2026-07-10T03:00:01Z"),
                first_usage.clone(),
            ],
        );
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);

        {
            let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
            for event in [
                thread_settings_at(
                    serde_json::json!("OpenAI/GPT-6.1-SOL-2026-10-01"),
                    "2026-07-10T03:00:03Z",
                ),
                // A model change must not turn a repeated snapshot into usage.
                first_usage,
                token_count_at(150, 75, 15, "2026-07-10T03:00:04Z"),
            ] {
                writeln!(writer, "{event}").unwrap();
            }
        }
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 0);

        let conn = lock_conn!(db.conn);
        let mut statement = conn.prepare(
            "SELECT model, request_model, input_tokens, cache_read_tokens, output_tokens,
                    total_cost_usd, request_id
             FROM proxy_request_logs WHERE data_source = 'codex_session' ORDER BY created_at",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, u32>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2);
        for (row, (model, input, cached, output, cost, index)) in rows.iter().zip([
            ("gpt-6-astra", 100, 50, 10, "0.00105", 1),
            ("gpt-6.1-sol", 50, 25, 5, "0.000105", 2),
        ]) {
            assert_eq!(
                (&*row.0, &*row.1, row.2, row.3, row.4),
                (model, model, input, cached, output)
            );
            assert_eq!(
                row.5.parse::<Decimal>().unwrap(),
                cost.parse::<Decimal>().unwrap()
            );
            assert_eq!(
                row.6,
                format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{PARENT_ID}:{index}")
            );
        }
        Ok(())
    }

    #[test]
    fn test_thread_settings_model_without_turn_context() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let file = rollout_path(dir.path(), PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                thread_settings_at(serde_json::json!("gpt-6.1-sol"), "2026-07-10T03:00:01Z"),
                token_count(100, 50, 10),
            ],
        );
        let parsed = parse_codex_file(&file, Some(PARENT_ID.to_string()), false)?;
        assert_eq!(parsed.token_events.len(), 1);
        assert_eq!(parsed.token_events[0].model, "gpt-6.1-sol");
        Ok(())
    }

    #[test]
    fn test_thread_settings_model_ignores_invalid_metadata_and_allows_overrides(
    ) -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let file = rollout_path(dir.path(), PARENT_ID);
        let mut events = vec![
            session_meta(PARENT_ID),
            thread_settings_at(serde_json::json!("gpt-6.1-sol"), "2026-07-10T03:00:01Z"),
        ];
        for model in [
            serde_json::Value::Null,
            serde_json::json!(42),
            serde_json::json!(""),
            serde_json::json!(" \t "),
        ] {
            events.push(thread_settings_at(model, "2026-07-10T03:00:02Z"));
        }
        events.push(serde_json::json!({
            "type": "event_msg",
            "payload": { "type": "thread_settings_applied", "thread_settings": { "service_tier": "priority" } }
        }));
        // The fast text filter is not sufficient evidence of an applied setting.
        let mut unrelated =
            thread_settings_at(serde_json::json!("wrong-model"), "2026-07-10T03:00:02Z");
        unrelated["type"] = serde_json::json!("response_item");
        events.push(unrelated);
        events.push(token_count(100, 50, 10));
        events.push(turn_context_for_model_at(
            "gpt-6-astra",
            "2026-07-10T03:00:03Z",
        ));
        events.push(token_count_at(150, 75, 15, "2026-07-10T03:00:04Z"));
        let mut explicit_model = token_count_at(200, 100, 20, "2026-07-10T03:00:05Z");
        explicit_model["payload"]["info"]["model"] = serde_json::json!("custom-model");
        events.push(explicit_model);
        write_jsonl(&file, &events);

        let parsed = parse_codex_file(&file, Some(PARENT_ID.to_string()), false)?;
        assert_eq!(
            parsed
                .token_events
                .iter()
                .map(|event| event.model.as_str())
                .collect::<Vec<_>>(),
            vec!["gpt-6.1-sol", "gpt-6-astra", "custom-model"]
        );
        Ok(())
    }

    #[test]
    fn test_resumed_rollout_with_new_file_uuid_is_imported_not_deferred() -> Result<(), AppError> {
        // Revert/resume: the file name carries a new UUID, session_meta keeps
        // the original thread id. This used to be a permanent deferral and the
        // resumed thread's usage silently stopped being recorded.
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let original = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &original,
            &[
                session_meta(PARENT_ID),
                token_count_with_last_at([100, 50, 10], [100, 50, 10], "2026-07-10T03:00:01Z"),
            ],
        );
        let resumed = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &resumed,
            &[
                // Meta id is the ORIGINAL thread, file id is new, no explicit parent.
                session_meta_at(PARENT_ID, None, None, "2026-07-10T03:05:00Z"),
                // The thread's cumulative total continues from the original
                // rollout; only `last` is this file's own request.
                token_count_with_last_at([300, 120, 30], [200, 70, 20], "2026-07-10T03:05:01Z"),
            ],
        );

        let first = sync_test_file(&db, &original, &[&original, &resumed])?;
        assert_eq!((first.imported, first.deferred), (1, false));
        let second = sync_test_file(&db, &resumed, &[&original, &resumed])?;
        assert_eq!(
            (second.imported, second.deferred),
            (1, false),
            "the resumed rollout's tokens must be recorded"
        );
        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 2, "one row per rollout, no double counting");
        let resumed_usage: (i64, i64, i64) = conn.query_row(
            "SELECT input_tokens, cache_read_tokens, output_tokens
             FROM proxy_request_logs WHERE request_id = ?1",
            [format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_A_ID}:1")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(
            resumed_usage,
            (200, 70, 20),
            "the original rollout's 100 input tokens are not billed again"
        );
        let resumed_session: String = conn.query_row(
            "SELECT session_id FROM proxy_request_logs WHERE request_id = ?1",
            [format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_A_ID}:1")],
            |row| row.get(0),
        )?;
        assert_eq!(
            resumed_session, PARENT_ID,
            "proxy matching uses metadata, not the file UUID"
        );
        Ok(())
    }

    #[test]
    fn test_conflicting_explicit_parents_are_deferred() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &child,
            &[
                session_meta_at(
                    CHILD_A_ID,
                    Some(PARENT_ID),
                    Some(CHILD_B_ID),
                    "2026-07-10T03:00:05Z",
                ),
                token_count_at(100, 50, 10, "2026-07-10T03:00:06Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&child])?;
        assert!(result.deferred);
        assert_eq!(get_sync_state(&db, &child.to_string_lossy())?, (0, 0));
        Ok(())
    }

    #[test]
    fn test_parent_future_signature_cannot_extend_replay_prefix() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(100, 50, 10, "2026-07-10T03:00:01Z"),
                token_count_at(200, 100, 20, "2026-07-10T03:00:06Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_at(200, 100, 20, "2026-07-10T03:00:07Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 0, false)
        );
        Ok(())
    }

    // Adapted from farion1231/cc-switch c05906bb
    #[test]
    fn continuation_page_names_its_thread_by_the_leading_uuid() {
        let dir = Path::new("sessions");
        for suffix in ["jsonl", "jsonl.zst"] {
            let page = dir.join(format!(
                "rollout-2026-07-10T03-00-20-{PARENT_ID}_{PARENT_PAGE_ID}.{suffix}"
            ));
            assert_eq!(
                leading_thread_id_from_filename(&page).as_deref(),
                Some(PARENT_ID)
            );
            assert_eq!(
                thread_id_from_filename(&page).as_deref(),
                Some(PARENT_PAGE_ID)
            );
        }
        assert_eq!(
            leading_thread_id_from_filename(&rollout_path(dir, PARENT_ID)),
            None
        );

        let page = dir.join(format!(
            "rollout-2026-07-10T03-00-20-{PARENT_ID}_{PARENT_PAGE_ID}.jsonl"
        ));
        let index = build_rollout_index(&[rollout_path(dir, PARENT_ID), page.clone()]);
        assert_eq!(
            index.get(PARENT_ID),
            Some(&vec![rollout_path(dir, PARENT_ID), page.clone()])
        );
        assert_eq!(index.get(PARENT_PAGE_ID), Some(&vec![page]));
    }

    /// After a paginated thread turns the page, the first page stops growing.
    /// A child forked later must be resolved against both pages instead of
    /// being deferred forever as "parent has not reached the fork time".
    #[test]
    fn test_paginated_parent_pages_are_merged_before_fork_cutoff() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent_root = rollout_path(temp.path(), PARENT_ID);
        let parent_page = temp.path().join(format!(
            "rollout-2026-07-10T03-00-20-{PARENT_ID}_{PARENT_PAGE_ID}.jsonl"
        ));
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent_root,
            &[
                session_meta(PARENT_ID),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:01Z"),
            ],
        );
        write_jsonl(
            &parent_page,
            &[
                session_meta_at(PARENT_ID, None, None, "2026-07-10T03:00:20Z"),
                token_count_at(2_000, 1_800, 200, "2026-07-10T03:00:21Z"),
                turn_context_at("2026-07-10T03:00:40Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(
                    CHILD_A_ID,
                    Some(PARENT_ID),
                    Some(PARENT_ID),
                    "2026-07-10T03:00:30Z",
                ),
                turn_context(),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:31Z"),
                token_count_at(2_000, 1_800, 200, "2026-07-10T03:00:32Z"),
                token_count_at(2_300, 1_950, 250, "2026-07-10T03:00:33Z"),
            ],
        );

        // Without the continuation page the frozen first page never reaches
        // the fork time.
        let first_page_only = sync_test_file(&db, &child, &[&parent_root, &child])?;
        assert!(first_page_only.deferred);

        let result = sync_test_file(&db, &child, &[&parent_root, &parent_page, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 2, false)
        );
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(CHILD_A_ID, 3), 300, 150, 50)]
        );
        Ok(())
    }

    #[test]
    fn test_missing_parent_is_deferred_and_recovered_without_child_change() -> Result<(), AppError>
    {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        // A fork may start with a copy of its parent's counts, so it waits
        // for the parent; a spawn-only link does not
        // (`spawned_subagent_without_its_parent_rollout_is_imported`).
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_at(900, 400, 90, "2026-07-10T03:00:06Z"),
            ],
        );

        let deferred = sync_test_file(&db, &child, &[&child])?;
        assert!(deferred.deferred);
        assert_eq!(get_sync_state(&db, &child.to_string_lossy())?, (0, 0));

        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(100, 50, 10, "2026-07-10T03:00:01Z"),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        let recovered = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!((recovered.imported, recovered.deferred), (1, false));
        Ok(())
    }

    #[test]
    fn test_billable_file_without_meta_is_deferred_without_cursor() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(&child, &[turn_context(), token_count(100, 50, 10)]);

        let result = sync_test_file(&db, &child, &[&child])?;
        assert!(result.deferred);
        assert_eq!(get_sync_state(&db, &child.to_string_lossy())?, (0, 0));

        std::thread::sleep(std::time::Duration::from_millis(2));
        write_jsonl(
            &child,
            &[
                turn_context(),
                token_count(100, 50, 10),
                session_meta_at(CHILD_A_ID, None, None, "2026-07-10T03:00:03Z"),
            ],
        );
        let recovered = sync_test_file(&db, &child, &[&child])?;
        assert_eq!((recovered.imported, recovered.deferred), (1, false));
        Ok(())
    }

    #[test]
    fn test_non_billable_file_without_meta_advances_cursor() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &child,
            &[
                turn_context(),
                token_count_at(0, 0, 0, "2026-07-10T03:00:02Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&child])?;
        assert!(!result.deferred);
        assert_eq!(get_sync_state(&db, &child.to_string_lossy())?.1, 2);
        Ok(())
    }

    #[test]
    fn test_subagents_use_filename_thread_ids() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let child_a = rollout_path(temp.path(), CHILD_A_ID);
        let child_b = rollout_path(temp.path(), CHILD_B_ID);
        write_jsonl(
            &child_a,
            &[
                session_meta(CHILD_A_ID),
                turn_context(),
                token_count(100, 50, 10),
            ],
        );
        write_jsonl(
            &child_b,
            &[
                session_meta(CHILD_B_ID),
                turn_context(),
                token_count(200, 100, 20),
            ],
        );

        assert_eq!(
            sync_test_file(&db, &child_a, &[&child_a, &child_b])?.imported,
            1
        );
        assert_eq!(
            sync_test_file(&db, &child_b, &[&child_a, &child_b])?.imported,
            1
        );

        let conn = lock_conn!(db.conn);
        let request_ids = conn
            .prepare(
                "SELECT request_id FROM proxy_request_logs
                 WHERE data_source = 'codex_session' ORDER BY request_id",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            request_ids,
            vec![
                format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_A_ID}:1"),
                format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_B_ID}:1")
            ]
        );
        Ok(())
    }

    #[test]
    fn test_archived_log_inherits_cursor_and_only_imports_appended_usage() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let archived = temp.path().join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let source = rollout_path(&sessions, PARENT_ID);
        let archived_file = rollout_path(&archived, PARENT_ID);
        write_jsonl(
            &archived_file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count(100, 50, 10),
                token_count(200, 100, 20),
            ],
        );

        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens,
                    total_cost_usd, latency_ms, status_code, session_id,
                    created_at, data_source
                ) VALUES ('codex_session:parent:2', '_codex_session', 'codex',
                          'gpt-5.6-sol', 'gpt-5.6-sol', 999, 99, 0, '0', 0,
                          200, 'parent', 1, 'codex_session')",
                [],
            )?;
        }
        let source_path = source.to_string_lossy().to_string();
        update_sync_state(&db, &source_path, 1, 3)?;

        assert_eq!(
            sync_test_file(&db, &archived_file, &[&archived_file])?.imported,
            1
        );
        assert_eq!(
            sync_test_file(&db, &archived_file, &[&archived_file])?.imported,
            0
        );

        let conn = lock_conn!(db.conn);
        let old_row_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs
             WHERE request_id = 'codex_session:parent:2'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(old_row_count, 1);
        let usage: (i64, i64, i64) = conn.query_row(
            "SELECT input_tokens, cache_read_tokens, output_tokens
             FROM proxy_request_logs
             WHERE request_id = ?1",
            [format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{PARENT_ID}:2")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(usage, (100, 50, 10));
        drop(conn);
        assert_eq!(get_sync_state(&db, &archived_file.to_string_lossy())?.1, 4);

        Ok(())
    }

    #[test]
    fn test_insert_codex_session_skips_matching_proxy_log() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    total_cost_usd, latency_ms, status_code, created_at, data_source
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    "codex-proxy",
                    "openai",
                    "codex",
                    "gpt-5.4",
                    "gpt-5.4",
                    10,
                    2,
                    1,
                    7,
                    "0.01",
                    100,
                    200,
                    1000,
                    "proxy"
                ],
            )?;
        }

        let delta = DeltaTokens {
            input: 10,
            cached_input: 1,
            cache_write_input: 0,
            output: 2,
        };
        let mut suspected_duplicates = 0;
        let inserted = {
            let conn = lock_conn!(db.conn);
            insert_codex_session_entry(
                &conn,
                "codex-session-dup",
                &delta,
                "gpt-5.4",
                Some("session-1"),
                Some("1970-01-01T00:16:45Z"),
                &mut suspected_duplicates,
            )?
        };
        assert!(!inserted);

        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 1);

        Ok(())
    }

    #[test]
    fn test_codex_session_duplicate_is_observed_but_still_inserted() -> Result<(), AppError> {
        let db = Database::memory()?;
        let delta = DeltaTokens {
            input: 10,
            cached_input: 1,
            cache_write_input: 0,
            output: 2,
        };
        let mut suspected_duplicates = 0;
        {
            let conn = lock_conn!(db.conn);
            assert!(insert_codex_session_entry(
                &conn,
                "codex-session-a",
                &delta,
                "gpt-5.4",
                Some("session-a"),
                Some("1970-01-01T00:16:40Z"),
                &mut suspected_duplicates,
            )?);
            assert!(insert_codex_session_entry(
                &conn,
                "codex-session-b",
                &delta,
                "gpt-5.4",
                Some("session-b"),
                Some("1970-01-01T00:16:45Z"),
                &mut suspected_duplicates,
            )?);
        }
        assert_eq!(suspected_duplicates, 1);

        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 2);
        Ok(())
    }

    #[test]
    fn reset_codex_usage_only_removes_codex_rows_and_structural_cursors() -> Result<(), AppError> {
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let wide_dir = temp.path();
        let current_codex = rollout_path(&wide_dir.join("sessions"), CHILD_A_ID);
        let legacy_codex =
            format!("C:\\old-codex\\archived_sessions\\rollout-old-{CHILD_B_ID}.jsonl");
        let gemini_cursor = wide_dir.join("gemini/sessions/session-123.json");
        let claude_cursor = wide_dir.join(format!("projects/rollout-{PARENT_ID}.jsonl"));

        {
            let conn = lock_conn!(db.conn);
            conn.execute_batch(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, input_tokens,
                    output_tokens, cache_read_tokens, latency_ms, status_code,
                    created_at, data_source
                 ) VALUES
                    ('codex-row', '_codex_session', 'codex', 'gpt', 1, 1, 0, 0, 200, 1, 'codex_session'),
                    ('gemini-row', '_gemini_session', 'gemini', 'gemini', 1, 1, 0, 0, 200, 1, 'gemini_session');
                 INSERT INTO usage_daily_rollups (date, app_type, provider_id, model)
                 VALUES
                    ('2026-07-10', 'codex', '_codex_session', 'gpt'),
                    ('2026-07-10', 'gemini', '_gemini_session', 'gemini');",
            )?;
            for path in [
                current_codex.to_string_lossy().to_string(),
                legacy_codex,
                gemini_cursor.to_string_lossy().to_string(),
                claude_cursor.to_string_lossy().to_string(),
            ] {
                conn.execute(
                    "INSERT INTO session_log_sync
                     (file_path, last_modified, last_line_offset, last_synced_at)
                     VALUES (?1, 1, 1, 1)",
                    [path],
                )?;
            }

            reset_codex_usage_on_conn(&conn, wide_dir)?;
            let codex_rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_session'",
                [],
                |row| row.get(0),
            )?;
            let gemini_rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'gemini_session'",
                [],
                |row| row.get(0),
            )?;
            let codex_rollups: i64 = conn.query_row(
                "SELECT COUNT(*) FROM usage_daily_rollups WHERE provider_id = '_codex_session'",
                [],
                |row| row.get(0),
            )?;
            let remaining_cursors: i64 =
                conn.query_row("SELECT COUNT(*) FROM session_log_sync", [], |row| {
                    row.get(0)
                })?;
            assert_eq!((codex_rows, gemini_rows, codex_rollups), (0, 1, 0));
            assert_eq!(remaining_cursors, 2);
        }
        Ok(())
    }

    // ── 模型名归一化测试 ──

    #[test]
    fn test_normalize_codex_model_lowercase() {
        assert_eq!(normalize_codex_model("GLM-4.6"), "glm-4.6");
        assert_eq!(normalize_codex_model("DeepSeek-Chat"), "deepseek-chat");
        assert_eq!(normalize_codex_model("GPT-5.4"), "gpt-5.4");
    }

    #[test]
    fn test_normalize_codex_model_strip_prefix() {
        assert_eq!(normalize_codex_model("openai/gpt-5.4"), "gpt-5.4");
        assert_eq!(
            normalize_codex_model("azure/gpt-5.2-codex"),
            "gpt-5.2-codex"
        );
        assert_eq!(normalize_codex_model("OPENAI/GPT-5.4"), "gpt-5.4");
    }

    #[test]
    fn test_normalize_codex_model_strip_iso_date() {
        assert_eq!(normalize_codex_model("gpt-5.4-2026-03-05"), "gpt-5.4");
        assert_eq!(
            normalize_codex_model("gpt-5.4-pro-2026-03-05"),
            "gpt-5.4-pro"
        );
    }

    #[test]
    fn test_normalize_codex_model_strip_compact_date() {
        assert_eq!(normalize_codex_model("gpt-5.4-20260305"), "gpt-5.4");
        assert_eq!(
            normalize_codex_model("claude-opus-4-6-20260206"),
            "claude-opus-4-6"
        );
    }

    #[test]
    fn test_normalize_codex_model_no_change() {
        assert_eq!(normalize_codex_model("gpt-5.4"), "gpt-5.4");
        assert_eq!(normalize_codex_model("gpt-5.2-codex"), "gpt-5.2-codex");
        assert_eq!(normalize_codex_model("o3"), "o3");
        assert_eq!(normalize_codex_model("deepseek-chat"), "deepseek-chat");
    }

    #[test]
    fn test_normalize_codex_model_combined() {
        // prefix + uppercase + ISO date
        assert_eq!(
            normalize_codex_model("openai/GPT-5.4-2026-03-05"),
            "gpt-5.4"
        );
        // prefix + compact date
        assert_eq!(normalize_codex_model("openai/gpt-5.4-20260305"), "gpt-5.4");
    }

    #[test]
    fn test_cached_clamped_to_input() {
        // cached > input 的异常场景应被 min() 钳制
        let prev = Some(CumulativeTokens {
            input: 100,
            cached_input: 0,
            cache_write_input: 0,
            output: 50,
        });
        let current = CumulativeTokens {
            input: 110,       // delta = 10
            cached_input: 80, // delta = 80（异常：大于 input delta）
            cache_write_input: 0,
            output: 60,
        };
        let delta = compute_delta(&prev, &current);
        // 钳制前：cached_input = 80, input = 10
        assert_eq!(delta.cached_input, 80);
        assert_eq!(delta.input, 10);
        // 实际钳制在调用侧：delta.cached_input.min(delta.input)
        let clamped = delta.cached_input.min(delta.input);
        assert_eq!(clamped, 10);
    }

    // ── 单行长度上限（超过原 32MB 整文件门槛的会话文件应仍可解析） ──

    #[test]
    fn read_capped_line_skips_oversized_lines_and_keeps_reading() {
        let data = b"short\nthis-line-is-too-long-for-the-cap\nok\n";
        let mut cursor = std::io::Cursor::new(&data[..]);

        let (line1, truncated1, _) = read_capped_line(&mut cursor, 5).unwrap().unwrap();
        assert_eq!(String::from_utf8(line1).unwrap(), "short");
        assert!(!truncated1);

        let (line2, truncated2, _) = read_capped_line(&mut cursor, 5).unwrap().unwrap();
        assert!(
            truncated2,
            "a line longer than the cap must be reported as truncated"
        );
        assert!(
            line2.is_empty(),
            "truncated line content must be discarded, not buffered"
        );

        let (line3, truncated3, _) = read_capped_line(&mut cursor, 5).unwrap().unwrap();
        assert_eq!(String::from_utf8(line3).unwrap(), "ok");
        assert!(
            !truncated3,
            "a normal line following a truncated one must still parse correctly"
        );

        assert!(read_capped_line(&mut cursor, 5).unwrap().is_none());
    }

    #[test]
    fn read_capped_line_clears_bytes_when_truncation_spans_multiple_chunks() {
        // A plain `Cursor` hands back its entire remaining slice from a
        // single `fill_buf()` call, so it can never exercise the case where
        // an oversized line is detected only after several chunks have
        // already been buffered — wrap it in a tiny-capacity `BufReader` to
        // force the same multi-chunk behavior a real file's `BufReader`
        // (8 KiB chunks against a 16 MiB cap) hits in practice.
        let data = b"ok\nthis-line-is-too-long-for-the-cap\nfine\n";
        let mut reader = BufReader::with_capacity(4, std::io::Cursor::new(&data[..]));

        let (line1, truncated1, _) = read_capped_line(&mut reader, 5).unwrap().unwrap();
        assert_eq!(String::from_utf8(line1).unwrap(), "ok");
        assert!(!truncated1);

        let (line2, truncated2, _) = read_capped_line(&mut reader, 5).unwrap().unwrap();
        assert!(
            truncated2,
            "a line longer than the cap must be reported as truncated even when detected several chunks in"
        );
        assert!(
            line2.is_empty(),
            "bytes buffered from chunks before truncation was detected must not leak into the truncated result"
        );

        let (line3, truncated3, _) = read_capped_line(&mut reader, 5).unwrap().unwrap();
        assert_eq!(String::from_utf8(line3).unwrap(), "fine");
        assert!(!truncated3);

        assert!(read_capped_line(&mut reader, 5).unwrap().is_none());
    }

    #[test]
    fn read_capped_line_handles_missing_trailing_newline_at_eof() {
        let data = b"first\nsecond-no-newline";
        let mut cursor = std::io::Cursor::new(&data[..]);

        let (line1, truncated1, _) = read_capped_line(&mut cursor, 64).unwrap().unwrap();
        assert_eq!(String::from_utf8(line1).unwrap(), "first");
        assert!(!truncated1);

        let (line2, truncated2, _) = read_capped_line(&mut cursor, 64).unwrap().unwrap();
        assert_eq!(String::from_utf8(line2).unwrap(), "second-no-newline");
        assert!(!truncated2);

        assert!(read_capped_line(&mut cursor, 64).unwrap().is_none());
    }

    #[test]
    fn parse_ignores_whole_file_size_and_skips_only_the_oversized_line() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let child = rollout_path(temp.path(), CHILD_A_ID);

        // A single line larger than the *old* MAX_SESSION_FILE_BYTES (32
        // MiB) whole-file gate this test exists to prove is gone from
        // `parse_codex_file`. It also exceeds MAX_SESSION_LINE_BYTES on its
        // own, so it must be skipped (not fatal) while the rest of the
        // file — including the billable token_count event below it — is
        // still imported normally.
        let padding = serde_json::json!({
            "type": "response_item",
            "payload": {
                "padding": "a".repeat(crate::security_limits::MAX_SESSION_FILE_BYTES as usize + 1024)
            }
        });
        write_jsonl(
            &child,
            &[
                session_meta(CHILD_A_ID),
                padding,
                turn_context(),
                token_count(100, 50, 10),
            ],
        );

        let file_len = fs::metadata(&child).unwrap().len();
        assert!(
            file_len > crate::security_limits::MAX_SESSION_FILE_BYTES,
            "fixture must exceed the old whole-file limit to actually exercise this fix, got {file_len} bytes"
        );

        let result = sync_test_file(&db, &child, &[&child])?;
        assert_eq!((result.imported, result.deferred), (1, false));

        let conn = lock_conn!(db.conn);
        let usage: (i64, i64, i64) = conn.query_row(
            "SELECT input_tokens, cache_read_tokens, output_tokens
             FROM proxy_request_logs WHERE request_id = ?1",
            [format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{CHILD_A_ID}:1")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(usage, (100, 50, 10));
        Ok(())
    }

    #[test]
    fn forked_thread_bills_only_its_own_requests() -> Result<(), AppError> {
        // Codex 0.157 `thread/fork` on a paginated thread references the
        // parent's records instead of copying them, but seeds the child's
        // cumulative total with the parent's: the first child count is the
        // parent's total plus the child's own request.
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_with_last_at(
                    [1_000, 600, 100],
                    [1_000, 600, 100],
                    "2026-07-10T03:00:01Z",
                ),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_with_last_at([1_300, 750, 150], [300, 150, 50], "2026-07-10T03:00:06Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 0, false)
        );
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(CHILD_A_ID, 1), 300, 150, 50)]
        );
        Ok(())
    }

    fn append_jsonl(path: &Path, value: serde_json::Value) {
        use std::io::Write;
        let mut writer = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(writer, "{value}").unwrap();
    }

    #[test]
    fn bounded_fork_of_an_idle_parent_is_imported_and_stays_imported() -> Result<(), AppError> {
        // The parent went idle before the fork, so the replay logic that waits
        // for the parent to be written past the fork time never completes.
        for inherited in [0u64, 100] {
            clear_codex_replay_caches();
            let db = Database::memory()?;
            let temp = tempdir().unwrap();
            let parent = rollout_path(temp.path(), PARENT_ID);
            let child = rollout_path(temp.path(), CHILD_A_ID);
            let mut records = vec![
                session_meta(PARENT_ID),
                token_count_with_last_at(
                    [1_000, 900, 100],
                    [1_000, 900, 100],
                    "2026-07-10T03:00:01Z",
                ),
            ];
            for (offset, record) in records.iter_mut().enumerate() {
                record["ordinal"] = serde_json::json!(inherited + offset as u64);
            }
            records[0]["payload"]["history_base"] =
                serde_json::json!({ "end_ordinal_exclusive": inherited });
            write_jsonl(&parent, &records);

            let mut meta =
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:20Z");
            meta["payload"]["history_base"] = serde_json::json!({
                "thread_id": PARENT_ID,
                "end_byte_offset": fs::metadata(&parent).unwrap().len(),
                "end_ordinal_exclusive": inherited + 2,
            });
            let first = token_count_with_last_at(
                [1_200, 1_000, 120],
                [200, 100, 20],
                "2026-07-10T03:00:25Z",
            );
            write_jsonl(&child, &[meta.clone(), first]);

            let files = [&parent as &Path, &child as &Path];
            let result = sync_test_file(&db, &child, &files)?;
            assert!(!result.deferred, "a verified bounded fork is not deferred");
            assert_eq!(result.imported, 1);
            assert_eq!(
                imported_usage(&db)?,
                vec![(request_id(CHILD_A_ID, 1), 200, 100, 20)]
            );

            // A replay of the whole file must not rebill anything, and an
            // appended request is billed exactly once.
            clear_codex_replay_caches();
            assert_eq!(sync_test_file(&db, &child, &files)?.imported, 0);
            append_jsonl(
                &child,
                token_count_with_last_at(
                    [1_400, 1_100, 140],
                    [200, 100, 20],
                    "2026-07-10T03:00:30Z",
                ),
            );
            assert_eq!(sync_test_file(&db, &child, &files)?.imported, 1);
            assert_eq!(sync_test_file(&db, &child, &files)?.imported, 0);
            assert_eq!(imported_usage(&db)?.len(), 2);

            // A reference that does not describe the parent prefix is not trusted.
            let index = build_rollout_index(&[parent.clone(), child.clone()]);
            let parsed = parse_codex_file(&child, Some(CHILD_A_ID.into()), false)?;
            assert!(verified_bounded_fork(&parsed, &index).is_some());
            for (key, wrong) in [
                ("end_byte_offset", serde_json::json!(1)),
                ("end_ordinal_exclusive", serde_json::json!(1)),
                ("thread_id", serde_json::json!(CHILD_B_ID)),
            ] {
                let mut broken = parse_codex_file(&child, Some(CHILD_A_ID.into()), false)?;
                broken.bounded_history.as_mut().unwrap()[key] = wrong;
                assert!(verified_bounded_fork(&broken, &index).is_none(), "{key}");
            }
            // History copied into the child, a missing per-request counter and
            // a stale baseline all fall back to the replay path.
            let mut copied = parse_codex_file(&child, Some(CHILD_A_ID.into()), false)?;
            copied.token_events[0].timestamp = Some("2026-07-10T03:00:01Z".into());
            assert!(verified_bounded_fork(&copied, &index).is_none());
            let mut cumulative_only = parse_codex_file(&child, Some(CHILD_A_ID.into()), false)?;
            cumulative_only.token_events[0].signature.last = None;
            assert!(verified_bounded_fork(&cumulative_only, &index).is_none());
            let mut stale = parse_codex_file(&child, Some(CHILD_A_ID.into()), false)?;
            stale.token_events[0].signature.last.as_mut().unwrap().input = Some(999);
            assert!(verified_bounded_fork(&stale, &index).is_none());
        }
        Ok(())
    }

    fn ordinal_fork_meta() -> serde_json::Value {
        let mut meta = session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:20Z");
        meta["ordinal"] = serde_json::json!(5);
        meta["payload"]["forked_from_ordinal_exclusive"] = serde_json::json!(5);
        meta
    }

    #[test]
    #[serial_test::serial]
    fn ordinal_fork_after_finished_parent_imports_once_and_rebuilds() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let parent = rollout_path(&sessions, PARENT_ID);
        let child = rollout_path(&sessions, CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_with_last_at(
                    [1_000, 800, 100],
                    [1_000, 800, 100],
                    "2026-07-10T03:00:01Z",
                ),
            ],
        );
        write_jsonl(
            &child,
            &[
                ordinal_fork_meta(),
                token_count_with_last_at([1_200, 900, 120], [200, 100, 20], "2026-07-10T03:00:25Z"),
            ],
        );
        let files = [&parent as &Path, &child as &Path];
        let first = sync_test_file(&db, &child, &files)?;
        assert!(!first.deferred);
        assert_eq!(first.imported, 1);
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(CHILD_A_ID, 1), 200, 100, 20)]
        );
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 0);
        clear_codex_replay_caches();
        lock_conn!(db.conn).execute("DELETE FROM session_log_sync", [])?;
        assert_eq!(sync_test_file(&db, &child, &[&child])?.imported, 0);

        append_jsonl(
            &child,
            token_usage_record_at("ordinal_compact", [90, 0, 9], "2026-07-10T03:00:26Z"),
        );
        append_jsonl(
            &child,
            token_count_with_last_at([1_200, 900, 120], [0, 0, 0], "2026-07-10T03:00:26Z"),
        );
        append_jsonl(
            &child,
            token_count_with_last_at([1_400, 1_000, 140], [200, 100, 20], "2026-07-10T03:00:30Z"),
        );
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 2);
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 0);
        rebuild_codex_usage_from_dir(&db, temp.path())?;
        let rows = imported_usage(&db)?;
        assert_eq!(rows.len(), 4);
        assert!(rows.contains(&(request_id(PARENT_ID, 1), 1_000, 800, 100)));
        assert!(rows.contains(&(request_id(CHILD_A_ID, 1), 200, 100, 20)));
        assert!(rows.contains(&(request_id(CHILD_A_ID, 2), 200, 100, 20)));
        assert!(rows.contains(&(usage_request_id(CHILD_A_ID, "ordinal_compact"), 90, 0, 9)));
        rebuild_codex_usage_from_dir(&db, temp.path())?;
        assert_eq!(imported_usage(&db)?, rows);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn ordinal_fork_invalid_boundaries_counters_and_copied_events_stay_deferred(
    ) -> Result<(), AppError> {
        let temp = tempdir().unwrap();
        let parent = rollout_path(temp.path(), PARENT_ID);
        let child = rollout_path(temp.path(), CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_at(1_000, 800, 100, "2026-07-10T03:00:01Z"),
            ],
        );
        for case in [
            "missing_cutoff",
            "zero",
            "negative",
            "mismatch",
            "spawn",
            "copied",
            "undated",
            "invalid_time",
            "missing_last",
            "missing_input",
            "missing_output",
        ] {
            clear_codex_replay_caches();
            let db = Database::memory()?;
            let mut meta = ordinal_fork_meta();
            let mut event =
                token_count_with_last_at([1_200, 900, 120], [200, 100, 20], "2026-07-10T03:00:25Z");
            match case {
                "missing_cutoff" => {
                    meta["payload"]
                        .as_object_mut()
                        .unwrap()
                        .remove("forked_from_ordinal_exclusive");
                }
                "zero" => {
                    meta["ordinal"] = serde_json::json!(0);
                    meta["payload"]["forked_from_ordinal_exclusive"] = serde_json::json!(0);
                }
                "negative" => {
                    meta["ordinal"] = serde_json::json!(-1);
                    meta["payload"]["forked_from_ordinal_exclusive"] = serde_json::json!(-1);
                }
                "mismatch" => meta["ordinal"] = serde_json::json!(4),
                "spawn" => {
                    meta["payload"]["forked_from_id"] = serde_json::Value::Null;
                    meta["payload"]["source"] = serde_json::json!({"subagent": {"thread_spawn": {"parent_thread_id": PARENT_ID}}});
                }
                "copied" => event["timestamp"] = serde_json::json!("2026-07-10T03:00:01Z"),
                "undated" => {
                    event.as_object_mut().unwrap().remove("timestamp");
                }
                "invalid_time" => event["timestamp"] = serde_json::json!("invalid"),
                "missing_last" => {
                    event["payload"]["info"]
                        .as_object_mut()
                        .unwrap()
                        .remove("last_token_usage");
                }
                "missing_input" => {
                    event["payload"]["info"]["last_token_usage"]
                        .as_object_mut()
                        .unwrap()
                        .remove("input_tokens");
                }
                "missing_output" => {
                    event["payload"]["info"]["last_token_usage"]
                        .as_object_mut()
                        .unwrap()
                        .remove("output_tokens");
                }
                _ => unreachable!(),
            }
            write_jsonl(&child, &[meta, event]);
            let result = sync_test_file(&db, &child, &[&parent, &child])?;
            assert!(result.deferred, "{case}");
            assert!(imported_usage(&db)?.is_empty(), "{case}");
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn ordinal_fork_compaction_requires_exact_dated_native_usage() -> Result<(), AppError> {
        let temp = tempdir().unwrap();
        let child = rollout_path(temp.path(), CHILD_A_ID);
        for case in [
            "valid",
            "copied",
            "undated",
            "missing_input",
            "missing_output",
        ] {
            clear_codex_replay_caches();
            let db = Database::memory()?;
            let mut usage =
                token_usage_record_at("ordinal_compact", [90, 0, 9], "2026-07-10T03:00:26Z");
            match case {
                "copied" => usage["timestamp"] = serde_json::json!("2026-07-10T03:00:01Z"),
                "undated" => {
                    usage.as_object_mut().unwrap().remove("timestamp");
                }
                "missing_input" => {
                    usage["payload"]["usage"]
                        .as_object_mut()
                        .unwrap()
                        .remove("input_tokens");
                }
                "missing_output" => {
                    usage["payload"]["usage"]
                        .as_object_mut()
                        .unwrap()
                        .remove("output_tokens");
                }
                _ => {}
            }
            write_jsonl(
                &child,
                &[
                    ordinal_fork_meta(),
                    token_count_with_last_at(
                        [1_200, 900, 120],
                        [200, 100, 20],
                        "2026-07-10T03:00:25Z",
                    ),
                    usage,
                    token_count_with_last_at([1_200, 900, 120], [0, 0, 0], "2026-07-10T03:00:27Z"),
                ],
            );
            let result = sync_test_file(&db, &child, &[&child])?;
            if case == "valid" {
                assert!(!result.deferred);
                assert_eq!(result.imported, 2);
            } else {
                assert!(result.deferred, "{case}");
                assert!(imported_usage(&db)?.is_empty(), "{case}");
            }
        }
        Ok(())
    }

    fn token_usage_record_at(
        response_id: &str,
        [input, cached, output]: [u64; 3],
        timestamp: &str,
    ) -> serde_json::Value {
        // The line Codex writes for `RolloutItem::TokenUsageRecord`.
        serde_json::json!({
            "timestamp": timestamp,
            "type": "token_usage_record",
            "payload": {
                "thread_id": PARENT_ID,
                "turn_id": "turn-1",
                "session_id": PARENT_ID,
                "root_turn_id": "turn-1",
                "response_id": response_id,
                "usage": {
                    "input_tokens": input,
                    "cached_input_tokens": cached,
                    "cache_write_input_tokens": 0,
                    "output_tokens": output,
                    "reasoning_output_tokens": 0,
                    "total_tokens": input + output
                },
                "turn_token_usage": {},
                "thread_token_usage": {}
            }
        })
    }

    fn usage_request_id(thread: &str, response_id: &str) -> String {
        format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:{thread}:usage:{response_id}")
    }

    #[test]
    fn remote_compaction_usage_is_imported_from_its_usage_record() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count_with_last_at([100, 0, 10], [100, 0, 10], "2026-07-10T03:00:02Z"),
                // The compaction: its usage only in the record, then an
                // empty count from the token-usage recompute.
                token_usage_record_at("resp_compact", [26_705, 0, 491], "2026-07-10T03:00:03Z"),
                token_count_with_last_at([100, 0, 10], [0, 0, 0], "2026-07-10T03:00:03Z"),
                token_count_with_last_at([300, 0, 30], [200, 0, 20], "2026-07-10T03:00:04Z"),
            ],
        );

        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 3);
        assert_eq!(
            imported_usage(&db)?,
            vec![
                // Later counts keep the request ids they always had.
                (request_id(PARENT_ID, 1), 100, 0, 10),
                (request_id(PARENT_ID, 2), 200, 0, 20),
                (usage_request_id(PARENT_ID, "resp_compact"), 26_705, 0, 491),
            ]
        );
        Ok(())
    }

    #[test]
    fn usage_record_covered_by_its_token_count_is_not_imported_twice() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_usage_record_at("resp_turn", [26_705, 1_000, 491], "2026-07-10T03:00:02Z"),
                token_count_with_last_at(
                    [26_705, 1_000, 491],
                    [26_705, 1_000, 491],
                    "2026-07-10T03:00:03Z",
                ),
                // A record with no count after it is not billed on its own.
                token_usage_record_at("resp_open", [5, 0, 5], "2026-07-10T03:00:04Z"),
            ],
        );

        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(PARENT_ID, 1), 26_705, 1_000, 491)]
        );
        Ok(())
    }

    #[test]
    fn compaction_usage_already_behind_the_cursor_is_not_imported_again() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        let mut lines = vec![
            session_meta(PARENT_ID),
            turn_context(),
            token_usage_record_at("resp_a", [1_000, 0, 50], "2026-07-10T03:00:02Z"),
            token_count_with_last_at([0, 0, 0], [0, 0, 0], "2026-07-10T03:00:02Z"),
        ];
        write_jsonl(&file, &lines);
        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 1);

        lines.push(token_usage_record_at(
            "resp_b",
            [2_000, 0, 60],
            "2026-07-10T03:00:05Z",
        ));
        lines.push(token_count_with_last_at(
            [0, 0, 0],
            [0, 0, 0],
            "2026-07-10T03:00:05Z",
        ));
        write_jsonl(&file, &lines);
        let second = sync_test_file(&db, &file, &[&file])?;
        assert_eq!(second.imported, 1);
        assert_eq!(
            second.skipped, 0,
            "the first record stays behind the cursor"
        );
        assert_eq!(
            imported_usage(&db)?,
            vec![
                (usage_request_id(PARENT_ID, "resp_a"), 1_000, 0, 50),
                (usage_request_id(PARENT_ID, "resp_b"), 2_000, 0, 60),
            ]
        );
        Ok(())
    }

    #[test]
    fn reemitted_token_counts_are_counted_once() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        let first = token_count_with_last_at([100, 50, 10], [100, 50, 10], "2026-07-10T03:00:02Z");
        // A rate-limit refresh sends the same counts again, later.
        let mut reemitted = first.clone();
        reemitted["timestamp"] = serde_json::json!("2026-07-10T03:00:03Z");
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                first,
                reemitted,
                token_count_with_last_at([250, 120, 30], [150, 70, 20], "2026-07-10T03:00:04Z"),
            ],
        );

        assert_eq!(sync_test_file(&db, &file, &[&file])?.imported, 2);
        assert_eq!(
            imported_usage(&db)?,
            vec![
                (request_id(PARENT_ID, 1), 100, 50, 10),
                (request_id(PARENT_ID, 2), 150, 70, 20),
            ]
        );
        Ok(())
    }

    #[test]
    fn counts_without_last_keep_their_total_deltas() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let temp = tempdir().unwrap();

        // Older rollouts record only the cumulative total; a repeated total is
        // not a new request.
        let db = Database::memory()?;
        let legacy = rollout_path(temp.path(), PARENT_ID);
        write_jsonl(
            &legacy,
            &[
                session_meta(PARENT_ID),
                turn_context(),
                token_count_at(100, 50, 10, "2026-07-10T03:00:02Z"),
                token_count_at(100, 50, 10, "2026-07-10T03:00:03Z"),
                token_count_at(250, 120, 30, "2026-07-10T03:00:04Z"),
            ],
        );
        assert_eq!(sync_test_file(&db, &legacy, &[&legacy])?.imported, 2);
        assert_eq!(
            imported_usage(&db)?,
            vec![
                (request_id(PARENT_ID, 1), 100, 50, 10),
                (request_id(PARENT_ID, 2), 150, 70, 20),
            ]
        );

        // A count that carries only `last` still moves the total baseline, so
        // a later total-only count does not bill that request again.
        let db = Database::memory()?;
        let mixed = rollout_path(temp.path(), CHILD_A_ID);
        let mut last_only =
            token_count_with_last_at([100, 50, 10], [100, 50, 10], "2026-07-10T03:00:02Z");
        last_only["payload"]["info"]
            .as_object_mut()
            .unwrap()
            .remove("total_token_usage");
        write_jsonl(
            &mixed,
            &[
                session_meta(CHILD_A_ID),
                turn_context(),
                last_only,
                token_count_at(250, 120, 30, "2026-07-10T03:00:04Z"),
            ],
        );
        assert_eq!(sync_test_file(&db, &mixed, &[&mixed])?.imported, 2);
        assert_eq!(
            imported_usage(&db)?,
            vec![
                (request_id(CHILD_A_ID, 1), 100, 50, 10),
                (request_id(CHILD_A_ID, 2), 150, 70, 20),
            ]
        );
        Ok(())
    }

    #[test]
    fn spawned_subagent_without_its_parent_rollout_is_imported() -> Result<(), AppError> {
        // `thread_spawn` alone records ownership; Codex writes
        // `forked_from_id` whenever a sub-agent starts from its parent's history.
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let child = rollout_path(&sessions, CHILD_A_ID);
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, None, Some(PARENT_ID), "2026-07-10T03:00:05Z"),
                token_count_at(900, 400, 90, "2026-07-10T03:00:06Z"),
            ],
        );

        let result = sync_test_file(&db, &child, &[&child])?;
        assert_eq!((result.imported, result.deferred), (1, false));

        // The strict rebuild is no longer blocked by the missing parent.
        let rebuilt = rebuild_codex_usage_from_dir(&db, temp.path())?.sync;
        assert_eq!((rebuilt.imported, rebuilt.deferred_files), (1, 0));
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(CHILD_A_ID, 1), 900, 400, 90)]
        );
        Ok(())
    }

    #[test]
    fn strict_rebuild_skips_damaged_lines_but_stops_at_a_damaged_last_line() -> Result<(), AppError>
    {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let file = rollout_path(&sessions, PARENT_ID);
        // A record over the line limit (an inline image), a stray non-JSON
        // write and a non-UTF-8 line, each with more records after it.
        let oversized = serde_json::json!({
            "type": "response_item",
            "payload": { "padding": "a".repeat(MAX_SESSION_LINE_BYTES + 1024) }
        });
        let mut contents = Vec::new();
        for value in [session_meta(PARENT_ID), turn_context(), oversized] {
            contents.extend_from_slice(value.to_string().as_bytes());
            contents.push(b'\n');
        }
        contents.extend_from_slice(b"not JSON\n");
        contents.extend_from_slice(&[0xFF, 0xFE, b'{', b'}', b'\n']);
        contents.extend_from_slice(token_count(1_000, 300, 50).to_string().as_bytes());
        contents.push(b'\n');
        fs::write(&file, &contents).unwrap();

        let report = rebuild_codex_usage_from_dir(&db, temp.path())?;
        assert_eq!((report.sync.imported, report.sync.skipped_lines), (1, 3));
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(PARENT_ID, 1), 1_000, 300, 50)]
        );

        // The same damage on the final line is where an interrupted write
        // ends: the rebuild still refuses and keeps the current numbers.
        contents.extend_from_slice(b"not JSON\n");
        fs::write(&file, &contents).unwrap();
        assert!(rebuild_codex_usage_from_dir(&db, temp.path()).is_err());
        assert_eq!(imported_usage(&db)?.len(), 1);
        Ok(())
    }

    #[test]
    fn incremental_usage_keeps_skipped_lines_through_merge_and_wire_format() -> Result<(), AppError>
    {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let file = rollout_path(temp.path(), PARENT_ID);
        let mut contents =
            format!("{}\n{}\n", session_meta(PARENT_ID), turn_context()).into_bytes();
        contents.extend_from_slice(b"\xff\n{\"type\":\"token_usage_record\",bad}\n");
        contents.extend_from_slice(format!("{}\n", token_count(1000, 300, 50)).as_bytes());
        fs::write(&file, contents).unwrap();
        let result = sync_codex_files(&db, std::slice::from_ref(&file), false)?.sync;
        assert_eq!(result.imported, 1);
        let mut all = SessionSyncResult::default();
        all.merge(result);
        let wire = serde_json::to_value(&all).unwrap();
        assert_eq!(wire["skippedLines"], 2);
        assert_eq!(wire["errors"], serde_json::json!([]));
        let unchanged = sync_codex_files(&db, &[file], false)?.sync;
        assert_eq!(serde_json::to_value(unchanged).unwrap()["skippedLines"], 0);
        Ok(())
    }

    #[test]
    fn undated_counts_take_the_nearest_earlier_timestamp() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let file = rollout_path(&sessions, PARENT_ID);
        let mut undated = token_count(1_000, 300, 50);
        undated.as_object_mut().unwrap().remove("timestamp");
        let mut invalid = token_count(1_500, 400, 80);
        invalid["timestamp"] = serde_json::json!("yesterday");
        write_jsonl(
            &file,
            &[
                session_meta(PARENT_ID),
                turn_context_at("2026-07-10T03:00:01Z"),
                undated,
                invalid,
            ],
        );

        let report = rebuild_codex_usage_from_dir(&db, temp.path())?;
        assert_eq!((report.sync.imported, report.undated_events), (2, 2));
        let expected = DateTime::parse_from_rfc3339("2026-07-10T03:00:01Z")
            .unwrap()
            .timestamp();
        let conn = lock_conn!(db.conn);
        let mut statement = conn.prepare(
            "SELECT created_at FROM proxy_request_logs WHERE data_source = 'codex_session'",
        )?;
        let created = statement
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(created, vec![expected, expected]);
        Ok(())
    }

    #[test]
    fn compressed_rollouts_import_like_plain_ones() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let temp = tempdir().unwrap();
        let compressed = |thread: &str, values: &[serde_json::Value]| {
            let plain: String = values.iter().map(|value| format!("{value}\n")).collect();
            let path = temp
                .path()
                .join(format!("rollout-2026-07-10T03-00-00-{thread}.jsonl.zst"));
            fs::write(
                &path,
                zstd::stream::encode_all(plain.as_bytes(), 3).unwrap(),
            )
            .unwrap();
            path
        };
        let parent = compressed(
            PARENT_ID,
            &[
                session_meta(PARENT_ID),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:01Z"),
                turn_context_at("2026-07-10T03:00:10Z"),
            ],
        );
        let child = compressed(
            CHILD_A_ID,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:05Z"),
                token_count_at(1_000, 900, 100, "2026-07-10T03:00:06Z"),
                token_count_at(1_300, 1_050, 150, "2026-07-10T03:00:07Z"),
            ],
        );
        assert_eq!(thread_id_from_filename(&child).as_deref(), Some(CHILD_A_ID));
        assert_eq!(thread_id_from_filename(&parent).as_deref(), Some(PARENT_ID));

        // The copied parent count is recognised through the compressed parent.
        let result = sync_test_file(&db, &child, &[&parent, &child])?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 1, false)
        );
        assert_eq!(
            imported_usage(&db)?,
            vec![(request_id(CHILD_A_ID, 2), 300, 150, 50)]
        );
        Ok(())
    }

    #[test]
    fn token_counts_beyond_u32_saturate_instead_of_wrapping() {
        let huge = CumulativeTokens {
            input: u64::from(u32::MAX) + 5,
            cached_input: 0,
            cache_write_input: 0,
            output: u64::MAX,
        };
        let delta = compute_delta(&None, &huge);
        assert_eq!((delta.input, delta.output), (u32::MAX, u32::MAX));
        let delta = compute_delta(&Some(CumulativeTokens::default()), &huge);
        assert_eq!((delta.input, delta.output), (u32::MAX, u32::MAX));
        assert_eq!(request_delta(&huge).input, u32::MAX);
    }

    fn append_jsonl_line(path: &Path, value: serde_json::Value) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{value}").unwrap();
    }

    fn token_usage_record_json(
        response_id: &str,
        input: u64,
        cached: u64,
        output: u64,
        timestamp: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "timestamp": timestamp,
            "type": "token_usage_record",
            "payload": {
                "response_id": response_id,
                "usage": {
                    "input_tokens": input,
                    "cached_input_tokens": cached,
                    "output_tokens": output
                }
            }
        })
    }

    fn archived_legacy_fork_fixture(dir: &Path) -> (PathBuf, PathBuf) {
        let archive = dir.join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let parent = rollout_path(&archive, PARENT_ID);
        let child = rollout_path(dir, CHILD_A_ID);
        write_jsonl(
            &parent,
            &[
                session_meta(PARENT_ID),
                token_count_with_last_at([100, 50, 10], [100, 50, 10], "2026-07-10T03:00:01Z"),
                token_count_with_last_at([200, 100, 20], [100, 50, 10], "2026-07-10T03:00:02Z"),
                token_count_with_last_at([300, 150, 30], [100, 50, 10], "2026-07-10T03:00:03Z"),
            ],
        );
        write_jsonl(
            &child,
            &[
                session_meta_at(CHILD_A_ID, Some(PARENT_ID), None, "2026-07-10T03:00:20Z"),
                turn_context_at("2026-07-10T03:00:20Z"),
                token_count_with_last_at([100, 50, 10], [100, 50, 10], "2026-07-10T03:00:20.001Z"),
                token_count_with_last_at([200, 100, 20], [100, 50, 10], "2026-07-10T03:00:20.002Z"),
                token_count_with_last_at([250, 125, 25], [50, 25, 5], "2026-07-10T03:00:21Z"),
            ],
        );
        (parent, child)
    }

    fn owned_legacy_fork_fixture(dir: &Path) -> (PathBuf, PathBuf) {
        let (archived, child) = archived_legacy_fork_fixture(dir);
        let active = dir.join("sessions");
        fs::create_dir_all(&active).unwrap();
        let parent = active.join(archived.file_name().unwrap());
        fs::rename(archived, &parent).unwrap();
        for (path, is_child) in [(&parent, false), (&child, true)] {
            let values = fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            let mut records = Vec::new();
            let mut request = 0;
            for value in values {
                if value
                    .pointer("/payload/type")
                    .and_then(serde_json::Value::as_str)
                    == Some("token_count")
                {
                    request += 1;
                    let own_request = is_child && request == 3;
                    let owner = if own_request { CHILD_A_ID } else { CHILD_B_ID };
                    let response_id = if own_request {
                        "resp_child".to_string()
                    } else {
                        format!("resp_inherited_{request}")
                    };
                    let usage = value
                        .pointer("/payload/info/last_token_usage")
                        .unwrap()
                        .clone();
                    records.push(serde_json::json!({
                        "timestamp": value["timestamp"],
                        "type": "token_usage_record",
                        "payload": {
                            "response_id": response_id,
                            "thread_id": owner,
                            "session_id": owner,
                            "usage": usage
                        }
                    }));
                }
                records.push(value);
            }
            write_jsonl(path, &records);
        }
        (parent, child)
    }

    #[test]
    #[serial_test::serial]
    fn test_archived_legacy_idle_fork_recovery_and_append() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let dir = tempdir().unwrap();
        let (parent, child) = archived_legacy_fork_fixture(dir.path());
        let files = [parent.as_path(), child.as_path()];

        assert_eq!(sync_test_file(&db, &parent, &files)?.imported, 3);
        let result = sync_test_file(&db, &child, &files)?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 2, false)
        );

        append_jsonl_line(
            &child,
            token_count_with_last_at([275, 140, 28], [25, 15, 3], "2026-07-10T03:00:22Z"),
        );
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 1);

        append_jsonl_line(
            &child,
            token_usage_record_json("resp_child_compact", 40, 20, 4, "2026-07-10T03:00:23Z"),
        );
        append_jsonl_line(
            &child,
            token_count_with_last_at([315, 160, 32], [0, 0, 0], "2026-07-10T03:00:23Z"),
        );
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 1);
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 0);

        let conn = lock_conn!(db.conn);
        let usage: (i64, i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), SUM(input_tokens), SUM(cache_read_tokens), SUM(output_tokens)
             FROM proxy_request_logs WHERE session_id = ?1",
            [CHILD_A_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(usage, (3, 115, 60, 12));
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn test_owned_legacy_fork_recovers_from_active_idle_parent() -> Result<(), AppError> {
        clear_codex_replay_caches();
        let dir = tempdir().unwrap();
        let db = Database::memory()?;
        let (parent, child) = owned_legacy_fork_fixture(dir.path());
        let files = [parent.as_path(), child.as_path()];

        let result = sync_test_file(&db, &child, &files)?;
        assert_eq!(
            (result.imported, result.skipped, result.deferred),
            (1, 2, false)
        );
        let mut usage = token_usage_record_json("resp_append", 25, 15, 3, "2026-07-10T03:00:22Z");
        usage["payload"]["thread_id"] = serde_json::json!(CHILD_A_ID);
        usage["payload"]["session_id"] = serde_json::json!(CHILD_A_ID);
        append_jsonl_line(&child, usage);
        append_jsonl_line(
            &child,
            token_count_with_last_at([275, 140, 28], [25, 15, 3], "2026-07-10T03:00:22Z"),
        );
        assert_eq!(sync_test_file(&db, &child, &files)?.imported, 1);
        assert_eq!(imported_usage(&db)?.len(), 2);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn test_owned_legacy_fork_rejects_unverified_request_identity() -> Result<(), AppError> {
        for case in [
            "missing_record",
            "foreign_live_owner",
            "forged_replay_response",
            "replay_usage_mismatch",
            "conflicting_session",
        ] {
            clear_codex_replay_caches();
            let dir = tempdir().unwrap();
            let db = Database::memory()?;
            let (parent, child) = owned_legacy_fork_fixture(dir.path());
            let mut records = fs::read_to_string(&child)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            let positions = records
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (v["type"] == "token_usage_record").then_some(i))
                .collect::<Vec<_>>();
            let first = positions[0];
            let last = positions[2];
            match case {
                "missing_record" => {
                    records.remove(last);
                }
                "foreign_live_owner" => {
                    records[last]["payload"]["thread_id"] = serde_json::json!(CHILD_B_ID);
                    records[last]["payload"]["session_id"] = serde_json::json!(CHILD_B_ID);
                }
                "forged_replay_response" => {
                    records[first]["payload"]["response_id"] = serde_json::json!("resp_unknown");
                }
                "replay_usage_mismatch" => {
                    records[first]["payload"]["usage"]["input_tokens"] = serde_json::json!(999);
                }
                "conflicting_session" => {
                    records[last]["payload"]["session_id"] = serde_json::json!(CHILD_B_ID);
                }
                _ => unreachable!(),
            }
            write_jsonl(&child, &records);
            let result = sync_test_file(&db, &child, &[&parent, &child])?;
            assert!(result.deferred, "{case}");
            assert!(imported_usage(&db)?.is_empty(), "{case}");
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn test_archived_legacy_idle_fork_rejects_unverified_parent_and_ambiguous_replay(
    ) -> Result<(), AppError> {
        clear_codex_replay_caches();
        let db = Database::memory()?;
        let dir = tempdir().unwrap();
        let (parent, child) = archived_legacy_fork_fixture(dir.path());
        // Adding a live copy alongside archive must keep timestamp guard active
        let live_dir = dir.path().join("sessions");
        fs::create_dir_all(&live_dir).unwrap();
        let live_copy = rollout_path(&live_dir, PARENT_ID);
        fs::copy(&parent, &live_copy).unwrap();
        let result = sync_test_file(&db, &child, &[&parent, &live_copy, &child])?;
        assert!(result.deferred);
        assert!(imported_usage(&db)?.is_empty());

        // Parent file stamp captures metadata and matches unchanged file
        let stamp_a = ParentFileStamp::from_path(&parent).expect("parent stamp");
        let stamp_b = ParentFileStamp::from_path(&parent).expect("parent stamp again");
        assert_eq!(stamp_a, stamp_b);
        Ok(())
    }

    #[test]
    fn test_replay_caches_overwrite_by_path_and_prune_stale_and_excess_entries() {
        // Operates on a local cache instance: the process-global
        // CODEX_REPLAY_CACHES is shared with every parallel sync test, so exact
        // size assertions against it race with their `clear_codex_replay_caches`.
        let dir = tempdir().unwrap();
        let stamp_file = dir.path().join("stamp.jsonl");
        fs::write(&stamp_file, "{}\n").unwrap();
        let stamp = ParentFileStamp::from_path(&stamp_file).expect("stamp");
        let keep_a =
            PathBuf::from("rollout-2026-01-01T00-00-00-11111111-1111-7111-8111-111111111111.jsonl");
        let keep_b =
            PathBuf::from("rollout-2026-01-02T00-00-00-22222222-2222-7222-8222-222222222222.jsonl");
        let keep_c =
            PathBuf::from("rollout-2026-01-03T00-00-00-33333333-3333-7333-8333-333333333333.jsonl");
        let stale =
            PathBuf::from("rollout-2025-01-01T00-00-00-99999999-9999-7999-8999-999999999999.jsonl");

        let mut caches = CodexReplayCaches::default();
        // Overwriting same path with newer (modified, size) keeps a single entry.
        caches.replay_prefixes.insert(keep_a.clone(), (100, 10, 1));
        caches.replay_prefixes.insert(keep_a.clone(), (200, 20, 2));
        assert_eq!(caches.replay_prefixes.len(), 1);
        assert_eq!(caches.replay_prefixes.get(&keep_a), Some(&(200, 20, 2)));

        caches.replay_prefixes.insert(keep_b.clone(), (100, 10, 1));
        caches.replay_prefixes.insert(keep_c.clone(), (100, 10, 1));
        caches.replay_prefixes.insert(stale.clone(), (100, 10, 1));

        let empty_evidence = Arc::new(ForkFileEvidence {
            requests: HashMap::new(),
            token_lines: HashMap::new(),
            stamp,
        });
        for path in [&keep_a, &keep_b, &keep_c, &stale] {
            caches
                .fork_evidence
                .insert(path.clone(), empty_evidence.clone());
        }
        caches.pending.insert(
            stale.clone(),
            PendingEntry {
                modified: 1,
                size: 1,
                reason: PendingReason::Stable("stale".into()),
            },
        );

        let files = vec![keep_a.clone(), keep_b.clone(), keep_c.clone()];
        let index = build_rollout_index(&files);
        prune_replay_cache_maps(&mut caches, &files, &index, 2);

        assert!(!caches.replay_prefixes.contains_key(&stale));
        assert!(!caches.fork_evidence.contains_key(&stale));
        assert!(!caches.pending.contains_key(&stale));
        assert_eq!(caches.replay_prefixes.len(), 2);
        assert_eq!(caches.fork_evidence.len(), 2);
    }

    #[test]
    fn replay_cache_lock_recovers_from_poison() {
        let _ = std::thread::spawn(|| {
            let _guard = replay_caches().lock().unwrap();
            panic!("poison replay caches");
        })
        .join();
        assert!(!replay_caches().is_poisoned());
        assert!(replay_caches().lock().is_ok());
    }
}
