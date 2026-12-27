//! Hyper-based HTTP client for proxy forwarding
//!
//! Uses raw TCP/TLS writes to preserve exact original header name casing.
//! Supports HTTP CONNECT tunneling through upstream proxies.
//! Falls back to hyper-util Client (title-case headers) when raw write is not feasible.

use super::ProxyError;
use bytes::Bytes;
use futures::{stream::Stream, StreamExt};
use http_body_util::BodyExt;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use std::sync::OnceLock;

/// Our own header case map: maps lowercase header name → original wire-casing bytes.
///
/// This is a backup mechanism independent of hyper's internal `HeaderCaseMap` (which is
/// `pub(crate)` and cannot be directly inspected or constructed from outside hyper).
///
/// Populated in `server.rs` by peeking at raw TCP bytes before hyper parses them.
/// Used in `send_request` to manually write headers with original casing when hyper's
/// own mechanism fails.
#[derive(Clone, Debug, Default)]
pub(crate) struct OriginalHeaderCases {
    /// Ordered list of (lowercase_name, original_wire_bytes) pairs.
    /// Multiple entries with the same name are allowed (for repeated headers).
    pub cases: Vec<(String, Vec<u8>)>,
}

impl OriginalHeaderCases {
    /// Parse raw HTTP request bytes (from TcpStream::peek) to extract original header casings.
    pub fn from_raw_bytes(buf: &[u8]) -> Self {
        let mut headers_buf = [httparse::EMPTY_HEADER; 128];
        let mut req = httparse::Request::new(&mut headers_buf);
        // We don't care if parsing is partial — we just want the header names we can get
        let _ = req.parse(buf);

        let mut cases = Vec::new();
        for header in req.headers.iter() {
            if header.name.is_empty() {
                break;
            }
            cases.push((
                header.name.to_ascii_lowercase(),
                header.name.as_bytes().to_vec(),
            ));
        }

        Self { cases }
    }
}

type HyperClient = Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    http_body_util::Full<Bytes>,
>;

/// Shared TLS root store trusting both webpki (Mozilla) roots and native
/// system certificates, so corporate proxies and private CAs installed in
/// the OS trust store work on every outbound path (direct, CONNECT tunnel).
fn combined_root_store() -> rustls::RootCertStore {
    let mut root_store = rustls::RootCertStore::empty();
    // Baseline: Mozilla/webpki roots
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Native system certs (includes user-installed proxy/enterprise CAs)
    let native = rustls_native_certs::load_native_certs();
    let (added, _errors) = root_store.add_parsable_certificates(native.certs);
    log::debug!("[HyperClient] TLS root store: webpki + {added} native certs");
    root_store
}

/// TLS client configuration built on [`combined_root_store`].
///
/// Pins the ring provider explicitly instead of relying on the process-wide
/// default installed during app startup: unit tests (and any pre-startup
/// caller) would otherwise hit the rustls multi-provider ambiguity panic,
/// because both ring and aws-lc-rs backends are compiled into this binary.
fn combined_tls_config() -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring provider supports the default TLS protocol versions")
    .with_root_certificates(combined_root_store())
    .with_no_client_auth()
}

/// Lazily-initialized hyper client with header-case preservation enabled.
fn global_hyper_client() -> &'static HyperClient {
    static CLIENT: OnceLock<HyperClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(combined_tls_config())
            .https_or_http()
            .enable_http1()
            .build();

        Client::builder(TokioExecutor::new())
            .http1_preserve_header_case(true)
            .http1_title_case_headers(true)
            .build(connector)
    })
}

/// Unified response wrapper that can hold either a hyper or reqwest response.
///
/// The hyper variant is used for the main (direct) path with header-case preservation.
/// The reqwest variant is the fallback when an upstream HTTP/SOCKS5 proxy is configured.
pub enum ProxyResponse {
    Hyper(hyper::Response<hyper::body::Incoming>),
    Reqwest(reqwest::Response),
    Buffered {
        status: http::StatusCode,
        headers: http::HeaderMap,
        body: Bytes,
    },
    Streamed {
        status: http::StatusCode,
        headers: http::HeaderMap,
        stream: std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
    },
}

impl ProxyResponse {
    pub fn buffered(status: http::StatusCode, headers: http::HeaderMap, body: Bytes) -> Self {
        Self::Buffered {
            status,
            headers,
            body,
        }
    }

    pub fn streamed(
        status: http::StatusCode,
        headers: http::HeaderMap,
        stream: impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    ) -> Self {
        Self::Streamed {
            status,
            headers,
            stream: Box::pin(stream),
        }
    }

    pub fn status(&self) -> http::StatusCode {
        match self {
            Self::Hyper(r) => r.status(),
            Self::Reqwest(r) => r.status(),
            Self::Buffered { status, .. } | Self::Streamed { status, .. } => *status,
        }
    }

    pub fn headers(&self) -> &http::HeaderMap {
        match self {
            Self::Hyper(r) => r.headers(),
            Self::Reqwest(r) => r.headers(),
            Self::Buffered { headers, .. } | Self::Streamed { headers, .. } => headers,
        }
    }

