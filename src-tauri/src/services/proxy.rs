//! 代理服务业务逻辑层
//!
//! 提供代理服务器的启动、停止和配置管理

mod desktop;

use crate::app_config::AppType;
use crate::config::cas::AppliedChangeset;
use crate::config::{get_claude_settings_path, read_json_file, write_json_file};
use crate::database::{Database, ProviderUpdateSelection};
use crate::provider::Provider;
use crate::proxy::provider_router::RouteRevisions;
use crate::proxy::server::ProxyServer;
use crate::proxy::switch_lock::SwitchLockManager;
use crate::proxy::types::*;
use crate::services::provider::{
    build_effective_settings_with_common_config, write_live_with_common_config, LiveSnapshot,
};
use serde_json::{json, Map, Value};
use std::str::FromStr;
use std::sync::Arc;
use tauri::Emitter;
use tokio::sync::{Mutex, RwLock};

/// The bare placeholder older versions wrote into taken-over live configs. Live
/// configs now carry the install's proxy token (`PROXY_MANAGED.<secret>`); tests
/// still use this value because `proxy_token()` returns it there.
#[cfg(test)]
const PROXY_TOKEN_PLACEHOLDER: &str = "PROXY_MANAGED";

use crate::proxy::local_auth::{is_proxy_token, proxy_token};

/// 代理接管模式下需要从 Claude Live 配置中移除的"模型覆盖"字段。
///
/// 原因：接管模式下 `*_MODEL` 必须由 CC Switch 写成稳定的 Claude 角色别名，
/// 再由本地代理映射到当前供应商真实模型；`*_MODEL_NAME` 也需要同步接管，
/// 否则 Claude Code 模型菜单会残留上一个供应商的显示名称。
const CLAUDE_MODEL_OVERRIDE_ENV_KEYS: [&str; 12] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_REASONING_MODEL", // legacy: 已废弃，但旧配置可能残留
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_SMALL_FAST_MODEL", // Legacy key (已废弃)：历史版本使用该字段区分 small/fast 模型
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

const CLAUDE_TAKEOVER_HAIKU_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_TAKEOVER_SONNET_MODEL: &str = "claude-sonnet-4-6";
const CLAUDE_TAKEOVER_OPUS_MODEL: &str = "claude-opus-4-8";
const CLAUDE_TAKEOVER_FABLE_MODEL: &str = "claude-fable-5";
// 写给 Claude Code 时沿用文档示例的大写形式；解析侧大小写不敏感。
const CLAUDE_ONE_M_MARKER_FOR_CLIENT: &str = "[1M]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeTakeoverAuthPolicy {
    PreserveExistingOrAuthToken,
    ManagedAccount { keep_auth_token: bool },
}

#[derive(Clone)]
pub struct ProxyService {
    db: Arc<Database>,
    server: Arc<RwLock<Option<ProxyServer>>>,
    /// AppHandle，用于传递给 ProxyServer 以支持故障转移时的 UI 更新
    app_handle: Arc<RwLock<Option<tauri::AppHandle>>>,
    switch_locks: SwitchLockManager,
    /// Serializes the shared proxy process lifecycle across all applications.
    /// Lock ordering is always lifecycle -> per-app switch lock.
    lifecycle_lock: Arc<Mutex<()>>,
    // Origin of the last successful start. The lifecycle lock protects changes.
    // Keep it through compensation restarts; an explicit start takes ownership.
    auto_started: Arc<std::sync::atomic::AtomicBool>,
    /// Per-app monotonic route revision counter shared with running ProxyServer/ProviderRouter.
    // Adapted from farion1231/cc-switch e8eb86d3 (MIT)
    route_revisions: Arc<RouteRevisions>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HotSwitchOutcome {
    pub logical_target_changed: bool,
}

impl ProxyService {
    pub fn new(db: Arc<Database>) -> Self {
        // Live configs are written with this install's token, so it must exist
        // before the first takeover write, not only once a server is built.
        if let Err(error) = crate::proxy::local_auth::ensure_proxy_token(&db) {
            log::error!("[Proxy] 无法创建本地代理令牌: {error}");
        }
        Self {
            db,
            server: Arc::new(RwLock::new(None)),
            app_handle: Arc::new(RwLock::new(None)),
            switch_locks: SwitchLockManager::new(),
            lifecycle_lock: Arc::new(Mutex::new(())),
            auto_started: Arc::default(),
            route_revisions: Arc::new(RouteRevisions::new()),
        }
    }

    pub(crate) fn route_revision(&self, app_type: &str) -> u64 {
        self.route_revisions.get(app_type)
    }

    pub(crate) fn advance_route_revision(&self, app_type: &str) -> u64 {
        self.route_revisions.advance(app_type)
    }

    #[cfg(test)]
    fn apply_claude_takeover_fields(config: &mut Value, proxy_url: &str) {
        Self::apply_claude_takeover_fields_with_policy(
            config,
            proxy_url,
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken,
        );
    }

    fn apply_claude_takeover_fields_for_provider(
        config: &mut Value,
        proxy_url: &str,
        provider: &Provider,
    ) {
        let auth_policy = if provider.uses_managed_account_auth() {
            // Codex 系（含仅凭 base_url 识别、无 provider_type meta 的）必须保留
            // ANTHROPIC_AUTH_TOKEN 占位符：Claude Code 缺该键会弹登录提示（#3784）。
            // Copilot 维持仅 API_KEY 占位，避免与 /login 管理的 key 冲突（#1049）。
            ClaudeTakeoverAuthPolicy::ManagedAccount {
                keep_auth_token: !provider.is_github_copilot(),
            }
        } else {
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken
        };
        // Copilot/Codex 接管时 live config 可能还是旧供应商；显示模型必须跟随目标 provider。
        let takeover_model_fields = if provider.uses_managed_account_auth() {
            Self::build_claude_takeover_model_fields(&provider.settings_config)
        } else {
            Self::build_claude_takeover_model_fields(config)
        };

        Self::apply_claude_takeover_fields_with_policy_and_models(
            config,
            proxy_url,
            auth_policy,
            takeover_model_fields,
        );
    }

    #[cfg(test)]
    fn apply_claude_takeover_fields_with_policy(
        config: &mut Value,
        proxy_url: &str,
        auth_policy: ClaudeTakeoverAuthPolicy,
    ) {
        // 必须在 remove/insert 前 snapshot：避免读到自己刚写入的接管别名。
        let takeover_model_fields = Self::build_claude_takeover_model_fields(config);

        Self::apply_claude_takeover_fields_with_policy_and_models(
            config,
            proxy_url,
            auth_policy,
            takeover_model_fields,
        );
    }

