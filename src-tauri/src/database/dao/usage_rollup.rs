//! Usage rollup DAO
//!
//! Aggregates proxy_request_logs into daily rollups and prunes old detail rows.

use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::services::sql_helpers::{fresh_input_sql, INPUT_TOKEN_SEMANTICS_FRESH};
use crate::services::usage_stats::{
    compute_rollup_date_bounds, data_source_expr, effective_usage_log_filter, folded_app_type_sql,
    provider_name_coalesce, providers_join, push_rollup_date_filters, CodexThreadUsage,
    CodexThreadUsageRow, CODEX_THREAD_REQUEST_ID_PREFIX,
};
use chrono::{Duration, Local, TimeZone};

/// Compute the rollup/prune cutoff aligned to a local-day boundary.
///
/// Anything strictly older than the returned timestamp will be aggregated into
/// `usage_daily_rollups` and deleted from `proxy_request_logs`. Aligning to the
/// next local midnight after `(now - retain_days)` guarantees that the youngest
/// rollup row always represents a *complete* local day. Without this alignment
/// the cutoff falls mid-day, leaving the day half-rolled-up and half-pruned —
/// which would silently under-count any range query that touches that day
/// after `compute_rollup_date_bounds` trims partial-coverage rollup days.
fn compute_local_midnight_cutoff(
    now: chrono::DateTime<Local>,
    retain_days: i64,
) -> Result<i64, AppError> {
    let target_day = now
        .checked_sub_signed(Duration::days(retain_days))
        .ok_or_else(|| AppError::Database("rollup cutoff overflow".to_string()))?
        .date_naive();

    // Use the *next* day's midnight so anything before it has fully been bucketed.
    let next_day = target_day
        .succ_opt()
        .ok_or_else(|| AppError::Database("rollup cutoff next-day overflow".to_string()))?;
    let naive_midnight = next_day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| AppError::Database("rollup cutoff midnight overflow".to_string()))?;

    let local_dt = match Local.from_local_datetime(&naive_midnight) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(earliest, _) => earliest,
        chrono::LocalResult::None => {
            // DST gap: fall back to one hour later, which always exists.
            let bumped = naive_midnight + Duration::hours(1);
            match Local.from_local_datetime(&bumped) {
                chrono::LocalResult::Single(dt) => dt,
                chrono::LocalResult::Ambiguous(earliest, _) => earliest,
                chrono::LocalResult::None => {
                    return Err(AppError::Database(
                        "rollup cutoff fell into DST gap".to_string(),
                    ))
                }
            }
        }
    };

    Ok(local_dt.timestamp())
}

