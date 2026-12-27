//! OpenCode 会话日志使用追踪
//!
//! 从 ~/.local/share/opencode/opencode.db (SQLite) 中提取精确 token 使用数据。
//!
//! ## 数据流
//! ```text
//! ~/.local/share/opencode/opencode.db
//!   → session 表获取所有会话
//!   → message 表获取 assistant 消息
//!   → 解析 data JSON 提取 tokens/cost/model
//!   → proxy_request_logs 表
//! ```

use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::opencode_config::get_opencode_db_path;
use crate::proxy::usage::calculator::CostCalculator;
use crate::proxy::usage::parser::TokenUsage;
use crate::services::session_usage::{
    load_sync_cursors, metadata_modified_nanos, update_sync_state, SessionSyncResult,
};
use crate::services::usage_stats::{
    find_model_pricing, has_recorded_request_id, should_skip_session_insert, DedupKey,
};
use rust_decimal::Decimal;
use std::collections::HashSet;
use std::fs;
use std::time::SystemTime;

/// OpenCode 数据库的存储布局。
///
/// V1 使用 `session` / `message` 表；V2（OpenCode 2.x）把会话数据迁移到
/// `session_v2` / `session_message`。迁移后继续运行 1.x 时，V1 也可能更新。
/// Adapted from farion1231/cc-switch ad22d45a (MIT).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeSchema {
    V1,
    V2,
    Mixed,
}

/// 两套完整的会话/消息表共存时同时读取，不能把残留 V2 表当作活跃版本。
fn detect_schema(conn: &rusqlite::Connection) -> Result<OpenCodeSchema, AppError> {
    if sqlite_table_exists(conn, "session_v2")? && sqlite_table_exists(conn, "session_message")? {
        if sqlite_table_exists(conn, "session")? && sqlite_table_exists(conn, "message")? {
            Ok(OpenCodeSchema::Mixed)
        } else {
            Ok(OpenCodeSchema::V2)
        }
    } else {
        Ok(OpenCodeSchema::V1)
    }
}

fn sqlite_table_exists(conn: &rusqlite::Connection, table: &str) -> Result<bool, AppError> {
    let exists: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )
        .map_err(|e| AppError::Database(format!("探测 OpenCode 表 {table} 失败: {e}")))?;
    Ok(exists != 0)
}

/// 从 opencode message.data JSON 中提取的 token 和费用数据
struct OpenCodeMessageData {
    input_tokens: u32,
    output_tokens: u32,
    reasoning_tokens: u32,
    cache_read_tokens: u32,
    cache_write_tokens: u32,
    cost: f64,
    model_id: String,
    timestamp_ms: i64,
    /// `time.completed - time.created`. opencode.db stores only the message's
    /// start and end, so the duration is known but the first token is not.
    latency_ms: i64,
}

struct OpenCodeMessageQueryResult {
    messages: Vec<(String, OpenCodeMessageData)>,
    has_incomplete_usage: bool,
}

#[derive(Clone, Copy, Default)]
struct MixedCutoff {
    v1_ms: i64,
    v2_ms: i64,
}

