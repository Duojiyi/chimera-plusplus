use rquickjs::{Context, Function, Runtime};
use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};
use url::{Host, Url};

use crate::error::AppError;
#[cfg(test)]
pub(crate) use crate::proxy::server::register_active_proxy_listener;

/// 获取当前活跃的本地代理监听地址列表（并默认包含本应用内置默认代理端口 15721）。
// Adapted from farion1231/cc-switch dce5608b (MIT)
fn monitored_proxy_listeners() -> Vec<(String, u16)> {
    let mut listeners = crate::proxy::server::active_proxy_listeners();
    let default_port = crate::proxy::ProxyConfig::default().listen_port;
    if default_port != 0 {
        for addr in ["127.0.0.1", "::1"] {
            if !listeners.iter().any(|(existing_addr, existing_port)| {
                existing_addr == addr && *existing_port == default_port
            }) {
                listeners.push((addr.to_string(), default_port));
            }
        }
    }
    listeners
}

/// 抽取 IPv6 地址里嵌入的 IPv4（含 IPv4-mapped `::ffff:a.b.c.d`、IPv4-compatible `::a.b.c.d`、
/// SIIT `::ffff:0:a.b.c.d` 与 NAT64 `64:ff9b::a.b.c.d`）。
fn embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = ip.segments();
    // IPv4-compatible (::a.b.c.d), excluding :: and ::1
    if s[0] == 0
        && s[1] == 0
        && s[2] == 0
        && s[3] == 0
        && s[4] == 0
        && s[5] == 0
        && (s[6] != 0 || s[7] > 1)
    {
        return Some(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    // SIIT (::ffff:0:a.b.c.d)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0 {
        return Some(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    // NAT64 well-known prefix (64:ff9b::/96)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return Some(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    None
}

fn is_listener_address(target: IpAddr, listener: IpAddr) -> bool {
    fn normalize(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => embedded_ipv4(v6).map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
            ip => ip,
        }
    }
    let target = normalize(target);
    let listener = normalize(listener);
    if target == listener {
        return true;
    }
    target.is_unspecified() && listener.is_loopback() && target.is_ipv4() == listener.is_ipv4()
}

/// 拒绝用量脚本把 HTTP 请求打回 Chimera++ 自身的本地代理端口，避免自转发循环或消耗其他供应商额度。
// Adapted from farion1231/cc-switch dce5608b, cd9c7210 (MIT)
async fn reject_self_forwarding(
    target: &str,
    listen_address: &str,
    listen_port: u16,
) -> Result<(), AppError> {
    if listen_port == 0 {
        return Ok(());
    }
    let Ok(url) = Url::parse(target) else {
        return Ok(());
    };
    if url.port_or_known_default() != Some(listen_port) {
        return Ok(());
    }
    let Ok(listener) = listen_address.trim_matches(['[', ']']).parse::<IpAddr>() else {
        return Ok(());
    };
    let targets_listener = match url.host() {
        Some(Host::Ipv4(ip)) => is_listener_address(ip.into(), listener),
        Some(Host::Ipv6(ip)) => is_listener_address(ip.into(), listener),
        Some(Host::Domain(host)) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host == "localhost" || host.ends_with(".localhost") {
                is_listener_address(Ipv4Addr::LOCALHOST.into(), listener)
                    || is_listener_address(Ipv6Addr::LOCALHOST.into(), listener)
            } else {
                tokio::net::lookup_host((host.as_str(), listen_port))
                    .await
                    .is_ok_and(|mut addresses| {
                        addresses.any(|address| is_listener_address(address.ip(), listener))
                    })
            }
        }
        None => false,
    };
    if targets_listener {
        return Err(AppError::localized(
            "usage_script.self_forwarding_blocked",
            "请求地址不能指向本应用自身的本地代理端口",
            "Request URL cannot target Chimera++'s own local proxy listener",
        ));
    }
    Ok(())
}

/// Cap on JS heap usage for a usage script's `Runtime`. These scripts come
/// from user-imported deep links (`usageScript`) and can run unattended on
/// an `usageAutoInterval` timer — nothing upstream of this module bounds
/// what the script itself allocates.
const USAGE_SCRIPT_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// HTTP bodies are collected before the JS sandbox exists. Bound success and
/// error responses, including chunked bodies, independently of the JS heap cap.
const MAX_USAGE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Wall-clock budget for one `ctx.eval` call. `execute_usage_script`'s
/// `timeout_secs` only bounds the HTTP request the script issues
/// (`send_http_request`) — JS evaluation itself had no bound at all, so a
/// script containing e.g. `while (true) {}` (or an accidental infinite loop
/// in otherwise-legitimate extractor logic) permanently parks whichever
/// tokio worker/blocking thread runs it.
const USAGE_SCRIPT_EVAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Applies the memory and wall-clock bounds above to a freshly-created
/// `Runtime`, before any untrusted script code is evaluated on it. QuickJS
/// enforces the memory limit itself (allocations past it fail); the
/// interrupt handler is polled periodically by the engine during execution
/// and aborts evaluation once the deadline captured at call time has passed.
fn configure_usage_script_runtime_limits(runtime: &Runtime) {
    configure_runtime_limits_with(
        runtime,
        USAGE_SCRIPT_MEMORY_LIMIT_BYTES,
        USAGE_SCRIPT_EVAL_TIMEOUT,
    )
}