    fn apply_claude_takeover_fields_with_policy_and_models(
        config: &mut Value,
        proxy_url: &str,
        auth_policy: ClaudeTakeoverAuthPolicy,
        takeover_model_fields: Vec<(&'static str, String)>,
    ) {
        if !config.is_object() {
            *config = json!({});
        }

        let root = config
            .as_object_mut()
            .expect("Claude config should be normalized to an object");
        let env = root.entry("env".to_string()).or_insert_with(|| json!({}));
        if !env.is_object() {
            *env = json!({});
        }

        let env = env
            .as_object_mut()
            .expect("Claude env should be normalized to an object");
        env.insert("ANTHROPIC_BASE_URL".to_string(), json!(proxy_url));

        for key in CLAUDE_MODEL_OVERRIDE_ENV_KEYS {
            env.remove(key);
        }

        for (key, value) in takeover_model_fields {
            env.insert(key.to_string(), Value::String(value));
        }

        let token_keys = [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ];

        match auth_policy {
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken => {
                let mut replaced_any = false;
                for key in token_keys {
                    if env.contains_key(key) {
                        env.insert(key.to_string(), json!(proxy_token()));
                        replaced_any = true;
                    }
                }

                if !replaced_any {
                    env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), json!(proxy_token()));
                }
            }
            ClaudeTakeoverAuthPolicy::ManagedAccount { keep_auth_token } => {
                for key in token_keys {
                    env.remove(key);
                }
                // 只注入一个认证键：两者同时存在会触发 Claude Code 的
                // "Both ANTHROPIC_AUTH_TOKEN and ANTHROPIC_API_KEY set" 警告（#4919）。
                // - Codex 系保留 AUTH_TOKEN：缺该键 Claude Code 会弹登录提示（#3784）。
                //   无条件注入而非"已存在才保留"：热切换路径传入的是 provider
                //   settings（预设不含该键），且旧版接管已把存量用户 live 中的键删光。
                // - Copilot 仅 API_KEY：避免与 /login 管理的 key 冲突（#1049）。
                if keep_auth_token {
                    env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), json!(proxy_token()));
                } else {
                    env.insert("ANTHROPIC_API_KEY".to_string(), json!(proxy_token()));
                }
            }
        }
    }

    fn build_claude_takeover_model_fields(config: &Value) -> Vec<(&'static str, String)> {
        let Some(env) = config.get("env").and_then(Value::as_object) else {
            return Vec::new();
        };

        let default_model = Self::claude_env_string(env, "ANTHROPIC_MODEL");
        let small_fast_model = Self::claude_env_string(env, "ANTHROPIC_SMALL_FAST_MODEL");
        let haiku_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .or(small_fast_model)
            .or(default_model);
        let sonnet_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_SONNET_MODEL")
            .or(default_model)
            .or(small_fast_model);
        let opus_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_OPUS_MODEL")
            .or(default_model)
            .or(small_fast_model);
        // Fable 未配置时不写稳定别名；映射侧会 fable→opus 降级（与官方一致）。
        let fable_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_FABLE_MODEL");

        let subagent_model = Self::claude_env_string(env, "CLAUDE_CODE_SUBAGENT_MODEL");

        let mut fields = Vec::with_capacity(9);
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            CLAUDE_TAKEOVER_HAIKU_MODEL,
            false,
            haiku_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            CLAUDE_TAKEOVER_SONNET_MODEL,
            true,
            sonnet_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            CLAUDE_TAKEOVER_OPUS_MODEL,
            true,
            opus_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
            CLAUDE_TAKEOVER_FABLE_MODEL,
            true,
            fable_model,
        );
        if let Some(subagent_model) = subagent_model {
            fields.push(("CLAUDE_CODE_SUBAGENT_MODEL", subagent_model.to_string()));
        }
        fields
    }

    fn push_claude_takeover_role_fields(
        fields: &mut Vec<(&'static str, String)>,
        env: &Map<String, Value>,
        model_key: &'static str,
        name_key: &'static str,
        takeover_model: &'static str,
        supports_one_m: bool,
        upstream_model: Option<&str>,
    ) {
        let Some(upstream_model) = upstream_model else {
            return;
        };

        let mut client_model = takeover_model.to_string();
        if supports_one_m && Self::has_claude_one_m_marker(upstream_model) {
            client_model.push_str(CLAUDE_ONE_M_MARKER_FOR_CLIENT);
        }
        fields.push((model_key, client_model));

        let display_name = Self::claude_env_string(env, name_key)
            .map(str::to_string)
            .unwrap_or_else(|| Self::strip_claude_one_m_marker(upstream_model));
        if !display_name.is_empty() {
            fields.push((name_key, display_name));
        }
    }

    fn claude_env_string<'a>(env: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        env.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn has_claude_one_m_marker(model: &str) -> bool {
        model
            .trim_end()
            .to_ascii_lowercase()
            .ends_with(crate::claude_desktop_config::ONE_M_CONTEXT_MARKER)
    }

    fn strip_claude_one_m_marker(model: &str) -> String {
        crate::proxy::model_mapper::strip_one_m_suffix_for_upstream(model)
            .trim()
            .to_string()
    }

    fn claude_provider_with_effective_settings(
        &self,
        provider: &Provider,
    ) -> Result<Provider, String> {
        let mut effective_provider = provider.clone();
        effective_provider.settings_config = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::Claude,
            provider,
        )
        .map_err(|e| format!("构建 claude 有效配置失败: {e}"))?;
        Ok(effective_provider)
    }

    pub async fn sync_claude_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        let effective_provider = self.claude_provider_with_effective_settings(provider)?;
        let mut effective_settings = effective_provider.settings_config.clone();
        let (proxy_url, _) = self.build_proxy_urls().await?;

        Self::apply_claude_takeover_fields_for_provider(
            &mut effective_settings,
            &proxy_url,
            &effective_provider,
        );
        self.write_claude_live(&effective_settings)?;
        Ok(())
    }

    pub async fn sync_codex_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        self.sync_codex_live_from_provider_while_proxy_active_receipted(provider)
            .await
            .map(|_| ())
    }

    async fn sync_codex_live_from_provider_while_proxy_active_receipted(
        &self,
        provider: &Provider,
    ) -> Result<AppliedChangeset, String> {
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
        let existing_live = Self::codex_settings_from_snapshots(&snapshots)?;
        let mut effective_settings = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::Codex,
            provider,
        )
        .map_err(|e| format!("构建 codex 有效配置失败: {e}"))?;
        self.project_codex_line_onto_existing(&mut effective_settings, &existing_live, provider)?;
        let (_, proxy_codex_base_url) = self.build_proxy_urls().await?;

        Self::apply_codex_takeover_fields_for_provider(
            &mut effective_settings,
            &proxy_codex_base_url,
            provider,
        )?;

        self.write_codex_takeover_live_for_provider(&effective_settings, Some(provider), snapshots)
    }

    pub async fn sync_grok_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        let existing_live = self.read_grok_live().ok();
        let mut effective_settings = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::GrokBuild,
            provider,
        )
        .map_err(|e| format!("构建 Grok Build 有效配置失败: {e}"))?;
        if let Some(existing_live) = existing_live.as_ref() {
            Self::preserve_toml_mcp_servers_from_existing_config(
                &mut effective_settings,
                existing_live,
            )?;
        }
        let (proxy_url, _) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));
        Self::apply_grok_takeover_fields(&mut effective_settings, &proxy_grok_base_url)?;
        self.write_grok_live(&effective_settings)
    }

    pub async fn sync_gemini_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        let mut effective = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::Gemini,
            provider,
        )
        .map_err(|e| e.to_string())?;
        let (url, _) = self.build_proxy_urls().await?;
        if !effective.get("env").is_some_and(Value::is_object) {
            effective["env"] = json!({});
        }
        effective["env"]["GOOGLE_GEMINI_BASE_URL"] = json!(url);
        effective["env"]["GEMINI_API_KEY"] = json!(proxy_token());
        self.write_gemini_live(&effective)?;
        // Gemini common config can also target settings.json. Preserve all
        // unrelated settings, including client-owned MCP and OAuth fields.
        if let Some(config) = effective.get("config").and_then(Value::as_object) {
            let path = crate::gemini_config::get_gemini_settings_path();
            let mut settings: Value = if path.exists() {
                read_json_file(&path).map_err(|e| e.to_string())?
            } else {
                json!({})
            };
            settings
                .as_object_mut()
                .ok_or("Gemini settings.json 必须是对象")?
                .extend(config.clone());
            write_json_file(&path, &settings).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn get_current_provider_for_app(&self, app_type: &AppType) -> Result<Option<Provider>, String> {
        let Some(current_id) = crate::settings::get_effective_current_provider(&self.db, app_type)
            .map_err(|e| format!("获取 {app_type:?} 当前供应商失败: {e}"))?
        else {
            return Ok(None);
        };

        self.db
            .get_provider_by_id(&current_id, app_type.as_str())
            .map_err(|e| format!("读取 {app_type:?} 当前供应商失败: {e}"))
    }

    pub(crate) async fn refresh_active_target_from_current_provider(&self, app_type: &AppType) {
        let Ok(provider) = self.get_current_provider_for_app(app_type) else {
            return;
        };
        if let Some(server) = self.server.read().await.as_ref() {
            match provider {
                Some(provider) => {
                    server
                        .set_active_target(app_type.as_str(), &provider.id, &provider.name)
                        .await
                }
                None => server.clear_active_target(app_type.as_str()).await,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn rollback_hot_switch_preparation(
        &self,
        app_type: &AppType,
        previous_selection: Option<&ProviderUpdateSelection>,
        previous_provider_id: Option<&str>,
        should_sync_backup: bool,
        live_taken_over: bool,
        previous_codex_live: Option<&LiveSnapshot>,
        codex_receipts: Vec<AppliedChangeset>,
    ) -> Result<(), String> {
        if !should_sync_backup {
            return Self::rollback_codex_live_writes(codex_receipts);
        }

        let mut errors = Vec::new();
        if let Err(error) = Self::rollback_codex_live_writes(codex_receipts) {
            errors.push(error);
        }
        if let Some(selection) = previous_selection {
            if let Err(error) = self
                .db
                .restore_provider_update_selection(app_type.as_str(), selection)
            {
                errors.push(format!("恢复原供应商选择和备份失败: {error}"));
            }
        }

        if matches!(app_type, AppType::Codex) {
            // Only receipts may undo Codex writes. This snapshot is a read-only
            // consistency check; it must never overwrite a concurrent edit.
            if let Some(previous_live) = previous_codex_live {
                if let Err(error) = previous_live.restore_after_failed_write() {
                    errors.push(format!("核对原 Codex Live 配置失败: {error}"));
                }
            }
        } else if let Some(previous_provider_id) = previous_provider_id {
            match self
                .db
                .get_provider_by_id(previous_provider_id, app_type.as_str())
            {
                Ok(Some(previous_provider)) => {
                    let live_result = if matches!(app_type, AppType::Claude) {
                        self.sync_claude_live_from_provider_while_proxy_active(&previous_provider)
                            .await
                    } else if live_taken_over && matches!(app_type, AppType::GrokBuild) {
                        self.sync_grok_live_from_provider_while_proxy_active(&previous_provider)
                            .await
                    } else {
                        Ok(())
                    };
                    if let Err(error) = live_result {
                        errors.push(format!("恢复原 Live 配置失败: {error}"));
                    }
                }
                Ok(None) => errors.push(format!(
                    "恢复原 Live 配置失败: 原供应商 {previous_provider_id} 不存在"
                )),
                Err(error) => errors.push(format!("读取原供应商失败: {error}")),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    fn require_current_provider_for_app(&self, app_type: &AppType) -> Result<Provider, String> {
        self.get_current_provider_for_app(app_type)?
            .ok_or_else(|| format!("{app_type:?} 当前供应商不存在，无法接管 Live 配置"))
    }

    /// 设置 AppHandle（在应用初始化时调用）
    pub fn set_app_handle(&self, handle: tauri::AppHandle) {
        futures::executor::block_on(async {
            *self.app_handle.write().await = Some(handle);
        });
    }

    pub(crate) async fn lock_switch_for_app(
        &self,
        app_type: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.switch_locks.lock_for_app(app_type).await
    }

    /// Acquire the shared proxy lifecycle lock. Callers that also need an app
    /// switch lock must acquire this lock first, then the per-app lock.
    pub(crate) async fn lock_lifecycle(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.lifecycle_lock.clone().lock_owned().await
    }

    /// 启动代理服务器
    pub async fn start(&self) -> Result<ProxyServerInfo, String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        let info = self.start_inner().await?;
        self.auto_started
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(info)
    }

    async fn start_inner(&self) -> Result<ProxyServerInfo, String> {
        // Publish the enabled flag and resolved port only after a successful bind.
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;

        // 3. 若已在运行：确保持久化状态（如需要）并返回当前信息
        if let Some(server) = self.server.read().await.as_ref() {
            let status = server.get_status().await;
            self.persist_started_listener(&config, status.port).await?;
            return Ok(ProxyServerInfo {
                address: status.address,
                port: status.port,
                // 无法精确取回首次启动时间，返回当前时间用于 UI 展示即可
                started_at: chrono::Utc::now().to_rfc3339(),
            });
        }

        // 4. 创建并启动服务器
        let app_handle = self.app_handle.read().await.clone();
        let server = ProxyServer::new_with_route_revisions(
            config.clone(),
            self.db.clone(),
            app_handle,
            self.route_revisions.clone(),
        );
        let info = server
            .start()
            .await
            .map_err(|e| format!("启动代理服务器失败: {e}"))?;
        if let Err(e) = self.persist_started_listener(&config, info.port).await {
            let _ = server.stop().await;
            return Err(e);
        }

        // 5. 保存服务器实例
        *self.server.write().await = Some(server);

        log::info!("代理服务器已启动: {}:{}", info.address, info.port);
        Ok(info)
    }

    async fn persist_started_listener(
        &self,
        config: &ProxyConfig,
        actual_port: u16,
    ) -> Result<(), String> {
        let mut resolved_config = self
            .db
            .get_global_proxy_config()
            .await
            .map_err(|error| format!("获取全局代理配置失败: {error}"))?;
        if resolved_config.proxy_enabled && config.listen_port != 0 {
            return Ok(());
        }
        resolved_config.proxy_enabled = true;
        if config.listen_port == 0 {
            resolved_config.listen_port = actual_port;
        }
        self.db
            .update_global_proxy_config(resolved_config)
            .await
            .map_err(|e| format!("保存代理启动状态失败: {e}"))
    }

    async fn start_before_takeover_if_ephemeral_port(&self) -> Result<bool, String> {
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;
        if config.listen_port != 0 || self.is_running().await {
            return Ok(false);
        }

        self.start_inner().await?;
        Ok(true)
    }

    /// 启动代理服务器（带 Live 配置接管）
    pub async fn start_with_takeover(&self) -> Result<ProxyServerInfo, String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        self.start_with_takeover_inner().await
    }

    async fn start_with_takeover_inner(&self) -> Result<ProxyServerInfo, String> {
        // 1. 备份各应用的 Live 配置
        self.backup_live_configs().await?;

        // 2. 同步 Live 配置中的 Token 到数据库（确保代理能读到最新的 Token）
        if let Err(e) = self.sync_live_to_providers().await {
            // 同步失败时尚未写入接管配置，但备份可能包含敏感信息，尽量清理
            if let Err(clean_err) = self.db.delete_all_live_backups().await {
                log::warn!("清理 Live 备份失败: {clean_err}");
            }
            return Err(e);
        }

        // 端口 0 需要先启动代理拿到 OS 分配的真实端口，否则接管 Live 配置会写出 :0。
        let started_proxy_before_takeover =
            match self.start_before_takeover_if_ephemeral_port().await {
                Ok(started) => started,
                Err(e) => {
                    if let Err(clean_err) = self.db.delete_all_live_backups().await {
                        log::warn!("清理 Live 备份失败: {clean_err}");
                    }
                    return Err(e);
                }
            };

        // 3. 在写入接管配置之前先落盘接管标志：
        //    这样即使在接管过程中断电/kill，下次启动也能检测到并自动恢复。
        if let Err(e) = self.db.set_live_takeover_active(true).await {
            if let Err(clean_err) = self.db.delete_all_live_backups().await {
                log::warn!("清理 Live 备份失败: {clean_err}");
            }
            if started_proxy_before_takeover {
                let _ = self.stop_inner().await;
            }
            return Err(format!("设置接管状态失败: {e}"));
        }

        // 4. 接管各应用的 Live 配置（写入代理地址，清空 Token）
        if let Err(e) = self.takeover_live_configs().await {
            // 接管失败（可能是部分写入），尝试恢复原始配置；若恢复失败则保留标志与备份，等待下次启动自动恢复。
            log::error!("接管 Live 配置失败，尝试恢复原始配置: {e}");
            match self.restore_live_configs().await {
                Ok(()) => {
                    let _ = self.db.set_live_takeover_active(false).await;
                    let _ = self.db.delete_all_live_backups().await;
                }
                Err(restore_err) => {
                    log::error!("恢复原始配置失败，将保留备份以便下次启动恢复: {restore_err}");
                }
            }
            if started_proxy_before_takeover {
                let _ = self.stop_inner().await;
            }
            return Err(e);
        }

        // 5. 启动代理服务器
        match self.start_inner().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 启动失败，恢复原始配置
                log::error!("代理启动失败，尝试恢复原始配置: {e}");
                match self.restore_live_configs().await {
                    Ok(()) => {
                        let _ = self.db.set_live_takeover_active(false).await;
                        let _ = self.db.delete_all_live_backups().await;
                    }
                    Err(restore_err) => {
                        log::error!("恢复原始配置失败，将保留备份以便下次启动恢复: {restore_err}");
                    }
                }
                if started_proxy_before_takeover {
                    let _ = self.stop_inner().await;
                }
                Err(e)
            }
        }
    }

    /// 获取各应用的接管状态（是否改写该应用的 Live 配置指向本地代理）
    pub async fn get_takeover_status(&self) -> Result<ProxyTakeoverStatus, String> {
        // 从 proxy_config.enabled 读取（优先），兼容旧的 live_backup 备份检测
        let claude_enabled = self
            .db
            .get_proxy_config_for_app("claude")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let codex_enabled = self
            .db
            .get_proxy_config_for_app("codex")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let gemini_enabled = self
            .db
            .get_proxy_config_for_app("gemini")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let grokbuild_enabled = self
            .db
            .get_proxy_config_for_app("grokbuild")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let opencode_enabled = false;

        Ok(ProxyTakeoverStatus {
            claude: claude_enabled,
            codex: codex_enabled,
            gemini: gemini_enabled,
            grokbuild: grokbuild_enabled,
            opencode: opencode_enabled,
        })
    }

    /// 为指定应用开启/关闭 Live 接管
    ///
    /// - 开启：自动启动代理服务，仅接管当前 app 的 Live 配置
    /// - 关闭：仅恢复当前 app 的 Live 配置；若无其它接管，则自动停止代理服务
    pub async fn set_takeover_for_app(&self, app_type: &str, enabled: bool) -> Result<(), String> {
        let app = AppType::from_str(app_type).map_err(|e| format!("无效的应用类型: {e}"))?;
        let _lifecycle_guard = self.lock_lifecycle().await;
        let _switch_guard = self.switch_locks.lock_for_app(app.as_str()).await;
        self.set_takeover_for_app_inner(&app, enabled).await
    }

    /// Reconcile takeover while the caller already owns the per-app switch lock.
    /// Keeping the routing transition and provider commit under one lock prevents
    /// concurrent UI/tray switches from observing and acting on stale state.
    pub(crate) async fn set_takeover_for_app_inner(
        &self,
        app: &AppType,
        enabled: bool,
    ) -> Result<(), String> {
        self.set_takeover_for_app_inner_receipted(app, enabled)
            .await
            .map(|_| ())
    }

    /// Successful Codex file writes in application order. The caller owns the
    /// lifecycle/per-app locks and must roll these back in reverse order if a
    /// later outer transaction fails, restoring its own DB/runtime metadata
    /// without replaying takeover. An error compensates its own file writes.
    pub(crate) async fn set_takeover_for_app_inner_receipted(
        &self,
        app: &AppType,
        enabled: bool,
    ) -> Result<Vec<AppliedChangeset>, String> {
        self.set_takeover_for_app_inner_receipted_with_target(app, enabled, None)
            .await
    }

    /// A fresh provider is staged before selection commits. Use that explicit
    /// target to prepare Codex/Grok Live without publishing a premature current ID.
    pub(crate) async fn set_takeover_for_app_inner_receipted_with_target(
        &self,
        app: &AppType,
        enabled: bool,
        staged_target: Option<&Provider>,
    ) -> Result<Vec<AppliedChangeset>, String> {
        self.takeover_transaction(app, enabled, staged_target, None)
            .await
    }

    pub(crate) async fn takeover_and_enable_failover_locked(
        &self,
        app: &AppType,
        first_id: &str,
    ) -> Result<(), String> {
        self.takeover_transaction(app, true, None, Some(first_id))
            .await
            .map(|_| ())
    }

    async fn takeover_transaction(
        &self,
        app: &AppType,
        enabled: bool,
        staged_target: Option<&Provider>,
        enable_p1: Option<&str>,
    ) -> Result<Vec<AppliedChangeset>, String> {
        let app_type_str = app.as_str();
        let previous_global = self
            .db
            .get_global_proxy_config()
            .await
            .map_err(|e| e.to_string())?;
        let previous_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;
        let previous_backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?;
        let previous_live = LiveSnapshot::capture(app)
            .map_err(|e| format!("捕获 {app_type_str} Live 配置快照失败，未执行路由切换: {e}"))?;
        let previous_proxy_running = self.is_running().await;
        let previous_global_takeover = self
            .db
            .is_live_takeover_active()
            .await
            .map_err(|e| format!("读取全局接管状态失败: {e}"))?;

        let mut codex_receipts = Vec::new();
        let result = async {
            self.set_takeover_for_app_apply(app, enabled, staged_target, &mut codex_receipts)
                .await?;
            if let Some(first_id) = enable_p1 {
                self.hot_switch_with_failover_locked(app_type_str, first_id, true)
                    .await?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(codex_receipts),
            Err(error) => {
                let mut rollback_errors = Vec::new();
                if let Err(rollback_error) = Self::rollback_codex_live_writes(codex_receipts) {
                    rollback_errors.push(rollback_error);
                }

                if let Some(snapshot) = previous_live.as_ref() {
                    if let Err(rollback_error) = snapshot.restore_after_failed_write() {
                        rollback_errors.push(format!("恢复 Live 快照失败: {rollback_error}"));
                    }
                }

                let backup_result = match previous_backup.as_ref() {
                    Some(backup) => {
                        self.db
                            .save_live_backup(app_type_str, &backup.original_config)
                            .await
                    }
                    None => self.db.delete_live_backup(app_type_str).await,
                };
                if let Err(rollback_error) = backup_result {
                    rollback_errors.push(format!("恢复 Live 备份记录失败: {rollback_error}"));
                }

                if let Err(rollback_error) =
                    self.db.update_proxy_config_for_app(previous_config).await
                {
                    rollback_errors.push(format!("恢复应用路由状态失败: {rollback_error}"));
                }
                if let Err(rollback_error) = self
                    .db
                    .set_live_takeover_active(previous_global_takeover)
                    .await
                {
                    rollback_errors.push(format!("恢复全局接管状态失败: {rollback_error}"));
                }

                if let Err(rollback_error) = self
                    .restore_runtime_state_inner(previous_proxy_running, &previous_global)
                    .await
                {
                    rollback_errors.push(rollback_error);
                }

                Err(if rollback_errors.is_empty() {
                    error
                } else {
                    format!("{error}；路由事务回滚失败: {}", rollback_errors.join("；"))
                })
            }
        }
    }

    /// Undo only writes proven by receipts. Stop on a conflict: an older
    /// receipt must not adopt a partially restored/new externally edited state.
    fn rollback_codex_live_writes(receipts: Vec<AppliedChangeset>) -> Result<(), String> {
        for receipt in receipts.into_iter().rev() {
            receipt
                .rollback()
                .map_err(|error| format!("回滚 Codex Live 写入失败: {error}"))?;
        }
        Ok(())
    }

    async fn set_takeover_for_app_apply(
        &self,
        app: &AppType,
        enabled: bool,
        staged_target: Option<&Provider>,
        codex_receipts: &mut Vec<AppliedChangeset>,
    ) -> Result<(), String> {
        let app_type_str = app.as_str();

        if enabled {
            // 1) 代理服务未运行则自动启动
            if !self.is_running().await {
                self.start_inner().await?;
                self.auto_started
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }

            // 2) 已接管则直接返回（幂等）；但如果缺少备份或占位符残留，需要重建接管
            let current_config = self
                .db
                .get_proxy_config_for_app(app_type_str)
                .await
                .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;

            let mut restore_existing_backup_before_takeover = false;
            if current_config.enabled {
                let has_backup = match self.db.get_live_backup(app_type_str).await {
                    Ok(v) => v.is_some(),
                    Err(e) => {
                        log::warn!("读取 {app_type_str} 备份失败（将继续重建接管）: {e}");
                        false
                    }
                };
                let live_matches_current_proxy =
                    match self.live_takeover_matches_current_proxy(app).await {
                        Ok(value) => value,
                        Err(e) => {
                            log::warn!("检测 {app_type_str} 接管配置失败（将继续重建接管）: {e}");
                            false
                        }
                    };

                // 必须 backup 存在，且 live 确实指向当前代理地址，才算真接管。
                // 只看占位符会把半接管/旧端口残留误判为可复用，导致开启接管后
                // live 文件仍停留在普通供应商配置。
                if has_backup && live_matches_current_proxy {
                    self.refresh_active_target_from_current_provider(app).await;
                    return Ok(());
                }
                restore_existing_backup_before_takeover = has_backup;

                log::warn!(
                    "{app_type_str} 标记为已接管，但 backup={has_backup} live_matches_current_proxy={live_matches_current_proxy}，正在重新接管并补齐 Live"
                );
            }

            // 3) 备份 Live 配置（严格：目标 app 不存在则报错）
            if restore_existing_backup_before_takeover {
                if matches!(app, AppType::Codex) {
                    let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                        .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
                    if let Some(backup) = self
                        .db
                        .get_live_backup(app_type_str)
                        .await
                        .map_err(|e| format!("读取 Codex Live 备份失败: {e}"))?
                    {
                        let mut config: Value = serde_json::from_str(&backup.original_config)
                            .map_err(|e| format!("解析 Codex 备份失败: {e}"))?;
                        if let Some(root) = config.as_object_mut() {
                            root.remove("auth");
                        }
                        codex_receipts
                            .push(self.write_codex_live_verbatim_observed(&config, snapshots)?);
                    }
                } else {
                    self.restore_live_config_for_app_inner(app).await?;
                }
            } else {
                self.backup_live_config_strict(app).await?;

                // 4) 同步 Live Token 到数据库（仅当前 app）
                if let Err(e) = self.sync_live_to_provider(app).await {
                    let _ = self.db.delete_live_backup(app_type_str).await;
                    return Err(e);
                }
            }

            // 5) 写入接管配置（仅当前 app）
            let takeover_result = self
                .takeover_live_config_strict_with_target(app, staged_target)
                .await;
            let takeover_error = match takeover_result {
                Ok(Some(receipt)) => {
                    codex_receipts.push(receipt);
                    None
                }
                Ok(None) => None,
                Err(error) => Some(error),
            };
            if let Some(e) = takeover_error {
                if matches!(app, AppType::Codex) {
                    // A failed CAS already compensates its own writes. Replaying
                    // the backup here would overwrite the external edit that
                    // rejected the commit. The outer transaction owns receipts.
                    return Err(e);
                }
                log::error!("{app_type_str} 接管 Live 配置失败，尝试恢复: {e}");
                match self.restore_live_config_for_app_inner(app).await {
                    Ok(()) => {
                        // 恢复成功才清理备份，避免失败场景下丢失唯一可回滚来源
                        let _ = self.db.delete_live_backup(app_type_str).await;
                    }
                    Err(restore_err) => {
                        log::error!(
                            "{app_type_str} 恢复 Live 配置失败，将保留备份以便下次启动恢复: {restore_err}"
                        );
                    }
                }
                return Err(e);
            }

            // 6) 设置 proxy_config.enabled = true
            let mut updated_config = self
                .db
                .get_proxy_config_for_app(app_type_str)
                .await
                .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;
            updated_config.enabled = true;
            self.db
                .update_proxy_config_for_app(updated_config)
                .await
                .map_err(|e| format!("设置 {app_type_str} enabled 状态失败: {e}"))?;
            self.advance_route_revision(app_type_str);

            // 7) 兼容旧逻辑：写入 any-of 标志（失败不影响功能）
            let _ = self.db.set_live_takeover_active(true).await;

            self.refresh_active_target_from_current_provider(app).await;

            // 8) Warn if the current provider is official (risk of account ban via proxy)
            if let Ok(Some(current_id)) =
                crate::settings::get_effective_current_provider(&self.db, app)
            {
                if let Ok(Some(provider)) = self.db.get_provider_by_id(&current_id, app_type_str) {
                    if provider.category.as_deref() == Some("official")
                        && !crate::services::provider::official_provider_supports_proxy_takeover(
                            app, &provider,
                        )
                    {
                        if let Some(handle) = self.app_handle.read().await.as_ref() {
                            let _ = handle.emit(
                                "proxy-official-warning",
                                serde_json::json!({
                                    "appType": app_type_str,
                                    "providerName": provider.name,
                                }),
                            );
                        }
                    }
                }
            }

            return Ok(());
        }

        // 关闭接管：检查 enabled 状态
        let current_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;

        // Do not trust the DB flag alone here. Older releases and interrupted
        // switches could leave a backup row or proxy placeholders in Live while
        // `enabled` was already false. Returning early in that state keeps Codex
        // pinned to a dead/local route, and official login then receives an HTML
        // error page instead of the expected JSON response.
        let has_backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?
            .is_some();
        // A brand-new/unlogged-in client can legitimately have no Live files.
        // In that state a disable reconciliation is already complete; do not ask
        // the ownership parser to read a config file that does not exist.
        let live_exists = LiveSnapshot::capture(app)
            .map_err(|e| format!("检查 {app_type_str} Live 配置是否存在失败: {e}"))?
            .as_ref()
            .is_some_and(LiveSnapshot::has_live_data);
        if !current_config.enabled && !has_backup && !live_exists {
            return Ok(());
        }

        let live_taken_over = self
            .live_takeover_owned_by_chimera(app)
            .map_err(|e| format!("核验 {app_type_str} Live 路由所有权失败: {e}"))?;
        if !current_config.enabled && !has_backup && !live_taken_over {
            return Ok(()); // 已完全释放，幂等返回
        }

        if !current_config.enabled {
            log::warn!(
                "{app_type_str} DB 标记为未接管，但 backup={has_backup} live_taken_over={live_taken_over}，正在强制清理残留接管状态"
            );
        }

        // 1) Only restore a backup when Live still carries an explicit takeover
        // marker. A backup row on its own can be an orphan from an older release;
        // replaying it over a healthy Live file could roll back a newer OAuth
        // login or overwrite a valid direct third-party configuration.
        if live_taken_over {
            // 必须走 with_fallback 版本：备份 → SSOT → 清理占位符 的三层兜底。
            self.restore_live_config_for_app_with_fallback_receipted(app, codex_receipts)
                .await?;
        } else if has_backup {
            log::warn!(
                "{app_type_str} 仅残留孤立 Live 备份，当前 Live 未被接管；保留当前 Live 并仅删除孤立备份"
            );
        }

        // 2) 删除该 app 的备份（避免长期存储敏感 Token）
        self.db
            .delete_live_backup(app_type_str)
            .await
            .map_err(|e| format!("删除 {app_type_str} Live 备份失败: {e}"))?;

        // 3) 设置 proxy_config.enabled = false
        let mut updated_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;
        updated_config.enabled = false;
        self.db
            .update_proxy_config_for_app(updated_config)
            .await
            .map_err(|e| format!("清除 {app_type_str} enabled 状态失败: {e}"))?;
        self.advance_route_revision(app_type_str);

        // 4) 清除该应用的健康状态（关闭代理时重置队列状态与内存熔断器）
        // Adapted from farion1231/cc-switch bd3d3880 (MIT)
        self.clear_provider_health_for_app(app_type_str)
            .await
            .map_err(|e| format!("清除 {app_type_str} 健康状态失败: {e}"))?;

        // 5) 若无其它接管，更新旧标志，并停止代理服务
        // 检查是否还有其它 app 的 enabled = true
        let any_enabled = self
            .db
            .is_live_takeover_active()
            .await
            .map_err(|e| format!("检查接管状态失败: {e}"))?;

        if !any_enabled {
            let _ = self.db.set_live_takeover_active(false).await;

            if self.auto_started.load(std::sync::atomic::Ordering::Relaxed)
                && self.is_running().await
                && !crate::claude_desktop_config::active_local_gateway(&self.db)
            {
                // 此时没有任何 app 处于接管状态，停止服务即可。停止失败必须
                // 向上返回，让事务快照恢复 enabled/backup/Live，而不是假报成功。
                self.stop_inner().await?;
            }
        }

        Ok(())
    }

    /// 同步关闭指定应用的 Live 接管（恢复配置并清标志，不停止代理服务）。
    ///
    /// Profile 切换运行在同步 Tauri 工作线程上，因此不能在这里等待 Tokio
    /// 网络任务停止；但 Live/backup/enabled 的修改仍必须进入统一的
    /// lifecycle -> per-app 临界区。调用者随后使用 `stop_if_no_takeover()`，
    /// 在同一 lifecycle 锁内原子地复核并停止共享代理。
    pub fn disable_takeover_for_app_sync(&self, app_type: &AppType) -> Result<(), String> {
        futures::executor::block_on(async {
            let _lifecycle_guard = self.lock_lifecycle().await;
            let _switch_guard = self.switch_locks.lock_for_app(app_type.as_str()).await;
            self.disable_takeover_for_app_without_stop_inner(app_type)
                .await
        })
    }

    async fn disable_takeover_for_app_without_stop_inner(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        let app_type_str = app_type.as_str();
        let has_backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?
            .is_some();
        let live_taken_over = self
            .live_takeover_owned_by_chimera(app_type)
            .map_err(|e| format!("核验 {app_type_str} Live 路由所有权失败: {e}"))?;

        if live_taken_over {
            self.restore_live_config_for_app_with_fallback_inner(app_type)
                .await
                .map_err(|e| format!("恢复 {app_type_str} Live 配置失败: {e}"))?;
        } else if has_backup {
            log::warn!(
                "{app_type_str} 仅残留孤立 Live 备份或 Live 不属于 Chimera++；保留当前 Live 并删除孤立备份"
            );
        }

        self.db
            .delete_live_backup(app_type_str)
            .await
            .map_err(|e| format!("删除 {app_type_str} Live 备份失败: {e}"))?;

        let mut config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;
        if config.enabled {
            config.enabled = false;
            self.db
                .update_proxy_config_for_app(config)
                .await
                .map_err(|e| format!("清除 {app_type_str} enabled 状态失败: {e}"))?;
            self.advance_route_revision(app_type_str);
        }

        // Adapted from farion1231/cc-switch bd3d3880 (MIT)
        self.clear_provider_health_for_app(app_type_str)
            .await
            .map_err(|e| format!("清除 {app_type_str} 健康状态失败: {e}"))?;

        // 兼容旧版全局标志；真实是否仍有接管由每个 app 的 enabled 状态决定。
        if !self
            .db
            .is_live_takeover_active()
            .await
            .map_err(|e| format!("检查接管状态失败: {e}"))?
        {
            let _ = self.db.set_live_takeover_active(false).await;
        }

        Ok(())
    }

    /// 同步 Live 配置中的 Token 到数据库
    ///
    /// 在清空 Live Token 之前调用，确保数据库中的 Provider 配置有最新的 Token。
    /// 这样代理才能从数据库读取到正确的认证信息。
    async fn sync_live_to_provider(&self, app_type: &AppType) -> Result<(), String> {
        let live_config = match app_type {
            AppType::Claude => self.read_claude_live()?,
            AppType::Codex => self.read_codex_live()?,
            AppType::Gemini => self.read_gemini_live()?,
            AppType::GrokBuild => self.read_grok_live()?,
            _ => return Err("该应用不支持代理功能".to_string()),
        };

        self.sync_live_config_to_provider(app_type, &live_config)
            .await
    }

    // A selected row (or matching endpoint alone) does not prove that Live
    // credentials belong to it. External CLI edits must be imported explicitly,
    // never silently treated as a credential rotation during proxy takeover.
    fn live_credentials_match_provider(
        app_type: &AppType,
        provider: &Provider,
        live_config: &Value,
    ) -> bool {
        let live = Provider::with_id(String::new(), String::new(), live_config.clone(), None);
        let (stored_url, stored_key) = provider.resolve_usage_credentials(app_type);
        let (live_url, live_key) = live.resolve_usage_credentials(app_type);
        !stored_url.is_empty()
            && stored_url == live_url
            && !stored_key.trim().is_empty()
            && !is_proxy_token(stored_key.trim())
            && stored_key.trim() == live_key.trim()
    }

    async fn sync_live_config_to_provider(
        &self,
        app_type: &AppType,
        live_config: &Value,
    ) -> Result<(), String> {
        match app_type {
            AppType::Claude => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Claude)
                        .map_err(|e| format!("获取 Claude 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "claude")
                    {
                        if !Self::live_credentials_match_provider(app_type, &provider, live_config)
                        {
                            log::warn!(
                                "Live credential ownership is unproven; keeping stored credentials"
                            );
                            return Ok(());
                        }

                        if let Some(env) = live_config.get("env").and_then(|v| v.as_object()) {
                            let token_pair = [
                                "ANTHROPIC_AUTH_TOKEN",
                                "ANTHROPIC_API_KEY",
                                "OPENROUTER_API_KEY",
                                "OPENAI_API_KEY",
                            ]
                            .into_iter()
                            .find_map(|key| {
                                env.get(key)
                                    .and_then(|v| v.as_str())
                                    .map(|s| (key, s.trim()))
                            })
                            .filter(|(_, token)| !token.is_empty() && !is_proxy_token(token));

                            if let Some((token_key, token)) = token_pair {
                                let env_obj = provider
                                    .settings_config
                                    .get_mut("env")
                                    .and_then(|v| v.as_object_mut());

                                match env_obj {
                                    Some(obj) => {
                                        if token_key == "ANTHROPIC_AUTH_TOKEN"
                                            || token_key == "ANTHROPIC_API_KEY"
                                        {
                                            let mut updated = false;
                                            if obj.contains_key("ANTHROPIC_AUTH_TOKEN") {
                                                obj.insert(
                                                    "ANTHROPIC_AUTH_TOKEN".to_string(),
                                                    json!(token),
                                                );
                                                updated = true;
                                            }
                                            if obj.contains_key("ANTHROPIC_API_KEY") {
                                                obj.insert(
                                                    "ANTHROPIC_API_KEY".to_string(),
                                                    json!(token),
                                                );
                                                updated = true;
                                            }
                                            if !updated {
                                                obj.insert(token_key.to_string(), json!(token));
                                            }
                                        } else {
                                            obj.insert(token_key.to_string(), json!(token));
                                        }
                                    }
                                    None => {
                                        // 至少写入一份可用的 Token
                                        if provider.settings_config.is_null() {
                                            provider.settings_config = json!({});
                                        }

                                        if let Some(root) = provider.settings_config.as_object_mut()
                                        {
                                            root.insert(
                                                "env".to_string(),
                                                json!({ token_key: token }),
                                            );
                                        } else {
                                            log::warn!(
                                                "Claude provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                            );
                                        }
                                    }
                                }

                                if let Err(e) = self.db.update_provider_settings_config(
                                    "claude",
                                    &provider_id,
                                    &provider.settings_config,
                                ) {
                                    log::warn!("同步 Claude Token 到数据库失败: {e}");
                                } else {
                                    log::info!(
                                        "已同步 Claude Token 到数据库 (provider: {provider_id})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            AppType::Codex => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Codex)
                        .map_err(|e| format!("获取 Codex 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "codex")
                    {
                        if !Self::live_credentials_match_provider(app_type, &provider, live_config)
                        {
                            log::warn!(
                                "Live credential ownership is unproven; keeping stored credentials"
                            );
                            return Ok(());
                        }

                        // The built-in official row is a routing capability, not
                        // a credential store. Its auth must remain empty even
                        // when the live Codex login uses OPENAI_API_KEY mode.
                        if crate::proxy::providers::is_codex_official_provider(&provider) {
                            return Ok(());
                        }
                        if let Some(token) = live_config
                            .get("auth")
                            .and_then(|v| v.get("OPENAI_API_KEY"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && !is_proxy_token(s))
                        {
                            if let Some(auth_obj) = provider
                                .settings_config
                                .get_mut("auth")
                                .and_then(|v| v.as_object_mut())
                            {
                                auth_obj.insert("OPENAI_API_KEY".to_string(), json!(token));
                            } else {
                                if provider.settings_config.is_null() {
                                    provider.settings_config = json!({});
                                }

                                if let Some(root) = provider.settings_config.as_object_mut() {
                                    root.insert(
                                        "auth".to_string(),
                                        json!({ "OPENAI_API_KEY": token }),
                                    );
                                } else {
                                    log::warn!(
                                        "Codex provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                    );
                                }
                            }

                            if let Err(e) = self.db.update_provider_settings_config(
                                "codex",
                                &provider_id,
                                &provider.settings_config,
                            ) {
                                log::warn!("同步 Codex Token 到数据库失败: {e}");
                            } else {
                                log::info!("已同步 Codex Token 到数据库 (provider: {provider_id})");
                            }
                        }
                    }
                }
            }
            AppType::Gemini => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Gemini)
                        .map_err(|e| format!("获取 Gemini 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "gemini")
                    {
                        if !Self::live_credentials_match_provider(app_type, &provider, live_config)
                        {
                            log::warn!(
                                "Live credential ownership is unproven; keeping stored credentials"
                            );
                            return Ok(());
                        }

                        if let Some(token) = live_config
                            .get("env")
                            .and_then(|v| v.get("GEMINI_API_KEY"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && !is_proxy_token(s))
                        {
                            if let Some(env_obj) = provider
                                .settings_config
                                .get_mut("env")
                                .and_then(|v| v.as_object_mut())
                            {
                                env_obj.insert("GEMINI_API_KEY".to_string(), json!(token));
                            } else {
                                if provider.settings_config.is_null() {
                                    provider.settings_config = json!({});
                                }

                                if let Some(root) = provider.settings_config.as_object_mut() {
                                    root.insert(
                                        "env".to_string(),
                                        json!({ "GEMINI_API_KEY": token }),
                                    );
                                } else {
                                    log::warn!(
                                        "Gemini provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                    );
                                }
                            }

                            if let Err(e) = self.db.update_provider_settings_config(
                                "gemini",
                                &provider_id,
                                &provider.settings_config,
                            ) {
                                log::warn!("同步 Gemini Token 到数据库失败: {e}");
                            } else {
                                log::info!(
                                    "已同步 Gemini Token 到数据库 (provider: {provider_id})"
                                );
                            }
                        }
                    }
                }
            }
            AppType::GrokBuild => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::GrokBuild)
                        .map_err(|e| format!("获取 Grok Build 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "grokbuild")
                    {
                        if !Self::live_credentials_match_provider(app_type, &provider, live_config)
                        {
                            log::warn!(
                                "Live credential ownership is unproven; keeping stored credentials"
                            );
                            return Ok(());
                        }

                        let live_config_toml = live_config
                            .get("config")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(token) =
                            crate::grok_config::extract_inline_api_key(live_config_toml)
                        {
                            if !token.is_empty() && !is_proxy_token(&token) {
                                if let Some(provider_config) = provider
                                    .settings_config
                                    .get("config")
                                    .and_then(Value::as_str)
                                {
                                    let updated =
                                        crate::grok_config::update_api_key(provider_config, &token)
                                            .map_err(|e| {
                                                format!("更新 Grok Build API Key 失败: {e}")
                                            })?;
                                    provider.settings_config["config"] = json!(updated);
                                    self.db
                                        .update_provider_settings_config(
                                            "grokbuild",
                                            &provider_id,
                                            &provider.settings_config,
                                        )
                                        .map_err(|e| {
                                            format!("同步 Grok Build Token 到数据库失败: {e}")
                                        })?;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        Ok(())
    }

    async fn sync_live_to_providers(&self) -> Result<(), String> {
        if let Ok(live_config) = self.read_claude_live() {
            self.sync_live_config_to_provider(&AppType::Claude, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_codex_live() {
            self.sync_live_config_to_provider(&AppType::Codex, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_gemini_live() {
            self.sync_live_config_to_provider(&AppType::Gemini, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_grok_live() {
            self.sync_live_config_to_provider(&AppType::GrokBuild, &live_config)
                .await?;
        }

        log::info!("Live 配置 Token 同步完成");
        Ok(())
    }

    /// 停止代理服务器
    pub async fn stop(&self) -> Result<(), String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        self.stop_inner().await
    }

    pub(crate) async fn stop_inner(&self) -> Result<(), String> {
        let mut server_guard = self.server.write().await;
        let Some(server) = server_guard.as_ref() else {
            return Err("代理服务器未运行".to_string());
        };

        // Only remove the tracked server after it has definitely stopped. On a
        // timeout ProxyServer retains its JoinHandle, so a later stop can keep
        // waiting instead of starting a second listener on the same port.
        server
            .stop()
            .await
            .map_err(|e| format!("停止代理服务器失败: {e}"))?;
        server_guard.take();
        drop(server_guard);

        // 停止时设置 proxy_enabled = false
        let mut global_config = self
            .db
            .get_global_proxy_config()
            .await
            .map_err(|e| format!("代理服务器已停止，但获取全局代理配置失败: {e}"))?;

        if global_config.proxy_enabled {
            global_config.proxy_enabled = false;
            self.db
                .update_global_proxy_config(global_config)
                .await
                .map_err(|e| format!("代理服务器已停止，但更新代理总开关失败: {e}"))?;
        }

        log::info!("代理服务器已停止");
        Ok(())
    }

    /// Restore the exact process/persisted global state captured before a
    /// higher-level routing transaction. The caller must own `lifecycle_lock`.
    ///
    /// In particular, an app takeover may legitimately remain enabled while the
    /// shared process is stopped (for example after an abnormal exit). A failed
    /// Provider transaction must restore that stopped state instead of silently
    /// healing it into a running process.
    pub(crate) async fn restore_runtime_state_inner(
        &self,
        previous_running: bool,
        previous_global_config: &GlobalProxyConfig,
    ) -> Result<(), String> {
        let running_before_restore = self.is_running().await;
        let transition_error = if previous_running && !running_before_restore {
            self.start_inner().await.err()
        } else if !previous_running && running_before_restore {
            self.stop_inner().await.err()
        } else {
            None
        };

        let persisted_restore_error = self
            .db
            .update_global_proxy_config(previous_global_config.clone())
            .await
            .err()
            .map(|error| format!("恢复代理全局配置失败: {error}"));
        let final_running = self.is_running().await;
        let mut errors = Vec::new();

        // A stop can succeed at the process level but report a persistence
        // failure. If the explicit snapshot write below repaired persistence and
        // the final process state matches, that transient error is fully healed.
        if let Some(error) = transition_error {
            if final_running != previous_running || persisted_restore_error.is_some() {
                errors.push(format!("恢复代理进程状态失败: {error}"));
            }
        }
        if let Some(error) = persisted_restore_error {
            errors.push(error);
        }
        if final_running != previous_running {
            errors.push(format!(
                "代理进程状态恢复不一致: 期望 {}，实际 {}",
                if previous_running { "运行" } else { "停止" },
                if final_running { "运行" } else { "停止" }
            ));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    /// Stop only when no application currently owns the shared proxy. The
    /// status check and stop are atomic with respect to automatic takeover.
    pub async fn stop_if_no_takeover(&self) -> Result<(), String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        self.ensure_desktop_gateway_idle().await?;
        let takeover = self.get_takeover_status().await?;
        if takeover.claude
            || takeover.codex
            || takeover.gemini
            || takeover.grokbuild
            || takeover.opencode
        {
            return Err(
                "仍有应用处于代理接管状态，请先在设置中关闭对应应用接管后再停止本地路由。"
                    .to_string(),
            );
        }
        if self.is_running().await {
            self.stop_inner().await
        } else {
            Ok(())
        }
    }

    fn proxy_stopped_but_state_persistence_failed(error: &str) -> bool {
        error.starts_with("代理服务器已停止，但")
    }

    fn log_stop_issue_while_restoring(error: &str) {
        if Self::proxy_stopped_but_state_persistence_failed(error) {
            log::warn!("代理已停止，但状态持久化失败（将继续恢复 Live 配置）: {error}");
        } else {
            log::warn!("停止代理服务器失败（将继续恢复 Live 配置）: {error}");
        }
    }

    fn combine_stop_and_cleanup_error(stop_error: Option<&str>, cleanup_error: String) -> String {
        match stop_error {
            Some(stop_error) if Self::proxy_stopped_but_state_persistence_failed(stop_error) => {
                format!("{stop_error}；后续恢复/清理也失败: {cleanup_error}")
            }
            Some(stop_error) => {
                format!("停止本地代理失败: {stop_error}；后续恢复/清理也失败: {cleanup_error}")
            }
            None => cleanup_error,
        }
    }

    fn finish_restore_with_stop_issue(stop_error: Option<String>) -> Result<(), String> {
        match stop_error {
            Some(error) if Self::proxy_stopped_but_state_persistence_failed(&error) => {
                Err(format!("Live 配置已恢复；{error}"))
            }
            Some(error) => Err(format!("Live 配置已恢复，但停止本地代理失败: {error}")),
            None => Ok(()),
        }
    }

    /// 停止代理服务器（恢复 Live 配置，用户手动关闭时使用）
    ///
    /// 会清除 settings 表中的代理状态，下次启动不会自动恢复。
    pub async fn stop_with_restore(&self) -> Result<(), String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        self.ensure_desktop_gateway_idle().await?;
        self.stop_with_restore_inner().await
    }

    async fn stop_with_restore_inner(&self) -> Result<(), String> {
        // 1. 停止代理服务器（即使未运行也继续执行恢复逻辑）
        let stop_error = match self.stop_inner().await {
            Ok(()) => None,
            Err(e) if e == "代理服务器未运行" => None,
            Err(e) => Some(e),
        };
        if let Some(error) = stop_error.as_deref() {
            Self::log_stop_issue_while_restoring(error);
        }

        // 2. 恢复原始 Live 配置
        self.restore_live_configs()
            .await
            .map_err(|error| Self::combine_stop_and_cleanup_error(stop_error.as_deref(), error))?;

        // 3. 清除 proxy_config 表中的接管状态（兼容旧版）
        self.db.set_live_takeover_active(false).await.map_err(|e| {
            Self::combine_stop_and_cleanup_error(
                stop_error.as_deref(),
                format!("清除接管状态失败: {e}"),
            )
        })?;

        // 4. 清除所有应用的 enabled 状态（用户手动关闭，不需要下次自动恢复）
        for app_type in ["claude", "codex", "gemini", "grokbuild"] {
            if let Ok(mut config) = self.db.get_proxy_config_for_app(app_type).await {
                if config.enabled {
                    config.enabled = false;
                    if let Err(e) = self.db.update_proxy_config_for_app(config).await {
                        log::warn!("清除 {app_type} enabled 状态失败: {e}");
                    }
                }
            }
        }

        // 5. 删除备份
        self.db.delete_all_live_backups().await.map_err(|e| {
            Self::combine_stop_and_cleanup_error(
                stop_error.as_deref(),
                format!("删除备份失败: {e}"),
            )
        })?;

        // 6. 重置健康状态（让健康徽章恢复为正常）
        self.db.clear_all_provider_health().await.map_err(|e| {
            Self::combine_stop_and_cleanup_error(
                stop_error.as_deref(),
                format!("重置健康状态失败: {e}"),
            )
        })?;

        // 注意：不清除故障转移队列和开关状态，保留供下次开启代理时使用
        log::info!("代理已停止，Live 配置已恢复");
        Self::finish_restore_with_stop_issue(stop_error)
    }

    /// 停止代理服务器（恢复 Live 配置，但保留 settings 表中的代理状态）
    ///
    /// 用于程序正常退出时，保留代理状态以便下次启动时自动恢复
    pub async fn stop_with_restore_keep_state(&self) -> Result<(), String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        self.stop_with_restore_keep_state_inner().await
    }

    async fn stop_with_restore_keep_state_inner(&self) -> Result<(), String> {
        // 1. 停止代理服务器（即使未运行也继续执行恢复逻辑）
        let stop_error = match self.stop_inner().await {
            Ok(()) => None,
            Err(e) if e == "代理服务器未运行" => None,
            Err(e) => Some(e),
        };
        if let Some(error) = stop_error.as_deref() {
            Self::log_stop_issue_while_restoring(error);
        }

        // 2. 恢复原始 Live 配置
        self.restore_live_configs()
            .await
            .map_err(|error| Self::combine_stop_and_cleanup_error(stop_error.as_deref(), error))?;

        // 4. 删除备份（Live 配置已恢复，备份不再需要）
        self.db.delete_all_live_backups().await.map_err(|e| {
            Self::combine_stop_and_cleanup_error(
                stop_error.as_deref(),
                format!("删除备份失败: {e}"),
            )
        })?;

        // 5. 重置健康状态
        self.db.clear_all_provider_health().await.map_err(|e| {
            Self::combine_stop_and_cleanup_error(
                stop_error.as_deref(),
                format!("重置健康状态失败: {e}"),
            )
        })?;

        log::info!("代理已停止，Live 配置已恢复（保留代理状态，下次启动将自动恢复）");
        Self::finish_restore_with_stop_issue(stop_error)
    }

    /// 备份各应用的 Live 配置
    async fn backup_live_configs(&self) -> Result<(), String> {
        // Claude
        if let Ok(config) = self.read_claude_live() {
            // 跳过已被代理接管的 Live：避免把代理占位符当作"原始 Live"存进备份槽。
            // 否则下次 start_with_takeover 在异常历史状态下（Live 已是占位符）再次
            // 调用本函数，会用代理配置覆盖一个原本正常的备份；之后 stop 恢复时
            // 即便走到备份路径也会把代理占位符再写回 Live，永久卡在 127.0.0.1:15721。
            if self.live_has_proxy_placeholder_for_app(&AppType::Claude, &config) {
                log::warn!("claude Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?;
                self.db
                    .save_live_backup("claude", &json_str)
                    .await
                    .map_err(|e| format!("备份 Claude 配置失败: {e}"))?;
            }
        }

        // Codex
        if let Ok(config) = self.read_codex_live() {
            if self.live_has_proxy_placeholder_for_app(&AppType::Codex, &config) {
                log::warn!("codex Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Codex 配置失败: {e}"))?;
                self.db
                    .save_live_backup("codex", &json_str)
                    .await
                    .map_err(|e| format!("备份 Codex 配置失败: {e}"))?;
            }
        }

        // Gemini
        if let Ok(config) = self.read_gemini_live() {
            if self.live_has_proxy_placeholder_for_app(&AppType::Gemini, &config) {
                log::warn!("gemini Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Gemini 配置失败: {e}"))?;
                self.db
                    .save_live_backup("gemini", &json_str)
                    .await
                    .map_err(|e| format!("备份 Gemini 配置失败: {e}"))?;
            }
        }

        // Grok Build
        if let Ok(config) = self.read_grok_live() {
            if self.live_has_proxy_placeholder_for_app(&AppType::GrokBuild, &config) {
                log::warn!("grokbuild Live 已被代理接管，不备份；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Grok Build 配置失败: {e}"))?;
                self.db
                    .save_live_backup("grokbuild", &json_str)
                    .await
                    .map_err(|e| format!("备份 Grok Build 配置失败: {e}"))?;
            }
        }

        log::info!("已备份所有应用的 Live 配置");
        Ok(())
    }

    /// 备份指定应用的 Live 配置（严格模式：目标配置不存在则返回错误）
    async fn backup_live_config_strict(&self, app_type: &AppType) -> Result<(), String> {
        let (app_type_str, config) = match app_type {
            AppType::Claude => ("claude", self.read_claude_live()?),
            AppType::Codex => ("codex", self.read_codex_live()?),
            AppType::Gemini => ("gemini", self.read_gemini_live()?),
            AppType::GrokBuild => ("grokbuild", self.read_grok_live()?),
            _ => return Err("该应用不支持代理功能".to_string()),
        };

        // 跳过已被代理接管的 Live：避免把代理占位符当作"原始 Live"存进备份槽
        // （见 backup_live_configs 中的注释）。
        if self.live_has_proxy_placeholder_for_app(app_type, &config) {
            log::warn!(
                "{app_type_str} Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live"
            );
            return Ok(());
        }

        let json_str = serde_json::to_string(&config)
            .map_err(|e| format!("序列化 {app_type_str} 配置失败: {e}"))?;
        self.db
            .save_live_backup(app_type_str, &json_str)
            .await
            .map_err(|e| format!("备份 {app_type_str} 配置失败: {e}"))?;

        Ok(())
    }

    /// 构造写入 Live 的代理地址（处理 0.0.0.0 / IPv6 等特殊情况）
    async fn build_proxy_urls(&self) -> Result<(String, String), String> {
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;

        // listen_address 可能是 0.0.0.0（用于监听所有网卡），但客户端无法用 0.0.0.0 连接；
        // 因此写回到各应用配置时，优先使用本机回环地址。
        let connect_host = match config.listen_address.as_str() {
            "0.0.0.0" => "127.0.0.1".to_string(),
            "::" => "::1".to_string(),
            _ => config.listen_address.clone(),
        };
        let connect_host_for_url = if connect_host.contains(':') && !connect_host.starts_with('[') {
            format!("[{connect_host}]")
        } else {
            connect_host
        };

        let mut listen_port = config.listen_port;
        if let Some(server) = self.server.read().await.as_ref() {
            let status = server.get_status().await;
            if status.running {
                listen_port = status.port;
            }
        }
        if listen_port == 0 {
            return Err("代理监听端口为 0，但代理服务器尚未运行，无法生成接管地址".to_string());
        }

        let proxy_origin = format!("http://{}:{}", connect_host_for_url, listen_port);
        let proxy_url = proxy_origin.clone();
        let proxy_codex_base_url = format!("{}/v1", proxy_origin.trim_end_matches('/'));

        Ok((proxy_url, proxy_codex_base_url))
    }

    /// Grok Build live 是否具备可接管的自定义模型表。
    ///
    /// 官方态 live（Grok CLI 自带 OAuth 登录、无 `[model.*]` 表）没有注入
    /// 占位符的落点，且官方供应商本就禁止经代理接管（封号风险），调用方
    /// 应跳过接管或直接报错。
    fn grok_live_config_supports_takeover(config: &Value) -> bool {
        config
            .get("config")
            .and_then(Value::as_str)
            .and_then(crate::grok_config::extract_model_config)
            .is_some()
    }

    fn apply_grok_takeover_fields(config: &mut Value, proxy_base_url: &str) -> Result<(), String> {
        let config_toml = config
            .get("config")
            .and_then(Value::as_str)
            .ok_or_else(|| "Grok Build 配置缺少 config 字段".to_string())?;
        let updated =
            crate::grok_config::apply_proxy_takeover(config_toml, proxy_base_url, &proxy_token())
                .map_err(|e| format!("更新 Grok Build 接管配置失败: {e}"))?;
        config["config"] = json!(updated);
        Ok(())
    }

    /// 接管各应用的 Live 配置（写入代理地址）
    ///
    /// 代理服务器的路由已经根据 API 端点自动区分应用类型：
    /// - `/v1/messages` → Claude
    /// - `/v1/chat/completions`, `/v1/responses` → Codex
    /// - `/v1beta/*` → Gemini
    ///
    /// 因此不需要在 URL 中添加应用前缀。
    async fn takeover_live_configs(&self) -> Result<(), String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        // Claude: 修改 ANTHROPIC_BASE_URL，使用占位符替代真实 Token（代理会注入真实 Token）
        if let Ok(mut live_config) = self.read_claude_live() {
            let claude_provider = self.require_current_provider_for_app(&AppType::Claude)?;
            let claude_provider = self.claude_provider_with_effective_settings(&claude_provider)?;
            Self::apply_claude_takeover_fields_for_provider(
                &mut live_config,
                &proxy_url,
                &claude_provider,
            );
            self.write_claude_live(&live_config)?;
            log::info!("Claude Live 配置已接管，代理地址: {proxy_url}");
        }

        // Codex: project the selected provider through the local Responses endpoint.
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
        if snapshots.auth.contents().is_some()
            || !snapshots
                .config_text()
                .map_err(|e| e.to_string())?
                .trim()
                .is_empty()
        {
            let existing_live = Self::codex_settings_from_snapshots(&snapshots)?;
            let codex_provider = self.require_current_provider_for_app(&AppType::Codex)?;
            let mut live_config = build_effective_settings_with_common_config(
                self.db.as_ref(),
                &AppType::Codex,
                &codex_provider,
            )
            .map_err(|e| format!("构建 codex 有效配置失败: {e}"))?;
            self.project_codex_line_onto_existing(
                &mut live_config,
                &existing_live,
                &codex_provider,
            )?;
            Self::apply_codex_takeover_fields_for_provider(
                &mut live_config,
                &proxy_codex_base_url,
                &codex_provider,
            )?;

            self.write_codex_takeover_live_for_provider(
                &live_config,
                Some(&codex_provider),
                snapshots,
            )?;
            log::info!("Codex Live 配置已接管，代理地址: {proxy_codex_base_url}");
        }

        // Gemini: 修改 GOOGLE_GEMINI_BASE_URL，使用占位符替代真实 Token（代理会注入真实 Token）
        if let Ok(mut live_config) = self.read_gemini_live() {
            if let Some(env) = live_config.get_mut("env").and_then(|v| v.as_object_mut()) {
                env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(&proxy_url));
                // 使用占位符，避免显示缺少 key 的警告
                env.insert("GEMINI_API_KEY".to_string(), json!(proxy_token()));
            } else {
                live_config["env"] = json!({
                    "GOOGLE_GEMINI_BASE_URL": &proxy_url,
                    "GEMINI_API_KEY": proxy_token()
                });
            }
            self.write_gemini_live(&live_config)?;
            log::info!("Gemini Live 配置已接管，代理地址: {proxy_url}");
        }

        // Grok Build: keep its own provider namespace while reusing Responses forwarding.
        if let Ok(mut live_config) = self.read_grok_live() {
            if Self::grok_live_config_supports_takeover(&live_config) {
                Self::apply_grok_takeover_fields(&mut live_config, &proxy_grok_base_url)?;
                self.write_grok_live(&live_config)?;
                log::info!("Grok Build Live 配置已接管，代理地址: {proxy_grok_base_url}");
            } else {
                log::info!("Grok Build Live 处于官方登录态（无自定义模型表），跳过代理接管");
            }
        }

        Ok(())
    }

    /// 接管指定应用的 Live 配置（严格模式：目标配置不存在则返回错误）
    async fn takeover_live_config_strict(
        &self,
        app_type: &AppType,
    ) -> Result<Option<AppliedChangeset>, String> {
        self.takeover_live_config_strict_with_target(app_type, None)
            .await
    }

    async fn takeover_live_config_strict_with_target(
        &self,
        app_type: &AppType,
        staged_target: Option<&Provider>,
    ) -> Result<Option<AppliedChangeset>, String> {
        let mut codex_receipt = None;
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        match app_type {
            AppType::Claude => {
                let mut live_config = self.read_claude_live()?;
                let claude_provider = self.require_current_provider_for_app(&AppType::Claude)?;
                let claude_provider =
                    self.claude_provider_with_effective_settings(&claude_provider)?;
                Self::apply_claude_takeover_fields_for_provider(
                    &mut live_config,
                    &proxy_url,
                    &claude_provider,
                );
                self.write_claude_live(&live_config)?;
                log::info!("Claude Live 配置已接管，代理地址: {proxy_url}");
            }
            AppType::Codex => {
                let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                    .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
                let existing_live = Self::codex_settings_from_snapshots(&snapshots)?;
                let codex_provider = match staged_target {
                    Some(provider) => provider.clone(),
                    None => self.require_current_provider_for_app(&AppType::Codex)?,
                };
                let mut live_config = build_effective_settings_with_common_config(
                    self.db.as_ref(),
                    &AppType::Codex,
                    &codex_provider,
                )
                .map_err(|e| format!("构建 codex 有效配置失败: {e}"))?;
                self.project_codex_line_onto_existing(
                    &mut live_config,
                    &existing_live,
                    &codex_provider,
                )?;
                Self::apply_codex_takeover_fields_for_provider(
                    &mut live_config,
                    &proxy_codex_base_url,
                    &codex_provider,
                )?;

                codex_receipt = Some(self.write_codex_takeover_live_for_provider(
                    &live_config,
                    Some(&codex_provider),
                    snapshots,
                )?);
                log::info!("Codex Live 配置已接管，代理地址: {proxy_codex_base_url}");
            }
            AppType::Gemini => {
                let mut live_config = self.read_gemini_live()?;

                if let Some(env) = live_config.get_mut("env").and_then(|v| v.as_object_mut()) {
                    env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(&proxy_url));
                    env.insert("GEMINI_API_KEY".to_string(), json!(proxy_token()));
                } else {
                    live_config["env"] = json!({
                        "GOOGLE_GEMINI_BASE_URL": &proxy_url,
                        "GEMINI_API_KEY": proxy_token()
                    });
                }

                self.write_gemini_live(&live_config)?;
                log::info!("Gemini Live 配置已接管，代理地址: {proxy_url}");
            }
            AppType::GrokBuild => {
                // An explicit custom selection can replace a first-party login.
                // Never try to proxy the previous official profile itself.
                if let Some(target) =
                    staged_target.filter(|p| p.category.as_deref() != Some("official"))
                {
                    self.sync_grok_live_from_provider_while_proxy_active(target)
                        .await?;
                    return Ok(None);
                }
                let mut live_config = self.read_grok_live()?;
                if !Self::grok_live_config_supports_takeover(&live_config) {
                    return Err(
                        "Grok Build 当前为官方登录态（无自定义模型表），官方供应商不支持代理接管 \
                         (Grok Build is using the official login without a custom model table; \
                         official providers cannot be taken over by the proxy)"
                            .to_string(),
                    );
                }
                Self::apply_grok_takeover_fields(&mut live_config, &proxy_grok_base_url)?;
                self.write_grok_live(&live_config)?;
                log::info!("Grok Build Live 配置已接管，代理地址: {proxy_grok_base_url}");
            }
            _ => return Err("该应用不支持代理功能".to_string()),
        }

        Ok(codex_receipt)
    }

    async fn restore_live_config_for_app_inner(&self, app_type: &AppType) -> Result<(), String> {
        match app_type {
            AppType::Claude => {
                if let Ok(Some(backup)) = self.db.get_live_backup("claude").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Claude 备份失败: {e}"))?;
                    self.write_claude_live(&config)?;
                    log::info!("Claude Live 配置已恢复");
                }
            }
            AppType::Codex => {
                if let Ok(Some(backup)) = self.db.get_live_backup("codex").await {
                    let mut config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Codex 备份失败: {e}"))?;
                    // MH-17 / L4: restoring a takeover backup never writes auth.json.
                    if let Some(root) = config.as_object_mut() {
                        root.remove("auth");
                    }
                    self.write_codex_live(&config)?;
                    log::info!("Codex Live 配置已恢复");
                    // Re-taking over a legacy route also passes here first.
                    Self::after_codex_takeover_released(app_type);
                }
            }
            AppType::Gemini => {
                if let Ok(Some(backup)) = self.db.get_live_backup("gemini").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Gemini 备份失败: {e}"))?;
                    self.write_gemini_live(&config)?;
                    log::info!("Gemini Live 配置已恢复");
                }
            }
            AppType::GrokBuild => {
                if let Ok(Some(backup)) = self.db.get_live_backup("grokbuild").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Grok Build 备份失败: {e}"))?;
                    self.write_grok_live(&config)?;
                    log::info!("Grok Build Live 配置已恢复");
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// 恢复原始 Live 配置
    async fn restore_live_configs(&self) -> Result<(), String> {
        let mut errors = Vec::new();

        for app_type in [
            AppType::Claude,
            AppType::Codex,
            AppType::Gemini,
            AppType::GrokBuild,
        ] {
            // Global stop/crash recovery must not replay an orphaned backup over
            // a healthy Live file (for example, a fresh OAuth login completed
            // after an interrupted takeover). Only explicit takeover markers
            // authorize restoring the stored snapshot.
            let owned_by_chimera = match self.live_takeover_owned_by_chimera(&app_type) {
                Ok(owned) => owned,
                Err(error) => {
                    log::warn!(
                        "{} 无法确认 Live 路由所有权，跳过恢复以避免覆盖用户配置: {error}",
                        app_type.as_str()
                    );
                    false
                }
            };
            if !owned_by_chimera {
                if self
                    .db
                    .get_live_backup(app_type.as_str())
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    log::warn!(
                        "{} 仅存在孤立 Live 备份或 Live 不属于 Chimera++；全局恢复跳过旧备份",
                        app_type.as_str()
                    );
                }
                continue;
            }
            if let Err(e) = self
                .restore_live_config_for_app_with_fallback(&app_type)
                .await
            {
                errors.push(e);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    /// Restore a product-managed Live config only when ownership is proven by
    /// its complete generated route signature. Stale loopback ports are accepted
    /// for cleanup, while incomplete/reserved user routes are not. An orphan backup never overwrites an
    /// existing healthy Live file; if Live is genuinely absent, restoring the
    /// backup is safe and recreates the missing original file.
    pub(crate) async fn recover_owned_live_config_for_app(
        &self,
        app_type: &AppType,
    ) -> Result<bool, String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        let _switch_guard = self.switch_locks.lock_for_app(app_type.as_str()).await;
        let app_name = app_type.as_str();
        let has_backup = self
            .db
            .get_live_backup(app_name)
            .await
            .map_err(|e| format!("读取 {app_name} Live 备份失败: {e}"))?
            .is_some();
        let live_exists = LiveSnapshot::capture(app_type)
            .map_err(|e| format!("检查 {app_name} Live 配置失败: {e}"))?
            .as_ref()
            .is_some_and(LiveSnapshot::has_live_data);
        let owned = if live_exists {
            self.live_takeover_owned_by_chimera(app_type)?
        } else {
            has_backup
        };

        if owned {
            self.restore_live_config_for_app_with_fallback_inner(app_type)
                .await?;
        } else if has_backup {
            log::warn!("{app_name} 仅残留孤立 Live 备份，当前 Live 不属于本地代理；保留当前 Live");
        }

        if has_backup {
            self.db
                .delete_live_backup(app_name)
                .await
                .map_err(|e| format!("删除 {app_name} Live 备份失败: {e}"))?;
        }
        Ok(owned)
    }

    async fn restore_live_config_for_app_with_fallback(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        let _guard = self.switch_locks.lock_for_app(app_type.as_str()).await;
        self.restore_live_config_for_app_with_fallback_inner(app_type)
            .await
    }

    pub(crate) async fn restore_live_config_for_app_with_fallback_inner(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        let mut receipts = Vec::new();
        match self
            .restore_live_config_for_app_with_fallback_receipted(app_type, &mut receipts)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => match Self::rollback_codex_live_writes(receipts) {
                Ok(()) => Err(error),
                Err(rollback_error) => {
                    Err(format!("{error}；恢复 Live 写入回滚失败: {rollback_error}"))
                }
            },
        }
    }

    async fn restore_live_config_for_app_with_fallback_receipted(
        &self,
        app_type: &AppType,
        codex_receipts: &mut Vec<AppliedChangeset>,
    ) -> Result<(), String> {
        let app_type_str = app_type.as_str();
        // A Codex backup holds config.toml only (MH-17 / L4): restoring it
        // never writes auth.json, so a login Codex refreshed while the local
        // route was active is never rolled back.

        // 1) 优先从 Live 备份恢复（这是"原始 Live"的唯一可靠来源）
        let backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} Live 备份失败: {e}"))?;
        if let Some(backup) = backup {
            match serde_json::from_str::<Value>(&backup.original_config) {
                Ok(mut config) => {
                    if matches!(app_type, AppType::Codex) {
                        // Defense in depth for a row the startup migration
                        // could not reach; placeholder detection below still
                        // sees an `auth` placeholder.
                        if let Some(root) = config.as_object_mut() {
                            if root
                                .get("auth")
                                .is_some_and(|auth| !Self::codex_auth_has_proxy_placeholder(auth))
                            {
                                root.remove("auth");
                            }
                        }
                    }
                    // 备份若是代理占位符（异常历史：上次 stop 失败导致 Live 留在了代理状态，
                    // 下次接管时又被错误地备份成"原始 Live"），不能直接用 — 否则 stop 后
                    // Live 永远卡在 127.0.0.1:15721。落到下面的 SSOT 兜底重建。
                    if self.live_has_proxy_placeholder_for_app(app_type, &config) {
                        log::warn!(
                            "{app_type_str} 备份本身已是代理占位符（异常历史状态），跳过备份，改走 SSOT 重建 Live"
                        );
                    } else {
                        if matches!(app_type, AppType::Codex) {
                            let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                                .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
                            codex_receipts
                                .push(self.write_codex_live_verbatim_observed(&config, snapshots)?);
                        } else {
                            self.write_live_config_for_app(app_type, &config)?;
                        }
                        log::info!("{app_type_str} Live 配置已从备份恢复");
                        Self::after_codex_takeover_released(app_type);
                        return Ok(());
                    }
                }
                Err(error) => {
                    // Historical/crash recovery must not stop at a corrupted
                    // backup. Keep it until the caller completes cleanup, but
                    // continue through SSOT and marker-removal fallbacks.
                    log::warn!(
                        "解析 {app_type_str} 备份失败，跳过损坏备份并继续 SSOT/占位符恢复: {error}"
                    );
                }
            }
        }

        // 2) 兜底：备份缺失，但 Live 仍是 Chimera++ 精确生成的完整接管
        //    路由（允许旧监听端口）。仅凭“本地 URL”或保留 provider id 不能授权删除用户配置。
        if !self.live_takeover_owned_by_chimera(app_type)? {
            return Ok(());
        }

        // 2.1) 优先从 SSOT（当前供应商）重建 Live（比"清理字段"更可用）
        match self.restore_live_from_ssot_for_app(app_type, codex_receipts) {
            Ok(true) => {
                log::info!("{app_type_str} Live 配置已从 SSOT 恢复（无备份兜底）");
                Self::after_codex_takeover_released(app_type);
                return Ok(());
            }
            Ok(false) => {
                log::warn!(
                    "{app_type_str} Live 备份缺失，且无法从 SSOT 恢复，将尝试清理接管占位符"
                );
            }
            Err(e) if matches!(app_type, AppType::Codex) => {
                // Never re-read and clean up after a rejected CAS: that would
                // adopt and overwrite the external state that rejected it.
                return Err(e);
            }
            Err(e) => {
                log::error!(
                    "{app_type_str} Live 备份缺失，SSOT 恢复失败，将尝试清理接管占位符: {e}"
                );
            }
        }

        // 2.2) 最后兜底：尽力清理占位符与本地代理地址，避免长期卡在代理占位符状态
        if matches!(app_type, AppType::Codex) {
            codex_receipts.push(self.cleanup_codex_takeover_placeholders_receipted()?);
        } else {
            self.cleanup_takeover_placeholders_in_live_for_app(app_type)?;
        }
        log::info!("{app_type_str} Live 接管占位符已清理（无备份兜底）");
        Self::after_codex_takeover_released(app_type);
        Ok(())
    }

    /// 2.8.6 之前的官方接管把会话记在 `cc-switch-official` 桶下（现在的接管沿用直连
    /// 时的桶，不再写这个 id）；升级时仍处于旧接管状态的那一批，要等释放、live 不再
    /// 选这个 id 后才能迁回官方会话当前所在的桶，否则从会话列表里消失。
    /// 生产环境放到后台线程（大会话目录扫描不阻塞释放流程）；测试里同步执行，
    /// 保证只在测试的临时 HOME 存活期间运行。
    fn after_codex_takeover_released(app_type: &AppType) {
        if !matches!(app_type, AppType::Codex) {
            return;
        }
        #[cfg(not(test))]
        tauri::async_runtime::spawn_blocking(
            crate::codex_history_migration::migrate_codex_official_proxy_history_bucket_if_needed,
        );
        #[cfg(test)]
        crate::codex_history_migration::migrate_codex_official_proxy_history_bucket_if_needed();
    }

    fn write_live_config_for_app(&self, app_type: &AppType, config: &Value) -> Result<(), String> {
        match app_type {
            AppType::Claude => self.write_claude_live(config),
            AppType::Codex => self.write_codex_live(config),
            AppType::Gemini => self.write_gemini_live(config),
            AppType::GrokBuild => self.write_grok_live(config),
            _ => Err("该应用不支持代理功能".to_string()),
        }
    }

    pub fn detect_takeover_in_live_config_for_app(&self, app_type: &AppType) -> bool {
        match app_type {
            AppType::Claude => match self.read_claude_live() {
                Ok(config) => Self::is_claude_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::Codex => match self.read_codex_live() {
                Ok(config) => self.is_codex_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::Gemini => match self.read_gemini_live() {
                Ok(config) => Self::is_gemini_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::GrokBuild => match self.read_grok_live() {
                Ok(config) => Self::is_grok_live_taken_over(&config),
                Err(_) => false,
            },
            _ => false,
        }
    }

    /// 当 Live 备份缺失时，尝试用 SSOT（当前供应商）写回 Live，以解除占位符接管。
    ///
    /// 返回值：
    /// - Ok(true)：已成功写回
    /// - Ok(false)：缺少当前供应商/供应商不存在/供应商本身含占位符，无法写回
    fn restore_live_from_ssot_for_app(
        &self,
        app_type: &AppType,
        codex_receipts: &mut Vec<AppliedChangeset>,
    ) -> Result<bool, String> {
        let current_id = crate::settings::get_effective_current_provider(&self.db, app_type)
            .map_err(|e| format!("获取 {app_type:?} 当前供应商失败: {e}"))?;

        let Some(current_id) = current_id else {
            return Ok(false);
        };

        let providers = self
            .db
            .get_all_providers(app_type.as_str())
            .map_err(|e| format!("读取 {app_type:?} 供应商列表失败: {e}"))?;

        let Some(provider) = providers.get(&current_id) else {
            return Ok(false);
        };

        // 供应商配置本身含接管占位符时不可写回（历史异常：接管期间 Live 被
        // 误导入成了供应商）。写回只会把占位符固化进 Live；返回 Ok(false)
        // 让调用方落到"清理占位符"兜底。
        if self.live_has_proxy_placeholder_for_app(app_type, &provider.settings_config) {
            log::warn!(
                "{app_type:?} 当前供应商配置含代理接管占位符（疑似接管期间被导入的残留），跳过 SSOT 写回，改走占位符清理"
            );
            return Ok(false);
        }

        if matches!(app_type, AppType::Codex) {
            let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
            let existing = Self::codex_settings_from_snapshots(&snapshots)?;
            let mut config =
                build_effective_settings_with_common_config(self.db.as_ref(), app_type, provider)
                    .map_err(|e| format!("构建 Codex 有效配置失败: {e}"))?;
            self.project_codex_line_onto_existing(&mut config, &existing, provider)?;
            Self::fold_codex_line_key_into_config(&mut config)?;
            if let Some(root) = config.as_object_mut() {
                root.remove("auth");
            }
            codex_receipts.push(self.write_codex_live_verbatim_observed_with_profile(
                &config,
                snapshots,
                crate::proxy::providers::resolve_codex_catalog_tool_profile(provider),
            )?);
        } else {
            write_live_with_common_config(self.db.as_ref(), app_type, provider)
                .map_err(|e| format!("写入 {app_type:?} Live 配置失败: {e}"))?;
        }

        Ok(true)
    }

    fn cleanup_takeover_placeholders_in_live_for_app(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        match app_type {
            AppType::Claude => self.cleanup_claude_takeover_placeholders_in_live(),
            AppType::Codex => self.cleanup_codex_takeover_placeholders_in_live(),
            AppType::Gemini => self.cleanup_gemini_takeover_placeholders_in_live(),
            AppType::GrokBuild => self.cleanup_grok_takeover_placeholders_in_live(),
            _ => Ok(()),
        }
    }

    fn is_local_proxy_url(url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url.trim()) else {
            return false;
        };
        if parsed.scheme() != "http" {
            return false;
        }
        match parsed.host() {
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
            Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
            None => false,
        }
    }

    fn proxy_urls_match(actual: &str, expected: &str) -> bool {
        actual.trim().trim_end_matches('/') == expected.trim().trim_end_matches('/')
    }

    fn codex_config_has_base_url_matching(
        config_text: &str,
        predicate: impl Fn(&str) -> bool,
    ) -> bool {
        let Ok(doc) = toml::from_str::<toml::Value>(config_text) else {
            return false;
        };

        let active_provider = doc
            .get("model_provider")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty());

        if let Some(provider_id) = active_provider {
            if doc
                .get("model_providers")
                .and_then(|value| value.get(provider_id))
                .and_then(|value| value.get("base_url"))
                .and_then(|value| value.as_str())
                .is_some_and(&predicate)
            {
                return true;
            }
        }

        doc.get("base_url")
            .and_then(|value| value.as_str())
            .is_some_and(predicate)
    }

    /// Returns true only for a complete route shape generated by Chimera++.
    /// Unlike `live_takeover_matches_current_proxy`, this deliberately accepts
    /// stale loopback ports so recovery can remove routes left by a previous
    /// listen-port configuration without touching arbitrary user routes.
    fn live_takeover_owned_by_chimera(&self, app_type: &AppType) -> Result<bool, String> {
        match app_type {
            AppType::Claude => self
                .read_claude_live()
                .map(|v| Self::is_claude_live_taken_over(&v)),
            AppType::Codex => self
                .read_codex_live()
                .map(|v| self.is_codex_live_taken_over(&v)),
            AppType::Gemini => self
                .read_gemini_live()
                .map(|v| Self::is_gemini_live_taken_over(&v)),
            AppType::GrokBuild => self
                .read_grok_live()
                .map(|v| Self::is_grok_live_taken_over(&v)),
            _ => Ok(false),
        }
    }

    pub(crate) async fn live_takeover_matches_current_proxy(
        &self,
        app_type: &AppType,
    ) -> Result<bool, String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        match app_type {
            AppType::Claude => {
                let config = self.read_claude_live()?;
                let base_url_matches = config
                    .get("env")
                    .and_then(|value| value.get("ANTHROPIC_BASE_URL"))
                    .and_then(|value| value.as_str())
                    .is_some_and(|url| Self::proxy_urls_match(url, &proxy_url));
                Ok(Self::is_claude_live_taken_over(&config) && base_url_matches)
            }
            AppType::Codex => {
                use crate::codex_config::{codex_official_proxy_route, CodexOfficialProxyRoute};
                let config = self.read_codex_live()?;
                let base_url_matches = config
                    .get("config")
                    .and_then(|value| value.as_str())
                    .is_some_and(|config_text| {
                        let is_current =
                            |url: &str| Self::proxy_urls_match(url, &proxy_codex_base_url);
                        match codex_official_proxy_route(config_text, is_current) {
                            // A legacy `cc-switch-official` route (written before
                            // the upgrade) is never reused: re-taking over rewrites
                            // it to the current shape.
                            Some(CodexOfficialProxyRoute::Legacy) => false,
                            Some(_) => true,
                            None => {
                                Self::codex_config_has_base_url_matching(config_text, is_current)
                            }
                        }
                    });
                Ok(self.is_codex_live_taken_over(&config) && base_url_matches)
            }
            AppType::Gemini => {
                let config = self.read_gemini_live()?;
                let base_url_matches = config
                    .get("env")
                    .and_then(|value| value.get("GOOGLE_GEMINI_BASE_URL"))
                    .and_then(|value| value.as_str())
                    .is_some_and(|url| Self::proxy_urls_match(url, &proxy_url));
                Ok(Self::is_gemini_live_taken_over(&config) && base_url_matches)
            }
            AppType::GrokBuild => {
                let config = self.read_grok_live()?;
                let base_url_matches =
                    config
                        .get("config")
                        .and_then(Value::as_str)
                        .is_some_and(|config_toml| {
                            crate::grok_config::base_url_matches(config_toml, |url| {
                                Self::proxy_urls_match(url, &proxy_grok_base_url)
                            })
                        });
                Ok(Self::is_grok_live_taken_over(&config) && base_url_matches)
            }
            _ => Ok(false),
        }
    }

    fn cleanup_claude_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let mut config = self.read_claude_live()?;

        let Some(env) = config.get_mut("env").and_then(|v| v.as_object_mut()) else {
            return Ok(());
        };

        for key in [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if env
                .get(key)
                .and_then(|v| v.as_str())
                .is_some_and(is_proxy_token)
            {
                env.remove(key);
            }
        }

        if env
            .get("ANTHROPIC_BASE_URL")
            .and_then(|v| v.as_str())
            .map(Self::is_local_proxy_url)
            .unwrap_or(false)
        {
            env.remove("ANTHROPIC_BASE_URL");
        }

        self.write_claude_live(&config)?;
        Ok(())
    }

    fn cleanup_codex_takeover_placeholders_in_live(&self) -> Result<(), String> {
        self.cleanup_codex_takeover_placeholders_receipted()
            .map(|_| ())
    }

    fn cleanup_codex_takeover_placeholders_receipted(&self) -> Result<AppliedChangeset, String> {
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
        let mut config = Self::codex_settings_from_snapshots(&snapshots)?;

        let mut auth_changed = false;
        if let Some(auth) = config.get_mut("auth").and_then(|v| v.as_object_mut()) {
            if auth
                .get("OPENAI_API_KEY")
                .and_then(|v| v.as_str())
                .is_some_and(is_proxy_token)
            {
                auth.remove("OPENAI_API_KEY");
                auth_changed = true;
            }
        }
        if !auth_changed {
            // Only a legacy placeholder is ever removed from auth.json.
            if let Some(root) = config.as_object_mut() {
                root.remove("auth");
            }
        }

        if let Some(cfg_str) = config.get("config").and_then(|v| v.as_str()) {
            let updated = Self::remove_local_toml_base_url(cfg_str);
            let updated =
                crate::codex_config::remove_codex_experimental_bearer_token_if(&updated, |token| {
                    is_proxy_token(token)
                })
                .map_err(|e| format!("清理 Codex 接管占位符失败: {e}"))?;
            let updated = crate::codex_config::remove_codex_official_proxy_route(&updated)
                .map_err(|e| format!("清理 Codex 官方接管路由失败: {e}"))?;
            config["config"] = json!(updated);
        }

        self.write_codex_live_verbatim_observed(&config, snapshots)
    }

    /// Remove local proxy base_url from TOML（委托给 codex_config 共享实现）
    fn remove_local_toml_base_url(toml_str: &str) -> String {
        crate::codex_config::remove_codex_toml_base_url_if(toml_str, Self::is_local_proxy_url)
    }

    fn cleanup_gemini_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let mut config = self.read_gemini_live()?;

        let Some(env) = config.get_mut("env").and_then(|v| v.as_object_mut()) else {
            return Ok(());
        };

        if env
            .get("GEMINI_API_KEY")
            .and_then(|v| v.as_str())
            .is_some_and(is_proxy_token)
        {
            env.remove("GEMINI_API_KEY");
        }

        if env
            .get("GOOGLE_GEMINI_BASE_URL")
            .and_then(|v| v.as_str())
            .map(Self::is_local_proxy_url)
            .unwrap_or(false)
        {
            env.remove("GOOGLE_GEMINI_BASE_URL");
        }

        self.write_gemini_live(&config)?;
        Ok(())
    }

    fn cleanup_grok_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let config = self.read_grok_live()?;
        let Some(config_toml) = config.get("config").and_then(Value::as_str) else {
            return Ok(());
        };
        if !crate::grok_config::has_proxy_placeholder(config_toml) {
            return Ok(());
        }

        // A valid provider snapshot should normally restore before this fallback.
        // Clearing the token prevents a stale local route from looking usable.
        let updated = crate::grok_config::update_api_key(config_toml, "")
            .map_err(|e| format!("清理 Grok Build 接管占位符失败: {e}"))?;
        crate::config::write_text_file(&crate::grok_config::get_grok_config_path(), &updated)
            .map_err(|e| format!("写入 Grok Build 配置失败: {e}"))
    }

    /// 检查是否处于 Live 接管模式
    pub async fn is_takeover_active(&self) -> Result<bool, String> {
        let status = self.get_takeover_status().await?;
        Ok(status.claude || status.codex || status.gemini || status.grokbuild)
    }

    /// 从异常退出中恢复（启动时调用）
    ///
    /// 检测到 Live 备份残留时调用此方法。
    /// 会恢复 Live 配置、清除接管标志、删除备份。
    pub async fn recover_from_crash(&self) -> Result<(), String> {
        // 1. 恢复 Live 配置
        self.restore_live_configs().await?;

        // 2. 清除接管标志
        self.db
            .set_live_takeover_active(false)
            .await
            .map_err(|e| format!("清除接管状态失败: {e}"))?;

        // 3. 删除备份
        self.db
            .delete_all_live_backups()
            .await
            .map_err(|e| format!("删除备份失败: {e}"))?;

        log::info!("已从异常退出中恢复 Live 配置");
        Ok(())
    }

    /// 检测 Live 配置是否处于"被接管"的残留状态
    ///
    /// 用于兜底处理：当数据库备份缺失但 Live 文件已经写成代理占位符时，
    /// 启动流程可以据此触发恢复逻辑。
    pub fn detect_takeover_in_live_configs(&self) -> bool {
        if let Ok(config) = self.read_claude_live() {
            if Self::is_claude_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_codex_live() {
            if self.is_codex_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_gemini_live() {
            if Self::is_gemini_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_grok_live() {
            if Self::is_grok_live_taken_over(&config) {
                return true;
            }
        }

        false
    }

    fn is_claude_live_taken_over(config: &Value) -> bool {
        let env = match config.get("env").and_then(|v| v.as_object()) {
            Some(env) => env,
            None => return false,
        };

        for key in [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if env
                .get(key)
                .and_then(|v| v.as_str())
                .is_some_and(is_proxy_token)
            {
                return true;
            }
        }

        false
    }

    fn codex_live_has_proxy_placeholder(config: &Value) -> bool {
        if config
            .get("auth")
            .and_then(|v| v.as_object())
            .and_then(|auth| auth.get("OPENAI_API_KEY"))
            .and_then(|v| v.as_str())
            .is_some_and(is_proxy_token)
        {
            return true;
        }

        config
            .get("config")
            .and_then(|v| v.as_str())
            .and_then(crate::codex_config::extract_codex_experimental_bearer_token)
            .as_deref()
            .is_some_and(is_proxy_token)
    }

    fn is_codex_live_taken_over(&self, config: &Value) -> bool {
        Self::codex_live_has_proxy_placeholder(config)
            || config
                .get("config")
                .and_then(|v| v.as_str())
                .is_some_and(|config_text| self.codex_config_has_owned_official_route(config_text))
    }

    /// The official proxy routes carry no placeholder key, so ownership is
    /// proven by shape plus address. The full five-key mirror tables (legacy
    /// `cc-switch-official`, unified `custom`) are a specific signature and
    /// accept any loopback port, so routes left by a previous listen port stay
    /// recoverable. A bare `openai_base_url` is a weak signature (other local
    /// gateways use it too): it must also be on the configured listen port,
    /// or any port when the port is ephemeral (0).
    /// Adapted from farion1231/cc-switch 619c315b `is_proxy_base_url`.
    fn codex_config_has_owned_official_route(&self, config_text: &str) -> bool {
        use crate::codex_config::{
            codex_official_proxy_route, is_loopback_codex_proxy_base_url, CodexOfficialProxyRoute,
        };
        match codex_official_proxy_route(config_text, is_loopback_codex_proxy_base_url) {
            Some(CodexOfficialProxyRoute::Legacy | CodexOfficialProxyRoute::UnifiedMirror) => true,
            Some(CodexOfficialProxyRoute::OpenaiBaseUrl(url)) => {
                let (_, port) = self.db.get_proxy_listen_sync();
                port == 0
                    || url::Url::parse(&url)
                        .ok()
                        .and_then(|parsed| parsed.port_or_known_default())
                        == Some(port)
            }
            None => false,
        }
    }

    fn is_gemini_live_taken_over(config: &Value) -> bool {
        let env = match config.get("env").and_then(|v| v.as_object()) {
            Some(env) => env,
            None => return false,
        };
        env.get("GEMINI_API_KEY")
            .and_then(|v| v.as_str())
            .is_some_and(is_proxy_token)
    }

    fn is_grok_live_taken_over(config: &Value) -> bool {
        config
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(crate::grok_config::has_proxy_placeholder)
    }

    /// 判断给定的 Live/备份配置是否已被代理接管（包含占位符）
    ///
    /// 用途：检测"备份里存的其实是代理配置"这种异常历史状态。
    /// 如果发现，备份不可信，备份路径不能写入（否则会把代理配置固化进备份槽），
    /// 恢复路径不能读取（否则会把代理占位符原样写回 Live，永久卡在代理地址）。
    /// 两种情况下都应该走 SSOT 兜底重建 Live。
    pub(crate) fn live_has_proxy_placeholder_for_app(
        &self,
        app_type: &AppType,
        config: &Value,
    ) -> bool {
        match app_type {
            AppType::Claude => Self::is_claude_live_taken_over(config),
            AppType::Codex => self.is_codex_live_taken_over(config),
            AppType::Gemini => Self::is_gemini_live_taken_over(config),
            AppType::GrokBuild => Self::is_grok_live_taken_over(config),
            _ => false,
        }
    }

    /// 从供应商配置更新 Live 备份（用于代理模式下的热切换）
    ///
    /// 与 backup_live_configs() 不同，此方法从供应商的 settings_config 生成备份，
    /// 而不是从 Live 文件读取（因为 Live 文件已被代理接管）。
    pub async fn update_live_backup_from_provider(
        &self,
        app_type: &str,
        provider: &Provider,
    ) -> Result<(), String> {
        let _guard = self.switch_locks.lock_for_app(app_type).await;
        self.update_live_backup_from_provider_inner(app_type, provider)
            .await
    }

    /// 仅供已持有 per-app 切换锁的调用方使用。
    pub(crate) async fn update_live_backup_from_provider_inner(
        &self,
        app_type: &str,
        provider: &Provider,
    ) -> Result<(), String> {
        let app_type_enum =
            AppType::from_str(app_type).map_err(|_| format!("未知的应用类型: {app_type}"))?;
        let mut effective_settings =
            build_effective_settings_with_common_config(self.db.as_ref(), &app_type_enum, provider)
                .map_err(|e| format!("构建 {app_type} 有效配置失败: {e}"))?;

        if matches!(app_type_enum, AppType::Codex) {
            let existing_backup_value = self
                .db
                .get_live_backup(app_type)
                .await
                .map_err(|e| format!("读取 {app_type} 现有备份失败: {e}"))?
                .map(|backup| {
                    serde_json::from_str::<Value>(&backup.original_config)
                        .map_err(|e| format!("解析 {app_type} 现有备份失败: {e}"))
                })
                .transpose()?;
            // Structural user settings (for example MCP servers) come from the
            // original backup when available; without one, Live is the only
            // recovery source (legacy repair path).
            let current_live = if existing_backup_value.is_none() {
                let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
                    .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
                Some(Self::codex_settings_from_snapshots(&snapshots)?)
            } else {
                None
            };
            if let Some(existing_value) = existing_backup_value.as_ref().or(current_live.as_ref()) {
                self.project_codex_line_onto_existing(
                    &mut effective_settings,
                    existing_value,
                    provider,
                )?;
            }

            // MH-17 / L4: the backup keeps config.toml only (`save_live_backup`
            // drops `auth`), so exit-restore never touches auth.json and a
            // login Codex refreshed during takeover survives. A third-party
            // line's key therefore goes into config.toml, as on a direct
            // switch that preserves the login.
            if !crate::proxy::providers::is_codex_official_provider(provider) {
                Self::fold_codex_line_key_into_config(&mut effective_settings)?;
            }

            // 统一会话开关：备份是接管释放时恢复 live 的来源，官方配置的
            // 共享 custom 路由注入必须落在备份里，否则恢复后开关失效。
            crate::codex_config::apply_codex_unified_session_bucket_to_settings(
                provider.category.as_deref(),
                &mut effective_settings,
            )
            .map_err(|e| format!("注入统一会话路由失败: {e}"))?;
        }

        if matches!(app_type_enum, AppType::GrokBuild) {
            let existing_value = self
                .db
                .get_live_backup(app_type)
                .await
                .map_err(|e| format!("读取 {app_type} 现有备份失败: {e}"))?
                .map(|backup| {
                    serde_json::from_str::<Value>(&backup.original_config)
                        .map_err(|e| format!("解析 {app_type} 现有备份失败: {e}"))
                })
                .transpose()?
                .or_else(|| self.read_grok_live().ok());
            if let Some(existing_value) = existing_value.as_ref() {
                Self::preserve_toml_mcp_servers_from_existing_config(
                    &mut effective_settings,
                    existing_value,
                )?;
            }
        }

        let backup_json = match app_type_enum {
            AppType::Claude => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?,
            AppType::Codex => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Codex 配置失败: {e}"))?,
            AppType::GrokBuild => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Grok Build 配置失败: {e}"))?,
            AppType::Gemini => {
                // Gemini takeover 仅修改 .env；settings.json（含 mcpServers）保持原样。
                let env_backup = if let Some(env) = effective_settings.get("env") {
                    json!({ "env": env })
                } else {
                    json!({ "env": {} })
                };
                serde_json::to_string(&env_backup)
                    .map_err(|e| format!("序列化 Gemini 配置失败: {e}"))?
            }
            _ => return Err(format!("未知的应用类型: {app_type}")),
        };

        self.db
            .save_live_backup(app_type, &backup_json)
            .await
            .map_err(|e| format!("更新 {app_type} 备份失败: {e}"))?;

        log::info!("已更新 {app_type} Live 备份（热切换）");
        Ok(())
    }

    pub async fn hot_switch_provider(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<HotSwitchOutcome, String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        let _switch_guard = self.switch_locks.lock_for_app(app_type).await;
        self.hot_switch_provider_inner(app_type, provider_id).await
    }

    /// A response may complete after the user explicitly selected a line.
    /// Recheck failover under the same locks as a manual switch.
    #[allow(dead_code)]
    pub(crate) async fn finish_failover_switch(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<bool, String> {
        self.finish_failover_switch_for_revision(app_type, provider_id, None)
            .await
    }

    /// A response may complete after the user explicitly selected a line.
    /// Recheck failover and route revision under the same locks as a manual switch.
    // Adapted from farion1231/cc-switch e8eb86d3 (MIT)
    pub(crate) async fn finish_failover_switch_for_revision(
        &self,
        app_type: &str,
        provider_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        let _switch_guard = self.lock_switch_for_app(app_type).await;
        if let Some(route_revision) = expected_revision {
            if self.route_revision(app_type) != route_revision {
                return Ok(false);
            }
        }
        let config = self
            .db
            .get_proxy_config_for_app(app_type)
            .await
            .map_err(|error| error.to_string())?;
        if !config.enabled || !config.auto_failover_enabled {
            return Ok(false);
        }
        let queue = self
            .db
            .get_failover_queue(app_type)
            .map_err(|error| error.to_string())?;
        if !queue.is_empty() && !queue.iter().any(|item| item.provider_id == provider_id) {
            return Ok(false);
        }
        Ok(self
            .hot_switch_provider_inner(app_type, provider_id)
            .await?
            .logical_target_changed)
    }

    pub(crate) async fn hot_switch_provider_inner(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<HotSwitchOutcome, String> {
        self.hot_switch_with_failover_locked(app_type, provider_id, false)
            .await
    }

    /// Caller owns the per-app lock. Optional failover activation belongs to
    /// the same selection commit, after all fallible Live preparation.
    pub(crate) async fn hot_switch_with_failover_locked(
        &self,
        app_type: &str,
        provider_id: &str,
        enable_failover: bool,
    ) -> Result<HotSwitchOutcome, String> {
        let app_type_enum =
            AppType::from_str(app_type).map_err(|_| format!("无效的应用类型: {app_type}"))?;
        let provider = self
            .db
            .get_provider_by_id(provider_id, app_type)
            .map_err(|e| format!("读取供应商失败: {e}"))?
            .ok_or_else(|| format!("供应商不存在: {provider_id}"))?;

        // Defense-in-depth: only the built-in Codex official provider supports
        // native OpenAI auth passthrough during takeover.
        if crate::services::provider::official_provider_blocked_during_takeover(
            &app_type_enum,
            &provider,
        ) {
            return Err(
                "代理接管模式下不能切换到官方供应商 (Cannot switch to official provider during proxy takeover)"
                    .to_string(),
            );
        }

        let previous_provider_id =
            crate::settings::get_effective_current_provider(&self.db, &app_type_enum)
                .map_err(|e| format!("读取当前供应商失败: {e}"))?;
        let previous_local_provider_id = crate::settings::get_current_provider(&app_type_enum);
        let logical_target_changed = previous_provider_id.as_deref() != Some(provider_id);

        let has_backup = self
            .db
            .get_live_backup(app_type_enum.as_str())
            .await
            .map_err(|e| format!("读取 {app_type} 备份失败: {e}"))?
            .is_some();
        let live_taken_over = self.detect_takeover_in_live_config_for_app(&app_type_enum);
        let should_sync_backup = has_backup || live_taken_over;

        // All fallible backup/live writes must finish before committing the logical
        // current provider. Otherwise a failed hot switch leaves the UI pointing at
        // the new provider while the proxy still serves the old one (and the next
        // query may fall back to the first provider).
        let previous_selection = if should_sync_backup {
            Some(
                self.db
                    .snapshot_provider_update_selection(app_type_enum.as_str())
                    .map_err(|e| format!("读取 {app_type} 原供应商选择和备份失败: {e}"))?,
            )
        } else {
            None
        };
        let previous_codex_live = if should_sync_backup && matches!(app_type_enum, AppType::Codex) {
            LiveSnapshot::capture(&app_type_enum)
                .map_err(|error| format!("读取 Codex 原 Live 配置失败: {error}"))?
        } else {
            None
        };

        let mut codex_receipts = Vec::new();
        let prepare_result: Result<(), String> = async {
            if should_sync_backup {
                self.update_live_backup_from_provider_inner(app_type, &provider)
                    .await?;

                if matches!(app_type_enum, AppType::Claude) {
                    self.sync_claude_live_from_provider_while_proxy_active(&provider)
                        .await?;
                } else if live_taken_over && matches!(app_type_enum, AppType::Codex) {
                    codex_receipts.push(
                        self.sync_codex_live_from_provider_while_proxy_active_receipted(&provider)
                            .await?,
                    );
                } else if live_taken_over && matches!(app_type_enum, AppType::GrokBuild) {
                    self.sync_grok_live_from_provider_while_proxy_active(&provider)
                        .await?;
                }
            }

            if has_backup && !live_taken_over && matches!(app_type_enum, AppType::Codex) {
                let effective_settings = build_effective_settings_with_common_config(
                    self.db.as_ref(),
                    &AppType::Codex,
                    &provider,
                )
                .map_err(|e| format!("构建 Codex 有效配置失败: {e}"))?;
                let auth = effective_settings
                    .get("auth")
                    .ok_or_else(|| "Codex 供应商缺少 auth 配置".to_string())?;
                let config_str = effective_settings.get("config").and_then(|v| v.as_str());
                let profile =
                    crate::proxy::providers::resolve_codex_catalog_tool_profile(&provider);
                let snippet =
                    crate::services::provider::codex_common_snippet(self.db.as_ref(), &provider)
                        .map_err(|e| format!("读取 Codex 通用配置失败: {e}"))?;

                codex_receipts.push(
                    crate::codex_config::write_codex_provider_live_with_catalog(
                        &effective_settings,
                        provider.category.as_deref(),
                        auth,
                        config_str,
                        snippet.as_ref(),
                        profile,
                    )
                    .map_err(|e| format!("写入 Codex 配置失败: {e}"))?,
                );
            }

            Ok(())
        }
        .await;

        if let Err(error) = prepare_result {
            let rollback = self
                .rollback_hot_switch_preparation(
                    &app_type_enum,
                    previous_selection.as_ref(),
                    previous_provider_id.as_deref(),
                    should_sync_backup,
                    live_taken_over,
                    previous_codex_live.as_ref(),
                    codex_receipts,
                )
                .await;
            return Err(match rollback {
                Ok(()) => error,
                Err(rollback_error) => format!("{error}；回滚失败: {rollback_error}"),
            });
        }

        if let Err(error) = crate::settings::set_current_provider(&app_type_enum, Some(provider_id))
        {
            let rollback = self
                .rollback_hot_switch_preparation(
                    &app_type_enum,
                    previous_selection.as_ref(),
                    previous_provider_id.as_deref(),
                    should_sync_backup,
                    live_taken_over,
                    previous_codex_live.as_ref(),
                    codex_receipts,
                )
                .await;
            return Err(match rollback {
                Ok(()) => format!("更新本地当前供应商失败: {error}"),
                Err(rollback_error) => {
                    format!("更新本地当前供应商失败: {error}；回滚失败: {rollback_error}")
                }
            });
        }
        if let Err(error) =
            self.db
                .commit_provider_selection(app_type_enum.as_str(), provider_id, enable_failover)
        {
            let mut rollback_errors = Vec::new();
            if let Err(rollback_error) = crate::settings::set_current_provider(
                &app_type_enum,
                previous_local_provider_id.as_deref(),
            ) {
                rollback_errors.push(format!("恢复本地当前供应商失败: {rollback_error}"));
            }
            if let Err(rollback_error) = self
                .rollback_hot_switch_preparation(
                    &app_type_enum,
                    previous_selection.as_ref(),
                    previous_provider_id.as_deref(),
                    should_sync_backup,
                    live_taken_over,
                    previous_codex_live.as_ref(),
                    codex_receipts,
                )
                .await
            {
                rollback_errors.push(rollback_error);
            }

            let base_error = format!("更新当前供应商失败: {error}");
            return Err(if rollback_errors.is_empty() {
                base_error
            } else {
                format!(
                    "{base_error}；热切换回滚失败: {}",
                    rollback_errors.join("；")
                )
            });
        }

        if logical_target_changed {
            self.advance_route_revision(app_type_enum.as_str());
        }

        if let Some(server) = self.server.read().await.as_ref() {
            server
                .set_active_target(app_type_enum.as_str(), &provider.id, &provider.name)
                .await;
        }

        Ok(HotSwitchOutcome {
            logical_target_changed,
        })
    }

    #[cfg(test)]
    async fn lock_switch_for_test(&self, app_type: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.switch_locks.lock_for_app(app_type).await
    }

    fn preserve_toml_mcp_servers_from_existing_config(
        target_settings: &mut Value,
        existing_config: &Value,
    ) -> Result<(), String> {
        let target_obj = target_settings
            .as_object_mut()
            .ok_or_else(|| "TOML 应用备份必须是 JSON 对象".to_string())?;

        let target_config = target_obj
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut target_doc = if target_config.trim().is_empty() {
            toml_edit::DocumentMut::new()
        } else {
            target_config
                .parse::<toml_edit::DocumentMut>()
                .map_err(|e| format!("解析新的 config.toml 失败: {e}"))?
        };

        let existing_config = existing_config
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if existing_config.trim().is_empty() {
            target_obj.insert("config".to_string(), json!(target_doc.to_string()));
            return Ok(());
        }

        let existing_doc = existing_config
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| format!("解析现有 config.toml 备份失败: {e}"))?;

        if let Some(existing_mcp_servers) = existing_doc.get("mcp_servers") {
            match target_doc.get_mut("mcp_servers") {
                Some(target_mcp_servers) => {
                    if let (Some(target_table), Some(existing_table)) = (
                        target_mcp_servers.as_table_like_mut(),
                        existing_mcp_servers.as_table_like(),
                    ) {
                        for (server_id, server_item) in existing_table.iter() {
                            if target_table.get(server_id).is_none() {
                                target_table.insert(server_id, server_item.clone());
                            }
                        }
                    } else {
                        log::warn!(
                            "config.toml contains a non-table mcp_servers section; skipping MCP merge"
                        );
                    }
                }
                None => {
                    target_doc["mcp_servers"] = existing_mcp_servers.clone();
                }
            }
        }

        target_obj.insert("config".to_string(), json!(target_doc.to_string()));
        Ok(())
    }

    /// L3: project a Codex line's effective settings onto an existing
    /// `{ auth, config }` (the takeover backup or live) by the key ownership
    /// table, so local-shared keys and user MCP servers survive takeover and
    /// exit-restore exactly as they survive a direct switch.
    fn project_codex_line_onto_existing(
        &self,
        target_settings: &mut Value,
        existing: &Value,
        provider: &Provider,
    ) -> Result<(), String> {
        let snippet = crate::services::provider::codex_common_snippet(self.db.as_ref(), provider)
            .map_err(|e| format!("读取 Codex 通用配置失败: {e}"))?;
        let line = target_settings
            .get("config")
            .and_then(Value::as_str)
            .unwrap_or("");
        let base = existing.get("config").and_then(Value::as_str).unwrap_or("");
        let projected = crate::codex_key_ownership::project_codex_line_onto_live(
            line,
            base,
            provider.category.as_deref() == Some("official"),
            None,
        )
        .map_err(|e| format!("投影 Codex 配置失败: {e}"))?;
        crate::codex_config::ensure_catalog_reference_preserved(base, &projected)
            .map_err(|e| format!("投影 Codex 配置失败: {e}"))?;
        // The restore backup and active live each own their original shared
        // values. Never reuse metadata from the target or the other scope.
        let (projected, ledger) = crate::codex_common_projection::project(
            &projected,
            snippet.as_ref(),
            Self::codex_projection_metadata(existing)?,
        )
        .map_err(|e| format!("投影 Codex 通用配置失败: {e}"))?;
        let target_obj = target_settings
            .as_object_mut()
            .ok_or_else(|| "Codex 配置必须是 JSON 对象".to_string())?;
        target_obj.insert("config".to_string(), json!(projected));
        target_obj.insert(
            crate::codex_common_projection::BACKUP_KEY.to_string(),
            json!(ledger),
        );
        Ok(())
    }

    /// Move a line's API key from its `auth` into config.toml's
    /// `experimental_bearer_token`, so a config-only takeover backup still
    /// authenticates the line after exit-restore.
    fn fold_codex_line_key_into_config(target_settings: &mut Value) -> Result<(), String> {
        let Some(target_obj) = target_settings.as_object_mut() else {
            return Ok(());
        };
        let provider_auth = target_obj.get("auth").cloned().unwrap_or_else(|| json!({}));
        if let Some(config_text) = target_obj.get("config").and_then(|value| value.as_str()) {
            let live_config = crate::codex_config::prepare_codex_provider_live_config(
                &provider_auth,
                config_text,
            )
            .map_err(|e| format!("更新 Codex 备份配置失败: {e}"))?;
            target_obj.insert("config".to_string(), json!(live_config));
        }
        Ok(())
    }

    /// 代理模式下切换供应商（热切换，并按需刷新代理安全的 Live 显示字段）
    pub async fn switch_proxy_target(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<(), String> {
        let outcome = self.hot_switch_provider(app_type, provider_id).await?;

        if outcome.logical_target_changed {
            log::info!("代理模式：已切换 {app_type} 的目标供应商为 {provider_id}");
        } else {
            log::debug!("代理模式：{app_type} 已对齐到目标供应商 {provider_id}");
        }
        Ok(())
    }

    // ==================== Live 配置读写辅助方法 ====================

    /// 接管 Codex 时，本地客户端必须继续以 Responses wire API 访问代理。
    /// 真实上游是否走 Chat Completions 由 provider 配置决定，并在代理内部转换。
    fn apply_codex_proxy_toml_config_for_provider(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
    ) -> Result<String, String> {
        if provider.is_some_and(crate::proxy::providers::is_codex_official_provider) {
            // Same session bucket as the direct official line (`openai`, or
            // `custom` with unified session history), never `cc-switch-official`.
            return crate::codex_config::apply_codex_official_proxy_route(
                toml_str,
                proxy_url,
                crate::settings::unify_codex_session_history(),
            )
            .map_err(|e| format!("生成 Codex 官方接管配置失败: {e}"));
        }

        // MH-21: a config just switched away from official (or never touched
        // by us) has no `model_provider`, which update_codex_toml_field
        // treats as "the built-in `openai` provider, which carries
        // requires_openai_auth". Force a non-reserved id first so the
        // base_url write below creates a real [model_providers.custom]
        // table instead of silently redirecting the official provider's
        // endpoint to our local proxy while it still carries that flag.
        let toml_str = &crate::codex_config::ensure_non_reserved_codex_model_provider(toml_str)
            .map_err(|e| format!("准备 Codex 第三方线路失败: {e}"))?;
        let updated = crate::codex_config::update_codex_toml_field(toml_str, "base_url", proxy_url)
            .map_err(|e| format!("更新 Codex 代理地址失败: {e}"))?;
        let mut updated =
            crate::codex_config::update_codex_toml_field(&updated, "wire_api", "responses")
                .map_err(|e| format!("更新 Codex wire_api 失败: {e}"))?;

        if let Some(upstream_model) =
            provider.and_then(crate::proxy::providers::codex_provider_upstream_model)
        {
            updated =
                crate::codex_config::update_codex_toml_field(&updated, "model", &upstream_model)
                    .map_err(|e| format!("更新 Codex 上游模型失败: {e}"))?;
        }

        Ok(updated)
    }

    fn apply_codex_takeover_auth_placeholder(settings: &mut Value, provider: Option<&Provider>) {
        if provider.is_some_and(crate::proxy::providers::is_codex_official_provider) {
            return;
        }

        if let Some(auth) = settings.get_mut("auth").and_then(|v| v.as_object_mut()) {
            auth.insert("OPENAI_API_KEY".to_string(), json!(proxy_token()));
        } else if let Some(root) = settings.as_object_mut() {
            root.insert(
                "auth".to_string(),
                json!({ "OPENAI_API_KEY": proxy_token() }),
            );
        }
    }

    fn apply_codex_takeover_fields_for_provider(
        settings: &mut Value,
        proxy_base_url: &str,
        provider: &Provider,
    ) -> Result<(), String> {
        Self::apply_codex_takeover_auth_placeholder(settings, Some(provider));
        let config_text = settings
            .get("config")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let projected = Self::apply_codex_proxy_toml_config_for_provider(
            &config_text,
            proxy_base_url,
            Some(provider),
        )?;
        settings["config"] = json!(projected);
        Self::attach_codex_model_catalog_from_provider(settings, Some(provider));
        Ok(())
    }

    fn attach_codex_model_catalog_from_provider(
        live_config: &mut Value,
        provider: Option<&Provider>,
    ) {
        let Some(provider) = provider else {
            return;
        };

        let model_catalog = provider
            .settings_config
            .get("modelCatalog")
            .cloned()
            .unwrap_or_else(|| json!({ "models": [] }));

        if let Some(root) = live_config.as_object_mut() {
            root.insert("modelCatalog".to_string(), model_catalog);
        }
    }

    fn read_claude_live(&self) -> Result<Value, String> {
        let path = get_claude_settings_path();
        if !path.exists() {
            return Err("Claude 配置文件不存在".to_string());
        }

        let mut value: Value =
            read_json_file(&path).map_err(|e| format!("读取 Claude 配置失败: {e}"))?;

        if value.is_null() {
            value = json!({});
        }

        if !value.is_object() {
            let kind = match &value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            return Err(format!(
                "Claude 配置文件格式错误：根节点必须是 JSON 对象（当前为 {kind}），路径: {}",
                path.display()
            ));
        }

        Ok(value)
    }

    fn write_claude_live(&self, config: &Value) -> Result<(), String> {
        let path = get_claude_settings_path();
        let settings = crate::services::provider::sanitize_claude_settings_for_live(config);
        crate::services::provider::write_claude_settings_coordinated(&path, &settings)
            .map_err(|e| format!("写入 Claude 配置失败: {e}"))
    }

    fn read_codex_live(&self) -> Result<Value, String> {
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
        if snapshots.auth.contents().is_none()
            && snapshots
                .config_text()
                .map_err(|e| e.to_string())?
                .trim()
                .is_empty()
        {
            return Err("Codex 配置文件不存在".to_string());
        }
        Self::codex_settings_from_snapshots(&snapshots)
    }

    /// Decode exactly the original CAS observation; never re-read live files
    /// after projection and adopt another program's edits as our baseline.
    fn codex_settings_from_snapshots(
        snapshots: &crate::codex_live_write::CodexLiveSnapshots,
    ) -> Result<Value, String> {
        let config = snapshots.config_text().map_err(|e| e.to_string())?;
        crate::codex_config::validate_config_toml(config).map_err(|e| e.to_string())?;
        let auth = snapshots.auth_value().map_err(|e| e.to_string())?;
        let mut settings = json!({ "auth": auth, "config": config });
        if let Some(ledger) = snapshots
            .common_projection_text()
            .map_err(|e| e.to_string())?
        {
            settings[crate::codex_common_projection::BACKUP_KEY] = json!(ledger);
        }
        Ok(settings)
    }

    fn codex_projection_metadata(settings: &Value) -> Result<Option<&str>, String> {
        settings
            .get(crate::codex_common_projection::BACKUP_KEY)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| "Codex 通用配置投影备份元数据必须是字符串".to_string())
            })
            .transpose()
    }

    fn write_codex_live(&self, config: &Value) -> Result<(), String> {
        self.write_codex_live_verbatim(config)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn write_codex_live_for_provider(
        &self,
        config: &Value,
        provider: Option<&Provider>,
    ) -> Result<(), String> {
        let Some(provider) = provider else {
            if crate::settings::preserve_codex_official_auth_on_switch() {
                if let (Some(auth), Some(config_str)) = (
                    config.get("auth"),
                    config.get("config").and_then(|v| v.as_str()),
                ) {
                    if auth
                        .get("OPENAI_API_KEY")
                        .and_then(|v| v.as_str())
                        .is_some_and(is_proxy_token)
                    {
                        let live_config = crate::codex_config::prepare_codex_provider_live_config(
                            auth, config_str,
                        )
                        .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
                        crate::codex_config::write_codex_live_config_atomic(Some(&live_config))
                            .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
                        return Ok(());
                    }
                }
            }

            return self.write_codex_live_verbatim(config);
        };

        let auth = config
            .get("auth")
            .ok_or_else(|| "Codex 配置缺少 auth 字段".to_string())?;
        let config_str = config.get("config").and_then(|v| v.as_str());
        let profile = crate::proxy::providers::resolve_codex_catalog_tool_profile(provider);
        let snippet = crate::services::provider::codex_common_snippet(self.db.as_ref(), provider)
            .map_err(|e| format!("读取 Codex 通用配置失败: {e}"))?;

        crate::codex_config::write_codex_provider_live_with_catalog(
            config,
            provider.category.as_deref(),
            auth,
            config_str,
            snippet.as_ref(),
            profile,
        )
        .map(|_| ())
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))
    }

    fn codex_auth_has_proxy_placeholder(auth: &Value) -> bool {
        auth.get("OPENAI_API_KEY")
            .and_then(|v| v.as_str())
            .is_some_and(is_proxy_token)
    }

    fn write_codex_takeover_live_for_provider(
        &self,
        config: &Value,
        provider: Option<&Provider>,
        snapshots: crate::codex_live_write::CodexLiveSnapshots,
    ) -> Result<AppliedChangeset, String> {
        use crate::codex_live_write::{plan_with_snapshots, CodexLiveWrite, LiveFile};

        let official_passthrough =
            provider.is_some_and(crate::proxy::providers::is_codex_official_provider);
        let ledger = Self::codex_projection_metadata(config)?
            .ok_or_else(|| "Codex 接管配置缺少通用配置投影记录".to_string())?;
        // Takeover never owns the long-lived ChatGPT login, independently of
        // the direct-switch compatibility setting or the placeholder's shape.
        let config_str = config.get("config").and_then(Value::as_str).unwrap_or("");
        crate::codex_config::ensure_catalog_reference_preserved(
            snapshots.config_text().map_err(|e| e.to_string())?,
            config_str,
        )
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
        let profile = provider
            .map(crate::proxy::providers::resolve_codex_catalog_tool_profile)
            .unwrap_or(crate::codex_config::CodexCatalogToolProfile::ProxyChat);
        let prepared = crate::codex_config::prepare_codex_live_config_text_with_optional_catalog(
            config, config_str, profile,
        )
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
        let live_config = if official_passthrough {
            prepared.config_text
        } else {
            let normalized =
                crate::codex_config::normalize_codex_third_party_auth_config(&prepared.config_text)
                    .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
            crate::codex_config::prepare_codex_provider_live_config(
                config.get("auth").unwrap_or(&Value::Null),
                &normalized,
            )
            .map_err(|e| format!("写入 Codex 配置失败: {e}"))?
        };
        plan_with_snapshots(
            CodexLiveWrite {
                auth: LiveFile::Keep,
                config: LiveFile::Write(&live_config),
                model_catalog: prepared
                    .model_catalog
                    .as_deref()
                    .map_or(LiveFile::Keep, LiveFile::Write),
                common_projection: LiveFile::Write(ledger),
            },
            snapshots,
        )
        .and_then(|plan| plan.commit())
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))
    }

    fn write_codex_live_verbatim(&self, config: &Value) -> Result<(), String> {
        let snapshots = crate::codex_live_write::CodexLiveSnapshots::read()
            .map_err(|e| format!("读取 Codex Live 快照失败: {e}"))?;
        self.write_codex_live_verbatim_observed(config, snapshots)
            .map(|_| ())
    }

    fn write_codex_live_verbatim_observed(
        &self,
        config: &Value,
        snapshots: crate::codex_live_write::CodexLiveSnapshots,
    ) -> Result<AppliedChangeset, String> {
        self.write_codex_live_verbatim_observed_with_profile(
            config,
            snapshots,
            crate::codex_config::CodexCatalogToolProfile::ProxyChat,
        )
    }

    fn write_codex_live_verbatim_observed_with_profile(
        &self,
        config: &Value,
        snapshots: crate::codex_live_write::CodexLiveSnapshots,
        profile: crate::codex_config::CodexCatalogToolProfile,
    ) -> Result<AppliedChangeset, String> {
        use crate::codex_live_write::{plan_with_snapshots, CodexLiveWrite, LiveFile};

        let auth = config.get("auth");
        let config_str = config.get("config").and_then(|v| v.as_str());
        let ledger = Self::codex_projection_metadata(config)?;
        // A legacy config-only backup has no ledger. Remove the active scope's
        // ledger with the restored config, rather than attributing its values
        // to the restored file. Auth-only cleanup does not own the ledger.
        let common_projection = if config_str.is_some() {
            LiveFile::restore(ledger)
        } else {
            LiveFile::Keep
        };

        // Decide the config.toml text ONCE, before splitting on auth. A stored
        // Codex backup comes in two shapes needing opposite handling:
        //  - snapshot backup (`read_codex_live_settings`): no inline `modelCatalog`;
        //    the config text already carries the live `model_catalog_json` pointer
        //    → keep raw, or projection would strip it.
        //  - provider-rebuilt backup (`update_live_backup_from_provider`): inline
        //    `modelCatalog` (DB SSOT) with a pointer-less config text → project,
        //    or the mapping is lost on restore.
        // The projection decision is orthogonal to auth: a provider-rebuilt backup
        // can pair an inline `modelCatalog` with empty/absent `auth.json` (the key
        // living in the config's `experimental_bearer_token`). Computing it up here
        // keeps every config-writing branch — write-auth, delete-auth, no-auth —
        // consistent instead of letting the empty-auth path skip projection.
        // Verbatim restore has no Provider in hand (we only have the stored
        // backup config), so the catalog tool profile can't be recovered here.
        // Default to ProxyChat: a restored native-direct backup keeps its inline
        // modelCatalog but would not get apply_patch re-stripped until the next
        // provider switch rewrites it via write_live_snapshot. Acceptable known
        // limitation (restore-of-deleted-provider-backup only).
        let prepared_cfg = config_str
            .map(|cfg| {
                if config.get("modelCatalog").is_some() {
                    crate::codex_config::ensure_catalog_reference_preserved(
                        snapshots.config_text()?,
                        cfg,
                    )?;
                }
                crate::codex_config::prepare_codex_live_config_text_with_optional_catalog(
                    config, cfg, profile,
                )
            })
            .transpose()
            .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;

        // A takeover backup holds config.toml only (MH-17), so restoring it
        // never writes auth.json. An `auth` here comes from the placeholder
        // cleanup of the current live files. An empty one must not destroy an
        // existing Codex login either (the built-in empty `codex-official`
        // seed).
        let auth = auth
            .filter(|auth| !auth.as_object().is_some_and(|obj| obj.is_empty()))
            .map_or(LiveFile::Keep, LiveFile::Write);
        let config = prepared_cfg
            .as_ref()
            .map(|prepared| prepared.config_text.as_str())
            .map_or(LiveFile::Keep, LiveFile::Write);
        let model_catalog = prepared_cfg
            .as_ref()
            .and_then(|prepared| prepared.model_catalog.as_deref())
            .map_or(LiveFile::Keep, LiveFile::Write);
        plan_with_snapshots(
            CodexLiveWrite {
                auth,
                config,
                model_catalog,
                common_projection,
            },
            snapshots,
        )
        .and_then(|plan| plan.commit())
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))
    }

    fn read_gemini_live(&self) -> Result<Value, String> {
        use crate::gemini_config::{env_to_json, get_gemini_env_path, read_gemini_env};

        let env_path = get_gemini_env_path();
        if !env_path.exists() {
            return Err("Gemini .env 文件不存在".to_string());
        }

        let env_map = read_gemini_env().map_err(|e| format!("读取 Gemini env 失败: {e}"))?;
        Ok(env_to_json(&env_map))
    }

    fn write_gemini_live(&self, config: &Value) -> Result<(), String> {
        use crate::gemini_config::{json_to_env, write_gemini_env_atomic};

        let env_map = json_to_env(config).map_err(|e| format!("转换 Gemini 配置失败: {e}"))?;
        write_gemini_env_atomic(&env_map).map_err(|e| format!("写入 Gemini env 失败: {e}"))?;
        Ok(())
    }

    fn read_grok_live(&self) -> Result<Value, String> {
        crate::grok_config::read_grok_live_settings()
            .map_err(|e| format!("读取 Grok Build 配置失败: {e}"))
    }

    fn write_grok_live(&self, config: &Value) -> Result<(), String> {
        crate::grok_config::write_grok_live_settings(config)
            .map_err(|e| format!("写入 Grok Build 配置失败: {e}"))
    }

    // ==================== 原有方法 ====================

    /// 获取服务器状态
    pub async fn get_status(&self) -> Result<ProxyStatus, String> {
        if let Some(server) = self.server.read().await.as_ref() {
            Ok(server.get_status().await)
        } else {
            // 服务器未运行时返回默认状态
            Ok(ProxyStatus {
                running: false,
                ..Default::default()
            })
        }
    }

    /// 获取代理配置
    pub async fn get_config(&self) -> Result<ProxyConfig, String> {
        self.db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))
    }

    /// 更新配置时保持 DB、监听服务和接管文件一致；失败则补偿旧状态。
    pub async fn update_config(&self, config: &ProxyConfig) -> Result<(), String> {
        let _lifecycle_guard = self.lock_lifecycle().await;
        let previous = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| e.to_string())?;
        let mut next = config.clone();
        next.live_takeover_active = previous.live_takeover_active;
        let restart = next.listen_address != previous.listen_address
            || next.listen_port != previous.listen_port;
        if restart {
            self.ensure_desktop_gateway_idle().await?;
        }
        // Same lock order as takeover/hot-switch: lifecycle -> app -> server.
        let mut switch_guards = Vec::new();
        for app in ["claude", "codex", "gemini", "grokbuild"] {
            switch_guards.push(self.lock_switch_for_app(app).await);
        }
        let mut server_guard = self.server.write().await;
        if server_guard.is_none() || !restart {
            self.db
                .update_proxy_config(next.clone())
                .await
                .map_err(|e| e.to_string())?;
            if let Some(server) = server_guard.as_ref() {
                server.apply_runtime_config(&next).await;
            }
            return Ok(());
        }
        let mut snapshots = Vec::new();
        for app in [
            AppType::Claude,
            AppType::Codex,
            AppType::Gemini,
            AppType::GrokBuild,
        ] {
            let enabled = self
                .db
                .get_proxy_config_for_app(app.as_str())
                .await
                .map_err(|e| format!("读取接管状态失败: {e}"))?
                .enabled;
            if enabled || self.detect_takeover_in_live_config_for_app(&app) {
                snapshots.push((
                    app.clone(),
                    LiveSnapshot::capture(&app)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("无法备份 {} Live 配置", app.as_str()))?,
                ));
            }
        }
        server_guard
            .as_ref()
            .unwrap()
            .stop()
            .await
            .map_err(|e| format!("停止旧代理失败，配置未修改: {e}"))?;
        server_guard.take();
        drop(server_guard);

        let mut codex_receipts = Vec::new();
        let attempt: Result<(), String> = async {
            let server = ProxyServer::new_with_route_revisions(
                next.clone(),
                self.db.clone(),
                self.app_handle.read().await.clone(),
                self.route_revisions.clone(),
            );
            let info = server
                .start()
                .await
                .map_err(|e| format!("启动新代理失败: {e}"))?;
            *self.server.write().await = Some(server);
            if next.listen_port == 0 {
                next.listen_port = info.port;
            }
            self.db
                .update_proxy_config(next.clone())
                .await
                .map_err(|e| format!("保存代理配置失败: {e}"))?;
            for (app, _) in &snapshots {
                if let Some(receipt) = self.takeover_live_config_strict(app).await? {
                    codex_receipts.push(receipt);
                }
            }
            Ok(())
        }
        .await;
        if let Err(primary) = attempt {
            let mut failures = Vec::new();
            let mut guard = self.server.write().await;
            if let Some(server) = guard.as_ref() {
                match server.stop().await {
                    Ok(()) => {
                        guard.take();
                    }
                    Err(e) => failures.push(format!("停止新代理失败: {e}")),
                }
            }
            if let Err(e) = self.db.update_proxy_config(previous.clone()).await {
                failures.push(format!("恢复旧代理配置失败: {e}"));
            }
            if guard.is_none() {
                let restored = ProxyServer::new_with_route_revisions(
                    previous.clone(),
                    self.db.clone(),
                    self.app_handle.read().await.clone(),
                    self.route_revisions.clone(),
                );
                match restored.start().await {
                    Ok(_) => {
                        *guard = Some(restored);
                    }
                    Err(e) => failures.push(format!("恢复旧监听服务失败: {e}")),
                }
            }
            drop(guard);
            if let Err(error) = Self::rollback_codex_live_writes(codex_receipts) {
                failures.push(error);
            }
            for (_, snapshot) in &snapshots {
                if let Err(e) = snapshot.restore_after_failed_write() {
                    failures.push(format!("恢复 Live 配置失败: {e}"));
                }
            }
            return Err(if failures.is_empty() {
                format!("{primary}；已恢复原代理配置和服务")
            } else {
                format!("{primary}；回滚未完成：{}", failures.join("; "))
            });
        }
        Ok(())
    }

    /// 检查服务器是否正在运行
    pub async fn is_running(&self) -> bool {
        self.server.read().await.is_some()
    }

    /// 热更新熔断器配置
    ///
    /// 如果代理服务器正在运行，将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: crate::proxy::CircuitBreakerConfig,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server.update_circuit_breaker_configs(config).await;
            log::info!("已热更新运行中的熔断器配置");
        } else {
            log::debug!("代理服务器未运行，熔断器配置将在下次启动时生效");
        }
        Ok(())
    }

    /// 热更新指定应用的熔断器配置
    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: crate::proxy::CircuitBreakerConfig,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server
                .update_circuit_breaker_config_for_app(app_type, config)
                .await;
            log::info!("已热更新 {app_type} 运行中的熔断器配置");
        } else {
            log::debug!("{app_type} 熔断器配置将在下次代理启动时生效");
        }
        Ok(())
    }

    /// 重置指定 Provider 的熔断器
    ///
    /// 如果代理服务器正在运行，立即重置内存中的熔断器状态
    pub async fn reset_provider_circuit_breaker(
        &self,
        provider_id: &str,
        app_type: &str,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server
                .reset_provider_circuit_breaker(provider_id, app_type)
                .await;
            log::info!("已重置 Provider {provider_id} (app: {app_type}) 的熔断器");
        }
        Ok(())
    }

    /// 移出故障转移队列：DB 清掉它的健康状态，运行中的路由也丢掉它的熔断器，
    /// 同时推进路由版本号使任何在途的故障转移不会再切回已被移出的供应商。
    // Adapted from farion1231/cc-switch bd3d3880 (MIT)
    pub async fn remove_from_failover_queue(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<(), crate::error::AppError> {
        let _switch_guard = self.lock_switch_for_app(app_type).await;
        self.db.remove_from_failover_queue(app_type, provider_id)?;
        self.advance_route_revision(app_type);
        self.forget_circuit_breakers(app_type, Some(provider_id))
            .await;
        Ok(())
    }

    /// 清掉一个应用的健康状态，DB 和运行中路由的熔断器一起清。
    // Adapted from farion1231/cc-switch bd3d3880 (MIT)
    pub async fn clear_provider_health_for_app(
        &self,
        app_type: &str,
    ) -> Result<(), crate::error::AppError> {
        self.db.clear_provider_health_for_app(app_type).await?;
        self.forget_circuit_breakers(app_type, None).await;
        Ok(())
    }

    async fn forget_circuit_breakers(&self, app_type: &str, provider_id: Option<&str>) {
        if let Some(server) = self.server.read().await.as_ref() {
            server.forget_circuit_breakers(app_type, provider_id).await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn provider_router(
        &self,
    ) -> Option<Arc<crate::proxy::provider_router::ProviderRouter>> {
        self.server
            .read()
            .await
            .as_ref()
            .map(|server| server.provider_router())
    }
}

#[cfg(test)]
mod tests {
    async fn seed_distinct_app_proxy_configs(db: &Database) -> Vec<Value> {
        let mut configs = Vec::new();
        for (app, retries) in [("claude", 6), ("codex", 0), ("gemini", 2), ("grokbuild", 3)] {
            let mut config = db.get_proxy_config_for_app(app).await.unwrap();
            config.enabled = retries % 2 == 0;
            config.auto_failover_enabled = retries % 2 != 0;
            config.max_retries = retries;
            config.streaming_first_byte_timeout = 30 + retries;
            config.streaming_idle_timeout = 90 + retries;
            config.non_streaming_timeout = 300 + retries;
            config.circuit_failure_threshold = 5 + retries;
            configs.push(serde_json::to_value(&config).unwrap());
            db.update_proxy_config_for_app(config).await.unwrap();
        }
        configs
    }

    async fn assert_app_proxy_configs_unchanged(db: &Database, configs: &[Value]) {
        for expected in configs {
            let app = expected["appType"].as_str().unwrap();
            let actual = db.get_proxy_config_for_app(app).await.unwrap();
            assert_eq!(serde_json::to_value(actual).unwrap(), *expected, "{app}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn shutdown_preserves_app_proxy_configs() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let configs = seed_distinct_app_proxy_configs(&db).await;
        let service = ProxyService::new(db.clone());

        let backup = json!({"env": {"ANTHROPIC_BASE_URL": "https://example.com"}});
        let live = json!({"env": {
            "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
            "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER
        }});
        assert!(ProxyService::is_claude_live_taken_over(&live));
        write_json_file(&get_claude_settings_path(), &live).unwrap();
        db.save_live_backup("claude", &backup.to_string())
            .await
            .unwrap();

        service.stop_with_restore_keep_state().await.unwrap();

        assert_app_proxy_configs_unchanged(&db, &configs).await;
        assert_eq!(
            read_json_file::<Value>(&get_claude_settings_path()).unwrap(),
            backup
        );
        assert!(db.get_live_backup("claude").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_listener_start_preserves_persisted_state() {
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = db.get_global_proxy_config().await.unwrap();
        config.listen_port = occupied.local_addr().unwrap().port();
        config.proxy_enabled = false;
        db.update_global_proxy_config(config.clone()).await.unwrap();
        assert!(service.start().await.is_err());
        assert!(!service.is_running().await);
        assert_eq!(
            serde_json::to_value(db.get_global_proxy_config().await.unwrap()).unwrap(),
            serde_json::to_value(config).unwrap()
        );
    }

    #[tokio::test]
    async fn ephemeral_port_preserves_app_proxy_configs() {
        let db = Arc::new(Database::memory().unwrap());
        let configs = seed_distinct_app_proxy_configs(&db).await;
        let service = ProxyService::new(db.clone());
        let mut config = db.get_proxy_config().await.unwrap();
        config.listen_port = 0;
        let mut expected_global = db.get_global_proxy_config().await.unwrap();
        expected_global.listen_port = 23456;
        expected_global.proxy_enabled = true;

        service
            .persist_started_listener(&config, 23456)
            .await
            .unwrap();

        assert_app_proxy_configs_unchanged(&db, &configs).await;
        assert_eq!(
            serde_json::to_value(db.get_global_proxy_config().await.unwrap()).unwrap(),
            serde_json::to_value(expected_global).unwrap()
        );

        config.listen_port = 23456;
        service
            .persist_started_listener(&config, 34567)
            .await
            .unwrap();
        assert_eq!(
            db.get_global_proxy_config().await.unwrap().listen_port,
            23456
        );
        assert_app_proxy_configs_unchanged(&db, &configs).await;
    }

    use super::*;
    use crate::provider::ProviderMeta;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    struct TempHome {
        #[allow(dead_code)]
        dir: TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TempHome {
        fn new() -> Self {
            let dir = TempDir::new().expect("failed to create temp home");
            let original_home = env::var("HOME").ok();
            let original_userprofile = env::var("USERPROFILE").ok();
            let original_test_home = env::var("CC_SWITCH_TEST_HOME").ok();

            env::set_var("HOME", dir.path());
            env::set_var("USERPROFILE", dir.path());
            env::set_var("CC_SWITCH_TEST_HOME", dir.path());

            Self {
                dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => env::set_var("HOME", value),
                None => env::remove_var("HOME"),
            }

            match &self.original_userprofile {
                Some(value) => env::set_var("USERPROFILE", value),
                None => env::remove_var("USERPROFILE"),
            }

            match &self.original_test_home {
                Some(value) => env::set_var("CC_SWITCH_TEST_HOME", value),
                None => env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    fn assert_env_str(env: &Map<String, Value>, key: &str, expected: Option<&str>) {
        assert_eq!(env.get(key).and_then(|value| value.as_str()), expected);
    }

    async fn use_ephemeral_proxy_port(db: &Arc<Database>) {
        let mut proxy_config = db.get_proxy_config().await.expect("get test proxy config");
        proxy_config.listen_port = 0;
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config to an ephemeral port");
    }

    #[tokio::test]
    #[serial]
    async fn changing_to_an_occupied_port_restores_running_proxy_and_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let previous = service.start().await.expect("start");
        let old_config = db.get_proxy_config().await.unwrap();
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut next = old_config.clone();
        next.listen_address = "127.0.0.1".into();
        next.listen_port = occupied.local_addr().unwrap().port();
        let error = service
            .update_config(&next)
            .await
            .expect_err("occupied port");
        assert!(error.contains("已恢复"), "{error}");
        assert_eq!(
            db.get_proxy_config().await.unwrap().listen_port,
            old_config.listen_port
        );
        assert!(service.is_running().await);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", previous.port))
            .await
            .is_ok());
        service.stop().await.expect("stop restored server");
    }

    #[tokio::test]
    #[serial]
    async fn config_persistence_failure_restores_old_listener() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().unwrap());
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let old = service.start().await.unwrap();
        let previous = db.get_proxy_config().await.unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER reject_new_port BEFORE UPDATE OF listen_port ON proxy_config
             WHEN NEW.listen_port <> {} BEGIN SELECT RAISE(ABORT, 'reject new port'); END;",
                old.port
            ))
            .unwrap();
        // Reserve a distinct port while the old listener is still running.
        let reservation = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut next = previous.clone();
        next.listen_port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let error = service.update_config(&next).await.unwrap_err();
        assert!(error.contains("已恢复"), "{error}");
        assert_eq!(db.get_proxy_config().await.unwrap().listen_port, old.port);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", old.port))
            .await
            .is_ok());
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_new_port")
            .unwrap();
        service.stop().await.unwrap();
    }

    fn assert_codex_live_bytes_restored(before: &crate::codex_live_write::CodexLiveSnapshots) {
        let after =
            crate::codex_live_write::CodexLiveSnapshots::read().expect("read restored Codex files");
        assert_eq!(
            after.config.contents(),
            before.config.contents(),
            "config.toml bytes"
        );
        assert_eq!(
            after.auth.contents(),
            before.auth.contents(),
            "auth.json bytes"
        );
        assert_eq!(
            after.model_catalog.contents(),
            before.model_catalog.contents(),
            "catalog bytes"
        );
        assert_eq!(
            after.common_projection.contents(),
            before.common_projection.contents(),
            "projection ledger bytes"
        );
    }

    #[tokio::test]
    #[serial]
    async fn later_app_takeover_failure_restores_codex_files_and_old_listener() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let old = service.start().await.expect("start old listener");
        seed_codex_model_template();
        db.set_config_snippet("codex", Some("web_search = \"enabled\"\n".into()))
            .expect("set common snippet");
        let mut provider = Provider::with_id(
            "codex-port".into(),
            "Codex Port".into(),
            json!({
                "auth": { "OPENAI_API_KEY": "test-key" },
                "config": "model_provider = \"custom\"\nmodel = \"model-a\"\n[model_providers.custom]\nname = \"Custom\"\nbase_url = \"https://example.invalid/v1\"\nwire_api = \"responses\"\n",
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });
        db.save_provider("codex", &provider).expect("save provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select provider");
        crate::settings::set_current_provider(&AppType::Codex, Some(&provider.id))
            .expect("select local provider");
        service
            .write_codex_live_for_provider(&provider.settings_config, Some(&provider))
            .expect("seed direct Live");
        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("take over Codex");
        let before =
            crate::codex_live_write::CodexLiveSnapshots::read().expect("snapshot Codex files");
        assert!(
            before.common_projection.contents().is_some(),
            "exercise the projection ledger"
        );
        let backup_before = db.get_live_backup("codex").await.unwrap().unwrap();

        // Codex is rewritten first; official Grok then rejects takeover.
        crate::grok_config::write_grok_live_settings(&json!({
            "config": "[mcp_servers.echo]\ncommand = \"echo\"\n"
        }))
        .expect("seed official Grok Live");
        let mut grok = db.get_proxy_config_for_app("grokbuild").await.unwrap();
        grok.enabled = true;
        db.update_proxy_config_for_app(grok).await.unwrap();
        let previous = db.get_proxy_config().await.unwrap();
        let reservation = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut next = previous.clone();
        next.listen_port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let error = service
            .update_config(&next)
            .await
            .expect_err("late Grok takeover failure");
        assert!(error.contains("Grok Build"), "{error}");
        assert!(error.contains("已恢复"), "{error}");
        assert_codex_live_bytes_restored(&before);
        let backup_after = db.get_live_backup("codex").await.unwrap().unwrap();
        assert_eq!(backup_after.original_config, backup_before.original_config);
        assert_eq!(backup_after.backed_up_at, backup_before.backed_up_at);
        let restored = db.get_proxy_config().await.unwrap();
        assert_eq!(restored.listen_address, previous.listen_address);
        assert_eq!(restored.listen_port, previous.listen_port);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", old.port))
            .await
            .is_ok());
        service.stop().await.expect("stop restored listener");
    }

    #[tokio::test]
    #[serial]
    async fn stop_reports_persistence_failure_after_server_has_stopped() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        service.start().await.expect("start proxy server");
        assert!(service.is_running().await);

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER reject_proxy_disable
                 BEFORE UPDATE OF proxy_enabled ON proxy_config
                 WHEN NEW.proxy_enabled = 0
                 BEGIN
                   SELECT RAISE(ABORT, 'forced proxy state persistence failure');
                 END;",
            )
            .expect("install failure trigger");
        }

        let error = service
            .stop()
            .await
            .expect_err("state persistence failure must be reported");
        assert!(
            error.contains("代理服务器已停止")
                && error.contains("forced proxy state persistence failure"),
            "error must distinguish a stopped server from failed persistence: {error}"
        );
        assert!(
            !service.is_running().await,
            "the stopped server must not remain tracked after persistence fails"
        );
        assert!(
            db.get_global_proxy_config()
                .await
                .expect("read persisted global state")
                .proxy_enabled,
            "the failure injection should leave the stale DB flag visible to the caller"
        );
    }

    #[tokio::test]
    #[serial]
    async fn stop_with_restore_reports_post_stop_config_read_failure_as_persistence_issue() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        service.start().await.expect("start proxy server");
        assert!(service.is_running().await);

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch("DROP TABLE proxy_config;")
                .expect("force post-stop config read failure");
        }

        let error = service
            .stop_with_restore()
            .await
            .expect_err("post-stop persistence failure must be reported");
        assert!(
            error.contains("代理服务器已停止，但获取全局代理配置失败"),
            "error must report that the server already stopped: {error}"
        );
        assert!(
            !error.contains("停止本地代理失败"),
            "post-stop DB failure must not be mislabeled as a process stop failure: {error}"
        );
        assert!(
            !service.is_running().await,
            "the server handle must remain cleared after the read failure"
        );
    }

    #[tokio::test]
    #[serial]
    async fn stop_with_restore_reports_persistence_failure_without_claiming_stop_failed() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        service.start().await.expect("start proxy server");
        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER reject_proxy_disable_for_restore
                 BEFORE UPDATE OF proxy_enabled ON proxy_config
                 WHEN NEW.proxy_enabled = 0
                 BEGIN
                   SELECT RAISE(ABORT, 'forced restore persistence failure');
                 END;",
            )
            .expect("install failure trigger");
        }

        let error = service
            .stop_with_restore()
            .await
            .expect_err("persistence failure must remain visible after cleanup");
        assert!(
            error.contains("Live 配置已恢复；代理服务器已停止，但更新代理总开关失败"),
            "wrapper must report the actual stopped-server state: {error}"
        );
        assert!(
            !error.contains("停止本地代理失败"),
            "a persistence failure must not be relabeled as a server-stop failure: {error}"
        );
        assert!(!service.is_running().await);
    }

    async fn running_codex_base_url(service: &ProxyService) -> String {
        let status = service.get_status().await.expect("get proxy status");
        format!("http://127.0.0.1:{}/v1", status.port)
    }

    fn seed_codex_model_template() {
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            serde_json::to_string(&serde_json::json!({
                "models": [{
                    "slug": "gpt-5.5",
                    "display_name": "GPT-5.5",
                    "model_messages": { "instructions_template": "t" },
                    "additional_speed_tiers": [],
                    "context_window": 128000
                }]
            }))
            .expect("serialize models_cache"),
        )
        .expect("write models_cache.json");
    }

    #[test]
    fn managed_account_claude_takeover_uses_api_key_placeholder() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com",
                    "ANTHROPIC_MODEL": "claude-haiku-4.5"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_eq!(
            env.get("ANTHROPIC_API_KEY")
                .and_then(|value| value.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(
            env.get("ANTHROPIC_AUTH_TOKEN").is_none(),
            "managed OAuth providers should avoid Claude Auth Token login semantics"
        );
    }

    #[test]
    fn managed_account_claude_takeover_sources_copilot_models_from_provider() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com",
                    "ANTHROPIC_MODEL": "claude-sonnet-4.6",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4.5",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "claude-sonnet-4.6",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-sonnet-4.6",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "claude-sonnet-4.6[1M]"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_API_KEY": "stale-key",
                "ANTHROPIC_MODEL": "stale-model",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "stale-haiku",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "Stale Haiku",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "stale-sonnet",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "stale-opus",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Stale Opus",
                "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_MODEL", None);
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            Some("claude-haiku-4-5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            Some("claude-haiku-4.5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            Some("claude-sonnet-4-6"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            Some("claude-sonnet-4.6"),
        );
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL", Some("claude-opus-4-8"));
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            Some("claude-sonnet-4.6"),
        );
        assert_env_str(
            env,
            "CLAUDE_CODE_SUBAGENT_MODEL",
            Some("claude-sonnet-4.6[1M]"),
        );
        assert_env_str(env, "ANTHROPIC_API_KEY", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", None);
    }

    #[test]
    fn managed_account_claude_takeover_removes_stale_subagent_model_when_provider_omits_it() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "provider-sonnet"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_API_KEY": "stale-key",
                "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "CLAUDE_CODE_SUBAGENT_MODEL", None);
    }

    #[test]
    fn managed_account_claude_takeover_sources_codex_models_from_provider() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex",
                    "ANTHROPIC_MODEL": "gpt-5.4",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "gpt-5.4-mini",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "gpt-5.4",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "gpt-5.4"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_AUTH_TOKEN": "stale-token",
                "ANTHROPIC_MODEL": "stale-model",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "stale-haiku",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "Stale Haiku",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "stale-sonnet",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "stale-opus",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Stale Opus"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_MODEL", None);
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            Some("claude-haiku-4-5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            Some("gpt-5.4-mini"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            Some("claude-sonnet-4-6"),
        );
        assert_env_str(env, "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME", Some("gpt-5.4"));
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL", Some("claude-opus-4-8"));
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME", Some("gpt-5.4"));
        // Codex 系只保留 AUTH_TOKEN；双键会触发 Claude Code 告警（#4919）
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    #[test]
    fn managed_account_claude_takeover_codex_injects_auth_token_without_preexisting_key() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        // 全新安装/热切换形态：传入的 env 没有任何 token 键。
        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    #[test]
    fn managed_account_claude_takeover_xai_keeps_one_auth_key() {
        let mut provider = Provider::with_id(
            "xai".to_string(),
            "xAI".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.x.ai/v1"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "old-token",
                "ANTHROPIC_API_KEY": "old-key",
                "OPENAI_API_KEY": "old-openai-key"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(Value::as_object)
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "OPENAI_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_codex_by_base_url_keeps_auth_token() {
        // 无 provider_type meta、仅凭 base_url 识别为受管 codex 的供应商，
        // 也必须保留 AUTH_TOKEN 占位符（与策略选择共用同一判定族）。
        let provider = Provider::with_id(
            "codex-url-only".to_string(),
            "Codex (URL only)".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        assert!(provider.uses_managed_account_auth());
        assert!(!provider.is_codex_oauth());

        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    // #4919 复现场景：从第三方 Claude 供应商（live 已有 AUTH_TOKEN）切换到
    // Codex 受管供应商时，只应保留 AUTH_TOKEN 占位符，不得同时写入 API_KEY。
    #[test]
    fn managed_account_claude_takeover_codex_from_third_party_keeps_single_auth_key() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "sk-third-party"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_copilot_removes_stale_auth_token() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_AUTH_TOKEN": "stale-token"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_API_KEY", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", None);
    }

    #[test]
    fn normal_claude_takeover_without_token_keeps_auth_token_fallback() {
        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.example.com",
                "ANTHROPIC_MODEL": "claude-haiku-4.5"
            }
        });

        ProxyService::apply_claude_takeover_fields(&mut live_config, "http://127.0.0.1:15721");

        assert_eq!(
            live_config
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
                .and_then(|value| value.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(
            live_config
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_API_KEY"))
                .is_none(),
            "non-managed providers should retain the legacy fallback behavior"
        );
    }

    #[tokio::test]
    #[serial]
    async fn start_with_takeover_ephemeral_port_writes_actual_live_url() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "provider-key",
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set db current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("p1"))
            .expect("set local current provider");
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_API_KEY": "live-key",
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
                }
            }))
            .expect("seed claude live config");

        let info = service
            .start_with_takeover()
            .await
            .expect("start proxy with takeover");
        assert_ne!(info.port, 0, "OS should assign a concrete port");

        let stored_config = db.get_proxy_config().await.expect("read proxy config");
        assert_eq!(
            stored_config.listen_port, info.port,
            "resolved dynamic port should be persisted for DB-only proxy URL paths"
        );

        let live = service.read_claude_live().expect("read taken-over live");
        let base_url = live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(|value| value.as_str())
            .expect("taken-over base url");
        assert_eq!(base_url, format!("http://127.0.0.1:{}", info.port));
        assert!(
            !base_url.contains(":0"),
            "takeover must never write an unresolved :0 port"
        );

        service
            .stop_with_restore()
            .await
            .expect("stop proxy and restore live config");
    }

    #[test]
    #[serial]
    fn codex_custom_provider_live_write_preserves_oauth_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5-codex"
