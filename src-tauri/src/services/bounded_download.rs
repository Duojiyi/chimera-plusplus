//! Bounded, proxy-consistent streaming downloads for large payloads.
//!
//! The caller supplies a client with the same proxy and HTTPS-only redirect
//! policy as its release lookup: `get_for_codex_update()` for Codex or
//! `get_for_download()` for skins.
//!
//! Bytes land in `<dest>.part` and are renamed into place only after exactly
//! the expected size arrived. Only the content-addressed, verified Codex MSIX
//! opts in to keeping partial bytes on transport failures; skins never resume.
//! Integrity checks (SHA-256, signatures) stay with the caller.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Some CDNs reject requests without a User-Agent.
const DOWNLOAD_USER_AGENT: &str = "chimera-plus-plus";
/// Coalesces small network frames into fewer disk writes.
const WRITE_BUFFER_BYTES: usize = 256 * 1024;

/// Tunables for one download. Durations are injectable so tests can exercise
/// stalls and retries in milliseconds.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Upper bound for one attempt, from connecting until the last byte. It
    /// overrides the shared client's 600-second total timeout, which is far
    /// too short for a package of several hundred megabytes.
    pub total_timeout: Duration,
    /// Longest silence tolerated while waiting for the response headers or
    /// for the next body chunk.
    pub stall_timeout: Duration,
    /// Extra attempts after a transport failure or rejected resume.
    pub max_retries: u32,
    /// Base delay before a retry, multiplied by the retry number.
    pub retry_delay: Duration,
    /// Minimum number of new bytes between progress callbacks. Each callback
    /// becomes a Tauri event, so per-chunk reporting would flood the renderer.
    pub progress_step: u64,
    /// Minimum time between progress callbacks, so fast links do not emit
    /// hundreds of events per second. The final size is always reported.
    pub progress_interval: Duration,
    /// Refuse plain-HTTP URLs, including the final URL after redirects. The
    /// engine's curl enforced this with `--proto =https --proto-redir =https`;
    /// the hops in between are refused by the client's redirect policy
    /// (`http_client::get_for_download`), since only the first and final URL
    /// are visible here.
    pub require_https: bool,
    /// Only for an exclusive, content-addressed path whose caller verifies
    /// the complete SHA-256 and publisher signature before any use.
    pub resume_verified_package: bool,
    /// Emit local debug-only timings with no request metadata.
    pub log_phase_timings: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            total_timeout: Duration::from_secs(2 * 60 * 60),
            stall_timeout: Duration::from_secs(60),
            max_retries: 2,
            retry_delay: Duration::from_secs(2),
            progress_step: 512 * 1024,
            progress_interval: Duration::from_millis(200),
            require_https: true,
            resume_verified_package: false,
            log_phase_timings: false,
        }
    }
}

/// Why a download failed.
///
/// `Display` is a plain-Chinese cause without the URL: redirect targets can
/// carry short-lived signed query strings. Callers add what was downloaded,
/// the network mode and the next step.
#[derive(Debug)]
pub enum DownloadError {
    /// The URL could not be parsed.
    InvalidUrl(String),
    /// The URL, or the final URL after redirects, is not HTTPS.
    InsecureUrl,
    /// The server answered with a non-success status.
    HttpStatus(reqwest::StatusCode),
    /// The declared `Content-Length` differs from the expected size.
    DeclaredSize { expected: u64, declared: u64 },
    /// The server rejected a range or returned an ambiguous tail.
    InvalidRange,
    /// More bytes arrived than expected.
    TooLarge { expected: u64 },
    /// The body ended before the expected size was reached.
    SizeMismatch { expected: u64, actual: u64 },
    /// No data arrived within the stall timeout.
    Stalled(Duration),
    /// Connection, TLS, proxy or mid-body transport failure.
    Transport { message: String, retryable: bool },
    /// Local file system failure.
    Io(String),
    /// The last failure after the automatic retries were used up.
    Retried {
        retries: u32,
        last: Box<DownloadError>,
    },
}

impl DownloadError {
    fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Stalled(_)
                | Self::Transport {
                    retryable: true,
                    ..
                }
        )
    }

    fn transport(error: &reqwest::Error) -> Self {
        Self::Transport {
            message: describe_reqwest_error(error),
            // Builder (bad URL) and redirect-policy errors repeat identically.
            retryable: !(error.is_builder() || error.is_redirect()),
        }
    }
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(reason) => write!(f, "下载地址无效（{reason}）"),
            Self::InsecureUrl => f.write_str("下载地址不是 HTTPS，已拒绝"),
            Self::HttpStatus(status) => {
                write!(f, "服务器返回 HTTP {status}{}", status_hint(*status))
            }
            Self::DeclaredSize { expected, declared } if declared > expected => write!(
                f,
                "服务器声明的文件大小（{declared} 字节）超过预期的 {expected} 字节，已拒绝下载"
            ),
            Self::DeclaredSize { expected, declared } => write!(
                f,
                "服务器声明的文件大小（{declared} 字节）与预期的 {expected} 字节不符，已拒绝下载"
            ),
            Self::InvalidRange => f.write_str("服务器未返回有效的续传数据，已放弃该断点"),
            Self::TooLarge { expected } => {
                write!(f, "收到的数据超过预期的 {expected} 字节，已中止下载")
            }
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "下载内容不完整：收到 {actual} 字节，预期 {expected} 字节"
                )
            }
            Self::Stalled(timeout) => write!(
                f,
                "超过 {}没有收到任何数据，连接可能已中断",
                format_duration(*timeout)
            ),
            Self::Transport { message, .. } | Self::Io(message) => f.write_str(message),
            Self::Retried { retries, last } => write!(f, "{last}（已自动重试 {retries} 次）"),
        }
    }
}

