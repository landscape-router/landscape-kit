mod body;
mod retry;

use std::path::Path;
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};
use semver::Version;
use url::Url;

#[cfg(test)]
use super::AssetEncoding;
pub(crate) use super::archive::{
    MAX_DECOMPRESSED_BYTES, decompress_zstd, extract_frontend_archive, extract_static_archive,
};
use super::{Asset, RepositoryError};
use crate::interaction::presentation::DownloadProgress;
use crate::proxy::{is_loopback_host, is_unspecified_host, is_valid_host};

use self::body::{read_body_limited, write_asset_response};
pub(crate) use self::retry::is_retryable_request_error;
use self::retry::{RETRY_AFTER_LIMIT, jitter_seed, rate_limit_wait, retryable_status};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const ASSET_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const METADATA_BODY_LIMIT: u64 = 10 * 1024 * 1024;
pub(crate) const MAX_ATTEMPTS: usize = 3;
pub(crate) const MAX_REDIRECTS: usize = 5;

/// 具名双通道客户端:按目标地址分流,代理语义互不影响。
#[derive(Debug)]
struct ClientPair {
    /// 首次外部请求才读取代理配置，回环下载和来源格式校验不依赖配置文件。
    external: tokio::sync::OnceCell<Client>,
    /// 回环直连专用:禁用全部代理。目标是本机(`127.0.0.1`/`localhost`/`::1`,
    /// 见 [`is_loopback_host`])时使用,否则用户 shell 里的代理变量会把本机
    /// 请求也劫持进代理,本地 http 仓库与健康探测随之误报失败。
    loopback: Client,
    #[cfg(test)]
    resolve_override: Option<(String, std::net::SocketAddr)>,
}

impl ClientPair {
    fn new() -> Result<Self, RepositoryError> {
        Ok(Self {
            external: tokio::sync::OnceCell::new(),
            loopback: build_client(
                true,
                #[cfg(test)]
                None,
            )?,
            #[cfg(test)]
            resolve_override: None,
        })
    }

    async fn pick(&self, url: &Url) -> Result<&Client, RepositoryError> {
        if !is_valid_host(url.host_str()) {
            return Err(RepositoryError::UnsafeUrl("URL host is invalid".into()));
        }
        if is_unspecified_host(url.host_str()) {
            return Err(RepositoryError::UnsafeUrl(
                "URL host must not be an unspecified address".into(),
            ));
        }
        if is_loopback_host(url.host_str()) {
            Ok(&self.loopback)
        } else {
            self.external
                .get_or_try_init(|| async {
                    build_client(
                        false,
                        #[cfg(test)]
                        self.resolve_override.as_ref(),
                    )
                })
                .await
        }
    }
}

fn build_client(
    direct: bool,
    #[cfg(test)] resolve_override: Option<&(String, std::net::SocketAddr)>,
) -> Result<Client, RepositoryError> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.stop();
            }
            // 重定向只在本通道内跟随:URL 安全校验之外,跳转目标的回环性必须
            // 与通道一致——外部通道不得借重定向进入回环,直连通道不得外发,
            // 跨界跳转按 3xx 原样返回上层报错(见 docs/network/proxy.md)。
            if validate_network_url(attempt.url()).is_err()
                || is_loopback_host(attempt.url().host_str()) != direct
            {
                return attempt.stop();
            }
            attempt.follow()
        }));
    if direct {
        builder = builder.no_proxy();
    } else if let Some(rules) = crate::deployment::config::load_proxy()
        .and_then(|section| section.rules())
        .map_err(RepositoryError::ProxyConfig)?
    {
        builder = builder.no_proxy();
        for rule in rules {
            builder = builder.proxy(rule);
        }
    }
    #[cfg(test)]
    if let Some((domain, addr)) = resolve_override {
        builder = builder.resolve(domain, *addr);
    }
    builder.build().map_err(RepositoryError::BuildClient)
}

#[derive(Debug)]
pub(crate) struct DownloadClient {
    clients: ClientPair,
    retry_delays: [Duration; 2],
    jitter_max: Duration,
}

impl DownloadClient {
    pub(crate) fn new() -> Result<Self, RepositoryError> {
        Ok(Self {
            clients: ClientPair::new()?,
            retry_delays: [Duration::from_secs(1), Duration::from_secs(2)],
            jitter_max: Duration::from_millis(250),
        })
    }

