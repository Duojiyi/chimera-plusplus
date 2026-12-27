//! Claude Code 会话日志使用追踪
//!
//! 从 ~/.claude/projects/ 下的 JSONL 会话文件中提取 token 使用数据，
//! 实现无代理模式下的使用统计。
//!
//! ## 数据流
//! ```text
//! ~/.claude/projects/*/*.jsonl → 增量解析 → 去重 → 费用计算 → proxy_request_logs 表
//! ```

use super::session_usage_codex::{read_capped_line, MAX_SESSION_LINE_BYTES};
use crate::config::get_claude_config_dir;
#[cfg(test)]
use crate::database::lock_conn;
use crate::database::Database;
use crate::error::AppError;
use crate::proxy::usage::calculator::{CostCalculator, ModelPricing};
use crate::proxy::usage::parser::{claude_cache_creation_1h_tokens, TokenUsage};
use crate::services::usage_stats::{
    effective_usage_log_filter, find_model_pricing, has_matching_proxy_usage_log,
    should_skip_session_insert, DedupKey,
};
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::SystemTime;

/// 同步结果
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSyncResult {
    pub imported: u32,
    pub skipped: u32,
    pub files_scanned: u32,
    pub suspected_duplicates: u32,
    pub deferred_files: u32,
    /// Unreadable complete records. Excludes unfinished tails and ordinary duplicates.
    #[serde(default)]
    pub skipped_lines: u32,
    pub errors: Vec<String>,
}

impl SessionSyncResult {
    pub fn merge(&mut self, other: SessionSyncResult) {
        self.imported = self.imported.saturating_add(other.imported);
        self.skipped = self.skipped.saturating_add(other.skipped);
        self.files_scanned = self.files_scanned.saturating_add(other.files_scanned);
        self.suspected_duplicates = self
            .suspected_duplicates
            .saturating_add(other.suspected_duplicates);
        self.deferred_files = self.deferred_files.saturating_add(other.deferred_files);
        self.skipped_lines = self.skipped_lines.saturating_add(other.skipped_lines);
        self.errors.extend(other.errors);
    }
}

/// Serializes complete session imports (usage commit through cursor update) with
/// database replacement (local snapshot through final commit). Acquire before DB
/// or snapshot locks; session importers must not acquire runtime/per-app locks.
pub fn session_sync_mutex() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Keep the guard in the actual worker: cancelling its async caller only detaches
/// spawn_blocking, so an outer guard would unlock an import still writing cursors.
/// The operation must not reacquire session_sync_mutex.
pub(crate) async fn run_session_sync_blocking<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let guard = session_sync_mutex().lock().await;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        operation()
    })
    .await
    .map_err(|error| error.to_string())
}

fn merge_sync_step(
    aggregate: &mut SessionSyncResult,
    name: &str,
    step: Result<SessionSyncResult, AppError>,
) {
    match step {
        Ok(result) => aggregate.merge(result),
        Err(error) => aggregate.errors.push(format!("{name} 同步失败: {error}")),
    }
}

type SyncStep = (
    &'static str,
    fn(&Database, &SyncCursors) -> Result<SessionSyncResult, AppError>,
);

/// 调用方必须持有 [`session_sync_mutex`]。此函数是同步内核，供后台任务、
/// 手动同步和 Codex 重建共享，避免 tokio Mutex 重入。
pub fn sync_all_unlocked(db: &Database) -> SessionSyncResult {
    let cursors = match load_sync_cursors(db) {
        Ok(cursors) => cursors,
        Err(error) => {
            return SessionSyncResult {
                errors: vec![format!("预取同步游标失败: {error}")],
                ..Default::default()
            }
        }
    };
    let steps: &[SyncStep] = &[
        ("Claude", |db, _cursors| sync_claude_session_logs(db)),
        ("Codex", |db, _cursors| {
            crate::services::session_usage_codex::sync_codex_usage(db)
        }),
        ("Gemini", |db, _cursors| {
            crate::services::session_usage_gemini::sync_gemini_usage(db)
        }),
        ("OpenCode", |db, _cursors| {
            crate::services::session_usage_opencode::sync_opencode_usage(db)
        }),
        (
            "Grok Build",
            crate::services::session_usage_grokbuild::sync_grokbuild_usage,
        ),
        (
            "Pi",
            crate::services::session_usage_pi::sync_pi_usage_with_cursors,
        ),
        (
            "Oh My Pi",
            crate::services::session_usage_omp::sync_omp_usage,
        ),
        ("MCode", |db, _cursors| {
            crate::services::session_usage_mcode::sync_mcode_usage(db)
        }),
        (
            "Antigravity",
            crate::services::session_usage_agy::sync_agy_usage_with_cursors,
        ),
        (
            "Kimi Code",
            crate::services::session_usage_kimi::sync_kimi_usage,
        ),
        (
            "GitHub Copilot CLI",
            crate::services::session_usage_copilot::sync_copilot_usage,
        ),
        (
            "WorkBuddy",
            crate::services::session_usage_workbuddy::sync_workbuddy_usage,
        ),
        (
            "CodeBuddy Code",
            crate::services::session_usage_codebuddy::sync_codebuddy_usage,
        ),
        (
            "DeepSeek Harness",
            crate::services::session_usage_dsh::sync_dsh_usage,
        ),
    ];
    let result = std::thread::scope(|scope| {
        let workers: Vec<_> = steps
            .iter()
            .map(|&(name, sync)| {
                let cursors = &cursors;
                (
                    name,
                    std::thread::Builder::new()
                        .name(format!("usage-{name}"))
                        .spawn_scoped(scope, move || sync(db, cursors)),
                )
            })
            .collect();
        let mut aggregate = SessionSyncResult::default();
        for (name, worker) in workers {
            let step = match worker {
                Ok(worker) => worker
                    .join()
                    .unwrap_or_else(|_| Err(AppError::Message("同步线程异常退出".into()))),
                Err(error) => Err(AppError::Message(format!("无法启动同步线程: {error}"))),
            };
            merge_sync_step(&mut aggregate, name, step);
        }
        aggregate
    });
    notify_sync_result(&result);
    record_sync_completed(chrono::Utc::now().timestamp_millis());
    result
}

/// 最近一次完整扫描完成的时间（毫秒时间戳）；0 表示本次启动后还没扫过。
static LAST_SYNC_COMPLETED_AT_MS: AtomicI64 = AtomicI64::new(0);

/// 记下一次扫描完成的时间；只会往后走（并发调用时不会被较早的时间覆盖）。
pub(crate) fn record_sync_completed(at_ms: i64) {
    LAST_SYNC_COMPLETED_AT_MS.fetch_max(at_ms, Ordering::Relaxed);
}

/// 最近一次完整扫描完成的时间（毫秒时间戳）；本次启动后还没扫过时为 `None`。
#[allow(dead_code)]
pub fn last_sync_completed_at() -> Option<i64> {
    let value = LAST_SYNC_COMPLETED_AT_MS.load(Ordering::Relaxed);
    (value > 0).then_some(value)
}

/// `session_log_sync` 表一行的内存快照。
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub(crate) struct SyncCursor {
    pub last_modified: i64,
    pub last_line_offset: i64,
    pub last_byte_offset: Option<i64>,
    pub last_tail_fingerprint: Option<i64>,
    pub parser_state: Option<String>,
    pub last_synced_at: i64,
}

pub(crate) type SyncCursors = HashMap<String, SyncCursor>;

/// 一次性预取 `session_log_sync` 全表游标。
pub(crate) fn load_sync_cursors(db: &Database) -> Result<SyncCursors, AppError> {
    let conn = db.conn_guard()?;
    let mut stmt = conn
        .prepare(
            "SELECT file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset,
                    last_tail_fingerprint, parser_state
             FROM session_log_sync",
        )
        .map_err(|e| AppError::Database(format!("预取同步游标失败: {e}")))?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            SyncCursor {
                last_modified: row.get(1)?,
                last_line_offset: row.get(2)?,
                last_synced_at: row.get(3)?,
                last_byte_offset: row.get(4)?,
                last_tail_fingerprint: row.get(5)?,
                parser_state: row.get(6)?,
            },
        ))
    });
    rows.and_then(|rows| rows.collect::<Result<HashMap<_, _>, _>>())
        .map_err(|e| AppError::Database(format!("预取同步游标失败: {e}")))
}

/// 估算出的请求耗时短于这个毫秒数就不要。
const MIN_PLAUSIBLE_LATENCY_MS: i64 = 100;
/// 估算出的请求耗时长于这个毫秒数也不要。
const MAX_PLAUSIBLE_LATENCY_MS: i64 = 60 * 60 * 1000;