"#,
            ),
        )
        .expect("seed live OAuth auth");

        let mut provider = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        let takeover_settings = json!({
            "auth": {
                "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
            },
            "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#
        });

        service
            .write_codex_live_for_provider(&takeover_settings, Some(&provider))
            .expect("write provider-driven Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "third-party Codex proxy writes must not overwrite ChatGPT OAuth login state"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains("experimental_bearer_token"),
            "proxy placeholder should move into config.toml instead of auth.json"
        );
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "live config should carry the proxy placeholder token"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_oauth_auth_json_when_preserve_enabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());
        db.save_provider("codex", &provider)
            .expect("save DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "Codex takeover should not overwrite ChatGPT OAuth auth when preservation is enabled"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "takeover placeholder should move into config.toml"
        );
        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "Codex takeover detection should recognize config.toml placeholders"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_oauth_auth_json_even_when_provider_category_is_official() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "Codex takeover must not rewrite auth.json when preservation is enabled, even if provider category is stale or misclassified"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "takeover placeholder should move into config.toml"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_hot_switches_between_builtin_official_and_third_party() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        // Exercise the default setting: takeover itself must now preserve native
        // auth regardless of the legacy compatibility toggle.
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some("model = \"gpt-5.4\"\n"))
            .expect("seed official live config");

        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "model = \"gpt-5.4\"\n" }),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official)
            .expect("save official provider");

        let mut third_party = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "rightcode-key" },
                "config": r#"model_provider = "rightcode"