/// Only needed when repairing a future cutoff. A session cursor alone is not
/// enough: its V2 messages may have been imported while V1 was ignored. Look
/// for a V1-only message in the live log or the archived request IDs.
fn tracked_v1_session(
    db: &Database,
    source: &rusqlite::Connection,
    session_id: &str,
) -> Result<bool, AppError> {
    let mut query = source.prepare(
        "SELECT m.id FROM message m WHERE m.session_id = ?1 AND NOT EXISTS (
            SELECT 1 FROM session_message v WHERE v.session_id = m.session_id AND v.id = m.id
        )",
    )?;
    let mut rows = query.query([session_id])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let request_id = format!("opencode_session:{session_id}:{id}");
        let conn = db.conn_guard()?;
        if has_recorded_request_id(&conn, &request_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 同步 OpenCode 使用数据
pub fn sync_opencode_usage(db: &Database) -> Result<SessionSyncResult, AppError> {
    sync_opencode_usage_from_path(db, &get_opencode_db_path())
}

fn sync_opencode_usage_from_path(
    db: &Database,
    db_path: &std::path::Path,
) -> Result<SessionSyncResult, AppError> {
    if !db_path.exists() {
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

    let db_path_str = db_path.to_string_lossy().to_string();

    // 检查文件修改时间。
    // opencode 的数据库运行在 WAL 模式：新提交先落在 -wal 文件里，
    // 主库文件只有在 checkpoint 时才更新。因此必须同时考虑 -wal 的
    // mtime，否则会在 checkpoint 之前漏掉刚写入的会话。
    let metadata = fs::metadata(db_path)
        .map_err(|e| AppError::Config(format!("无法读取 opencode.db 元数据: {e}")))?;
    let mut file_modified = metadata_modified_nanos(&metadata);

    let wal_path = db_path.with_extension("db-wal");
    if let Ok(wal_meta) = fs::metadata(&wal_path) {
        file_modified = file_modified.max(metadata_modified_nanos(&wal_meta));
    }

    // 打开 opencode 的 SQLite 数据库（只读）
    let opencode_conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| AppError::Database(format!("无法打开 opencode.db: {e}")))?;
    let schema = detect_schema(&opencode_conn)?;
    let cursors = load_sync_cursors(db)?;
    let last_modified = cursors.get(&db_path_str).map_or(0, |c| c.last_modified);
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(i64::MAX);

    // Adapted from farion1231/cc-switch ad22d45a (MIT):
    // 混合布局只统计起点之后更新的消息（毫秒，与 time_updated 同单位）：
    // 不回填旧版本漏算的历史，也避免明细已汇总删除的旧消息被重新导入而重复计数。
    // 必须在 mtime 提前返回之前固定，确保首次识别时就记下起点。
    let mut repaired_cutoff = false;
    let cutoff_key = format!("{db_path_str}:mixed-v1-v2-since");
    let cutoff = if schema == OpenCodeSchema::Mixed {
        let saved = cursors.get(&cutoff_key);
        let mut v1_ms = saved.map_or(last_modified.max(0) / 1_000_000, |c| c.last_modified);
        // Prior versions read V2 when both schemas existed. After a clock
        // rollback we can recover V2 by request ID, but must not import an
        // entire previously ignored V1 archive. Pin its boundary to the last
        // trustworthy sync, or the corrected file timestamp if none exists.
        // On this special cursor offset 1 records that V2 uses ID dedup only.
        let mut recover_v2 = saved.is_some_and(|c| c.last_line_offset == 1);
        if v1_ms > now_ms {
            v1_ms = cursors
                .get(&db_path_str)
                .map(|c| c.last_synced_at.saturating_mul(1000))
                .filter(|time| *time > 0 && *time <= now_ms)
                .unwrap_or_else(|| (file_modified / 1_000_000).clamp(1, now_ms.max(1)));
            recover_v2 = true;
            repaired_cutoff = true;
        }
        if saved.is_none() && !repaired_cutoff {
            update_sync_state(db, &cutoff_key, v1_ms, 0)?;
        }
        MixedCutoff {
            v1_ms,
            v2_ms: if recover_v2 { 0 } else { v1_ms },
        }
    } else {
        MixedCutoff::default()
    };

    // A clock correction can put the saved file cursor in the future. Session
    // cursors still prevent reimport of rolled-up records (CC Switch 029a67b85f, MIT).
    if !repaired_cutoff && file_modified == last_modified {
        return Ok(SessionSyncResult {
            imported: 0,
            skipped: 0,
            files_scanned: 1,
            suspected_duplicates: 0,
            deferred_files: 0,
            skipped_lines: 0,
            errors: vec![],
        });
    }

    let mut result = SessionSyncResult {
        imported: 0,
        skipped: 0,
        files_scanned: 1,
        suspected_duplicates: 0,
        deferred_files: 0,
        skipped_lines: 0,
        errors: vec![],
    };
    let mut has_sync_errors = false;
    let mut has_incomplete_sessions = false;

    // 查询所有会话
    let sessions = query_sessions(&opencode_conn, schema)?;

    for (session_id, time_updated, message_count) in &sessions {
        // 检查会话是否需要重新同步
        let sync_key = format!("{db_path_str}:{session_id}");
        let previous = cursors.get(&sync_key);
        let sess_last_modified = previous.map_or(0, |c| c.last_modified);
        // A pre-correction message can still hold the session's MAX(time_updated).
        // The row count uses the offset slot, unused by this SQLite reader until now.
        // Older versions left the count at zero. Revisit those sessions once
        // to establish the count, including appends below the old maximum.
        let appended = previous.is_some_and(|c| *message_count > c.last_line_offset);
        if *time_updated <= cutoff.v1_ms.min(cutoff.v2_ms)
            || (!appended && sess_last_modified <= now_ms && *time_updated <= sess_last_modified)
        {
            continue; // 会话未更新（或混合布局下起点之后未更新），跳过
        }

        let mut session_had_error = false;

        // 查询该会话的所有 assistant 消息
        let mut session_has_incomplete_usage = false;
        // A tracked V1 session can have new rows predating the corrected file
        // mtime. Rescan it by ID for this repair only. Keep the archive guard
        // for untracked sessions, even if their V2 counterpart has a cursor.
        let mut session_cutoff = cutoff;
        if repaired_cutoff
            && previous.is_some()
            && tracked_v1_session(db, &opencode_conn, session_id)?
        {
            session_cutoff.v1_ms = 0;
        }
        match query_assistant_messages(&opencode_conn, schema, session_id, session_cutoff) {
            Ok(query_result) => {
                session_has_incomplete_usage = query_result.has_incomplete_usage;
                for (message_id, msg_data) in &query_result.messages {
                    let request_id = format!("opencode_session:{session_id}:{message_id}");

                    match insert_opencode_message(db, &request_id, msg_data, session_id) {
                        Ok(true) => result.imported += 1,
                        Ok(false) => result.skipped += 1,
                        Err(e) => {
                            let msg = format!("OpenCode 消息插入失败 {request_id}: {e}");
                            log::warn!("[OPENCODE-SYNC] {msg}");
                            result.errors.push(msg);
                            result.skipped += 1;
                            session_had_error = true;
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!("OpenCode 会话消息查询失败 {session_id}: {e}");
                log::warn!("[OPENCODE-SYNC] {msg}");
                result.errors.push(msg);
                session_had_error = true;
            }
        }

        if session_had_error {
            has_sync_errors = true;
            continue;
        }

        if session_has_incomplete_usage {
            has_incomplete_sessions = true;
            continue;
        }

        // 更新会话级同步状态。失败时不要推进文件级状态，确保下次可重试。
        if let Err(e) = update_sync_state(db, &sync_key, *time_updated, *message_count) {
            let msg = format!("OpenCode 会话同步状态更新失败 {session_id}: {e}");
            log::warn!("[OPENCODE-SYNC] {msg}");
            result.errors.push(msg);
            has_sync_errors = true;
        }
    }

    // 仅在本轮完全成功且没有未完成用量记录时推进文件级状态；否则保留下次重试入口。
    if !has_sync_errors && !has_incomplete_sessions {
        // Leave the future marker in place until even partially written rows
        // have settled, so a failed recovery can safely retry by request ID.
        if repaired_cutoff {
            update_sync_state(db, &cutoff_key, cutoff.v1_ms, 1)?;
        }
        update_sync_state(db, &db_path_str, file_modified, 0)?;
    }

    if result.imported > 0 {
        log::info!(
            "[OPENCODE-SYNC] 同步完成: 导入 {} 条, 跳过 {} 条, 扫描 {} 个会话",
            result.imported,
            result.skipped,
            sessions.len()
        );
    }

    Ok(result)
}

/// 查询所有会话的 (id, sync_watermark, message_count)
/// Adapted from farion1231/cc-switch ad22d45a (MIT).
fn query_sessions(
    conn: &rusqlite::Connection,
    schema: OpenCodeSchema,
) -> Result<Vec<(String, i64, i64)>, AppError> {
    let tables: &[(&str, &str)] = match schema {
        OpenCodeSchema::V1 => &[("session", "message")],
        OpenCodeSchema::V2 => &[("session_v2", "session_message")],
        OpenCodeSchema::Mixed => &[("session_v2", "session_message"), ("session", "message")],
    };
    let queries = tables
        .iter()
        .map(|(sessions_table, messages_table)| {
            format!(
                "SELECT s.id,
                 MAX(s.time_updated, COALESCE(MAX(m.time_updated), s.time_updated)) AS sync_watermark,
                 COUNT(m.id) AS message_count
          FROM {sessions_table} s
          LEFT JOIN {messages_table} m ON m.session_id = s.id
          GROUP BY s.id"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let sql = format!(
        "SELECT id, MAX(sync_watermark) AS sync_watermark, SUM(message_count) FROM ({queries})
         GROUP BY id ORDER BY sync_watermark, id"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| AppError::Database(format!("准备会话查询失败: {e}")))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| AppError::Database(format!("查询会话失败: {e}")))?;

    let mut sessions = Vec::new();
    for row in rows {
        sessions.push(row.map_err(|e| AppError::Database(format!("读取会话行失败: {e}")))?);
    }

    Ok(sessions)
}

/// 查询某会话的已完成计费消息（V1: assistant，V2: assistant + compaction），
/// 并标记是否还有未完成 usage 消息。
/// Adapted from farion1231/cc-switch ad22d45a (MIT).
fn query_assistant_messages(
    conn: &rusqlite::Connection,
    schema: OpenCodeSchema,
    session_id: &str,
    cutoff: MixedCutoff,
) -> Result<OpenCodeMessageQueryResult, AppError> {
    let sql = match schema {
        OpenCodeSchema::V1 => {
            "SELECT id, data, NULL AS type FROM message \
             WHERE session_id = ?1 ORDER BY time_created"
        }
        OpenCodeSchema::V2 => {
            "SELECT id, data, type FROM session_message \
             WHERE session_id = ?1 AND type IN ('assistant', 'compaction') \
             ORDER BY time_created"
        }
        OpenCodeSchema::Mixed => {
            "SELECT id, data, type FROM (
                 SELECT id, data, type, time_updated, 0 AS layout_priority
                 FROM session_message
                 WHERE session_id = ?1 AND type IN ('assistant', 'compaction')
                   AND time_updated > ?3
                 UNION ALL
                 SELECT id, data, NULL AS type, time_updated, 1 AS layout_priority
                 FROM message WHERE session_id = ?1 AND time_updated > ?2
             ) ORDER BY time_updated DESC, layout_priority, id"
        }
    };
    let params: &[&dyn rusqlite::ToSql] = match schema {
        OpenCodeSchema::Mixed => &[&session_id, &cutoff.v1_ms, &cutoff.v2_ms],
        OpenCodeSchema::V1 | OpenCodeSchema::V2 => &[&session_id],
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| AppError::Database(format!("准备消息查询失败: {e}")))?;

    let rows = stmt
        .query_map(params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| AppError::Database(format!("查询消息失败: {e}")))?;

    let mut messages = Vec::new();
    let mut has_incomplete_usage = false;
    let mut seen = HashSet::new();
    for row in rows {
        let (message_id, data_json, message_type) =
            row.map_err(|e| AppError::Database(format!("读取消息行失败: {e}")))?;
        if !seen.insert(message_id.clone()) {
            continue;
        }

        let value: serde_json::Value = match serde_json::from_str(&data_json) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // V2 的 assistant 消息没有 role 字段（由 `type` 列标识），
        // V1 消息仍按 data.role 过滤。
        if message_type.is_none() && value.get("role").and_then(|r| r.as_str()) != Some("assistant")
        {
            continue;
        }

        // 必须有 tokens 字段
        if value.get("tokens").is_none() {
            continue;
        }

        // 跳过未完成的消息：进行中只有半截 token，且因 INSERT OR IGNORE 无法回填。
        // V2 compaction 行用 status='completed'/'failed'（或 time.completed）表示终态。
        let is_completed = if message_type.as_deref() == Some("compaction") {
            value
                .get("status")
                .and_then(|s| s.as_str())
                .is_some_and(|s| matches!(s, "completed" | "failed"))
                || value.get("time").and_then(|t| t.get("completed")).is_some()
        } else {
            value.get("time").and_then(|t| t.get("completed")).is_some()
        };
        if !is_completed {
            has_incomplete_usage = true;
            continue;
        }

        if let Some(msg_data) = parse_message_data(&value) {
            messages.push((message_id, msg_data));
        }
    }

    Ok(OpenCodeMessageQueryResult {
        messages,
        has_incomplete_usage,
    })
}

/// 解析 opencode message.data JSON 为结构化数据
fn parse_message_data(value: &serde_json::Value) -> Option<OpenCodeMessageData> {
    let tokens = value.get("tokens")?;

    let input_tokens = tokens.get("input").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let output_tokens = tokens.get("output").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let reasoning_tokens = tokens
        .get("reasoning")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let cache_obj = tokens.get("cache");
    let cache_read_tokens = cache_obj
        .and_then(|c| c.get("read"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cache_write_tokens = cache_obj
        .and_then(|c| c.get("write"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    // 跳过全零 token 的消息
    if input_tokens == 0
        && output_tokens == 0
        && reasoning_tokens == 0
        && cache_read_tokens == 0
        && cache_write_tokens == 0
    {
        return None;
    }

    let cost = value.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);

    let model_id = value
        .get("modelID")
        .or_else(|| value.pointer("/model/id"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let timestamp_ms = value
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    // A missing start (timestamp_ms falls back to 0, which would turn the
    // difference into an epoch value), a missing end or a clock running
    // backwards leaves the duration unknown (0, shown as "—").
    // Adapted from farion1231/cc-switch 81bc1bce
    let latency_ms = match value
        .get("time")
        .and_then(|t| t.get("completed"))
        .and_then(|v| v.as_i64())
    {
        Some(completed) if timestamp_ms > 0 && completed > timestamp_ms => completed - timestamp_ms,
        _ => 0,
    };

    Some(OpenCodeMessageData {
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost,
        model_id,
        timestamp_ms,
        latency_ms,
    })
}

/// 插入单条 OpenCode 消息记录到 proxy_request_logs
fn insert_opencode_message(
    db: &Database,
    request_id: &str,
    msg: &OpenCodeMessageData,
    session_id: &str,
) -> Result<bool, AppError> {
    let conn = lock_conn!(db.conn);

    let created_at = if msg.timestamp_ms > 0 {
        msg.timestamp_ms / 1000
    } else {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    };

    // OpenCode 使用 Anthropic 风格：input 是新鲜输入，cache 单独计
    // output 包含 reasoning tokens（按输出计费）
    let output_with_reasoning = msg.output_tokens.saturating_add(msg.reasoning_tokens);

    let dedup_key = DedupKey {
        session_id: Some(session_id),
        app_type: "opencode",
        model: &msg.model_id,
        input_tokens: msg.input_tokens,
        output_tokens: output_with_reasoning,
        cache_read_tokens: msg.cache_read_tokens,
        cache_creation_tokens: msg.cache_write_tokens,
        created_at,
    };
    if should_skip_session_insert(&conn, request_id, &dedup_key)? {
        return Ok(false);
    }

    // 如果 opencode 已经提供了费用，直接使用；否则从模型定价计算
    let (input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost) =
        if msg.cost > 0.0 {
            // opencode 已计算费用，直接使用
            // 简化处理：全部放入 total_cost（opencode 的 cost 是聚合值，无法精确拆分）
            (
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                msg.cost.to_string(),
            )
        } else {
            // opencode 费用为 0（如免费模型），尝试用 cc-switch 自带的模型定价计算
            let usage = TokenUsage {
                input_tokens: msg.input_tokens,
                output_tokens: output_with_reasoning,
                cache_read_tokens: msg.cache_read_tokens,
                cache_creation_tokens: msg.cache_write_tokens,
                cache_creation_1h_tokens: 0,
                model: Some(msg.model_id.clone()),
                message_id: None,
            };

            match find_model_pricing(&conn, &msg.model_id) {
                Some(pricing) => {
                    let cost = CostCalculator::calculate_for_app(
                        "opencode",
                        &usage,
                        &pricing,
                        Decimal::from(1),
                    );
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
            }
        };

    let inserted_rows = conn.execute(
        "INSERT OR IGNORE INTO proxy_request_logs (
            request_id, provider_id, app_type, model, request_model,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
            latency_ms, first_token_ms, status_code, error_message, session_id,
            provider_type, is_streaming, cost_multiplier, created_at, data_source
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
        rusqlite::params![
            request_id,
            "_opencode_session",   // provider_id
            "opencode",            // app_type
            msg.model_id,
            msg.model_id,          // request_model = model
            msg.input_tokens,
            output_with_reasoning,
            msg.cache_read_tokens,
            msg.cache_write_tokens,
            input_cost,
            output_cost,
            cache_read_cost,
            cache_creation_cost,
            total_cost,
            msg.latency_ms,
            // opencode.db has no first-token time to backfill from.
            Option::<i64>::None,   // first_token_ms
            200i64,                // status_code
            Option::<String>::None,// error_message
            Some(session_id.to_string()),
            Some("opencode_session"), // provider_type
            1i64,                  // is_streaming
            "1.0",                 // cost_multiplier
            created_at,
            "opencode_session",    // data_source
        ],
    )
    .map_err(|e| AppError::Database(format!("插入 OpenCode 会话日志失败: {e}")))?;

    Ok(inserted_rows > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_message_data_full() {
        let json: serde_json::Value = serde_json::json!({
            "role": "assistant",
            "cost": 0.0023113,
            "tokens": {
                "total": 56554,
                "input": 3272,
                "output": 383,
                "reasoning": 419,
                "cache": {
                    "write": 0,
                    "read": 52480
                }
            },
            "modelID": "deepseek-v4-pro",
            "providerID": "deepseek",
            "time": {
                "created": 1779755333700i64,
                "completed": 1779755350639i64
            }
        });
        let data = parse_message_data(&json).unwrap();
        assert_eq!(data.input_tokens, 3272);
        assert_eq!(data.output_tokens, 383);
        assert_eq!(data.reasoning_tokens, 419);
        assert_eq!(data.cache_read_tokens, 52480);
        assert_eq!(data.cache_write_tokens, 0);
        assert!((data.cost - 0.0023113).abs() < 1e-10);
        assert_eq!(data.model_id, "deepseek-v4-pro");
        assert_eq!(data.timestamp_ms, 1779755333700);
        assert_eq!(data.latency_ms, 1779755350639 - 1779755333700);
    }

    // Adapted from farion1231/cc-switch 81bc1bce
    #[test]
    fn test_parse_message_data_latency_fallbacks() {
        // No time.completed: duration unknown.
        let no_completed = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 1000, "output": 200 },
            "modelID": "m",
            "time": { "created": 1000i64 }
        });
        assert_eq!(parse_message_data(&no_completed).unwrap().latency_ms, 0);

        // completed before created: never negative.
        let backwards = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 1000, "output": 200 },
            "modelID": "m",
            "time": { "created": 2000i64, "completed": 1000i64 }
        });
        assert_eq!(parse_message_data(&backwards).unwrap().latency_ms, 0);

        // completed without created: not an epoch-sized duration.
        let no_created = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 1000, "output": 200 },
            "modelID": "m",
            "time": { "completed": 1779755350639i64 }
        });
        let data = parse_message_data(&no_created).unwrap();
        assert_eq!(data.timestamp_ms, 0);
        assert_eq!(data.latency_ms, 0);
    }

    #[test]
    fn test_parse_message_data_missing_cache() {
        let json: serde_json::Value = serde_json::json!({
            "role": "assistant",
            "cost": 0.0,
            "tokens": {
                "input": 1000,
                "output": 200
            },
            "modelID": "mimo-v2.5-pro",
            "time": { "created": 1779755333700i64 }
        });
        let data = parse_message_data(&json).unwrap();
        assert_eq!(data.input_tokens, 1000);
        assert_eq!(data.output_tokens, 200);
        assert_eq!(data.reasoning_tokens, 0);
        assert_eq!(data.cache_read_tokens, 0);
        assert_eq!(data.cache_write_tokens, 0);
    }

    #[test]
    fn test_parse_message_data_skips_zero_tokens() {
        let json: serde_json::Value = serde_json::json!({
            "role": "assistant",
            "tokens": {
                "input": 0,
                "output": 0,
                "reasoning": 0,
                "cache": { "read": 0, "write": 0 }
            },
            "modelID": "test"
        });
        assert!(parse_message_data(&json).is_none());
    }

    #[test]
    fn test_parse_message_data_ignores_role() {
        // parse_message_data does not filter by role; that's the caller's job
        let json: serde_json::Value = serde_json::json!({
            "role": "user",
            "tokens": { "input": 100, "output": 0 }
        });
        let data = parse_message_data(&json).unwrap();
        assert_eq!(data.input_tokens, 100);
    }

    #[test]
    fn test_query_assistant_messages_skips_incomplete() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);",
        )
        .unwrap();

        let done = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 1000, "output": 200 },
            "modelID": "m",
            "time": { "created": 1, "completed": 2 }
        })
        .to_string();
        let in_progress = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 500, "output": 0 },
            "modelID": "m",
            "time": { "created": 3 }
        })
        .to_string();

        conn.execute(
            "INSERT INTO message VALUES ('done', 's1', 1, ?1), ('wip', 's1', 2, ?2)",
            rusqlite::params![done, in_progress],
        )
        .unwrap();

        let result =
            query_assistant_messages(&conn, OpenCodeSchema::V1, "s1", MixedCutoff::default())
                .unwrap();
        // 只返回已完成（带 time.completed）的消息，半截的被跳过
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].0, "done");
        assert!(result.has_incomplete_usage);
    }

    #[test]
    fn test_query_sessions_uses_message_update_watermark() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT, time_updated INTEGER);
             CREATE TABLE message (
                 id TEXT,
                 session_id TEXT,
                 time_created INTEGER,
                 time_updated INTEGER,
                 data TEXT
             );
             INSERT INTO session VALUES ('s1', 100);
             INSERT INTO message VALUES ('m1', 's1', 90, 200, '{}');",
        )
        .unwrap();

        let sessions = query_sessions(&conn, OpenCodeSchema::V1).unwrap();
        assert_eq!(sessions, vec![("s1".to_string(), 200, 1)]);
    }

    fn mixed_database() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE message (
                 id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT
             );
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE session_message (
                 id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT
             );",
        )
        .unwrap();
        conn
    }

    fn usage_message(input: u32, completed: bool) -> String {
        let mut value = serde_json::json!({
            "role": "assistant", "modelID": "test-model", "cost": 0.01,
            "tokens": { "input": input, "output": 10 },
            "time": { "created": 1000 }
        });
        if completed {
            value["time"]["completed"] = serde_json::json!(2000);
        }
        value.to_string()
    }

    #[test]
    fn test_detect_schema_handles_v1_v2_and_mixed() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE session (id TEXT); CREATE TABLE message (id TEXT);")
            .unwrap();
        assert_eq!(detect_schema(&conn).unwrap(), OpenCodeSchema::V1);
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT); CREATE TABLE session_message (id TEXT);",
        )
        .unwrap();
        assert_eq!(detect_schema(&conn).unwrap(), OpenCodeSchema::Mixed);
        conn.execute_batch("DROP TABLE session; DROP TABLE message;")
            .unwrap();
        assert_eq!(detect_schema(&conn).unwrap(), OpenCodeSchema::V2);
    }

    #[test]
    fn test_mixed_messages_prefer_latest_and_handle_v2_compaction() {
        let conn = mixed_database();
        conn.execute(
            "INSERT INTO message VALUES ('shared', 's1', 100, 400, ?1), ('v1-only', 's1', 100, 500, ?1)",
            [usage_message(20, true)],
        )
        .unwrap();
        let compaction = serde_json::json!({
            "status": "completed", "tokens": {"input": 50, "output": 5},
            "model": {"id": "test-model"}, "time": {"created": 100}
        });
        conn.execute(
            "INSERT INTO session_message VALUES
                 ('shared', 's1', 'assistant', 100, 200, ?1),
                 ('c1', 's1', 'compaction', 100, 300, ?2)",
            rusqlite::params![usage_message(30, false), compaction.to_string()],
        )
        .unwrap();

        let result = query_assistant_messages(
            &conn,
            detect_schema(&conn).unwrap(),
            "s1",
            MixedCutoff::default(),
        )
        .unwrap();
        let by_id: std::collections::BTreeMap<_, _> = result
            .messages
            .iter()
            .map(|(id, data)| (id.as_str(), data.input_tokens))
            .collect();
        assert_eq!(by_id.len(), 3);
        assert_eq!(by_id["shared"], 20);
        assert_eq!(by_id["v1-only"], 20);
        assert_eq!(by_id["c1"], 50);
        assert!(!result.has_incomplete_usage);
    }

    #[test]
    fn clock_correction_resumes_new_sessions_without_reimporting_pruned_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let source = rusqlite::Connection::open(&path).unwrap();
        source
            .execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE session_message (
                 id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT
             );",
            )
            .unwrap();
        let add =
            |id: &str, updated: i64| {
                source
                    .execute(
                        "INSERT INTO session_v2 VALUES (?1, ?2)",
                        rusqlite::params![id, updated],
                    )
                    .unwrap();
                source.execute(
                "INSERT INTO session_message VALUES ('m-' || ?1, ?1, 'assistant', 100, ?2, ?3)",
                rusqlite::params![id, updated, usage_message(20, true)]
            ).unwrap();
            };
        let db = Database::memory().unwrap();
        add("old", 2000);
        assert_eq!(
            sync_opencode_usage_from_path(&db, &path).unwrap().imported,
            1
        );
        assert_eq!(db.rollup_and_prune(1).unwrap(), 1);
        update_sync_state(&db, &path.to_string_lossy(), i64::MAX, 0).unwrap();
        add("new", 1000);
        let result = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.imported, 1);
        let id: String = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT request_id FROM proxy_request_logs", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(id, "opencode_session:new:m-new");
        assert_eq!(
            sync_opencode_usage_from_path(&db, &path).unwrap().imported,
            0
        );

        source
            .execute(
                "INSERT INTO session_message VALUES ('after', 'old', 'assistant', 100, 1500, ?1)",
                [usage_message(30, true)],
            )
            .unwrap();
        update_sync_state(&db, &path.to_string_lossy(), i64::MAX, 0).unwrap();
        let same_session = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert!(same_session.errors.is_empty());
        assert_eq!(same_session.imported, 1);

        // Older installations have no per-session row count. Even when the
        // clock has caught up and MAX(time_updated) stays at 2000, initialize it.
        let base = path.to_string_lossy();
        let old_session = format!("{base}:old");
        update_sync_state(&db, &old_session, 2000, 0).unwrap();
        source
            .execute(
                "INSERT INTO session_message VALUES ('legacy', 'old', 'assistant', 100, 1600, ?1)",
                [usage_message(40, true)],
            )
            .unwrap();
        update_sync_state(&db, &base, i64::MAX, 0).unwrap();
        let upgraded = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert!(upgraded.errors.is_empty());
        assert_eq!(upgraded.imported, 1);
        assert_eq!(
            load_sync_cursors(&db).unwrap()[&old_session].last_line_offset,
            3
        );
    }

    #[test]
    fn mixed_clock_recovery_preserves_legacy_boundary_and_accepts_new_usage() {
        // Introduce the V1 layout only after the clock correction. Both a newly
        // computed cutoff and an already-persisted future cutoff must recover.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let source = rusqlite::Connection::open(&path).unwrap();
        let db = Database::memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE session_message (
                 id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT
             );
             CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE message (
                 id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT
             );
             INSERT INTO session VALUES ('archive', 500);",
            )
            .unwrap();
        source
            .execute(
                "INSERT INTO message VALUES ('historical', 'archive', 100, 500, ?1)",
                [usage_message(10, true)],
            )
            .unwrap();
        let base = path.to_string_lossy();
        let cutoff = format!("{base}:mixed-v1-v2-since");
        for (id, key) in [("mixed", base.as_ref()), ("pinned", cutoff.as_str())] {
            update_sync_state(&db, key, i64::MAX, 0).unwrap();
            source
                .execute("INSERT INTO session_v2 VALUES (?1, 1100)", [id])
                .unwrap();
            source.execute(
                "INSERT INTO session_message VALUES ('m-' || ?1, ?1, 'assistant', 100, 1100, ?2)",
                rusqlite::params![id, usage_message(20, true)],
            ).unwrap();
            let recovered = sync_opencode_usage_from_path(&db, &path).unwrap();
            assert!(recovered.errors.is_empty());
            assert_eq!(recovered.imported, 1);
            assert!(load_sync_cursors(&db).unwrap()[&cutoff].last_modified > 500);
            assert_eq!(
                sync_opencode_usage_from_path(&db, &path).unwrap().imported,
                0
            );
        }
        let boundary = load_sync_cursors(&db).unwrap()[&cutoff].last_modified;
        // A V1 client can still append to an archived session. Keep its new
        // message while filtering the older one even on a later scan.
        source
            .execute(
                "INSERT INTO message VALUES ('later', 'archive', 100, ?1, ?2)",
                rusqlite::params![boundary + 1, usage_message(30, true)],
            )
            .unwrap();
        update_sync_state(&db, &base, 1, 0).unwrap();
        let appended = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert!(appended.errors.is_empty());
        assert_eq!(appended.imported, 1);
        let ids = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT GROUP_CONCAT(request_id) FROM proxy_request_logs",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        assert!(ids.contains("opencode_session:archive:later"));
        assert!(!ids.contains("historical"));
    }

    #[test]
    fn mixed_recovery_reads_v1_appends_before_first_scan_but_skips_untracked_archive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let source = rusqlite::Connection::open(&path).unwrap();
        let db = Database::memory().unwrap();
        let base = path.to_string_lossy();
        source
            .execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE message (
                id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                time_updated INTEGER, data TEXT
             );
             INSERT INTO session VALUES ('active', 2000);",
            )
            .unwrap();
        source
            .execute(
                "INSERT INTO message VALUES ('prior', 'active', 100, 2000, ?1)",
                [usage_message(20, true)],
            )
            .unwrap();
        assert_eq!(
            sync_opencode_usage_from_path(&db, &path).unwrap().imported,
            1
        );
        assert_eq!(db.rollup_and_prune(1).unwrap(), 1);
        db.conn.lock().unwrap().execute(
            "UPDATE session_log_sync SET last_modified = ?1, last_synced_at = ?1 WHERE file_path = ?2",
            rusqlite::params![i64::MAX, base.as_ref()],
        ).unwrap();
        source
            .execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE session_message (
                id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                time_created INTEGER, time_updated INTEGER, data TEXT
             );
             INSERT INTO session VALUES ('archive', 500);",
            )
            .unwrap();
        source
            .execute(
                "INSERT INTO message VALUES ('after', 'active', 100, 1500, ?1),
                                        ('historical', 'archive', 100, 500, ?2)",
                rusqlite::params![usage_message(30, false), usage_message(10, true)],
            )
            .unwrap();
        // Keep recovery pending while the appended row is still streaming.
        assert_eq!(
            sync_opencode_usage_from_path(&db, &path).unwrap().imported,
            0
        );
        source
            .execute(
                "UPDATE message SET data = ?1 WHERE id = 'after'",
                [usage_message(30, true)],
            )
            .unwrap();
        let result = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.imported, 1);
        let id: String = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT request_id FROM proxy_request_logs", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(id, "opencode_session:active:after");
        assert_eq!(
            sync_opencode_usage_from_path(&db, &path).unwrap().imported,
            0
        );
    }

    #[test]
    fn test_mixed_sync_respects_pinned_cutoff_after_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        {
            let source = rusqlite::Connection::open(&path).unwrap();
            source
                .execute_batch(
                    "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
                     CREATE TABLE message (
                         id TEXT PRIMARY KEY, session_id TEXT,
                         time_created INTEGER, time_updated INTEGER, data TEXT
                     );
                     CREATE TABLE session_v2 (id TEXT PRIMARY KEY, time_updated INTEGER);
                     CREATE TABLE session_message (
                         id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                         time_created INTEGER, time_updated INTEGER, data TEXT
                     );
                     INSERT INTO session VALUES ('v1-old', 1699999000000);
                     INSERT INTO session_v2 VALUES ('v2', 1700000001000);",
                )
                .unwrap();
            source
                .execute(
                    "INSERT INTO message VALUES ('missed', 'v1-old', 100, 1699999000000, ?1)",
                    [usage_message(20, true)],
                )
                .unwrap();
            source
                .execute(
                    "INSERT INTO session_message VALUES ('between', 'v2', 'assistant', 100, 1700000001000, ?1)",
                    [usage_message(20, true)],
                )
                .unwrap();
        }

        let db = Database::memory().unwrap();
        let base = path.to_string_lossy();
        update_sync_state(&db, &base, 1_700_000_000_000_000_000, 0).unwrap();

        let result = sync_opencode_usage_from_path(&db, &path).unwrap();
        assert_eq!(result.imported, 1);
        assert!(result.errors.is_empty());
    }
}