fn status_hint(status: reqwest::StatusCode) -> &'static str {
    match status.as_u16() {
        404 | 410 => "（文件不存在或已被移除）",
        401 | 403 => "（服务器拒绝访问，可能是请求过于频繁或被网络策略拦截）",
        429 => "（请求过于频繁）",
        500..=599 => "（服务器暂时不可用）",
        _ => "",
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds > 0 {
        format!("{seconds} 秒")
    } else {
        format!("{} 毫秒", duration.as_millis())
    }
}

/// Plain-Chinese summary of a reqwest failure followed by its cause chain.
///
/// The top-level `Display` of a reqwest error embeds the request URL, which
/// for redirected downloads can include signed query strings, so only the
/// sources are appended. They carry the useful part (refused connection,
/// certificate or proxy failures) and are localized by the OS where possible.
pub fn describe_reqwest_error(error: &reqwest::Error) -> String {
    let summary = if error.is_timeout() {
        "网络请求超时"
    } else if error.is_connect() {
        "无法连接到服务器"
    } else if error.is_redirect() {
        "服务器重定向无效或次数过多"
    } else if error.is_builder() {
        "请求地址无效"
    } else if error.is_body() || error.is_decode() {
        "接收数据时连接中断"
    } else {
        "网络请求失败"
    };
    let mut causes: Vec<String> = Vec::new();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let text = cause.to_string();
        let text = text.trim();
        if !text.is_empty() && !causes.iter().any(|seen| seen == text) {
            causes.push(text.to_string());
        }
        source = std::error::Error::source(cause);
    }
    if causes.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}（{}）", causes.join("："))
    }
}

/// The staging file a download writes before it is published as `dest`.
pub fn partial_path(dest: &Path) -> PathBuf {
    let file_name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    dest.with_file_name(format!("{file_name}.part"))
}

fn discard_partial(part: &Path) {
    if let Err(error) = std::fs::remove_file(part) {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::warn!(
                "[download] 清理未完成的下载文件失败 {}: {error}",
                part.display()
            );
        }
    }
}

fn publish(part: &Path, dest: &Path) -> Result<(), DownloadError> {
    let Err(first) = std::fs::rename(part, dest) else {
        return Ok(());
    };
    // `rename` replaces an existing file on every platform, but Windows still
    // refuses a read-only target; remove it and try once more.
    if dest.is_file() && std::fs::remove_file(dest).is_ok() {
        return std::fs::rename(part, dest)
            .map_err(|error| DownloadError::Io(format!("保存下载文件失败：{error}")));
    }
    Err(DownloadError::Io(format!("保存下载文件失败：{first}")))
}

/// Wangnov/Codex-App-Manager's persistent download cache is the design
/// reference. Unlike a URL cache, we key by the complete expected digest:
/// redirects and signed download URLs are ephemeral and never written here.
/// Called under the Codex runtime operation lock. Retain just one package;
/// no wildcard deletion, directory traversal or removal of unrelated files.
pub(crate) fn codex_cache_path(root: &Path, sha256: &str) -> Result<PathBuf, String> {
    const PREFIX: &str = "chimera-msix-v1-";
    let valid_key = |s: &str| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit());
    if !valid_key(sha256) {
        return Err("Codex 安装计划缺少有效的 SHA-256".to_string());
    }
    std::fs::create_dir_all(root).map_err(|e| format!("创建下载缓存目录失败：{e}"))?;
    let key = sha256.to_ascii_lowercase();
    let dest = root.join(format!("{PREFIX}{key}.Msix"));
    let entries = crate::security_limits::read_dir_without_links(root)
        .map_err(|e| format!("无法安全读取下载缓存目录：{e}"))?;
    for entry in entries {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX))
            .and_then(|n| {
                n.strip_suffix(".Msix")
                    .or_else(|| n.strip_suffix(".Msix.part"))
            })
            .filter(|id| valid_key(id))
        else {
            continue;
        };
        if !id.eq_ignore_ascii_case(&key) && entry.file_type().is_ok_and(|t| t.is_file()) {
            std::fs::remove_file(entry.path()).map_err(|e| format!("清理旧版下载缓存失败：{e}"))?;
        }
    }
    Ok(dest)
}

