//! HTTP代理服务器
//!
//! 基于Axum的HTTP服务器，处理代理请求
//!
//! Uses a manual hyper HTTP/1.1 accept loop with `preserve_header_case(true)` so
//! that the original header-name casing from the CLI client is captured in a
//! `HeaderCaseMap` extension.  This map is later forwarded to the upstream via
//! the hyper-based HTTP client, producing wire-level header casing identical to
//! a direct (non-proxied) CLI request.

use super::{
    failover_switch::FailoverSwitchManager,
    handlers,
    log_codes::srv as log_srv,
    provider_router::{ProviderRouter, RouteRevisions},
    providers::{codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore},
    types::*,
    ProxyError,
};
use crate::config::listen_socket_addr;
use crate::database::Database;
use axum::{
    extract::{DefaultBodyLimit, Request},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Router,
};
use hyper_util::rt::TokioIo;
use std::sync::{Arc, OnceLock, RwLock as StdRwLock};
use tokio::sync::{oneshot, RwLock};
use tokio::task::JoinHandle;

/// 当前活跃的本地代理监听地址与端口（用于防止用量脚本回打自身代理端口）。
// Adapted from farion1231/cc-switch dce5608b (MIT)
static ACTIVE_PROXY_LISTENERS: OnceLock<StdRwLock<Vec<(String, u16)>>> = OnceLock::new();

/// 活跃代理监听器的 RAII 注册句柄，释放时自动反注册。
pub(crate) struct ActiveProxyListenerGuard {
    address: String,
    port: u16,
}

impl Drop for ActiveProxyListenerGuard {
    fn drop(&mut self) {
        if let Some(lock) = ACTIVE_PROXY_LISTENERS.get() {
            if let Ok(mut list) = lock.write() {
                if let Some(pos) = list
                    .iter()
                    .position(|(addr, port)| addr == &self.address && *port == self.port)
                {
                    list.swap_remove(pos);
                }
            }
        }
    }
}

/// 注册当前正在监听的本地代理地址与端口。
pub(crate) fn register_active_proxy_listener(
    address: impl Into<String>,
    port: u16,
) -> ActiveProxyListenerGuard {
    let address = address.into();
    let lock = ACTIVE_PROXY_LISTENERS.get_or_init(|| StdRwLock::new(Vec::new()));
    if let Ok(mut list) = lock.write() {
        list.push((address.clone(), port));
    }
    ActiveProxyListenerGuard { address, port }
}

/// 返回当前所有活跃本地代理监听器的 `(address, port)` 快照。
pub(crate) fn active_proxy_listeners() -> Vec<(String, u16)> {
    ACTIVE_PROXY_LISTENERS
        .get()
        .and_then(|lock| lock.read().ok())
        .map(|list| list.clone())
        .unwrap_or_default()
}

/// A Codex wire-protocol detection is valid only for the exact provider
/// configuration that produced it. Binding the cache entry to a fingerprint
/// prevents an old runtime result from overriding a provider edited in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexWireApiDetection {
    pub api_format: String,
    pub provider_fingerprint: String,
}

/// 代理服务器状态（共享）
#[derive(Clone)]
pub struct ProxyState {
    pub db: Arc<Database>,
    pub config: Arc<RwLock<ProxyConfig>>,
    pub status: Arc<RwLock<ProxyStatus>>,
    pub start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// 每个应用类型当前使用的 provider (app_type -> (provider_id, provider_name))
    pub current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    /// 共享的 ProviderRouter（持有熔断器状态，跨请求保持）
    pub provider_router: Arc<ProviderRouter>,
    /// Gemini Native shadow state，用于 thoughtSignature / tool call 回放
    pub gemini_shadow: Arc<GeminiShadowStore>,
    /// Codex Chat bridge history，用于恢复 previous_response_id 指向的 tool call
    pub codex_chat_history: Arc<CodexChatHistoryStore>,
    /// AppHandle，用于发射事件和更新托盘菜单
    pub app_handle: Option<tauri::AppHandle>,
    /// 故障转移切换管理器
    pub failover_manager: Arc<FailoverSwitchManager>,
    /// Codex 自动协议检测缓存 (provider_id → detected api_format, e.g. "openai_chat")
    ///
    /// 运行时加速：避免每次请求都回退试探。进程重启后由 provider.meta.api_format 接管
    /// （若已通过 `update_provider_meta_api_format_if_unchanged` 持久化）。
    pub codex_wire_api_auto: Arc<RwLock<std::collections::HashMap<String, CodexWireApiDetection>>>,
}