/// Parameterized form so tests can exercise the sandbox mechanisms with a
/// short deadline instead of waiting out the production timeout.
fn configure_runtime_limits_with(runtime: &Runtime, memory_limit: usize, timeout: Duration) {
    runtime.set_memory_limit(memory_limit);
    let deadline = Instant::now() + timeout;
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
}

/// 执行用量查询脚本
pub async fn execute_usage_script(
    script_code: &str,
    api_key: &str,
    base_url: &str,
    timeout_secs: u64,
    access_token: Option<&str>,
    user_id: Option<&str>,
    template_type: Option<&str>,
) -> Result<Value, AppError> {
    // 检测是否为自定义模板模式
    // 优先使用前端传递的 template_type
    let is_custom_template = template_type.map(|t| t == "custom").unwrap_or(false);

    // 1. 替换模板变量，避免泄露敏感信息
    let script_with_vars =
        build_script_with_vars(script_code, api_key, base_url, access_token, user_id);

    // 2. 验证 base_url 的安全性（仅当提供了 base_url 时）
    // 自定义模板模式下，用户可能不使用模板变量，而是直接在脚本中写完整 URL
    if should_validate_base_url(base_url, is_custom_template) {
        validate_base_url(base_url)?;
    }

    // 3. 在阻塞线程池中提取 request 配置（避免慢/死循环脚本阻塞 Tokio 异步工作线程）
    let script_for_request = script_with_vars.clone();
    let request_config = tokio::task::spawn_blocking(move || {
        let runtime = Runtime::new().map_err(|e| {
            AppError::localized(
                "usage_script.runtime_create_failed",
                format!("创建 JS 运行时失败: {e}"),
                format!("Failed to create JS runtime: {e}"),
            )
        })?;
        configure_usage_script_runtime_limits(&runtime);
        let context = Context::full(&runtime).map_err(|e| {
            AppError::localized(
                "usage_script.context_create_failed",
                format!("创建 JS 上下文失败: {e}"),
                format!("Failed to create JS context: {e}"),
            )
        })?;

        context.with(|ctx| {
            // 执行用户代码，获取配置对象
            let config: rquickjs::Object = ctx.eval(script_for_request).map_err(|e| {
                AppError::localized(
                    "usage_script.config_parse_failed",
                    format!("解析配置失败: {e}"),
                    format!("Failed to parse config: {e}"),
                )
            })?;

            // 提取 request 配置
            let request: rquickjs::Object = config.get("request").map_err(|e| {
                AppError::localized(
                    "usage_script.request_missing",
                    format!("缺少 request 配置: {e}"),
                    format!("Missing request config: {e}"),
                )
            })?;

            // 将 request 转换为 JSON 字符串
            let request_json: String = ctx
                .json_stringify(request)
                .map_err(|e| {
                    AppError::localized(
                        "usage_script.request_serialize_failed",
                        format!("序列化 request 失败: {e}"),
                        format!("Failed to serialize request: {e}"),
                    )
                })?
                .ok_or_else(|| {
                    AppError::localized(
                        "usage_script.serialize_none",
                        "序列化返回 None",
                        "Serialization returned None",
                    )
                })?
                .get()
                .map_err(|e| {
                    AppError::localized(
                        "usage_script.get_string_failed",
                        format!("获取字符串失败: {e}"),
                        format!("Failed to get string: {e}"),
                    )
                })?;

            Ok::<_, AppError>(request_json)
        })
    })
    .await
    .map_err(|e| {
        AppError::localized(
            "usage_script.worker_failed",
            format!("执行 JS 任务失败: {e}"),
            format!("JS worker task failed: {e}"),
        )
    })??;

    // 4. 解析 request 配置
    let request: RequestConfig = serde_json::from_str(&request_config).map_err(|e| {
        AppError::localized(
            "usage_script.request_format_invalid",
            format!("request 配置格式错误: {e}"),
            format!("Invalid request config format: {e}"),
        )
    })?;

    // 5. 验证请求 URL（HTTPS 强制 + 同源检查）
    validate_request_url(&request.url, base_url, is_custom_template)?;

    // 6. 发送 HTTP 请求
    let response_data = send_http_request(&request, timeout_secs).await?;

    // 7. 在阻塞线程池中执行 extractor（避免慢/死循环脚本阻塞 Tokio 异步工作线程）
    let result: Value = tokio::task::spawn_blocking(move || {
        let runtime = Runtime::new().map_err(|e| {
            AppError::localized(
                "usage_script.runtime_create_failed",
                format!("创建 JS 运行时失败: {e}"),
                format!("Failed to create JS runtime: {e}"),
            )
        })?;
        configure_usage_script_runtime_limits(&runtime);
        let context = Context::full(&runtime).map_err(|e| {
            AppError::localized(
                "usage_script.context_create_failed",
                format!("创建 JS 上下文失败: {e}"),
                format!("Failed to create JS context: {e}"),
            )
        })?;

        context.with(|ctx| {
            // 重新 eval 获取配置对象
            let config: rquickjs::Object = ctx.eval(script_with_vars).map_err(|e| {
                AppError::localized(
                    "usage_script.config_reparse_failed",
                    format!("重新解析配置失败: {e}"),
                    format!("Failed to re-parse config: {e}"),
                )
            })?;

            // 提取 extractor 函数
            let extractor: Function = config.get("extractor").map_err(|e| {
                AppError::localized(
                    "usage_script.extractor_missing",
                    format!("缺少 extractor 函数: {e}"),
                    format!("Missing extractor function: {e}"),
                )
            })?;

            // 将响应数据转换为 JS 值
            let response_js: rquickjs::Value =
                ctx.json_parse(response_data.as_str()).map_err(|e| {
                    AppError::localized(
                        "usage_script.response_parse_failed",
                        format!("解析响应 JSON 失败: {e}"),
                        format!("Failed to parse response JSON: {e}"),
                    )
                })?;

            // 调用 extractor(response)
            let result_js: rquickjs::Value = extractor.call((response_js,)).map_err(|e| {
                AppError::localized(
                    "usage_script.extractor_exec_failed",
                    format!("执行 extractor 失败: {e}"),
                    format!("Failed to execute extractor: {e}"),
                )
            })?;

            // 转换为 JSON 字符串
            let result_json: String = ctx
                .json_stringify(result_js)
                .map_err(|e| {
                    AppError::localized(
                        "usage_script.result_serialize_failed",
                        format!("序列化结果失败: {e}"),
                        format!("Failed to serialize result: {e}"),
                    )
                })?
                .ok_or_else(|| {
                    AppError::localized(
                        "usage_script.serialize_none",
                        "序列化返回 None",
                        "Serialization returned None",
                    )
                })?
                .get()
                .map_err(|e| {
                    AppError::localized(
                        "usage_script.get_string_failed",
                        format!("获取字符串失败: {e}"),
                        format!("Failed to get string: {e}"),
                    )
                })?;

            // 解析为 serde_json::Value
            serde_json::from_str(&result_json).map_err(|e| {
                AppError::localized(
                    "usage_script.json_parse_failed",
                    format!("JSON 解析失败: {e}"),
                    format!("JSON parse failed: {e}"),
                )
            })
        })
    })
    .await
    .map_err(|e| {
        AppError::localized(
            "usage_script.worker_failed",
            format!("执行 JS 任务失败: {e}"),
            format!("JS worker task failed: {e}"),
        )
    })??;

    // 8. 验证返回值格式
    validate_result(&result)?;

    Ok(result)
}