requires_openai_auth = true

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
requires_openai_auth = true
wire_api = "responses"
"#
            }),
            None,
        );
        third_party.category = Some("custom".to_string());
        db.save_provider("codex", &third_party)
            .expect("save third-party provider");
        db.set_current_provider("codex", "codex-official")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("codex-official"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable official takeover");

        let read_auth = || -> Value {
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth")
        };
        assert_eq!(read_auth(), oauth_auth);
        let official_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read official takeover config");
        assert!(crate::codex_config::codex_config_routes_official_to_proxy(
            &official_live,
            |_| true
        ));
        assert!(
            !official_live.contains("cc-switch-official"),
            "{official_live}"
        );
        assert!(!official_live.contains(PROXY_TOKEN_PLACEHOLDER));

        service
            .hot_switch_provider("codex", "rightcode")
            .await
            .expect("switch to third-party provider");
        assert_eq!(
            read_auth(),
            oauth_auth,
            "third-party route must preserve OAuth"
        );
        let third_party_live =
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read third-party takeover config");
        assert!(third_party_live.contains(PROXY_TOKEN_PLACEHOLDER));
        assert!(!crate::codex_config::codex_config_routes_official_to_proxy(
            &third_party_live,
            |_| true
        ));
        let third_party_doc: toml::Value =
            toml::from_str(&third_party_live).expect("parse third-party takeover config");
        assert!(third_party_doc.get("requires_openai_auth").is_none());
        assert!(third_party_doc["model_providers"]["rightcode"]
            .get("requires_openai_auth")
            .is_none());

        service
            .hot_switch_provider("codex", "codex-official")
            .await
            .expect("switch back to official provider");
        assert_eq!(
            read_auth(),
            oauth_auth,
            "official switch must reuse native OAuth"
        );
        let official_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored official takeover config");
        assert!(crate::codex_config::codex_config_routes_official_to_proxy(
            &official_live,
            |_| true
        ));
        assert!(
            !official_live.contains("cc-switch-official"),
            "{official_live}"
        );
        assert!(!official_live.contains(PROXY_TOKEN_PLACEHOLDER));

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable takeover");
        assert_eq!(read_auth(), oauth_auth);
    }

    #[tokio::test]
    #[serial]
    async fn recover_owned_live_restores_backup_when_all_live_files_are_missing() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let backup_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-from-only-backup"}
        });
        let backup_config = "model = \"gpt-5.4\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": backup_auth,
                "config": backup_config
            }))
            .expect("serialize backup"),
        )
        .await
        .expect("seed backup");

        let snapshot = LiveSnapshot::capture(&AppType::Codex)
            .expect("capture missing live files")
            .expect("Codex is supported");
        assert!(
            !snapshot.has_live_data(),
            "a supported-but-empty snapshot must not be mistaken for an existing Live config"
        );

        let restored = service
            .recover_owned_live_config_for_app(&AppType::Codex)
            .await
            .expect("recover from only backup");
        assert!(
            restored,
            "a backup is authoritative when Live is truly absent"
        );
        assert!(
            !crate::codex_config::get_codex_auth_path().exists(),
            "a takeover backup never carries or restores auth.json (MH-17)"
        );
        assert_eq!(
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read restored config"),
            backup_config
        );
        assert!(
            db.get_live_backup("codex")
                .await
                .expect("read backup after recovery")
                .is_none(),
            "backup may be deleted only after it has been restored successfully"
        );
    }

    #[tokio::test]
    #[serial]
    async fn recover_owned_live_preserves_fresh_oauth_when_only_orphan_backup_remains() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let stale_backup = json!({
            "auth": {"auth_mode": "chatgpt", "tokens": {"access_token": "old-token"}},
            "config": "model = \"gpt-old\"\n"
        });
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&stale_backup).expect("serialize stale backup"),
        )
        .await
        .expect("seed orphan backup");

        let fresh_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "fresh-oauth-token"}
        });
        let fresh_config = "model = \"gpt-5.4\"\n";
        crate::codex_config::write_codex_live_atomic(&fresh_auth, Some(fresh_config))
            .expect("write fresh OAuth Live");

        let restored = service
            .recover_owned_live_config_for_app(&AppType::Codex)
            .await
            .expect("safe startup recovery");
        assert!(!restored, "orphan backup must not authorize a restore");
        assert_eq!(
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read preserved auth"),
            fresh_auth
        );
        assert_eq!(
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read preserved config"),
            fresh_config
        );
        assert!(
            db.get_live_backup("codex")
                .await
                .expect("read backup")
                .is_none(),
            "orphan backup should be deleted after preserving Live"
        );
    }

    #[tokio::test]
    #[serial]
    async fn recover_owned_live_does_not_delete_user_reserved_route_or_other_proxy_port() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let backup = json!({"auth": {}, "config": "model = \"backup\"\n"});
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&backup).expect("serialize backup"),
        )
        .await
        .expect("seed orphan backup");

        let auth = json!({"OPENAI_API_KEY": "user-owned-key"});
        let user_route = r#"model_provider = "cc-switch-official"

