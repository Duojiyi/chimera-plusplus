//! MCode stores some advisor charges only in completed tool results.
//! Adapted from farion1231/cc-switch 8ef5da9a4a55 (MIT).
use super::{save_watermark, HistoryModels};
use crate::database::Database;
use crate::error::AppError;
use crate::proxy::usage::parser::TokenUsage;
use crate::services::{
    session_usage::{cost_columns, SessionSyncResult},
    sql_helpers::INPUT_TOKEN_SEMANTICS_FRESH,
    usage_stats::{find_model_pricing, has_recorded_request_id},
};
use rusqlite::{params, Connection, OptionalExtension, Statement, Transaction};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{hash_map::Entry, HashMap, HashSet, VecDeque};

const SETTLE_MS: i64 = 120_000;
const LOOKBACK_MS: i64 = 600_000;
const FORWARD_MS: i64 = 60_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    model_id: String,
    provider_id: Option<String>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read_tokens: Option<u32>,
    cache_write_tokens: Option<u32>,
    duration_ms: Option<f64>,
}

struct Charge {
    request_id: String,
    session_id: String,
    created_ms: i64,
    details: Details,
    usage: TokenUsage,
}

// An unpaired receipt stores an indexed fingerprint, fixed-width end time
// and optional provider. A paired receipt stores the exact native request ID.
// The two states survive pruning and use the existing local-only receipt table.
fn receipt_prefix(session: &str, model: &str, usage: &TokenUsage) -> String {
    let identity = serde_json::json!([
        session,
        model,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_creation_tokens
    ]);
    format!("{identity}:")
}

pub(super) fn native_is_paired(tx: &Transaction<'_>, request_id: &str) -> Result<bool, AppError> {
    Ok(tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM session_usage_dedup
         WHERE data_source='mcode_advisor' AND semantic_id=?1 AND has_entry_id=1)",
        )?
        .query_row([request_id], |row| row.get(0))?)
}

/// Match a batch in either direction. An unqualified model can have multiple
/// providers. When a later row needs a specific one, use an augmenting path
/// to move the earlier row to another eligible match, without reusing any ID.
pub(super) fn pair_batch(choices: &[Vec<String>]) -> Vec<Option<&str>> {
    let mut selected = vec![None; choices.len()];
    let mut owners = HashMap::<&str, usize>::new();
    for (start, candidates) in choices.iter().enumerate() {
        if candidates.is_empty() {
            continue;
        }
        let mut queue = VecDeque::from([start]);
        let mut parent = HashMap::<&str, usize>::new();
        'search: while let Some(index) = queue.pop_front() {
            for candidate in &choices[index] {
                let key = candidate.as_str();
                let Entry::Vacant(entry) = parent.entry(key) else {
                    continue;
                };
                entry.insert(index);
                if let Some(&owner) = owners.get(key) {
                    queue.push_back(owner);
                    continue;
                }
                let mut free = key;
                loop {
                    let row = parent[free];
                    owners.insert(free, row);
                    let Some(previous) = selected[row].replace(free) else {
                        break 'search;
                    };
                    free = previous;
                }
            }
        }
    }
    selected
}

/// Native usage can arrive after the advisor result, even after rollup.
pub(super) fn late_candidates(
    tx: &Transaction<'_>,
    session: &str,
    usage: &TokenUsage,
    native_model: Option<&str>,
    ts: i64,
) -> Result<Vec<String>, AppError> {
    let model = usage.model.as_deref().unwrap_or_default();
    let provider = native_model
        .and_then(|raw| raw.split_once('/'))
        .map(|(id, _)| id);
    let mut matched = pending_calls(tx, session, model, usage, provider, ts)?;
    // The source can also use a model namespace without a provider prefix.
    // Accept the same literal form as native_candidates in either arrival order.
    if let Some(raw) = native_model.filter(|raw| *raw != model) {
        matched.extend(pending_calls(tx, session, raw, usage, None, ts)?);
    }
    Ok(matched)
}