/// Never append directly to a pre-existing file: even a regular file can
/// be a hard link. On a valid 206, copy only the bounded prefix into a new
/// private file, then atomically replace the partial before writing the tail.
/// Normal cold downloads and a server's full 200 fallback do not copy data.
async fn open_partial(part: &Path, offset: u64) -> Result<std::fs::File, DownloadError> {
    if offset == 0 {
        discard_partial(part);
        return std::fs::File::create_new(part)
            .map_err(|e| DownloadError::Io(format!("无法创建临时下载文件：{e}")));
    }
    let path = part.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        use std::io::Read;
        let source = crate::security_limits::open_limited_regular_file(&path, offset)?;
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("下载目录无效"))?;
        let mut fresh = tempfile::NamedTempFile::new_in(parent)?;
        if std::io::copy(&mut source.take(offset), fresh.as_file_mut())? != offset {
            return Err(std::io::Error::other("下载断点已变化"));
        }
        fresh.persist(path).map_err(|error| error.error)
    })
    .await
    .map_err(|_| DownloadError::Io("准备下载断点时任务中断".to_string()))?
    .map_err(|e| DownloadError::Io(format!("准备下载断点失败：{e}")))
}

fn resume_offset(part: &Path, expected: u64) -> u64 {
    crate::security_limits::open_limited_regular_file(part, expected.saturating_sub(1))
        .and_then(|file| file.metadata())
        .map_or(0, |meta| meta.len())
}

/// Range is sent for a suffix extending to EOF. Accept exactly that segment
/// of the pinned identity representation, never a multipart/encoded stream.
fn response_offset(
    response: &reqwest::Response,
    requested: u64,
    expected: u64,
) -> Result<u64, DownloadError> {
    use reqwest::header::{CONTENT_ENCODING, CONTENT_RANGE, CONTENT_TYPE};
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && requested > 0 {
        return Err(DownloadError::InvalidRange);
    }
    if !status.is_success() {
        return Err(DownloadError::HttpStatus(status));
    }
    let headers = response.headers();
    if headers
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(DownloadError::InvalidRange);
    }
    match status {
        reqwest::StatusCode::OK if !headers.contains_key(CONTENT_RANGE) => Ok(0),
        reqwest::StatusCode::PARTIAL_CONTENT if requested > 0 && requested < expected => {
            let range = format!("bytes {requested}-{}/{expected}", expected - 1);
            let mut values = headers.get_all(CONTENT_RANGE).iter();
            if values
                .next()
                .is_some_and(|v| v.as_bytes() == range.as_bytes())
                && values.next().is_none()
                && !headers.get_all(CONTENT_TYPE).iter().any(|v| {
                    v.to_str()
                        .is_ok_and(|s| s.to_ascii_lowercase().starts_with("multipart/"))
                })
                && response
                    .content_length()
                    .is_none_or(|size| size == expected - requested)
            {
                Ok(requested)
            } else {
                Err(DownloadError::InvalidRange)
            }
        }
        _ => Err(DownloadError::InvalidRange),
    }
}

/// Progress callback shared with the task that runs the download.
pub type ProgressCallback = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

/// Stream `url` into `dest`, accepting exactly `expected_size` bytes.
///
/// Writes go to `<dest>.part`, which is renamed to `dest` only after the
/// full size arrived. Only the signed MSIX can resume a partial; ordinary
/// downloads restart cleanly on every retry. HTTP errors (except a rejected
/// range) and overflows are not retried.
///
/// File writes are synchronous buffered writes, as in the rest of the
/// download code; they are short compared with the network waits.
pub async fn download_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_size: u64,
    options: &DownloadOptions,
    on_progress: &(dyn Fn(u64) + Sync),
) -> Result<(), DownloadError> {
    let url =
        reqwest::Url::parse(url).map_err(|error| DownloadError::InvalidUrl(error.to_string()))?;
    if options.require_https && url.scheme() != "https" {
        return Err(DownloadError::InsecureUrl);
    }
    let host = url.host_str().unwrap_or_default().to_string();
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| DownloadError::Io(format!("无法创建下载目录：{error}")))?;
    }
    let part = partial_path(dest);
    log::info!("[download] 开始下载 host={host} bytes={expected_size}");
    let mut retries = 0_u32;
    let elapsed = Instant::now();
    loop {
        let started = Instant::now();
        let mut timing = options
            .log_phase_timings
            .then(|| AttemptTiming::new(retries + 1));
        let attempt = download_attempt(
            client,
            &url,
            &part,
            expected_size,
            options,
            on_progress,
            timing.as_mut(),
        )
        .await;
        if let Some(timing) = timing {
            timing.log(attempt.is_ok());
        }
        let Err(error) = attempt else {
            break;
        };
        // The attempt has returned, so its file handle is closed already.
        let interrupted = error.is_retryable()
            || (options.resume_verified_package
                && matches!(error, DownloadError::SizeMismatch { .. }));
        let keep = options.resume_verified_package && interrupted;
        if !keep {
            discard_partial(&part);
        }
        let budget_left = started.elapsed() < options.total_timeout;
        let reset_range =
            options.resume_verified_package && matches!(error, DownloadError::InvalidRange);
        if (interrupted || reset_range) && budget_left && retries < options.max_retries {
            retries += 1;
            log::warn!("[download] host={host} 第 {retries} 次重试，上次失败：{error}");
            on_progress(if keep {
                resume_offset(&part, expected_size)
            } else {
                0
            });
            tokio::time::sleep(options.retry_delay.saturating_mul(retries)).await;
            continue;
        }
        log::warn!("[download] host={host} 下载失败：{error}");
        return Err(if retries > 0 {
            DownloadError::Retried {
                retries,
                last: Box::new(error),
            }
        } else {
            error
        });
    }
    if let Err(error) = publish(&part, dest) {
        discard_partial(&part);
        return Err(error);
    }
    log::info!(
        "[download] 下载完成 host={host} bytes={expected_size} retries={retries} elapsed_ms={}",
        elapsed.elapsed().as_millis()
    );
    Ok(())
}