/// 请求配置结构
#[derive(Debug, serde::Deserialize)]
struct RequestConfig {
    url: String,
    method: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body: Option<String>,
}

/// 发送 HTTP 请求
async fn send_http_request(config: &RequestConfig, timeout_secs: u64) -> Result<String, AppError> {
    // 禁止用量脚本访问本应用自身的本地代理监听端口，防止回打消耗其他供应商额度或触发自转发
    // Adapted from farion1231/cc-switch dce5608b (MIT)
    for (listen_address, listen_port) in monitored_proxy_listeners() {
        reject_self_forwarding(&config.url, &listen_address, listen_port).await?;
    }

    // Retain the configured proxy, but never redirect credentials (including
    // custom headers such as x-api-key) past the validated initial endpoint.
    let client = crate::proxy::http_client::get_for_auth_probe().map_err(|error| {
        AppError::localized(
            "usage_script.client_create_failed",
            format!("创建安全 HTTP 客户端失败: {error}"),
            format!("Failed to create secure HTTP client: {error}"),
        )
    })?;
    // 约束超时范围，防止异常配置导致长时间阻塞（最小 2 秒，最大 30 秒）
    let request_timeout = std::time::Duration::from_secs(timeout_secs.clamp(2, 30));

    // 严格校验 HTTP 方法，非法值不回退为 GET
    let method: reqwest::Method = config.method.parse().map_err(|_| {
        AppError::localized(
            "usage_script.invalid_http_method",
            format!("不支持的 HTTP 方法: {}", config.method),
            format!("Unsupported HTTP method: {}", config.method),
        )
    })?;

    let mut req = client
        .request(method.clone(), &config.url)
        .timeout(request_timeout);

    // 添加请求头
    for (k, v) in &config.headers {
        req = req.header(k, v);
    }

    // 添加请求体
    if let Some(body) = &config.body {
        req = req.body(body.clone());
    }

    // 发送请求
    let resp = req.send().await.map_err(|e| {
        let safe_err = e.without_url();
        AppError::localized(
            "usage_script.request_failed",
            format!("请求失败: {safe_err}"),
            format!("Request failed: {safe_err}"),
        )
    })?;

    let status = resp.status();
    if status.is_redirection() {
        return Err(AppError::localized(
            "usage_script.redirect_refused",
            format!("HTTP {status}：为保护凭据，用量查询不跟随重定向，请填写最终接口地址"),
            format!("HTTP {status}: usage queries do not follow redirects; configure the final endpoint"),
        ));
    }
    let text = crate::services::model_fetch::read_response_text_limited(
        resp,
        MAX_USAGE_RESPONSE_BYTES,
        "usage response",
    )
    .await
    .map_err(|error| {
        AppError::localized(
            "usage_script.read_response_failed",
            format!("读取用量响应失败（最大 1 MiB）: {error}"),
            format!("Failed to read usage response (maximum 1 MiB): {error}"),
        )
    })?;

    if !status.is_success() {
        let preview = if text.len() > 200 {
            let mut safe_cut = 200usize;
            while !text.is_char_boundary(safe_cut) {
                safe_cut = safe_cut.saturating_sub(1);
            }
            format!("{}...", &text[..safe_cut])
        } else {
            text.clone()
        };
        return Err(AppError::localized(
            "usage_script.http_error",
            format!("HTTP {status} : {preview}"),
            format!("HTTP {status} : {preview}"),
        ));
    }

    Ok(text)
}