    /// Shortcut: extract `content-type` header value as `&str`.
    pub fn content_type(&self) -> Option<&str> {
        self.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
    }

    /// Check if the response is an SSE stream.
    pub fn is_sse(&self) -> bool {
        self.content_type()
            .map(|ct| ct.contains("text/event-stream"))
            .unwrap_or(false)
    }

    /// Check whether the response explicitly declares a JSON media type.
    pub fn is_json(&self) -> bool {
        self.content_type()
            .map(|content_type| {
                let media_type = content_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                media_type == "application/json" || media_type.ends_with("+json")
            })
            .unwrap_or(false)
    }

    /// Consume the response and collect the full body into `Bytes`.
    /// Consume the response while enforcing a hard maximum body size.
    pub async fn bytes_limited(self, limit: u64) -> Result<Bytes, ProxyError> {
        match self {
            Self::Hyper(r) => {
                let mut body = bytes::BytesMut::new();
                let mut incoming = r.into_body();
                while let Some(frame) = incoming.frame().await {
                    let frame = frame.map_err(|e| {
                        ProxyError::ForwardFailed(format!("Failed to read response body: {e}"))
                    })?;
                    if let Ok(data) = frame.into_data() {
                        append_limited(&mut body, &data, limit)?;
                    }
                }
                Ok(body.freeze())
            }
            Self::Reqwest(r) => {
                if r.content_length().is_some_and(|size| size > limit) {
                    return Err(body_limit_error(limit));
                }
                let mut body = bytes::BytesMut::new();
                let mut stream = r.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| {
                        ProxyError::ForwardFailed(format!("Failed to read response body: {e}"))
                    })?;
                    append_limited(&mut body, &chunk, limit)?;
                }
                Ok(body.freeze())
            }
            Self::Buffered { body, .. } => {
                if body.len() as u64 > limit {
                    return Err(body_limit_error(limit));
                }
                Ok(body)
            }
            Self::Streamed { mut stream, .. } => {
                let mut body = bytes::BytesMut::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| {
                        ProxyError::ForwardFailed(format!("Failed to read response body: {e}"))
                    })?;
                    append_limited(&mut body, &chunk, limit)?;
                }
                Ok(body.freeze())
            }
        }
    }

    /// Consume the response and return a byte-chunk stream (for SSE pass-through).
    pub fn bytes_stream(self) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
        use futures::StreamExt;

        match self {
            Self::Hyper(r) => {
                let body = r.into_body();
                let stream = futures::stream::unfold(body, |mut body| async {
                    match body.frame().await {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                if data.is_empty() {
                                    Some((Ok(Bytes::new()), body))
                                } else {
                                    Some((Ok(data), body))
                                }
                            } else {
                                Some((Ok(Bytes::new()), body))
                            }
                        }
                        Some(Err(e)) => Some((
                            Err(std::io::Error::other(super::error::describe_error_chain(
                                &e,
                            ))),
                            body,
                        )),
                        None => None,
                    }
                })
                .filter(|result| {
                    futures::future::ready(!matches!(result, Ok(ref b) if b.is_empty()))
                });
                Box::pin(stream)
                    as std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>
            }
            Self::Reqwest(r) => {
                let stream = r.bytes_stream().map(|r| {
                    r.map_err(|e| std::io::Error::other(super::error::describe_reqwest_error(e)))
                });
                Box::pin(stream)
            }
            Self::Buffered { body, .. } => Box::pin(futures::stream::once(async move { Ok(body) }))
                as std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
            Self::Streamed { stream, .. } => stream,
        }
    }
}

fn body_limit_error(limit: u64) -> ProxyError {
    ProxyError::ForwardFailed(format!(
        "response body exceeds configured limit of {limit} bytes"
    ))
}

