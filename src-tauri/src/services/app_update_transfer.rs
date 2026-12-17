//! Resumable transport only. The Tauri updater's key and package signature,
//! not an HTTP validator or disk cache entry, determine whether bytes are usable.
use crate::security_limits::{is_link_or_reparse_point, read_limited};
use chimera_platform::lock::{LockError, LockGuard, OperationLock};
use reqwest::{header as h, Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const MAX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_HEADER: usize = 2048;
const MAX_AGE: Duration = Duration::from_secs(7 * 86400);

#[derive(Serialize, Deserialize)]
struct Partial {
    package: String,
    response_key: String,
    etag: String,
    total: u64,
}

struct Cache {
    path: PathBuf,
    _lock: LockGuard,
}

impl Cache {
    fn open(root: &Path) -> Result<Option<Self>, String> {
        if fs::create_dir_all(root).is_err() {
            return Ok(None);
        }
        let dir = root.join("self-update-v1");
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Ok(None),
            _ => {}
        }
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            return Ok(None);
        };
        if !meta.is_dir() || is_link_or_reparse_point(&meta) {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Ok(None);
            }
        }
        let lock_path = dir.join("transfer.lock");
        if fs::symlink_metadata(&lock_path)
            .is_ok_and(|m| !m.is_file() || is_link_or_reparse_point(&m))
        {
            return Ok(None);
        }
        let lock = match OperationLock::new(lock_path).try_acquire("chimera_update") {
            Ok(lock) => lock,
            Err(LockError::AlreadyHeld { .. }) => {
                return Err("已有更新下载正在进行，请稍后重试".into())
            }
            Err(_) => return Ok(None),
        };
        let cache = Self {
            path: dir.join("package.part"),
            _lock: lock,
        };
        // A crash during prefix replacement may leave a sibling scratch file.
        for entry in fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            if entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("package-next-").is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            }) && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Some(cache))
    }

    fn forget(&self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.is_file() && !is_link_or_reparse_point(&m))
        {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn read(&self, package: &str) -> Option<(Partial, Vec<u8>)> {
        let elapsed = SystemTime::now()
            .duration_since(fs::symlink_metadata(&self.path).ok()?.modified().ok()?)
            .ok()?;
        if elapsed > MAX_AGE {
            return None;
        }
        let mut bytes = read_limited(&self.path, MAX_BYTES + MAX_HEADER as u64).ok()?;
        let end = bytes.iter().take(MAX_HEADER).position(|b| *b == b'\n')?;
        let record: Partial = serde_json::from_slice(&bytes[..end]).ok()?;
        bytes.drain(..=end);
        let len = bytes.len() as u64;
        (record.package == package
            && strong_etag(&record.etag)
            && (1..record.total).contains(&len)
            && record.total <= MAX_BYTES)
            .then_some((record, bytes))
    }

    fn publish_prefix(&self, meta: &Partial, bytes: &[u8]) -> Option<fs::File> {
        let header = serde_json::to_vec(meta).ok()?;
        if header.len() >= MAX_HEADER {
            return None;
        }
        // Never append to an existing inode. Copy through a fresh private file,
        // then atomically replace the partial before writing further bytes.
        let mut fresh = tempfile::Builder::new()
            .prefix("package-next-")
            .tempfile_in(self.path.parent()?)
            .ok()?;
        fresh.write_all(&header).ok()?;
        fresh.write_all(b"\n").ok()?;
        fresh.write_all(bytes).ok()?;
        fresh.as_file().sync_all().ok()?;
        fresh.persist(&self.path).ok()
    }
}

fn strong_etag(value: &str) -> bool {
    value.len() <= 256
        && value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x7e)))
}

fn response_key(url: &Url) -> String {
    // Keep redirect credentials/query strings out of disk metadata and logs.
    // Bind to the same effective HTTPS origin and resource path.
    format!(
        "{:x}",
        Sha256::digest(format!(
            "{}\n{}",
            url.origin().ascii_serialization(),
            url.path()
        ))
    )
}