pub(super) fn bind_native(
    tx: &Transaction<'_>,
    request_id: &str,
    id: &str,
    cost: Option<f64>,
) -> Result<(), AppError> {
    if let Some(actual) = cost {
        reconcile_cost(tx, id, actual)?;
    }
    tx.execute(
        "UPDATE session_usage_dedup SET semantic_id=?1, has_entry_id=1
         WHERE data_source='mcode_advisor' AND request_id=?2 AND has_entry_id=0",
        params![request_id, id],
    )?;
    Ok(())
}

fn pending_calls(
    tx: &Transaction<'_>,
    session: &str,
    model: &str,
    usage: &TokenUsage,
    provider: Option<&str>,
    ts: i64,
) -> Result<Vec<String>, AppError> {
    let prefix = receipt_prefix(session, model, usage);
    let start = ts.saturating_sub(FORWARD_MS).max(0);
    let end = ts.saturating_add(LOOKBACK_MS + 1);
    let mut query = tx.prepare_cached(
        "SELECT request_id, semantic_id FROM session_usage_dedup
         WHERE data_source='mcode_advisor' AND has_entry_id=0
         AND semantic_id >= ?1 AND semantic_id < ?2 ORDER BY semantic_id, request_id",
    )?;
    let mut rows = query.query(params![
        format!("{prefix}{start:019}:"),
        format!("{prefix}{end:019}:")
    ])?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        let receipt: String = row.get(1)?;
        let Some((_, recorded_provider)) = receipt
            .strip_prefix(&prefix)
            .and_then(|key| key.split_once(':'))
        else {
            continue;
        };
        if !recorded_provider.is_empty() && provider.is_some_and(|id| id != recorded_provider) {
            continue;
        }
        matches.push(row.get(0)?);
    }
    Ok(matches)
}

fn reconcile_cost(tx: &Transaction<'_>, id: &str, actual: f64) -> Result<(), AppError> {
    let updated = tx.execute(
        "UPDATE proxy_request_logs SET total_cost_usd=?2, input_cost_usd='0', cost_multiplier=?3,
         output_cost_usd='0', cache_read_cost_usd='0', cache_creation_cost_usd='0'
         WHERE request_id=?1 AND data_source='mcode_advisor'",
        params![
            id,
            actual.to_string(),
            if actual == 0.0 { "0" } else { "1" }
        ],
    )?;
    if updated == 0 {
        // Reconcile exactly once, using the actual amount at prune time.
        // Never infer a single request's old cost from an aggregate.
        tx.execute(
            "UPDATE usage_daily_rollups AS r
             SET total_cost_usd=CAST(MAX(0.0, CAST(r.total_cost_usd AS REAL)
                                       - CAST(c.semantic_id AS REAL) + ?2) AS TEXT)
             FROM usage_rollup_dedup AS d JOIN session_usage_dedup AS c
               ON c.request_id=d.request_id AND c.data_source='mcode_advisor_archived_cost'
             WHERE d.request_id=?1 AND d.data_source='mcode_advisor'
               AND (r.date, r.app_type, r.provider_id, r.model, r.request_model, r.pricing_model)
                 = (d.date, d.app_type, d.provider_id, d.model, d.request_model, d.pricing_model)",
            params![id, actual],
        )?;
    }
    Ok(())
}

