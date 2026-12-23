//! Codex MCP 同步和导入模块
//!
//! 包含 Codex 的 MCP 配置管理：
//! - 从 ~/.codex/config.toml 导入
//! - 同步到 ~/.codex/config.toml
//! - JSON 到 TOML 的转换逻辑

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::app_config::{McpApps, McpServer, MultiAppConfig};
use crate::database::Database;
use crate::error::AppError;

use super::validation::validate_server_spec;

fn codex_mcp_target() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(target) = super::projection::TEST_TARGETS.with(|paths| {
        paths
            .borrow()
            .as_ref()
            .map(|paths| paths.get(&crate::app_config::AppType::Codex).cloned())
    }) {
        return target;
    }
    // Do not create configuration for an uninitialized client.
    crate::codex_config::get_codex_config_dir()
        .exists()
        .then(crate::codex_config::get_codex_config_path)
}

fn ownership_conflict(id: &str) -> AppError {
    AppError::McpValidation(format!(
        "Codex MCP ownership conflict for '{id}': external configuration was preserved"
    ))
}

// Adapted from farion1231/cc-switch dfb84fd597 (MIT). These two names
// describe the running desktop's own tools, not portable user servers.
pub(crate) fn is_codex_runtime_server(id: &str) -> bool {
    matches!(id, "node_repl" | "computer-use")
}

fn check_codex_server_id(id: &str) -> Result<(), AppError> {
    if is_codex_runtime_server(id) {
        return Err(AppError::McpValidation(format!(
            "「{id}」由 Codex 桌面端自行管理，请改用其他 MCP 服务名"
        )));
    }
    Ok(())
}

/// Convert one live `[mcp_servers.<id>]` table into the unified JSON spec.
///
/// Codex's own schema has no `type` key: it infers stdio from `command` and
/// streamable HTTP from `url` (`RawMcpServerConfig`, Codex 0.153.4). A table
/// written by Codex itself or by hand therefore never carries `type`, so the
/// transport must be inferred the same way here instead of defaulting to
/// stdio — which used to make every native HTTP server fail import with
/// "缺少有效的 command 字段". An explicit `type` (written by older Chimera++
/// builds) is still honoured. Returns `None` for tables Codex could not load
/// either (unknown transport).
fn codex_mcp_table_to_spec(id: &str, entry_tbl: &toml::value::Table) -> Option<Value> {
    if is_codex_runtime_server(id) {
        return None;
    }
    let typ = match entry_tbl.get("type").and_then(|v| v.as_str()) {
        Some("streamable_http") => "http",
        Some(explicit) => explicit,
        None if entry_tbl.contains_key("command") => "stdio",
        None if entry_tbl.contains_key("url") => "http",
        None => "stdio",
    };

    // 构建 JSON 规范
    let mut spec = serde_json::Map::new();
    spec.insert("type".into(), json!(typ));

    // 核心字段（需要手动处理的字段）
    let core_fields = match typ {
        "stdio" => vec!["type", "command", "args", "env", "cwd"],
        // DB 中的统一规范使用 headers，Codex TOML 使用 http_headers。
        // 两者都必须视为核心字段，避免鉴权值落入通用日志路径。
        "http" | "sse" => vec!["type", "url", "headers", "http_headers"],
        _ => vec!["type"],
    };

    // 1. 处理核心字段（强类型）
    match typ {
        "stdio" => {
            if let Some(cmd) = entry_tbl.get("command").and_then(|v| v.as_str()) {
                spec.insert("command".into(), json!(cmd));
            }
            if let Some(args) = entry_tbl.get("args").and_then(|v| v.as_array()) {
                let arr = args
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| json!(s))
                    .collect::<Vec<_>>();
                if !arr.is_empty() {
                    spec.insert("args".into(), serde_json::Value::Array(arr));
                }
            }
            if let Some(cwd) = entry_tbl.get("cwd").and_then(|v| v.as_str()) {
                if !cwd.trim().is_empty() {
                    spec.insert("cwd".into(), json!(cwd));
                }
            }
            if let Some(env_tbl) = entry_tbl.get("env").and_then(|v| v.as_table()) {
                let mut env_json = serde_json::Map::new();
                for (k, v) in env_tbl.iter() {
                    if let Some(sv) = v.as_str() {
                        env_json.insert(k.clone(), json!(sv));
                    }
                }
                if !env_json.is_empty() {
                    spec.insert("env".into(), serde_json::Value::Object(env_json));
                }
            }
        }
        "http" | "sse" => {
            if let Some(url) = entry_tbl.get("url").and_then(|v| v.as_str()) {
                spec.insert("url".into(), json!(url));
            }
            // Read from http_headers (correct Codex format) or headers (legacy) with priority to http_headers
            let headers_tbl = entry_tbl
                .get("http_headers")
                .and_then(|v| v.as_table())
                .or_else(|| entry_tbl.get("headers").and_then(|v| v.as_table()));

            if let Some(headers_tbl) = headers_tbl {
                let mut headers_json = serde_json::Map::new();
                for (k, v) in headers_tbl.iter() {
                    if let Some(sv) = v.as_str() {
                        headers_json.insert(k.clone(), json!(sv));
                    }
                }
                if !headers_json.is_empty() {
                    spec.insert("headers".into(), serde_json::Value::Object(headers_json));
                }
            }
        }
        _ => {
            log::warn!("跳过未知类型 '{typ}' 的 Codex MCP 项 '{id}'");
            return None;
        }
    }

    // 2. 处理扩展字段和其他未知字段（通用 TOML → JSON 转换）
    for (key, toml_val) in entry_tbl.iter() {
        // 跳过已处理的核心字段
        if core_fields.contains(&key.as_str()) {
            continue;
        }

        // 通用 TOML 值到 JSON 值转换
        let json_val = match toml_val {
            toml::Value::String(s) => Some(json!(s)),
            toml::Value::Integer(i) => Some(json!(i)),
            toml::Value::Float(f) => Some(json!(f)),
            toml::Value::Boolean(b) => Some(json!(b)),
            toml::Value::Array(arr) => {
                // 只支持简单类型数组
                let json_arr: Vec<serde_json::Value> = arr
                    .iter()
                    .filter_map(|item| match item {
                        toml::Value::String(s) => Some(json!(s)),
                        toml::Value::Integer(i) => Some(json!(i)),
                        toml::Value::Float(f) => Some(json!(f)),
                        toml::Value::Boolean(b) => Some(json!(b)),
                        _ => None,
                    })
                    .collect();
                if !json_arr.is_empty() {
                    Some(serde_json::Value::Array(json_arr))
                } else {
                    log::debug!("跳过复杂数组字段 '{key}' (TOML → JSON)");
                    None
                }
            }
            toml::Value::Table(tbl) => {
                // 浅层表转为 JSON 对象（仅支持字符串值）
                let mut json_obj = serde_json::Map::new();
                for (k, v) in tbl.iter() {
                    if let Some(s) = v.as_str() {
                        json_obj.insert(k.clone(), json!(s));
                    }
                }
                if !json_obj.is_empty() {
                    Some(serde_json::Value::Object(json_obj))
                } else {
                    log::debug!("跳过复杂对象字段 '{key}' (TOML → JSON)");
                    None
                }
            }
            toml::Value::Datetime(_) => {
                log::debug!("跳过日期时间字段 '{key}' (TOML → JSON)");
                None
            }
        };

        if let Some(val) = json_val {
            spec.insert(key.clone(), val);
            log::debug!("导入扩展字段 '{key}'（值已省略）");
        }
    }

    Some(serde_json::Value::Object(spec))
}