impl Database {
    /// Effective Codex usage in `[start_date, end_date]`, sliced by conversation
    /// thread and provider line. It shares the overview's dedup and its
    /// cache-inclusive token semantics, so the slices add up to the same total.
    pub(crate) fn get_codex_thread_usage(
        &self,
        start_date: Option<i64>,
        end_date: Option<i64>,
    ) -> Result<CodexThreadUsage, AppError> {
        let conn = lock_conn!(self.conn);

        let mut conditions = vec![
            effective_usage_log_filter(&conn, "l")?,
            format!("{} = 'codex'", folded_app_type_sql("l.app_type")),
        ];
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(start) = start_date {
            conditions.push("l.created_at >= ?".to_string());
            params_vec.push(Box::new(start));
        }
        if let Some(end) = end_date {
            conditions.push("l.created_at <= ?".to_string());
            params_vec.push(Box::new(end));
        }
        let where_clause = conditions.join(" AND ");
        let data_source = data_source_expr("l");
        let fresh_input = fresh_input_sql("l");
        let provider_name = provider_name_coalesce("l", "p");
        let join = providers_join("l", "p");
        // Session rows embed the UUID of their rollout file in the request id.
        let rollout_prefix = format!("{CODEX_THREAD_REQUEST_ID_PREFIX}:");
        let prefix_len = rollout_prefix.len();
        let uuid_start = prefix_len + 1;
        let rollout_id = format!(
            "CASE WHEN substr(l.request_id, 1, {prefix_len}) = '{rollout_prefix}'
                  THEN substr(l.request_id, {uuid_start}, 36) END"
        );
        // Proxy rows carry the Codex thread id behind a routing prefix; only a
        // client-provided (trusted) id identifies a conversation.
        let sql = format!(
            "SELECT thread_id, MIN(rollout_id), provider_id, provider_name,
                    COUNT(*), SUM(unpriced), SUM(fresh_input), SUM(output_tokens),
                    SUM(cache_creation_tokens), SUM(cache_read_tokens), SUM(cost),
                    MIN(created_at), MAX(created_at)
             FROM (
                 SELECT
                     CASE
                         WHEN {data_source} = 'codex_session'
                             THEN COALESCE(NULLIF(l.session_id, ''), {rollout_id})
                         WHEN {data_source} = 'proxy'
                              AND COALESCE(l.session_id_trusted, 0) = 1
                              AND substr(l.session_id, 1, 6) = 'codex_'
                             THEN NULLIF(substr(l.session_id, 7), '')
                     END AS thread_id,
                     {rollout_id} AS rollout_id,
                     l.provider_id AS provider_id,
                     {provider_name} AS provider_name,
                     CASE WHEN l.status_code >= 200 AND l.status_code < 300
                               AND CAST(l.total_cost_usd AS REAL) <= 0
                               AND COALESCE(CAST(l.cost_multiplier AS REAL), 1) <> 0
                               AND (l.input_tokens > 0 OR l.output_tokens > 0
                                    OR l.cache_read_tokens > 0 OR l.cache_creation_tokens > 0)
                          THEN 1 ELSE 0 END AS unpriced,
                     {fresh_input} AS fresh_input,
                     l.output_tokens AS output_tokens,
                     l.cache_creation_tokens AS cache_creation_tokens,
                     l.cache_read_tokens AS cache_read_tokens,
                     CAST(l.total_cost_usd AS REAL) AS cost,
                     l.created_at AS created_at
                 FROM proxy_request_logs l {join}
                 WHERE {where_clause}
             )
             GROUP BY thread_id, provider_id, provider_name"
        );
        let param_refs: Vec<&dyn rusqlite::ToSql> = params_vec.iter().map(|p| p.as_ref()).collect();
        let rows = {
            let mut stmt = conn.prepare(&sql)?;
            let mapped = stmt.query_map(param_refs.as_slice(), |row| {
                Ok(CodexThreadUsageRow {
                    thread_id: row.get(0)?,
                    rollout_id: row.get(1)?,
                    provider_id: row.get(2)?,
                    provider_name: row.get(3)?,
                    request_count: row.get::<_, i64>(4)? as u64,
                    unpriced_request_count: row.get::<_, i64>(5)? as u64,
                    fresh_input_tokens: row.get::<_, i64>(6)? as u64,
                    output_tokens: row.get::<_, i64>(7)? as u64,
                    cache_creation_tokens: row.get::<_, i64>(8)? as u64,
                    cache_read_tokens: row.get::<_, i64>(9)? as u64,
                    total_cost: row.get(10)?,
                    first_at: row.get(11)?,
                    last_at: row.get(12)?,
                })
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        // Archived days keep their totals but lose the identities to split them.
        let rollup_bounds = compute_rollup_date_bounds(start_date, end_date)?;
        let rollup_app = format!("{} = 'codex'", folded_app_type_sql("r.app_type"));
        let mut rollup_conditions = vec![rollup_app];
        let mut rollup_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        push_rollup_date_filters(
            &mut rollup_conditions,
            &mut rollup_params,
            "r.date",
            &rollup_bounds,
        );
        let rollup_where = rollup_conditions.join(" AND ");
        let fresh_input_rollup = fresh_input_sql("r");
        let rollup_sql = format!(
            "SELECT COALESCE(SUM(r.request_count), 0),
                    COALESCE(SUM({fresh_input_rollup} + r.output_tokens
                                 + r.cache_creation_tokens + r.cache_read_tokens), 0)
             FROM usage_daily_rollups r
             WHERE {rollup_where}"
        );
        let rollup_param_refs: Vec<&dyn rusqlite::ToSql> =
            rollup_params.iter().map(|param| param.as_ref()).collect();
        let rollup_totals = conn.query_row(&rollup_sql, rollup_param_refs.as_slice(), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;

        Ok(CodexThreadUsage {
            rows,
            rollup_requests: rollup_totals.0 as u64,
            rollup_tokens: rollup_totals.1 as u64,
        })
    }

    /// Additive storage only: no existing aggregate is rewritten or inferred.
    /// These compact receipts outlive detail retention, not the aggregates they
    /// describe. Keep model dimensions so legacy coverage can be checked exactly.
    pub(crate) fn create_usage_rollup_dedup_table(
        conn: &rusqlite::Connection,
    ) -> Result<(), AppError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_rollup_dedup (
                request_id TEXT PRIMARY KEY,
                date TEXT NOT NULL,
                app_type TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model TEXT NOT NULL,
                request_model TEXT NOT NULL,
                pricing_model TEXT NOT NULL,
                session_id TEXT,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                cache_read_tokens INTEGER NOT NULL,
                cache_creation_tokens INTEGER NOT NULL,
                status_code INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                data_source TEXT NOT NULL,
                session_id_trusted INTEGER NOT NULL DEFAULT 0,
                input_token_semantics INTEGER NOT NULL DEFAULT -1
            );
            CREATE INDEX IF NOT EXISTS idx_rollup_dedup_match
                ON usage_rollup_dedup(app_type, created_at);
            CREATE INDEX IF NOT EXISTS idx_rollup_dedup_coverage
                ON usage_rollup_dedup(date, app_type, provider_id, model, request_model, pricing_model);"
        ).map_err(|e| AppError::Database(format!("创建归档去重凭据失败: {e}")))?;
        // Old receipts discarded semantics. Unknown (-1) cannot grant the legacy
        // zero-cache-write fallback; new receipts preserve the original value.
        let has_semantics: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_rollup_dedup')
             WHERE name = 'input_token_semantics')",
            [],
            |row| row.get(0),
        )?;
        if !has_semantics {
            conn.execute_batch(
                "ALTER TABLE usage_rollup_dedup
                 ADD COLUMN input_token_semantics INTEGER NOT NULL DEFAULT -1;",
            )?;
        }
        Ok(())
    }