fn append_limited(body: &mut bytes::BytesMut, chunk: &[u8], limit: u64) -> Result<(), ProxyError> {
    if body.len() as u64 + chunk.len() as u64 > limit {
        return Err(body_limit_error(limit));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

/// Send an HTTP request with header-case preservation.
///
/// Uses a two-tier strategy:
/// 1. Primary: raw HTTP/1.1 write via TLS stream with exact original header casing
///    (from `OriginalHeaderCases` captured by peek in server.rs), then hand off to
///    hyper for response parsing.
/// 2. Fallback: hyper-util Client with `title_case_headers(true)` when raw write
///    isn't feasible (e.g., missing original cases).
///
/// The caller is expected to include `Host` in the supplied `headers` at the
/// correct position.
///
/// `proxy_url`: optional upstream HTTP proxy URL (e.g. `http://127.0.0.1:7890`).
/// When set, the raw write path uses HTTP CONNECT tunneling through the proxy,
/// so header-case preservation works even when an upstream proxy is configured.
///
/// `log_display` is a caller-supplied, already-sanitized string used only for
/// logging; this layer never derives a log value from the raw `uri`.
#[allow(clippy::too_many_arguments)]
pub async fn send_request(
    uri: http::Uri,
    log_display: &str,
    method: http::Method,
    headers: http::HeaderMap,
    original_extensions: http::Extensions,
    body: Vec<u8>,
    timeout: std::time::Duration,
    proxy_url: Option<&str>,
) -> Result<ProxyResponse, ProxyError> {
    // Extract our own OriginalHeaderCases if available
    let original_cases = original_extensions.get::<OriginalHeaderCases>().cloned();
    let has_cases = original_cases
        .as_ref()
        .map(|c| !c.cases.is_empty())
        .unwrap_or(false);
    log::debug!(
        "[HyperClient] Sending request: target={}, header_count={}, \
         has_host={}, has_original_cases={has_cases}, proxy={:?}",
        log_display,
        headers.len(),
        headers.contains_key(http::header::HOST),
        proxy_url.map(super::http_client::mask_url),
    );

    let should_use_raw = proxy_url.is_some()
        || original_cases
            .as_ref()
            .is_some_and(|cases| !cases.cases.is_empty());
    if should_use_raw {
        let empty_cases = OriginalHeaderCases::default();
        let effective_cases = original_cases.as_ref().unwrap_or(&empty_cases);
        // Primary path: use raw write + hyper handshake for exact header casing
        // and configured proxy tunneling (never bypass proxy via global_hyper_client).
        let result = tokio::time::timeout(
            timeout,
            send_raw_request(&uri, &method, &headers, effective_cases, &body, proxy_url),
        )
        .await
        .map_err(|_| ProxyError::Timeout(format!("请求超时: {}s", timeout.as_secs())))?;

        match result {
            Ok(resp) => return Ok(resp),
            Err(e) => {
                if proxy_url.is_some() {
                    // Don't bypass configured proxy with direct connect fallback
                    return Err(e);
                }
                log::warn!("[HyperClient] Raw write failed, falling back to hyper-util: {e}");
                // Fall through to hyper-util Client
            }
        }
    }

    // Fallback: hyper-util Client (title-case headers, no proxy support)
    let mut req = http::Request::builder()
        .method(method)
        .uri(&uri)
        .body(http_body_util::Full::new(Bytes::from(body)))
        .map_err(|e| ProxyError::ForwardFailed(format!("Failed to build request: {e}")))?;

    *req.headers_mut() = headers;
    *req.extensions_mut() = original_extensions;

    let client = global_hyper_client();
    let resp = tokio::time::timeout(timeout, client.request(req))
        .await
        .map_err(|_| ProxyError::Timeout(format!("请求超时: {}s", timeout.as_secs())))?
        .map_err(|e| {
            ProxyError::ForwardFailed(format!(
                "上游请求失败: {}",
                super::error::describe_error_chain(&e)
            ))
        })?;

    Ok(ProxyResponse::Hyper(resp))
}

/// TCP or TLS stream returned by `connect_via_proxy`.
///
/// When the proxy URL uses `https://`, the connection to the proxy itself is
/// TLS-wrapped before sending the CONNECT request.  The enum lets
/// `send_raw_request` work with either variant generically.
enum ProxyStream {
    Tcp(tokio::net::TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>),
}

impl tokio::io::AsyncRead for ProxyStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Tcp(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            ProxyStream::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for ProxyStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ProxyStream::Tcp(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            ProxyStream::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Tcp(s) => std::pin::Pin::new(s).poll_flush(cx),
            ProxyStream::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ProxyStream::Tcp(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            ProxyStream::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Deadline for a single TCP connect attempt.
///
/// `TcpStream::connect` carries no connect-level deadline of its own; the only
/// bound used to be the whole-call timeout in `send_request` (600 s for a
/// non-streaming request). On Windows, a host whose IPv6 route is half-broken
/// swallows the SYN for ~21 s before the OS falls back to IPv4, so relying on
/// the outer timeout means tens of seconds of added time-to-first-byte.
const CONNECT_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Stagger between consecutive address attempts in a race.
///
/// The Nth candidate waits `N * ADDRESS_RACE_STAGGER` before dialing: enough to
/// let the OS-preferred address family go first, small enough that a healthy
/// second candidate never has to wait for the first one to fail outright.
const ADDRESS_RACE_STAGGER: std::time::Duration = std::time::Duration::from_millis(250);

/// Strip outer brackets from an IPv6 literal host (e.g. `"[::1]"` -> `"::1"`).
fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Build a rustls [`ServerName`] from a URI/URL host string, stripping IPv6 brackets first.
fn tls_server_name_for_host(host: &str) -> Result<rustls::pki_types::ServerName<'static>, String> {
    rustls::pki_types::ServerName::try_from(strip_ipv6_brackets(host).to_string())
        .map_err(|e| e.to_string())
}

/// Connect to `host:port`, racing all resolved addresses instead of walking the
/// address families one after another.
///
/// A single-address result degenerates to one bounded attempt, so the plain and
/// the multi-address cases share one code path.
async fn connect_with_race(host: &str, port: u16) -> Result<tokio::net::TcpStream, ProxyError> {
    let bare_host = strip_ipv6_brackets(host);
    // An IP literal needs no DNS round-trip.
    if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
        return race_addresses(vec![std::net::SocketAddr::new(ip, port)]).await;
    }

    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((bare_host, port))
        .await
        .map_err(|e| ProxyError::ForwardFailed(format!("DNS resolve failed for {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ProxyError::ForwardFailed(format!(
            "DNS returned no address for {host}:{port}"
        )));
    }

    race_addresses(addrs).await
}

/// Dial every candidate with a staggered start; the first success wins.
///
/// Losing attempts are dropped (their sockets get closed). Only when every
/// candidate has failed do we return an aggregated error listing each one, so a
/// failure still names every address that was tried.
async fn race_addresses(
    addrs: Vec<std::net::SocketAddr>,
) -> Result<tokio::net::TcpStream, ProxyError> {
    let mut pending = futures::stream::FuturesUnordered::new();
    for (index, addr) in addrs.into_iter().enumerate() {
        pending.push(async move {
            if index > 0 {
                tokio::time::sleep(ADDRESS_RACE_STAGGER * index as u32).await;
            }
            tokio::time::timeout(
                CONNECT_ATTEMPT_TIMEOUT,
                tokio::net::TcpStream::connect(addr),
            )
            .await
            .map_err(|_| format!("{addr}: timed out"))
            .and_then(|result| result.map_err(|e| format!("{addr}: {e}")))
        });
    }

    let mut failures: Vec<String> = Vec::new();
    while let Some(result) = pending.next().await {
        match result {
            Ok(stream) => return Ok(stream),
            Err(message) => failures.push(message),
        }
    }

    Err(ProxyError::ForwardFailed(format!(
        "TCP connect failed: {}",
        failures.join("; ")
    )))
}

/// Send request via raw TCP/TLS with exact original header casing.
///
/// When `proxy_url` is provided, establishes an HTTP CONNECT tunnel through
/// the proxy first, then performs TLS + raw write through the tunnel.
/// This preserves header casing even when an upstream proxy is configured.
async fn send_raw_request(
    uri: &http::Uri,
    method: &http::Method,
    headers: &http::HeaderMap,
    original_cases: &OriginalHeaderCases,
    body: &[u8],
    proxy_url: Option<&str>,
) -> Result<ProxyResponse, ProxyError> {
    use tokio::io::AsyncWriteExt;

    let scheme = uri.scheme_str().unwrap_or("https");
    let host = uri
        .host()
        .ok_or_else(|| ProxyError::ForwardFailed("URI has no host".into()))?;
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");

    // Build raw HTTP request bytes
    let raw = build_raw_request(method, path_and_query, headers, original_cases, body);

    // Establish TCP connection — either direct or through HTTP CONNECT proxy
    let stream = if let Some(proxy) = proxy_url {
        connect_via_proxy(proxy, host, port).await?
    } else {
        ProxyStream::Tcp(connect_with_race(host, port).await?)
    };

    if scheme == "https" {
        let tls_connector = global_tls_connector();
        let server_name = tls_server_name_for_host(host)
            .map_err(|e| ProxyError::ForwardFailed(format!("Invalid server name: {e}")))?;
        let mut tls_stream = tls_connector
            .connect(server_name, stream)
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("TLS handshake failed: {e}")))?;

        tls_stream
            .write_all(&raw)
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("Write failed: {e}")))?;
        tls_stream
            .flush()
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("Flush failed: {e}")))?;

        let filtered = WriteFilter::new(tls_stream);
        do_hyper_response(filtered, method.clone()).await
    } else {
        let mut stream = stream;
        stream
            .write_all(&raw)
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("Write failed: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("Flush failed: {e}")))?;

        let filtered = WriteFilter::new(stream);
        do_hyper_response(filtered, method.clone()).await
    }
}