/// 从 ~/.codex/config.toml 导入 MCP 到统一结构（v3.7.0+）
///
/// 格式支持：
/// - 正确格式：[mcp_servers.*]（Codex 官方标准）
/// - 错误格式：[mcp.servers.*]（容错读取，用于迁移错误写入的配置）
///
/// 已存在的服务器将启用 Codex 应用，不覆盖其他字段和应用状态
pub fn import_from_codex(config: &mut MultiAppConfig) -> Result<usize, AppError> {
    let text = crate::codex_config::read_and_validate_codex_config_text()?;
    if text.trim().is_empty() {
        return Ok(0);
    }

    let root: toml::Table = toml::from_str(&text)
        .map_err(|e| AppError::McpValidation(format!("解析 ~/.codex/config.toml 失败: {e}")))?;

    // 确保新结构存在
    let servers = config.mcp.servers.get_or_insert_with(HashMap::new);

    let mut changed_total = 0usize;

    // helper：处理一组 servers 表
    let mut import_servers_tbl = |servers_tbl: &toml::value::Table| {
        let mut changed = 0usize;
        for (id, entry_val) in servers_tbl.iter() {
            let Some(entry_tbl) = entry_val.as_table() else {
                continue;
            };

            let Some(spec_v) = codex_mcp_table_to_spec(id, entry_tbl) else {
                continue;
            };

            // 校验：单项失败继续处理
            if let Err(e) = validate_server_spec(&spec_v) {
                log::warn!("跳过无效 Codex MCP 项 '{id}': {e}");
                continue;
            }

            if let Some(existing) = servers.get_mut(id) {
                // 已存在：仅启用 Codex 应用
                if !existing.apps.codex {
                    existing.apps.codex = true;
                    changed += 1;
                    log::info!("MCP 服务器 '{id}' 已启用 Codex 应用");
                }
            } else {
                // 新建服务器：默认仅启用 Codex
                servers.insert(
                    id.clone(),
                    McpServer {
                        id: id.clone(),
                        name: id.clone(),
                        server: spec_v,
                        apps: McpApps {
                            claude: false,
                            codex: true,
                            gemini: false,
                            grokbuild: false,
                            opencode: false,
                            ..Default::default()
                        },
                        description: None,
                        homepage: None,
                        docs: None,
                        tags: Vec::new(),
                    },
                );
                changed += 1;
                log::info!("导入新 MCP 服务器 '{id}'");
            }
        }
        changed
    };

    // 1) 处理 mcp.servers
    if let Some(mcp_val) = root.get("mcp") {
        if let Some(mcp_tbl) = mcp_val.as_table() {
            if let Some(servers_val) = mcp_tbl.get("servers") {
                if let Some(servers_tbl) = servers_val.as_table() {
                    changed_total += import_servers_tbl(servers_tbl);
                }
            }
        }
    }

    // 2) 处理 mcp_servers
    if let Some(servers_val) = root.get("mcp_servers") {
        if let Some(servers_tbl) = servers_val.as_table() {
            changed_total += import_servers_tbl(servers_tbl);
        }
    }

    Ok(changed_total)
}

/// Settings key of the Codex MCP projection ledger (MH-24).
pub const CODEX_MCP_PROJECTION_LEDGER_KEY: &str = "codex_mcp_projection_ledger";

/// MH-24 / key-ownership ③: which `[mcp_servers.<id>]` entries in live
/// `config.toml` Chimera++ wrote, as id → sha256 of the table it wrote
/// (formatting-independent, see `canonical_toml_item`). Only ledger entries
/// are ever overwritten or removed; a live entry with a DB id that is not in
/// the ledger (added with `codex mcp add` or by hand) is a conflict: it is
/// reported in `conflicts` and left alone. Stored in the `settings` table.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexMcpLedger {
    #[serde(default)]
    pub servers: BTreeMap<String, String>,
    #[serde(default)]
    pub conflicts: BTreeSet<String>,
}