/// 会话日志没有请求计时，耗时只能拿两个时间戳相减估出来（含首字等待）。
pub(crate) fn estimated_latency_ms(start_ms: i64, end_ms: i64) -> Option<i64> {
    let latency = end_ms.checked_sub(start_ms)?;
    (MIN_PLAUSIBLE_LATENCY_MS..=MAX_PLAUSIBLE_LATENCY_MS)
        .contains(&latency)
        .then_some(latency)
}

pub(crate) fn parse_timestamp_millis(timestamp: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// 首字时间：起点到开始输出。必须落在 (0, 耗时] 之间。
pub(crate) fn estimated_first_token_ms(
    start_ms: i64,
    first_output_ms: i64,
    latency_ms: i64,
) -> Option<i64> {
    let first_token = first_output_ms.checked_sub(start_ms)?;
    (first_token > 0 && first_token <= latency_ms).then_some(first_token)
}

/// 按日志时间戳估出来的计时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EstimatedTiming {
    pub(crate) latency_ms: i64,
    pub(crate) first_token_ms: Option<i64>,
}

/// 五个金额列（输入、输出、缓存读、缓存写、合计）。查不到价格的全记 "0"。
pub(crate) fn cost_columns(
    app_type: &str,
    usage: &TokenUsage,
    pricing: Option<&ModelPricing>,
    multiplier: Decimal,
) -> [String; 5] {
    let Some(pricing) = pricing else {
        return std::array::from_fn(|_| "0".to_string());
    };
    let cost = CostCalculator::calculate_for_app(app_type, usage, pricing, multiplier);
    [
        cost.input_cost,
        cost.output_cost,
        cost.cache_read_cost,
        cost.cache_creation_cost,
        cost.total_cost,
    ]
    .map(|value| value.to_string())
}

/// 一行日志在对话链上的位置，只留估算请求耗时用得到的三样。
// Adapted from farion1231/cc-switch 9967927c + cd3ed037 (MIT)
struct ChainNode {
    parent: Option<uuid::Uuid>,
    timestamp_ms: Option<i64>,
    /// `attachment` 行的时间戳不可靠（有的是回复开始后才补记的），找请求起点时跳过。
    is_attachment: bool,
}

type ChainNodes = HashMap<uuid::Uuid, ChainNode>;

/// 新版 Claude Code 每发一次 API 请求就写一行 `api-request`（不在对话链上），
/// 回复的块用 `requestRef` 指向它。这里按 id 记下发出的时刻。
type ApiRequests = HashMap<String, i64>;

fn record_api_request(api_requests: &mut ApiRequests, value: &serde_json::Value) {
    if value.get("type").and_then(|t| t.as_str()) != Some("api-request") {
        return;
    }
    let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
        return;
    };
    if let Some(sent_ms) = value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_timestamp_millis)
    {
        api_requests.insert(id.to_string(), sent_ms);
    }
}

fn parse_line_uuid(value: &serde_json::Value, key: &str) -> Option<uuid::Uuid> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
}

fn record_chain_node(chain: &mut ChainNodes, value: &serde_json::Value) {
    let Some(uuid) = parse_line_uuid(value, "uuid") else {
        return;
    };
    chain.insert(
        uuid,
        ChainNode {
            parent: parse_line_uuid(value, "parentUuid"),
            timestamp_ms: value
                .get("timestamp")
                .and_then(|v| v.as_str())
                .and_then(parse_timestamp_millis),
            is_attachment: value.get("type").and_then(|t| t.as_str()) == Some("attachment"),
        },
    );
}

/// 增量读取时往游标前回看的字节数。回复的第一块常常紧跟在游标后面，而它的
/// 起点行（用户消息、工具结果）在游标前面：工具结果先落盘，回复要等整条
/// 结束才一次写完。
const CHAIN_SEED_BYTES: i64 = 256 * 1024;
/// 只有正常窗口找不到请求起点时，才用更大的窗口重试一次。
const MAX_CHAIN_SEED_BYTES: i64 = 1024 * 1024;

/// 读取游标前窗口里的完整记录。返回后文件位置停在 `offset`。
/// 回看读不出来不算错，只是少估几条耗时。
fn read_chain_seed(
    file: &mut fs::File,
    offset: i64,
    max_bytes: i64,
    mut record: impl FnMut(&serde_json::Value),
) -> Result<(), AppError> {
    let len = offset.clamp(0, max_bytes);
    if len == 0 {
        return Ok(());
    }
    let mut window = vec![0u8; len as usize];
    let read_ok = file
        .seek(SeekFrom::Start((offset - len) as u64))
        .and_then(|_| file.read_exact(&mut window))
        .is_ok();
    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|e| AppError::Config(format!("无法定位文件偏移: {e}")))?;
    if !read_ok {
        return Ok(());
    }

    let mut lines = window.split(|b| *b == b'\n');
    if offset > len {
        // 窗口不是从文件头开始，第一段多半是半行
        lines.next();
    }
    for line in lines {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
            record(&value);
        }
    }
    Ok(())
}

/// assistant 行的 `message.id`；别的行返回 None。
fn assistant_message_id(value: &serde_json::Value) -> Option<&str> {
    if value.get("type").and_then(|t| t.as_str()) != Some("assistant") {
        return None;
    }
    value.get("message")?.get("id")?.as_str()
}

/// 一条回复（同一个 message.id 的所有内容块）的计时线索。
struct MessageTiming {
    /// 文件里最先出现的那一块的父行，请求起点沿它往上找。
    first_parent: Option<uuid::Uuid>,
    /// 最先出现的那一块的 `requestRef`：产出这条回复的那次 API 请求（`api-request` 行的 id）。
    /// 旧版日志没有。
    request_ref: Option<String>,
    /// 最先出现的那一块是不是这条回复的第一块。不是的话（前面的块在回看窗口
    /// 之外）起点会取晚、速度偏高，宁可不估。旧版日志没有 `apiBlockIndex`，按是处理。
    starts_at_first_block: bool,
    /// 回复开始输出的时刻，即首字：第一块是思考块时，用它写完的时刻减去 Claude Code
    /// 记的 `thinkingDurationMs`（从这一块的 content_block_start 计到 content_block_stop）。
    /// 第一块是文字或工具调用时，块的时间戳只是它写完的时刻，推不出首字，为 None。
    first_output_ms: Option<i64>,
    /// 各块时间戳（块写完的时刻）里最晚的一个，即回复结束。
    end_ms: Option<i64>,
}

/// 把一个内容块记进它所属回复的计时：最先出现的块定起点，各块里最晚的定结束。
fn record_block_timing(
    timings: &mut HashMap<String, MessageTiming>,
    value: &serde_json::Value,
    msg_id: &str,
) {
    let block_end_ms = value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_timestamp_millis);
    let timing = timings.entry(msg_id.to_string()).or_insert_with(|| {
        let starts_at_first_block = value
            .get("apiBlockIndex")
            .is_none_or(|index| index.as_u64() == Some(0));
        MessageTiming {
            first_parent: parse_line_uuid(value, "parentUuid"),
            request_ref: value
                .get("requestRef")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            starts_at_first_block,
            first_output_ms: starts_at_first_block
                .then(|| thinking_block_start_ms(value, block_end_ms?))
                .flatten(),
            end_ms: None,
        }
    });
    timing.end_ms = timing.end_ms.max(block_end_ms);
}

/// 思考块开始的时刻：块写完的时刻减去 `thinkingDurationMs`。不是思考块、
/// 没有这个字段（旧版 Claude Code）时返回 None。
fn thinking_block_start_ms(value: &serde_json::Value, block_end_ms: i64) -> Option<i64> {
    let duration_ms = value.get("thinkingDurationMs")?.as_i64()?;
    let first_block_type = value
        .get("message")?
        .get("content")?
        .get(0)?
        .get("type")?
        .as_str()?;
    (first_block_type == "thinking" && duration_ms > 0).then(|| block_end_ms - duration_ms)
}

/// 沿父链往上最多走这么多行。
const MAX_CHAIN_HOPS: usize = 32;