struct AttemptTiming {
    attempt: u32,
    started: Instant,
    headers: Option<Instant>,
    first_body_chunk: Option<Instant>,
    accepted_offset: Option<u64>,
}

impl AttemptTiming {
    fn new(attempt: u32) -> Self {
        Self {
            attempt,
            started: Instant::now(),
            headers: None,
            first_body_chunk: None,
            accepted_offset: None,
        }
    }

    fn duration_ms(value: Option<Duration>) -> String {
        value.map_or_else(|| "unknown".into(), |value| value.as_millis().to_string())
    }

    fn log(&self, success: bool) {
        // Reqwest gives us final response headers and application body reads,
        // not isolated DNS/TCP/TLS timings. A first chunk may already have
        // been buffered while opening the local file, so this isn't wire TTFB.
        let now = Instant::now();
        log::debug!(
            "[codex-download] attempt={} success={success} response_headers_ms={} first_body_chunk_ms={} body_stream_and_write_ms={} accepted_offset={} attempt_ms={}",
            self.attempt,
            Self::duration_ms(self.headers.map(|instant| instant.duration_since(self.started))),
            Self::duration_ms(self.first_body_chunk.map(|instant| instant.duration_since(self.started))),
            Self::duration_ms(self.first_body_chunk.map(|instant| now.duration_since(instant))),
            self.accepted_offset.map_or_else(|| "unknown".into(), |offset| offset.to_string()),
            now.duration_since(self.started).as_millis(),
        );
    }
}

async fn download_attempt(
    client: &reqwest::Client,
    url: &reqwest::Url,
    part: &Path,
    expected: u64,
    options: &DownloadOptions,
    on_progress: &(dyn Fn(u64) + Sync),
    mut timing: Option<&mut AttemptTiming>,
) -> Result<(), DownloadError> {
    let requested = if options.resume_verified_package {
        resume_offset(part, expected)
    } else {
        0
    };
    let mut request = client
        .get(url.clone())
        .header(reqwest::header::USER_AGENT, DOWNLOAD_USER_AGENT)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .timeout(options.total_timeout);
    if requested > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={requested}-"));
    }
    let request = request.send();
    let mut response = match tokio::time::timeout(options.stall_timeout, request).await {
        Err(_) => return Err(DownloadError::Stalled(options.stall_timeout)),
        Ok(Err(error)) => return Err(DownloadError::transport(&error)),
        Ok(Ok(response)) => response,
    };
    if let Some(timing) = timing.as_deref_mut() {
        timing.headers = Some(Instant::now());
    }
    if options.require_https && response.url().scheme() != "https" {
        return Err(DownloadError::InsecureUrl);
    }
    let offset = response_offset(&response, requested, expected)?;
    // Reject a wrong declared size before creating any file.
    if let Some(declared) = response.content_length() {
        if declared != expected - offset {
            return Err(DownloadError::DeclaredSize {
                expected: expected - offset,
                declared,
            });
        }
    }

    let file = open_partial(part, offset).await?;
    if let Some(timing) = timing.as_deref_mut() {
        timing.accepted_offset = Some(offset);
    }
    if requested > 0 {
        log::info!("[download] 续传 requested={requested} accepted={offset}");
        on_progress(offset);
    }
    let mut writer = std::io::BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
    let step = options.progress_step.max(1);
    let mut received = offset;
    let mut reported = offset;
    let mut reported_at = Instant::now();
    loop {
        let chunk = match tokio::time::timeout(options.stall_timeout, response.chunk()).await {
            Err(_) => return Err(DownloadError::Stalled(options.stall_timeout)),
            Ok(Err(error)) => return Err(DownloadError::transport(&error)),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => chunk,
        };
        let length = chunk.len() as u64;
        if length != 0 {
            if let Some(timing) = timing.as_deref_mut() {
                timing.first_body_chunk.get_or_insert_with(Instant::now);
            }
        }
        if length > expected.saturating_sub(received) {
            return Err(DownloadError::TooLarge { expected });
        }
        writer
            .write_all(&chunk)
            .map_err(|error| DownloadError::Io(format!("写入下载文件失败：{error}")))?;
        received += length;
        if received - reported >= step && reported_at.elapsed() >= options.progress_interval {
            reported = received;
            reported_at = Instant::now();
            on_progress(received);
        }
    }
    writer
        .flush()
        .map_err(|error| DownloadError::Io(format!("写入下载文件失败：{error}")))?;
    drop(writer);
    if received != expected {
        return Err(DownloadError::SizeMismatch {
            expected,
            actual: received,
        });
    }
    if reported != received {
        on_progress(received);
    }
    Ok(())
}

