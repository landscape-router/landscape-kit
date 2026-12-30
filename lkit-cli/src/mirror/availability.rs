//! 镜像可用性探测：进入换源面板/交互选择时，并行探测每个镜像站上"当前发行版"
//! 的真实文件（apt 的 `dists/<代号>/Release`、dnf 的 `repodata/repomd.xml`、
//! pacman 的 `core/os/<架构>/core.db`），明确 404 判定为不可用（置灰不可选）；
//! 网络失败/超时/TLS 异常等无法确认的情况判定为未知（可选用，确认时警告）。
//!
//! 只读网络操作，不修改任何文件；探测结果按次缓存（面板会话内重复进入不重探）。
//! 探测 client 的代理分流语义见 `docs/network/proxy.md`。

use std::collections::HashMap;
use std::time::Duration;

use futures_util::future::join_all;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use url::Url;

use super::apt::parse::{is_ports_arch, runtime_arch};
use super::{Family, Host, MirrorName, mirror_host, paths};
use crate::proxy::{is_loopback_host, is_unspecified_host, is_valid_host};

/// 单镜像的可用性状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MirrorStatus {
    /// 探测命中（镜像提供当前发行版的仓库路径）。
    Available,
    /// 明确 404：该镜像不提供当前发行版仓库。
    Unavailable,
    /// 探测失败（离线/超时/TLS 等），无法确认。
    Unknown,
}

/// 探测超时：每个 URL 最多等待 2 秒；并行探测所有镜像，总耗时接近单次超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// 具名双通道客户端：按目标地址分流，代理语义互不影响。
struct ProbeClientPair {
    /// 代理通道：遵循与下载相同的配置。
    external: Client,
    /// 回环直连通道：禁用全部代理。当前镜像清单全部为外部站点，
    /// 该通道使探测与仓库下载的分流语义保持一致。
    loopback: Client,
}

impl ProbeClientPair {
    fn new() -> Option<Self> {
        Some(Self {
            external: build_client(
                false,
                #[cfg(test)]
                None,
            )?,
            loopback: build_client(
                true,
                #[cfg(test)]
                None,
            )?,
        })
    }

    #[cfg(test)]
    fn with_resolve_override(domain: &str, addr: std::net::SocketAddr) -> Option<Self> {
        Some(Self {
            external: build_client(false, Some((domain, addr)))?,
            loopback: build_client(true, Some((domain, addr)))?,
        })
    }

    fn pick(&self, url: &str) -> Option<&Client> {
        let parsed = Url::parse(url).ok()?;
        if !valid_probe_url(&parsed) {
            return None;
        }
        if is_loopback_host(parsed.host_str()) {
            Some(&self.loopback)
        } else {
            Some(&self.external)
        }
    }
}

fn valid_probe_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && is_valid_host(url.host_str())
        && !is_unspecified_host(url.host_str())
}

fn build_client(
    direct: bool,
    #[cfg(test)] resolve_override: Option<(&str, std::net::SocketAddr)>,
) -> Option<Client> {
    let mut builder = Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            // 与下载通道一致:重定向仅允许合法 HTTP(S) 无凭据目标,且不指向未指定地址或跨回环边界(docs/network/proxy.md)。
            let url = attempt.url();
            if !valid_probe_url(url) || is_loopback_host(url.host_str()) != direct {
                return attempt.error("blocked redirect");
            }
            attempt.follow()
        }))
        .user_agent(concat!("lkit/", env!("CARGO_PKG_VERSION")));
    if direct {
        builder = builder.no_proxy();
    } else if let Some(rules) = crate::deployment::config::load_proxy()
        .and_then(|section| section.rules())
        .ok()?
    {
        builder = builder.no_proxy();
        for rule in rules {
            builder = builder.proxy(rule);
        }
    }
    #[cfg(test)]
    if let Some((domain, addr)) = resolve_override {
        builder = builder.resolve(domain, addr);
    }
    builder.build().ok()
}

/// 一批探测共用代理配置、连接池和主机信息。
struct ProbeBatch<'a> {
    host: &'a Host,
    arch: String,
    releasever: Option<String>,
    clients: Option<ProbeClientPair>,
}

impl<'a> ProbeBatch<'a> {
    fn new(host: &'a Host) -> Self {
        Self {
            host,
            arch: runtime_arch(),
            releasever: releasever(),
            clients: ProbeClientPair::new(),
        }
    }