[model_providers.cc-switch-official]
name = "User Local Gateway"
base_url = "http://127.0.0.1:15722/v1"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
"#;
        crate::codex_config::write_codex_live_atomic(&auth, Some(user_route))
            .expect("write user-owned route");

        let restored = service
            .recover_owned_live_config_for_app(&AppType::Codex)
            .await
            .expect("safe recovery");
        assert!(
            !restored,
            "reserved id and a local URL are not proof of ownership"
        );
        assert_eq!(
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read preserved user route"),
            user_route
        );
        assert_eq!(
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read preserved user auth"),
            auth
        );
    }

    #[test]
    fn local_proxy_url_rejects_unspecified_and_other_loopback_hosts() {
        assert!(ProxyService::is_local_proxy_url("http://127.0.0.1:15721"));
        assert!(ProxyService::is_local_proxy_url("http://[::1]:15721"));
        assert!(!ProxyService::is_local_proxy_url("http://127.0.0.10:15721"));
        assert!(!ProxyService::is_local_proxy_url("http://0.0.0.0:15721"));
        assert!(!ProxyService::is_local_proxy_url(
            "http://localhost.example:15721"
        ));
    }

    /// Regression: a failed/interrupted switch can leave Codex Live pointing
    /// at the local router even though proxy_config.enabled is already false.
    /// Disabling must reconcile the on-disk marker and backup instead of taking
    /// the old idempotent early return; otherwise native OAuth receives HTML
    /// from the stale route after switching back to the official provider.
    #[tokio::test]
    #[serial]
    async fn codex_disable_takeover_repairs_stale_live_when_db_is_already_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let official_config = "model = \"gpt-5.4\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": oauth_auth,
                "config": official_config
            }))
            .expect("serialize official backup"),
        )
        .await
        .expect("seed stale backup");

        let stale_proxy_config = crate::codex_config::apply_codex_official_proxy_route(
            official_config,
            "http://127.0.0.1:15721/v1",
            crate::settings::unify_codex_session_history(),
        )
        .expect("build stale proxy route");
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(&stale_proxy_config))
            .expect("seed stale proxy live config");

        let proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("read proxy config");
        assert!(!proxy_config.enabled, "test requires DB enabled=false");
        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "stale official localhost route must be detected"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("force-disable stale takeover");

        let restored_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored OAuth auth");
        assert_eq!(restored_auth, oauth_auth);
        let restored_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored official config");
        assert_eq!(restored_config, official_config);
        assert!(!restored_config.contains("127.0.0.1"));
        assert!(!restored_config.contains("cc-switch-official"));
        assert!(!restored_config.contains(PROXY_TOKEN_PLACEHOLDER));
        assert!(
            db.get_live_backup("codex")
                .await
                .expect("read backup after repair")
                .is_none(),
            "reconciled backup must be deleted"
        );
        assert!(
            !service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "restored official config must no longer look taken over"
        );
    }

    /// Round trip: sessions created while an older release's official
    /// takeover route was live are recorded under `cc-switch-official`;
    /// releasing that takeover restores config.toml byte-for-byte (custom keys
    /// included) and moves those sessions back to `openai` so they stay listed
    /// and resumable.
    #[tokio::test]
    #[serial]
    async fn codex_takeover_release_moves_official_proxy_sessions_back_to_openai() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "oauth"}});
        let official_config = "model = \"gpt-5.5\"\nsandbox_mode = \"workspace-write\"\n\n[profiles.work]\nmodel = \"gpt-5.5\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({"auth": oauth_auth, "config": official_config}))
                .expect("serialize backup"),
        )
        .await
        .expect("seed backup");
        let taken = format!(
            "model = \"gpt-5.5\"\nsandbox_mode = \"workspace-write\"\n{LEGACY_OFFICIAL_ROUTE_SUFFIX}\n[profiles.work]\nmodel = \"gpt-5.5\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n"
        );
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(&taken))
            .expect("write taken-over live");

        let session_dir = crate::codex_config::get_codex_config_dir().join("sessions/2026/10/15");
        std::fs::create_dir_all(&session_dir).expect("create session dir");
        let rollout = session_dir.join("rollout-proxy.jsonl");
        std::fs::write(
            &rollout,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"t1\",\"model_provider\":\"cc-switch-official\"}}\n",
        )
        .expect("write rollout");
        // Backdate past the active-session guard so the rewrite is not deferred.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&rollout)
            .expect("reopen rollout")
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
                ),
            )
            .expect("backdate rollout");

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("release takeover");

        assert_eq!(
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read restored config"),
            official_config
        );
        let text = std::fs::read_to_string(&rollout).expect("read rollout");
        assert!(
            text.contains("\"model_provider\":\"openai\""),
            "session must move back to the openai bucket: {text}"
        );
    }

    /// Exactly what releases before 2.8.6 wrote for the official takeover.
    const LEGACY_OFFICIAL_ROUTE_SUFFIX: &str = "model_provider = \"cc-switch-official\"\n\n[model_providers.cc-switch-official]\nname = \"OpenAI\"\nrequires_openai_auth = true\nsupports_websockets = false\nwire_api = \"responses\"\nbase_url = \"http://127.0.0.1:15721/v1\"\n";

    async fn seed_official_provider(db: &Arc<Database>) {
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "model = \"gpt-5.5\"\n" }),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official).expect("save official");
        db.set_current_provider("codex", "codex-official")
            .expect("set current");
        crate::settings::set_current_provider(&AppType::Codex, Some("codex-official"))
            .expect("set local current");
    }

    /// Upgrade case 1: the takeover was active under an older release, so live
    /// still carries `cc-switch-official`. Releasing it restores config.toml
    /// byte-for-byte (custom keys included) and drops the legacy id.
    #[tokio::test]
    #[serial]
    async fn codex_release_of_legacy_official_route_restores_the_original_bytes() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let auth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "oauth"}});
        let original = "model = \"gpt-5.5\"\nsandbox_mode = \"workspace-write\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({"auth": auth, "config": original})).unwrap(),
        )
        .await
        .expect("seed backup");
        let legacy_live = format!("model = \"gpt-5.5\"\nsandbox_mode = \"workspace-write\"\n{LEGACY_OFFICIAL_ROUTE_SUFFIX}\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n");
        crate::codex_config::write_codex_live_atomic(&auth, Some(&legacy_live))
            .expect("write legacy live");
        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "the legacy route must still be recognized as ours"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("release legacy takeover");

        let restored =
            std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
        assert_eq!(restored, original);
        assert!(!service.detect_takeover_in_live_config_for_app(&AppType::Codex));
    }

    /// Upgrade case 2: startup resumes the recorded takeover over a legacy
    /// live. The legacy route is never reused: it is restored from the backup
    /// and re-taken over in the current shape, and a later release still
    /// round-trips to the original bytes.
    #[tokio::test]
    #[serial]
    async fn codex_startup_retakeover_normalizes_a_legacy_official_route() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        seed_official_provider(&db).await;
        let auth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "oauth"}});
        let original = "model = \"gpt-5.5\"\napproval_policy = \"never\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({"auth": auth, "config": original})).unwrap(),
        )
        .await
        .expect("seed backup");
        crate::codex_config::write_codex_live_atomic(
            &auth,
            Some(&format!(
                "model = \"gpt-5.5\"\napproval_policy = \"never\"\n{LEGACY_OFFICIAL_ROUTE_SUFFIX}"
            )),
        )
        .expect("write legacy live");
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        for unified in [true, false] {
            let mut settings = crate::settings::get_settings();
            settings.unify_codex_session_history = unified;
            crate::settings::update_settings(settings).unwrap();

            service
                .set_takeover_for_app("codex", true)
                .await
                .expect("resume takeover");
            let live =
                std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
            assert!(!live.contains("cc-switch-official"), "{live}");
            assert!(
                crate::codex_config::codex_config_routes_official_to_proxy(&live, |_| true),
                "{live}"
            );
            assert!(live.contains("approval_policy = \"never\""), "{live}");
            assert_eq!(
                live.contains("model_provider = \"custom\""),
                unified,
                "bucket follows the direct form: {live}"
            );

            service
                .set_takeover_for_app("codex", false)
                .await
                .expect("release takeover");
            let restored =
                std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
            // The backup predates the takeover in both shapes; restore is exact.
            assert_eq!(restored, original);
            // Next round starts from a fresh legacy state with a backup again.
            db.save_live_backup(
                "codex",
                &serde_json::to_string(&json!({"auth": auth, "config": original})).unwrap(),
            )
            .await
            .unwrap();
            crate::codex_config::write_codex_live_atomic(
                &auth,
                Some(&format!("model = \"gpt-5.5\"\napproval_policy = \"never\"\n{LEGACY_OFFICIAL_ROUTE_SUFFIX}")),
            )
            .unwrap();
            let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
            config.enabled = true;
            db.update_proxy_config_for_app(config).await.unwrap();
        }
    }

    /// The current official route on a config full of user keys: the
    /// takeover keeps the session bucket of the direct form (`openai`, or the
    /// unified `custom` mirror) and the user's keys, never writes the legacy
    /// id, and the release restores config.toml byte-for-byte.
    #[tokio::test]
    #[serial]
    async fn codex_official_takeover_round_trips_custom_config_bytes() {
        use crate::codex_config::{codex_official_proxy_route, CodexOfficialProxyRoute};
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        seed_official_provider(&db).await;
        let auth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "oauth"}});
        let original = "# my notes\nmodel = \"gpt-5.5\"\napproval_policy = \"on-request\"\n\n[profiles.work]\nmodel = \"gpt-5.5\"\n\n[model_providers.mine]\nname = \"Mine\"\nbase_url = \"https://mine.example/v1\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n";
        let read_live =
            || std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();

        for unified in [false, true] {
            let mut settings = crate::settings::get_settings();
            settings.unify_codex_session_history = unified;
            crate::settings::update_settings(settings).unwrap();
            crate::codex_config::write_codex_live_atomic(&auth, Some(original))
                .expect("write direct live");

            service
                .set_takeover_for_app("codex", true)
                .await
                .expect("take over");
            let live = read_live();
            let route = codex_official_proxy_route(&live, |_| true);
            if unified {
                assert_eq!(
                    route,
                    Some(CodexOfficialProxyRoute::UnifiedMirror),
                    "{live}"
                );
            } else {
                assert!(
                    matches!(route, Some(CodexOfficialProxyRoute::OpenaiBaseUrl(_))),
                    "{live}"
                );
            }
            assert!(!live.contains("cc-switch-official"), "{live}");
            for kept in [
                "approval_policy = \"on-request\"",
                "[profiles.work]",
                "[model_providers.mine]",
                "[mcp_servers.docs]",
            ] {
                assert!(live.contains(kept), "{kept}: {live}");
            }
            assert!(service.detect_takeover_in_live_config_for_app(&AppType::Codex));

            service
                .set_takeover_for_app("codex", false)
                .await
                .expect("release takeover");
            assert_eq!(read_live(), original, "unified={unified}");
            assert!(!service.detect_takeover_in_live_config_for_app(&AppType::Codex));
        }
    }

    /// A user's own gateway on `openai_base_url` (another local port) is not
    /// our takeover: the bare reroute must match the configured listen port.
    #[tokio::test]
    #[serial]
    async fn codex_bare_openai_base_url_on_another_port_is_not_owned() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let auth = json!({"auth_mode": "chatgpt"});
        for (config, owned) in [
            ("openai_base_url = \"http://127.0.0.1:10531/v1\"\n", false),
            ("openai_base_url = \"http://127.0.0.1:15721/v1\"\n", true),
        ] {
            crate::codex_config::write_codex_live_atomic(&auth, Some(config)).unwrap();
            assert_eq!(
                service.detect_takeover_in_live_config_for_app(&AppType::Codex),
                owned,
                "{config}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn codex_disable_takeover_preserves_oauth_refreshed_during_owned_route() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let old_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-before-takeover"}
        });
        let fresh_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-refreshed-during-takeover"}
        });
        let direct_config = "model = \"gpt-5.4\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": old_auth,
                "config": direct_config
            }))
            .expect("serialize original backup"),
        )
        .await
        .expect("seed original backup");

        let owned_route = crate::codex_config::apply_codex_official_proxy_route(
            direct_config,
            "http://127.0.0.1:15721/v1",
            crate::settings::unify_codex_session_history(),
        )
        .expect("build owned route");
        crate::codex_config::write_codex_live_atomic(&fresh_auth, Some(&owned_route))
            .expect("seed refreshed OAuth on owned route");

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable takeover");

        assert_eq!(
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth"),
            fresh_auth,
            "restoring config.toml must not roll refreshed OAuth back to the older backup"
        );
        assert_eq!(
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read restored config"),
            direct_config
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_disable_takeover_restores_owned_route_from_previous_proxy_port() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let mut global = db
            .get_global_proxy_config()
            .await
            .expect("read global proxy config");
        global.listen_port = 15722;
        db.update_global_proxy_config(global)
            .await
            .expect("move configured proxy port");

        let auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-current"}
        });
        let direct_config = "model = \"gpt-5.4\"\n";
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": auth,
                "config": direct_config
            }))
            .expect("serialize backup"),
        )
        .await
        .expect("seed backup");
        let old_port_route = crate::codex_config::apply_codex_official_proxy_route(
            direct_config,
            "http://127.0.0.1:15721/v1",
            true,
        )
        .expect("build previous-port route");
        crate::codex_config::write_codex_live_atomic(&auth, Some(&old_port_route))
            .expect("seed previous-port route");

        assert!(
            !service
                .live_takeover_matches_current_proxy(&AppType::Codex)
                .await
                .expect("compare current proxy URL"),
            "the regression requires Live to point at the previous port"
        );
        assert!(
            service
                .live_takeover_owned_by_chimera(&AppType::Codex)
                .expect("verify product ownership"),
            "the complete generated route must remain recoverable across port changes"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable stale previous-port takeover");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config");
        assert_eq!(restored, direct_config);
        assert!(!restored.contains("15721"));
        assert!(
            db.get_live_backup("codex")
                .await
                .expect("read backup")
                .is_none(),
            "backup is deleted only after the previous-port route is restored"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_backup_rebuilt_from_a_third_party_line_keeps_its_key_in_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let provider = Provider::with_id(
            "relay".to_string(),
            "Relay".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "sk-relay-line" },
                "config": "model_provider = \"relay\"\nmodel = \"gpt-5.4\"\n\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\n"
            }),
            None,
        );

        service
            .update_live_backup_from_provider_inner("codex", &provider)
            .await
            .expect("rebuild backup");
        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .expect("backup exists");
        let value: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(value.get("auth").is_none(), "backup must not store auth");
        assert!(value["config"]
            .as_str()
            .is_some_and(|config| config.contains("sk-relay-line")));
    }

    #[tokio::test]
    #[serial]
    async fn codex_backup_rebuild_never_stores_live_auth_when_backup_is_missing() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "sk-real" }),
            Some("model = \"gpt-5.4\"\n"),
        )
        .expect("seed live auth");
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());

        service
            .update_live_backup_from_provider_inner("codex", &official)
            .await
            .expect("rebuild backup");
        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .expect("backup exists");
        assert!(
            !backup.original_config.contains("sk-real"),
            "the proxy_live_backup table never holds auth.json material (MH-17)"
        );
        let value: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(value.get("auth").is_none());
    }

    #[test]
    #[serial]
    fn codex_empty_restore_snapshot_does_not_delete_existing_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let auth = json!({ "OPENAI_API_KEY": "sk-real" });
        crate::codex_config::write_codex_live_atomic(&auth, Some("model = \"gpt-5.4\"\n"))
            .expect("seed auth");

        service
            .write_codex_live_verbatim(&json!({
                "auth": {},
                "config": "model = \"gpt-5.4-mini\"\n"
            }))
            .expect("restore empty snapshot");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read auth");
        assert_eq!(live_auth, auth);
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_live_does_not_store_credentials_in_builtin_official_row() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official).expect("save official");
        db.set_current_provider("codex", crate::database::CODEX_OFFICIAL_PROVIDER_ID)
            .expect("set current");
        crate::settings::set_current_provider(
            &AppType::Codex,
            Some(crate::database::CODEX_OFFICIAL_PROVIDER_ID),
        )
        .expect("set local current");
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "sk-real" }),
            Some("model = \"gpt-5.4\"\n"),
        )
        .expect("seed live auth");

        service
            .sync_live_to_provider(&AppType::Codex)
            .await
            .expect("sync live");

        let stored = db
            .get_provider_by_id(crate::database::CODEX_OFFICIAL_PROVIDER_ID, "codex")
            .expect("read official")
            .expect("official exists");
        assert_eq!(stored.settings_config["auth"], json!({}));
    }

    #[tokio::test]
    #[serial]
    async fn codex_set_takeover_for_app_preserves_oauth_auth_json_when_preserve_enabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "the public takeover command path must not rewrite auth.json when preservation is enabled"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_current_to_live_during_takeover_preserves_oauth_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let state = crate::store::AppState::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        state
            .proxy_service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");

        crate::services::provider::ProviderService::sync_current_to_live(&state)
            .expect("sync current providers while Codex is taken over");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "post-change provider sync must not rewrite Codex auth.json during takeover"
        );

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(
            backup_value.get("auth").is_none(),
            "a provider-derived takeover backup stores config.toml only (MH-17)"
        );
        assert!(
            backup_value
                .get("config")
                .and_then(|value| value.as_str())
                .is_some_and(|config| config.contains("deepseek-key")),
            "provider token should be carried by config.toml in the restore backup"
        );

        state
            .proxy_service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        let restored_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth");
        assert_eq!(
            restored_auth, oauth_auth,
            "turning takeover off must leave the official OAuth auth.json untouched"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_current_to_live_during_takeover_activation_keeps_proxy_live_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        state
            .proxy_service
            .backup_live_config_strict(&AppType::Codex)
            .await
            .expect("backup Codex live config");
        state
            .proxy_service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");
        assert!(
            !db.get_proxy_config_for_app("codex")
                .await
                .expect("get Codex proxy config")
                .enabled,
            "this reproduces the activation window before set_takeover_for_app marks enabled=true"
        );

        crate::services::provider::ProviderService::sync_current_to_live(&state)
            .expect("sync current providers during takeover activation");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "activation-time provider sync must not rewrite Codex OAuth auth.json"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "activation-time provider sync must keep the proxy bearer placeholder"
        );
        assert!(
            live_config.contains("http://127.0.0.1"),
            "activation-time provider sync must keep the local proxy base_url"
        );
        assert!(
            state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "Codex live config should still be detected as taken over"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_set_takeover_rebuilds_stale_enabled_state_without_overwriting_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let original_deepseek_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        let stale_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(stale_live_config))
            .expect("seed stale Codex live config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": oauth_auth,
                "config": original_deepseek_config
            }))
            .expect("serialize original backup"),
        )
        .await
        .expect("seed original live backup");
        let mut proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("get Codex proxy config");
        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config)
            .await
            .expect("mark Codex takeover enabled");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("rebuild Codex takeover");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "repairing stale takeover must leave the OAuth auth.json untouched"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        let expected_base_url = running_codex_base_url(&service).await;
        assert!(
            live_config.contains(&expected_base_url),
            "stale enabled takeover must be rebuilt to the current proxy base_url"
        );
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "rebuilt takeover should keep the proxy bearer placeholder"
        );
        assert!(
            service
                .live_takeover_matches_current_proxy(&AppType::Codex)
                .await
                .expect("detect rebuilt Codex takeover"),
            "rebuilt Codex live config should match the active proxy address"
        );

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get Codex live backup")
            .expect("backup exists");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(
            backup_value.get("auth").is_none(),
            "the seeded backup's auth was dropped when it was stored (MH-17)"
        );
        assert!(
            backup_value
                .get("config")
                .and_then(|value| value.as_str())
                .is_some_and(|config| config.contains("deepseek-key")
                    && !config.contains("http://127.0.0.1")),
            "backup should remain the restorable DeepSeek config, not the proxy config"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_native_auth_even_when_legacy_toggle_is_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: false,
            ..Default::default()
        })
        .expect("disable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());
        db.save_provider("codex", &provider)
            .expect("save DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "takeover must preserve native OAuth independently of the legacy toggle"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "third-party takeover should carry its local placeholder in config.toml"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[test]
    #[serial]
    fn codex_takeover_cleanup_removes_config_placeholder_without_touching_oauth_auth() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"
"#,
            ),
        )
        .expect("seed taken-over Codex live config");

        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "config.toml placeholder should be detected before cleanup"
        );

        service
            .cleanup_codex_takeover_placeholders_in_live()
            .expect("cleanup Codex takeover placeholders");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "cleanup should preserve ChatGPT OAuth auth"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            !live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "cleanup should remove config.toml proxy bearer placeholder"
        );
        assert!(
            !live_config.contains("http://127.0.0.1:15721"),
            "cleanup should remove local proxy base_url"
        );
    }

    #[test]
    #[serial]
    fn codex_custom_provider_live_write_can_overwrite_auth_when_preserve_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: false,
            ..Default::default()
        })
        .expect("disable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5-codex"
"#,
            ),
        )
        .expect("seed live OAuth auth");

        let mut provider = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        let takeover_auth = json!({
            "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
        });
        let takeover_settings = json!({
            "auth": takeover_auth,
            "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#
        });

        service
            .write_codex_live_for_provider(&takeover_settings, Some(&provider))
            .expect("write provider-driven Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth,
            json!({
                "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
            }),
            "disabled preservation should let third-party switches overwrite auth.json"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            !live_config.contains("experimental_bearer_token"),
            "provider token should stay in auth.json when preservation is disabled"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[test]
    fn update_toml_base_url_updates_active_model_provider_base_url() {
        let input = r#"
model_provider = "any"
model = "gpt-5.1-codex"
disable_response_storage = true

[model_providers.any]
name = "any"
base_url = "https://anyrouter.top/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let new_url = "http://127.0.0.1:5000/v1";
        let output = crate::codex_config::update_codex_toml_field(input, "base_url", new_url)
            .expect("update base_url");

        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str())
            .expect("model_providers.any.base_url should exist");

        assert_eq!(base_url, new_url);
        assert!(
            parsed.get("base_url").is_none(),
            "should not write top-level base_url"
        );

        let wire_api = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("wire_api"))
            .and_then(|v| v.as_str())
            .expect("model_providers.any.wire_api should exist");
        assert_eq!(wire_api, "responses");
    }

    #[test]
    fn apply_codex_proxy_toml_config_forces_local_responses_wire_api() {
        let input = r#"
model_provider = "chat_only"
model = "gpt-5.1-codex"

[model_providers.chat_only]
name = "Chat Only"
base_url = "https://chat-only.example/v1"
wire_api = "chat"
"#;

        let proxy_url = "http://127.0.0.1:5000/v1";
        let output =
            ProxyService::apply_codex_proxy_toml_config_for_provider(input, proxy_url, None)
                .expect("apply proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        let provider = parsed
            .get("model_providers")
            .and_then(|v| v.get("chat_only"))
            .expect("model_providers.chat_only should exist");

        assert_eq!(
            provider.get("base_url").and_then(|v| v.as_str()),
            Some(proxy_url)
        );
        assert_eq!(
            provider.get("wire_api").and_then(|v| v.as_str()),
            Some("responses")
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_routes_builtin_official_with_native_auth() {
        let mut provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        let proxy_url = "http://127.0.0.1:5000/v1";

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "experimental_bearer_token = \"PROXY_MANAGED\"\n",
            proxy_url,
            Some(&provider),
        )
        .expect("apply official proxy config");
        let parsed: toml::Value = toml::from_str(&output).expect("valid official route");

        // The route keeps the direct bucket, whichever way the unified-history
        // setting (global, shared with other tests) currently points: the
        // built-in `openai` rerouted, or the unified `custom` mirror.
        use crate::codex_config::{codex_official_proxy_route, CodexOfficialProxyRoute};
        match codex_official_proxy_route(&output, |url| url == proxy_url) {
            Some(CodexOfficialProxyRoute::OpenaiBaseUrl(url)) => {
                assert_eq!(url, proxy_url);
                assert!(parsed.get("model_provider").is_none(), "{output}");
            }
            Some(CodexOfficialProxyRoute::UnifiedMirror) => {
                let route = &parsed["model_providers"]["custom"];
                assert_eq!(route["base_url"].as_str(), Some(proxy_url));
                assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
            }
            other => panic!("unexpected official proxy route {other:?}: {output}"),
        }
        assert!(
            !output.contains(crate::codex_config::CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID),
            "{output}"
        );
        assert!(parsed.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn apply_codex_proxy_toml_config_fails_closed_for_invalid_official_config() {
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());

        let result = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "model_providers = 3\n",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        );
        assert!(result.is_err());
    }

    // MH-21 regression: right after switching away from official, live
    // config.toml has no `model_provider` (prepare_codex_official_live_config_baseline
    // strips it) — Codex then treats the built-in `openai` provider as
    // active, which carries `requires_openai_auth`. Establishing a
    // third-party takeover route from that state must never leave the
    // proxy's own loopback address sitting on `openai_base_url`: that would
    // have Codex send its official ChatGPT/API-key bearer to our proxy
    // tagged as if it were the official request, defeating the third-party
    // provider's own credentials entirely.
    #[test]
    fn apply_codex_proxy_toml_config_never_attaches_third_party_route_to_builtin_openai() {
        for input in ["", "sandbox_mode = \"workspace-write\"\n"] {
            let proxy_url = "http://127.0.0.1:61111/v1";
            let output =
                ProxyService::apply_codex_proxy_toml_config_for_provider(input, proxy_url, None)
                    .expect("apply proxy config from an official-baseline config");
            let parsed: toml::Value =
                toml::from_str(&output).expect("updated config should be valid TOML");

            assert!(
                parsed.get("openai_base_url").is_none(),
                "input {input:?}: proxy_url must not land on openai_base_url"
            );
            assert_ne!(
                parsed.get("model_provider").and_then(|v| v.as_str()),
                Some("openai"),
                "input {input:?}: must not leave the built-in openai provider active"
            );
            let provider_id = parsed
                .get("model_provider")
                .and_then(|v| v.as_str())
                .expect("a non-reserved model_provider must be set");
            let route = parsed
                .get("model_providers")
                .and_then(|v| v.get(provider_id))
                .unwrap_or_else(|| panic!("[model_providers.{provider_id}] must exist"));
            assert_eq!(
                route.get("base_url").and_then(|v| v.as_str()),
                Some(proxy_url)
            );
        }
    }

    #[test]
    fn apply_codex_proxy_toml_config_repoints_stale_openai_model_provider() {
        // A config that explicitly names the reserved `openai` id (not just
        // an absent key) must be repointed the same way.
        let input = "model_provider = \"openai\"\nopenai_base_url = \"https://stale.example/v1\"\n";
        let proxy_url = "http://127.0.0.1:61112/v1";
        let output =
            ProxyService::apply_codex_proxy_toml_config_for_provider(input, proxy_url, None)
                .expect("apply proxy config over a stale explicit openai model_provider");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert!(parsed.get("openai_base_url").is_none());
        assert_ne!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some("openai")
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_keeps_upstream_model_for_chat_provider() {
        let input = r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "config": input
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        let proxy_url = "http://127.0.0.1:5000/v1";
        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            proxy_url,
            Some(&provider),
        )
        .expect("apply chat proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("deepseek"))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some(proxy_url)
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_preserves_model_for_responses_provider() {
        let input = r#"
model_provider = "responses"
model = "upstream-responses-model"

[model_providers.responses]
name = "Responses"
base_url = "https://responses.example/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "responses".to_string(),
            "Responses".to_string(),
            json!({
                "config": input
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("apply responses proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("upstream-responses-model")
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_restores_upstream_model_for_responses_provider() {
        let input = r#"
model_provider = "responses"
model = "gpt-5.4"

[model_providers.responses]
name = "Responses"
base_url = "http://127.0.0.1:5000/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "responses".to_string(),
            "Responses".to_string(),
            json!({
                "config": r#"model_provider = "responses"
model = "upstream-responses-model"

[model_providers.responses]
name = "Responses"
base_url = "https://responses.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("restore responses model");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("upstream-responses-model")
        );
    }

    #[test]
    fn update_toml_base_url_falls_back_to_top_level_base_url() {
        let input = r#"
model = "gpt-5.1-codex"
"#;

        let new_url = "http://127.0.0.1:5000/v1";
        let output = crate::codex_config::update_codex_toml_field(input, "base_url", new_url)
            .expect("update top-level base_url");

        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        let base_url = parsed
            .get("openai_base_url")
            .and_then(|v| v.as_str())
            .expect("base_url should exist");

        assert_eq!(base_url, new_url);
    }

    #[tokio::test]
    #[serial]
    async fn live_sync_preserves_credentials_when_current_row_does_not_own_live() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        for app in [
            AppType::Claude,
            AppType::Codex,
            AppType::Gemini,
            AppType::GrokBuild,
        ] {
            let settings = |url: &str, key: &str| match app {
                AppType::Claude => {
                    json!({"env": {"ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": key}})
                }
                AppType::Codex => {
                    json!({"auth": {"OPENAI_API_KEY": key}, "config": format!("model_provider = \"custom\"\n[model_providers.custom]\nname = \"Custom\"\nbase_url = {url:?}\n")})
                }
                AppType::Gemini => {
                    json!({"env": {"GOOGLE_GEMINI_BASE_URL": url, "GEMINI_API_KEY": key}})
                }
                AppType::GrokBuild => {
                    json!({"config": format!("[models]\ndefault = \"custom\"\n[model.custom]\nmodel = \"test-model\"\nname = \"Custom\"\nbase_url = {url:?}\napi_key = {key:?}\napi_backend = \"openai\"\ncontext_window = 128000\n")})
                }
                _ => unreachable!(),
            };
            let original = settings("https://selected.invalid/v1", "selected-key");
            let provider =
                Provider::with_id("selected".into(), "Selected".into(), original.clone(), None);
            db.save_provider(app.as_str(), &provider)
                .expect("save provider");
            db.set_current_provider(app.as_str(), "selected")
                .expect("set current");
            crate::settings::set_current_provider(&app, Some("selected")).expect("local current");
            assert!(
                ProxyService::live_credentials_match_provider(&app, &provider, &original),
                "matching credentials for {}",
                app.as_str()
            );
            for (url, key) in [
                ("https://other.invalid/v1", "foreign-key"),
                ("https://selected.invalid/v1", "foreign-key"),
                ("https://other.invalid/v1", "selected-key"),
                ("https://selected.invalid/v1", ""),
                ("https://selected.invalid/v1", PROXY_TOKEN_PLACEHOLDER),
            ] {
                let live = settings(url, key);
                assert!(!ProxyService::live_credentials_match_provider(
                    &app, &provider, &live
                ));
                service
                    .sync_live_config_to_provider(&app, &live)
                    .await
                    .expect("skip unowned credentials");
                let stored = db
                    .get_provider_by_id("selected", app.as_str())
                    .expect("read provider")
                    .expect("exists");
                assert_eq!(
                    stored.settings_config,
                    original,
                    "must preserve {} credentials",
                    app.as_str()
                );
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn sync_claude_token_does_not_add_anthropic_api_key() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                    "ANTHROPIC_AUTH_TOKEN": "fresh"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        let live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                "ANTHROPIC_AUTH_TOKEN": "fresh"
            }
        });

        service
            .sync_live_config_to_provider(&AppType::Claude, &live_config)
            .await
            .expect("sync");

        let updated = db
            .get_provider_by_id("p1", "claude")
            .expect("get provider")
            .expect("provider exists");
        let env = updated
            .settings_config
            .get("env")
            .and_then(|v| v.as_object())
            .expect("env object");

        assert_eq!(
            env.get("ANTHROPIC_AUTH_TOKEN").and_then(|v| v.as_str()),
            Some("fresh")
        );
        assert!(
            !env.contains_key("ANTHROPIC_API_KEY"),
            "should not add ANTHROPIC_API_KEY when absent"
        );
    }

    #[tokio::test]
    #[serial]
    async fn sync_claude_token_respects_existing_api_key_field() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                    "ANTHROPIC_API_KEY": "fresh"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        let live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                "ANTHROPIC_AUTH_TOKEN": "fresh"
            }
        });

        service
            .sync_live_config_to_provider(&AppType::Claude, &live_config)
            .await
            .expect("sync");

        let updated = db
            .get_provider_by_id("p1", "claude")
            .expect("get provider")
            .expect("provider exists");
        let env = updated
            .settings_config
            .get("env")
            .and_then(|v| v.as_object())
            .expect("env object");

        assert_eq!(
            env.get("ANTHROPIC_API_KEY").and_then(|v| v.as_str()),
            Some("fresh")
        );
        assert!(
            !env.contains_key("ANTHROPIC_AUTH_TOKEN"),
            "should not add ANTHROPIC_AUTH_TOKEN when absent"
        );
    }

    #[tokio::test]
    #[serial]
    async fn switch_proxy_target_updates_live_backup_when_taken_over() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "a-key"
                }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "b-key"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");

        // 模拟"已接管"状态：存在 Live 备份（内容不重要，会被热切换更新）
        db.save_live_backup("claude", "{\"env\":{}}")
            .await
            .expect("seed live backup");

        service
            .switch_proxy_target("claude", "b")
            .await
            .expect("switch proxy target");

        // 断言：本地 settings 的 current provider 已同步
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("b")
        );

        // 断言：Live 备份已更新为目标供应商配置（用于 stop_with_restore 恢复）
        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_provider_updates_claude_live_while_preserving_takeover_fields() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "a-key",
                    "ANTHROPIC_BASE_URL": "https://api.a.example",
                    "ANTHROPIC_MODEL": "claude-old"
                },
                "permissions": { "allow": ["Bash"] }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "b-key",
                    "ANTHROPIC_BASE_URL": "https://api.b.example",
                    "ANTHROPIC_MODEL": "claude-new",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "deepseek-v4-flash",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "DeepSeek V4 Flash",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "deepseek-v4-pro[1M]",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "DeepSeek V4 Pro",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "deepseek-v4-ultra [1m]",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "deepseek-v4-pro[1M]"
                },
                "permissions": { "allow": ["Read"] }
            }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "claude",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                    "ANTHROPIC_API_KEY": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_MODEL": "stale-model",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
                },
                "permissions": { "allow": ["Bash"] }
            }))
            .expect("seed taken-over live file");

        service
            .hot_switch_provider("claude", "b")
            .await
            .expect("hot switch provider");

        let live = service.read_claude_live().expect("read live config");
        assert_eq!(
            live.get("permissions"),
            provider_b.settings_config.get("permissions"),
            "provider-derived live settings should be refreshed"
        );
        assert_eq!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_API_KEY"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER),
            "takeover token placeholder should be preserved"
        );
        assert_eq!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721"),
            "takeover proxy URL should remain active"
        );
        assert!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_MODEL"))
                .is_none(),
            "fallback model override should be removed in takeover mode"
        );
        let live_env = live
            .get("env")
            .and_then(|env| env.as_object())
            .expect("live env");
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-haiku-4-5"),
            "takeover mode should expose a stable Haiku role model"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("DeepSeek V4 Flash"),
            "model menu should show the current provider Haiku display name"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-sonnet-4-6[1M]"),
            "Sonnet role should carry the local 1M declaration for Claude Code"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("DeepSeek V4 Pro"),
            "stale model display names should be replaced during hot switch"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-opus-4-8[1M]"),
            "Opus role should preserve the current provider 1M capability marker"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("deepseek-v4-ultra"),
            "implicit display names should strip the local 1M marker"
        );
        assert_eq!(
            live_env
                .get("CLAUDE_CODE_SUBAGENT_MODEL")
                .and_then(|v| v.as_str()),
            Some("deepseek-v4-pro[1M]"),
            "subagent model should follow the target provider during hot switch"
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_provider_serializes_same_app_switches() {
        use tokio::time::{sleep, Duration};

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "a-key" } }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "b-key" } }),
            None,
        );
        let provider_c = Provider::with_id(
            "c".to_string(),
            "C".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "c-key" } }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.save_provider("claude", &provider_c)
            .expect("save provider c");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup("claude", "{\"env\":{}}")
            .await
            .expect("seed live backup");

        let guard = service.lock_switch_for_test("claude").await;
        let service_for_b = service.clone();
        let service_for_c = service.clone();

        let switch_b = tokio::spawn(async move {
            service_for_b
                .hot_switch_provider("claude", "b")
                .await
                .expect("switch to b")
        });
        sleep(Duration::from_millis(20)).await;
        let switch_c = tokio::spawn(async move {
            service_for_c
                .hot_switch_provider("claude", "c")
                .await
                .expect("switch to c")
        });

        sleep(Duration::from_millis(20)).await;
        drop(guard);

        let outcome_b = switch_b.await.expect("join switch b");
        let outcome_c = switch_c.await.expect("join switch c");
        assert!(outcome_b.logical_target_changed);
        assert!(outcome_c.logical_target_changed);

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::Claude)
                .expect("effective current"),
            Some("c".to_string())
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("c")
        );
        assert_eq!(
            db.get_current_provider("claude").expect("db current"),
            Some("c".to_string())
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_c.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn restore_waits_for_hot_switch_and_restores_latest_backup() {
        use tokio::time::{sleep, Duration};

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "a-key" } }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "b-key" } }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "claude",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_claude_live(&json!({ "env": { "ANTHROPIC_API_KEY": "stale" } }))
            .expect("seed live file");

        let guard = service.lock_switch_for_test("claude").await;
        let service_for_switch = service.clone();
        let service_for_restore = service.clone();

        let switch_to_b = tokio::spawn(async move {
            service_for_switch
                .hot_switch_provider("claude", "b")
                .await
                .expect("switch to b")
        });
        sleep(Duration::from_millis(20)).await;
        let restore = tokio::spawn(async move {
            service_for_restore
                .restore_live_config_for_app_with_fallback(&AppType::Claude)
                .await
                .expect("restore claude live")
        });

        sleep(Duration::from_millis(20)).await;
        drop(guard);

        let outcome = switch_to_b.await.expect("join switch");
        restore.await.expect("join restore");
        assert!(outcome.logical_target_changed);

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::Claude)
                .expect("effective current"),
            Some("b".to_string())
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
        assert_eq!(
            service.read_claude_live().expect("read live"),
            provider_b.settings_config
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_applies_claude_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        db.set_config_snippet(
            "claude",
            Some(
                serde_json::json!({
                    "includeCoAuthoredBy": false
                })
                .to_string(),
            ),
        )
        .expect("set common config snippet");

        let service = ProxyService::new(db.clone());

        let mut provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "token",
                    "ANTHROPIC_BASE_URL": "https://claude.example"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        service
            .update_live_backup_from_provider("claude", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");

        assert_eq!(
            stored.get("includeCoAuthoredBy").and_then(|v| v.as_bool()),
            Some(false),
            "common config should be applied into Claude restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_applies_codex_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        db.set_config_snippet("codex", Some("web_search = \"enabled\"\n".to_string()))
            .expect("set common config snippet");

        let service = ProxyService::new(db.clone());

        let mut provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "token"
                },
                "config": r#"model_provider = "any"