impl CodexMcpLedger {
    /// An unreadable ledger claims nothing.
    pub fn load(db: &Database) -> Result<Self, AppError> {
        let Some(json) = db.get_setting(CODEX_MCP_PROJECTION_LEDGER_KEY)? else {
            return Ok(Self::default());
        };
        Ok(serde_json::from_str(&json).unwrap_or_else(|e| {
            log::warn!("Ignoring an unreadable Codex MCP projection ledger: {e}");
            Self::default()
        }))
    }

    pub fn save(&self, db: &Database) -> Result<(), AppError> {
        let json =
            serde_json::to_string(self).map_err(|source| AppError::JsonSerialize { source })?;
        db.set_setting(CODEX_MCP_PROJECTION_LEDGER_KEY, &json)
    }

    fn record(&mut self, id: &str, hash: String) {
        self.servers.insert(id.to_string(), hash);
        self.conflicts.remove(id);
    }

    fn conflict(&mut self, id: &str) {
        log::warn!(
            "Codex config.toml already has an MCP server '{id}' that Chimera++ did not write; it is left unchanged"
        );
        self.servers.remove(id);
        self.conflicts.insert(id.to_string());
    }
}

fn codex_mcp_table_hash(item: &toml_edit::Item) -> Option<String> {
    let canonical = crate::codex_key_ownership::canonical_toml_item(item)?;
    Some(
        Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn live_codex_mcp_server<'a>(
    doc: &'a toml_edit::DocumentMut,
    id: &str,
) -> Option<&'a toml_edit::Item> {
    doc.get("mcp_servers")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|servers| servers.get(id))
}

/// 将单个 MCP 服务器同步到 Codex live 配置
/// 只更新 Codex 官方格式 [mcp_servers]；未纳管的旧格式条目保持不变。
///
/// MH-24: an existing live entry with this id is only overwritten when the
/// ledger records it (same hash) or it already equals what would be
/// written; otherwise it is a conflict and stays untouched.
pub fn sync_single_server_to_codex(
    ledger: &mut CodexMcpLedger,
    id: &str,
    server_spec: &Value,
) -> Result<(), AppError> {
    sync_single_server_to_codex_journal(ledger, id, server_spec, &mut Vec::new())
}

pub(crate) fn sync_single_server_to_codex_journal(
    ledger: &mut CodexMcpLedger,
    id: &str,
    server_spec: &Value,
    journal: &mut Vec<crate::config::cas::AppliedChangeset>,
) -> Result<(), AppError> {
    check_codex_server_id(id)?;
    let Some(config_path) = codex_mcp_target() else {
        return Ok(());
    };
    use toml_edit::Item;

    // 读取现有的 config.toml

    let snapshot = crate::config::cas::FileSnapshot::read(&config_path)?;
    let mut doc = if let Some(bytes) = snapshot.contents() {
        let content = std::str::from_utf8(bytes)
            .map_err(|_| AppError::McpValidation("Codex config is not UTF-8".into()))?;
        // 解析失败必须报错而不是用空文档顶替：写回空文档会把用户
        // config.toml 里的其它段落（model/model_providers/注释等）整体清空
        content
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| AppError::McpValidation(format!("解析 config.toml 失败: {e}")))?
    } else {
        toml_edit::DocumentMut::new()
    };

    // 确保 [mcp_servers] 表存在
    if !doc.contains_key("mcp_servers") {
        doc["mcp_servers"] = toml_edit::table();
    }

    // 将 JSON 服务器规范转换为 TOML 表
    let new_item = Item::Table(codex_server_table(server_spec)?);
    let new_hash = codex_mcp_table_hash(&new_item)
        .ok_or_else(|| AppError::McpValidation(format!("MCP 服务器 '{id}' 无法序列化")))?;

    if let Some(live_item) = live_codex_mcp_server(&doc, id) {
        let live_hash = codex_mcp_table_hash(live_item);
        let owned = ledger
            .servers
            .get(id)
            .is_some_and(|recorded| live_hash.as_ref() == Some(recorded));
        if !owned && live_hash.as_deref() != Some(new_hash.as_str()) {
            ledger.conflict(id);
            return Err(ownership_conflict(id));
        }
    }

    // 使用唯一正确的格式：[mcp_servers]
    doc["mcp_servers"][id] = new_item;

    // 写回文件
    let new_text = doc.to_string();
    journal.push(crate::codex_live_write::plan_observed_config(snapshot, &new_text)?.commit()?);
    ledger.record(id, new_hash);

    Ok(())
}

/// 从 Codex live 配置中移除单个 MCP 服务器
/// 从正确的 [mcp_servers] 表中删除已纳管条目，不触碰外来旧格式数据。
///
/// MH-24: only an entry the ledger records (unchanged since written), or
/// one identical to what `server_spec` would write (entries projected
/// before the ledger existed), is removed. A user-added or user-edited
/// entry stays; an edited one is reported as a conflict.
pub fn remove_server_from_codex(
    ledger: &mut CodexMcpLedger,
    id: &str,
    server_spec: Option<&Value>,
) -> Result<(), AppError> {
    remove_server_from_codex_journal(ledger, id, server_spec, &mut Vec::new())
}