fn header(response: &Response, name: h::HeaderName) -> Option<&str> {
    let values = response.headers().get_all(name);
    let mut values = values.iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn valid_range(value: &str, offset: u64, total: u64) -> bool {
    offset > 0 && offset < total && value == format!("bytes {offset}-{}/{total}", total - 1)
}

fn valid_resume(response: &Response, meta: &Partial, offset: u64) -> bool {
    response.status() == StatusCode::PARTIAL_CONTENT
        && response_key(response.url()) == meta.response_key
        && header(response, h::ETAG) == Some(meta.etag.as_str())
        && header(response, h::CONTENT_RANGE)
            .is_some_and(|value| valid_range(value, offset, meta.total))
        && response
            .content_length()
            .is_none_or(|remaining| remaining == meta.total - offset)
}

pub(crate) async fn download_verified(
    update: &tauri_plugin_updater::Update,
    root: Option<PathBuf>,
    deadline: Duration,
    connect: Duration,
    stall: Duration,
    progress: impl FnMut(usize, Option<u64>, bool) + Send,
) -> Result<Vec<u8>, String> {
    let url = &update.download_url;
    if url.scheme() != "https" {
        return Err("更新包地址必须使用 HTTPS".into());
    }
    let client = Client::builder()
        // Preserve reqwest's normal proxy selection. No direct/proxy failover.
        .connect_timeout(connect)
        .read_timeout(stall)
        .timeout(deadline)
        .https_only(true)
        .build()
        .map_err(|_| "无法初始化更新下载")?;
    let cache = root.as_deref().map(Cache::open).transpose()?.flatten();
    let mut identity = Sha256::new();
    identity.update(update.version.as_bytes());
    identity.update([0]);
    identity.update(url.as_str().as_bytes());
    identity.update([0]);
    identity.update(update.signature.as_bytes());
    let package = format!("{:x}", identity.finalize());
    transfer_and_verify(&client, url, cache.as_ref(), package, progress, |bytes| {
        update.verify(bytes).is_ok()
    })
    .await
}

async fn transfer_and_verify(
    client: &Client,
    url: &Url,
    cache: Option<&Cache>,
    package: String,
    mut progress: impl FnMut(usize, Option<u64>, bool) + Send,
    verify: impl Fn(&[u8]) -> bool + Send,
) -> Result<Vec<u8>, String> {
    let (mut bytes, resumed) = stream(client, url, cache, package.clone(), |len, total| {
        progress(len, total, false)
    })
    .await?;
    if verify(&bytes) {
        return Ok(bytes);
    }
    if resumed {
        // The remote validator binds the tail to the previous representation,
        // not the integrity of the locally stored prefix. Retry exactly once
        // as a new observable generation, without reading or writing the cache.
        drop(bytes);
        progress(0, None, true);
        (bytes, _) = stream(client, url, None, package, |len, total| {
            progress(len, total, false)
        })
        .await?;
        if verify(&bytes) {
            return Ok(bytes);
        }
    }
    Err("更新包签名校验失败".into())
}

async fn stream(
    client: &Client,
    url: &Url,
    cache: Option<&Cache>,
    package: String,
    mut progress: impl FnMut(usize, Option<u64>) + Send,
) -> Result<(Vec<u8>, bool), String> {
    let mut prefix = cache.and_then(|cache| cache.read(&package));
    if prefix.is_none() {
        if let Some(cache) = cache {
            cache.forget();
        }
    }
    let request = || {
        client
            .get(url.clone())
            .header(h::USER_AGENT, "chimera-plus-plus")
            .header(h::ACCEPT, "application/octet-stream")
            .header(h::ACCEPT_ENCODING, "identity")
    };
    let mut response = if let Some((meta, bytes)) = &prefix {
        request()
            .header(h::RANGE, format!("bytes={}-", bytes.len()))
            .header(h::IF_RANGE, meta.etag.as_str())
            .send()
            .await
    } else {
        request().send().await
    }
    .map_err(|_| "更新下载连接中断，请重试")?;

    if prefix
        .as_ref()
        .is_some_and(|(meta, bytes)| !valid_resume(&response, meta, bytes.len() as u64))
    {
        if !matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
        ) {
            // Rate limits, proxy and server errors are not invalid validators.
            // Keep the partial, surface the error and let a later retry reuse it.
            return Err(format!(
                "更新下载服务返回 HTTP {}",
                response.status().as_u16()
            ));
        }
        prefix = None;
        if let Some(cache) = cache {
            cache.forget();
        }
        if response.status() != StatusCode::OK {
            response = request().send().await.map_err(|_| "无法重新下载更新包")?;
        }
    }
    if prefix.is_none()
        && (response.status() != StatusCode::OK
            || response.headers().contains_key(h::CONTENT_RANGE))
    {
        return Err(format!(
            "更新下载服务返回 HTTP {}",
            response.status().as_u16()
        ));
    }
    if response.url().scheme() != url.scheme()
        || (response.headers().contains_key(h::CONTENT_ENCODING)
            && header(&response, h::CONTENT_ENCODING) != Some("identity"))
    {
        if let Some(cache) = cache {
            cache.forget();
        }
        return Err("更新下载响应不符合传输要求".into());
    }
    let resumed = prefix.is_some();
    let (previous, mut bytes) =
        prefix.map_or((None, Vec::new()), |(meta, data)| (Some(meta), data));
    let total = previous
        .as_ref()
        .map(|p| p.total)
        .or_else(|| response.content_length());
    if total.is_some_and(|n| n == 0 || n > MAX_BYTES) {
        return Err("更新包大小超出限制".into());
    }
    let meta = previous.or_else(|| {
        let etag = header(&response, h::ETAG)
            .filter(|v| strong_etag(v))?
            .to_owned();
        Some(Partial {
            package,
            response_key: response_key(response.url()),
            etag,
            total: total?,
        })
    });
    let mut disk = cache
        .zip(meta.as_ref())
        .and_then(|(c, meta)| c.publish_prefix(meta, &bytes));
    if disk.is_none() {
        if let Some(cache) = cache {
            cache.forget();
        }
    }
    if !bytes.is_empty() {
        progress(bytes.len(), total);
    }
    loop {
        let Some(chunk) = response.chunk().await.map_err(|_| "更新下载中断，请重试")?
        else {
            break;
        };
        if chunk.len() as u64
            > total
                .unwrap_or(MAX_BYTES)
                .saturating_sub(bytes.len() as u64)
        {
            drop(disk);
            if let Some(cache) = cache {
                cache.forget();
            }
            return Err("更新包超过预期大小".into());
        }
        if disk
            .as_mut()
            .is_some_and(|file| file.write_all(&chunk).is_err())
        {
            drop(disk.take());
            if let Some(cache) = cache {
                cache.forget();
            }
        }
        let needed = bytes.len() + chunk.len();
        if needed > bytes.capacity() {
            let capacity = needed
                .max(bytes.capacity().saturating_mul(2))
                .min(MAX_BYTES as usize);
            bytes
                .try_reserve_exact(capacity - bytes.len())
                .map_err(|_| "更新下载内存不足，请重试")?;
        }
        bytes.extend_from_slice(&chunk);
        progress(chunk.len(), total);
    }
    drop(disk);
    if total.is_some_and(|n| n != bytes.len() as u64) {
        return Err("更新包下载不完整，请重试".into());
    }
    if let Some(cache) = cache {
        cache.forget();
    }
    if bytes.is_empty() {
        return Err("更新包为空".into());
    }
    Ok((bytes, resumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mock_server(responses: Vec<&'static str>) -> (Url, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "http://{}/self-package",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            responses
                .into_iter()
                .map(|response| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(3);
                    let mut socket = loop {
                        match listener.accept() {
                            Ok((socket, _)) => break socket,
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    && std::time::Instant::now() < deadline =>
                            {
                                std::thread::sleep(Duration::from_millis(5))
                            }
                            Err(e) => panic!("request was not received: {e}"),
                        }
                    };
                    // Winsock can inherit the listener's nonblocking mode. Use
                    // blocking request I/O with a deadline on every platform.
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut reader = BufReader::new(&socket);
                    let mut request = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        request.push_str(&line);
                    }
                    socket.write_all(response.as_bytes()).unwrap();
                    request.to_ascii_lowercase()
                })
                .collect()
        });
        (url, server)
    }

    #[tokio::test]
    async fn interrupted_transfer_resumes_after_reopen() {
        let (url, server) = mock_server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nETag: \"one\"\r\nConnection: close\r\n\r\nabcde",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nETag: \"one\"\r\nConnection: close\r\n\r\nfghij",
        ]);
        let temp = tempfile::tempdir().unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        {
            let cache = Cache::open(temp.path()).unwrap().unwrap();
            assert!(stream(&client, &url, Some(&cache), "vA".into(), |_, _| {})
                .await
                .is_err());
            assert_eq!(cache.read("vA").unwrap().1, b"abcde");
        }
        let cache = Cache::open(temp.path()).unwrap().unwrap();
        let mut parts = Vec::new();
        let result = stream(&client, &url, Some(&cache), "vA".into(), |n, _| {
            parts.push(n)
        })
        .await
        .unwrap();
        assert_eq!(result, (b"abcdefghij".to_vec(), true));
        assert_eq!(parts.first(), Some(&5));
        assert!(cache.read("vA").is_none());
        let requests = server.join().unwrap();
        assert!(!requests[0].contains("range:"));
        assert!(requests[1].contains("range: bytes=5-"));
        assert!(requests[1].contains("if-range: \"one\""));
    }

    #[tokio::test]
    async fn wrong_range_falls_back_without_mixing_prefix() {
        let (url, server) = mock_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-9/10\r\nContent-Length: 6\r\nETag: \"one\"\r\nConnection: close\r\n\r\nwrong!",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nETag: \"two\"\r\nConnection: close\r\n\r\nabcdefghij",
        ]);
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(temp.path()).unwrap().unwrap();
        let meta = Partial {
            package: "vA".into(),
            response_key: response_key(&url),
            etag: "\"one\"".into(),
            total: 10,
        };
        drop(cache.publish_prefix(&meta, b"wrong").unwrap());
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let bytes = stream(&client, &url, Some(&cache), "vA".into(), |_, _| {})
            .await
            .unwrap();
        assert_eq!(bytes, (b"abcdefghij".to_vec(), false));
        let requests = server.join().unwrap();
        assert!(requests[0].contains("range: bytes=5-"));
        assert!(!requests[1].contains("range:"));
    }

    #[tokio::test]
    async fn throttling_preserves_candidate_without_retrying_and_oversize_is_refused() {
        let (url, server) = mock_server(vec![
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 134217729\r\nConnection: close\r\n\r\n",
        ]);
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(temp.path()).unwrap().unwrap();
        let meta = Partial {
            package: "vA".into(),
            response_key: response_key(&url),
            etag: "\"one\"".into(),
            total: 10,
        };
        drop(cache.publish_prefix(&meta, b"abcde").unwrap());
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        assert!(stream(&client, &url, Some(&cache), "vA".into(), |_, _| {})
            .await
            .unwrap_err()
            .contains("429"));
        assert_eq!(cache.read("vA").unwrap().1, b"abcde");
        assert!(stream(&client, &url, None, "vB".into(), |_, _| {})
            .await
            .unwrap_err()
            .contains("大小"));
        let requests = server.join().unwrap();
        assert!(requests[0].contains("range: bytes=5-"));
        assert!(!requests[1].contains("range:"));
    }

    #[tokio::test]
    async fn damaged_resumed_prefix_is_retried_once_after_signature_rejection() {
        let (url, server) = mock_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nETag: \"one\"\r\nConnection: close\r\n\r\nfghij",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nETag: \"one\"\r\nConnection: close\r\n\r\nabcdefghij",
        ]);
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(temp.path()).unwrap().unwrap();
        let meta = Partial {
            package: "vA".into(),
            response_key: response_key(&url),
            etag: "\"one\"".into(),
            total: 10,
        };
        drop(cache.publish_prefix(&meta, b"wrong").unwrap());
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let mut restarts = 0;
        let verifier_calls = std::sync::atomic::AtomicUsize::new(0);
        use std::sync::atomic::Ordering::Relaxed;
        // This fixture checks policy/byte flow; production passes Update::verify.
        let bytes = transfer_and_verify(
            &client,
            &url,
            Some(&cache),
            "vA".into(),
            |_, _, reset| {
                restarts += usize::from(reset);
            },
            |bytes| {
                verifier_calls.fetch_add(1, Relaxed);
                bytes == b"abcdefghij"
            },
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"abcdefghij");
        assert_eq!(verifier_calls.load(Relaxed), 2);
        assert_eq!(restarts, 1);
        let requests = server.join().unwrap();
        assert!(requests[0].contains("range: bytes=5-"));
        assert!(!requests[1].contains("range:"));
    }

    #[tokio::test]
    async fn clean_signature_failure_never_retries() {
        let (url, server) = mock_server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong",
        ]);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let result = transfer_and_verify(
            &client,
            &url,
            None,
            "vA".into(),
            |_, _, reset| assert!(!reset),
            |_| false,
        )
        .await;
        assert_eq!(result.unwrap_err(), "更新包签名校验失败");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn range_and_validator_are_exact() {
        assert!(valid_range("bytes 5-9/10", 5, 10));
        for bad in [
            "bytes 4-9/10",
            "bytes 5-8/10",
            "bytes 5-9/11",
            "bytes 5-9/*",
        ] {
            assert!(!valid_range(bad, 5, 10));
        }
        assert!(strong_etag("\"good-tag\""));
        for bad in ["W/\"weak\"", "not-quoted", "\"with space\"", "\"a\nb\""] {
            assert!(!strong_etag(bad));
        }
    }
    #[test]
    fn partial_survives_reopen_but_not_version_change() {
        let root = tempfile::tempdir().unwrap();
        let meta = Partial {
            package: "vA".into(),
            response_key: "path".into(),
            etag: "\"strong\"".into(),
            total: 10,
        };
        {
            let cache = Cache::open(root.path()).unwrap().unwrap();
            let mut file = cache.publish_prefix(&meta, b"abc").unwrap();
            file.write_all(b"de").unwrap();
        }
        let cache = Cache::open(root.path()).unwrap().unwrap();
        assert!(cache.read("vB").is_none());
        let (_, bytes) = cache.read("vA").unwrap();
        assert_eq!(bytes, b"abcde");
        cache.forget();
        assert!(cache.read("vA").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn partial_read_and_cleanup_do_not_follow_links() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::open(root.path()).unwrap().unwrap();
        let other = root.path().join("other");
        fs::write(&other, b"preserve").unwrap();
        std::os::unix::fs::symlink(&other, &cache.path).unwrap();
        assert!(cache.read("vA").is_none());
        cache.forget();
        assert_eq!(fs::read(other).unwrap(), b"preserve");
    }

    #[test]
    fn bind_effective_origin_and_path_not_signed_query() {
        let key = |s| response_key(&Url::parse(s).unwrap());
        assert_eq!(
            key("https://example.test/a?q=old"),
            key("https://example.test/a?q=new")
        );
        assert_ne!(key("https://example.test/a"), key("https://example.test/b"));
        assert_ne!(key("https://example.test/a"), key("https://mirror.test/a"));
    }
}