    async fn probe(&self, mirror: MirrorName) -> MirrorStatus {
        let Some(target) = mirror_host(mirror) else {
            return MirrorStatus::Available; // 官方源不探测。
        };
        let Some(pair) = &self.clients else {
            return MirrorStatus::Unknown;
        };
        let Some(urls) = urls_for(
            self.host.family,
            self.host.codename.as_deref(),
            &self.arch,
            self.releasever.as_deref(),
            target,
        ) else {
            return MirrorStatus::Unknown;
        };
        check_urls(pair, &urls).await
    }
}

pub(crate) async fn probe(host: &Host, mirror: MirrorName) -> MirrorStatus {
    if mirror == MirrorName::Official {
        return MirrorStatus::Available;
    }
    ProbeBatch::new(host).probe(mirror).await
}

pub(crate) async fn probe_all(host: &Host) -> HashMap<MirrorName, MirrorStatus> {
    let batch = ProbeBatch::new(host);
    let mirrors = MirrorName::all();
    let statuses = join_all(mirrors.map(|mirror| batch.probe(mirror))).await;
    mirrors.into_iter().zip(statuses).collect()
}

/// Fedora 等镜像有多个候选布局，任一命中即可，只有全部明确 404 才判不可用。
async fn check_urls(pair: &ProbeClientPair, urls: &[String]) -> MirrorStatus {
    let statuses = join_all(urls.iter().map(|url| check(pair, url))).await;
    if statuses.contains(&MirrorStatus::Available) {
        MirrorStatus::Available
    } else if statuses.is_empty() || statuses.contains(&MirrorStatus::Unknown) {
        MirrorStatus::Unknown
    } else {
        MirrorStatus::Unavailable
    }
}

/// 对单个 URL 做 HEAD 探测，网络错误和未识别的响应按未知处理。
async fn check(pair: &ProbeClientPair, url: &str) -> MirrorStatus {
    let Some(client) = pair.pick(url) else {
        return MirrorStatus::Unknown;
    };
    match client.head(url).send().await {
        Ok(response) => match response.status() {
            StatusCode::NOT_FOUND => MirrorStatus::Unavailable,
            StatusCode::OK | StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => {
                MirrorStatus::Available
            }
            // 403（WAF 拦截）与 5xx 无法确认：视为未知而非不可用，避免误伤。
            _ => MirrorStatus::Unknown,
        },
        Err(_) => MirrorStatus::Unknown,
    }
}

/// 纯函数版本的探测 URL 构造（可单测）。`family` 之外的全部输入均为可选：
/// 缺 apt 代号或 dnf `VERSION_ID` 时返回 `None`。
fn urls_for(
    family: Family,
    codename: Option<&str>,
    arch: &str,
    releasever: Option<&str>,
    target: &str,
) -> Option<Vec<String>> {
    match family {
        Family::Debian => {
            let codename = codename?;
            Some(vec![format!(
                "https://{target}/debian/dists/{codename}/Release"
            )])
        }
        Family::Ubuntu => {
            let codename = codename?;
            let repo = if is_ports_arch(arch) {
                "ubuntu-ports"
            } else {
                "ubuntu"
            };
            Some(vec![format!(
                "https://{target}/{repo}/dists/{codename}/Release"
            )])
        }
        Family::Fedora => {
            // 探测的正是换源后写入的 URL（官方后缀 `/linux/releases/...` 保留，
            // 部分镜像站如 USTC 靠 301 兼容该路径）；EPEL 的版本号与 Fedora 主
            // 版本不对应（epel 只有 8/9/10/next），不作为探测目标。
            //
            // 镜像站对 Fedora 的布局不统一：官方树是 `/fedora/linux/releases/...`，
            // 而阿里云/腾讯云/清华 TUNA 等国内站挂载的是
            // `/fedora/releases/...`（无 `linux` 段），两者都探测。
            let major = releasever?.split('.').next()?.to_string();
            Some(vec![
                format!(
                    "https://{target}/fedora/linux/releases/{major}/Everything/{}/os/repodata/repomd.xml",
                    dnf_arch(arch)
                ),
                format!(
                    "https://{target}/fedora/releases/{major}/Everything/{}/os/repodata/repomd.xml",
                    dnf_arch(arch)
                ),
            ])
        }
        Family::Rocky => {
            let major = releasever?.split('.').next()?.to_string();
            Some(vec![format!(
                "https://{target}/rockylinux/{major}/BaseOS/{}/os/repodata/repomd.xml",
                dnf_arch(arch)
            )])
        }
        Family::Alma => {
            let major = releasever?.split('.').next()?.to_string();
            Some(vec![format!(
                "https://{target}/almalinux/{major}/BaseOS/{}/os/repodata/repomd.xml",
                dnf_arch(arch)
            )])
        }
        Family::Arch => Some(vec![format!(
            "https://{target}/archlinux/core/os/{arch}/core.db"
        )]),
        Family::Alpine => {
            let version = releasever?;
            let branch = if version.contains("_alpha") || version.contains("_beta") {
                "edge".to_owned()
            } else {
                let mut parts = version.split('.');
                let major = parts.next()?;
                let minor = parts.next()?;
                if ![major, minor]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                {
                    return None;
                }
                format!("v{major}.{minor}")
            };
            let arch = match arch {
                "armv7l" => "armv7",
                "armv6l" => "armhf",
                "i386" | "i686" => "x86",
                other => other,
            };
            Some(vec![format!(
                "https://{target}/alpine/{branch}/main/{arch}/APKINDEX.tar.gz"
            )])
        }
    }
}