model = "gpt-5"

[model_providers.any]
base_url = "https://codex.example/v1"
"#
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");

        assert!(
            config.contains("web_search = \"enabled\""),
            "common config should be applied into Codex restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_preserves_codex_mcp_servers() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": {
                    "OPENAI_API_KEY": "old-token"
                },
                "config": r#"model_provider = "any"
model = "gpt-4"

[model_providers.any]
base_url = "https://old.example/v1"

[mcp_servers.echo]
command = "npx"
args = ["echo-server"]
"#
            }))
            .expect("serialize seed backup"),
        )
        .await
        .expect("seed live backup");

        let provider = Provider::with_id(
            "p2".to_string(),
            "P2".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "new-token"
                },
                "config": r#"model_provider = "any"
model = "gpt-5"

[model_providers.any]
base_url = "https://new.example/v1"
"#
            }),
            None,
        );

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");

        assert!(
            config.contains("[mcp_servers.echo]"),
            "existing Codex MCP section should survive proxy hot-switch backup update"
        );
        assert!(
            config.contains("https://new.example/v1"),
            "provider-specific base_url should still update to the new provider"
        );
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_codex_provider_preserves_provider_model_provider_in_backup_and_restore() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5.4"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "AiHubMix".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "aihubmix-key"
                },
                "config": r#"model_provider = "aihubmix"