/// 代理HTTP服务器
pub struct ProxyServer {
    config: ProxyConfig,
    state: ProxyState,
    shutdown_tx: Arc<RwLock<Option<oneshot::Sender<()>>>>,
    /// 服务器任务句柄，用于等待服务器实际关闭
    server_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
}

impl ProxyServer {
    #[allow(dead_code)]
    pub fn new(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        Self::new_with_route_revisions(config, db, app_handle, Arc::new(RouteRevisions::new()))
    }

    pub(crate) fn new_with_route_revisions(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
        route_revisions: Arc<RouteRevisions>,
    ) -> Self {
        // 创建共享的 ProviderRouter（熔断器状态与路由版本将跨所有请求保持）
        let provider_router = Arc::new(ProviderRouter::new_with_route_revisions(
            db.clone(),
            route_revisions,
        ));
        // 创建故障转移切换管理器
        let failover_manager = Arc::new(FailoverSwitchManager::new());

        let state = ProxyState {
            db,
            config: Arc::new(RwLock::new(config.clone())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(std::collections::HashMap::new())),
            provider_router,
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle,
            failover_manager,
            codex_wire_api_auto: Arc::new(RwLock::new(std::collections::HashMap::new())),
        };

        if let Err(error) = super::local_auth::ensure_proxy_token(&state.db) {
            log::error!("[Proxy] 无法创建本地代理令牌: {error}");
        }
        Self {
            config,
            state,
            shutdown_tx: Arc::new(RwLock::new(None)),
            server_handle: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn start(&self) -> Result<ProxyServerInfo, ProxyError> {
        // 检查是否已在运行
        if self.shutdown_tx.read().await.is_some() {
            return Err(ProxyError::AlreadyRunning);
        }

        // Adapted from farion1231/cc-switch 52752710 (MIT)
        let addr = listen_socket_addr(&self.config.listen_address, self.config.listen_port)
            .map_err(|e| ProxyError::BindFailed(format!("无效的地址: {e}")))?;
        // The proxy forwards provider credentials and its token guards a single
        // machine's users, not a network. Non-loopback binds would expose it to
        // the LAN, so they stay rejected.
        if !addr.ip().is_loopback() {
            return Err(ProxyError::BindFailed(
                "非 loopback 代理监听已被拒绝：本代理没有调用方鉴权，仅允许 127.0.0.1/localhost"
                    .to_string(),
            ));
        }

        // 创建关闭通道
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        // 构建路由
        let app = self.build_router();

        // 绑定监听器
        let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| {
            ProxyError::BindFailed(describe_bind_error(addr.port(), &e, cfg!(windows)))
        })?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ProxyError::BindFailed(e.to_string()))?;
        let actual_port = local_addr.port();

        // On Windows a local IPv6 bind may succeed even though a loopback
        // connect is denied (WSAEACCES). Do not publish an unusable endpoint
        // to Desktop or mark the proxy running. Test only our own new socket,
        // with no HTTP data and no implicit change of the configured address.
        #[cfg(windows)]
        if local_addr.is_ipv6() {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                tokio::net::TcpStream::connect(local_addr),
            )
            .await;
            let reason = match result {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(_) => Some("连接超时".to_string()),
            };
            if let Some(reason) = reason {
                return Err(ProxyError::BindFailed(format!(
                    "本机无法连接 IPv6 回环地址 {local_addr}（{reason}）。请将本地路由监听地址改为 127.0.0.1 后重试。"
                )));
            }
        }

        log::info!("[{}] 代理服务器启动于 {local_addr}", log_srv::STARTED);

        // 更新全局代理端口，用于系统代理检测
        crate::proxy::http_client::set_proxy_port(actual_port);

        // 注册活跃本地代理监听器，防止 usage_script 自转发回打自定义端口；
        // 句柄移入 accept loop 任务，生命周期与运行中的代理严格一致。
        let listener_guard =
            register_active_proxy_listener(local_addr.ip().to_string(), actual_port);

        // 保存关闭句柄
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        // 更新状态
        let mut status = self.state.status.write().await;
        status.running = true;
        status.address = self.config.listen_address.clone();
        status.port = actual_port;
        drop(status);

        // 记录启动时间
        *self.state.start_time.write().await = Some(std::time::Instant::now());