pub(crate) fn remove_server_from_codex_journal(
    ledger: &mut CodexMcpLedger,
    id: &str,
    server_spec: Option<&Value>,
    journal: &mut Vec<crate::config::cas::AppliedChangeset>,
) -> Result<(), AppError> {
    // Even an older ledger entry must not authorize removing a runtime tool.
    if is_codex_runtime_server(id) {
        ledger.servers.remove(id);
        ledger.conflicts.remove(id);
        return Ok(());
    }
    let Some(config_path) = codex_mcp_target() else {
        return Ok(());
    };

    if !config_path.exists() {
        ledger.servers.remove(id);
        ledger.conflicts.remove(id);
        return Ok(()); // 文件不存在，无需删除
    }

    let snapshot = crate::config::cas::FileSnapshot::read(&config_path)?;
    let content = std::str::from_utf8(snapshot.contents().unwrap_or_default())
        .map_err(|_| AppError::McpValidation("Codex config is not UTF-8".into()))?;

    // Invalid live config must fail so the service can restore its database record.
    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| AppError::McpValidation(format!("解析 Codex config.toml 失败: {e}")))?;
    let recorded = ledger.servers.remove(id);
    ledger.conflicts.remove(id);

    let live_hash = live_codex_mcp_server(&doc, id).map(codex_mcp_table_hash);
    let owned = match (&recorded, &live_hash) {
        (_, None) => false,
        (Some(recorded), Some(live)) => live.as_ref() == Some(recorded),
        (None, Some(live)) => server_spec
            .and_then(|spec| codex_server_table(spec).ok())
            .and_then(|table| codex_mcp_table_hash(&toml_edit::Item::Table(table)))
            .is_some_and(|expected| live.as_ref() == Some(&expected)),
    };
    // A requested removal must not silently succeed when the prior managed
    // projection (including legacy ownership) no longer matches live content.
    // Unmanaged same-name entries encountered during repair remain untouched.
    if live_hash.is_some() && !owned && (recorded.is_some() || server_spec.is_some()) {
        ledger.conflict(id);
        return Err(ownership_conflict(id));
    }

    // 从正确的位置删除：[mcp_servers]
    if owned {
        if let Some(mcp_servers) = doc
            .get_mut("mcp_servers")
            .and_then(|s| s.as_table_like_mut())
        {
            mcp_servers.remove(id);
        }
    }

    if !owned {
        return Ok(());
    }

    // 写回文件
    let new_text = doc.to_string();
    journal.push(crate::codex_live_write::plan_observed_config(snapshot, &new_text)?.commit()?);

    Ok(())
}

// ============================================================================
// TOML 转换辅助函数
// ============================================================================

/// 通用 JSON 值到 TOML 值转换器（支持简单类型和浅层嵌套）
///
/// 支持的类型转换：
/// - String → TOML String
/// - Number (i64) → TOML Integer
/// - Number (f64) → TOML Float
/// - Boolean → TOML Boolean
/// - Array[简单类型] → TOML Array
/// - Object → TOML Inline Table (仅字符串值)
///
/// 不支持的类型（返回 None）：
/// - null
/// - 深度嵌套对象
/// - 混合类型数组
fn json_value_to_toml_item(value: &Value, field_name: &str) -> Option<toml_edit::Item> {
    use toml_edit::{Array, InlineTable, Item};

    match value {
        Value::String(s) => Some(toml_edit::value(s.as_str())),

        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml_edit::value(i))
            } else if let Some(f) = n.as_f64() {
                Some(toml_edit::value(f))
            } else {
                log::warn!("跳过字段 '{field_name}': 无法转换的数字类型 {n}");
                None
            }
        }

        Value::Bool(b) => Some(toml_edit::value(*b)),

        Value::Array(arr) => {
            // 只支持简单类型的数组（字符串、数字、布尔）
            let mut toml_arr = Array::default();
            let mut all_same_type = true;

            for item in arr {
                match item {
                    Value::String(s) => toml_arr.push(s.as_str()),
                    Value::Number(n) if n.is_i64() => {
                        if let Some(i) = n.as_i64() {
                            toml_arr.push(i);
                        } else {
                            all_same_type = false;
                            break;
                        }
                    }
                    Value::Number(n) if n.is_f64() => {
                        if let Some(f) = n.as_f64() {
                            toml_arr.push(f);
                        } else {
                            all_same_type = false;
                            break;
                        }
                    }
                    Value::Bool(b) => toml_arr.push(*b),
                    _ => {
                        all_same_type = false;
                        break;
                    }
                }
            }

            if all_same_type && !toml_arr.is_empty() {
                Some(Item::Value(toml_edit::Value::Array(toml_arr)))
            } else {
                log::warn!("跳过字段 '{field_name}': 不支持的数组类型（混合类型或嵌套结构）");
                None
            }
        }

        Value::Object(obj) => {
            // 只支持浅层对象（所有值都是字符串）→ TOML Inline Table
            let mut inline_table = InlineTable::new();
            let mut all_strings = true;

            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    // InlineTable 需要 Value 类型，toml_edit::value() 返回 Item，需要提取内部的 Value
                    inline_table.insert(k, s.into());
                } else {
                    all_strings = false;
                    break;
                }
            }

            if all_strings && !inline_table.is_empty() {
                Some(Item::Value(toml_edit::Value::InlineTable(inline_table)))
            } else {
                log::warn!("跳过字段 '{field_name}': 对象值包含非字符串类型，建议使用子表语法");
                None
            }
        }

        Value::Null => {
            log::debug!("跳过字段 '{field_name}': TOML 不支持 null 值");
            None
        }
    }
}