fn parse_call(
    call: &Value,
    session: &str,
    created_ms: i64,
    row: i64,
    index: usize,
) -> Option<Charge> {
    if !matches!(
        call.get("tool_name")?.as_str()?,
        "advisor" | "advisor_review"
    ) {
        return None;
    }
    #[derive(Deserialize)]
    struct ToolResult {
        details: Details,
    }
    let raw = call.get("tool_call_result_data")?.as_str()?;
    let ToolResult { mut details } = serde_json::from_str(raw).ok()?;
    if details.model_id.trim().is_empty() {
        return None;
    }
    // Pending receipts encode an unspecified provider as an empty suffix.
    // Use the same interpretation when the native usage is already present.
    details.provider_id = details.provider_id.filter(|id| !id.trim().is_empty());
    // The reported input total includes both cache reads and cache writes.
    // Store the three components separately, like the native MCode table.
    let read = details.cache_read_tokens.unwrap_or_default();
    let write = details.cache_write_tokens.unwrap_or_default();
    let usage = TokenUsage {
        input_tokens: details
            .input_tokens
            .unwrap_or_default()
            .checked_sub(read)?
            .checked_sub(write)?,
        output_tokens: details.output_tokens.unwrap_or_default(),
        cache_read_tokens: read,
        cache_creation_tokens: write,
        model: Some(details.model_id.clone()),
        ..Default::default()
    };
    if !usage.has_billable_tokens() {
        return None;
    }
    let identity = match call
        .get("tool_call_id")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(id) if !id.is_empty() => format!("call:{id}"),
        _ => format!("row:{row}:{index}"),
    };
    Some(Charge {
        request_id: format!("mcode-advisor:{session}:{identity}"),
        session_id: session.to_string(),
        created_ms,
        details,
        usage,
    })
}

impl Charge {
    // Some earlier versions also wrote the same request to the native usage
    // table. Its timestamp is the start, while the tool result marks the end.
    fn native_candidates(
        &self,
        query: &mut Statement<'_>,
        history: &mut HistoryModels<'_>,
        cursor: i64,
    ) -> Result<Vec<String>, AppError> {
        let mut rows = query.query(params![
            self.session_id,
            self.usage.input_tokens,
            self.usage.output_tokens,
            self.created_ms.saturating_sub(LOOKBACK_MS),
            self.created_ms.saturating_add(FORWARD_MS),
            self.usage.cache_read_tokens,
            self.usage.cache_creation_tokens,
            cursor,
        ])?;
        let model = self.details.model_id.as_str();
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            let matches = match row.get::<_, Option<String>>(0)? {
                None => history.lookup(&self.session_id, row.get(1)?).as_deref() == Some(model),
                Some(native) => {
                    native == model
                        || native.split_once('/').is_some_and(|(provider, name)| {
                            name == model
                                && self
                                    .details
                                    .provider_id
                                    .as_deref()
                                    .is_none_or(|id| id == provider)
                        })
                }
            };
            if matches {
                let id: i64 = row.get(2)?;
                ids.push(format!("mcode:{}:{id}", self.session_id));
            }
        }
        Ok(ids)
    }

    fn insert(&self, tx: &Transaction<'_>, paired: Option<&str>) -> Result<bool, AppError> {
        let identity = paired.map(str::to_owned).unwrap_or_else(|| {
            format!(
                "{}{:019}:{}",
                receipt_prefix(&self.session_id, &self.details.model_id, &self.usage),
                self.created_ms,
                self.details.provider_id.as_deref().unwrap_or_default()
            )
        });
        let claimed = tx.execute(
            "INSERT OR IGNORE INTO session_usage_dedup (data_source, request_id, semantic_id, has_entry_id)
             VALUES ('mcode_advisor', ?1, ?2, ?3)",
            params![self.request_id, identity, paired.is_some()],
        )?;
        if claimed == 0 || paired.is_some() || has_recorded_request_id(tx, &self.request_id)? {
            return Ok(false);
        }
        let model = &self.details.model_id;
        let [input, output, read, write, total] = cost_columns(
            "mcode",
            &self.usage,
            find_model_pricing(tx, model).as_ref(),
            Decimal::ONE,
        );
        let latency = self
            .details
            .duration_ms
            .filter(|ms| ms.is_finite() && *ms > 0.0)
            .map_or(0, |ms| ms.round() as i64);
        tx.execute(
            "INSERT INTO proxy_request_logs (
                request_id, provider_id, app_type, model, request_model,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd,
                total_cost_usd, latency_ms, status_code, session_id, provider_type,
                is_streaming, cost_multiplier, created_at, data_source, input_token_semantics
             ) VALUES (?1, '_mcode_advisor', 'mcode', ?2, ?2, ?3, ?4, ?5, ?6,
                       ?7, ?8, ?9, ?10, ?11, ?12, 200, ?13, 'mcode_advisor', 1, '1',
                       ?14, 'mcode_advisor', ?15)",
            params![
                self.request_id,
                model,
                self.usage.input_tokens,
                self.usage.output_tokens,
                self.usage.cache_read_tokens,
                self.usage.cache_creation_tokens,
                input,
                output,
                read,
                write,
                total,
                latency,
                self.session_id,
                self.created_ms / 1000,
                INPUT_TOKEN_SEMANTICS_FRESH,
            ],
        )?;
        Ok(true)
    }
}

