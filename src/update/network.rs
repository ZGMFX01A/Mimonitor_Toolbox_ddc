//! 自动更新网络传输层。镜像仅作为不可信的字节传输通道，
//! 元数据签名由调用方校验，本模块负责断点续传与完整可执行文件 SHA-256 校验。
use reqwest::{header, Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;

/// 默认 GitHub 加速镜像前缀（仅作为可选回退通道，不影响 Ed25519 + SHA-256 校验）
pub const DEFAULT_MIRROR: &str = "https://gh-proxy.org/";
const METADATA_LIMIT: usize = 1024 * 1024;
const METADATA_TIMEOUT: Duration = Duration::from_secs(6);
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(15 * 60);

pub fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

pub fn run<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime = runtime()?;
    let result = runtime.block_on(future);
    // 防止系统 DNS 阻塞调用拖慢更新线程退出，有界关闭运行时
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

/// 轮询取消令牌并丢弃未完成的请求 Future，确保 DNS/连接/读取阶段均可快速响应取消
async fn cancellable<T>(future: impl Future<Output = Result<T>>, cancel: &AtomicBool) -> Result<T> {
    tokio::pin!(future);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        tokio::select! {
            value = &mut future => return value,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

pub struct Transport {
    client: Client,
    prefixes: Vec<String>,
}

#[derive(Clone, Copy)]
pub struct Expected<'a> {
    pub size: u64,
    pub sha256: &'a str,
}

/// 校验并规范化镜像前缀：仅接受无凭据、无查询参数的 HTTPS URL
pub fn normalize_mirror_prefix(value: &str) -> Result<String> {
    let mut u = reqwest::Url::parse(value.trim()).map_err(|_| "更新镜像 URL 格式无效")?;
    if u.scheme() != "https"
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err("更新镜像必须为不含用户名/密码与查询参数的 HTTPS 地址".into());
    }
    if !u.path().ends_with('/') {
        u.set_path(&format!("{}/", u.path()));
    }
    Ok(u.to_string())
}

impl Transport {
    pub fn new(mirrors: &[String]) -> Result<Self> {
        let mut prefixes = vec![String::new()];
        for value in mirrors.iter().filter(|s| !s.trim().is_empty()).take(3) {
            let prefix = normalize_mirror_prefix(value)?;
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
        let client = Client::builder()
            .https_only(true)
            .user_agent(format!("MimonitorToolbox/{}", env!("APP_VERSION")))
            .connect_timeout(Duration::from_secs(4))
            .read_timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::limited(6))
            .referer(false)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client, prefixes })
    }

    fn urls(&self, original: &str, preferred: usize) -> Vec<(usize, String)> {
        let mut out: Vec<_> = self
            .prefixes
            .iter()
            .enumerate()
            .map(|(i, prefix)| (i, format!("{prefix}{original}")))
            .collect();
        out.sort_by_key(|(i, _)| usize::from(*i != preferred));
        out
    }

    /// 依次尝试直连与镜像拉取元数据；仅当调用方 `accept` 校验通过（如 Ed25519 验签通过）才采纳
    pub async fn metadata<T>(
        &self,
        url: &str,
        cancel: &AtomicBool,
        accept: impl Fn(&[u8]) -> Result<T>,
    ) -> Result<(T, usize)> {
        let mut errors = Vec::new();
        for (route, url) in self.urls(url, 0) {
            let result = cancellable(
                async {
                    let mut response = self
                        .client
                        .get(&url)
                        .header(header::ACCEPT, "application/vnd.github+json")
                        .header(header::CACHE_CONTROL, "no-cache")
                        .timeout(METADATA_TIMEOUT)
                        .send()
                        .await
                        .and_then(Response::error_for_status)
                        .map_err(|e| e.to_string())?;
                    let mut data = Vec::new();
                    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                        if data.len().saturating_add(chunk.len()) > METADATA_LIMIT {
                            return Err("更新元数据响应超过 1MB 上限".into());
                        }
                        data.extend_from_slice(&chunk);
                    }
                    accept(&data)
                },
                cancel,
            )
            .await;
            match result {
                Ok(v) => return Ok((v, route)),
                Err(e) => {
                    if cancel.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    errors.push(format!("route {route}: {e}"));
                }
            }
        }
        Err(format!("更新检查暂时无法连接：{}", errors.join("; ")))
    }

    /// 支持按签名 SHA-256 断点续传与跨路由切换，完整通过大小与 SHA-256 校验后才返回成功
    pub async fn download(
        &self,
        url: &str,
        preferred: usize,
        partial: &Path,
        expected: Expected<'_>,
        cancel: &AtomicBool,
        progress: impl Fn(u64),
    ) -> Result<()> {
        cancellable(
            async {
                tokio::time::timeout(
                    DOWNLOAD_LIMIT,
                    self.download_inner(url, preferred, partial, expected, cancel, &progress),
                )
                .await
                .map_err(|_| "下载超出总时间限制，已保留断点文件，可稍后继续".to_owned())?
            },
            cancel,
        )
        .await
    }

    async fn download_inner(
        &self,
        url: &str,
        preferred: usize,
        partial: &Path,
        expected: Expected<'_>,
        cancel: &AtomicBool,
        progress: &impl Fn(u64),
    ) -> Result<()> {
        let Expected {
            size,
            sha256: digest,
        } = expected;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(partial)
            .map_err(|e| e.to_string())?;
        if file.metadata().map_err(|e| e.to_string())?.len() >= size {
            if matches_file(partial, size, digest)? {
                progress(size);
                return Ok(());
            }
            file.set_len(0).map_err(|e| e.to_string())?;
        }
        let routes = self.urls(url, preferred);
        let mut unavailable = HashSet::new();
        let mut errors = Vec::new();
        for round in 0..3 {
            for (route, url) in &routes {
                if cancel.load(Ordering::Acquire) {
                    return Err("cancelled".into());
                }
                if unavailable.contains(route) {
                    continue;
                }
                let offset = file.metadata().map_err(|e| e.to_string())?.len();
                progress(offset);
                let result = async {
                    let mut request = self
                        .client
                        .get(url)
                        .header(header::ACCEPT_ENCODING, "identity");
                    if offset > 0 {
                        request = request.header(header::RANGE, format!("bytes={offset}-"));
                    }
                    let response = request.send().await.map_err(|e| e.to_string())?;
                    if matches!(response.status().as_u16(), 403 | 404 | 429) {
                        unavailable.insert(*route);
                    }
                    self.receive(response, &mut file, offset, size, progress)
                        .await
                }
                .await;
                match result {
                    Ok(()) if matches_file(partial, size, digest)? => {
                        file.sync_all().map_err(|e| e.to_string())?;
                        progress(size);
                        return Ok(());
                    }
                    Ok(()) => {
                        // 若某镜像返回了损坏或过期缓存，清零重下避免污染后续续传
                        file.set_len(0).map_err(|e| e.to_string())?;
                        errors.push(format!("route {route}: 哈希不匹配，已重置从头重试"));
                    }
                    Err(e) => {
                        if matches_file(partial, size, digest)? {
                            file.sync_all().map_err(|e| e.to_string())?;
                            progress(size);
                            return Ok(());
                        }
                        errors.push(format!("route {route}: {e}"));
                    }
                }
            }
            if unavailable.len() == routes.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300 * (1 << round))).await;
        }
        Err(format!("下载未完成，重试将自动续传：{}", errors.join("; ")))
    }

    async fn receive(
        &self,
        mut response: Response,
        file: &mut File,
        offset: u64,
        size: u64,
        progress: &impl Fn(u64),
    ) -> Result<()> {
        let status = response.status();
        let header_text = |name| response.headers().get(name).and_then(|s| s.to_str().ok());
        let (start, end) = body_range(
            status.as_u16(),
            header_text(header::CONTENT_RANGE),
            offset,
            size,
        )?;
        if header_text(header::CONTENT_TYPE).is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("text/html") || v.contains("application/json")
        }) {
            return Err("下载端点返回了网页或 JSON 而非可执行文件".into());
        }
        if header_text(header::CONTENT_ENCODING).is_some_and(|v| v != "identity") {
            return Err("下载响应使用了意外的压缩编码".into());
        }
        if response
            .content_length()
            .is_some_and(|n| n != end - start + 1)
        {
            return Err("响应 Content-Length 与签名大小不符".into());
        }
        if status == StatusCode::OK {
            // 服务端忽略了 Range 请求：从 0 字节覆盖写入，防止重复拼接两个 EXE
            file.set_len(0).map_err(|e| e.to_string())?;
        }
        file.seek(SeekFrom::Start(start))
            .map_err(|e| e.to_string())?;
        let mut n = start;
        let mut last = Instant::now();
        let began = Instant::now();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if n.saturating_add(chunk.len() as u64) > end + 1 {
                file.set_len(start).map_err(|e| e.to_string())?;
                return Err("下载响应体积超过签名上限".into());
            }
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            n += chunk.len() as u64;
            if last.elapsed() >= Duration::from_millis(150) || n == size {
                progress(n);
                last = Instant::now();
            }
            if self.prefixes.len() > 1
                && began.elapsed() >= Duration::from_secs(12)
                && (n - start) as f64 / began.elapsed().as_secs_f64() < 16_384.0
            {
                return Err("当前路线速度过慢，正在保留已下载数据并切换路线".into());
            }
        }
        if n != size {
            return Err("响应提前结束，准备续传剩余字节".into());
        }
        Ok(())
    }
}