/// 请求起点。对话链上的起点是请求该发出的时刻；第一次请求挂住、Claude Code
/// 原样重发时，链上起点还停在第一次之前，挂住的时间（常见十几分钟）会全算进
/// 这条回复的耗时和首字，估算速度被拉低一截。所以回复指向的那行 `api-request`
/// 对得上、又比链上起点晚时，改从它发出的时刻算。
fn resolve_request_start_ms<'a>(
    find_node: impl FnMut(&uuid::Uuid) -> Option<&'a ChainNode>,
    api_requests: &ApiRequests,
    timing: &MessageTiming,
) -> Option<i64> {
    let chain_start = resolve_chain_start_ms(find_node, timing.first_parent);
    let sent_ms = timing
        .request_ref
        .as_deref()
        .and_then(|id| api_requests.get(id).copied());
    match (chain_start, sent_ms) {
        (Some(chain_start), Some(sent_ms)) => Some(chain_start.max(sent_ms)),
        (chain_start, sent_ms) => chain_start.or(sent_ms),
    }
}

/// 对话链上的起点：从回复第一块的父行往上，跳过 `attachment`，第一个别的行（用户
/// 消息、工具结果、出错重试的 system 行）的时间戳。
fn resolve_chain_start_ms<'a>(
    mut find_node: impl FnMut(&uuid::Uuid) -> Option<&'a ChainNode>,
    first_parent: Option<uuid::Uuid>,
) -> Option<i64> {
    let mut cursor = first_parent?;
    for _ in 0..MAX_CHAIN_HOPS {
        let node = find_node(&cursor)?;
        if !node.is_attachment {
            return node.timestamp_ms;
        }
        cursor = node.parent?;
    }
    None
}

/// Wraps `BufReader` to track exact byte offsets without per-line syscalls.
struct ByteCountingBufReader<R> {
    inner: BufReader<R>,
    pos: i64,
}

impl<R: Read> ByteCountingBufReader<R> {
    fn new(inner: R, initial_pos: i64) -> Self {
        Self {
            inner: BufReader::new(inner),
            pos: initial_pos,
        }
    }

    fn position(&self) -> i64 {
        self.pos
    }

    fn get_mut(&mut self) -> &mut R {
        self.inner.get_mut()
    }
}

impl<R: Read> Read for ByteCountingBufReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos = self.pos.saturating_add(n as i64);
        Ok(n)
    }
}

impl<R: Read> BufRead for ByteCountingBufReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt);
        self.pos = self.pos.saturating_add(amt as i64);
    }
}

pub(crate) fn notify_sync_result(result: &SessionSyncResult) {
    if result.imported > 0 {
        crate::usage_events::notify_log_recorded();
    }
}

/// 数据来源分布
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSourceSummary {
    pub data_source: String,
    pub request_count: u32,
    pub total_cost_usd: String,
}

/// 从 JSONL 中解析出的 assistant 消息使用数据
#[derive(Debug)]
struct ParsedAssistantUsage {
    message_id: String,
    model: String,
    input_tokens: u32,
    output_tokens: u32,
    cache_read_tokens: u32,
    cache_creation_tokens: u32,
    cache_creation_1h_tokens: u32,
    stop_reason: Option<String>,
    timestamp: Option<String>,
    session_id: Option<String>,
}

/// 同步 Claude Code 会话日志到使用统计数据库
pub fn sync_claude_session_logs(db: &Database) -> Result<SessionSyncResult, AppError> {
    let projects_dir = get_claude_config_dir().join("projects");
    if !projects_dir.exists() {
        return Ok(SessionSyncResult {
            imported: 0,
            skipped: 0,
            files_scanned: 0,
            suspected_duplicates: 0,
            deferred_files: 0,
            skipped_lines: 0,
            errors: vec![],
        });
    }

    let mut result = SessionSyncResult {
        imported: 0,
        skipped: 0,
        files_scanned: 0,
        suspected_duplicates: 0,
        deferred_files: 0,
        skipped_lines: 0,
        errors: vec![],
    };

    // 收集所有 .jsonl 文件
    let jsonl_files = collect_jsonl_files(&projects_dir);

    for file_path in &jsonl_files {
        result.files_scanned += 1;

        match sync_single_file(db, file_path) {
            Ok((imported, skipped)) => {
                result.imported += imported;
                result.skipped += skipped;
            }
            Err(e) => {
                let msg = format!("{}: {e}", file_path.display());
                log::warn!("[SESSION-SYNC] 文件解析失败: {msg}");
                result.errors.push(msg);
            }
        }
    }

    if result.imported > 0 {
        log::info!(
            "[SESSION-SYNC] 同步完成: 导入 {} 条, 跳过 {} 条, 扫描 {} 个文件",
            result.imported,
            result.skipped,
            result.files_scanned
        );
    }

    Ok(result)
}