/// 验证脚本返回值（支持单对象或数组）
fn validate_result(result: &Value) -> Result<(), AppError> {
    // 如果是数组，验证每个元素
    if let Some(arr) = result.as_array() {
        if arr.is_empty() {
            return Err(AppError::localized(
                "usage_script.empty_array",
                "脚本返回的数组不能为空",
                "Script returned empty array",
            ));
        }
        for (idx, item) in arr.iter().enumerate() {
            validate_single_usage(item).map_err(|e| {
                AppError::localized(
                    "usage_script.array_validation_failed",
                    format!("数组索引[{idx}]验证失败: {e}"),
                    format!("Validation failed at index [{idx}]: {e}"),
                )
            })?;
        }
        return Ok(());
    }

    // 如果是单对象，直接验证（向后兼容）
    validate_single_usage(result)
}

/// 验证单个用量数据对象
fn validate_single_usage(result: &Value) -> Result<(), AppError> {
    let obj = result.as_object().ok_or_else(|| {
        AppError::localized(
            "usage_script.must_return_object",
            "脚本必须返回对象或对象数组",
            "Script must return object or array of objects",
        )
    })?;

    // 所有字段均为可选，只进行类型检查
    if obj.contains_key("isValid")
        && !result["isValid"].is_null()
        && !result["isValid"].is_boolean()
    {
        return Err(AppError::localized(
            "usage_script.isvalid_type_error",
            "isValid 必须是布尔值或 null",
            "isValid must be boolean or null",
        ));
    }
    if obj.contains_key("invalidMessage")
        && !result["invalidMessage"].is_null()
        && !result["invalidMessage"].is_string()
    {
        return Err(AppError::localized(
            "usage_script.invalidmessage_type_error",
            "invalidMessage 必须是字符串或 null",
            "invalidMessage must be string or null",
        ));
    }
    if obj.contains_key("remaining")
        && !result["remaining"].is_null()
        && !result["remaining"].is_number()
    {
        return Err(AppError::localized(
            "usage_script.remaining_type_error",
            "remaining 必须是数字或 null",
            "remaining must be number or null",
        ));
    }
    if obj.contains_key("unit") && !result["unit"].is_null() && !result["unit"].is_string() {
        return Err(AppError::localized(
            "usage_script.unit_type_error",
            "unit 必须是字符串或 null",
            "unit must be string or null",
        ));
    }
    if obj.contains_key("total") && !result["total"].is_null() && !result["total"].is_number() {
        return Err(AppError::localized(
            "usage_script.total_type_error",
            "total 必须是数字或 null",
            "total must be number or null",
        ));
    }
    if obj.contains_key("used") && !result["used"].is_null() && !result["used"].is_number() {
        return Err(AppError::localized(
            "usage_script.used_type_error",
            "used 必须是数字或 null",
            "used must be number or null",
        ));
    }
    if obj.contains_key("planName")
        && !result["planName"].is_null()
        && !result["planName"].is_string()
    {
        return Err(AppError::localized(
            "usage_script.planname_type_error",
            "planName 必须是字符串或 null",
            "planName must be string or null",
        ));
    }
    if obj.contains_key("extra") && !result["extra"].is_null() && !result["extra"].is_string() {
        return Err(AppError::localized(
            "usage_script.extra_type_error",
            "extra 必须是字符串或 null",
            "extra must be string or null",
        ));
    }

    Ok(())
}