    /// Aggregate proxy_request_logs older than `retain_days` into usage_daily_rollups,
    /// then delete the aggregated detail rows.
    /// Returns the number of deleted detail rows.
    pub fn rollup_and_prune(&self, retain_days: i64) -> Result<u64, AppError> {
        let cutoff = compute_local_midnight_cutoff(Local::now(), retain_days)?;
        let conn = lock_conn!(self.conn);

        // Check if there are any rows to process
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM proxy_request_logs WHERE created_at < ?1",
                [cutoff],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        if count == 0 {
            return Ok(0);
        }

        // 剪枝是不可逆的：明细一旦汇总删除，0 成本行就永远失去按 pricing_model
        // 补价重算的机会（启动序列里 seed 定价先于 rollup、但启动回填在 rollup
        // 之后；周期任务同理）。所以剪枝前先尽力回填一次。失败仅告警不阻断——
        // 否则一行损坏的定价数据会永久卡死日志清理。
        // 注意必须在 SAVEPOINT 之外调用：回填内部自己开顶层事务。
        if let Err(e) = Self::backfill_missing_usage_costs_on_conn(&conn, None) {
            log::warn!("Pre-prune cost backfill failed, pruning anyway: {e}");
        }

        // Use a savepoint for atomicity
        conn.execute("SAVEPOINT rollup_prune;", [])
            .map_err(|e| AppError::Database(e.to_string()))?;

        let result = Self::do_rollup_and_prune(&conn, cutoff);

        match result {
            Ok(deleted) => {
                conn.execute("RELEASE rollup_prune;", [])
                    .map_err(|e| AppError::Database(e.to_string()))?;
                if deleted > 0 {
                    log::info!(
                        "Rolled up and pruned {deleted} proxy_request_logs (retain={retain_days}d)"
                    );
                    // 归档触发了表结构变化，前端 30 天前的统计可能跟着变，
                    // 通知一次让 UsageDashboard 重拉数据
                    crate::usage_events::notify_log_recorded();
                }
                Ok(deleted)
            }
            Err(e) => {
                conn.execute("ROLLBACK TO rollup_prune;", []).ok();
                conn.execute("RELEASE rollup_prune;", []).ok();
                Err(e)
            }
        }
    }