/// Maximum number of response header lines accepted from an HTTP CONNECT proxy.
// Adapted from farion1231/cc-switch d2bb4c8d (MIT)
const MAX_CONNECT_HEADER_LINES: usize = 64;
/// Maximum total bytes accepted for an HTTP CONNECT proxy response header block (64 KiB cap).
const MAX_CONNECT_HEADER_BYTES: usize = 64 * 1024;

/// Percent-decode RFC 3986 userinfo (`username`/`password`) before Basic Base64 encoding.
// Adapted from farion1231/cc-switch d2bb4c8d (MIT)
fn percent_decode_userinfo(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                decoded.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn read_connect_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, ProxyError> {
    use tokio::io::AsyncBufReadExt;

    let mut line = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("CONNECT read failed: {e}")))?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Err(ProxyError::ForwardFailed(
                "Proxy closed connection mid-header during CONNECT".into(),
            ));
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len().saturating_add(take) > max_bytes {
                return Err(ProxyError::ForwardFailed(
                    "Proxy CONNECT response headers exceeded size limit".into(),
                ));
            }
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }

        let len = available.len();
        if line.len().saturating_add(len) > max_bytes {
            return Err(ProxyError::ForwardFailed(
                "Proxy CONNECT response headers exceeded size limit".into(),
            ));
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
}