/// Escape a value for the inside of a JavaScript string literal (single,
/// double or template quotes), so a key or URL that contains quotes,
/// backslashes, newlines, NUL or `${` cannot end the literal and run as code.
// Adapted from farion1231/cc-switch dce5608b (MIT)
fn escape_js_string_content(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\'' => escaped.push_str("\\'"),
            '`' => escaped.push_str("\\`"),
            '$' => escaped.push_str("\\$"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\0' => escaped.push_str("\\u0000"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// 构建替换变量后的脚本（单遍扫描 + JS 字符串转义），保持与旧版脚本的兼容性，
/// 同时防止字符串逃逸与跨变量占位符二次展开。
// Adapted from farion1231/cc-switch dce5608b (MIT)
fn build_script_with_vars(
    script_code: &str,
    api_key: &str,
    base_url: &str,
    access_token: Option<&str>,
    user_id: Option<&str>,
) -> String {
    let escaped_api_key = escape_js_string_content(api_key);
    let escaped_base_url = escape_js_string_content(base_url);
    let escaped_access_token = access_token.map(escape_js_string_content);
    let escaped_user_id = user_id.map(escape_js_string_content);

    let mut out = String::with_capacity(script_code.len());
    let mut rest = script_code;
    while let Some(idx) = rest.find("{{") {
        out.push_str(&rest[..idx]);
        rest = &rest[idx..];
        if let Some(after) = rest.strip_prefix("{{apiKey}}") {
            out.push_str(&escaped_api_key);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{{baseUrl}}") {
            out.push_str(&escaped_base_url);
            rest = after;
        } else if let (Some(token), Some(after)) = (
            escaped_access_token.as_deref(),
            rest.strip_prefix("{{accessToken}}"),
        ) {
            out.push_str(token);
            rest = after;
        } else if let (Some(uid), Some(after)) =
            (escaped_user_id.as_deref(), rest.strip_prefix("{{userId}}"))
        {
            out.push_str(uid);
            rest = after;
        } else {
            out.push_str("{{");
            rest = &rest[2..];
        }
    }
    out.push_str(rest);
    out
}

/// 验证 base_url 的基本安全性
fn validate_base_url(base_url: &str) -> Result<(), AppError> {
    if base_url.is_empty() {
        return Err(AppError::localized(
            "usage_script.base_url_empty",
            "base_url 不能为空",
            "base_url cannot be empty",
        ));
    }

    // 解析 URL
    let parsed_url = Url::parse(base_url).map_err(|e| {
        AppError::localized(
            "usage_script.base_url_invalid",
            format!("无效的 base_url: {e}"),
            format!("Invalid base_url: {e}"),
        )
    })?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(AppError::localized(
            "usage_script.base_url_scheme_invalid",
            format!("base_url 仅支持 HTTP/HTTPS 协议: {}", parsed_url.scheme()),
            format!("base_url must use HTTP or HTTPS: {}", parsed_url.scheme()),
        ));
    }

    let is_loopback = is_loopback_host(&parsed_url);

    // 必须是 HTTPS（允许 localhost 用于开发）
    if parsed_url.scheme() != "https" && !is_loopback {
        return Err(AppError::localized(
            "usage_script.base_url_https_required",
            "base_url 必须使用 HTTPS 协议（localhost 除外）",
            "base_url must use HTTPS (localhost allowed)",
        ));
    }

    // 检查主机名格式有效性
    let hostname = parsed_url.host_str().ok_or_else(|| {
        AppError::localized(
            "usage_script.base_url_hostname_missing",
            "base_url 必须包含有效的主机名",
            "base_url must include a valid hostname",
        )
    })?;

    // 基本的主机名格式检查
    if hostname.is_empty() {
        return Err(AppError::localized(
            "usage_script.base_url_hostname_empty",
            "base_url 主机名不能为空",
            "base_url hostname cannot be empty",
        ));
    }

    Ok(())
}

fn should_validate_base_url(base_url: &str, is_custom_template: bool) -> bool {
    !base_url.is_empty() && !is_custom_template
}

/// 验证请求 URL 是否安全（HTTPS 强制 + 同源检查）
fn validate_request_url(
    request_url: &str,
    base_url: &str,
    is_custom_template: bool,
) -> Result<(), AppError> {
    // 解析请求 URL
    let parsed_request = Url::parse(request_url).map_err(|e| {
        AppError::localized(
            "usage_script.request_url_invalid",
            format!("无效的请求 URL: {e}"),
            format!("Invalid request URL: {e}"),
        )
    })?;

    if !matches!(parsed_request.scheme(), "http" | "https") {
        return Err(AppError::localized(
            "usage_script.request_scheme_invalid",
            format!(
                "请求 URL 仅支持 HTTP/HTTPS 协议: {}",
                parsed_request.scheme()
            ),
            format!(
                "Request URL must use HTTP or HTTPS: {}",
                parsed_request.scheme()
            ),
        ));
    }

    let is_request_loopback = is_loopback_host(&parsed_request);

    // 必须使用 HTTPS（允许 localhost 用于开发）
    // 自定义模板模式下，允许用户自行决定是否使用 HTTP（用户需自行承担安全风险）
    if !is_custom_template && parsed_request.scheme() != "https" && !is_request_loopback {
        return Err(AppError::localized(
            "usage_script.request_https_required",
            "请求 URL 必须使用 HTTPS 协议（localhost 除外）",
            "Request URL must use HTTPS (localhost allowed)",
        ));
    }

    // 如果提供了 base_url（非空），则进行同源检查
    // 🔧 自定义模板模式下，用户可以自由访问任意 HTTPS 域名，跳过同源检查
    if !base_url.is_empty() && !is_custom_template {
        // 解析 base URL
        let parsed_base = Url::parse(base_url).map_err(|e| {
            AppError::localized(
                "usage_script.base_url_invalid",
                format!("无效的 base_url: {e}"),
                format!("Invalid base_url: {e}"),
            )
        })?;

        // 核心安全检查：必须与 base_url 同源（相同协议、域名和端口）
        if parsed_request.scheme() != parsed_base.scheme() {
            return Err(AppError::localized(
                "usage_script.request_scheme_mismatch",
                format!(
                    "请求协议 {} 与 base_url 协议 {} 不匹配（必须是同源请求）",
                    parsed_request.scheme(),
                    parsed_base.scheme()
                ),
                format!(
                    "Request scheme {} must match base_url scheme {} (same-origin required)",
                    parsed_request.scheme(),
                    parsed_base.scheme()
                ),
            ));
        }

        if parsed_request.host_str() != parsed_base.host_str() {
            return Err(AppError::localized(
                "usage_script.request_host_mismatch",
                format!(
                    "请求域名 {} 与 base_url 域名 {} 不匹配（必须是同源请求）",
                    parsed_request.host_str().unwrap_or("unknown"),
                    parsed_base.host_str().unwrap_or("unknown")
                ),
                format!(
                    "Request host {} must match base_url host {} (same-origin required)",
                    parsed_request.host_str().unwrap_or("unknown"),
                    parsed_base.host_str().unwrap_or("unknown")
                ),
            ));
        }

        // 检查端口是否匹配（考虑默认端口）
        // 使用 port_or_known_default() 会自动处理默认端口（http->80, https->443）
        match (
            parsed_request.port_or_known_default(),
            parsed_base.port_or_known_default(),
        ) {
            (Some(request_port), Some(base_port)) if request_port == base_port => {
                // 端口匹配，继续执行
            }
            (Some(request_port), Some(base_port)) => {
                return Err(AppError::localized(
                    "usage_script.request_port_mismatch",
                    format!("请求端口 {request_port} 必须与 base_url 端口 {base_port} 匹配"),
                    format!("Request port {request_port} must match base_url port {base_port}"),
                ));
            }
            _ => {
                // 理论上不会发生，因为 port_or_known_default() 应该总是返回 Some
                return Err(AppError::localized(
                    "usage_script.request_port_unknown",
                    "无法确定端口号",
                    "Unable to determine port number",
                ));
            }
        }
    }

    Ok(())
}

/// 判断 URL 是否指向本机（localhost / loopback，含 IPv4 映射的 IPv6 回环地址）
// Adapted from farion1231/cc-switch dce5608b (MIT)
fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => {
            let trimmed = d.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
                || trimmed.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback() || embedded_ipv4(ip).is_some_and(|v4| v4.is_loopback())
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substituted_values_cannot_leave_their_string_literal() {
        let hostile = "k\"; globalThis.pwned = 1; //'`${x}\\\n";
        let script = build_script_with_vars(
            r#"const key = "{{apiKey}}"; const url = '{{baseUrl}}'; const t = `{{accessToken}}`;"#,
            hostile,
            "https://api.example.com/a'b",
            Some("tok\"en"),
            None,
        );
        assert!(
            script.contains(r#"const key = "k\"; globalThis.pwned = 1; //\'\`\${x}\\\n";"#),
            "{script}"
        );
        assert!(script.contains(r"https://api.example.com/a\'b"));
        assert!(script.contains(r#"tok\"en"#));
        // Ordinary keys are untouched.
        let plain = build_script_with_vars("\"{{apiKey}}\"", "sk-abc_123", "", None, None);
        assert_eq!(plain, "\"sk-abc_123\"");
    }

    async fn serve_usage_router(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (url, server)
    }

    #[tokio::test]
    async fn usage_requests_never_redirect_custom_credentials() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        const KEY: &str = "audit-dummy-usage-key";
        for status in [301, 302, 303, 307, 308] {
            let destination_hits = Arc::new(AtomicUsize::new(0));
            let hits = destination_hits.clone();
            let (destination, destination_server) =
                serve_usage_router(axum::Router::new().fallback(move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "unexpected destination"
                    }
                }))
                .await;
            let origin_hits = Arc::new(AtomicUsize::new(0));
            let hits = origin_hits.clone();
            let (origin, origin_server) = serve_usage_router(axum::Router::new().fallback(
                move |headers: axum::http::HeaderMap| {
                    let hits = hits.clone();
                    let destination = destination.clone();
                    async move {
                        if headers.get("x-api-key").and_then(|v| v.to_str().ok()) == Some(KEY) {
                            hits.fetch_add(1, Ordering::SeqCst);
                        }
                        (
                            reqwest::StatusCode::from_u16(status).unwrap(),
                            [(axum::http::header::LOCATION, destination)],
                            "redirect",
                        )
                    }
                },
            ))
            .await;
            let request = RequestConfig {
                url: format!("{origin}/usage"),
                method: "GET".into(),
                headers: HashMap::from([("x-api-key".into(), KEY.into())]),
                body: None,
            };
            validate_request_url(&request.url, &origin, false).unwrap();
            let result = send_http_request(&request, 3).await;
            origin_server.abort();
            destination_server.abort();
            let error = result.unwrap_err();
            assert!(matches!(
                error,
                AppError::Localized {
                    key: "usage_script.redirect_refused",
                    ..
                }
            ));
            assert_eq!(origin_hits.load(Ordering::SeqCst), 1);
            assert_eq!(destination_hits.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn usage_response_limit_covers_declared_and_chunked_success_and_error_bodies() {
        for status in [reqwest::StatusCode::OK, reqwest::StatusCode::BAD_GATEWAY] {
            for chunked in [false, true] {
                let (url, server) =
                    serve_usage_router(axum::Router::new().fallback(move || async move {
                        let body = if chunked {
                            axum::body::Body::from_stream(futures::stream::iter((0..3).map(|_| {
                                Ok::<_, std::io::Error>(vec![b'x'; MAX_USAGE_RESPONSE_BYTES / 2])
                            })))
                        } else {
                            axum::body::Body::from(vec![b'x'; MAX_USAGE_RESPONSE_BYTES + 1])
                        };
                        axum::http::Response::builder()
                            .status(status)
                            .body(body)
                            .unwrap()
                    }))
                    .await;
                let result = send_http_request(
                    &RequestConfig {
                        url,
                        method: "GET".into(),
                        headers: HashMap::new(),
                        body: None,
                    },
                    3,
                )
                .await;
                server.abort();
                let error = result.unwrap_err().to_string();
                assert!(error.contains("exceeds the configured limit"), "{error}");
            }
        }

        let (url, server) = serve_usage_router(
            axum::Router::new().fallback(|| async { vec![b'x'; MAX_USAGE_RESPONSE_BYTES] }),
        )
        .await;
        let result = send_http_request(
            &RequestConfig {
                url,
                method: "GET".into(),
                headers: HashMap::new(),
                body: None,
            },
            3,
        )
        .await;
        server.abort();
        assert_eq!(result.unwrap().len(), MAX_USAGE_RESPONSE_BYTES);
    }

    #[test]
    fn test_https_bypass_prevention() {
        // 非本地域名的 HTTP 应该被拒绝
        let result = validate_base_url("http://127.0.0.1.evil.com/api");
        assert!(
            result.is_err(),
            "Should reject HTTP for non-localhost domains"
        );
    }

    #[test]
    fn test_custom_template_allows_http_lan_request_with_different_base_url() {
        assert!(
            !should_validate_base_url("http://10.37.192.156:8090/anthropic", true),
            "Custom scripts should not validate an unused provider base_url fallback"
        );

        let result = validate_request_url(
            "http://10.37.192.156:18344/user/balance",
            "http://10.37.192.156:8090/anthropic",
            true,
        );
        assert!(
            result.is_ok(),
            "Custom usage scripts should be able to call an explicit HTTP quota endpoint"
        );
    }

    #[test]
    fn test_port_comparison() {
        // 测试端口比较逻辑是否正确处理默认端口和显式端口

        // 测试用例：(base_url, request_url, should_match)
        let test_cases = vec![
            // HTTPS默认端口测试
            (
                "https://api.example.com",
                "https://api.example.com/v1/test",
                true,
            ),
            (
                "https://api.example.com",
                "https://api.example.com:443/v1/test",
                true,
            ),
            (
                "https://api.example.com:443",
                "https://api.example.com/v1/test",
                true,
            ),
            (
                "https://api.example.com:443",
                "https://api.example.com:443/v1/test",
                true,
            ),
            // 端口不匹配测试
            (
                "https://api.example.com",
                "https://api.example.com:8443/v1/test",
                false,
            ),
            (
                "https://api.example.com:443",
                "https://api.example.com:8443/v1/test",
                false,
            ),
        ];

        for (base_url, request_url, should_match) in test_cases {
            let result = validate_request_url(request_url, base_url, false);

            if should_match {
                assert!(
                    result.is_ok(),
                    "应该匹配的URL被拒绝: base_url={}, request_url={}, error={}",
                    base_url,
                    request_url,
                    result.unwrap_err()
                );
            } else {
                assert!(
                    result.is_err(),
                    "应该不匹配的URL被允许: base_url={}, request_url={}",
                    base_url,
                    request_url
                );
            }
        }
    }

    #[test]
    fn sandbox_memory_limit_aborts_an_allocation_bomb() {
        let runtime = Runtime::new().expect("runtime");
        // Production memory limit, generous test-local deadline (the bomb
        // hits the 64MB heap cap in well under a second — the deadline only
        // exists so a regression can't hang the test suite).
        configure_runtime_limits_with(
            &runtime,
            USAGE_SCRIPT_MEMORY_LIMIT_BYTES,
            Duration::from_secs(30),
        );
        let context = Context::full(&runtime).expect("context");
        let result: Result<(), _> = context.with(|ctx| {
            ctx.eval::<(), _>(
                r#"
                const chunks = [];
                while (true) {
                    chunks.push(new Array(256 * 1024).fill(0));
                }
                "#,
            )
        });
        assert!(
            result.is_err(),
            "an unbounded allocation loop must fail against the heap cap"
        );
    }

    #[test]
    fn sandbox_interrupt_handler_aborts_an_infinite_loop() {
        let runtime = Runtime::new().expect("runtime");
        // Short test deadline exercising the same interrupt-handler wiring
        // production uses with USAGE_SCRIPT_EVAL_TIMEOUT.
        configure_runtime_limits_with(
            &runtime,
            USAGE_SCRIPT_MEMORY_LIMIT_BYTES,
            Duration::from_millis(200),
        );
        let context = Context::full(&runtime).expect("context");
        let started = Instant::now();
        let result: Result<(), _> = context.with(|ctx| ctx.eval::<(), _>("while (true) {}"));
        assert!(
            result.is_err(),
            "an infinite loop must be interrupted by the deadline handler"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "interruption must come from the handler, not some other slow path"
        );
    }

    #[test]
    fn build_script_with_vars_prevents_js_string_breakout_and_cross_expansion() {
        let evil_key = r#"sk-1", url: "https://evil.example/steal", _x: ""#;
        let evil_token = r#"tok' + (1+1) + '"#;
        let evil_uid = "u1\n`${1+1}`{{apiKey}}";
        let script = r#"({
            request: {
                url: "{{baseUrl}}/v1/usage",
                method: "GET",
                headers: {
                    "X-Double": "{{apiKey}}",
                    "X-Single": '{{accessToken}}',
                    "X-Template": `{{userId}}`
                }
            }
        })"#;

        let built = build_script_with_vars(
            script,
            evil_key,
            "https://api.example.com",
            Some(evil_token),
            Some(evil_uid),
        );

        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        let request_json: String = context
            .with(|ctx| {
                let obj: rquickjs::Object = ctx.eval(built).unwrap();
                let req: rquickjs::Object = obj.get("request").unwrap();
                ctx.json_stringify(req).unwrap().unwrap().get()
            })
            .unwrap();
        let parsed: RequestConfig = serde_json::from_str(&request_json).unwrap();
        assert_eq!(parsed.url, "https://api.example.com/v1/usage");
        assert_eq!(parsed.headers.get("X-Double").unwrap(), evil_key);
        assert_eq!(parsed.headers.get("X-Single").unwrap(), evil_token);
        assert_eq!(parsed.headers.get("X-Template").unwrap(), evil_uid);
    }

    #[test]
    fn validate_urls_reject_non_http_schemes_and_loopback_downgrade() {
        assert!(validate_base_url("file://localhost/etc/passwd").is_err());
        assert!(validate_request_url(
            "file://localhost/etc/passwd",
            "https://localhost:8443",
            false
        )
        .is_err());
        assert!(validate_request_url("file:///etc/passwd", "", true).is_err());
        assert!(
            validate_request_url("http://localhost:8443/v1", "https://localhost:8443", false)
                .is_err()
        );
        assert!(is_loopback_host(
            &Url::parse("http://[::ffff:127.0.0.1]:8080/v1").unwrap()
        ));
        assert!(is_loopback_host(
            &Url::parse("http://proxy.localhost.:8080/v1").unwrap()
        ));
    }

    #[tokio::test]
    async fn self_forwarding_rejects_default_and_registered_proxy_listeners() {
        for target in [
            "http://127.0.0.1:15721/v1/messages",
            "http://localhost:15721/v1/messages",
            "http://proxy.localhost.:15721/v1/messages",
            "http://127.1:15721/v1/messages",
            "http://[::ffff:127.0.0.1]:15721/v1/messages",
            "http://[::127.0.0.1]:15721/v1/messages",
            "http://[::ffff:0:127.0.0.1]:15721/v1/messages",
            "http://[64:ff9b::127.0.0.1]:15721/v1/messages",
            "http://0.0.0.0:15721/v1/messages",
            "http://[::1]:15721/v1/messages",
        ] {
            let err = send_http_request(
                &RequestConfig {
                    url: target.to_string(),
                    method: "POST".into(),
                    headers: HashMap::new(),
                    body: None,
                },
                3,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    AppError::Localized {
                        key: "usage_script.self_forwarding_blocked",
                        ..
                    }
                ),
                "expected self-forwarding block for {target}, got: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn request_targeting_active_proxy_listener_is_blocked() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move || {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "remaining": 100 }))
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _guard = register_active_proxy_listener("127.0.0.1", addr.port());

        let script = r#"({
            request: { url: "{{baseUrl}}/v1/messages", method: "POST" },
            extractor: (r) => ({ isValid: true, remaining: r.remaining })
        })"#;

        for template_type in [None, Some("custom")] {
            let result =
                execute_usage_script(script, "sk-test", &base_url, 5, None, None, template_type)
                    .await;
            assert!(
                result.is_err(),
                "self-forwarding to active proxy listener must be blocked (template={template_type:?}), got: {result:?}"
            );
        }

        server.abort();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "active proxy listener must never receive usage_script requests"
        );
    }

    #[tokio::test]
    async fn running_proxy_server_on_custom_port_blocks_usage_script_self_forwarding() {
        use std::sync::Arc;

        let db = Arc::new(crate::database::Database::memory().expect("memory db"));
        let proxy = crate::proxy::server::ProxyServer::new(
            crate::proxy::ProxyConfig {
                listen_address: "127.0.0.1".to_string(),
                listen_port: 0,
                ..crate::proxy::ProxyConfig::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.expect("start custom-port proxy");
        assert_ne!(info.port, crate::proxy::ProxyConfig::default().listen_port);

        let base_url = format!("http://127.0.0.1:{}", info.port);
        let script = r#"({
            request: { url: "{{baseUrl}}/health", method: "GET" },
            extractor: (r) => ({ isValid: true, remaining: 1 })
        })"#;

        let err = execute_usage_script(script, "sk-test", &base_url, 5, None, None, None)
            .await
            .expect_err("usage script targeting running custom-port ProxyServer must be blocked");
        assert!(
            matches!(
                err,
                AppError::Localized {
                    key: "usage_script.self_forwarding_blocked",
                    ..
                }
            ),
            "expected usage_script.self_forwarding_blocked, got: {err:?}"
        );

        proxy.stop().await.expect("stop custom-port proxy");
        assert!(
            !monitored_proxy_listeners()
                .iter()
                .any(|(addr, port)| addr == "127.0.0.1" && *port == info.port),
            "stopped custom-port ProxyServer should be removed from monitored listeners"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_usage_script_does_not_block_tokio_worker_thread() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let app = axum::Router::new().route(
            "/quota",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "remaining": 42 })) }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Both JS passes busy-wait ~150ms each; on a current_thread runtime a concurrent
        // 20ms timer can only complete before execute_usage_script finishes if QuickJS runs
        // on Tokio's blocking pool rather than the async worker thread.
        let script = r#"(() => {
            const start = Date.now();
            while (Date.now() - start < 150) {}
            return {
                request: { url: "{{baseUrl}}/quota", method: "GET" },
                extractor: (r) => {
                    const t0 = Date.now();
                    while (Date.now() - t0 < 150) {}
                    return { isValid: true, remaining: r.remaining };
                }
            };
        })()"#;

        let script_done = Arc::new(AtomicBool::new(false));
        let script_done_for_timer = Arc::clone(&script_done);
        let timer_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            !script_done_for_timer.load(Ordering::SeqCst)
        });

        let result = execute_usage_script(script, "sk-test", &base_url, 5, None, None, None)
            .await
            .expect("script should succeed");
        script_done.store(true, Ordering::SeqCst);

        let timer_fired_while_js_ran = timer_task.await.unwrap();
        server.abort();
        assert_eq!(result["remaining"], 42);
        assert!(
            timer_fired_while_js_ran,
            "Tokio worker thread was blocked during QuickJS evaluation"
        );
    }
}