        // 启动服务器 — 使用手动 hyper HTTP/1.1 accept loop
        // 开启 preserve_header_case 以捕获客户端请求头的原始大小写
        let state = self.state.clone();
        let handle = tokio::spawn(async move {
            let _listener_guard = listener_guard;
            let mut shutdown_rx = shutdown_rx;
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (stream, _remote_addr) = match result {
                            Ok(v) => v,
                            Err(e) => {
                                log::error!("[{SRV}] accept 失败: {e}", SRV = log_srv::ACCEPT_ERR);
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                continue;
                            }
                        };

                        let app = app.clone();
                        tokio::spawn(async move {
                            // Peek raw TCP bytes to capture original header casing
                            // before hyper parses (and lowercases) the header names.
                            let original_cases = {
                                let mut peek_buf = vec![0u8; 8192];
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    stream.peek(&mut peek_buf),
                                )
                                .await
                                {
                                    Ok(Ok(n)) => {
                                        let cases = super::hyper_client::OriginalHeaderCases::from_raw_bytes(&peek_buf[..n]);
                                        log::debug!(
                                            "[ProxyServer] Peeked {} bytes, captured {} header casings",
                                            n, cases.cases.len()
                                        );
                                        cases
                                    }
                                    Ok(Err(e)) => {
                                        log::debug!("[ProxyServer] peek failed (non-fatal): {e}");
                                        super::hyper_client::OriginalHeaderCases::default()
                                    }
                                    Err(_) => {
                                        log::debug!("[ProxyServer] peek timed out (non-fatal)");
                                        super::hyper_client::OriginalHeaderCases::default()
                                    }
                                }
                            };

                            // service_fn 将 axum Router（tower::Service）桥接到 hyper
                            let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut router = app.clone();
                                let cases = original_cases.clone();
                                async move {
                                    // 将 hyper::body::Incoming 转为 axum::body::Body，保留 extensions
                                    let (mut parts, body) = req.into_parts();

                                    // Insert our own header case map alongside hyper's internal one
                                    parts.extensions.insert(cases);

                                    let body = axum::body::Body::new(body);
                                    let axum_req = http::Request::from_parts(parts, body);
                                    <Router as tower::Service<http::Request<axum::body::Body>>>::call(&mut router, axum_req).await
                                }
                            });

                            if let Err(e) = hyper::server::conn::http1::Builder::new()
                                .preserve_header_case(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await
                            {
                                // Connection reset / broken pipe 等在代理场景下很常见，debug 级别
                                log::debug!("[{SRV}] connection error: {e}", SRV = log_srv::CONN_ERR);
                            }
                        });
                    }
                    _ = &mut shutdown_rx => {
                        break;
                    }
                }
            }

            // 服务器停止后更新状态
            state.status.write().await.running = false;
            *state.start_time.write().await = None;
        });

        // 保存服务器任务句柄
        *self.server_handle.write().await = Some(handle);

        Ok(ProxyServerInfo {
            address: self.config.listen_address.clone(),
            port: actual_port,
            started_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    pub async fn stop(&self) -> Result<(), ProxyError> {
        self.stop_with_timeout(std::time::Duration::from_secs(5))
            .await
    }

    async fn stop_with_timeout(
        &self,
        timeout_duration: std::time::Duration,
    ) -> Result<(), ProxyError> {
        // 1. 发送关闭信号。若信号已经发出但任务仍在退出，后续 stop() 仍应
        //    继续等待同一个 JoinHandle，而不是把服务误报为 NotRunning。
        let shutdown_sent = if let Some(tx) = self.shutdown_tx.write().await.take() {
            let _ = tx.send(());
            true
        } else {
            false
        };

        // 2. 等待服务器任务结束（带 5 秒超时保护）。必须借用 JoinHandle：
        //    timeout 会取消“等待”，但不会取消服务器任务；如果直接 take 后按值
        //    传入，超时会丢失唯一句柄，调用方会错误认为代理已经停止。
        let mut handle_guard = self.server_handle.write().await;
        let Some(handle) = handle_guard.as_mut() else {
            return if shutdown_sent {
                Ok(())
            } else {
                Err(ProxyError::NotRunning)
            };
        };

        match tokio::time::timeout(timeout_duration, &mut *handle).await {
            Ok(Ok(())) => {
                handle_guard.take();
                log::info!("[{}] 代理服务器已完全停止", log_srv::STOPPED);
                Ok(())
            }
            Ok(Err(e)) => {
                handle_guard.take();
                log::warn!("[{}] 代理服务器任务异常终止: {e}", log_srv::TASK_ERROR);
                Err(ProxyError::StopFailed(e.to_string()))
            }
            Err(_) => {
                log::warn!(
                    "[{}] 代理服务器停止超时（5秒），保留任务句柄以继续追踪",
                    log_srv::STOP_TIMEOUT
                );
                Err(ProxyError::StopTimeout)
            }
        }
    }

    pub async fn get_status(&self) -> ProxyStatus {
        let mut status = self.state.status.read().await.clone();

        // 计算运行时间
        if let Some(start) = *self.state.start_time.read().await {
            status.uptime_seconds = start.elapsed().as_secs();
        }

        // 从 current_providers HashMap 获取每个应用类型当前正在使用的 provider
        let current_providers = self.state.current_providers.read().await;
        status.active_targets = current_providers
            .iter()
            .map(|(app_type, (provider_id, provider_name))| ActiveTarget {
                app_type: app_type.clone(),
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            })
            .collect();

        status
    }

    /// 更新某个应用类型当前“目标供应商”（用于 UI 展示 active_targets）
    ///
    /// 注意：这不代表该供应商一定已经处理过请求，而是用于“热切换/启用故障转移立即切 P1”
    /// 等场景下，让 UI 能立刻反映最新目标。
    pub async fn set_active_target(&self, app_type: &str, provider_id: &str, provider_name: &str) {
        let mut current_providers = self.state.current_providers.write().await;
        current_providers.insert(
            app_type.to_string(),
            (provider_id.to_string(), provider_name.to_string()),
        );
    }

    /// Remove a target when a compensated first activation restores no selection.
    pub(crate) async fn clear_active_target(&self, app_type: &str) {
        self.state.current_providers.write().await.remove(app_type);
    }

    fn build_router(&self) -> Router {
        Router::new()
            // 健康检查
            .route("/health", get(handlers::health_check))
            .route("/status", get(handlers::get_status))
            // Claude API (支持带前缀和不带前缀两种格式)
            .route("/v1/messages", post(handlers::handle_messages))
            .route("/claude/v1/messages", post(handlers::handle_messages))
            // Claude Desktop 3P 本地 gateway（独立 provider namespace）
            .route(
                "/claude-desktop/v1/models",
                get(handlers::handle_claude_desktop_models),
            )
            .route(
                "/claude-desktop/v1/messages",
                post(handlers::handle_claude_desktop_messages),
            )
            // OpenAI Chat Completions API (Codex CLI，支持带前缀和不带前缀)
            .route("/chat/completions", post(handlers::handle_chat_completions))
            .route(
                "/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/v1/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/codex/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            // OpenAI Models API (Codex CLI reachability check)
            .route("/models", get(handlers::handle_models))
            .route("/v1/models", get(handlers::handle_models))
            // OpenAI Responses API (Codex CLI，支持带前缀和不带前缀)。GET 是 WebSocket
            // 握手：官方线路经代理时 Codex 用内置 openai，会先试 WebSocket。
            .route(
                "/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/v1/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            .route(
                "/codex/v1/responses",
                post(handlers::handle_responses).get(handlers::handle_responses_websocket),
            )
            // Grok Build uses the Responses protocol but has an independent
            // provider namespace and failover queue.
            .route(
                "/grokbuild/v1/responses",
                post(handlers::handle_grokbuild_responses),
            )
            // OpenAI Responses Compact API (Codex CLI 远程压缩，透传)
            .route(
                "/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/codex/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/grokbuild/v1/responses/compact",
                post(handlers::handle_grokbuild_responses_compact),
            )
            // Gemini API (支持带前缀和不带前缀)
            //
            // 用 `any(..)` 覆盖所有 HTTP 方法：除了 POST `:generateContent` /
            // `:streamGenerateContent` / `:countTokens` 之外，Gemini SDK / CLI 还会发
            // GET `/models`、GET `/models/<id>` 等只读端点。如果只挂 POST，这些 GET
            // 请求会在路由层 404，绕过本地代理的统计、整流和故障转移。
            .route(
                "/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/v1/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            .route(
                "/codex/v1/images/generations",
                post(handlers::handle_images_generations),
            )
            .route("/images/edits", post(handlers::handle_images_edits))
            .route("/v1/images/edits", post(handlers::handle_images_edits))
            .route("/v1/v1/images/edits", post(handlers::handle_images_edits))
            .route(
                "/codex/v1/images/edits",
                post(handlers::handle_images_edits),
            )
            .route("/v1beta/*path", any(handlers::handle_gemini))
            .route("/gemini/v1beta/*path", any(handlers::handle_gemini))
            // Gemini 的 GA 版本也叫 /v1，给原 SDK 留一条出口
            .route("/gemini/v1/*path", any(handlers::handle_gemini))
            // Request bodies are buffered whole; image-heavy Responses requests
            // are the largest legitimate callers, well inside this cap.
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
            // In Axum, `.layer()` wraps outer-last. Execution order is therefore:
            // reject_browser_origin_requests → require_local_proxy_auth → limit_concurrent_requests.
            .layer(middleware::from_fn(limit_concurrent_requests))
            .layer(middleware::from_fn_with_state(
                self.state.clone(),
                require_local_proxy_auth,
            ))
            // Browsers never carry the proxy token, but a page can still fire
            // credential-less requests at this port, so a browser-context
            // request is turned away before anything else sees it.
            .layer(middleware::from_fn(reject_browser_origin_requests))
            .with_state(self.state.clone())
    }

    /// 在不重启服务的情况下更新运行时配置
    pub async fn apply_runtime_config(&self, config: &ProxyConfig) {
        *self.state.config.write().await = config.clone();
    }

    /// 热更新熔断器配置
    ///
    /// 将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state.provider_router.update_all_configs(config).await;
    }

    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state
            .provider_router
            .update_app_configs(app_type, config)
            .await;
    }

    /// 重置指定 Provider 的熔断器
    pub async fn reset_provider_circuit_breaker(&self, provider_id: &str, app_type: &str) {
        self.state
            .provider_router
            .reset_provider_breaker(provider_id, app_type)
            .await;
    }

    /// 清除应用或单个供应商的内存熔断器状态
    // Adapted from farion1231/cc-switch bd3d3880 (MIT)
    pub async fn forget_circuit_breakers(&self, app_type: &str, provider_id: Option<&str>) {
        self.state
            .provider_router
            .forget(app_type, provider_id)
            .await;
    }

    #[cfg(test)]
    pub(crate) fn provider_router(&self) -> Arc<ProviderRouter> {
        self.state.provider_router.clone()
    }
}