/// Optional `[mcp_servers.*]` keys Codex 0.153.4 accepts for every transport
/// (`RawMcpServerConfig`, codex-rs/config/src/mcp_types.rs). Codex has no
/// `type` key: the transport is inferred from `command` (stdio) vs `url`
/// (streamable HTTP). A key from the other transport is a hard error
/// ("url is not supported for stdio"), a table with neither is "invalid
/// transport", and under `--strict-config` any key Codex does not know is an
/// "unknown configuration field" — each of these rejects the WHOLE
/// config.toml, not just that server. Only these keys are projected.
const CODEX_MCP_SHARED_FIELDS: &[&str] = &[
    "enabled",
    "required",
    "environment_id",
    "startup_timeout_sec",
    "startup_timeout_ms",
    "tool_timeout_sec",
    "supports_parallel_tool_calls",
    "omit_tools_from",
    "default_tools_approval_mode",
    "enabled_tools",
    "disabled_tools",
    "scopes",
    "name",
    "tools",
];
const CODEX_MCP_STDIO_FIELDS: &[&str] = &["command", "args", "env", "env_vars", "cwd"];
const CODEX_MCP_HTTP_FIELDS: &[&str] = &[
    "url",
    "bearer_token_env_var",
    "http_headers",
    "env_http_headers",
    "http_headers_helper",
    "oauth",
    "oauth_resource",
    "auth",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexMcpTransport {
    Stdio,
    StreamableHttp,
}

/// Resolve the transport Codex will load for a unified server spec. An explicit
/// `type` wins when Codex can serve it (`sse` is kept as an alias of streamable
/// HTTP because the unified spec still carries it); without `type` the
/// transport is inferred from `command`/`url` exactly like Codex itself does.
fn codex_mcp_transport(
    spec: &serde_json::Map<String, Value>,
) -> Result<CodexMcpTransport, AppError> {
    let has_command = spec
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let has_url = spec
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());

    let transport = match spec.get("type").and_then(Value::as_str).map(str::trim) {
        Some("stdio") => CodexMcpTransport::Stdio,
        Some("http" | "sse" | "streamable_http") => CodexMcpTransport::StreamableHttp,
        None | Some("") if has_command => CodexMcpTransport::Stdio,
        None | Some("") if has_url => CodexMcpTransport::StreamableHttp,
        None | Some("") => {
            return Err(AppError::McpValidation(
                "MCP 服务器缺少 command（stdio）或 url（HTTP），Codex 会以 invalid transport 拒绝整个 config.toml"
                    .into(),
            ));
        }
        Some(other) => {
            return Err(AppError::McpValidation(format!(
                "MCP 服务器 type '{other}' 不是 Codex 支持的传输（stdio/http/sse），已拒绝写入"
            )));
        }
    };

    match transport {
        CodexMcpTransport::Stdio if !has_command => Err(AppError::McpValidation(
            "stdio 类型的 MCP 服务器缺少 command，Codex 会拒绝加载整个 config.toml".into(),
        )),
        CodexMcpTransport::StreamableHttp if !has_url => Err(AppError::McpValidation(
            "HTTP/SSE 类型的 MCP 服务器缺少 url，Codex 会拒绝加载整个 config.toml".into(),
        )),
        transport => Ok(transport),
    }
}

/// Helper: 将 JSON MCP 服务器规范转换为 toml_edit::Table
///
/// 策略：
/// 1. 传输由 `codex_mcp_transport` 决定；缺 command/url 或未知 type 直接报错，
///    绝不写出 Codex 会整份拒载的表
/// 2. 核心字段（command, args, env, cwd / url, headers→http_headers）强类型处理
/// 3. 其余字段仅写出 Codex 0.153.4 识别的键（按传输过滤），未知键记录字段名后跳过
pub(super) fn json_server_to_toml_table(spec: &Value) -> Result<toml_edit::Table, AppError> {
    use toml_edit::{Array, Item, Table};

    let obj = spec
        .as_object()
        .ok_or_else(|| AppError::McpValidation("MCP 服务器连接定义必须为 JSON 对象".into()))?;
    let transport = codex_mcp_transport(obj)?;

    let mut t = Table::new();
    // Keys handled by the strongly-typed block below; `type` is our own marker
    // and never reaches Codex.
    let core_fields: &[&str] = match transport {
        CodexMcpTransport::Stdio => &["type", "command", "args", "env", "cwd"],
        CodexMcpTransport::StreamableHttp => &["type", "url", "headers", "http_headers"],
    };
    let transport_fields: &[&str] = match transport {
        CodexMcpTransport::Stdio => CODEX_MCP_STDIO_FIELDS,
        CodexMcpTransport::StreamableHttp => CODEX_MCP_HTTP_FIELDS,
    };

    match transport {
        CodexMcpTransport::Stdio => {
            let cmd = obj
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            t["command"] = toml_edit::value(cmd);

            if let Some(args) = obj.get("args").and_then(|v| v.as_array()) {
                let mut arr_v = Array::default();
                for a in args.iter().filter_map(|x| x.as_str()) {
                    arr_v.push(a);
                }
                if !arr_v.is_empty() {
                    t["args"] = Item::Value(toml_edit::Value::Array(arr_v));
                }
            }

            if let Some(cwd) = obj.get("cwd").and_then(|v| v.as_str()) {
                if !cwd.trim().is_empty() {
                    t["cwd"] = toml_edit::value(cwd);
                }
            }

            if let Some(env) = obj.get("env").and_then(|v| v.as_object()) {
                let mut env_tbl = Table::new();
                for (k, v) in env.iter() {
                    if let Some(s) = v.as_str() {
                        env_tbl[&k[..]] = toml_edit::value(s);
                    }
                }
                if !env_tbl.is_empty() {
                    t["env"] = Item::Table(env_tbl);
                }
            }
        }
        CodexMcpTransport::StreamableHttp => {
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            t["url"] = toml_edit::value(url);

            // The unified spec stores `headers`; Codex reads `http_headers`.
            // Accept either spelling so a spec imported with Codex's own key
            // does not silently lose its authentication headers.
            let headers = obj
                .get("headers")
                .and_then(|v| v.as_object())
                .or_else(|| obj.get("http_headers").and_then(|v| v.as_object()));
            if let Some(headers) = headers {
                let mut h_tbl = Table::new();
                for (k, v) in headers.iter() {
                    if let Some(s) = v.as_str() {
                        h_tbl[&k[..]] = toml_edit::value(s);
                    }
                }
                if !h_tbl.is_empty() {
                    t["http_headers"] = Item::Table(h_tbl);
                }
            }
        }
    }

    for (key, value) in obj {
        if core_fields.contains(&key.as_str()) {
            continue;
        }
        // 只记录字段名：未知字段同样可能携带 token / secret。
        if !CODEX_MCP_SHARED_FIELDS.contains(&key.as_str())
            && !transport_fields.contains(&key.as_str())
        {
            log::warn!(
                "跳过 Codex 不识别的 MCP 字段 '{key}'（值已省略，strict-config 会拒绝未知键）"
            );
            continue;
        }
        if let Some(toml_item) = json_value_to_toml_item(value, key) {
            t[&key[..]] = toml_item;
            log::debug!("已转换扩展字段 '{key}'（值已省略）");
        }
    }

    // W4: Codex 0.156+ rejects the whole config.toml when
    // `oauth.authorization_server_issuer` is set without `auth = "ema_auth"`
    // (`config/src/mcp_types.rs`, rust-v0.157.0).
    if t.get("auth").and_then(toml_edit::Item::as_str) != Some("ema_auth") {
        let mut oauth_now_empty = false;
        if let Some(oauth) = t
            .get_mut("oauth")
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            if oauth.remove("authorization_server_issuer").is_some() {
                log::warn!(
                    "已移除 MCP 字段 oauth.authorization_server_issuer：Codex 要求它与 auth = \"ema_auth\" 同时出现"
                );
                oauth_now_empty = oauth.is_empty();
            }
        }
        if oauth_now_empty {
            t.remove("oauth");
        }
    }

    Ok(t)
}

