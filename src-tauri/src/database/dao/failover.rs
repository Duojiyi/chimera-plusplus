//! 故障转移队列 DAO
//!
//! 管理代理模式下的故障转移队列（基于 providers 表的 in_failover_queue 字段）

use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::provider::Provider;
use serde::{Deserialize, Serialize};

/// 故障转移队列条目（简化版，用于前端展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailoverQueueItem {
    pub provider_id: String,
    pub provider_name: String,
    pub sort_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_notes: Option<String>,
}

/// Check membership and the toggle under the same connection lock as the
/// mutation. A concurrent second removal must not empty an active queue.
pub(super) fn ensure_queue_survives(
    conn: &rusqlite::Connection,
    app: &str,
    removing: Option<&str>,
) -> Result<(), AppError> {
    let loses_last: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM proxy_config WHERE app_type = ?1 AND auto_failover_enabled = 1)
            AND EXISTS(SELECT 1 FROM providers WHERE app_type = ?1 AND in_failover_queue = 1)
            AND NOT EXISTS(SELECT 1 FROM providers WHERE app_type = ?1 AND in_failover_queue = 1 AND id != ?2)",
        rusqlite::params![app, removing], |row| row.get(0)
    ).map_err(|e| AppError::Database(e.to_string()))?;
    if loses_last {
        return Err(AppError::Message(
            "自动故障转移至少需要一条线路。请先添加其他线路或关闭自动故障转移。".into(),
        ));
    }
    Ok(())
}

impl Database {
    /// 获取故障转移队列（按 sort_index 排序）
    pub fn get_failover_queue(&self, app_type: &str) -> Result<Vec<FailoverQueueItem>, AppError> {
        let conn = lock_conn!(self.conn);

        let mut stmt = conn
            .prepare(
                "SELECT id, name, sort_index, notes
                 FROM providers
                 WHERE app_type = ?1 AND in_failover_queue = 1
                 ORDER BY COALESCE(sort_index, 999999), id ASC",
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        let items = stmt
            .query_map([app_type], |row| {
                Ok(FailoverQueueItem {
                    provider_id: row.get(0)?,
                    provider_name: row.get(1)?,
                    sort_index: row.get(2)?,
                    provider_notes: row.get(3)?,
                })
            })
            .map_err(|e| AppError::Database(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| AppError::Database(e.to_string()))?;

        Ok(items)
    }

    /// 获取故障转移队列中的供应商（完整 Provider 信息，按顺序）
    pub fn get_failover_providers(&self, app_type: &str) -> Result<Vec<Provider>, AppError> {
        let all_providers = self.get_all_providers(app_type)?;

        let result: Vec<Provider> = all_providers
            .into_values()
            .filter(|p| p.in_failover_queue)
            .collect();

        Ok(result)
    }

    /// 添加供应商到故障转移队列
    pub fn add_to_failover_queue(&self, app_type: &str, provider_id: &str) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);

        conn.execute(
            "UPDATE providers SET in_failover_queue = 1 WHERE id = ?1 AND app_type = ?2",
            rusqlite::params![provider_id, app_type],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;

        Ok(())
    }

    /// 从故障转移队列中移除供应商
    pub fn remove_from_failover_queue(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<(), AppError> {
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| AppError::Database(e.to_string()))?;
        ensure_queue_survives(&tx, app_type, Some(provider_id))?;

        // 1. 从队列中移除
        tx.execute(
            "UPDATE providers SET in_failover_queue = 0 WHERE id = ?1 AND app_type = ?2",
            rusqlite::params![provider_id, app_type],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;

        // 2. 清除该供应商的健康状态（退出队列后不再需要健康监控）
        tx.execute(
            "DELETE FROM provider_health WHERE provider_id = ?1 AND app_type = ?2",
            rusqlite::params![provider_id, app_type],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;

        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        log::info!("已从故障转移队列移除供应商 {provider_id} ({app_type}), 并清除其健康状态");

        Ok(())
    }

    /// 清空故障转移队列
    pub fn clear_failover_queue(&self, app_type: &str) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);

        ensure_queue_survives(&conn, app_type, None)?;
        conn.execute(
            "UPDATE providers SET in_failover_queue = 0 WHERE app_type = ?1",
            [app_type],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;

        Ok(())
    }

    /// 检查供应商是否在故障转移队列中
    pub fn is_in_failover_queue(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);

        let in_queue: bool = conn
            .query_row(
                "SELECT in_failover_queue FROM providers WHERE id = ?1 AND app_type = ?2",
                rusqlite::params![provider_id, app_type],
                |row| row.get(0),
            )
            .unwrap_or(false);

        Ok(in_queue)
    }

    /// 获取可添加到故障转移队列的供应商（不在队列中的）
    pub fn get_available_providers_for_failover(
        &self,
        app_type: &str,
    ) -> Result<Vec<Provider>, AppError> {
        let all_providers = self.get_all_providers(app_type)?;

        let available: Vec<Provider> = all_providers
            .into_values()
            .filter(|p| !p.in_failover_queue)
            .collect();

        Ok(available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_failover_cannot_lose_the_last_member_or_a_different_apps_provider() {
        let db = Database::memory().unwrap();
        for app in ["codex", "claude"] {
            for id in ["a", "b"] {
                db.save_provider(
                    app,
                    &Provider::with_id(id.into(), id.into(), json!({}), None),
                )
                .unwrap();
                db.add_to_failover_queue(app, id).unwrap();
            }
        }
        db.set_proxy_flags_sync("codex", true, true).unwrap();
        db.remove_from_failover_queue("codex", "a").unwrap();
        assert!(db.remove_from_failover_queue("codex", "b").is_err());
        assert!(db.delete_non_current_provider("codex", "b").is_err());
        assert!(db.clear_failover_queue("codex").is_err());
        assert_eq!(db.get_failover_queue("codex").unwrap().len(), 1);
        assert_eq!(db.get_failover_queue("claude").unwrap().len(), 2);
        db.set_auto_failover_flag("codex", false).unwrap();
        db.remove_from_failover_queue("codex", "b").unwrap();
        assert!(db.get_failover_queue("codex").unwrap().is_empty());
    }

    #[test]
    fn failover_queue_add_order_remove_and_clear_roundtrip() {
        let db = Database::memory().expect("memory db");
        let mut p1 = Provider::with_id("p1".into(), "First".into(), json!({}), None);
        p1.sort_index = Some(20);
        let mut p2 = Provider::with_id("p2".into(), "Second".into(), json!({}), None);
        p2.sort_index = Some(10);
        db.save_provider("codex", &p1).unwrap();
        db.save_provider("codex", &p2).unwrap();

        db.add_to_failover_queue("codex", "p1").unwrap();
        db.add_to_failover_queue("codex", "p2").unwrap();
        assert!(db.is_in_failover_queue("codex", "p1").unwrap());

        let queue = db.get_failover_queue("codex").unwrap();
        let ids: Vec<&str> = queue.iter().map(|i| i.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["p2", "p1"]);

        db.remove_from_failover_queue("codex", "p2").unwrap();
        assert!(!db.is_in_failover_queue("codex", "p2").unwrap());
        assert_eq!(
            db.get_available_providers_for_failover("codex")
                .unwrap()
                .len(),
            1
        );

        db.clear_failover_queue("codex").unwrap();
        assert!(db.get_failover_queue("codex").unwrap().is_empty());
    }
}