model = "gpt-5.4"

[model_providers.aihubmix]
name = "AiHubMix"
base_url = "https://aihubmix.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_codex_live(&json!({
                "auth": {
                    "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5.4"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }))
            .expect("seed taken-over Codex live config");

        service
            .hot_switch_provider("codex", "b")
            .await
            .expect("hot switch Codex provider");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let backup_config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("backup config string");
        let parsed_backup: toml::Value =
            toml::from_str(backup_config).expect("parse backup config");
        assert_eq!(
            parsed_backup.get("model_provider").and_then(|v| v.as_str()),
            Some("aihubmix"),
            "provider-derived restore backup should preserve the provider's model_provider"
        );
        let backup_model_providers = parsed_backup
            .get("model_providers")
            .and_then(|v| v.as_table())
            .expect("backup model_providers");
        assert!(backup_model_providers.get("custom").is_none());
        assert_eq!(
            backup_model_providers
                .get("aihubmix")
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("https://aihubmix.example/v1"),
            "provider id should point at the hot-switched provider endpoint"
        );

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");
        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some("aihubmix"),
            "hot-switched Codex live config should expose the selected provider"
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get("aihubmix"))
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str()),
            Some("AiHubMix"),
            "Codex app provider label should follow the selected provider"
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get("aihubmix"))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1"),
            "taken-over live config should stay pointed at the local proxy"
        );

        service
            .restore_live_config_for_app_with_fallback(&AppType::Codex)
            .await
            .expect("restore Codex live config");

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");
        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some("aihubmix"),
            "restored Codex live config should preserve the provider's model_provider"
        );
        assert_eq!(
            crate::codex_config::extract_codex_experimental_bearer_token(live_config).as_deref(),
            Some("aihubmix-key"),
            "the restored config.toml carries the hot-switched line's key"
        );
        assert_eq!(
            live.get("auth")
                .and_then(|auth| auth.get("OPENAI_API_KEY"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER),
            "restoring a takeover backup never rewrites auth.json (MH-17)"
        );
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_codex_chat_provider_updates_live_provider_display() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "Responses".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "responses-key"
                },
                "config": r#"model_provider = "stable"
model = "responses-model"

[model_providers.stable]
name = "Stable"
base_url = "https://responses.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        let mut provider_b = Provider::with_id(
            "b".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        provider_b.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_codex_live(&json!({
                "auth": {
                    "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                },
                "config": r#"model_provider = "stable"
model = "responses-model"

[model_providers.stable]
name = "Stable"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }))
            .expect("seed taken-over Codex live config");

        service
            .hot_switch_provider("codex", "b")
            .await
            .expect("hot switch Codex provider");

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");

        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some("deepseek")
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get("deepseek"))
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str()),
            Some("DeepSeek")
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get("deepseek"))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1")
        );
        assert_eq!(
            parsed_live.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            live.get("auth")
                .and_then(|auth| auth.get("OPENAI_API_KEY"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_never_takes_codex_mcp_entries_from_the_line() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": {
                    "OPENAI_API_KEY": "old-token"
                },
                "config": r#"[mcp_servers.shared]
command = "old-command"

[mcp_servers.legacy]
command = "legacy-command"
"#
            }))
            .expect("serialize seed backup"),
        )
        .await
        .expect("seed live backup");

        let provider = Provider::with_id(
            "p2".to_string(),
            "P2".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "new-token"
                },
                "config": r#"[mcp_servers.shared]