// Adapted from farion1231/cc-switch e752202c93 (MIT). Keep Grok Build's
// shared converter and the original multi-client specification unchanged.
fn codex_server_table(spec: &Value) -> Result<toml_edit::Table, AppError> {
    let Some(ms) = spec.get("toolCallTimeoutMs") else {
        return json_server_to_toml_table(spec);
    };
    let mut normalized = spec.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("toolCallTimeoutMs");
        if !obj.contains_key("tool_timeout_sec") {
            if let Some(seconds) = ms
                .as_f64()
                .map(|n| n / 1000.0)
                .filter(|n| std::time::Duration::try_from_secs_f64(*n).is_ok_and(|d| !d.is_zero()))
            {
                obj.insert("tool_timeout_sec".into(), json!(seconds));
            }
        }
    }
    json_server_to_toml_table(&normalized)
}

/// 06B write preview: the `[mcp_servers.<id>]` section a projection would
/// write for `spec`, with every `env`/header value replaced by `mask`.
/// Returns `(section header, TOML text)`.
#[allow(dead_code)]
pub fn codex_mcp_section_preview(
    id: &str,
    spec: &Value,
    mask: impl Fn(&str) -> String,
) -> Result<(String, String), AppError> {
    check_codex_server_id(id)?;
    let mut masked = spec.clone();
    for key in ["env", "headers", "http_headers"] {
        if let Some(map) = masked.get_mut(key).and_then(Value::as_object_mut) {
            for value in map.values_mut() {
                if let Some(text) = value.as_str() {
                    *value = Value::String(mask(text));
                }
            }
        }
    }
    if let Some(args) = masked.get_mut("args").and_then(Value::as_array_mut) {
        let mut mask_next = false;
        for arg in args.iter_mut() {
            if let Some(text) = arg.as_str() {
                if mask_next {
                    *arg = Value::String(mask(text));
                    mask_next = false;
                    continue;
                }
                let lower = text.to_ascii_lowercase();
                if lower == "--key"
                    || lower == "--api-key"
                    || lower == "--token"
                    || lower == "--secret"
                    || lower == "--password"
                {
                    mask_next = true;
                } else if let Some((flag, val)) = text.split_once('=') {
                    let flag_lower = flag.to_ascii_lowercase();
                    if flag_lower.contains("key")
                        || flag_lower.contains("token")
                        || flag_lower.contains("secret")
                        || flag_lower.contains("password")
                        || flag_lower.contains("auth")
                    {
                        *arg = Value::String(format!("{flag}={}", mask(val)));
                    }
                }
            }
        }
    }
    if let Some(url_val) = masked.get("url").and_then(Value::as_str) {
        if let Ok(mut parsed) = url::Url::parse(url_val) {
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some(&mask("***")));
                masked["url"] = Value::String(parsed.to_string());
            }
        }
    }
    let mut doc = toml_edit::DocumentMut::new();
    let mut servers = toml_edit::Table::new();
    servers.set_implicit(true);
    servers.insert(id, toml_edit::Item::Table(codex_server_table(&masked)?));
    doc.insert("mcp_servers", toml_edit::Item::Table(servers));
    let text = doc.to_string();
    let header = text
        .lines()
        .find(|line| line.starts_with("[mcp_servers"))
        .unwrap_or_default()
        .to_string();
    Ok((header, text))
}

/// Whether Chimera++ owns the live `[mcp_servers.<id>]` entry (MH-24 ledger).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CodexMcpProjection {
    /// Written by us and unchanged since.
    Managed,
    /// Live has an entry with this id that we did not write; left alone.
    Conflict,
    /// Not in live config.toml from us.
    NotProjected,
}