fn body_range(status: u16, range: Option<&str>, offset: u64, size: u64) -> Result<(u64, u64)> {
    if size == 0 || offset >= size {
        return Err("无效的下载偏移量".into());
    }
    if status == 200 {
        return Ok((0, size - 1));
    }
    if status != 206 {
        return Err(format!("下载 HTTP {status}"));
    }
    let (span, total) = range
        .and_then(|s| s.strip_prefix("bytes "))
        .and_then(|s| s.split_once('/'))
        .ok_or("缺少或无效的 Content-Range 头")?;
    let (a, b) = span.split_once('-').ok_or("无效的字节范围格式")?;
    let start = a.parse::<u64>().map_err(|_| "无效的起始字节")?;
    let end = b.parse::<u64>().map_err(|_| "无效的结束字节")?;
    if start != offset || end < start || end >= size || total.parse::<u64>().ok() != Some(size) {
        return Err("Content-Range 与签名可执行文件不匹配".into());
    }
    Ok((start, end))
}

fn matches_file(path: &Path, size: u64, digest: &str) -> Result<bool> {
    if fs::metadata(path).map_err(|e| e.to_string())?.len() != size {
        return Ok(false);
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut b = [0u8; 65536];
    loop {
        let n = file.read(&mut b).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(hex::encode(h.finalize()).eq_ignore_ascii_case(digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn strict_ranges_and_ignored_range_restart() {
        assert_eq!(body_range(200, None, 3, 10).unwrap(), (0, 9));
        assert_eq!(
            body_range(206, Some("bytes 3-9/10"), 3, 10).unwrap(),
            (3, 9)
        );
        for r in [
            None,
            Some("bytes 0-9/10"),
            Some("bytes 3-11/12"),
            Some("bytes 4-3/10"),
            Some("bytes 3-9/*"),
        ] {
            assert!(body_range(206, r, 3, 10).is_err());
        }
        assert!(body_range(416, None, 3, 10).is_err());
    }

    #[test]
    fn mirrors_are_optional_and_never_receive_credentials() {
        assert!(normalize_mirror_prefix("http://mirror.example").is_err());
        assert!(normalize_mirror_prefix("https://user:secret@mirror.example").is_err());
        assert!(normalize_mirror_prefix("https://mirror.example/?token=x").is_err());
        assert_eq!(
            normalize_mirror_prefix("https://mirror.example/base").unwrap(),
            "https://mirror.example/base/"
        );
        let n = Transport::new(&[]).unwrap();
        assert_eq!(
            n.urls("https://github.com/file", 0),
            vec![(0, "https://github.com/file".into())]
        );
    }

    fn server(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut data = Vec::new();
                let mut byte = [0u8];
                while !data.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    data.push(byte[0]);
                }
                requests.push(String::from_utf8(data).unwrap());
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        (url, thread)
    }

    fn local_transport() -> Transport {
        Transport {
            client: Client::builder().no_proxy().build().unwrap(),
            prefixes: vec![String::new()],
        }
    }

    #[test]
    fn interrupted_transfer_resumes_from_actual_bytes() {
        let (url, server) = server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc".into(),
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef".into(),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("part");
        runtime()
            .unwrap()
            .block_on(local_transport().download(
                &url,
                0,
                &part,
                Expected {
                    size: 6,
                    sha256: &hex::encode(Sha256::digest(b"abcdef")),
                },
                &AtomicBool::new(false),
                |_| {},
            ))
            .unwrap();
        assert_eq!(fs::read(part).unwrap(), b"abcdef");
        let requests = server.join().unwrap();
        assert!(requests[1].to_lowercase().contains("range: bytes=3-"));
    }

    #[test]
    fn invalid_success_metadata_falls_through_to_the_next_route() {
        let (direct, a) = server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nforged".into(),
        ]);
        let (mirror, b) = server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\napproved".into(),
        ]);
        let mut t = local_transport();
        t.prefixes.push(mirror);
        let (value, route) = runtime()
            .unwrap()
            .block_on(t.metadata(&direct, &AtomicBool::new(false), |bytes| {
                if bytes == b"approved" {
                    Ok("accepted")
                } else {
                    Err("invalid signature fixture".into())
                }
            }))
            .unwrap();
        assert_eq!((value, route), ("accepted", 1));
        a.join().unwrap();
        b.join().unwrap();
    }
}