command = "new-command"

[mcp_servers.latest]
command = "latest-command"
"#
            }),
            None,
        );

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");
        let parsed: toml::Value = toml::from_str(config).expect("parse merged codex config");

        // L3 key ownership ③/④: `[mcp_servers]` belongs to live (the DB
        // projection ledger re-projects its own entries); a line never
        // carries MCP servers into live or its restore backup.
        let mcp_servers = parsed
            .get("mcp_servers")
            .expect("mcp_servers should be present");
        assert_eq!(
            mcp_servers
                .get("shared")
                .and_then(|v| v.get("command"))
                .and_then(|v| v.as_str()),
            Some("old-command"),
            "the backup's own entry is kept, not the line's"
        );
        assert_eq!(
            mcp_servers
                .get("legacy")
                .and_then(|v| v.get("command"))
                .and_then(|v| v.as_str()),
            Some("legacy-command"),
            "backup-only MCP entries should still be preserved"
        );
        assert!(
            mcp_servers.get("latest").is_none(),
            "a line's MCP entry must not reach the restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn provider_switch_with_restored_codex_backup_refreshes_catalog_and_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());

        // A common config never provides execution keys such as
        // `[mcp_servers]` (plan §2 key-ownership table ⑤), so use a
        // local-shared key here.
        db.set_config_snippet(
            "codex",
            Some(
                r#"[tui]
notifications = true
"#
                .to_string(),
            ),
        )
        .expect("set common config snippet");

        let proxy_config = ProxyConfig {
            listen_port: 0,
            ..Default::default()
        };
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        let config_a = r#"model_provider = "provider-a"
model = "model-a"

[model_providers.provider-a]
name = "ProviderA"
base_url = "https://provider-a.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let config_b = r#"model_provider = "provider-b"
model = "model-b"

[model_providers.provider-b]
name = "ProviderB"
base_url = "https://provider-b.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let provider_a = Provider::with_id(
            "a".to_string(),
            "ProviderA".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": config_a,
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        let mut provider_b = Provider::with_id(
            "b".to_string(),
            "ProviderB".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": config_b,
                "modelCatalog": { "models": [{ "model": "model-b" }] }
            }),
            None,
        );
        provider_b.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");

        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed live codex config");
        assert!(
            !state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "seeded live config should not be proxy-taken-over"
        );

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize backup"),
        )
        .await
        .expect("seed restored backup");

        crate::services::provider::ProviderService::switch(&state, AppType::Codex, "b")
            .expect("provider switch to provider b");
        state.proxy_service.stop().await.expect("stop proxy server");

        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        assert!(
            catalog_path.exists(),
            "cc-switch-model-catalog.json must be created on provider switch"
        );
        let catalog_text = std::fs::read_to_string(&catalog_path).expect("read catalog json");
        let catalog: serde_json::Value =
            serde_json::from_str(&catalog_text).expect("parse catalog json");
        let slugs: Vec<&str> = catalog
            .get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.get("slug").and_then(|s| s.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            slugs.contains(&"model-b"),
            "catalog must contain provider B's model after switch; got: {slugs:?}"
        );
        assert!(
            !slugs.contains(&"model-a"),
            "catalog must not contain stale provider A model after switch; got: {slugs:?}"
        );

        let config_path = crate::codex_config::get_codex_config_path();
        let config_text = std::fs::read_to_string(&config_path).expect("read config.toml");
        assert!(
            config_text.contains("model_catalog_json"),
            "config.toml must reference model_catalog_json after switch"
        );
        assert!(
            config_text.contains("[tui]"),
            "config.toml must keep common config after switch"
        );
        assert!(
            config_text.contains("notifications = true"),
            "config.toml must include common config content after switch"
        );
    }

    #[tokio::test]
    #[serial]
    async fn provider_switch_with_restored_codex_backup_propagates_catalog_write_errors() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());

        let proxy_config = ProxyConfig {
            listen_port: 0,
            ..Default::default()
        };
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        let config_a = r#"model_provider = "provider-a"
model = "model-a"

[model_providers.provider-a]
name = "ProviderA"
base_url = "https://provider-a.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let config_b = r#"model_provider = "provider-b"
model = "model-b"

[model_providers.provider-b]
name = "ProviderB"
base_url = "https://provider-b.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let provider_a = Provider::with_id(
            "a".to_string(),
            "ProviderA".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": config_a,
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "ProviderB".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": config_b,
                "modelCatalog": { "models": [{ "model": "model-b" }] }
            }),
            None,
        );

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");

        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed live codex config");
        assert!(
            !state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "seeded live config should not be proxy-taken-over"
        );

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize backup"),
        )
        .await
        .expect("seed restored backup");

        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        if catalog_path.exists() {
            std::fs::remove_file(&catalog_path).expect("remove catalog file");
        }
        std::fs::create_dir_all(&catalog_path).expect("turn catalog path into directory");

        let err = crate::services::provider::ProviderService::switch(&state, AppType::Codex, "b")
            .expect_err("provider switch should fail when catalog cannot be written");
        state.proxy_service.stop().await.expect("stop proxy server");

        let message = err.to_string();
        assert!(
            message.contains("写入 Codex 配置失败")
                || message.contains("原子替换失败")
                || (message.contains("读取 Codex 原 Live 配置失败")
                    && message.contains("cc-switch-model-catalog.json")),
            "switch should surface catalog capture/write failure, got: {message}"
        );
    }

    async fn assert_codex_hot_switch_commit_failure_restores_all_files(taken_over: bool) {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        db.update_proxy_config(ProxyConfig {
            listen_port: 0,
            ..Default::default()
        })
        .await
        .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        seed_codex_model_template();
        db.set_config_snippet("codex", Some("web_search = \"enabled\"\n".into()))
            .expect("set common snippet");

        let mut provider_a = Provider::with_id(
            "a".to_string(),
            "Provider A".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": "model_provider = \"provider-a\"\nmodel = \"model-a\"\n\n[model_providers.provider-a]\nname = \"Provider A\"\nbase_url = \"https://a.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n",
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        let mut provider_b = Provider::with_id(
            "b".to_string(),
            "Provider B".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": "model_provider = \"provider-b\"\nmodel = \"model-b\"\n\n[model_providers.provider-b]\nname = \"Provider B\"\nbase_url = \"https://b.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n",
                "modelCatalog": { "models": [{ "model": "model-b" }] }
            }),
            None,
        );
        for provider in [&mut provider_a, &mut provider_b] {
            provider.meta = Some(ProviderMeta {
                common_config_enabled: Some(true),
                ..Default::default()
            });
        }
        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");
        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed direct live config");
        if taken_over {
            state
                .proxy_service
                .set_takeover_for_app("codex", true)
                .await
                .expect("enable Codex takeover");
        } else {
            db.save_live_backup(
                "codex",
                &serde_json::to_string(&provider_a.settings_config).expect("serialize backup"),
            )
            .await
            .expect("seed restored backup");
        }
        let original_live =
            crate::codex_live_write::CodexLiveSnapshots::read().expect("snapshot all Codex files");
        assert!(
            original_live.common_projection.contents().is_some(),
            "exercise the projection ledger"
        );
        let original_backup = db.get_live_backup("codex").await.unwrap().unwrap();

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER reject_codex_current_update
                 BEFORE UPDATE OF is_current ON providers
                 WHEN NEW.app_type = 'codex'
                 BEGIN
                   SELECT RAISE(ABORT, 'forced current-provider commit failure');
                 END;",
            )
            .expect("install failure trigger");
        }

        let error = state
            .proxy_service
            .hot_switch_provider("codex", "b")
            .await
            .expect_err("database commit should fail");
        // Assert before stopping: shutdown must not mask a failed compensation.
        assert!(
            error.contains("forced current-provider commit failure"),
            "{error}"
        );
        assert_codex_live_bytes_restored(&original_live);
        let restored_backup = db.get_live_backup("codex").await.unwrap().unwrap();
        assert_eq!(
            restored_backup.original_config,
            original_backup.original_config
        );
        assert_eq!(restored_backup.backed_up_at, original_backup.backed_up_at);
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider")
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Codex).as_deref(),
            Some("a")
        );
        state.proxy_service.stop().await.expect("stop proxy server");
    }

    #[tokio::test]
    #[serial]
    async fn codex_direct_live_write_rolls_back_when_provider_commit_fails() {
        assert_codex_hot_switch_commit_failure_restores_all_files(false).await;
    }

    #[tokio::test]
    #[serial]
    async fn codex_taken_over_live_write_rolls_back_when_provider_commit_fails() {
        assert_codex_hot_switch_commit_failure_restores_all_files(true).await;
    }

    /// Regression: turning proxy takeover off restores Live from the backup. The
    /// backup snapshot is `read_codex_live_settings()` output (`{auth, config}`,
    /// never an inline `modelCatalog`). The restore must NOT route the config
    /// through catalog projection, which would see no specs and strip the
    /// `model_catalog_json` pointer — silently dropping the user's Codex model
    /// mapping from Live even though the DB SSOT still holds it.
    #[tokio::test]
    #[serial]
    async fn codex_restore_from_backup_preserves_model_catalog_pointer() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Pre-takeover Live state: config.toml points at the cc-switch generated
        // catalog file, and that file exists on disk (takeover never touches it).
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        if let Some(parent) = catalog_path.parent() {
            std::fs::create_dir_all(parent).expect("create codex dir");
        }
        std::fs::write(
            &catalog_path,
            r#"{"models":[{"slug":"deepseek-v4-flash"}]}"#,
        )
        .expect("seed generated catalog file");

        let pointer = catalog_path.to_string_lossy().replace('\\', "/");
        let backup_config = format!(
            "model_provider = \"custom\"\n\
             model = \"deepseek-v4-flash\"\n\
             model_catalog_json = \"{pointer}\"\n\n\
             [model_providers.custom]\n\
             name = \"DeepSeek\"\n\
             base_url = \"https://api.deepseek.example/v1\"\n\
             wire_api = \"responses\"\n"
        );
        let backup_json = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "deepseek-key" },
            "config": backup_config,
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        // Turning takeover off restores Live from this backup.
        service
            .restore_live_config_for_app_with_fallback(&AppType::Codex)
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_catalog_json"),
            "restore must preserve the model_catalog_json pointer, got:\n{restored}"
        );
        assert!(
            restored.contains(pointer.as_str()),
            "restored pointer must still reference the cc-switch generated catalog file"
        );
    }

    /// Regression: a hot-switch during takeover rebuilds the backup from the DB
    /// provider (`update_live_backup_from_provider`), so the backup carries an
    /// inline `modelCatalog` (DB SSOT) but a `config.toml` text WITHOUT a
    /// `model_catalog_json` pointer. Restoring that backup must project the
    /// inline catalog — (re)generating both the catalog file and the pointer —
    /// or the Codex model mapping vanishes from Live after takeover-off.
    #[tokio::test]
    #[serial]
    async fn codex_restore_from_backup_projects_inline_model_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Catalog projection needs a model template; seed `models_cache.json`
        // with the template slug so we don't depend on the `codex` CLI.
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5"}]}"#,
        )
        .expect("seed models_cache template");

        // Provider-rebuilt backup shape: inline modelCatalog, pointer-less config.
        let backup_json = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "deepseek-key" },
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-flash\"\n\n[model_providers.custom]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash", "contextWindow": 1_000_000 }
                ]
            }
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_fallback(&AppType::Codex)
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        assert!(
            restored.contains("model_catalog_json"),
            "restore must (re)generate the model_catalog_json pointer from inline catalog, got:\n{restored}"
        );
        assert!(
            catalog_path.exists(),
            "restore must generate the cc-switch catalog file on disk"
        );
        let catalog: Value = serde_json::from_str(
            &std::fs::read_to_string(&catalog_path).expect("read generated catalog"),
        )
        .expect("parse generated catalog");
        let slugs: Vec<&str> = catalog
            .get("models")
            .and_then(|m| m.as_array())
            .expect("catalog models")
            .iter()
            .filter_map(|m| m.get("slug").and_then(|s| s.as_str()))
            .collect();
        assert!(
            slugs.contains(&"deepseek-v4-flash"),
            "generated catalog must contain the inline model, got slugs: {slugs:?}"
        );
    }

    /// Regression: a provider-rebuilt backup can pair an inline `modelCatalog`
    /// with EMPTY `auth.json` (`{}`) — the bearer-token / Mobile-compat shape
    /// where the API key lives in the config's `experimental_bearer_token`. The
    /// empty-auth restore branch deletes `auth.json` and writes config raw; it
    /// must still project the inline catalog (decision is orthogonal to auth), or
    /// the model mapping vanishes on takeover-off for this provider shape.
    #[tokio::test]
    #[serial]
    async fn codex_restore_empty_auth_backup_still_projects_inline_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5"}]}"#,
        )
        .expect("seed models_cache template");

        // Empty auth.json + key carried in config.toml's experimental_bearer_token,
        // plus the inline modelCatalog (DB SSOT).
        let backup_json = serde_json::to_string(&json!({
            "auth": {},
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-flash\"\n\n[model_providers.custom]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.example/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-deepseek\"\n",
            "modelCatalog": {
                "models": [ { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" } ]
            }
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_fallback(&AppType::Codex)
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_catalog_json"),
            "empty-auth restore must still project the inline catalog pointer, got:\n{restored}"
        );
        assert!(
            crate::codex_config::get_codex_model_catalog_path().exists(),
            "empty-auth restore must generate the cc-switch catalog file"
        );
        assert!(
            !crate::codex_config::get_codex_auth_path().exists(),
            "empty-auth restore must delete auth.json rather than write an empty one"
        );
    }

    /// Regression: when the backup row itself contains the proxy placeholder
    /// (a corrupted state where previous start/stop cycles saved the proxy
    /// config as the "original Live"), restore must NOT write it back to Live.
    /// It should fall through to the SSOT (current provider) path and rebuild
    /// Live from the provider DB instead.
    #[tokio::test]
    #[serial]
    async fn restore_falls_through_to_ssot_when_backup_is_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed DB with a current provider that has a real API key
        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.minimaxi.com/anthropic",
                    "ANTHROPIC_API_KEY": "real-key-from-db"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        // Seed backup with proxy placeholder (the corrupted state)
        let corrupted_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
            }
        }))
        .expect("serialize corrupted backup");
        db.save_live_backup("claude", &corrupted_backup)
            .await
            .expect("seed corrupted backup");

        // Seed Live with the same proxy placeholder (matches the corrupted state)
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed taken-over live file");

        // Restore: must NOT use the corrupted backup
        service
            .restore_live_config_for_app_with_fallback(&AppType::Claude)
            .await
            .expect("restore should succeed via SSOT");

        // The backup should still be the corrupted one (we didn't touch it on this path)
        let backup_after = db
            .get_live_backup("claude")
            .await
            .expect("get backup")
            .expect("backup still exists");
        assert_eq!(
            backup_after.original_config, corrupted_backup,
            "restore must NOT overwrite the corrupted backup"
        );

        // Live should now reflect the SSOT (provider DB), NOT the proxy URL
        let restored_live = service.read_claude_live().expect("read live");
        let restored_url = restored_live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(|v| v.as_str());
        assert_eq!(
            restored_url,
            Some("https://api.minimaxi.com/anthropic"),
            "Live must be rebuilt from SSOT, not from the corrupted backup"
        );
        let restored_key = restored_live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_API_KEY"))
            .and_then(|v| v.as_str());
        assert_eq!(
            restored_key,
            Some("real-key-from-db"),
            "Live must carry the real API key from the provider DB"
        );
        assert_ne!(
            restored_live
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER),
            "Live must not still carry the proxy placeholder"
        );
    }

    /// Regression: when Live is already a proxy placeholder (a corrupted state
    /// where previous stop failed to restore), backup must NOT overwrite a
    /// previously-good backup with the proxy config. This prevents the bug
    /// where stop-then-start cycles permanently corrupt the backup.
    #[tokio::test]
    #[serial]
    async fn backup_skips_when_live_is_already_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed a GOOD backup (the "real" original Live)
        let good_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.minimaxi.com/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "real-token"
            }
        }))
        .expect("serialize good backup");
        db.save_live_backup("claude", &good_backup)
            .await
            .expect("seed good backup");

        // Seed Live with proxy placeholder (the corrupted state)
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed taken-over live file");

        // Call backup_live_config_strict: must skip
        service
            .backup_live_config_strict(&AppType::Claude)
            .await
            .expect("backup should succeed (no-op when live is placeholder)");

        // The good backup must still be intact
        let backup_after = db
            .get_live_backup("claude")
            .await
            .expect("get backup")
            .expect("backup still exists");
        assert_eq!(
            backup_after.original_config, good_backup,
            "must not overwrite a good backup with a proxy placeholder"
        );
    }

    /// Regression: when ALL apps have Live=proxy-placeholder (worst-case
    /// corrupted state), the bulk `backup_live_configs` path used by
    /// `start_with_takeover` must skip every save — instead of overwriting
    /// good backups with the proxy config.
    #[tokio::test]
    #[serial]
    async fn bulk_backup_skips_all_when_live_is_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed good backups for all three apps
        let good_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "real-token"
            }
        }))
        .expect("serialize good backup");
        db.save_live_backup("claude", &good_backup)
            .await
            .expect("seed claude backup");

        let codex_good_backup = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "real-codex-token" },
            "config": "model_provider = \"custom\""
        }))
        .expect("serialize codex good backup");
        let codex_expected_backup = serde_json::to_string(&json!({
            "config": "model_provider = \"custom\""
        }))
        .expect("serialize stored codex good backup");
        db.save_live_backup("codex", &codex_good_backup)
            .await
            .expect("seed codex backup");

        let gemini_good_backup = serde_json::to_string(&json!({
            "env": { "GEMINI_API_KEY": "real-gemini-key" }
        }))
        .expect("serialize gemini good backup");
        db.save_live_backup("gemini", &gemini_good_backup)
            .await
            .expect("seed gemini backup");

        // Seed all three Live files with proxy placeholders
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed claude live");
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            crate::codex_config::get_codex_config_path(),
            r#"model_provider = "custom"

[model_providers.custom]
name = "Custom"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "chat"
experimental_bearer_token = "PROXY_MANAGED"
"#,
        )
        .expect("seed codex config.toml");
        std::fs::write(
            crate::codex_config::get_codex_auth_path(),
            r#"{"OPENAI_API_KEY":"PROXY_MANAGED"}"#,
        )
        .expect("seed codex auth.json");
        let gemini_env_path = crate::gemini_config::get_gemini_env_path();
        if let Some(parent) = gemini_env_path.parent() {
            std::fs::create_dir_all(parent).expect("create gemini dir");
        }
        std::fs::write(&gemini_env_path, "GEMINI_API_KEY=PROXY_MANAGED\n")
            .expect("seed gemini env");

        // Call bulk backup: must skip all three apps
        service
            .backup_live_configs()
            .await
            .expect("bulk backup should succeed (no-op when all live are placeholders)");

        // All three good backups must still be intact
        for (app_type, original) in [
            ("claude", good_backup.as_str()),
            ("codex", codex_expected_backup.as_str()),
            ("gemini", gemini_good_backup.as_str()),
        ] {
            let backup_after = db
                .get_live_backup(app_type)
                .await
                .expect("get backup")
                .expect("backup still exists");
            assert_eq!(
                backup_after.original_config, original,
                "must not overwrite good backup for {app_type} with proxy placeholder"
            );
        }
    }

    fn grok_provider_config(base_url: &str, api_key: &str) -> Value {
        json!({
            "config": format!(
                "[models]\ndefault = \"grok-4.5\"\n\n[model.\"grok-4.5\"]\nmodel = \"grok-4.5\"\nbase_url = \"{base_url}\"\nname = \"Grok\"\napi_key = \"{api_key}\"\napi_backend = \"responses\"\ncontext_window = 500000\n"
            )
        })
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_grokbuild_updates_backup_and_current_provider() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let provider_a = Provider::with_id(
            "grok-a".to_string(),
            "Grok A".to_string(),
            grok_provider_config("https://a.example.com/v1", "a-key"),
            None,
        );
        let provider_b = Provider::with_id(
            "grok-b".to_string(),
            "Grok B".to_string(),
            grok_provider_config("https://b.example.com/v1", "b-key"),
            None,
        );
        db.save_provider("grokbuild", &provider_a)
            .expect("save provider a");
        db.save_provider("grokbuild", &provider_b)
            .expect("save provider b");
        db.set_current_provider("grokbuild", "grok-a")
            .expect("set db current");
        crate::settings::set_current_provider(&AppType::GrokBuild, Some("grok-a"))
            .expect("set local current");
        let mut original_settings = provider_a.settings_config.clone();
        original_settings["config"] = json!(format!(
            "{}\n[mcp_servers.demo]\ncommand = \"demo\"\n",
            original_settings["config"]
                .as_str()
                .expect("provider config")
        ));
        db.save_live_backup(
            "grokbuild",
            &serde_json::to_string(&original_settings).expect("serialize backup"),
        )
        .await
        .expect("seed backup");

        service
            .hot_switch_provider("grokbuild", "grok-b")
            .await
            .expect("hot switch Grok Build");

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::GrokBuild)
                .expect("read current")
                .as_deref(),
            Some("grok-b")
        );
        let backup = db
            .get_live_backup("grokbuild")
            .await
            .expect("read backup")
            .expect("backup exists");
        let backup: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(backup["config"]
            .as_str()
            .is_some_and(|config| config.contains("https://b.example.com/v1")));
        assert!(backup["config"]
            .as_str()
            .is_some_and(|config| config.contains("[mcp_servers.demo]")));
    }

    #[tokio::test]
    #[serial]
    async fn failed_hot_switch_grokbuild_keeps_previous_current_and_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let provider_a = Provider::with_id(
            "grok-a".to_string(),
            "Grok A".to_string(),
            grok_provider_config("https://a.example.com/v1", "a-key"),
            None,
        );
        let provider_b = Provider::with_id(
            "grok-b".to_string(),
            "Broken Grok".to_string(),
            json!({ "config": "not valid toml = [" }),
            None,
        );
        db.save_provider("grokbuild", &provider_a)
            .expect("save provider a");
        db.save_provider("grokbuild", &provider_b)
            .expect("save provider b");
        db.set_current_provider("grokbuild", "grok-a")
            .expect("set db current");
        crate::settings::set_current_provider(&AppType::GrokBuild, Some("grok-a"))
            .expect("set local current");

        let original_backup =
            serde_json::to_string(&provider_a.settings_config).expect("serialize backup");
        db.save_live_backup("grokbuild", &original_backup)
            .await
            .expect("seed backup");
        let takeover = crate::grok_config::apply_proxy_takeover(
            provider_a.settings_config["config"]
                .as_str()
                .expect("provider config"),
            "http://127.0.0.1:15721/grokbuild/v1",
            PROXY_TOKEN_PLACEHOLDER,
        )
        .expect("build takeover config");
        service
            .write_grok_live(&json!({ "config": takeover }))
            .expect("seed taken-over live");

        service
            .hot_switch_provider("grokbuild", "grok-b")
            .await
            .expect_err("invalid Grok config must fail");

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::GrokBuild)
                .expect("read current")
                .as_deref(),
            Some("grok-a")
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::GrokBuild).as_deref(),
            Some("grok-a")
        );
        let backup = db
            .get_live_backup("grokbuild")
            .await
            .expect("read backup")
            .expect("backup exists");
        assert_eq!(backup.original_config, original_backup);
    }

    // Adapted from farion1231/cc-switch bd3d3880 (MIT)
    #[tokio::test]
    #[serial_test::serial]
    async fn clearing_health_makes_a_tripped_provider_routable_again() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().unwrap());
        let app = "claude";
        for id in ["a", "b"] {
            db.save_provider(
                app,
                &Provider::with_id(id.into(), id.into(), json!({}), None),
            )
            .unwrap();
            db.add_to_failover_queue(app, id).unwrap();
        }
        let mut config = db.get_proxy_config_for_app(app).await.unwrap();
        config.auto_failover_enabled = true;
        let threshold = config.circuit_failure_threshold;
        db.update_proxy_config_for_app(config).await.unwrap();
        let mut global = db.get_global_proxy_config().await.unwrap();
        global.listen_port = 0;
        db.update_global_proxy_config(global).await.unwrap();

        let service = ProxyService::new(db.clone());
        service.start().await.expect("start proxy");
        let router = service.provider_router().await.expect("running router");

        let routed = |router: Arc<crate::proxy::provider_router::ProviderRouter>| async move {
            match router.select_providers(app).await {
                Ok(providers) => providers.into_iter().map(|p| p.id).collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            }
        };
        let trip = |router: Arc<crate::proxy::provider_router::ProviderRouter>,
                    id: &'static str| async move {
            for _ in 0..threshold {
                router
                    .record_result(id, app, false, false, None)
                    .await
                    .unwrap();
            }
        };

        // 移出队列再加回来：卡片是健康的，路由也要能选到它。
        trip(router.clone(), "b").await;
        assert_eq!(routed(router.clone()).await, vec!["a"]);
        service.remove_from_failover_queue(app, "b").await.unwrap();
        db.add_to_failover_queue(app, "b").unwrap();
        assert_eq!(routed(router.clone()).await, vec!["a", "b"]);

        // 退出路由时整个应用的健康状态清零，熔断器也一起清。
        trip(router.clone(), "a").await;
        trip(router.clone(), "b").await;
        assert!(routed(router.clone()).await.is_empty());
        service.clear_provider_health_for_app(app).await.unwrap();
        assert_eq!(routed(router.clone()).await, vec!["a", "b"]);

        service.stop().await.expect("stop proxy");
    }

    // Adapted from farion1231/cc-switch e8eb86d3 (MIT)
    #[tokio::test]
    #[serial_test::serial]
    async fn stale_failover_switch_does_not_overwrite_manual_route_switch() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().unwrap());
        let app = "claude";
        for id in ["a", "b", "c"] {
            db.save_provider(
                app,
                &Provider::with_id(id.into(), id.into(), json!({"env": {}}), None),
            )
            .unwrap();
        }
        db.set_current_provider(app, "a").unwrap();
        crate::settings::set_current_provider(&AppType::Claude, Some("a")).unwrap();
        let mut config = db.get_proxy_config_for_app(app).await.unwrap();
        config.enabled = true;
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let service = ProxyService::new(db.clone());
        let rev_before = service.route_revision(app);

        // User manually switches to "c" while an older failover request to "b" is in flight.
        service
            .hot_switch_provider(app, "c")
            .await
            .expect("manual switch to c");
        let rev_after = service.route_revision(app);
        assert_ne!(rev_after, rev_before);

        // Stale failover completion carrying rev_before must be ignored.
        let stale_applied = service
            .finish_failover_switch_for_revision(app, "b", Some(rev_before))
            .await
            .expect("stale failover check");
        assert!(!stale_applied);
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("c")
        );

        // Fresh failover completion carrying rev_after succeeds.
        let fresh_applied = service
            .finish_failover_switch_for_revision(app, "b", Some(rev_after))
            .await
            .expect("fresh failover check");
        assert!(fresh_applied);
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("b")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn removing_provider_from_failover_queue_invalidates_inflight_failover() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().unwrap());
        let app = "claude";
        for id in ["a", "b"] {
            db.save_provider(
                app,
                &Provider::with_id(id.into(), id.into(), json!({"env": {}}), None),
            )
            .unwrap();
            db.add_to_failover_queue(app, id).unwrap();
        }
        db.set_current_provider(app, "a").unwrap();
        crate::settings::set_current_provider(&AppType::Claude, Some("a")).unwrap();
        let mut config = db.get_proxy_config_for_app(app).await.unwrap();
        config.enabled = true;
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let service = ProxyService::new(db.clone());
        let rev_before = service.route_revision(app);

        // User removes "b" from the failover queue while a failover attempt to "b" is in flight.
        service
            .remove_from_failover_queue(app, "b")
            .await
            .expect("remove b from failover queue");
        let rev_after = service.route_revision(app);
        assert_ne!(rev_after, rev_before);

        // Neither the stale revision nor even the current revision may activate removed provider "b".
        assert!(!service
            .finish_failover_switch_for_revision(app, "b", Some(rev_before))
            .await
            .expect("stale revision check"));
        assert!(!service
            .finish_failover_switch_for_revision(app, "b", Some(rev_after))
            .await
            .expect("removed provider membership check"));
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("a")
        );
    }

    #[test]
    #[serial_test::serial]
    fn write_claude_live_coordinates_with_claude_settings_lock_and_cancels_tombstone_sweeps() {
        let _home = crate::test_support::TempUserHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::services::provider::flush_claude_tombstones();

        let path = get_claude_settings_path();
        write_json_file(
            &path,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://gateway.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-old"
                }
            }),
        )
        .expect("seed claude live settings");

        // Provider switch to empty env leaves temporary "" tombstones and queues a sweep.
        crate::services::provider::write_claude_provider_settings(&json!({ "env": {} }))
            .expect("switch claude to empty provider");

        let gen_before = crate::services::provider::claude_live_write_generation();
        let service = ProxyService::new(Arc::new(Database::memory().unwrap()));
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                    "ANTHROPIC_AUTH_TOKEN": ""
                }
            }))
            .expect("write claude live via coordinated helper");

        let gen_after = crate::services::provider::claude_live_write_generation();
        assert!(
            gen_after > gen_before,
            "write_claude_live must increment CLAUDE_LIVE_WRITES ({gen_before} -> {gen_after})"
        );

        // Flushing sweeps must be a no-op because write_claude_live coordinated with
        // CLAUDE_SETTINGS_LOCK, bumped CLAUDE_LIVE_WRITES, and cancelled earlier sweeps.
        crate::services::provider::flush_claude_tombstones();

        let live: Value = read_json_file(&path).expect("read claude live after flush");
        assert_eq!(live["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:15721");
        assert_eq!(
            live["env"]["ANTHROPIC_AUTH_TOKEN"], "",
            "coordinated write_claude_live must cancel pending tombstone sweep"
        );
    }
}