    fn do_rollup_and_prune(conn: &rusqlite::Connection, cutoff: i64) -> Result<u64, AppError> {
        // Aggregate old logs, merging with any pre-existing rollup rows via LEFT JOIN.
        let effective_filter = effective_usage_log_filter(conn, "l")?;
        let fresh_detail_input = fresh_input_sql("l");
        let fresh_old_input = fresh_input_sql("old");
        // request_model 维度保留路由接管的「客户端别名 → 真实模型」映射，
        // pricing_model 维度保留写入时的计价基准（request 计价模式下与 model 分叉）；
        // 明细行的这两列可能为 NULL（历史/手工数据），归一为 ''。
        let aggregation_sql = format!(
            "INSERT OR REPLACE INTO usage_daily_rollups
                (date, app_type, provider_id, model, request_model, pricing_model,
                 request_count, success_count,
                 input_tokens, output_tokens,
                 cache_read_tokens, cache_creation_tokens,
                 input_token_semantics, total_cost_usd, avg_latency_ms)
            SELECT
                d, a, p, m, rm, pm,
                COALESCE(old.request_count, 0) + new_req,
                COALESCE(old.success_count, 0) + new_succ,
                COALESCE({fresh_old_input}, 0) + new_in,
                COALESCE(old.output_tokens, 0) + new_out,
                COALESCE(old.cache_read_tokens, 0) + new_cr,
                COALESCE(old.cache_creation_tokens, 0) + new_cc,
                {INPUT_TOKEN_SEMANTICS_FRESH},
                CAST(COALESCE(CAST(old.total_cost_usd AS REAL), 0) + new_cost AS TEXT),
                CASE WHEN COALESCE(old.request_count, 0) + new_req > 0
                    THEN (COALESCE(old.avg_latency_ms, 0) * COALESCE(old.request_count, 0)
                          + new_lat * new_req)
                         / (COALESCE(old.request_count, 0) + new_req)
                    ELSE 0 END
            FROM (
                SELECT
                    date(l.created_at, 'unixepoch', 'localtime') as d,
                    l.app_type as a, l.provider_id as p, l.model as m,
                    COALESCE(l.request_model, '') as rm,
                    COALESCE(l.pricing_model, '') as pm,
                    COUNT(*) as new_req,
                    SUM(CASE WHEN l.status_code >= 200 AND l.status_code < 300 THEN 1 ELSE 0 END) as new_succ,
                    COALESCE(SUM({fresh_detail_input}), 0) as new_in,
                    COALESCE(SUM(l.output_tokens), 0) as new_out,
                    COALESCE(SUM(l.cache_read_tokens), 0) as new_cr,
                    COALESCE(SUM(l.cache_creation_tokens), 0) as new_cc,
                    COALESCE(SUM(CAST(l.total_cost_usd AS REAL)), 0) as new_cost,
                    COALESCE(AVG(l.latency_ms), 0) as new_lat
                FROM proxy_request_logs l
                WHERE l.created_at < ?1 AND {effective_filter}
                GROUP BY d, a, p, m, rm, pm
            ) agg
            LEFT JOIN usage_daily_rollups old
                ON old.date = agg.d AND old.app_type = agg.a
                AND old.provider_id = agg.p AND old.model = agg.m
                AND old.request_model = agg.rm AND old.pricing_model = agg.pm"
        );

        conn.execute(&aggregation_sql, [cutoff])
            .map_err(|e| AppError::Database(format!("Rollup aggregation failed: {e}")))?;

        // Same savepoint as aggregation/pruning: never commit an aggregate
        // without the identities needed to recognize it on a later rebuild.
        conn.execute(
            &format!(
                "INSERT OR IGNORE INTO usage_rollup_dedup (
                    request_id, date, app_type, provider_id, model, request_model, pricing_model,
                    session_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    status_code, created_at, data_source, session_id_trusted, input_token_semantics
                ) SELECT l.request_id, date(l.created_at, 'unixepoch', 'localtime'),
                         l.app_type, l.provider_id, l.model,
                         COALESCE(l.request_model, ''), COALESCE(l.pricing_model, ''),
                         l.session_id, l.input_tokens, l.output_tokens, l.cache_read_tokens,
                         l.cache_creation_tokens, l.status_code, l.created_at,
                         COALESCE(l.data_source, 'proxy'), l.session_id_trusted, l.input_token_semantics
                  FROM proxy_request_logs l WHERE l.created_at < ?1 AND {effective_filter}"
            ),
            [cutoff],
        ).map_err(|e| AppError::Database(format!("保存归档去重凭据失败: {e}")))?;

        // A late native MCode record can replace an estimated advisor charge.
        // Save only unpaired advisors' actual contributions after cost backfill.
        conn.execute(
            "INSERT OR IGNORE INTO session_usage_dedup
                 (data_source, request_id, semantic_id, has_entry_id)
             SELECT 'mcode_advisor_archived_cost', l.request_id, l.total_cost_usd, 1
               FROM session_usage_dedup AS d JOIN proxy_request_logs AS l
                 ON l.request_id=d.request_id
              WHERE d.data_source='mcode_advisor' AND d.has_entry_id=0
                AND l.data_source='mcode_advisor' AND l.created_at < ?1",
            [cutoff],
        )?;