pub(super) fn sync(
    db: &Database,
    source: &Connection,
    key: &str,
    native_cursor: i64,
) -> Result<SessionSyncResult, AppError> {
    let mut result = SessionSyncResult::default();
    let supported: bool = source.query_row(
        "SELECT COUNT(*) = 4 FROM pragma_table_info('local_runtime_message_rows')
         WHERE name IN ('id', 'session_id', 'created_at_ms', 'data_json')",
        [],
        |r| r.get(0),
    )?;
    if !supported {
        return Ok(result);
    }
    let (cursor, prior_pending): (i64, String) = db.conn_guard()?.query_row(
        "SELECT last_line_offset, COALESCE(parser_state, '[]') FROM session_log_sync WHERE file_path = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?.unwrap_or_else(|| (0, "[]".into()));
    let mut messages = source.prepare(
        "SELECT id, session_id, created_at_ms,
                CASE WHEN instr(data_json, 'advisor') > 0 THEN data_json END
         FROM local_runtime_message_rows WHERE id > ?1 OR id IN (SELECT value FROM json_each(?2))
         ORDER BY id",
    )?;
    let mut native = source.prepare(
        "SELECT model, ts, id FROM local_runtime_token_usage WHERE session_id = ?1 AND id <= ?8
         AND ts BETWEEN ?4 AND ?5
         AND input_tokens = ?2 AND output_tokens + COALESCE(reasoning_tokens, 0) = ?3
         AND COALESCE(cache_read_tokens, 0) = ?6 AND COALESCE(cache_write_tokens, 0) = ?7
         ORDER BY ts, id",
    )?;
    let mut history = HistoryModels::prepare(source);
    let mut rows = messages.query(params![cursor, prior_pending])?;
    let mut mark = cursor;
    let mut pending = Vec::new();
    let cutoff = chrono::Utc::now().timestamp_millis() - SETTLE_MS;
    let mut charges = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let created_ms = row.get::<_, Option<i64>>(2)?.unwrap_or_default();
        // Later IDs can be older backfills. Revisit only the unsettled IDs,
        // without rescanning the entire tail after a long-running call.
        mark = mark.max(id);
        if created_ms >= cutoff {
            pending.push(id);
            continue;
        }
        let (Some(session), Some(data)) = (
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(3)?,
        ) else {
            continue;
        };
        if session.is_empty() || created_ms <= 0 {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for (index, call) in calls.iter().enumerate() {
            if matches!(
                call.get("tool_name").and_then(Value::as_str),
                Some("advisor" | "advisor_review")
            ) && call
                .get("tool_call_result_data")
                .and_then(Value::as_str)
                .is_none_or(|raw| raw.trim().is_empty())
            {
                // Long-running calls can still be pending well past SETTLE_MS.
                if pending.last() != Some(&id) {
                    pending.push(id);
                }
                continue;
            }
            if let Some(charge) = parse_call(call, &session, created_ms, id, index) {
                let candidates =
                    charge.native_candidates(&mut native, &mut history, native_cursor)?;
                charges.push((charge, candidates));
            }
        }
    }
    let pending = serde_json::json!(pending).to_string();
    if mark == cursor && pending == prior_pending && charges.is_empty() {
        return Ok(result);
    }
    // Prefer chronological ties independently of message insertion order.
    charges.sort_by_key(|(charge, _)| charge.created_ms);
    // Keep the application database unlocked while reading and parsing MCode.
    let mut conn = db.conn_guard()?;
    let tx = conn.transaction()?;
    let mut seen = HashSet::new();
    let mut pending_charges = Vec::new();
    let mut choices = Vec::new();
    for (charge, candidates) in charges {
        if !seen.insert(charge.request_id.clone()) || tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_usage_dedup WHERE data_source='mcode_advisor' AND request_id=?1)",
            [&charge.request_id], |row| row.get::<_, bool>(0),
        )? {
            result.skipped += 1;
            continue;
        }
        let mut available = Vec::new();
        for id in candidates {
            if !native_is_paired(&tx, &id)? {
                available.push(id);
            }
        }
        choices.push(available);
        pending_charges.push(charge);
    }
    for (charge, paired) in pending_charges.into_iter().zip(pair_batch(&choices)) {
        if charge.insert(&tx, paired)? {
            result.imported += 1;
        } else {
            result.skipped += 1;
        }
    }
    save_watermark(&tx, key, mark)?;
    tx.execute(
        "UPDATE session_log_sync SET parser_state=?2 WHERE file_path=?1",
        params![key, pending],
    )?;
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::sync_from_database;
    use super::*;
    use serde_json::json;

    fn source() -> Connection {
        let source = Connection::open_in_memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, cost_usd REAL);
             CREATE TABLE local_runtime_message_rows (
                id INTEGER PRIMARY KEY, session_id TEXT, created_at_ms INTEGER, data_json TEXT);",
            )
            .unwrap();
        source
    }

    fn call(tool: &str, id: &str) -> Value {
        let nested = json!({"details":{
            "modelId":"vendor/model", "providerId":"p", "inputTokens":100,
            "cacheReadTokens":60, "cacheWriteTokens":10, "outputTokens":33, "durationMs":127.6
        }});
        json!({"tool_name":tool, "tool_call_id":id, "tool_call_result_data":nested.to_string()})
    }

    fn message(source: &Connection, session: &str, ts: i64, calls: Value) {
        source
            .execute(
                "INSERT INTO local_runtime_message_rows (session_id, created_at_ms, data_json)
             VALUES (?1, ?2, ?3)",
                params![session, ts, json!({"tool_calls":calls}).to_string()],
            )
            .unwrap();
    }

    #[test]
    fn advisor_tracks_calls_separately_and_splits_both_cache_components() {
        let source = source();
        let db = Database::memory().unwrap();
        message(
            &source,
            "s1",
            100_000,
            json!([
                call("advisor", "call-1"), call("advisor_review", ""), call("advisor", ""),
                call("advisor", "call-1"), call("other", "ignored"),
                {"tool_name":"advisor","tool_call_result_data":"bad JSON"}
            ]),
        );
        message(&source, "s2", 100_000, json!([call("advisor", "call-1")]));
        source
            .execute_batch(
                "INSERT INTO local_runtime_message_rows (session_id, created_at_ms, data_json)
             VALUES ('s1', 100000, '{\"msg_content\":\"advisor\"}'), ('s1', 100000, 'advisor');
             PRAGMA query_only = ON;",
            )
            .unwrap();
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            (result.imported, result.skipped, result.files_scanned),
            (4, 1, 1)
        );
        let count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'mcode_advisor'
             AND model = 'vendor/model' AND input_tokens = 30 AND output_tokens = 33
             AND cache_read_tokens = 60 AND cache_creation_tokens = 10
             AND input_token_semantics = ?1 AND latency_ms = 128",
                [INPUT_TOKEN_SEMANTICS_FRESH],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 4);
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            0
        );
    }

    #[test]
    fn advisor_waits_for_streaming_rows_without_losing_an_older_backfill() {
        let source = source();
        let db = Database::memory().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        message(&source, "s1", now, json!([]));
        message(
            &source,
            "s1",
            100_000,
            json!([call("advisor_review", "backfill")]),
        );
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            1
        );
        assert_eq!(db.rollup_and_prune(1).unwrap(), 1);
        source.execute(
            "UPDATE local_runtime_message_rows SET created_at_ms = 200000, data_json = ?1 WHERE id = 1",
            [json!({"tool_calls":[call("advisor", "settled")]}).to_string()],
        ).unwrap();
        let recovered = sync_from_database(&db, &source, "mcode").unwrap();
        assert_eq!((recovered.imported, recovered.skipped), (1, 0));
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            0
        );
    }

    #[test]
    fn advisor_deduplicates_native_totals_in_the_same_session_and_time_window() {
        let source = source();
        let db = Database::memory().unwrap();
        source
            .execute_batch(
                "INSERT INTO local_runtime_token_usage VALUES
             (1, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
            )
            .unwrap();
        message(&source, "s1", 101_000, json!([call("advisor", "native")]));
        message(&source, "s2", 101_000, json!([call("advisor", "other")]));
        message(&source, "s1", 800_000, json!([call("advisor", "later")]));
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert!(result.errors.is_empty());
        assert_eq!((result.imported, result.skipped), (3, 1));
        let conn = db.conn.lock().unwrap();
        assert!(has_recorded_request_id(&conn, "mcode:s1:1").unwrap());
        assert!(!has_recorded_request_id(&conn, "mcode-advisor:s1:call:native").unwrap());
        assert!(has_recorded_request_id(&conn, "mcode-advisor:s2:call:other").unwrap());
        assert!(has_recorded_request_id(&conn, "mcode-advisor:s1:call:later").unwrap());
    }

    #[test]
    fn native_rows_and_advisor_calls_match_one_to_one_even_across_syncs() {
        for split in [false, true] {
            let source = source();
            let db = Database::memory().unwrap();
            source
                .execute_batch(
                    "INSERT INTO local_runtime_token_usage VALUES
                 (1, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
                )
                .unwrap();
            message(
                &source,
                "s1",
                101_000,
                json!([call("advisor", "a"), call("advisor", "a")]),
            );
            if split {
                assert_eq!(
                    sync_from_database(&db, &source, "mcode").unwrap().imported,
                    1
                );
            }
            message(&source, "s1", 101_000, json!([call("advisor", "b")]));
            let result = sync_from_database(&db, &source, "mcode").unwrap();
            assert!(result.errors.is_empty());
            assert_eq!(result.imported, if split { 1 } else { 2 });
            let conn = db.conn.lock().unwrap();
            assert!(!has_recorded_request_id(&conn, "mcode-advisor:s1:call:a").unwrap());
            assert!(has_recorded_request_id(&conn, "mcode-advisor:s1:call:b").unwrap());
        }
    }

    #[test]
    fn late_native_usage_matches_one_advisor_after_pruning_and_cursor_reset() {
        let source = source();
        let db = Database::memory().unwrap();
        message(&source, "s1", 101_000, json!([call("advisor", "a")]));
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            1
        );
        assert_eq!(db.rollup_and_prune(1).unwrap(), 1);
        source
            .execute_batch(
                "INSERT INTO local_runtime_token_usage VALUES
             (1, 's1', 'p/vendor/model', 100000, 100, 30, 3, 0, 0, 0.1),
             (2, 's1', 'other/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1),
             (3, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1),
             (4, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
            )
            .unwrap();
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert_eq!((result.imported, result.skipped), (3, 1));
        {
            let conn = db.conn.lock().unwrap();
            assert!(!has_recorded_request_id(&conn, "mcode:s1:3").unwrap());
            assert!(has_recorded_request_id(&conn, "mcode:s1:4").unwrap());
            let (count, cost): (i64, String) = conn.query_row(
                "SELECT request_count, total_cost_usd FROM usage_daily_rollups WHERE provider_id='_mcode_advisor'",
                [], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!((count, cost.as_str()), (1, "0.1"));
            conn.execute("DELETE FROM session_log_sync", []).unwrap();
        }
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            0
        );
    }

    #[test]
    fn batch_pairing_finds_maximum_for_every_three_by_three_candidate_graph() {
        // Every partial pairing extends to a permutation if its missing edges
        // are ignored. Check all 512 graphs against the six permutations.
        let ids = ["a", "b", "c"];
        let permutations = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for mask in 0..512_u16 {
            let choices: Vec<Vec<String>> = (0..3_usize)
                .map(|row| {
                    ids.iter()
                        .enumerate()
                        .filter(|(column, _)| mask & (1_u16 << (row * 3 + *column)) != 0)
                        .map(|(_, id)| (*id).to_string())
                        .collect()
                })
                .collect();
            let best = permutations
                .iter()
                .map(|order| {
                    choices
                        .iter()
                        .zip(order)
                        .filter(|(available, column)| {
                            available.iter().any(|id| id == ids[**column])
                        })
                        .count()
                })
                .max()
                .unwrap();
            let pairs = pair_batch(&choices);
            let mut used = HashSet::new();
            for (available, paired) in choices.iter().zip(pairs) {
                if let Some(id) = paired {
                    assert!(available.iter().any(|value| value == id));
                    assert!(used.insert(id));
                }
            }
            assert_eq!(used.len(), best, "mask {mask}");
        }
    }

    #[test]
    fn missing_provider_cannot_consume_another_calls_only_match() {
        for advisor_first in [false, true] {
            for provider in [None, Some(Value::Null), Some(json!("")), Some(json!(" \t"))] {
                check_provider_pairing(advisor_first, provider);
            }
        }
    }

    fn check_provider_pairing(advisor_first: bool, provider: Option<Value>) {
        let source = source();
        let db = Database::memory().unwrap();
        let mut generic = call("advisor", "a");
        let mut result: Value =
            serde_json::from_str(generic["tool_call_result_data"].as_str().unwrap()).unwrap();
        if let Some(id) = provider {
            result["details"]["providerId"] = id;
        } else {
            result["details"]
                .as_object_mut()
                .unwrap()
                .remove("providerId");
        }
        generic["tool_call_result_data"] = Value::String(result.to_string());
        message(&source, "s1", 350_000, json!([generic]));
        message(&source, "s1", 400_000, json!([call("advisor", "b")]));
        if advisor_first {
            assert_eq!(
                sync_from_database(&db, &source, "mcode").unwrap().imported,
                2
            );
        }
        source
            .execute_batch(
                "INSERT INTO local_runtime_token_usage VALUES
                 (1, 's1', 'q/vendor/model', 200000, 30, 30, 3, 60, 10, 0.2),
                 (2, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
            )
            .unwrap();
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.imported, if advisor_first { 0 } else { 2 });
        let conn = db.conn.lock().unwrap();
        let id: String = conn
            .query_row(
                "SELECT semantic_id FROM session_usage_dedup
                 WHERE data_source='mcode_advisor' AND request_id='mcode-advisor:s1:call:b'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(id, "mcode:s1:2");
    }

    #[test]
    fn overlapping_windows_use_event_order_and_preserve_native_costs() {
        for advisor_first in [false, true] {
            for reversed in [false, true] {
                let source = source();
                let db = Database::memory().unwrap();
                let mut calls = [(350_000, "a"), (750_000, "b")];
                if reversed {
                    calls.reverse();
                }
                for (ts, id) in calls {
                    message(&source, "s1", ts, json!([call("advisor", id)]));
                }
                if advisor_first {
                    assert_eq!(
                        sync_from_database(&db, &source, "mcode").unwrap().imported,
                        2
                    );
                }
                source
                    .execute_batch(
                        "INSERT INTO local_runtime_token_usage VALUES
                     (1, 's1', 'p/vendor/model', 300000, 30, 30, 3, 60, 10, 0.2),
                     (2, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
                    )
                    .unwrap();
                let result = sync_from_database(&db, &source, "mcode").unwrap();
                assert!(result.errors.is_empty());
                assert_eq!(result.imported, if advisor_first { 0 } else { 2 });
                assert_eq!(
                    sync_from_database(&db, &source, "mcode").unwrap().imported,
                    0
                );
                let conn = db.conn.lock().unwrap();
                let (count, cost): (i64, f64) = conn
                    .query_row(
                        "SELECT COUNT(*), SUM(total_cost_usd) FROM proxy_request_logs",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(count, 2);
                assert!((cost - 0.3).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn literal_model_namespace_matches_in_either_arrival_order() {
        for first in [false, true] {
            let source = source();
            let db = Database::memory().unwrap();
            message(&source, "s1", 101_000, json!([call("advisor", "a")]));
            if first {
                assert_eq!(
                    sync_from_database(&db, &source, "mcode").unwrap().imported,
                    1
                );
            }
            source
                .execute_batch(
                    "INSERT INTO local_runtime_token_usage VALUES
                 (1, 's1', 'vendor/model', 100000, 30, 30, 3, 60, 10, 0.1);",
                )
                .unwrap();
            let result = sync_from_database(&db, &source, "mcode").unwrap();
            assert!(result.errors.is_empty());
            let (count, cost): (i64, String) = db
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*), total_cost_usd FROM proxy_request_logs",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!((count, cost.as_str()), (1, "0.1"));
        }
    }

    #[test]
    fn explicit_native_zero_survives_price_backfill_in_both_arrival_orders() {
        for advisor_first in [false, true] {
            let source = source();
            let db = Database::memory().unwrap();
            db.conn.lock().unwrap().execute(
                "INSERT INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
                 VALUES ('vendor/model', 'Advisor', '1.0', '2.0')",
                [],
            ).unwrap();
            message(&source, "s1", 101_000, json!([call("advisor", "a")]));
            if advisor_first {
                assert_eq!(
                    sync_from_database(&db, &source, "mcode").unwrap().imported,
                    1
                );
            }
            source
                .execute_batch(
                    "INSERT INTO local_runtime_token_usage VALUES
                 (1, 's1', 'p/vendor/model', 100000, 30, 30, 3, 60, 10, 0);",
                )
                .unwrap();
            let result = sync_from_database(&db, &source, "mcode").unwrap();
            assert!(result.errors.is_empty());
            assert_eq!(db.backfill_missing_usage_costs().unwrap(), 0);
            let (count, cost, multiplier): (i64, String, String) = db
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*), total_cost_usd, cost_multiplier FROM proxy_request_logs",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!((count, cost.as_str(), multiplier.as_str()), (1, "0", "0"));
        }
    }

    #[test]
    fn long_running_advisor_retries_by_row_id_without_replaying_the_tail() {
        let source = source();
        let db = Database::memory().unwrap();
        message(
            &source,
            "s1",
            100_000,
            json!([{"tool_name":"advisor","tool_call_id":"a"}]),
        );
        message(&source, "s1", 101_000, json!([call("advisor", "b")]));
        assert_eq!(
            sync_from_database(&db, &source, "mcode").unwrap().imported,
            1
        );
        source
            .execute(
                "UPDATE local_runtime_message_rows SET data_json = ?1 WHERE id = 1",
                [json!({"tool_calls":[call("advisor", "a")]}).to_string()],
            )
            .unwrap();
        let result = sync_from_database(&db, &source, "mcode").unwrap();
        assert_eq!((result.imported, result.skipped), (1, 0));
        let state: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT parser_state FROM session_log_sync WHERE file_path='mcode#advisor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "[]");
    }

    #[test]
    fn advisor_rejects_empty_and_inconsistent_totals() {
        for details in [
            json!({"modelId":"m","inputTokens":0,"outputTokens":0}),
            json!({"modelId":"m","inputTokens":1,"cacheReadTokens":2}),
            json!({"modelId":"m","inputTokens":-1}),
            json!({"modelId":"m","inputTokens":4294967296_u64}),
            json!({"modelId":" ","outputTokens":2}),
        ] {
            let mut value = call("advisor", "bad");
            value["tool_call_result_data"] = json!(json!({"details":details}).to_string());
            assert!(parse_call(&value, "s1", 123, 1, 0).is_none());
        }
    }
}