/// Establish a connection through an HTTP CONNECT proxy tunnel.
///
/// 1. Connect TCP to the proxy server (TLS-wrapped when `https://` proxy)
/// 2. Send `CONNECT host:port HTTP/1.1` with optional `Proxy-Authorization`
/// 3. Read the proxy's 200 response (407 → `AuthError`)
/// 4. Return the tunneled stream (ready for target TLS handshake + raw write)
async fn connect_via_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> Result<ProxyStream, ProxyError> {
    use base64::Engine;
    use tokio::io::{AsyncWriteExt, BufReader};

    if target_host.contains('\r') || target_host.contains('\n') {
        return Err(ProxyError::ForwardFailed(
            "Invalid target host for CONNECT".into(),
        ));
    }

    let parsed = url::Url::parse(proxy_url)
        .map_err(|e| ProxyError::ForwardFailed(format!("Invalid proxy URL: {e}")))?;

    let proxy_host = parsed
        .host_str()
        .ok_or_else(|| ProxyError::ForwardFailed("Proxy URL has no host".into()))?;
    let proxy_port = parsed
        .port()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });

    // Build Proxy-Authorization header if credentials are present (RFC 3986 percent-decoded)
    let proxy_auth = if !parsed.username().is_empty() || parsed.password().is_some() {
        let username = percent_decode_userinfo(parsed.username());
        let password = parsed
            .password()
            .map(percent_decode_userinfo)
            .unwrap_or_default();
        let credentials = format!("{username}:{password}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        Some(format!("Proxy-Authorization: Basic {encoded}\r\n"))
    } else {
        None
    };

    // Connect to the proxy — same address race and connect deadline as a direct hop
    let tcp = connect_with_race(proxy_host, proxy_port)
        .await
        .map_err(|e| match e {
            // Keep the "Proxy ..." prefix operators grep for; the inner detail
            // already reads "TCP connect failed: <addr>: <reason>".
            ProxyError::ForwardFailed(detail) => {
                ProxyError::ForwardFailed(format!("Proxy {detail}"))
            }
            other => other,
        })?;

    // Wrap with TLS if the proxy URL uses https://
    let mut stream: ProxyStream = if parsed.scheme() == "https" {
        let tls_connector = global_tls_connector();
        let server_name = tls_server_name_for_host(proxy_host)
            .map_err(|e| ProxyError::ForwardFailed(format!("Invalid proxy server name: {e}")))?;
        let tls_stream = tls_connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| ProxyError::ForwardFailed(format!("Proxy TLS handshake failed: {e}")))?;
        ProxyStream::Tls(Box::new(tls_stream))
    } else {
        ProxyStream::Tcp(tcp)
    };

    // Send CONNECT request
    let mut connect_req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\n\
         Host: {target_host}:{target_port}\r\n"
    );
    if let Some(auth) = &proxy_auth {
        connect_req.push_str(auth);
    }
    connect_req.push_str("\r\n");

    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| ProxyError::ForwardFailed(format!("CONNECT write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::ForwardFailed(format!("CONNECT flush failed: {e}")))?;

    // Read the proxy's response status line with a hard byte bound
    let mut reader = BufReader::new(&mut stream);
    let mut remaining_bytes = MAX_CONNECT_HEADER_BYTES;
    let status_line = read_connect_line_bounded(&mut reader, remaining_bytes)
        .await?
        .ok_or_else(|| {
            ProxyError::ForwardFailed("Proxy closed connection before CONNECT status line".into())
        })?;
    remaining_bytes = remaining_bytes.saturating_sub(status_line.len());

    // Expect "HTTP/1.1 200 ..." or "HTTP/1.0 200" (reason phrase optional per RFC 9110)
    let mut status_parts = status_line.split_whitespace();
    let http_version = status_parts.next().unwrap_or("");
    let status_code = status_parts.next().unwrap_or("");
    if !http_version.starts_with("HTTP/1.") || status_code != "200" {
        if http_version.starts_with("HTTP/1.") && status_code == "407" {
            return Err(ProxyError::AuthError(format!(
                "Proxy authentication required (407): {}",
                status_line.trim()
            )));
        }
        return Err(ProxyError::ForwardFailed(format!(
            "Proxy CONNECT rejected: {}",
            status_line.trim()
        )));
    }

    // Drain remaining response headers (until empty line), bounded by line count, total bytes, and EOF
    let mut header_lines = 0usize;
    loop {
        let Some(line) = read_connect_line_bounded(&mut reader, remaining_bytes).await? else {
            return Err(ProxyError::ForwardFailed(
                "Proxy closed connection before end of CONNECT headers".into(),
            ));
        };
        remaining_bytes = remaining_bytes.saturating_sub(line.len());
        if line == "\r\n" || line == "\n" {
            break;
        }
        header_lines += 1;
        if header_lines > MAX_CONNECT_HEADER_LINES {
            return Err(ProxyError::ForwardFailed(
                "Proxy CONNECT response exceeded maximum header line count".into(),
            ));
        }
    }
    // BufReader might have buffered data; drop it to get raw stream back.
    // Since CONNECT response is headers-only (no body), and we read until \r\n\r\n,
    // the BufReader buffer should be empty at this point.
    drop(reader);

    log::debug!(
        "[HyperClient] CONNECT tunnel established via {proxy_host}:{proxy_port} -> {target_host}:{target_port}"
    );

    Ok(stream)
}

/// Lazily-initialized TLS connector for raw connections.
///
/// Uses [`combined_tls_config`] (webpki + native system certificates) so
/// that proxy MITM CAs (e.g. Clash, mitmproxy) installed in the system
/// keychain are trusted through the CONNECT tunnel.
fn global_tls_connector() -> &'static tokio_rustls::TlsConnector {
    static CONNECTOR: OnceLock<tokio_rustls::TlsConnector> = OnceLock::new();
    CONNECTOR.get_or_init(|| {
        tokio_rustls::TlsConnector::from(std::sync::Arc::new(combined_tls_config()))
    })
}