        // INSERT uses the effective-log filter to exclude duplicate session rows.
        // DELETE intentionally prunes all old details so those duplicates are discarded.
        let deleted = conn
            .execute(
                "DELETE FROM proxy_request_logs WHERE created_at < ?1",
                [cutoff],
            )
            .map_err(|e| AppError::Database(format!("Pruning old logs failed: {e}")))?;

        Ok(deleted as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::compute_local_midnight_cutoff;
    use crate::database::Database;
    use crate::error::AppError;
    use chrono::{Local, TimeZone};

    fn local_dt(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> chrono::DateTime<Local> {
        match Local.with_ymd_and_hms(year, month, day, hour, minute, second) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(earliest, _) => earliest,
            chrono::LocalResult::None => panic!("invalid local datetime in test fixture"),
        }
    }

    #[test]
    fn cutoff_is_aligned_to_local_midnight_after_target_day() -> Result<(), AppError> {
        // now = 2026-04-16 14:32:17 local; retain_days = 30
        // target day = 2026-03-17; cutoff should be 2026-03-18 00:00 local.
        let now = local_dt(2026, 4, 16, 14, 32, 17);
        let cutoff_ts = compute_local_midnight_cutoff(now, 30)?;
        let cutoff_dt = Local.timestamp_opt(cutoff_ts, 0).single().unwrap();
        let expected = local_dt(2026, 3, 18, 0, 0, 0);
        assert_eq!(cutoff_dt, expected);
        Ok(())
    }

    #[test]
    fn cutoff_at_local_midnight_now_still_lands_on_midnight() -> Result<(), AppError> {
        // If `now` is itself local midnight, the math should not introduce drift.
        let now = local_dt(2026, 4, 16, 0, 0, 0);
        let cutoff_ts = compute_local_midnight_cutoff(now, 7)?;
        let cutoff_dt = Local.timestamp_opt(cutoff_ts, 0).single().unwrap();
        // (2026-04-16 - 7d) = 2026-04-09; cutoff = 2026-04-10 00:00 local.
        let expected = local_dt(2026, 4, 10, 0, 0, 0);
        assert_eq!(cutoff_dt, expected);
        Ok(())
    }

    #[test]
    fn archive_receipts_survive_reintroduced_details_and_cover_live_duplicates(
    ) -> Result<(), AppError> {
        let db = Database::memory()?;
        let old = chrono::Utc::now().timestamp() - 40 * 86400;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                 input_tokens, output_tokens, latency_ms, status_code, created_at, session_id, session_id_trusted)
                 VALUES ('proxy-replayed', 'p1', 'codex', 'model', 10, 2, 1, 200, ?1, 'codex_thread', 1)",
                [old],
            )?;
        }
        assert_eq!(db.rollup_and_prune(30)?, 1);
        {
            let conn = crate::database::lock_conn!(db.conn);
            // A source is rediscovered after its detail row has been pruned.
            // Even bypassing the import guard cannot make it count twice.
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                 input_tokens, output_tokens, latency_ms, status_code, created_at, session_id, session_id_trusted)
                 VALUES ('proxy-replayed', 'p1', 'codex', 'model', 10, 2, 1, 200, ?1, 'codex_thread', 1)",
                [old],
            )?;
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                 input_tokens, output_tokens, latency_ms, status_code, created_at, session_id, data_source)
                 VALUES ('session-late', '_codex_session', 'codex', 'model', 10, 2, 1, 200, ?1, 'thread', 'codex_session')",
                [old + 1],
            )?;
        }
        assert_eq!(
            db.get_usage_summary(None, None, Some("codex"), None, None)?
                .total_requests,
            1
        );
        assert_eq!(db.rollup_and_prune(30)?, 2);
        assert_eq!(
            db.get_usage_summary(None, None, Some("codex"), None, None)?
                .total_requests,
            1
        );
        let conn = crate::database::lock_conn!(db.conn);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM usage_rollup_dedup", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn legacy_identity_ambiguity_blocks_totals_and_pruning_without_data_loss(
    ) -> Result<(), AppError> {
        for archive_proxy in [false, true] {
            for archive_session in [false, true] {
                let db = Database::memory()?;
                {
                    let conn = crate::database::lock_conn!(db.conn);
                    // Simulate an older release that has already counted both sources.
                    conn.execute_batch(
                        "INSERT INTO proxy_request_logs
                             (request_id, provider_id, app_type, model, input_tokens, output_tokens,
                              latency_ms, status_code, created_at, session_id, data_source)
                         VALUES ('legacy-proxy', 'provider', 'codex', 'model', 10, 2, 1, 200, 1000, 'legacy-uuid', 'proxy'),
                                ('local-event', '_codex_session', 'codex', 'model', 10, 2, 1, 200, 1000, 'real-cli-session', 'codex_session');"
                    )?;
                    conn.execute(
                        "INSERT INTO usage_rollup_dedup
                             (request_id, date, app_type, provider_id, model, request_model, pricing_model,
                              session_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                              status_code, created_at, data_source)
                         SELECT request_id, date(created_at, 'unixepoch', 'localtime'), app_type, provider_id,
                                model, '', '', session_id, input_tokens, output_tokens, cache_read_tokens,
                                cache_creation_tokens, status_code, created_at, data_source
                         FROM proxy_request_logs
                         WHERE (request_id = 'legacy-proxy' AND ?1) OR (request_id = 'local-event' AND ?2)",
                        rusqlite::params![archive_proxy, archive_session],
                    )?;
                    conn.execute_batch(
                        "INSERT INTO usage_daily_rollups
                             (date, app_type, provider_id, model, request_count, success_count, input_tokens, output_tokens)
                         SELECT date, app_type, provider_id, model, 1, 1, input_tokens, output_tokens
                         FROM usage_rollup_dedup;
                         DELETE FROM proxy_request_logs WHERE request_id IN (SELECT request_id FROM usage_rollup_dedup);
                         INSERT INTO proxy_request_logs
                             (request_id, provider_id, app_type, model, latency_ms, status_code, created_at)
                         VALUES ('unrelated-old', 'other', 'gemini', 'model', 1, 200, 1000);"
                    )?;
                }
                let read_error = db
                    .get_usage_summary(None, None, None, None, None)
                    .unwrap_err();
                assert!(read_error.to_string().contains("session_id 来源不明"));
                for _ in 0..2 {
                    let prune_error = db.rollup_and_prune(30).unwrap_err();
                    assert!(prune_error.to_string().contains("session_id 来源不明"));
                }
                let conn = crate::database::lock_conn!(db.conn);
                let archived = i64::from(archive_proxy) + i64::from(archive_session);
                for (table, expected) in [
                    ("proxy_request_logs", 3 - archived),
                    ("usage_rollup_dedup", archived),
                    ("usage_daily_rollups", archived),
                ] {
                    assert_eq!(
                        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                            .get::<_, i64>(0),)?,
                        expected,
                        "{table} must be unchanged"
                    );
                }
                let proxy_table = if archive_proxy {
                    "usage_rollup_dedup"
                } else {
                    "proxy_request_logs"
                };
                assert_eq!(conn.query_row(
                    &format!("SELECT session_id FROM {proxy_table} WHERE request_id = 'legacy-proxy'"),
                    [], |row| row.get::<_, String>(0),
                )?, "legacy-uuid");
            }
        }
        Ok(())
    }

    #[test]
    fn receipt_write_failure_rolls_back_aggregation_and_pruning() -> Result<(), AppError> {
        let db = Database::memory()?;
        let old = chrono::Utc::now().timestamp() - 40 * 86400;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model, latency_ms, status_code, created_at)
                 VALUES ('keep-on-error', 'p1', 'codex', 'model', 0, 200, ?1)", [old],
            )?;
            conn.execute_batch(
                "CREATE TRIGGER reject_receipt BEFORE INSERT ON usage_rollup_dedup
                 BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            )?;
        }
        assert!(db.rollup_and_prune(30).is_err());
        let conn = crate::database::lock_conn!(db.conn);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM usage_daily_rollups", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM usage_rollup_dedup", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn test_rollup_and_prune() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400; // 40 days ago
        let recent_ts = now - 5 * 86400; // 5 days ago

        {
            let conn = crate::database::lock_conn!(db.conn);
            for i in 0..5 {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model,
                        input_tokens, output_tokens, total_cost_usd,
                        latency_ms, status_code, created_at
                    ) VALUES (?1, 'p1', 'claude', 'claude-3', 100, 50, '0.01', 100, 200, ?2)",
                    rusqlite::params![format!("old-{i}"), old_ts + i as i64],
                )?;
            }
            for i in 0..3 {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model,
                        input_tokens, output_tokens, total_cost_usd,
                        latency_ms, status_code, created_at
                    ) VALUES (?1, 'p1', 'claude', 'claude-3', 200, 100, '0.02', 150, 200, ?2)",
                    rusqlite::params![format!("recent-{i}"), recent_ts + i as i64],
                )?;
            }
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 5);

        // Verify rollup data
        let conn = crate::database::lock_conn!(db.conn);
        let count: i64 = conn.query_row(
            "SELECT request_count FROM usage_daily_rollups WHERE app_type = 'claude'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 5);

        // Verify recent logs untouched
        let remaining: i64 =
            conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, 3);
        Ok(())
    }

    #[test]
    fn test_rollup_uses_effective_usage_logs() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    total_cost_usd, latency_ms, status_code, created_at, data_source
                ) VALUES (?1, 'openai', 'codex', 'gpt-5.4', 'gpt-5.4', 100, 20, 10, 0, '0.10', 100, 200, ?2, 'proxy')",
                rusqlite::params!["codex-proxy-old", old_ts],
            )?;
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    total_cost_usd, latency_ms, status_code, created_at, data_source
                ) VALUES (?1, '_codex_session', 'codex', 'gpt-5.4', 'gpt-5.4', 100, 20, 10, 0, '0.10', 0, 200, ?2, 'codex_session')",
                rusqlite::params!["codex-session-old-dup", old_ts + 60],
            )?;
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 2);

        let conn = crate::database::lock_conn!(db.conn);
        let mut stmt = conn.prepare(
            "SELECT provider_id, request_count, input_tokens, output_tokens, cache_read_tokens
             FROM usage_daily_rollups WHERE app_type = 'codex'",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        assert_eq!(rows.len(), 1);
        let (provider_id, request_count, input_tokens, output_tokens, cache_read_tokens) = &rows[0];
        assert_eq!(provider_id, "openai");
        assert_eq!(*request_count, 1);
        assert_eq!(*input_tokens, 90, "rollup stores normalized fresh input");
        assert_eq!(*output_tokens, 20);
        assert_eq!(*cache_read_tokens, 10);

        let remaining: i64 =
            conn.query_row("SELECT COUNT(*) FROM proxy_request_logs", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, 0);

        Ok(())
    }

    #[test]
    fn test_rollup_normalizes_total_cache_semantics_to_fresh() -> Result<(), AppError> {
        let db = Database::memory()?;
        let old_ts = chrono::Utc::now().timestamp() - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_token_semantics, total_cost_usd,
                    latency_ms, status_code, created_at
                ) VALUES ('total-semantics-rollup', 'p1', 'codex', 'gpt-5.5',
                          100, 5, 10, 20, 1, '0.10', 100, 200, ?1)",
                [old_ts],
            )?;
        }

        assert_eq!(db.rollup_and_prune(30)?, 1);

        let conn = crate::database::lock_conn!(db.conn);
        let row: (i64, i64, i64, i64) = conn.query_row(
            "SELECT input_tokens, cache_read_tokens, cache_creation_tokens,
                    input_token_semantics
             FROM usage_daily_rollups WHERE model = 'gpt-5.5'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(row, (70, 10, 20, 2));

        Ok(())
    }

    #[test]
    fn test_rollup_preserves_request_model_dimension() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            // 路由接管行：model 是真实上游模型，request_model 是客户端别名。
            // 同 model 下两个不同别名必须各自成行，prune 后映射关系仍可审计。
            for (i, request_model) in [
                ("a", "claude-sonnet-4-6"),
                ("b", "claude-sonnet-4-6"),
                ("c", "claude-haiku-4-5"),
            ] {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model, request_model,
                        input_tokens, output_tokens, total_cost_usd,
                        latency_ms, status_code, created_at
                    ) VALUES (?1, 'p1', 'claude', 'kimi-k2', ?2, 100, 50, '0.01', 100, 200, ?3)",
                    rusqlite::params![format!("takeover-{i}"), request_model, old_ts],
                )?;
            }
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 3);

        let conn = crate::database::lock_conn!(db.conn);
        let mut stmt = conn.prepare(
            "SELECT request_model, request_count FROM usage_daily_rollups
             WHERE model = 'kimi-k2' ORDER BY request_model",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        assert_eq!(
            rows,
            vec![
                ("claude-haiku-4-5".to_string(), 1),
                ("claude-sonnet-4-6".to_string(), 2),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_rollup_preserves_pricing_model_dimension() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            // request 计价模式下 pricing_model 与 model 分叉，必须各自成行
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model, pricing_model,
                    input_tokens, output_tokens, total_cost_usd,
                    latency_ms, status_code, created_at
                ) VALUES ('pm-a', 'p1', 'claude', 'kimi-k2', 'claude-sonnet-4-6', 'kimi-k2',
                          100, 50, '0.01', 100, 200, ?1)",
                rusqlite::params![old_ts],
            )?;
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model, pricing_model,
                    input_tokens, output_tokens, total_cost_usd,
                    latency_ms, status_code, created_at
                ) VALUES ('pm-b', 'p1', 'claude', 'kimi-k2', 'claude-sonnet-4-6', 'claude-sonnet-4-6',
                          100, 50, '0.30', 100, 200, ?1)",
                rusqlite::params![old_ts],
            )?;
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 2);

        let conn = crate::database::lock_conn!(db.conn);
        let mut stmt = conn.prepare(
            "SELECT pricing_model, total_cost_usd FROM usage_daily_rollups
             WHERE model = 'kimi-k2' ORDER BY pricing_model",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "claude-sonnet-4-6");
        assert_eq!(rows[1].0, "kimi-k2");
        Ok(())
    }

    #[test]
    fn test_rollup_backfills_costs_before_pruning() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            // >30 天的 0 成本行：pricing_model（gpt-5.5）在 seed 定价表中有价。
            // 剪枝是不可逆的，rollup 必须先回填再汇总，否则按 0 永久入账。
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model, pricing_model,
                    input_tokens, output_tokens, total_cost_usd,
                    latency_ms, status_code, created_at
                ) VALUES ('prune-backfill', 'p1', 'codex', 'gpt-5.5', 'gpt-5.5', 'gpt-5.5',
                          1000000, 0, '0', 100, 200, ?1)",
                rusqlite::params![old_ts],
            )?;
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 1);

        let conn = crate::database::lock_conn!(db.conn);
        let total_cost: f64 = conn.query_row(
            "SELECT CAST(total_cost_usd AS REAL) FROM usage_daily_rollups
             WHERE model = 'gpt-5.5'",
            [],
            |row| row.get(0),
        )?;
        // gpt-5.5 input $5/M × 1M tokens，回填后再汇总
        assert!(
            (total_cost - 5.0).abs() < 1e-6,
            "expected backfilled cost 5.0, got {total_cost}"
        );
        Ok(())
    }

    #[test]
    fn test_rollup_noop_when_no_old_data() -> Result<(), AppError> {
        let db = Database::memory()?;
        assert_eq!(db.rollup_and_prune(30)?, 0);
        Ok(())
    }

    #[test]
    fn test_rollup_merges_with_existing() -> Result<(), AppError> {
        let db = Database::memory()?;
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 40 * 86400;

        {
            let conn = crate::database::lock_conn!(db.conn);
            let date_str = Local
                .timestamp_opt(old_ts, 0)
                .single()
                .expect("old timestamp should be a valid local datetime")
                .format("%Y-%m-%d")
                .to_string();
            conn.execute(
                "INSERT INTO usage_daily_rollups
                    (date, app_type, provider_id, model, request_count, success_count,
                     input_tokens, output_tokens, total_cost_usd, avg_latency_ms)
                 VALUES (?1, 'claude', 'p1', 'claude-3', 10, 10, 1000, 500, '0.10', 100)",
                [&date_str],
            )?;
            for i in 0..3 {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model,
                        input_tokens, output_tokens, total_cost_usd,
                        latency_ms, status_code, created_at
                    ) VALUES (?1, 'p1', 'claude', 'claude-3', 100, 50, '0.01', 200, 200, ?2)",
                    rusqlite::params![format!("merge-{i}"), old_ts + i as i64],
                )?;
            }
        }

        let deleted = db.rollup_and_prune(30)?;
        assert_eq!(deleted, 3);

        let conn = crate::database::lock_conn!(db.conn);
        let (count, input): (i64, i64) = conn.query_row(
            "SELECT request_count, input_tokens FROM usage_daily_rollups
             WHERE app_type = 'claude' AND provider_id = 'p1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(count, 13, "10 existing + 3 new");
        assert_eq!(input, 1300, "1000 existing + 300 new");
        Ok(())
    }
}