/// Wrapper for callers that already run on a blocking thread, such as a
/// `spawn_blocking` closure that holds the Codex runtime operation lock.
///
/// The download runs as a task on the shared Tauri runtime, where the HTTP
/// client's connections live; this thread only waits for its result. Call it
/// only from blocking threads: waiting here would stall an async worker.
pub fn download_to_file_blocking(
    client: reqwest::Client,
    url: String,
    dest: PathBuf,
    expected_size: u64,
    options: DownloadOptions,
    on_progress: ProgressCallback,
) -> Result<(), DownloadError> {
    let (sender, receiver) = std::sync::mpsc::channel();
    tauri::async_runtime::spawn(async move {
        let result =
            download_to_file(&client, &url, &dest, expected_size, &options, &*on_progress).await;
        // The receiver is gone only if the waiting thread was torn down.
        let _ = sender.send(result);
    });
    receiver
        .recv()
        .unwrap_or_else(|_| Err(DownloadError::Io("下载任务被意外中断，请重试".to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// What the loopback server does with one accepted connection.
    enum Reply {
        /// Read the request, then close without answering.
        Hangup,
        /// Send these bytes, then close.
        Send(Vec<u8>),
        /// Send these bytes, stay silent for the given time, then close.
        SendThenStall(Vec<u8>, Duration),
    }

    struct TestServer {
        url: String,
        connections: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    /// A raw HTTP/1.1 server on 127.0.0.1 that answers one connection per
    /// scripted reply. Raw sockets give exact control over Content-Length,
    /// early closes and silences, which a framework server would normalize.
    fn serve(replies: Vec<Reply>) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                let head = read_request_head(&mut stream);
                recorded.lock().unwrap().push(head);
                match reply {
                    Reply::Hangup => {}
                    Reply::Send(bytes) => {
                        let _ = stream.write_all(&bytes);
                        let _ = stream.flush();
                    }
                    Reply::SendThenStall(bytes, pause) => {
                        let _ = stream.write_all(&bytes);
                        let _ = stream.flush();
                        std::thread::sleep(pause);
                    }
                }
            }
        });
        TestServer {
            url: format!("http://{address}/payload.bin"),
            connections,
            requests,
        }
    }

    fn read_request_head(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") && request.len() < 64 * 1024 {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        String::from_utf8_lossy(&request).to_ascii_lowercase()
    }

    fn http_response(status: &str, content_length: Option<usize>, body: &[u8]) -> Vec<u8> {
        let mut head = format!(
            "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: application/octet-stream\r\n"
        );
        if let Some(length) = content_length {
            head.push_str(&format!("content-length: {length}\r\n"));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn payload(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8).collect()
    }

    /// The shared client follows system and environment proxies, and other
    /// tests in this binary set HTTP_PROXY; loopback requests must go direct.
    fn loopback_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build a proxy-less client")
    }

    fn test_options() -> DownloadOptions {
        DownloadOptions {
            total_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(10),
            max_retries: 0,
            retry_delay: Duration::from_millis(10),
            progress_step: 256,
            progress_interval: Duration::ZERO,
            require_https: false,
            resume_verified_package: false,
            log_phase_timings: false,
        }
    }

    fn resumable_options() -> DownloadOptions {
        DownloadOptions {
            resume_verified_package: true,
            ..test_options()
        }
    }

    fn range_response(headers: &str, body: &str) -> Reply {
        Reply::Send(
            format!("HTTP/1.1 206 Partial Content\r\nconnection: close\r\n{headers}\r\n\r\n{body}")
                .into_bytes(),
        )
    }

    #[tokio::test]
    async fn attempt_timing_distinguishes_headers_from_a_missing_body() {
        let dir = tempfile::tempdir().expect("tempdir");
        let client = loopback_client();
        let options = test_options();
        for (reply, expected_headers, expected_body) in [
            (Reply::Hangup, false, false),
            (Reply::Send(http_response("200 OK", None, b"")), true, false),
            (
                Reply::Send(http_response("200 OK", Some(4), b"test")),
                true,
                true,
            ),
        ] {
            let server = serve(vec![reply]);
            let url = reqwest::Url::parse(&server.url).unwrap();
            let mut timing = AttemptTiming::new(1);
            let result = download_attempt(
                &client,
                &url,
                &dir.path().join("package.part"),
                4,
                &options,
                &|_| {},
                Some(&mut timing),
            )
            .await;
            assert_eq!(result.is_ok(), expected_body);
            assert_eq!(timing.headers.is_some(), expected_headers);
            assert_eq!(timing.first_body_chunk.is_some(), expected_body);
            if let (Some(headers), Some(body)) = (timing.headers, timing.first_body_chunk) {
                assert!(timing.started <= headers && headers <= body);
                assert_eq!(timing.accepted_offset, Some(0));
            }
        }
        assert_eq!(AttemptTiming::duration_ms(None), "unknown");
        assert_eq!(AttemptTiming::duration_ms(Some(Duration::ZERO)), "0");
    }

    #[tokio::test]
    async fn interrupted_msix_resumes_with_a_validated_suffix_on_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let dest = codex_cache_path(dir.path(), &"a".repeat(64)).unwrap();
        let server = serve(vec![
            Reply::Send(http_response("200 OK", None, b"abc")),
            range_response("Content-Range: bytes 3-5/6\r\nContent-Length: 3", "def"),
        ]);
        let client = loopback_client();
        let opts = resumable_options();
        let first = download_to_file(&client, &server.url, &dest, 6, &opts, &|_| {}).await;
        assert!(matches!(
            first,
            Err(DownloadError::SizeMismatch { actual: 3, .. })
        ));
        assert!(!dest.exists());
        assert_eq!(std::fs::read(partial_path(&dest)).unwrap(), b"abc");
        let progress = Mutex::new(Vec::new());
        download_to_file(&client, &server.url, &dest, 6, &opts, &|n| {
            progress.lock().unwrap().push(n)
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef");
        assert!(!partial_path(&dest).exists());
        assert_eq!(*progress.lock().unwrap(), [3, 6]);
        let requests = server.requests.lock().unwrap();
        assert!(!requests[0].contains("range:"));
        assert!(requests[1].contains("\r\nrange: bytes=3-\r\n"));
        assert!(requests[1].contains("\r\naccept-encoding: identity\r\n"));
    }

    #[tokio::test]
    async fn ignores_a_stale_prefix_if_server_returns_full_body_or_rejects_range() {
        for rejected in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("payload.Msix");
            std::fs::write(partial_path(&dest), b"wrong").unwrap();
            let mut replies = Vec::new();
            if rejected {
                replies.push(Reply::Send(http_response(
                    "416 Range Not Satisfiable",
                    Some(0),
                    b"",
                )));
            }
            replies.push(Reply::Send(http_response("200 OK", Some(6), b"abcdef")));
            let server = serve(replies);
            let opts = DownloadOptions {
                max_retries: 1,
                ..resumable_options()
            };
            download_to_file(&loopback_client(), &server.url, &dest, 6, &opts, &|_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef");
            let requests = server.requests.lock().unwrap();
            assert!(requests[0].contains("range: bytes=5-"));
            if rejected {
                assert_eq!(requests.len(), 2);
                assert!(!requests[1].contains("range:"));
            }
        }
    }

    #[tokio::test]
    async fn rejects_mismatched_or_ambiguous_partial_responses_before_publication() {
        for header in [
            "Content-Range: bytes 2-5/6",
            "Content-Range: bytes 3-4/6",
            "Content-Range: bytes 3-5/7",
            "Content-Range: bytes 3-5/*",
            "Content-Range: bytes 3-5/6\r\nContent-Length: 2",
            "Content-Range: bytes 3-5/6\r\nContent-Range: bytes 3-5/6",
            "Content-Range: bytes 3-5/6\r\nContent-Encoding: gzip",
            "Content-Range: bytes 3-5/6\r\nContent-Type: multipart/byteranges",
            "Content-Length: 3",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("payload.Msix");
            std::fs::write(partial_path(&dest), b"abc").unwrap();
            let server = serve(vec![range_response(header, "def")]);
            let outcome = download_to_file(
                &loopback_client(),
                &server.url,
                &dest,
                6,
                &resumable_options(),
                &|_| {},
            )
            .await;
            assert!(
                matches!(outcome, Err(DownloadError::InvalidRange)),
                "{header}: {outcome:?}"
            );
            assert_nothing_left(&dest);
        }
    }

    #[tokio::test]
    async fn never_writes_through_an_existing_hard_link_while_resuming() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("payload.Msix");
        let other = dir.path().join("keep.bin");
        std::fs::write(&other, b"abc").unwrap();
        std::fs::hard_link(&other, partial_path(&dest)).unwrap();
        let server = serve(vec![range_response("Content-Range: bytes 3-5/6", "def")]);
        download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            6,
            &resumable_options(),
            &|_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef");
        assert_eq!(std::fs::read(&other).unwrap(), b"abc");
    }

    #[test]
    fn msix_cache_uses_pinned_digest_and_prunes_only_its_own_previous_files() {
        let dir = tempfile::tempdir().unwrap();
        for key in ["", "../bad", &"x".repeat(64)] {
            assert!(codex_cache_path(dir.path(), key).is_err());
        }
        let old = codex_cache_path(dir.path(), &"a".repeat(64)).unwrap();
        let custom = dir.path().join("chimera-msix-v1-personal.Msix");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(partial_path(&old), b"old partial").unwrap();
        std::fs::write(&custom, b"keep").unwrap();
        let active = codex_cache_path(dir.path(), &"B".repeat(64)).unwrap();
        assert_nothing_left(&old);
        std::fs::write(partial_path(&active), b"active").unwrap();
        assert_eq!(
            codex_cache_path(dir.path(), &"b".repeat(64)).unwrap(),
            active
        );
        assert_eq!(std::fs::read(partial_path(&active)).unwrap(), b"active");
        assert_eq!(std::fs::read(custom).unwrap(), b"keep");
    }

    fn assert_nothing_left(dest: &Path) {
        assert!(!dest.exists(), "no destination file may be published");
        assert!(
            !partial_path(dest).exists(),
            "no partial file may be left behind"
        );
    }

    #[test]
    fn production_defaults_match_the_package_download_contract() {
        let options = DownloadOptions::default();
        assert_eq!(options.total_timeout, Duration::from_secs(7200));
        assert_eq!(options.stall_timeout, Duration::from_secs(60));
        assert_eq!(options.max_retries, 2);
        assert_eq!(options.progress_step, 512 * 1024);
        assert!(options.progress_interval > Duration::ZERO);
        assert!(options.require_https);
    }

    #[tokio::test]
    async fn downloads_the_exact_size_and_reports_progress_up_to_the_total() {
        let body = payload(4096);
        let server = serve(vec![Reply::Send(http_response(
            "200 OK",
            Some(body.len()),
            &body,
        ))]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("downloads").join("package.bin");
        let seen = Mutex::new(Vec::new());
        let on_progress = |downloaded: u64| seen.lock().expect("progress log").push(downloaded);

        download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            body.len() as u64,
            &test_options(),
            &on_progress,
        )
        .await
        .expect("download succeeds");

        assert_eq!(std::fs::read(&dest).expect("read download"), body);
        assert!(!partial_path(&dest).exists());
        let progress = seen.lock().expect("progress log").clone();
        assert_eq!(progress.last().copied(), Some(body.len() as u64));
        assert!(
            progress.windows(2).all(|pair| pair[0] <= pair[1]),
            "{progress:?}"
        );
        assert!(
            progress.len() <= body.len() / 256 + 1,
            "progress must be throttled: {progress:?}"
        );
    }

    #[tokio::test]
    async fn rejects_a_declared_size_above_the_expected_size_before_writing() {
        let body = payload(2048);
        let server = serve(vec![Reply::Send(http_response(
            "200 OK",
            Some(body.len()),
            &body,
        ))]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let calls = AtomicUsize::new(0);
        let on_progress = |_: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
        };

        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            1024,
            &test_options(),
            &on_progress,
        )
        .await
        .expect_err("an oversized declaration must be rejected");

        assert!(
            matches!(
                error,
                DownloadError::DeclaredSize {
                    expected: 1024,
                    declared: 2048
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("超过预期"), "{error}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "nothing may be written or reported"
        );
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn aborts_a_stream_that_overflows_without_content_length() {
        let body = payload(4096);
        let server = serve(vec![Reply::Send(http_response("200 OK", None, &body))]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");

        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            1000,
            &test_options(),
            &|_: u64| {},
        )
        .await
        .expect_err("an overflowing stream must be aborted");

        assert!(
            matches!(error, DownloadError::TooLarge { expected: 1000 }),
            "{error:?}"
        );
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn rejects_bodies_shorter_than_the_expected_size() {
        let body = payload(500);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");

        // The server simply stops early on a close-delimited body.
        let server = serve(vec![Reply::Send(http_response("200 OK", None, &body))]);
        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            1000,
            &test_options(),
            &|_: u64| {},
        )
        .await
        .expect_err("a short body must be rejected");
        assert!(
            matches!(
                error,
                DownloadError::SizeMismatch {
                    expected: 1000,
                    actual: 500
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("不完整"), "{error}");
        assert_nothing_left(&dest);

        // A smaller declared size is refused before any byte is written.
        let server = serve(vec![Reply::Send(http_response(
            "200 OK",
            Some(body.len()),
            &body,
        ))]);
        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            1000,
            &test_options(),
            &|_: u64| {},
        )
        .await
        .expect_err("a smaller declared size must be rejected");
        assert!(
            matches!(
                error,
                DownloadError::DeclaredSize {
                    expected: 1000,
                    declared: 500
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("不符"), "{error}");
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn reports_http_errors_in_plain_text_and_clears_stale_partial_files() {
        for (status, code) in [
            ("404 Not Found", 404_u16),
            ("500 Internal Server Error", 500),
        ] {
            let server = serve(vec![Reply::Send(http_response(
                status,
                Some(7),
                b"missing",
            ))]);
            let dir = tempfile::tempdir().expect("tempdir");
            let dest = dir.path().join("package.bin");
            // A partial file left by an interrupted older run must go too.
            std::fs::write(partial_path(&dest), b"stale").expect("seed a stale partial file");

            let error = download_to_file(
                &loopback_client(),
                &server.url,
                &dest,
                7,
                &test_options(),
                &|_: u64| {},
            )
            .await
            .expect_err("an HTTP error status must fail the download");

            assert!(
                matches!(&error, DownloadError::HttpStatus(found) if found.as_u16() == code),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(message.contains(&format!("HTTP {code}")), "{message}");
            assert!(message.starts_with("服务器返回"), "{message}");
            assert_nothing_left(&dest);
        }
    }

    #[tokio::test]
    async fn gives_up_when_the_connection_stalls() {
        let mut reply = http_response("200 OK", Some(1000), b"");
        reply.extend_from_slice(&payload(10));
        let server = serve(vec![Reply::SendThenStall(reply, Duration::from_secs(6))]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let options = DownloadOptions {
            stall_timeout: Duration::from_millis(400),
            ..test_options()
        };

        let started = Instant::now();
        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            1000,
            &options,
            &|_: u64| {},
        )
        .await
        .expect_err("a silent connection must time out");

        assert!(matches!(error, DownloadError::Stalled(_)), "{error:?}");
        assert!(error.to_string().contains("400 毫秒"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stall detection must not wait for the server to close"
        );
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn retries_a_transport_failure_from_a_clean_start() {
        let body = payload(2048);
        let server = serve(vec![
            Reply::Hangup,
            Reply::Send(http_response("200 OK", Some(body.len()), &body)),
        ]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let options = DownloadOptions {
            max_retries: 2,
            ..test_options()
        };
        let seen = Mutex::new(Vec::new());
        let on_progress = |downloaded: u64| seen.lock().expect("progress log").push(downloaded);

        download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            body.len() as u64,
            &options,
            &on_progress,
        )
        .await
        .expect("the second attempt succeeds");

        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(&dest).expect("read download"), body);
        assert!(!partial_path(&dest).exists());
        let progress = seen.lock().expect("progress log").clone();
        assert_eq!(
            progress.first().copied(),
            Some(0),
            "a retry resets progress"
        );
        assert_eq!(progress.last().copied(), Some(body.len() as u64));
    }

    #[tokio::test]
    async fn stops_after_the_retry_budget_is_used() {
        let server = serve(vec![Reply::Hangup, Reply::Hangup]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let options = DownloadOptions {
            max_retries: 1,
            ..test_options()
        };

        let error = download_to_file(
            &loopback_client(),
            &server.url,
            &dest,
            100,
            &options,
            &|_: u64| {},
        )
        .await
        .expect_err("every attempt fails");

        assert!(
            matches!(&error, DownloadError::Retried { retries: 1, last }
                if matches!(**last, DownloadError::Transport { .. })),
            "{error:?}"
        );
        assert!(error.to_string().contains("已自动重试 1 次"), "{error}");
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn describes_refused_connections_in_chinese() {
        // Reserve a port, then free it so the connection is refused.
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a port");
        let address = listener.local_addr().expect("listener address");
        drop(listener);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");

        let error = download_to_file(
            &loopback_client(),
            &format!("http://{address}/payload.bin"),
            &dest,
            100,
            &test_options(),
            &|_: u64| {},
        )
        .await
        .expect_err("a refused connection fails");

        assert!(
            matches!(
                error,
                DownloadError::Transport {
                    retryable: true,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().starts_with("无法连接到服务器"), "{error}");
        assert!(!error.to_string().contains("payload.bin"), "{error}");
        assert_nothing_left(&dest);
    }

    /// The download client's redirect policy refuses a plain-HTTP hop and the
    /// refusal is final: retrying would hit the same redirect.
    #[tokio::test]
    async fn the_download_redirect_policy_refuses_a_plain_http_hop() {
        let target = serve(vec![Reply::Send(http_response("200 OK", Some(4), b"evil"))]);
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nconnection: close\r\nlocation: {}\r\ncontent-length: 0\r\n\r\n",
            target.url
        );
        let start = serve(vec![
            Reply::Send(redirect.clone().into_bytes()),
            Reply::Send(redirect.into_bytes()),
        ]);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(crate::proxy::http_client::https_only_redirect_policy())
            .build()
            .expect("build client");
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let options = DownloadOptions {
            max_retries: 1,
            ..test_options()
        };

        let error = download_to_file(&client, &start.url, &dest, 4, &options, &|_: u64| {})
            .await
            .expect_err("a plain-HTTP hop must be refused");

        assert!(
            matches!(
                error,
                DownloadError::Transport {
                    retryable: false,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().starts_with("服务器重定向无效"), "{error}");
        assert_eq!(start.connections.load(Ordering::SeqCst), 1, "not retried");
        assert_eq!(target.connections.load(Ordering::SeqCst), 0);
        assert_nothing_left(&dest);
    }

    #[tokio::test]
    async fn refuses_plain_http_when_https_is_required() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let options = DownloadOptions {
            require_https: true,
            ..test_options()
        };

        let error = download_to_file(
            &loopback_client(),
            "http://127.0.0.1:9/payload.bin",
            &dest,
            10,
            &options,
            &|_: u64| {},
        )
        .await
        .expect_err("plain HTTP must be refused");

        assert!(matches!(error, DownloadError::InsecureUrl), "{error:?}");
        assert_nothing_left(&dest);
    }

    #[test]
    fn blocking_wrapper_drives_the_download_from_a_plain_thread() {
        let body = payload(1024);
        let server = serve(vec![Reply::Send(http_response(
            "200 OK",
            Some(body.len()),
            &body,
        ))]);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("package.bin");
        let reported = Arc::new(AtomicUsize::new(0));
        let last = reported.clone();
        let on_progress: ProgressCallback = Arc::new(move |downloaded: u64| {
            last.store(downloaded as usize, Ordering::SeqCst);
        });

        // Runs on a plain test thread, like a `spawn_blocking` closure: the
        // download itself runs as a task on the shared runtime.
        download_to_file_blocking(
            loopback_client(),
            server.url.clone(),
            dest.clone(),
            body.len() as u64,
            test_options(),
            on_progress,
        )
        .expect("blocking download succeeds");

        assert_eq!(std::fs::read(&dest).expect("read download"), body);
        assert!(!partial_path(&dest).exists());
        assert_eq!(reported.load(Ordering::SeqCst), body.len());

        // Failures come back through the same channel. Reserve a port and
        // free it again so the connection is refused.
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a port");
        let address = listener.local_addr().expect("listener address");
        drop(listener);
        let error = download_to_file_blocking(
            loopback_client(),
            format!("https://{address}/never.bin"),
            dir.path().join("never.bin"),
            1,
            DownloadOptions {
                require_https: true,
                ..test_options()
            },
            Arc::new(|_: u64| {}),
        )
        .expect_err("an unreachable server fails");
        assert!(
            matches!(error, DownloadError::Transport { .. }),
            "{error:?}"
        );
        assert!(!dir.path().join("never.bin").exists());
    }
}