/// 收集目录下所有 .jsonl 文件（含子 agent 文件）
///
/// 扫描固定深度，不使用递归，避免死循环：
///   projects_dir/项目目录/*.jsonl                                      (主会话)
///   projects_dir/项目目录/SESSION_ID/subagents/*.jsonl                  (Task/Agent 子 agent)
///   projects_dir/项目目录/SESSION_ID/subagents/workflows/wf_*/*.jsonl   (Workflow 子 agent)
///
/// 最后一层是 Claude Code Workflow 功能产生的子 agent transcript，比普通子
/// agent 多嵌套一层 `workflows/wf_<ID>/`。漏掉这一层会让 Workflow 的 token
/// 用量完全不计入统计；`journal.jsonl` 不含 `type=="assistant"` 行，解析时
/// 会被 `sync_single_file` 天然跳过，因此这里无需按文件名过滤。
fn collect_jsonl_files(projects_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    let entries = match fs::read_dir(projects_dir) {
        Ok(e) => e,
        Err(_) => return files,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // 每个项目目录下的 .jsonl 文件
        if let Ok(sub_entries) = fs::read_dir(&path) {
            for sub_entry in sub_entries.flatten() {
                let sub_path = sub_entry.path();
                if sub_path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    // 主会话 JSONL 文件
                    files.push(sub_path);
                } else if sub_path.is_dir() {
                    // 扫描子 agent 目录: 项目/SESSION_ID/subagents/*.jsonl
                    let subagents_dir = sub_path.join("subagents");
                    if subagents_dir.is_dir() {
                        push_jsonl_children(&subagents_dir, &mut files);

                        // 额外下探 Workflow 子 agent:
                        // 项目/SESSION_ID/subagents/workflows/wf_<ID>/*.jsonl
                        let workflows_dir = subagents_dir.join("workflows");
                        if workflows_dir.is_dir() {
                            if let Ok(wf_entries) = fs::read_dir(&workflows_dir) {
                                for wf_entry in wf_entries.flatten() {
                                    let wf_path = wf_entry.path();
                                    if wf_path.is_dir() {
                                        push_jsonl_children(&wf_path, &mut files);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    files
}

/// 将 `dir` 下直接子层的所有 `.jsonl` 文件追加到 `files`（不递归）。
fn push_jsonl_children(dir: &Path, files: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                files.push(path);
            }
        }
    }
}

/// 同步单个 JSONL 文件，返回 (imported, skipped)
// Adapted from farion1231/cc-switch 9967927c + cd3ed037 (MIT)
fn sync_single_file(db: &Database, file_path: &Path) -> Result<(u32, u32), AppError> {
    let file_path_str = file_path.to_string_lossy().to_string();

    // 获取文件元数据
    let metadata = fs::metadata(file_path)
        .map_err(|e| AppError::Config(format!("无法读取文件元数据: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_size = metadata.len() as i64;

    // 检查同步状态（包含字节偏移以支持增量回看计时）
    let (last_modified, last_line_offset, last_byte_offset) =
        get_claude_sync_state(db, &file_path_str)?;

    // 文件未变化则跳过
    if file_modified <= last_modified {
        return Ok((0, 0));
    }

    let mut file =
        fs::File::open(file_path).map_err(|e| AppError::Config(format!("无法打开文件: {e}")))?;

    let mut chain = ChainNodes::new();
    let mut api_requests = ApiRequests::new();
    let mut timings: HashMap<String, MessageTiming> = HashMap::new();

    let (start_byte, mut line_offset, skip_lines) = match last_byte_offset {
        Some(offset) if (0..=file_size).contains(&offset) => {
            read_chain_seed(&mut file, offset, CHAIN_SEED_BYTES, |value| {
                record_chain_node(&mut chain, value);
                record_api_request(&mut api_requests, value);
                if let Some(msg_id) = assistant_message_id(value) {
                    record_block_timing(&mut timings, value, msg_id);
                }
            })?;
            (offset, last_line_offset.max(0), 0)
        }
        Some(_) => (0, 0, 0),
        None => (0, 0, last_line_offset.max(0)),
    };

    let mut reader = ByteCountingBufReader::new(file, start_byte);
    let mut committed_byte_offset = start_byte;
    let mut messages = HashMap::<String, (ParsedAssistantUsage, Option<EstimatedTiming>)>::new();
    let mut current_session_id: Option<String> = None;

    let mut incomplete_tail = false;
    loop {
        let before_line_pos = reader.position();
        let Some((raw_line, truncated, terminated)) =
            read_capped_line(&mut reader, MAX_SESSION_LINE_BYTES)
                .map_err(|e| AppError::Config(format!("读取会话文件失败: {e}")))?
        else {
            break;
        };
        // Do not acknowledge a partially appended JSON/UTF-8 tail. A complete
        // JSON value is still valid without a trailing newline.
        let value = serde_json::from_slice::<serde_json::Value>(&raw_line);
        if !terminated && (truncated || value.is_err()) {
            incomplete_tail = true;
            committed_byte_offset = before_line_pos;
            break;
        }
        line_offset += 1;
        committed_byte_offset = reader.position();
        if truncated {
            continue;
        }
        let Ok(value) = value else {
            continue;
        };

        // 提取 session ID (从 system 或首条消息)
        if current_session_id.is_none() {
            if let Some(sid) = value.get("sessionId").and_then(|v| v.as_str()) {
                current_session_id = Some(sid.to_string());
            }
        }

        // 每一行都记进对话链，估算请求耗时时沿它找起点；请求发出记录另记一份
        record_chain_node(&mut chain, &value);
        record_api_request(&mut api_requests, &value);
        if let Some(msg_id) = assistant_message_id(&value) {
            record_block_timing(&mut timings, &value, msg_id);
        }

        if line_offset <= skip_lines {
            continue;
        }

        // 只处理 assistant 类型的消息
        if value.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }

        let message = match value.get("message") {
            Some(m) => m,
            None => continue,
        };

        let msg_id = match message.get("id").and_then(|v| v.as_str()) {
            Some(id) => id.to_string(),
            None => continue,
        };

        let usage = match message.get("usage") {
            Some(u) => u,
            None => continue,
        };

        let parsed = ParsedAssistantUsage {
            message_id: msg_id.clone(),
            model: message
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            input_tokens: usage
                .get("input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            output_tokens: usage
                .get("output_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            cache_read_tokens: usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            cache_creation_tokens: usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            cache_creation_1h_tokens: claude_cache_creation_1h_tokens(usage),
            stop_reason: message
                .get("stop_reason")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            timestamp: value
                .get("timestamp")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            session_id: current_session_id.clone(),
        };

        // 按 message.id 去重：优先保留有 stop_reason 的条目，否则保留最新的
        let should_replace = match messages.get(&msg_id) {
            None => true,
            Some((existing, _)) => {
                // 新条目有 stop_reason 而旧条目没有 → 替换
                if parsed.stop_reason.is_some() && existing.stop_reason.is_none() {
                    true
                }
                // 两个都有或都没有 stop_reason → 取 output_tokens 更大的
                else if parsed.stop_reason.is_some() == existing.stop_reason.is_some() {
                    parsed.output_tokens > existing.output_tokens
                } else {
                    false
                }
            }
        };

        if should_replace {
            messages.insert(msg_id, (parsed, None));
        }
    }

    // 先估算每条回复的计时，普通窗口只查一次。需要时在取数据库锁前按需回看一次。
    let mut wider_seed = None;
    messages.retain(|_, (msg, estimate)| {
        // 只要产生了真实计费 token 就导入，不再强制要求 stop_reason 或 output>0。
        let has_billable_tokens = msg.input_tokens > 0
            || msg.output_tokens > 0
            || msg.cache_read_tokens > 0
            || msg.cache_creation_tokens > 0;
        if !has_billable_tokens {
            return false;
        }

        // 耗时估算：只给写完整了的回复算（有 stop_reason），而且要看得到它的第一块
        // （这一批里，或游标前的回看窗口里），否则起点对不上
        *estimate = timings
            .get(&msg.message_id)
            .filter(|timing| msg.stop_reason.is_some() && timing.starts_at_first_block)
            .and_then(|timing| {
                let end_ms = timing.end_ms?;
                let start_ms = resolve_request_start_ms(|id| chain.get(id), &api_requests, timing)
                    .or_else(|| {
                        if start_byte <= CHAIN_SEED_BYTES
                            || (timing.first_parent.is_none() && timing.request_ref.is_none())
                        {
                            return None;
                        }
                        let (wider_chain, wider_requests) = wider_seed.get_or_insert_with(|| {
                            let mut wider_chain = ChainNodes::new();
                            let mut wider_requests = ApiRequests::new();
                            let _ = read_chain_seed(
                                reader.get_mut(),
                                start_byte,
                                MAX_CHAIN_SEED_BYTES,
                                |value| {
                                    record_chain_node(&mut wider_chain, value);
                                    record_api_request(&mut wider_requests, value);
                                },
                            );
                            (wider_chain, wider_requests)
                        });
                        resolve_request_start_ms(
                            |id| chain.get(id).or_else(|| wider_chain.get(id)),
                            wider_requests,
                            timing,
                        )
                    })?;
                let latency_ms = estimated_latency_ms(start_ms, end_ms)?;
                let first_token_ms = timing.first_output_ms.and_then(|first_output_ms| {
                    estimated_first_token_ms(start_ms, first_output_ms, latency_ms)
                });
                Some(EstimatedTiming {
                    latency_ms,
                    first_token_ms,
                })
            });
        true
    });

    // 写入数据库：整个文件共用一次锁 + 单事务批量提交（v2.5.0 G7）。
    let mut imported: u32 = 0;
    let mut skipped: u32 = 0;

    let conn = db.conn_guard()?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| AppError::Database(format!("开启导入事务失败: {e}")))?;

    for (msg, timing) in messages.values() {
        let request_id = format!(
            "{}{}",
            crate::proxy::usage::parser::SESSION_REQUEST_ID_PREFIX,
            msg.message_id
        );

        // Keep the cursor and roll back this batch on ambiguous historical
        // usage or a database error, so the outer caller can report and retry.
        if upsert_session_log_entry_on_conn(&tx, &request_id, msg, *timing)? {
            imported += 1;
        } else {
            skipped += 1;
        }
    }

    // 更新同步状态（原子提交）
    // Force retries even when the writer's mtime has coarse resolution.
    let acknowledged_modified = if incomplete_tail { 0 } else { file_modified };
    update_claude_sync_state_on_conn(
        &tx,
        &file_path_str,
        acknowledged_modified,
        line_offset,
        committed_byte_offset,
    )?;

    tx.commit()
        .map_err(|e| AppError::Database(format!("提交导入事务失败: {e}")))?;

    Ok((imported, skipped))
}

fn get_claude_sync_state(
    db: &Database,
    file_path: &str,
) -> Result<(i64, i64, Option<i64>), AppError> {
    let conn = db.conn_guard()?;
    let result = conn.query_row(
        "SELECT last_modified, last_line_offset, last_byte_offset
         FROM session_log_sync WHERE file_path = ?1",
        rusqlite::params![file_path],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        },
    );
    Ok(result.unwrap_or((0, 0, None)))
}

fn update_claude_sync_state_on_conn(
    conn: &rusqlite::Connection,
    file_path: &str,
    last_modified: i64,
    last_line_offset: i64,
    byte_offset: i64,
) -> Result<(), AppError> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    conn.prepare_cached(
        "INSERT OR REPLACE INTO session_log_sync
             (file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .and_then(|mut stmt| {
        stmt.execute(rusqlite::params![
            file_path,
            last_modified,
            last_line_offset,
            now,
            byte_offset
        ])
    })
    .map_err(|e| AppError::Database(format!("更新同步状态失败: {e}")))?;
    Ok(())
}

/// 获取 session_log_sync 表中某条目的同步进度。
///
/// Shared by all session_usage_* parsers.
pub(crate) fn get_sync_state(db: &Database, file_path: &str) -> Result<(i64, i64), AppError> {
    let conn = db.conn_guard()?;
    let result = conn.query_row(
        "SELECT last_modified, last_line_offset FROM session_log_sync WHERE file_path = ?1",
        rusqlite::params![file_path],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    );
    Ok(result.unwrap_or((0, 0)))
}

/// 返回文件 mtime 的纳秒时间戳。
///
/// `session_log_sync.last_modified` 旧数据是秒级时间戳；新写入纳秒值不需要
/// schema 迁移，旧值会自然触发一次增量重扫，并继续依赖行 offset 避免重复导入。
pub(crate) fn metadata_modified_nanos(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 更新 session_log_sync 表中某条目的同步进度。
///
/// Shared by all session_usage_* parsers.
pub(crate) fn update_sync_state(
    db: &Database,
    file_path: &str,
    last_modified: i64,
    last_offset: i64,
) -> Result<(), AppError> {
    let conn = db.conn_guard()?;
    update_sync_state_on_conn(&conn, file_path, last_modified, last_offset)
}

/// [`update_sync_state`] 的免锁版本，供调用方在已持锁的事务内把游标推进与数据插入绑成原子提交。
pub(crate) fn update_sync_state_on_conn(
    conn: &rusqlite::Connection,
    file_path: &str,
    last_modified: i64,
    last_offset: i64,
) -> Result<(), AppError> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    conn.prepare_cached(
        "INSERT OR REPLACE INTO session_log_sync (file_path, last_modified, last_line_offset, last_synced_at)
         VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut stmt| stmt.execute(rusqlite::params![file_path, last_modified, last_offset, now]))
    .map_err(|e| AppError::Database(format!("更新同步状态失败: {e}")))?;
    Ok(())
}

/// 写入字节游标（Grok 等按行流式扫描）。
#[allow(dead_code)]
pub(crate) fn update_byte_sync_state(
    db: &Database,
    file_path: &str,
    last_modified: i64,
    byte_offset: i64,
) -> Result<(), AppError> {
    let conn = db.conn_guard()?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    conn.prepare_cached(
        "INSERT OR REPLACE INTO session_log_sync
         (file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset)
         VALUES (?1, ?2, 0, ?3, ?4)",
    )
    .and_then(|mut stmt| {
        stmt.execute(rusqlite::params![
            file_path,
            last_modified,
            now,
            byte_offset
        ])
    })
    .map_err(|e| AppError::Database(format!("更新同步状态失败: {e}")))?;
    Ok(())
}

/// 已经在库里的那一行里，判断要不要补全用得到的几样。
struct StoredSessionRow {
    data_source: String,
    output_tokens: i64,
    latency_ms: i64,
    first_token_ms: Option<i64>,
}

fn find_stored_session_row(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<Option<StoredSessionRow>, AppError> {
    conn.prepare_cached(
        "SELECT COALESCE(data_source, 'proxy'), output_tokens, latency_ms, first_token_ms
         FROM proxy_request_logs WHERE request_id = ?1",
    )
    .and_then(|mut stmt| {
        stmt.query_row([request_id], |row| {
            Ok(StoredSessionRow {
                data_source: row.get(0)?,
                output_tokens: row.get(1)?,
                latency_ms: row.get(2)?,
                first_token_ms: row.get(3)?,
            })
        })
        .optional()
    })
    .map_err(|e| AppError::Database(format!("查询已入库的会话日志失败: {e}")))
}

/// 插入单条会话日志到 proxy_request_logs（不含估算耗时，供测试直接调用）
#[cfg(test)]
fn insert_session_log_entry(
    conn: &rusqlite::Connection,
    request_id: &str,
    msg: &ParsedAssistantUsage,
) -> Result<bool, AppError> {
    upsert_session_log_entry_on_conn(conn, request_id, msg, None)
}

/// 插入或补全单条会话日志到 proxy_request_logs，返回是否写入/更新 (true=新插入或更新, false=跳过)
///
/// 调用方负责持锁并（可选地）套事务：批量导入路径传入同一个
/// `Transaction`（Deref 到 `Connection`），单元测试可直接传裸连接。
fn upsert_session_log_entry_on_conn(
    conn: &rusqlite::Connection,
    request_id: &str,
    msg: &ParsedAssistantUsage,
    timing: Option<EstimatedTiming>,
) -> Result<bool, AppError> {
    let created_at = msg
        .timestamp
        .as_ref()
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
        session_id: msg.session_id.as_deref(),
        app_type: "claude",
        model: &msg.model,
        input_tokens: msg.input_tokens,
        output_tokens: msg.output_tokens,
        cache_read_tokens: msg.cache_read_tokens,
        cache_creation_tokens: msg.cache_creation_tokens,
        created_at,
    };

    if let Some(stored) = find_stored_session_row(conn, request_id)? {
        if stored.data_source != "session_log" {
            return Ok(false);
        }
        let output_grew = i64::from(msg.output_tokens) > stored.output_tokens;
        let latency_ms = timing.map_or(stored.latency_ms, |t| t.latency_ms.max(stored.latency_ms));
        let first_token_ms = stored
            .first_token_ms
            .or(timing.and_then(|t| t.first_token_ms));
        if !output_grew
            && latency_ms == stored.latency_ms
            && first_token_ms == stored.first_token_ms
        {
            return Ok(false);
        }
        if !output_grew {
            conn.execute(
                "UPDATE proxy_request_logs SET latency_ms = ?1, first_token_ms = ?2
                 WHERE request_id = ?3",
                rusqlite::params![latency_ms, first_token_ms, request_id],
            )
            .map_err(|e| AppError::Database(format!("更新会话日志耗时失败: {e}")))?;
            return Ok(true);
        }
        if has_matching_proxy_usage_log(conn, request_id, &dedup_key)? {
            conn.execute(
                "DELETE FROM proxy_request_logs WHERE request_id = ?1",
                [request_id],
            )
            .map_err(|e| AppError::Database(format!("删除重复的会话日志失败: {e}")))?;
            return Ok(true);
        }
        let usage = TokenUsage {
            input_tokens: msg.input_tokens,
            output_tokens: msg.output_tokens,
            cache_read_tokens: msg.cache_read_tokens,
            cache_creation_tokens: msg.cache_creation_tokens,
            cache_creation_1h_tokens: msg.cache_creation_1h_tokens,
            model: Some(msg.model.clone()),
            message_id: None,
        };
        let pricing = find_model_pricing_for_session(conn, &msg.model);
        let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
            cost_columns("claude", &usage, pricing.as_ref(), Decimal::ONE);
        conn.execute(
            "UPDATE proxy_request_logs SET
                input_tokens = ?1, output_tokens = ?2, cache_read_tokens = ?3,
                cache_creation_tokens = ?4, input_cost_usd = ?5, output_cost_usd = ?6,
                cache_read_cost_usd = ?7, cache_creation_cost_usd = ?8, total_cost_usd = ?9,
                latency_ms = ?10, first_token_ms = ?11
             WHERE request_id = ?12",
            rusqlite::params![
                msg.input_tokens,
                msg.output_tokens,
                msg.cache_read_tokens,
                msg.cache_creation_tokens,
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                latency_ms,
                first_token_ms,
                request_id,
            ],
        )
        .map_err(|e| AppError::Database(format!("补全会话日志失败: {e}")))?;
        return Ok(true);
    }

    if should_skip_session_insert(conn, request_id, &dedup_key)? {
        return Ok(false);
    }

    // 计算费用
    let usage = TokenUsage {
        input_tokens: msg.input_tokens,
        output_tokens: msg.output_tokens,
        cache_read_tokens: msg.cache_read_tokens,
        cache_creation_tokens: msg.cache_creation_tokens,
        cache_creation_1h_tokens: msg.cache_creation_1h_tokens,
        model: Some(msg.model.clone()),
        message_id: None,
    };

    let pricing = find_model_pricing_for_session(conn, &msg.model);
    let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
        cost_columns("claude", &usage, pricing.as_ref(), Decimal::ONE);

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
                "_session",         // provider_id: 标记为会话来源
                "claude",           // app_type
                msg.model,
                msg.model,          // request_model = model
                msg.input_tokens,
                msg.output_tokens,
                msg.cache_read_tokens,
                msg.cache_creation_tokens,
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                timing.map_or(0, |t| t.latency_ms), // latency_ms: 按时间戳估算，0 = 没有计时
                timing.and_then(|t| t.first_token_ms), // first_token_ms: 按时间戳估算，推不出来为 NULL
                200i64,             // status_code: 会话日志中的请求只要产生计费 token 即视为成功
                Option::<String>::None, // error_message
                msg.session_id,
                Some("session_log"), // provider_type
                1i64,               // is_streaming: Claude Code 通常使用流式
                "1.0",              // cost_multiplier
                created_at,
                "session_log",      // data_source
            ],
        )
        .map_err(|e| AppError::Database(format!("插入会话日志失败: {e}")))?;

    Ok(inserted_rows > 0)
}

/// 从 model_pricing 表查找模型定价（支持模糊匹配）
fn find_model_pricing_for_session(
    conn: &rusqlite::Connection,
    model_id: &str,
) -> Option<ModelPricing> {
    find_model_pricing(conn, model_id)
}

/// 查询数据来源分布统计
pub fn get_data_source_breakdown(db: &Database) -> Result<Vec<DataSourceSummary>, AppError> {
    let conn = db.conn_guard()?;

    let effective_filter = effective_usage_log_filter(&conn, "l")?;
    let sql = format!(
        "SELECT COALESCE(l.data_source, 'proxy') as ds, COUNT(*) as cnt,
                COALESCE(SUM(CAST(l.total_cost_usd AS REAL)), 0) as cost
         FROM proxy_request_logs l
         WHERE {effective_filter}
         GROUP BY ds
         ORDER BY cnt DESC"
    );

    let mut stmt = conn.prepare(&sql)?;

    let rows = stmt.query_map([], |row| {
        Ok(DataSourceSummary {
            data_source: row.get(0)?,
            request_count: row.get::<_, i64>(1)? as u32,
            total_cost_usd: format!("{:.6}", row.get::<_, f64>(2)?),
        })
    })?;

    let mut summaries = Vec::new();
    for row in rows {
        summaries.push(row.map_err(|e| AppError::Database(e.to_string()))?);
    }

    Ok(summaries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_session_cache_ttl_persists_combined_cost_and_total() -> Result<(), AppError> {
        use std::str::FromStr;
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute("INSERT INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million, cache_creation_cost_per_million) VALUES ('ttl-test', 'TTL test', '3', '15', '3.75')", [])?;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ttl.jsonl");
        let rows = [
            ("mixed", serde_json::json!({"ephemeral_5m_input_tokens": 600_000, "ephemeral_1h_input_tokens": 400_000})),
            ("legacy", serde_json::Value::Null),
        ].map(|(id, details)| serde_json::json!({
            "type": "assistant", "sessionId": "ttl-session", "timestamp": "2026-10-10T00:00:00Z",
            "message": {"id": id, "model": "ttl-test", "stop_reason": "end_turn", "usage": {
                "input_tokens": 0, "output_tokens": 0,
                "cache_creation_input_tokens": 1_000_000, "cache_creation": details
            }}
        }).to_string()).join("\n");
        fs::write(&file, format!("{rows}\n")).unwrap();
        assert_eq!(sync_single_file(&db, &file)?.0, 2);
        assert_eq!(sync_single_file(&db, &file)?.0, 0);
        let conn = lock_conn!(db.conn);
        for (id, expected) in [("session:mixed", "4.65"), ("session:legacy", "3.75")] {
            let (tokens, cache_cost, total): (u32, String, String) = conn.query_row(
                "SELECT cache_creation_tokens, cache_creation_cost_usd, total_cost_usd FROM proxy_request_logs WHERE request_id = ?1",
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            assert_eq!(tokens, 1_000_000);
            assert_eq!(
                Decimal::from_str(&cache_cost).unwrap(),
                Decimal::from_str(expected).unwrap()
            );
            assert_eq!(
                Decimal::from_str(&total).unwrap(),
                Decimal::from_str(expected).unwrap()
            );
        }
        Ok(())
    }

    #[test]
    fn ambiguous_archive_keeps_claude_file_retryable() -> Result<(), AppError> {
        let db = Database::memory()?;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("legacy.jsonl");
        fs::write(&file, concat!(
            r#"{"type":"assistant","sessionId":"direct","timestamp":"2020-01-01T12:00:00Z","message":{"id":"msg-direct","model":"unknown","usage":{"input_tokens":10,"output_tokens":2}}}"#,
            "\n"
        )).unwrap();
        lock_conn!(db.conn).execute(
            "INSERT INTO usage_daily_rollups (date, app_type, provider_id, model, request_count)
             VALUES (date(1577880000, 'unixepoch', 'localtime'), 'claude', 'proxy', 'unknown', 1)",
            [],
        )?;
        for _ in 0..2 {
            let error = sync_single_file(&db, &file).unwrap_err();
            assert!(error.to_string().contains("历史用量汇总缺少请求身份"));
            assert_eq!(get_sync_state(&db, &file.to_string_lossy())?, (0, 0));
            let conn = lock_conn!(db.conn);
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT SUM(request_count) FROM usage_daily_rollups",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
        }
        Ok(())
    }

    #[test]
    fn sync_retries_partial_tail_without_reimporting_completed_lines() -> Result<(), AppError> {
        use std::io::Write;

        let db = Database::memory()?;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("partial.jsonl");
        let first = r#"{"type":"assistant","sessionId":"session-tail","message":{"id":"msg-first","model":"unknown","usage":{"input_tokens":10,"output_tokens":2}}}"#;
        let second = r#"{"type":"assistant","sessionId":"session-tail","message":{"id":"msg-tail","model":"unknown","usage":{"input_tokens":20,"output_tokens":3}}}"#;
        let split = second.len() / 2;
        fs::write(&file, format!("{first}\n{}", &second[..split])).unwrap();
        let original_modified = fs::metadata(&file).unwrap().modified().unwrap();

        assert_eq!(sync_single_file(&db, &file)?.0, 1);
        let path = file.to_string_lossy();
        assert_eq!(get_sync_state(&db, &path)?, (0, 1));
        assert_eq!(sync_single_file(&db, &file)?.0, 0);
        assert_eq!(get_sync_state(&db, &path)?, (0, 1));

        let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writer.write_all(&second.as_bytes()[split..]).unwrap();
        writer
            .set_times(fs::FileTimes::new().set_modified(original_modified))
            .unwrap();
        drop(writer);
        assert_eq!(
            fs::metadata(&file).unwrap().modified().unwrap(),
            original_modified
        );
        // Completed final JSON, deliberately without a trailing newline.
        assert_eq!(sync_single_file(&db, &file)?.0, 1);
        let (modified, offset) = get_sync_state(&db, &path)?;
        assert!(modified > 0);
        assert_eq!(offset, 2);
        assert_eq!(sync_single_file(&db, &file)?.0, 0);
        let conn = lock_conn!(db.conn);
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 2);
        Ok(())
    }

    #[test]
    fn sync_retries_partial_utf8_tail_and_skips_terminated_invalid_lines() -> Result<(), AppError> {
        let db = Database::memory()?;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("utf8.jsonl");
        let event = r#"{"type":"assistant","sessionId":"会话","message":{"id":"msg-utf8","model":"unknown","usage":{"input_tokens":1,"output_tokens":1}}}"#;
        let split = event.find('会').unwrap() + 1;
        let mut data = b"invalid JSON\n".to_vec();
        data.extend_from_slice(&event.as_bytes()[..split]);
        fs::write(&file, &data).unwrap();
        assert_eq!(sync_single_file(&db, &file)?.0, 0);
        assert_eq!(get_sync_state(&db, &file.to_string_lossy())?, (0, 1));
        data.extend_from_slice(&event.as_bytes()[split..]);
        data.push(b'\n');
        fs::write(&file, data).unwrap();
        assert_eq!(sync_single_file(&db, &file)?.0, 1);
        assert_eq!(get_sync_state(&db, &file.to_string_lossy())?.1, 2);
        Ok(())
    }

    #[test]
    fn sync_result_notification_is_coalesced_to_one_call() {
        crate::usage_events::take_test_notify_count();
        notify_sync_result(&SessionSyncResult::default());
        let result = SessionSyncResult {
            imported: 25,
            ..SessionSyncResult::default()
        };
        notify_sync_result(&result);
        assert_eq!(crate::usage_events::take_test_notify_count(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_sync_mutex_serializes_callers() {
        let first = session_sync_mutex().lock().await;
        assert!(session_sync_mutex().try_lock().is_err());
        drop(first);
        assert!(session_sync_mutex().try_lock().is_ok());
    }

    #[test]
    fn test_parse_usage_from_jsonl_line() {
        let line = r#"{"type":"assistant","message":{"id":"msg_test123","model":"claude-opus-4-6","usage":{"input_tokens":3,"output_tokens":150,"cache_read_input_tokens":5000,"cache_creation_input_tokens":10000},"stop_reason":"end_turn"},"timestamp":"2026-04-05T12:00:00Z","sessionId":"session-abc"}"#;

        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            value.get("type").and_then(|t| t.as_str()),
            Some("assistant")
        );

        let message = value.get("message").unwrap();
        let usage = message.get("usage").unwrap();

        assert_eq!(usage.get("input_tokens").unwrap().as_u64().unwrap(), 3);
        assert_eq!(usage.get("output_tokens").unwrap().as_u64().unwrap(), 150);
        assert_eq!(
            usage
                .get("cache_read_input_tokens")
                .unwrap()
                .as_u64()
                .unwrap(),
            5000
        );
        assert_eq!(
            usage
                .get("cache_creation_input_tokens")
                .unwrap()
                .as_u64()
                .unwrap(),
            10000
        );
        assert_eq!(
            message.get("stop_reason").unwrap().as_str().unwrap(),
            "end_turn"
        );
    }

    #[test]
    fn test_dedup_by_message_id() {
        // 同一个 message.id 有多条，应该取 stop_reason 有值的那条
        let mut messages: HashMap<String, ParsedAssistantUsage> = HashMap::new();

        // 中间条目（无 stop_reason）
        let intermediate = ParsedAssistantUsage {
            message_id: "msg_1".to_string(),
            model: "claude-opus-4-6".to_string(),
            input_tokens: 3,
            output_tokens: 26,
            cache_read_tokens: 5000,
            cache_creation_tokens: 10000,
            cache_creation_1h_tokens: 0,
            stop_reason: None,
            timestamp: Some("2026-04-05T12:00:00Z".to_string()),
            session_id: None,
        };
        messages.insert("msg_1".to_string(), intermediate);

        // 最终条目（有 stop_reason）
        let final_entry = ParsedAssistantUsage {
            message_id: "msg_1".to_string(),
            model: "claude-opus-4-6".to_string(),
            input_tokens: 3,
            output_tokens: 1349,
            cache_read_tokens: 5000,
            cache_creation_tokens: 10000,
            cache_creation_1h_tokens: 0,
            stop_reason: Some("end_turn".to_string()),
            timestamp: Some("2026-04-05T12:00:00Z".to_string()),
            session_id: None,
        };

        // 应该替换
        let should_replace = final_entry.stop_reason.is_some()
            && messages.get("msg_1").unwrap().stop_reason.is_none();
        assert!(should_replace);

        messages.insert("msg_1".to_string(), final_entry);
        assert_eq!(messages.get("msg_1").unwrap().output_tokens, 1349);
    }

    #[test]
    fn test_insert_claude_session_skips_matching_proxy_log() -> Result<(), AppError> {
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
                    "proxy-different-id",
                    "openai-compatible",
                    "claude",
                    "claude-sonnet-4-5",
                    "claude-sonnet-4-5",
                    100,
                    20,
                    10,
                    5,
                    "0.10",
                    100,
                    200,
                    1000,
                    "proxy"
                ],
            )?;
        }

        let msg = ParsedAssistantUsage {
            message_id: "msg_1".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 10,
            cache_creation_tokens: 5,
            cache_creation_1h_tokens: 0,
            stop_reason: Some("end_turn".to_string()),
            timestamp: Some("1970-01-01T00:16:45Z".to_string()),
            session_id: Some("session-1".to_string()),
        };

        let inserted = {
            let conn = lock_conn!(db.conn);
            insert_session_log_entry(&conn, "session:msg_1", &msg)?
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
    fn test_collect_jsonl_files_includes_subagents() {
        let tmp = std::env::temp_dir().join(format!("cc-switch-test-{}", uuid::Uuid::new_v4()));
        let project = tmp.join("project");
        let session_dir = project.join("test-session");
        let subagents_dir = session_dir.join("subagents");
        fs::create_dir_all(&subagents_dir).unwrap();

        fs::write(project.join("main.jsonl"), "{}").unwrap();
        fs::write(subagents_dir.join("agent-abc.jsonl"), "{}").unwrap();

        let files = collect_jsonl_files(&tmp);
        assert_eq!(files.len(), 2);
        let paths: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(paths.iter().any(|p| p.contains("main.jsonl")));
        assert!(paths.iter().any(|p| p.contains("agent-abc.jsonl")));

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn test_collect_jsonl_files_includes_workflow_subagents() {
        // Claude Code Workflow 把子 agent transcript 嵌在
        // 项目/SESSION_ID/subagents/workflows/wf_<ID>/ 下，比普通子 agent 深一层。
        let tmp = std::env::temp_dir().join(format!("cc-switch-test-{}", uuid::Uuid::new_v4()));
        let project = tmp.join("project");
        let session_dir = project.join("test-session");
        let subagents_dir = session_dir.join("subagents");
        let wf_dir = subagents_dir.join("workflows").join("wf_test123");
        fs::create_dir_all(&wf_dir).unwrap();

        fs::write(project.join("main.jsonl"), "{}").unwrap();
        fs::write(subagents_dir.join("agent-plain.jsonl"), "{}").unwrap();
        fs::write(wf_dir.join("agent-wf.jsonl"), "{}").unwrap();
        // journal.jsonl 也会被收集，但解析时因无 assistant 行而产出 0 条
        fs::write(wf_dir.join("journal.jsonl"), "{}").unwrap();

        let files = collect_jsonl_files(&tmp);
        let paths: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        // 主会话 + 普通子 agent + Workflow 子 agent(agent-wf + journal) = 4
        assert_eq!(files.len(), 4);
        assert!(paths.iter().any(|p| p.contains("main.jsonl")));
        assert!(paths.iter().any(|p| p.contains("agent-plain.jsonl")));
        assert!(
            paths.iter().any(|p| p.contains("agent-wf.jsonl")),
            "Workflow 子 agent transcript 必须被收集"
        );

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn test_sync_imports_billable_message_without_stop_reason() -> Result<(), AppError> {
        // 回归：stop_reason 缺失但有真实 cache/input 成本的 message（Workflow /
        // 子 agent 常见的「只有 message_start 快照、没写最终块」形态）必须被计入，
        // 不能因缺 stop_reason 或 output==0 而整条丢弃；全 0 token 的占位行仍应跳过。
        let db = Database::memory()?;
        let tmp = std::env::temp_dir().join(format!("cc-switch-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let file = tmp.join("agent-wf.jsonl");

        // 第一行：无 stop_reason、output=1，但 cache_read/cache_creation 很大 → 应导入
        // 第二行：全部 token 为 0 → 应跳过（无计费意义）
        let billable = r#"{"type":"assistant","message":{"id":"msg_nostop","model":"claude-opus-4-8","usage":{"input_tokens":2,"output_tokens":1,"cache_read_input_tokens":48719,"cache_creation_input_tokens":2061}},"timestamp":"2026-06-07T13:01:23Z","sessionId":"session-wf"}"#;
        let empty = r#"{"type":"assistant","message":{"id":"msg_empty","model":"claude-opus-4-8","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"timestamp":"2026-06-07T13:01:24Z","sessionId":"session-wf"}"#;
        fs::write(&file, format!("{billable}\n{empty}\n")).unwrap();

        let (imported, _skipped) = sync_single_file(&db, &file)?;
        assert_eq!(
            imported, 1,
            "有 cache 成本但无 stop_reason 的 message 必须被导入"
        );

        let conn = lock_conn!(db.conn);
        let cache_read: i64 = conn.query_row(
            "SELECT cache_read_tokens FROM proxy_request_logs WHERE request_id = 'session:msg_nostop'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(cache_read, 48719, "cache_read 必须被完整记录");
        let empty_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM proxy_request_logs WHERE request_id = 'session:msg_empty')",
            [],
            |row| row.get(0),
        )?;
        assert!(!empty_exists, "全 0 token 的 message 应被跳过");
        drop(conn);

        fs::remove_dir_all(&tmp).ok();
        Ok(())
    }

    fn chain_uuid(n: u8) -> String {
        format!("00000000-0000-4000-8000-0000000000{n:02x}")
    }

    fn chain_line(kind: &str, uuid: u8, parent: Option<u8>, timestamp: &str) -> String {
        let parent = parent.map_or("null".to_string(), |p| format!("\"{}\"", chain_uuid(p)));
        format!(
            r#"{{"parentUuid":{parent},"type":"{kind}","uuid":"{}","timestamp":"{timestamp}","sessionId":"session-t"}}"#,
            chain_uuid(uuid)
        )
    }

    fn assistant_block(
        msg_id: &str,
        uuid: u8,
        parent: u8,
        block_index: u32,
        timestamp: &str,
    ) -> String {
        let stop_reason = "\"tool_use\"";
        format!(
            r#"{{"parentUuid":"{}","type":"assistant","uuid":"{}","apiBlockIndex":{block_index},"message":{{"id":"{msg_id}","model":"claude-opus-4-8","usage":{{"input_tokens":10,"output_tokens":900,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"stop_reason":{stop_reason}}},"timestamp":"{timestamp}","sessionId":"session-t"}}"#,
            chain_uuid(parent),
            chain_uuid(uuid)
        )
    }

    fn thinking_block(
        msg_id: &str,
        uuid: u8,
        parent: u8,
        timestamp: &str,
        thinking_duration_ms: i64,
        finished: bool,
    ) -> String {
        let stop_reason = if finished { "\"tool_use\"" } else { "null" };
        format!(
            r#"{{"parentUuid":"{}","type":"assistant","uuid":"{}","message":{{"id":"{msg_id}","model":"claude-opus-4-8","content":[{{"type":"thinking","thinking":""}}],"usage":{{"input_tokens":10,"output_tokens":900,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"stop_reason":{stop_reason}}},"thinkingDurationMs":{thinking_duration_ms},"apiBlockIndex":0,"timestamp":"{timestamp}","sessionId":"session-t"}}"#,
            chain_uuid(parent),
            chain_uuid(uuid)
        )
    }

    fn api_request_line(id: &str, timestamp: &str) -> String {
        format!(
            r#"{{"type":"api-request","sessionId":"session-t","id":"{id}","timestamp":"{timestamp}","querySource":"sdk","requestDigest":"digest-same"}}"#
        )
    }

    fn with_request_ref(block: String, request_id: &str) -> String {
        block.replacen('{', &format!(r#"{{"requestRef":"{request_id}","#), 1)
    }

    fn latency_of(db: &Database, msg_id: &str) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT latency_ms FROM proxy_request_logs WHERE request_id = ?1",
            [format!("session:{msg_id}")],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn first_token_of(db: &Database, msg_id: &str) -> Option<i64> {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT first_token_ms FROM proxy_request_logs WHERE request_id = ?1",
            [format!("session:{msg_id}")],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn byte_cursor(db: &Database, file: &Path) -> Option<i64> {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT last_byte_offset FROM session_log_sync WHERE file_path = ?1",
            [file.to_string_lossy().to_string()],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
        .flatten()
    }

    fn append_lines_and_bump_mtime(file: &Path, lines: &[String]) {
        let prev_mtime = fs::metadata(file)
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or_else(SystemTime::now);
        let mut content = fs::read(file).unwrap_or_default();
        content.extend_from_slice((lines.join("\n") + "\n").as_bytes());
        fs::write(file, &content).unwrap();
        let next_mtime = prev_mtime + std::time::Duration::from_secs(2);
        if let Ok(f) = fs::OpenOptions::new().write(true).open(file) {
            let _ = f.set_times(fs::FileTimes::new().set_modified(next_mtime));
        }
    }

    #[test]
    fn test_latency_starts_at_the_request_that_produced_the_reply() -> Result<(), AppError> {
        let db = Database::memory()?;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("session.jsonl");
        let lines = [
            // 第一次请求挂住 15 分钟后原样重发，重发的那次 5 秒出结果：耗时和首字只算重发那次
            chain_line("user", 1, None, "2026-06-07T13:00:00.000Z"),
            api_request_line("req-1", "2026-06-07T13:00:00.010Z"),
            api_request_line("req-2", "2026-06-07T13:15:00.000Z"),
            with_request_ref(
                thinking_block("msg_retry", 2, 1, "2026-06-07T13:15:04.000Z", 3_000, false),
                "req-2",
            ),
            with_request_ref(
                assistant_block("msg_retry", 3, 2, 1, "2026-06-07T13:15:05.000Z"),
                "req-2",
            ),
            // 没重发：起点取链上与请求发出时间较晚者
            chain_line("user", 4, Some(3), "2026-06-07T13:16:00.000Z"),
            api_request_line("req-3", "2026-06-07T13:16:00.020Z"),
            with_request_ref(
                assistant_block("msg_plain", 5, 4, 0, "2026-06-07T13:16:04.000Z"),
                "req-3",
            ),
            // requestRef 对不上，或指向比链上起点还早的请求：按链上起点算
            chain_line("user", 6, Some(5), "2026-06-07T13:17:00.000Z"),
            with_request_ref(
                assistant_block("msg_unknown_ref", 7, 6, 0, "2026-06-07T13:17:03.000Z"),
                "req-missing",
            ),
            chain_line("user", 8, Some(7), "2026-06-07T13:18:00.000Z"),
            with_request_ref(
                assistant_block("msg_stale_ref", 9, 8, 0, "2026-06-07T13:18:06.000Z"),
                "req-1",
            ),
        ];
        fs::write(&file, lines.join("\n") + "\n").unwrap();

        sync_single_file(&db, &file)?;
        assert_eq!(latency_of(&db, "msg_retry"), 5_000);
        assert_eq!(first_token_of(&db, "msg_retry"), Some(1_000));
        assert_eq!(latency_of(&db, "msg_plain"), 3_980);
        assert_eq!(latency_of(&db, "msg_unknown_ref"), 3_000);
        assert_eq!(latency_of(&db, "msg_stale_ref"), 6_000);
        Ok(())
    }

    #[test]
    fn test_resent_request_is_found_before_the_cursor() -> Result<(), AppError> {
        let db = Database::memory()?;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("session.jsonl");
        let before = [
            chain_line("user", 1, None, "2026-06-07T13:00:00.000Z"),
            api_request_line("req-1", "2026-06-07T13:00:00.010Z"),
            api_request_line("req-2", "2026-06-07T13:10:00.000Z"),
        ];
        fs::write(&file, before.join("\n") + "\n").unwrap();
        assert_eq!(sync_single_file(&db, &file)?.0, 0);

        append_lines_and_bump_mtime(
            &file,
            &[with_request_ref(
                assistant_block("msg_t", 2, 1, 0, "2026-06-07T13:10:07.000Z"),
                "req-2",
            )],
        );
        assert_eq!(sync_single_file(&db, &file)?.0, 1);
        assert_eq!(latency_of(&db, "msg_t"), 7_000);
        Ok(())
    }

    #[test]
    fn test_long_attachment_chain_has_same_timing_after_incremental_sync() -> Result<(), AppError> {
        let mut observed = Vec::new();
        for (attachment_kib, should_match) in
            [(250, true), (260, true), (350, true), (1_100, false)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("session.jsonl");
            let db = Database::memory()?;
            let whole_db = Database::memory()?;
            let pad = "x".repeat(attachment_kib * 1024 / 16);
            let unrelated = "x".repeat(32 * 1024);
            let mut prefix = vec![
                format!(r#"{{"type":"attachment","content":"{unrelated}"}}"#),
                chain_line("user", 1, None, "2026-11-23T22:53:48.882Z"),
            ];
            for uuid in 2..=17 {
                prefix.push(
                    chain_line(
                        "attachment",
                        uuid,
                        Some(uuid - 1),
                        "2026-11-23T22:53:48.900Z",
                    )
                    .replacen('{', &format!(r#"{{"content":"{pad}","#), 1),
                );
            }

            let msg_id = "msg_long";
            append_lines_and_bump_mtime(&file, &prefix);
            assert_eq!(sync_single_file(&db, &file)?.0, 0);
            assert_eq!(
                byte_cursor(&db, &file),
                Some(fs::metadata(&file).unwrap().len() as i64)
            );
            append_lines_and_bump_mtime(
                &file,
                &[
                    thinking_block(msg_id, 30, 17, "2026-11-23T23:05:11.452Z", 679_875, true),
                    assistant_block(msg_id, 31, 30, 1, "2026-11-23T23:05:12.673Z"),
                    assistant_block(msg_id, 32, 31, 2, "2026-11-23T23:05:13.102Z"),
                ],
            );
            assert_eq!(sync_single_file(&db, &file)?.0, 1);
            assert_eq!(sync_single_file(&whole_db, &file)?.0, 1);
            let incremental = (latency_of(&db, msg_id), first_token_of(&db, msg_id));
            let whole = (
                latency_of(&whole_db, msg_id),
                first_token_of(&whole_db, msg_id),
            );
            assert_eq!(whole, (684_220, Some(2_695)));
            let expected = if should_match { whole } else { (0, None) };
            observed.push((attachment_kib, incremental, expected));
        }
        assert!(
            observed
                .iter()
                .all(|(_, incremental, expected)| incremental == expected),
            "attachment KiB, incremental timings, expected timings: {observed:?}"
        );
        Ok(())
    }
}