/// Build raw HTTP/1.1 request bytes with original header casing.
fn build_raw_request(
    method: &http::Method,
    path_and_query: &str,
    headers: &http::HeaderMap,
    original_cases: &OriginalHeaderCases,
    body: &[u8],
) -> Vec<u8> {
    let mut raw = Vec::with_capacity(4096 + body.len());

    // Request line
    raw.extend_from_slice(method.as_str().as_bytes());
    raw.extend_from_slice(b" ");
    raw.extend_from_slice(path_and_query.as_bytes());
    raw.extend_from_slice(b" HTTP/1.1\r\n");

    // Headers with original casing, emitted in original wire order.
    //
    // Strategy:
    // 1. Walk `original_cases.cases` in order — this preserves the exact
    //    header sequence the client sent.  For each entry, emit the stored
    //    original-casing name plus the current value from `headers` (the
    //    proxy may have rewritten the value, e.g. Authorization).
    //    Repeated headers with the same name are handled by tracking a
    //    per-name value cursor so we step through `get_all()` in order.
    // 2. After the original headers, append any headers that exist in
    //    `headers` but were not present in the original request (i.e. added
    //    by the proxy).  These are emitted in lowercase.
    //
    // This replaces the old `for name in headers.keys()` loop which iterated
    // in hash-map order, destroying the original header sequence.
    // Per-name cursor: how many values we have already emitted for each name.
    let mut value_cursor: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(original_cases.cases.len());

    for (lower_name, orig_name_bytes) in &original_cases.cases {
        if let Ok(header_name) = http::header::HeaderName::from_bytes(lower_name.as_bytes()) {
            let all_values: Vec<_> = headers.get_all(&header_name).iter().collect();
            let cursor = value_cursor.entry(lower_name.clone()).or_insert(0);
            if let Some(value) = all_values.get(*cursor) {
                raw.extend_from_slice(orig_name_bytes);
                raw.extend_from_slice(b": ");
                raw.extend_from_slice(value.as_bytes());
                raw.extend_from_slice(b"\r\n");
                *cursor += 1;
            }
        }
    }

    // Append proxy-added headers and any extra values appended onto existing headers.
    for name in headers.keys() {
        let lower = name.as_str().to_ascii_lowercase();
        let already_emitted = value_cursor.get(&lower).copied().unwrap_or(0);
        for value in headers.get_all(name).iter().skip(already_emitted) {
            raw.extend_from_slice(name.as_str().as_bytes());
            raw.extend_from_slice(b": ");
            raw.extend_from_slice(value.as_bytes());
            raw.extend_from_slice(b"\r\n");
        }
    }

    // Add Content-Length if not already present
    if !headers.contains_key(http::header::CONTENT_LENGTH) {
        raw.extend_from_slice(b"Content-Length: ");
        raw.extend_from_slice(body.len().to_string().as_bytes());
        raw.extend_from_slice(b"\r\n");
    }

    // End of headers + body
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(body);

    raw
}

/// Use hyper's low-level client to parse the response on a stream where we've
/// already written the request.
///
/// `WriteFilter` discards any writes from hyper (it would try to send its own
/// request encoding), while passing reads through transparently.
async fn do_hyper_response<S>(
    stream: WriteFilter<S>,
    method: http::Method,
) -> Result<ProxyResponse, ProxyError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = hyper_util::rt::TokioIo::new(stream);

    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake::<_, http_body_util::Full<Bytes>>(io)
        .await
        .map_err(|e| ProxyError::ForwardFailed(format!("Handshake failed: {e}")))?;

    // Spawn the connection driver (reads responses from the stream)
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            log::debug!("[HyperClient] raw conn driver error: {e}");
        }
    });

    // Send a dummy request through hyper — hyper will encode this and try to write it,
    // but WriteFilter discards all writes. Hyper will then read the response from the stream.
    let dummy_req = http::Request::builder()
        .method(method)
        .uri("/")
        .body(http_body_util::Full::new(Bytes::new()))
        .map_err(|e| ProxyError::ForwardFailed(format!("Build dummy request: {e}")))?;

    let resp = sender
        .send_request(dummy_req)
        .await
        .map_err(|e| ProxyError::ForwardFailed(format!("Response parse failed: {e}")))?;

    Ok(ProxyResponse::Hyper(resp))
}