    /// 元数据请求：总超时 60 秒、响应体上限 10 MiB、最多 3 次尝试。
    /// `allow_missing` 为 true 时 HTTP 404 返回 `Ok(None)`。
    pub(crate) async fn get_metadata(
        &self,
        url: Url,
        headers: HeaderMap,
        allow_missing: bool,
    ) -> Result<Option<(HeaderMap, Vec<u8>)>, RepositoryError> {
        let mut seed = jitter_seed();
        for attempt in 0..MAX_ATTEMPTS {
            let response = match self
                .send_once(url.clone(), headers.clone(), METADATA_TIMEOUT)
                .await
            {
                Ok(response) => response,
                Err(error) if error.is_retryable() && attempt < MAX_ATTEMPTS - 1 => {
                    self.sleep_backoff(attempt, &mut seed).await;
                    continue;
                }
                Err(error) => return Err(error),
            };

            let status = response.status();
            if let Some(retry_after) = rate_limit_wait(status, response.headers()) {
                if retry_after > RETRY_AFTER_LIMIT {
                    return Err(RepositoryError::RateLimited(retry_after));
                }
                if attempt < MAX_ATTEMPTS - 1 {
                    tokio::time::sleep(Duration::from_secs(retry_after) + self.jitter(&mut seed))
                        .await;
                    continue;
                }
                return Err(RepositoryError::UnexpectedStatus(status));
            }
            if retryable_status(status) && attempt < MAX_ATTEMPTS - 1 {
                self.sleep_backoff(attempt, &mut seed).await;
                continue;
            }
            if allow_missing && status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if status == StatusCode::UNAUTHORIZED {
                return Err(RepositoryError::InvalidToken);
            }
            if status != StatusCode::OK {
                return Err(RepositoryError::UnexpectedStatus(status));
            }

            let response_headers = response.headers().clone();
            match read_body_limited(response, METADATA_BODY_LIMIT).await {
                Ok(body) => return Ok(Some((response_headers, body))),
                Err(error) if error.is_retryable() && attempt < MAX_ATTEMPTS - 1 => {
                    self.sleep_backoff(attempt, &mut seed).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("retry 循环必然返回")
    }

    /// 资产下载：总超时 30 分钟、连续 30 秒无数据视为超时、最多 3 次尝试。
    /// 每次尝试前删除不完整临时文件并从头下载，v1 不做 Range 续传。
    /// 成功后校验实际大小和 SHA-256。
    pub(crate) async fn download_asset(
        &self,
        version: &Version,
        asset: &Asset,
        label: &str,
        temp_path: &Path,
    ) -> Result<(), RepositoryError> {
        let mut seed = jitter_seed();
        for attempt in 0..MAX_ATTEMPTS {
            let _ = tokio::fs::remove_file(temp_path).await;
            let response = match self
                .send_once(asset.url.clone(), HeaderMap::new(), ASSET_TIMEOUT)
                .await
            {
                Ok(response) => response,
                Err(error) if error.is_retryable() && attempt < MAX_ATTEMPTS - 1 => {
                    self.sleep_backoff(attempt, &mut seed).await;
                    continue;
                }
                Err(error) => return Err(error),
            };

            let status = response.status();
            if let Some(retry_after) = rate_limit_wait(status, response.headers()) {
                if retry_after > RETRY_AFTER_LIMIT {
                    return Err(RepositoryError::RateLimited(retry_after));
                }
                if attempt < MAX_ATTEMPTS - 1 {
                    tokio::time::sleep(Duration::from_secs(retry_after) + self.jitter(&mut seed))
                        .await;
                    continue;
                }
                return Err(RepositoryError::UnexpectedStatus(status));
            }
            if retryable_status(status) && attempt < MAX_ATTEMPTS - 1 {
                self.sleep_backoff(attempt, &mut seed).await;
                continue;
            }
            if status != StatusCode::OK {
                return Err(RepositoryError::UnexpectedStatus(status));
            }

            let mut progress = DownloadProgress::new(label, asset.size);
            match write_asset_response(version, asset, temp_path, response, &mut progress).await {
                Ok(()) => {
                    progress.finish();
                    return Ok(());
                }
                Err(error) if error.is_retryable() && attempt < MAX_ATTEMPTS - 1 => {
                    progress.abandon_retrying();
                    let _ = tokio::fs::remove_file(temp_path).await;
                    self.sleep_backoff(attempt, &mut seed).await;
                }
                Err(error) => {
                    progress.abandon_failed();
                    let _ = tokio::fs::remove_file(temp_path).await;
                    return Err(error);
                }
            }
        }
        unreachable!("retry 循环必然返回")
    }

    async fn send_once(
        &self,
        url: Url,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<Response, RepositoryError> {
        self.clients
            .pick(&url)
            .await?
            .get(url)
            .headers(headers)
            .timeout(timeout)
            .send()
            .await
            .map_err(RepositoryError::Request)
    }

    async fn sleep_backoff(&self, attempt: usize, seed: &mut u64) {
        let delay = self.retry_delays[attempt] + self.jitter(seed);
        tokio::time::sleep(delay).await;
    }

    fn jitter(&self, seed: &mut u64) -> Duration {
        let mut x = *seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *seed = x;
        let max = self.jitter_max.as_millis().max(1) as u64;
        Duration::from_millis((x % max).max(1))
    }

    pub(crate) fn with_retry_timing(mut self, delays: [Duration; 2], jitter_max: Duration) -> Self {
        self.retry_delays = delays;
        self.jitter_max = jitter_max;
        self
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn validate_network_url(url: &Url) -> Result<(), RepositoryError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RepositoryError::UnsafeUrl(
            "URL must not contain a username or password".into(),
        ));
    }
    if !is_valid_host(url.host_str()) {
        return Err(RepositoryError::UnsafeUrl("URL host is invalid".into()));
    }
    if is_unspecified_host(url.host_str()) {
        return Err(RepositoryError::UnsafeUrl(
            "URL host must not be an unspecified address".into(),
        ));
    }

    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url.host_str()) => Ok(()),
        "http" => Err(RepositoryError::UnsafeUrl(
            "HTTP is only allowed for localhost or loopback addresses".into(),
        )),
        scheme => Err(RepositoryError::UnsafeUrl(format!(
            "unsupported URL scheme {scheme}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use reqwest::header::HeaderMap;
    use semver::Version;
    use sha2::{Digest, Sha256};
    use url::Url;

    use super::super::AssetEncoding;
    use super::*;

    struct TestTempDir(std::path::PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("lkit-download-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&dir).expect("创建临时测试目录");
            Self(dir)
        }

        fn join(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn head(status: u16, reason: &str, body_len: usize) -> String {
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
        )
    }

    fn head_with(status: u16, reason: &str, body_len: usize, extra: &str) -> String {
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {body_len}\r\n{extra}Connection: close\r\n\r\n"
        )
    }

    fn start_server<F>(handler: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(usize) -> (String, Vec<u8>) + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 测试服务器");
        let addr = listener.local_addr().expect("读取测试服务器地址");
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 8192];
                if stream.read(&mut buffer).is_err() {
                    continue;
                }
                let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let (head, body) = handler(count);
                if stream.write_all(head.as_bytes()).is_err() {
                    continue;
                }
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn fast_client() -> DownloadClient {
        DownloadClient::new()
            .expect("构建客户端")
            .with_retry_timing(
                [Duration::from_millis(10), Duration::from_millis(10)],
                Duration::from_millis(1),
            )
    }

    fn fast_client_resolving(domain: &str, addr: std::net::SocketAddr) -> DownloadClient {
        let resolve_override = Some((domain.to_owned(), addr));
        DownloadClient {
            clients: ClientPair {
                external: tokio::sync::OnceCell::new(),
                loopback: build_client(true, resolve_override.as_ref()).expect("构建回环客户端"),
                resolve_override,
            },
            retry_delays: [Duration::from_millis(10), Duration::from_millis(10)],
            jitter_max: Duration::from_millis(1),
        }
    }

    fn start_trap() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 陷阱监听器");
        let addr = listener.local_addr().expect("读取陷阱地址");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        (addr, hits)
    }

    #[test]
    fn validates_loopback_and_rejects_unspecified_network_urls() {
        for allowed in [
            "http://127.0.0.1:9000/repository.json",
            "http://127.0.0.2:9000/repository.json",
            "http://[::1]:9000/repository.json",
            "http://[0:0:0:0:0:0:0:1]:9000/repository.json",
            "http://[::ffff:127.0.0.1]:9000/repository.json",
            "http://localhost:9000/repository.json",
            "http://LOCALHOST.:9000/repository.json",
            "http://api.localhost:9000/repository.json",
            "https://example.com/repository.json",
        ] {
            let url = Url::parse(allowed).unwrap();
            assert!(
                validate_network_url(&url).is_ok(),
                "{allowed} 应通过 URL 安全校验"
            );
        }

        for rejected in [
            "http://0.0.0.0:9000/repository.json",
            "https://0.0.0.0:6443/repository.json",
            "http://[::]:9000/repository.json",
            "https://[::]:6443/repository.json",
            "http://[::ffff:0.0.0.0]:9000/repository.json",
            "https://[::ffff:0.0.0.0]:6443/repository.json",
            "http://.localhost:9000/repository.json",
            "https://.localhost:6443/repository.json",
            "http://foo..localhost:9000/repository.json",
            "https://foo..localhost:6443/repository.json",
            "https://localhost..:6443/repository.json",
            "https://foo~bar.localhost:6443/repository.json",
        ] {
            let url = Url::parse(rejected).unwrap();
            assert!(
                matches!(
                    validate_network_url(&url),
                    Err(RepositoryError::UnsafeUrl(_))
                ),
                "{rejected} 应被 URL 安全校验拒绝"
            );
        }
    }

    #[tokio::test]
    async fn routes_loopback_targets_to_the_direct_client() {
        let pair = ClientPair::new().expect("构建双通道客户端");
        let loopback_urls = [
            Url::parse("http://127.0.0.1:9000/repository/file.txt").unwrap(),
            Url::parse("http://127.0.0.2:9000/repository/file.txt").unwrap(),
            Url::parse("http://localhost:9000/file.txt").unwrap(),
            Url::parse("http://LOCALHOST.:9000/file.txt").unwrap(),
            Url::parse("http://api.localhost:9000/file.txt").unwrap(),
            Url::parse("http://[::1]:9000/file.txt").unwrap(),
            Url::parse("http://[0:0:0:0:0:0:0:1]:9000/file.txt").unwrap(),
            Url::parse("https://[::ffff:127.0.0.1]:6443/file.txt").unwrap(),
        ];
        for url in &loopback_urls {
            assert!(
                std::ptr::eq(pair.pick(url).await.unwrap(), &pair.loopback),
                "{url} 应走回环直连通道"
            );
        }
        for unspecified in [
            "https://0.0.0.0:6443/file.txt",
            "https://[::]:6443/file.txt",
            "https://[::ffff:0.0.0.0]:6443/file.txt",
        ] {
            let url = Url::parse(unspecified).unwrap();
            assert!(
                matches!(pair.pick(&url).await, Err(RepositoryError::UnsafeUrl(_))),
                "{unspecified} 不应进入任一出站通道"
            );
        }
        assert!(pair.external.get().is_none());
        let dir = std::env::temp_dir().join(format!("lkit-route-{}", uuid::Uuid::now_v7()));
        let _guard = crate::deployment::layout::test_territory(&dir);
        let external = Url::parse("https://github.com/ThisSeanZhang/landscape/releases")
            .expect("解析外部 URL");
        assert!(std::ptr::eq(
            pair.pick(&external).await.unwrap(),
            pair.external.get().unwrap()
        ));
    }

    #[tokio::test]
    async fn follows_redirects_within_the_same_boundary() {
        let (target, _) = start_server(|_| (head(200, "OK", 2), b"ok".to_vec()));
        let target_port: std::net::SocketAddr =
            target.strip_prefix("http://").unwrap().parse().unwrap();
        let redirect_target = if TcpListener::bind("[::1]:0").is_ok() {
            format!("http://[::ffff:127.0.0.1]:{}/file", target_port.port())
        } else {
            format!("{target}/file")
        };
        let (base, _) = start_server(move |_| {
            (
                head_with(302, "Found", 0, &format!("Location: {redirect_target}\r\n")),
                Vec::new(),
            )
        });
        let client = fast_client();
        let url = Url::parse(&format!("{base}/start")).unwrap();
        let Some((_, body)) = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .expect("同边界重定向应被跟随")
        else {
            panic!("元数据缺失");
        };
        assert_eq!(body, b"ok");
    }

    #[tokio::test]
    async fn refuses_redirects_crossing_the_loopback_boundary() {
        let (trap_addr, trap_hits) = start_trap();
        for target in [
            format!("https://external.example:{}/file", trap_addr.port()),
            format!("http://0.0.0.0:{}/file", trap_addr.port()),
            format!("https://0.0.0.0:{}/file", trap_addr.port()),
        ] {
            let location = format!("Location: {target}\r\n");
            let (base, requests) =
                start_server(move |_| (head_with(302, "Found", 0, &location), Vec::new()));
            let client = fast_client_resolving("external.example", trap_addr);
            let url = Url::parse(&format!("{base}/start")).unwrap();
            let error = client
                .get_metadata(url, HeaderMap::new(), false)
                .await
                .expect_err("回环向外部或未指定地址的重定向应被拒绝");
            assert!(
                matches!(error, RepositoryError::UnexpectedStatus(status) if status == StatusCode::FOUND),
                "{target} 跨界重定向应按 3xx 原样返回,实际: {error:?}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            assert_eq!(trap_hits.load(Ordering::SeqCst), 0, "{target} 不应被连接");
        }
    }

    #[tokio::test]
    async fn refuses_external_redirects_to_loopback_and_unspecified_hosts() {
        use crate::deployment::{config, layout};
        use crate::proxy::{ProxyMode, ProxySection};

        let dir = std::env::temp_dir().join(format!("lkit-redir-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&dir);
        config::save_proxy(&ProxySection {
            mode: ProxyMode::Direct,
            ..Default::default()
        })
        .unwrap();

        let (trap_addr, trap_hits) = start_trap();
        let port = trap_addr.port();
        for target in [
            format!("https://127.0.0.1:{port}/secret"),
            "https://127.0.0.2:1/secret".to_owned(),
            format!("https://[::ffff:127.0.0.1]:{port}/secret"),
            "https://[0:0:0:0:0:0:0:1]:1/secret".to_owned(),
            "https://localhost.:1/secret".to_owned(),
            "https://api.localhost:1/secret".to_owned(),
            "https://.localhost:1/secret".to_owned(),
            "https://foo..localhost:1/secret".to_owned(),
            "https://localhost..:1/secret".to_owned(),
            "https://foo~bar.localhost:1/secret".to_owned(),
            format!("https://0.0.0.0:{port}/secret"),
            "https://[::]:1/secret".to_owned(),
            "https://[::ffff:0.0.0.0]:1/secret".to_owned(),
        ] {
            let location = format!("Location: {target}\r\n");
            let (base, requests) =
                start_server(move |_| (head_with(302, "Found", 0, &location), Vec::new()));
            let origin_addr: std::net::SocketAddr =
                base.strip_prefix("http://").unwrap().parse().unwrap();
            let client = fast_client_resolving("origin.example", origin_addr);
            let url = Url::parse(&format!(
                "http://origin.example:{}/start",
                origin_addr.port()
            ))
            .unwrap();
            let error = client
                .get_metadata(url, HeaderMap::new(), false)
                .await
                .expect_err("外部向回环或未指定地址的重定向应被拒绝");
            assert!(
                matches!(error, RepositoryError::UnexpectedStatus(status) if status == StatusCode::FOUND),
                "{target} 应按 3xx 原样终止而非跟随连接,实际: {error:?}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{target}");
            assert_eq!(trap_hits.load(Ordering::SeqCst), 0, "{target} 不应触发连接");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bounded_redirect_loop_returns_the_redirect_response() {
        let location = Arc::new(std::sync::Mutex::new(String::new()));
        let next = location.clone();
        let (base, requests) = start_server(move |_| {
            let target = next.lock().expect("读取重定向目标").clone();
            (
                head_with(302, "Found", 0, &format!("Location: {target}/hop\r\n")),
                Vec::new(),
            )
        });
        location
            .lock()
            .expect("写入重定向目标")
            .clone_from(&format!("{base}/hop"));
        let client = fast_client();
        let url = Url::parse(&format!("{base}/start")).unwrap();
        let error = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .expect_err("重定向循环应有界结束");
        assert!(
            matches!(error, RepositoryError::UnexpectedStatus(status) if status == StatusCode::FOUND),
            "达到上限后应返回 3xx,实际: {error:?}"
        );
        assert!(
            requests.load(Ordering::SeqCst) <= MAX_REDIRECTS + 1,
            "重定向请求数应不超过上限+1,实际: {}",
            requests.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn retries_5xx_then_succeeds() {
        let (base, requests) = start_server(|count| {
            if count == 1 {
                (head(503, "Service Unavailable", 5), b"retry".to_vec())
            } else {
                (head(200, "OK", 2), b"ok".to_vec())
            }
        });
        let client = fast_client();
        let url = Url::parse(&format!("{base}/metadata.json")).unwrap();
        let Some((_, body)) = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .unwrap()
        else {
            panic!("元数据缺失")
        };
        assert_eq!(body, b"ok");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn does_not_retry_4xx() {
        let (base, requests) = start_server(|_| (head(404, "Not Found", 7), b"missing".to_vec()));
        let client = fast_client();
        let url = Url::parse(&format!("{base}/missing.json")).unwrap();
        let error = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .unwrap_err();
        assert!(matches!(error, RepositoryError::UnexpectedStatus(_)));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn allows_missing_metadata() {
        let (base, requests) = start_server(|_| (head(404, "Not Found", 7), b"missing".to_vec()));
        let client = fast_client();
        let url = Url::parse(&format!("{base}/missing.json")).unwrap();
        let result = client
            .get_metadata(url, HeaderMap::new(), true)
            .await
            .unwrap();
        assert!(result.is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rejects_rate_limited_with_long_retry_after() {
        let (base, requests) = start_server(|_| {
            let body = b"limited".to_vec();
            (
                head_with(429, "Too Many Requests", body.len(), "Retry-After: 120\r\n"),
                body,
            )
        });
        let client = fast_client();
        let url = Url::parse(&format!("{base}/limited")).unwrap();
        let error = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .unwrap_err();
        assert!(matches!(error, RepositoryError::RateLimited(120)));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn waits_short_retry_after_then_succeeds() {
        let (base, requests) = start_server(|count| {
            let body = if count == 1 {
                b"limited".to_vec()
            } else {
                b"ok".to_vec()
            };
            if count == 1 {
                (
                    head_with(429, "Too Many Requests", body.len(), "Retry-After: 0\r\n"),
                    body,
                )
            } else {
                (head(200, "OK", body.len()), body)
            }
        });
        let client = fast_client();
        let url = Url::parse(&format!("{base}/limited")).unwrap();
        let Some((_, body)) = client
            .get_metadata(url, HeaderMap::new(), false)
            .await
            .unwrap()
        else {
            panic!("元数据缺失")
        };
        assert_eq!(body, b"ok");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn downloads_asset_and_verifies() {
        let payload = b"landscape-webserver payload".to_vec();
        let sha256 = hex(&Sha256::digest(&payload));
        let payload_for_server = payload.clone();
        let (base, requests) = start_server(move |count| {
            if count == 1 {
                (head(503, "Service Unavailable", 5), b"retry".to_vec())
            } else {
                (
                    head(200, "OK", payload_for_server.len()),
                    payload_for_server.clone(),
                )
            }
        });
        let client = fast_client();
        let asset = Asset::checked(
            Url::parse(&format!("{base}/landscape-webserver-x86_64.zst")).unwrap(),
            sha256,
            payload.len() as u64,
            AssetEncoding::Identity,
        )
        .unwrap();
        let version = Version::parse("0.19.2").unwrap();
        let temp_dir = TestTempDir::new("verify");
        let temp = temp_dir.join("lkit-download-test.zst");
        client
            .download_asset(&version, &asset, "test asset", &temp)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&temp).unwrap(), payload);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn rejects_size_mismatch() {
        let payload = b"actual-size-does-not-match".to_vec();
        let payload_for_server = payload.clone();
        let (base, _) = start_server(move |_| {
            (
                head(200, "OK", payload_for_server.len()),
                payload_for_server.clone(),
            )
        });
        let client = fast_client();
        let asset = Asset::checked(
            Url::parse(&format!("{base}/asset")).unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            3,
            AssetEncoding::Identity,
        )
        .unwrap();
        let version = Version::parse("0.19.2").unwrap();
        let temp_dir = TestTempDir::new("size");
        let temp = temp_dir.join("lkit-download-size.bin");
        let error = client
            .download_asset(&version, &asset, "test asset", &temp)
            .await
            .unwrap_err();
        assert!(matches!(error, RepositoryError::AssetSizeMismatch { .. }));
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn rejects_sha256_mismatch_and_removes_temp() {
        let payload = b"payload".to_vec();
        let payload_for_server = payload.clone();
        let (base, _) = start_server(move |_| {
            (
                head(200, "OK", payload_for_server.len()),
                payload_for_server.clone(),
            )
        });
        let client = fast_client();
        let asset = Asset::checked(
            Url::parse(&format!("{base}/asset")).unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            payload.len() as u64,
            AssetEncoding::Identity,
        )
        .unwrap();
        let version = Version::parse("0.19.2").unwrap();
        let temp_dir = TestTempDir::new("sha256");
        let temp = temp_dir.join("lkit-download-test.bin");
        let error = client
            .download_asset(&version, &asset, "test asset", &temp)
            .await
            .unwrap_err();
        assert!(matches!(error, RepositoryError::AssetSha256Mismatch { .. }));
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn external_requests_use_configured_proxy_and_reload_for_new_clients() {
        use crate::deployment::{config, layout};
        use crate::proxy::{ProxyMode, ProxySection};
        use tokio::io::AsyncReadExt;

        // All destinations, including a potential direct connection, terminate
        // at temporary loopback listeners. Inspect only the first protocol bytes.
        let dir = std::env::temp_dir().join(format!("lkit-proxy-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&dir);
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let port = origin_addr.port();
        let url = Url::parse(&format!("https://origin.example:{port}/")).unwrap();
        let http_proxy = format!("http://{}", proxy.local_addr().unwrap());
        let socks_proxy = format!("socks5h://{}", proxy.local_addr().unwrap());
        for (mode, bypass, override_https, expected) in [
            (ProxyMode::Manual, "", true, b"CONNECT ".as_slice()),
            (ProxyMode::Manual, "origin.example", true, &[0x16]),
            (ProxyMode::Manual, "*", true, &[0x16]),
            (ProxyMode::Direct, "", true, &[0x16]),
            (ProxyMode::Manual, "", false, &[5, 1, 0]),
        ] {
            let section = ProxySection {
                mode,
                https: override_https.then(|| http_proxy.clone()),
                all: Some(if override_https {
                    format!("http://{origin_addr}")
                } else {
                    socks_proxy.clone()
                }),
                no_proxy: (!bypass.is_empty())
                    .then(|| bypass.to_owned())
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            config::save_proxy(&section).unwrap();
            let client = fast_client_resolving("origin.example", origin_addr);
            let request = client.send_once(url.clone(), HeaderMap::new(), Duration::from_secs(2));
            // Direct TLS starts with a handshake record (0x16), HTTP tunnels
            // start with CONNECT and SOCKS5 offers unauthenticated mode.
            let listener = if expected[0] == 0x16 { &origin } else { &proxy };
            let inspect = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut prefix = vec![0; expected.len()];
                socket.read_exact(&mut prefix).await.unwrap();
                assert_eq!(prefix, expected);
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                let (response, ()) = tokio::join!(request, inspect);
                assert!(response.is_err());
            })
            .await
            .unwrap();
        }
        std::fs::write(layout::territory_config_file(), "[proxy]\nhttps='bad-url'").unwrap();
        let pair = ClientPair::new().unwrap();
        assert!(matches!(
            pair.pick(&url).await,
            Err(RepositoryError::ProxyConfig(_))
        ));
        assert!(
            pair.pick(&Url::parse("http://localhost/").unwrap())
                .await
                .is_ok()
        );
        assert!(
            pair.pick(&Url::parse("https://[::ffff:127.0.0.1]/").unwrap())
                .await
                .is_ok()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