/// Largest request body any proxy endpoint buffers.
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Requests being read or forwarded at once; a local flood gets 429 instead of
/// exhausting memory with large bodies.
const MAX_CONCURRENT_REQUESTS: usize = 128;

static REQUEST_PERMITS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

async fn limit_concurrent_requests(request: Request, next: Next) -> Response {
    // A body that announces itself as too large is refused before any of it is read.
    let declared_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared_length.is_some_and(|length| length > MAX_REQUEST_BODY_BYTES) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body exceeds the local Chimera++ proxy limit.",
        )
            .into_response();
    }
    let permits = REQUEST_PERMITS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS)))
        .clone();
    let Ok(_permit) = permits.try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many concurrent requests to the local Chimera++ proxy.",
        )
            .into_response();
    };
    // Enforce the byte cap on chunked / Content-Length-less bodies too, since
    // handlers take raw `Request` and bypass Axum's `DefaultBodyLimit`.
    let (parts, body) = request.into_parts();
    let limited = axum::body::Body::new(http_body_util::Limited::new(body, MAX_REQUEST_BODY_BYTES));
    next.run(Request::from_parts(parts, limited)).await
}

/// Endpoints and requests that need no credential: the liveness probe, the
/// Claude Desktop gateway (it checks its own token), and GET WebSocket
/// handshakes on Responses endpoints, which are only answered with 426 so the
/// client falls back to HTTP.
fn proxy_request_is_public(request: &Request) -> bool {
    let path = request.uri().path();
    let is_responses_ws_probe = request.method() == axum::http::Method::GET
        && matches!(
            path,
            "/responses" | "/v1/responses" | "/v1/v1/responses" | "/codex/v1/responses"
        )
        && request
            .headers()
            .get(header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    path == "/health" || path.starts_with("/claude-desktop/") || is_responses_ws_probe
}

/// Only callers that name the loopback interface and present the install's
/// proxy token are served. Without this any local process (or a page using DNS
/// rebinding) could spend the real provider credentials held in the database.
async fn require_local_proxy_auth(
    axum::extract::State(state): axum::extract::State<ProxyState>,
    request: Request,
    next: Next,
) -> Response {
    use super::local_auth::{authorize, host_is_loopback, proxy_token, ProxyAuth};

    let mut host_values = request.headers().get_all(header::HOST).iter();
    let first_host = match (host_values.next(), host_values.next()) {
        (Some(value), None) => value,
        _ => {
            return (
                StatusCode::MISDIRECTED_REQUEST,
                "The local Chimera++ proxy requires a single loopback Host header.",
            )
                .into_response();
        }
    };
    let Ok(host) = first_host.to_str() else {
        return (
            StatusCode::BAD_REQUEST,
            "The local Chimera++ proxy rejected a non-UTF-8 Host header.",
        )
            .into_response();
    };
    if !host_is_loopback(host) {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            "The local Chimera++ proxy only answers requests addressed to the loopback interface.",
        )
            .into_response();
    }
    if proxy_request_is_public(&request) {
        return next.run(request).await;
    }

    let legacy_accepted = super::local_auth::legacy_token_accepted(&state.db);
    match authorize(
        request.headers(),
        request.uri().query(),
        &proxy_token(),
        legacy_accepted,
    ) {
        ProxyAuth::Authorized => next.run(request).await,
        ProxyAuth::LegacyPlaceholder => {
            log::warn!(
                "[Proxy] 客户端仍在使用旧版代理占位符；重启该工具或重新开启代理接管后会换成新令牌"
            );
            next.run(request).await
        }
        ProxyAuth::Rejected => (
            StatusCode::UNAUTHORIZED,
            "Missing or invalid local proxy token. Re-enable proxy takeover in Chimera++ or restart the tool so it reads the updated token.",
        )
            .into_response(),
    }
}