/// dnf 的 basearch：`uname -m` 的 machine 一般一致，仅 Fedora 的 armv7l 例外。
fn dnf_arch(arch: &str) -> &str {
    match arch {
        "armv7l" => "armhfp",
        other => other,
    }
}

/// 从 `/etc/os-release` 读取原始 `VERSION_ID`（`9.4` 等，主版本拆分在
/// [`urls_for`] 内完成）。
fn releasever() -> Option<String> {
    let content = std::fs::read_to_string(&paths().os_release).ok()?;
    content.lines().find_map(|line| {
        let value = line.strip_prefix("VERSION_ID=")?;
        let value = value.trim().trim_matches('"');
        Some(value.to_string())
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::mirror::{Family, Host};

    #[test]
    fn alpine_probe_urls_match_release_and_architecture() {
        for (version, arch, suffix) in [
            ("3.22.2", "x86_64", "v3.22/main/x86_64"),
            ("3.23.0_alpha20250601", "aarch64", "edge/main/aarch64"),
            ("3.22.2", "armv7l", "v3.22/main/armv7"),
            ("3.22.2", "i686", "v3.22/main/x86"),
        ] {
            assert_eq!(
                urls_for(
                    Family::Alpine,
                    None,
                    arch,
                    Some(version),
                    "mirrors.ustc.edu.cn"
                )
                .unwrap(),
                vec![format!(
                    "https://mirrors.ustc.edu.cn/alpine/{suffix}/APKINDEX.tar.gz"
                )]
            );
        }
        assert!(urls_for(Family::Alpine, None, "x86_64", None, "example.org").is_none());
        assert!(
            urls_for(
                Family::Alpine,
                None,
                "x86_64",
                Some("invalid"),
                "example.org"
            )
            .is_none()
        );
    }

    fn host(family: Family, codename: Option<&str>) -> Host {
        Host {
            family,
            codename: codename.map(String::from),
        }
    }

    #[test]
    fn debian_probes_the_codename_release_file() {
        let urls = urls_for(
            Family::Debian,
            Some("trixie"),
            "x86_64",
            None,
            "mirror.nju.edu.cn",
        )
        .unwrap();
        assert_eq!(
            urls,
            vec!["https://mirror.nju.edu.cn/debian/dists/trixie/Release"]
        );
    }

    #[test]
    fn debian_without_codename_is_unknown() {
        assert_eq!(
            urls_for(Family::Debian, None, "x86_64", None, "mirror.nju.edu.cn"),
            None
        );
    }

    #[test]
    fn ubuntu_ports_arch_probes_ubuntu_ports() {
        let ports = urls_for(
            Family::Ubuntu,
            Some("noble"),
            "aarch64",
            None,
            "mirror.nju.edu.cn",
        )
        .unwrap();
        assert_eq!(
            ports,
            vec!["https://mirror.nju.edu.cn/ubuntu-ports/dists/noble/Release"]
        );
        let x86 = urls_for(
            Family::Ubuntu,
            Some("noble"),
            "x86_64",
            None,
            "mirror.nju.edu.cn",
        )
        .unwrap();
        assert_eq!(
            x86,
            vec!["https://mirror.nju.edu.cn/ubuntu/dists/noble/Release"]
        );
    }

    #[test]
    fn fedora_probes_the_rewritten_release_repomd() {
        let urls = urls_for(
            Family::Fedora,
            None,
            "armv7l",
            Some("42"),
            "mirrors.bfsu.edu.cn",
        )
        .unwrap();
        assert_eq!(
            urls,
            vec![
                "https://mirrors.bfsu.edu.cn/fedora/linux/releases/42/Everything/armhfp/os/repodata/repomd.xml",
                "https://mirrors.bfsu.edu.cn/fedora/releases/42/Everything/armhfp/os/repodata/repomd.xml",
            ]
        );
    }

    #[test]
    fn rocky_and_alma_use_releasever_major() {
        let rocky = urls_for(
            Family::Rocky,
            None,
            "x86_64",
            Some("9.4"),
            "mirror.lzu.edu.cn",
        )
        .unwrap();
        assert_eq!(
            rocky,
            vec!["https://mirror.lzu.edu.cn/rockylinux/9/BaseOS/x86_64/os/repodata/repomd.xml"]
        );
        let alma = urls_for(
            Family::Alma,
            None,
            "x86_64",
            Some("9"),
            "mirrors.hust.edu.cn",
        )
        .unwrap();
        assert_eq!(
            alma,
            vec!["https://mirrors.hust.edu.cn/almalinux/9/BaseOS/x86_64/os/repodata/repomd.xml"]
        );
    }

    #[test]
    fn arch_probes_the_core_database() {
        let urls = urls_for(Family::Arch, None, "x86_64", None, "mirrors.zju.edu.cn").unwrap();
        assert_eq!(
            urls,
            vec!["https://mirrors.zju.edu.cn/archlinux/core/os/x86_64/core.db"]
        );
    }

    #[test]
    fn dnf_families_without_releasever_are_unknown() {
        for family in [Family::Rocky, Family::Alma, Family::Fedora] {
            assert_eq!(urls_for(family, None, "x86_64", None, "x.example"), None);
        }
    }

    #[tokio::test]
    async fn official_is_never_probed() {
        let host = host(Family::Debian, Some("trixie"));
        assert_eq!(
            probe(&host, MirrorName::Official).await,
            MirrorStatus::Available
        );
    }

    #[test]
    fn routes_loopback_targets_to_the_direct_client() {
        let dir = std::env::temp_dir().join(format!("lkit-probe-{}", uuid::Uuid::now_v7()));
        let _guard = crate::deployment::layout::test_territory(&dir);
        let pair = ProbeClientPair::new().expect("构建双通道客户端");
        for url in [
            "http://127.0.0.1:9000/debian/dists/trixie/Release",
            "http://127.0.0.2:9000/debian/dists/trixie/Release",
            "http://localhost:9000/Release",
            "http://LOCALHOST.:9000/Release",
            "http://api.localhost:9000/Release",
            "http://[::1]:9000/Release",
            "http://[0:0:0:0:0:0:0:1]:9000/Release",
            "https://[::ffff:127.0.0.1]:9000/Release",
        ] {
            assert!(
                std::ptr::eq(
                    pair.pick(url).expect("回环 URL 应可选择通道"),
                    &pair.loopback
                ),
                "{url} 应走回环直连通道"
            );
        }
        for rejected in [
            "http://0.0.0.0:9000/Release",
            "https://0.0.0.0/Release",
            "https://[::]/Release",
            "https://[::ffff:0.0.0.0]/Release",
            "not-a-url",
        ] {
            assert!(pair.pick(rejected).is_none(), "{rejected} 应被拒绝");
        }
        let external = "https://mirror.nju.edu.cn/debian/dists/trixie/Release";
        assert!(std::ptr::eq(pair.pick(external).unwrap(), &pair.external));
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn accept_head(listener: &TcpListener) -> TcpStream {
        let (stream, _) = tokio::time::timeout(PROBE_TIMEOUT, listener.accept())
            .await
            .expect("未收到探测请求")
            .unwrap();
        let mut lines = BufReader::new(stream).lines();
        let request = lines.next_line().await.unwrap().unwrap();
        assert!(request.starts_with("HEAD /"), "{request}");
        while !lines.next_line().await.unwrap().unwrap().is_empty() {}
        lines.into_inner().into_inner()
    }

    fn direct_clients() -> ProbeClientPair {
        let client = build_client(true, None).unwrap();
        ProbeClientPair {
            external: client.clone(),
            loopback: client,
        }
    }

    #[tokio::test]
    async fn probes_candidate_layouts_concurrently_and_combines_statuses() {
        let pair = direct_clients();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let urls = [
            format!("http://{addr}/linux/Release"),
            format!("http://{addr}/Release"),
        ];
        for (first, second, expected) in [
            ("404 Not Found", "200 OK", MirrorStatus::Available),
            ("200 OK", "403 Forbidden", MirrorStatus::Available),
            ("404 Not Found", "404 Not Found", MirrorStatus::Unavailable),
            ("404 Not Found", "403 Forbidden", MirrorStatus::Unknown),
            (
                "503 Service Unavailable",
                "404 Not Found",
                MirrorStatus::Unknown,
            ),
        ] {
            let serve = async {
                // 两个请求都到达后才响应，串行探测会超时。
                let a = accept_head(&listener).await;
                let b = accept_head(&listener).await;
                for (mut stream, status) in [(a, first), (b, second)] {
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            };
            let (actual, ()) = tokio::join!(check_urls(&pair, &urls), serve);
            assert_eq!(actual, expected, "{first}, {second}");
        }
    }

    #[tokio::test]
    async fn silent_mirror_times_out_as_unknown() {
        let pair = direct_clients();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/Release", listener.local_addr().unwrap());
        let hold_open = async {
            let stream = accept_head(&listener).await;
            tokio::time::pause();
            stream
        };
        let (status, _stream) = tokio::join!(
            tokio::time::timeout(PROBE_TIMEOUT + Duration::from_secs(1), check(&pair, &url)),
            hold_open
        );
        assert_eq!(status.expect("探测未按时结束"), MirrorStatus::Unknown);
    }

    #[tokio::test]
    async fn blocks_unspecified_initial_urls_and_cross_boundary_redirects() {
        use crate::deployment::{config, layout};
        use crate::proxy::{ProxyMode, ProxySection};

        let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap.local_addr().unwrap();
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let pair = {
            let dir =
                std::env::temp_dir().join(format!("lkit-probe-redir-{}", uuid::Uuid::now_v7()));
            let _guard = layout::test_territory(&dir);
            config::save_proxy(&ProxySection {
                mode: ProxyMode::Direct,
                ..Default::default()
            })
            .unwrap();
            let pair = ProbeClientPair::with_resolve_override("mirror.example", origin_addr)
                .expect("构建探测客户端");
            let _ = std::fs::remove_dir_all(dir);
            pair
        };
        let url = format!("http://mirror.example:{}/Release", origin_addr.port());
        for unsafe_initial in [
            format!("http://0.0.0.0:{}/Release", trap_addr.port()),
            format!("https://0.0.0.0:{}/Release", trap_addr.port()),
            "https://[::]:1/Release".to_owned(),
            "https://[::ffff:0.0.0.0]:1/Release".to_owned(),
            "ftp://example.com/Release".to_owned(),
            "http://user:pass@example.com/Release".to_owned(),
            "http://.localhost:1/Release".to_owned(),
            "https://foo..localhost:1/Release".to_owned(),
            "https://foo~bar.localhost:1/Release".to_owned(),
            "not-a-url".to_owned(),
        ] {
            tokio::select! {
                status = check(&pair, &unsafe_initial) => assert_eq!(status, MirrorStatus::Unknown, "{unsafe_initial} 应直接判为未知"),
                _ = trap.accept() => panic!("{unsafe_initial} 不应发起连接"),
            }
        }

        let port = trap_addr.port();
        for target in [
            format!("http://127.0.0.1:{port}/Release"),
            "https://127.0.0.2:1/Release".to_owned(),
            format!("http://[::ffff:127.0.0.1]:{port}/Release"),
            format!("https://[::ffff:127.0.0.1]:{port}/Release"),
            "https://[0:0:0:0:0:0:0:1]:1/Release".to_owned(),
            "https://localhost.:1/Release".to_owned(),
            "https://api.localhost:1/Release".to_owned(),
            format!("http://.localhost:{port}/Release"),
            "https://foo..localhost:1/Release".to_owned(),
            "https://localhost..:1/Release".to_owned(),
            "https://foo~bar.localhost:1/Release".to_owned(),
            "ftp://example.com/Release".to_owned(),
            "http://user:pass@example.com/Release".to_owned(),
            format!("http://0.0.0.0:{port}/Release"),
            format!("https://0.0.0.0:{port}/Release"),
            "https://[::]:1/Release".to_owned(),
            "https://[::ffff:0.0.0.0]:1/Release".to_owned(),
        ] {
            let serve = async {
                let mut stream = accept_head(&origin).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            };
            let probe = async {
                tokio::select! {
                    status = check(&pair, &url) => status,
                    _ = trap.accept() => panic!("重定向到 {target} 不应发起连接"),
                }
            };
            let (status, ()) = tokio::join!(probe, serve);
            assert_eq!(
                status,
                MirrorStatus::Unknown,
                "被拦截的重定向 {target} 应判为未知而非可用"
            );
        }
    }
}