/// A stream wrapper that discards all writes but passes reads through.
///
/// This lets hyper's connection driver think it sent a request (its encoded bytes
/// go to /dev/null), while correctly parsing the response that the upstream server
/// sends in reply to our raw-written request.
struct WriteFilter<S> {
    inner: S,
}

impl<S> WriteFilter<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WriteFilter<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // Pass reads through to the underlying stream
        let inner = std::pin::Pin::new(&mut self.get_mut().inner);
        inner.poll_read(cx, buf)
    }
}

impl<S: Unpin> tokio::io::AsyncWrite for WriteFilter<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // Discard all writes — pretend they succeeded
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffered_with_content_type(content_type: Option<&str>) -> ProxyResponse {
        let mut headers = http::HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_str(content_type).unwrap(),
            );
        }
        ProxyResponse::buffered(http::StatusCode::OK, headers, Bytes::new())
    }

    #[tokio::test]
    async fn connect_with_race_connects_to_a_reachable_address() {
        // Deterministic half of the race: the IP-literal fast path must dial the
        // address directly and return the stream before the connect deadline.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("listener addr");

        let stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connect_with_race("127.0.0.1", addr.port()),
        )
        .await
        .expect("connect must not hit the attempt timeout")
        .expect("local listener must accept");
        assert_eq!(stream.peer_addr().expect("peer addr"), addr);
    }

    #[test]
    fn json_content_type_detection_accepts_json_suffixes() {
        assert!(buffered_with_content_type(Some("application/json; charset=utf-8")).is_json());
        assert!(buffered_with_content_type(Some("application/problem+json")).is_json());
        assert!(!buffered_with_content_type(Some("text/event-stream")).is_json());
        assert!(!buffered_with_content_type(None).is_json());
    }

    #[test]
    fn combined_root_store_keeps_webpki_baseline_and_adds_native_certs() {
        let store = combined_root_store();
        // The store must never be smaller than the bundled webpki baseline;
        // native certs are additive so enterprise/private CAs extend rather
        // than replace the Mozilla roots.
        assert!(store.len() >= webpki_roots::TLS_SERVER_ROOTS.len());
    }

    #[test]
    fn combined_tls_config_builds_without_panicking() {
        // Guards against provider/root-store misconfiguration at startup:
        // every outbound path (direct hyper client, CONNECT tunnel) shares
        // this config, so it must always be constructible.
        let _ = combined_tls_config();
    }

    // Adapted from farion1231/cc-switch d2bb4c8d (MIT)
    #[tokio::test]
    async fn connect_via_proxy_decodes_percent_encoded_credentials() {
        use base64::Engine;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut auth_header = None;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(rest) = line.strip_prefix("Proxy-Authorization: ") {
                    auth_header = Some(rest.trim().to_string());
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            auth_header
        });

        let proxy_url = format!("http://user%40corp:p%40ss%3Aword%231@127.0.0.1:{port}");
        let _stream = connect_via_proxy(&proxy_url, "api.example.com", 443)
            .await
            .unwrap();
        let captured = server.await.unwrap().expect("Proxy-Authorization header");
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("user@corp:p@ss:word#1")
        );
        assert_eq!(
            captured, expected,
            "Proxy-Authorization must base64-encode percent-decoded user:pass"
        );
    }

    #[tokio::test]
    async fn connect_via_proxy_rejects_premature_eof_and_excessive_headers() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        async fn drain_connect_request(socket: &mut tokio::net::TcpStream) {
            let mut reader = BufReader::new(socket);
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 || line.trim().is_empty() {
                    break;
                }
            }
        }

        // 1. Proxy sends 200 status line then closes socket without blank header terminator.
        let eof_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let eof_port = eof_listener.local_addr().unwrap().port();
        let eof_server = tokio::spawn(async move {
            let (mut socket, _) = eof_listener.accept().await.unwrap();
            drain_connect_request(&mut socket).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\nX-Test: 1\r\n")
                .await;
            let _ = socket.shutdown().await;
        });
        let eof_res = connect_via_proxy(
            &format!("http://127.0.0.1:{eof_port}"),
            "api.example.com",
            443,
        )
        .await;
        let _ = eof_server.await;
        assert!(
            eof_res.is_err(),
            "CONNECT response ending at EOF before blank line must be rejected"
        );

        // 2. Proxy floods excessive CONNECT response headers.
        let flood_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let flood_port = flood_listener.local_addr().unwrap().port();
        let flood_server = tokio::spawn(async move {
            let (mut socket, _) = flood_listener.accept().await.unwrap();
            drain_connect_request(&mut socket).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n")
                .await;
            for i in 0..200 {
                if socket
                    .write_all(format!("X-Flood-{i}: value\r\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = socket.write_all(b"\r\n").await;
        });
        let flood_res = connect_via_proxy(
            &format!("http://127.0.0.1:{flood_port}"),
            "api.example.com",
            443,
        )
        .await;
        let _ = flood_server.await;
        assert!(
            flood_res.is_err(),
            "CONNECT response with excessive header lines must be rejected"
        );

        // 3. Proxy sends an oversized single header line (> MAX_CONNECT_HEADER_BYTES).
        let huge_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let huge_port = huge_listener.local_addr().unwrap().port();
        let huge_server = tokio::spawn(async move {
            let (mut socket, _) = huge_listener.accept().await.unwrap();
            drain_connect_request(&mut socket).await;
            let mut payload = b"HTTP/1.1 200 OK\r\nX-Huge: ".to_vec();
            payload.resize(MAX_CONNECT_HEADER_BYTES + 1024, b'A');
            payload.extend_from_slice(b"\r\n\r\n");
            let _ = socket.write_all(&payload).await;
        });
        let huge_res = connect_via_proxy(
            &format!("http://127.0.0.1:{huge_port}"),
            "api.example.com",
            443,
        )
        .await;
        let _ = huge_server.await;
        assert!(
            huge_res.is_err(),
            "CONNECT response exceeding total header byte limit must be rejected"
        );
    }

    #[test]
    fn strip_ipv6_brackets_and_tls_server_name_accept_bracketed_literals() {
        assert_eq!(strip_ipv6_brackets("[::1]"), "::1");
        assert_eq!(strip_ipv6_brackets("[2001:db8::1]"), "2001:db8::1");
        assert_eq!(strip_ipv6_brackets("api.example.com"), "api.example.com");

        for host in ["[::1]", "[2001:db8::1]", "::1", "2001:db8::1"] {
            let server_name = tls_server_name_for_host(host)
                .unwrap_or_else(|e| panic!("host {host} must build a TLS ServerName: {e}"));
            assert!(
                matches!(server_name, rustls::pki_types::ServerName::IpAddress(_)),
                "expected IP ServerName for {host}, got {server_name:?}"
            );
        }
    }

    #[tokio::test]
    async fn connect_with_race_and_connect_via_proxy_handle_bracketed_ipv6() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // 1. Direct connect to bracketed IPv6 loopback (skip live dial if IPv6 loopback is unavailable).
        if let Ok(v6_listener) = tokio::net::TcpListener::bind("[::1]:0").await {
            let addr = v6_listener.local_addr().expect("v6 local addr");
            let dial = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                connect_with_race("[::1]", addr.port()),
            )
            .await
            .expect("v6 connect must not time out");
            match dial {
                Ok(stream) => assert_eq!(stream.peer_addr().expect("v6 peer addr"), addr),
                // Some Windows hosts allow bind but block ::1 connects. An
                // independent raw socket must fail identically at the same
                // address. The IPv4 CONNECT tunnel below still runs.
                #[cfg(windows)]
                Err(ProxyError::ForwardFailed(detail)) => {
                    let control = std::net::TcpStream::connect_timeout(
                        &addr,
                        std::time::Duration::from_secs(2),
                    )
                    .expect_err("bracketed host must work when a raw IPv6 dial works");
                    assert_eq!(control.raw_os_error(), Some(10013));
                    assert_eq!(detail, format!("TCP connect failed: {addr}: {control}"));
                }
                Err(error) => panic!("v6 listener must accept bracketed host: {error}"),
            }
        }

        // 2. CONNECT tunnel must preserve brackets around an IPv6 target host.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 || line.trim().is_empty() {
                    break;
                }
                lines.push(line.trim().to_string());
            }
            socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            lines
        });

        let proxy_url = format!("http://127.0.0.1:{port}");
        let _stream = connect_via_proxy(&proxy_url, "[2001:db8::1]", 443)
            .await
            .unwrap();
        let lines = server.await.unwrap();
        assert_eq!(lines[0], "CONNECT [2001:db8::1]:443 HTTP/1.1");
        assert!(lines.iter().any(|l| l == "Host: [2001:db8::1]:443"));
    }

    #[test]
    fn build_raw_request_emits_proxy_appended_duplicate_header_values() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::HeaderName::from_static("anthropic-beta"),
            http::HeaderValue::from_static("client-beta-1"),
        );
        headers.append(
            http::header::HeaderName::from_static("anthropic-beta"),
            http::HeaderValue::from_static("proxy-appended-beta-2"),
        );
        headers.append(
            http::header::HeaderName::from_static("x-proxy-added"),
            http::HeaderValue::from_static("v1"),
        );
        headers.append(
            http::header::HeaderName::from_static("x-proxy-added"),
            http::HeaderValue::from_static("v2"),
        );

        let original_cases = OriginalHeaderCases {
            cases: vec![("anthropic-beta".to_string(), b"Anthropic-Beta".to_vec())],
        };

        let raw = build_raw_request(
            &http::Method::POST,
            "/v1/messages",
            &headers,
            &original_cases,
            b"{}",
        );
        let text = String::from_utf8(raw).expect("valid utf8 raw request");
        assert!(
            text.contains("Anthropic-Beta: client-beta-1\r\n"),
            "original header casing and first value must be preserved:\n{text}"
        );
        assert!(
            text.contains("anthropic-beta: proxy-appended-beta-2\r\n"),
            "proxy-appended value for an existing header must be emitted:\n{text}"
        );
        assert!(
            text.contains("x-proxy-added: v1\r\n") && text.contains("x-proxy-added: v2\r\n"),
            "all values of proxy-added headers must be emitted:\n{text}"
        );
    }
}