/// Rejects any request carrying a browser `Origin` header before it reaches
/// a route handler. See the doc comment on the `.layer(...)` call site in
/// `build_router` for the full rationale — in short: no endpoint here
/// requires a credential from the caller, and `Origin` is the one signal
/// that reliably distinguishes "a web page's fetch/XHR" from every
/// legitimate caller of this local proxy.
async fn reject_browser_origin_requests(request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return (
            StatusCode::FORBIDDEN,
            "Cross-origin requests to the local Chimera++ proxy are not allowed.",
        )
            .into_response();
    }
    next.run(request).await
}

/// Windows 把一些端口段保留给 Hyper-V / WSL / Docker（`netsh` 可查），绑定这些
/// 端口时返回 WSAEACCES（10013）而不是"端口被占用"，系统英文错误看不出原因。
/// 端口已写进各工具的 live 配置，所以只提示用户换端口，不静默迁移。
fn describe_bind_error(port: u16, error: &std::io::Error, windows: bool) -> String {
    const WSAEACCES: i32 = 10013;
    if windows && error.raw_os_error() == Some(WSAEACCES) {
        return format!(
            "端口 {port} 位于 Windows 保留端口段（常见于 Hyper-V、WSL 或 Docker），或已被其他程序独占，无法监听。请在代理设置中换一个端口；可在命令行运行 netsh interface ipv4 show excludedportrange protocol=tcp 查看被保留的端口段（系统错误 10013）"
        );
    }
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_reserved_port_bind_error_is_explained_in_chinese() {
        let reserved = std::io::Error::from_raw_os_error(10013);
        let message = describe_bind_error(15721, &reserved, true);
        assert!(message.starts_with("端口 15721 位于 Windows 保留端口段"));
        assert!(message.contains("excludedportrange"));
        assert!(message.contains("10013"));

        // Other platforms and other errors keep the system text.
        assert_eq!(
            describe_bind_error(15721, &reserved, false),
            reserved.to_string()
        );
        let in_use = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        assert_eq!(
            describe_bind_error(15721, &in_use, true),
            in_use.to_string()
        );
    }

    #[tokio::test]
    async fn stop_timeout_retains_handle_and_later_stop_can_finish() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        *server.shutdown_tx.write().await = Some(shutdown_tx);
        *server.server_handle.write().await = Some(tokio::spawn(async move {
            let _ = shutdown_rx.await;
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }));

        let first = server
            .stop_with_timeout(std::time::Duration::from_millis(1))
            .await;
        assert!(matches!(first, Err(ProxyError::StopTimeout)));
        assert!(
            server.server_handle.read().await.is_some(),
            "timeout must retain the task handle"
        );

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        server
            .stop_with_timeout(std::time::Duration::from_millis(50))
            .await
            .expect("second stop should reap the same task");
        assert!(server.server_handle.read().await.is_none());
    }

    /// Codex's built-in openai provider opens Responses over WebSocket first;
    /// only a 426 handshake reply makes it fall back to HTTP immediately.
    #[tokio::test]
    async fn responses_websocket_handshake_is_answered_with_upgrade_required() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut router = server.build_router();
        for path in [
            "/responses",
            "/v1/responses",
            "/v1/v1/responses",
            "/codex/v1/responses",
        ] {
            let request = http::Request::builder()
                .method("GET")
                .uri(path)
                .header(http::header::HOST, "127.0.0.1:15721")
                .header(http::header::CONNECTION, "Upgrade")
                .header(http::header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(axum::body::Body::empty())
                .unwrap();
            let response = <Router as tower::Service<http::Request<axum::body::Body>>>::call(
                &mut router,
                request,
            )
            .await
            .unwrap();
            assert_eq!(
                response.status(),
                http::StatusCode::UPGRADE_REQUIRED,
                "{path}"
            );
        }
    }

    async fn call(
        router: &mut Router,
        request: http::Request<axum::body::Body>,
    ) -> http::Response<axum::body::Body> {
        <Router as tower::Service<http::Request<axum::body::Body>>>::call(router, request)
            .await
            .unwrap()
    }

    fn post_responses(builder: http::request::Builder) -> http::Request<axum::body::Body> {
        builder
            .method("POST")
            .uri("/v1/responses")
            .header(http::header::HOST, "127.0.0.1:15721")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap()
    }

    #[tokio::test]
    async fn proxy_endpoints_require_the_install_token() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut router = server.build_router();
        let token = crate::proxy::local_auth::proxy_token();

        let anonymous = call(&mut router, post_responses(http::Request::builder())).await;
        assert_eq!(anonymous.status(), http::StatusCode::UNAUTHORIZED);

        let wrong = call(
            &mut router,
            post_responses(
                http::Request::builder().header(http::header::AUTHORIZATION, "Bearer sk-not-ours"),
            ),
        )
        .await;
        assert_eq!(wrong.status(), http::StatusCode::UNAUTHORIZED);

        for header in ["authorization", "x-api-key", "x-goog-api-key"] {
            let value = if header == "authorization" {
                format!("Bearer {token}")
            } else {
                token.clone()
            };
            let allowed = call(
                &mut router,
                post_responses(http::Request::builder().header(header, value)),
            )
            .await;
            assert_ne!(allowed.status(), http::StatusCode::UNAUTHORIZED, "{header}");
        }

        // The status page is not public either.
        let status = http::Request::builder()
            .uri("/status")
            .header(http::header::HOST, "127.0.0.1:15721")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            call(&mut router, status).await.status(),
            http::StatusCode::UNAUTHORIZED
        );

        // Sending `Upgrade: websocket` on non-426 routes or POST requests must not bypass auth.
        for (method, path) in [
            ("POST", "/v1/messages"),
            ("POST", "/v1/responses"),
            ("POST", "/v1/chat/completions"),
            ("GET", "/status"),
            ("GET", "/v1/models"),
        ] {
            let bypass_attempt = http::Request::builder()
                .method(method)
                .uri(path)
                .header(http::header::HOST, "127.0.0.1:15721")
                .header(http::header::UPGRADE, "websocket")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            assert_eq!(
                call(&mut router, bypass_attempt).await.status(),
                http::StatusCode::UNAUTHORIZED,
                "{method} {path} with Upgrade: websocket must require auth"
            );
        }
    }

    #[tokio::test]
    async fn requests_addressed_to_another_host_name_are_refused() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut router = server.build_router();
        let token = crate::proxy::local_auth::proxy_token();

        // Missing Host header must fail closed.
        let missing_host = http::Request::builder()
            .uri("/health")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            call(&mut router, missing_host).await.status(),
            http::StatusCode::MISDIRECTED_REQUEST
        );

        // Duplicate Host headers must fail closed.
        let duplicate_host = http::Request::builder()
            .uri("/health")
            .header(http::header::HOST, "127.0.0.1:15721")
            .header(http::header::HOST, "attacker.example:15721")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            call(&mut router, duplicate_host).await.status(),
            http::StatusCode::MISDIRECTED_REQUEST
        );

        // Non-UTF-8 Host header must fail closed.
        let bad_utf8_host = http::Request::builder()
            .uri("/health")
            .header(
                http::header::HOST,
                http::HeaderValue::from_bytes(b"127.0.0.1:\xff").unwrap(),
            )
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            call(&mut router, bad_utf8_host).await.status(),
            http::StatusCode::BAD_REQUEST
        );

        // DNS rebinding: the page's own host name resolves to 127.0.0.1.
        for path in ["/health", "/v1/models"] {
            let rebinding = http::Request::builder()
                .uri(path)
                .header(http::header::HOST, "attacker.example:15721")
                .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(
                call(&mut router, rebinding).await.status(),
                http::StatusCode::MISDIRECTED_REQUEST,
                "{path}"
            );
        }
        let local = http::Request::builder()
            .uri("/health")
            .header(http::header::HOST, "127.0.0.1:15721")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            call(&mut router, local).await.status(),
            http::StatusCode::OK
        );
    }

    #[tokio::test]
    async fn oversized_request_bodies_are_refused_before_buffering() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut router = server.build_router();
        let token = crate::proxy::local_auth::proxy_token();
        let body = vec![b' '; MAX_REQUEST_BODY_BYTES + 1];
        let request = http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header(http::header::HOST, "127.0.0.1:15721")
            .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(http::header::CONTENT_LENGTH, body.len())
            .body(axum::body::Body::from(body))
            .unwrap();
        assert_eq!(
            call(&mut router, request).await.status(),
            http::StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn health_endpoint_rejects_requests_carrying_an_origin_header() {
        let db = Arc::new(Database::memory().expect("init db"));
        let server = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut router = server.build_router();

        let browser_request = http::Request::builder()
            .method("GET")
            .uri("/health")
            .header(http::header::HOST, "127.0.0.1:15721")
            .header(http::header::ORIGIN, "https://evil.example")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = <Router as tower::Service<http::Request<axum::body::Body>>>::call(
            &mut router,
            browser_request,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);

        let cli_request = http::Request::builder()
            .method("GET")
            .uri("/health")
            .header(http::header::HOST, "127.0.0.1:15721")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = <Router as tower::Service<http::Request<axum::body::Body>>>::call(
            &mut router,
            cli_request,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
    }

    // Adapted from farion1231/cc-switch 52752710 (MIT)
    #[test]
    fn listen_address_accepts_bare_and_bracketed_ipv6() {
        for (input, expected) in [
            ("127.0.0.1", "127.0.0.1:15721"),
            ("0.0.0.0", "0.0.0.0:15721"),
            ("::1", "[::1]:15721"),
            ("[::1]", "[::1]:15721"),
            ("::", "[::]:15721"),
            (" ::1 ", "[::1]:15721"),
            ("localhost", "127.0.0.1:15721"),
        ] {
            let addr = listen_socket_addr(input, 15721).expect(input);
            assert_eq!(addr.to_string(), expected, "{input}");
        }
        for input in ["", "not-an-ip", "[::1", "::1:15721", "999.0.0.1"] {
            assert!(listen_socket_addr(input, 15721).is_err(), "{input}");
        }
    }

    /// Bind and connect can have different permissions. In the blocked
    /// Windows case require an explicit failure before publication.
    #[tokio::test]
    async fn proxy_starts_on_ipv6_loopback() {
        let Ok(control) = std::net::TcpListener::bind("[::1]:0") else {
            return;
        };
        let denied = cfg!(windows)
            && std::net::TcpStream::connect_timeout(
                &control.local_addr().unwrap(),
                std::time::Duration::from_secs(2),
            )
            .is_err_and(|err| err.raw_os_error() == Some(10013));
        drop(control);
        let db = Arc::new(Database::memory().expect("memory database"));
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_address: "::1".to_string(),
                listen_port: 0,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        let start = proxy.start().await;
        if denied {
            let err = start.unwrap_err();
            assert!(matches!(err, ProxyError::BindFailed(_)));
            let reason = err.to_string();
            assert!(
                reason.contains("IPv6") && reason.contains("10013") && reason.contains("127.0.0.1"),
                "{reason}"
            );
            assert!(!proxy.get_status().await.running);
            return;
        }
        let info = start.expect("start proxy on ::1");
        assert_ne!(info.port, 0);
        assert!(
            active_proxy_listeners()
                .iter()
                .any(|(addr, port)| addr == "::1" && *port == info.port),
            "running IPv6 proxy listener should be registered"
        );
        std::net::TcpStream::connect(("::1", info.port)).expect("connect to [::1]");
        proxy.stop().await.expect("stop test proxy");
        assert!(
            !active_proxy_listeners()
                .iter()
                .any(|(addr, port)| addr == "::1" && *port == info.port),
            "stopped IPv6 proxy listener should be unregistered"
        );
    }

    #[tokio::test]
    async fn proxy_registers_and_unregisters_custom_port_listener_for_ssrf_guard() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_address: "localhost".to_string(),
                listen_port: 0,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.expect("start proxy on custom port");
        assert_ne!(info.port, 0);
        assert_ne!(info.port, ProxyConfig::default().listen_port);
        assert!(
            active_proxy_listeners()
                .iter()
                .any(|(addr, port)| addr == "127.0.0.1" && *port == info.port),
            "custom proxy listener should register its resolved IP and bound port"
        );
        proxy.stop().await.expect("stop custom proxy");
        assert!(
            !active_proxy_listeners()
                .iter()
                .any(|(addr, port)| addr == "127.0.0.1" && *port == info.port),
            "custom proxy listener should unregister once stopped"
        );
    }
}