impl CodexMcpLedger {
    pub fn projection(&self, id: &str) -> CodexMcpProjection {
        if self.conflicts.contains(id) {
            CodexMcpProjection::Conflict
        } else if self.servers.contains_key(id) {
            CodexMcpProjection::Managed
        } else {
            CodexMcpProjection::NotProjected
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_preview_masks_env_and_names_the_section() {
        let (header, text) = codex_mcp_section_preview(
            "github",
            &json!({
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": {"GITHUB_PERSONAL_ACCESS_TOKEN": "ghp_secretvaluea91f"},
                "enabled": false
            }),
            |value| format!("••••{}", &value[value.len().saturating_sub(4)..]),
        )
        .unwrap();
        assert_eq!(header, "[mcp_servers.github]");
        assert!(text.contains("enabled = false"), "{text}");
        assert!(text.contains("••••a91f"), "{text}");
        assert!(!text.contains("ghp_secretvalue"), "{text}");
    }

    #[test]
    fn runtime_servers_are_not_imported_projected_or_deleted_by_an_old_ledger() {
        let entry: toml::Table = "command = 'sample'".parse().unwrap();
        for id in ["node_repl", "computer-use"] {
            assert!(codex_mcp_table_to_spec(id, &entry).is_none());
            let mut ledger = CodexMcpLedger::default();
            ledger.record(id, "previous".into());
            let spec = json!({"command":"sample"});
            assert!(sync_single_server_to_codex(&mut ledger, id, &spec).is_err());
            assert!(codex_mcp_section_preview(id, &spec, str::to_owned).is_err());
            remove_server_from_codex(&mut ledger, id, Some(&spec)).unwrap();
            assert_eq!(ledger.projection(id), CodexMcpProjection::NotProjected);
        }
        assert!(codex_mcp_table_to_spec("user-node_repl", &entry).is_some());
    }

    #[test]
    fn explicit_milliseconds_project_only_to_codex_and_preserve_native_seconds() {
        for spec in [
            json!({"url":"https://example.com/mcp","toolCallTimeoutMs":250}),
            json!({"command":"sample","toolCallTimeoutMs":250}),
        ] {
            let table = codex_server_table(&spec).unwrap();
            assert_eq!(table["tool_timeout_sec"].as_float(), Some(0.25));
            assert!(!table.contains_key("toolCallTimeoutMs"));
            assert_eq!(spec["toolCallTimeoutMs"], 250);
            let shared = json_server_to_toml_table(&spec).unwrap();
            assert!(!shared.contains_key("tool_timeout_sec"));
            let (_, preview) = codex_mcp_section_preview("sample", &spec, str::to_owned).unwrap();
            assert!(preview.contains("tool_timeout_sec = 0.25"));
        }
        let explicit = json!({"command":"sample","toolCallTimeoutMs":2000,"tool_timeout_sec":30});
        assert_eq!(
            codex_server_table(&explicit).unwrap()["tool_timeout_sec"].as_integer(),
            Some(30)
        );
        for invalid in [
            json!(0),
            json!(-1),
            json!("1000"),
            json!(1e100),
            Value::Null,
        ] {
            let table =
                codex_server_table(&json!({"command":"sample","toolCallTimeoutMs":invalid}))
                    .unwrap();
            assert!(!table.contains_key("tool_timeout_sec"));
            assert!(!table.contains_key("toolCallTimeoutMs"));
        }
    }

    #[test]
    fn http_headers_are_only_written_to_codex_http_headers() {
        let table = json_server_to_toml_table(&json!({
            "type": "http",
            "url": "https://mcp.example.com",
            "headers": {
                "Authorization": "Bearer top-secret",
                "X-Api-Key": "also-secret"
            },
            "startup_timeout_sec": 30
        }))
        .unwrap();

        let headers = table
            .get("http_headers")
            .and_then(|item| item.as_table())
            .expect("Codex http_headers table should be written");
        assert_eq!(
            headers.get("Authorization").and_then(|item| item.as_str()),
            Some("Bearer top-secret")
        );
        assert!(
            table.get("headers").is_none(),
            "legacy headers must not be emitted a second time"
        );
        assert_eq!(
            table
                .get("startup_timeout_sec")
                .and_then(|item| item.as_integer()),
            Some(30)
        );
        assert!(
            table.get("type").is_none(),
            "Codex has no `type` key; strict-config rejects it as unknown"
        );
    }

    #[test]
    fn http_spec_with_codex_native_http_headers_key_keeps_headers() {
        let table = json_server_to_toml_table(&json!({
            "type": "http",
            "url": "https://mcp.example.com",
            "http_headers": { "Authorization": "Bearer top-secret" }
        }))
        .unwrap();
        let headers = table
            .get("http_headers")
            .and_then(|item| item.as_table())
            .expect("http_headers spelled Codex-style must survive");
        assert_eq!(
            headers.get("Authorization").and_then(|item| item.as_str()),
            Some("Bearer top-secret")
        );
    }

    #[test]
    fn transport_without_command_or_url_is_rejected_before_write() {
        // Each of these would make Codex reject the WHOLE config.toml
        // ("invalid transport" / "missing field"), so the writer must fail
        // instead of producing the table.
        for spec in [
            json!({ "type": "stdio" }),
            json!({ "type": "stdio", "command": "   " }),
            json!({ "type": "http" }),
            json!({ "type": "sse", "url": "" }),
            json!({ "args": ["--flag"] }),
            json!({}),
        ] {
            assert!(
                json_server_to_toml_table(&spec).is_err(),
                "spec must be rejected: {spec}"
            );
        }
    }

    #[test]
    fn oauth_issuer_without_ema_auth_is_dropped_before_write() {
        let table = json_server_to_toml_table(&json!({
            "url": "https://mcp.example.com",
            "oauth": { "authorization_server_issuer": "https://as.example" }
        }))
        .unwrap();
        assert!(
            table.get("oauth").is_none(),
            "an emptied oauth table is dropped"
        );

        let table = json_server_to_toml_table(&json!({
            "url": "https://mcp.example.com",
            "oauth": { "authorization_server_issuer": "https://as.example", "client_id": "cid" }
        }))
        .unwrap();
        let oauth = table
            .get("oauth")
            .and_then(|item| item.as_table_like())
            .unwrap();
        assert!(oauth.get("authorization_server_issuer").is_none());
        assert_eq!(
            oauth.get("client_id").and_then(|item| item.as_str()),
            Some("cid")
        );

        let table = json_server_to_toml_table(&json!({
            "url": "https://mcp.example.com",
            "auth": "ema_auth",
            "oauth": { "authorization_server_issuer": "https://as.example" }
        }))
        .unwrap();
        assert_eq!(
            table
                .get("oauth")
                .and_then(|item| item.as_table_like())
                .and_then(|oauth| oauth.get("authorization_server_issuer"))
                .and_then(|item| item.as_str()),
            Some("https://as.example"),
            "with auth = \"ema_auth\" the issuer is valid and kept"
        );
    }

    #[test]
    fn unknown_transport_type_is_rejected_before_write() {
        let err = json_server_to_toml_table(&json!({
            "type": "websocket",
            "url": "wss://mcp.example.com"
        }))
        .expect_err("unknown transport must not be written");
        assert!(err.to_string().contains("websocket"), "got: {err}");
    }

    #[test]
    fn transport_is_inferred_from_command_or_url_when_type_is_absent() {
        let stdio = json_server_to_toml_table(&json!({ "command": "npx", "args": ["-y", "x"] }))
            .expect("command implies stdio");
        assert_eq!(
            stdio.get("command").and_then(|item| item.as_str()),
            Some("npx")
        );
        assert!(stdio.get("url").is_none());

        let http = json_server_to_toml_table(&json!({ "url": "https://mcp.example.com/mcp" }))
            .expect("url implies streamable http");
        assert_eq!(
            http.get("url").and_then(|item| item.as_str()),
            Some("https://mcp.example.com/mcp")
        );
        assert!(http.get("command").is_none());
    }

    #[test]
    fn cross_transport_and_codex_unknown_keys_are_not_written() {
        // `url`/`http_headers` on a stdio table are hard Codex errors
        // ("url is not supported for stdio"); `timeout`/`verify_ssl` are
        // unknown to Codex and fail --strict-config. Codex-known optional
        // keys must still be projected.
        let table = json_server_to_toml_table(&json!({
            "type": "stdio",
            "command": "uvx",
            "url": "https://leak.example",
            "http_headers": { "Authorization": "Bearer nope" },
            "timeout": 30,
            "verify_ssl": false,
            "startup_timeout_sec": 20,
            "enabled_tools": ["read_file"],
            "cwd": "/srv"
        }))
        .unwrap();

        for forbidden in ["type", "url", "http_headers", "timeout", "verify_ssl"] {
            assert!(
                table.get(forbidden).is_none(),
                "`{forbidden}` must not reach Codex config"
            );
        }
        assert_eq!(
            table
                .get("startup_timeout_sec")
                .and_then(|item| item.as_integer()),
            Some(20)
        );
        assert!(table.get("enabled_tools").is_some());
        assert_eq!(
            table.get("cwd").and_then(|item| item.as_str()),
            Some("/srv")
        );

        let http = json_server_to_toml_table(&json!({
            "type": "http",
            "url": "https://mcp.example.com",
            "args": ["--should-not-leak"],
            "env": { "TOKEN": "x" },
            "bearer_token_env_var": "MCP_TOKEN"
        }))
        .unwrap();
        assert!(http.get("args").is_none(), "args is a stdio-only key");
        assert!(http.get("env").is_none(), "env is a stdio-only key");
        assert_eq!(
            http.get("bearer_token_env_var")
                .and_then(|item| item.as_str()),
            Some("MCP_TOKEN")
        );
    }

    #[test]
    fn import_infers_transport_for_codex_native_tables() {
        // Codex itself never writes `type`; a native `url = ...` table used to
        // be read as stdio and dropped for lacking `command`.
        let root: toml::Table = toml::from_str(
            r#"
[mcp_servers.remote]
url = "https://mcp.example.com/mcp"
bearer_token_env_var = "MCP_TOKEN"

[mcp_servers.remote.http_headers]
X-Team = "core"

[mcp_servers.local]
command = "npx"
args = ["-y", "server"]

[mcp_servers.legacy_sse]
type = "sse"
url = "https://sse.example.com"

[mcp_servers.newer]
type = "streamable_http"
url = "https://new.example.com/mcp"
"#,
        )
        .unwrap();
        let servers = root["mcp_servers"].as_table().unwrap();

        let remote = codex_mcp_table_to_spec("remote", servers["remote"].as_table().unwrap())
            .expect("url table imports");
        assert_eq!(remote["type"], "http");
        assert_eq!(remote["url"], "https://mcp.example.com/mcp");
        assert_eq!(remote["headers"]["X-Team"], "core");
        assert_eq!(remote["bearer_token_env_var"], "MCP_TOKEN");
        validate_server_spec(&remote).expect("imported http spec validates");

        let local = codex_mcp_table_to_spec("local", servers["local"].as_table().unwrap())
            .expect("command table imports");
        assert_eq!(local["type"], "stdio");
        assert_eq!(local["command"], "npx");

        let legacy =
            codex_mcp_table_to_spec("legacy_sse", servers["legacy_sse"].as_table().unwrap())
                .expect("explicit sse type is honoured");
        assert_eq!(legacy["type"], "sse");

        let newer = codex_mcp_table_to_spec("newer", servers["newer"].as_table().unwrap())
            .expect("streamable_http maps to http");
        assert_eq!(newer["type"], "http");
    }
}
