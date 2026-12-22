//! 镜像可用性探测：进入换源面板/交互选择时，并行探测每个镜像站上"当前发行版"
//! 的真实文件（apt 的 `dists/<代号>/Release`、dnf 的 `repodata/repomd.xml`、
//! pacman 的 `core/os/<架构>/core.db`），明确 404 判定为不可用（置灰不可选）；
//! 网络失败/超时/TLS 异常等无法确认的情况判定为未知（可选用，确认时警告）。
//!
//! 只读网络操作，不修改任何文件；探测结果按次缓存（面板会话内重复进入不重探）。
//! 探测 client 的代理分流语义见 `docs/network/proxy.md`。

use std::collections::HashMap;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use url::Url;

use super::apt::parse::{is_ports_arch, runtime_arch};
use super::{Family, Host, MirrorName, mirror_host, paths};
use crate::proxy::is_loopback_host;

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
            external: build_client(false)?,
            loopback: build_client(true)?,
        })
    }

    fn pick(&self, url: &str) -> &Client {
        let host = Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_owned));
        if is_loopback_host(host.as_deref()) {
            &self.loopback
        } else {
            &self.external
        }
    }
}

fn build_client(direct: bool) -> Option<Client> {
    let mut builder = Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            // 与下载通道一致:重定向不跨回环边界(docs/network/proxy.md)。
            if is_loopback_host(attempt.url().host_str()) != direct {
                return attempt.stop();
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
    builder.build().ok()
}

/// 探测单个镜像对当前主机的可用性。`Official` 恒为可用（不探测）。
pub(crate) fn probe(host: &Host, mirror: MirrorName) -> MirrorStatus {
    if mirror == MirrorName::Official {
        return MirrorStatus::Available;
    }
    let Some(urls) = probe_urls(host, mirror) else {
        // 无法解析探测目标（缺 apt 代号/dnf VERSION_ID）→ 未知，不误伤。
        return MirrorStatus::Unknown;
    };
    let Some(pair) = ProbeClientPair::new() else {
        return MirrorStatus::Unknown;
    };
    let mut any_available = false;
    let mut any_unknown = false;
    for url in &urls {
        match check(pair.pick(url), url) {
            MirrorStatus::Available => any_available = true,
            MirrorStatus::Unavailable => {}
            MirrorStatus::Unknown => any_unknown = true,
        }
    }
    // 多个候选 URL 时（如 Fedora 的两种镜像布局）任一可用即可；只有全部候选
    // 都明确 404 才判不可用，混有网络失败/403 时按未知处理（警告后继续），
    // 避免单个布局变体或瞬时抖动误伤整体判定。
    if any_available {
        MirrorStatus::Available
    } else if any_unknown {
        MirrorStatus::Unknown
    } else {
        MirrorStatus::Unavailable
    }
}

/// 并行探测全部镜像（`Official` 不探测，恒为可用）。失败路径单次最多约 2 秒。
pub(crate) fn probe_all(host: &Host) -> HashMap<MirrorName, MirrorStatus> {
    let handles: Vec<_> = MirrorName::all()
        .into_iter()
        .filter(|mirror| *mirror != MirrorName::Official)
        .map(|mirror| {
            let host = host.clone();
            landscape_terrain_proto::concurrency::spawn_thread(
                crate::task_names::MIRROR_PROBE,
                move || (mirror, probe(&host, mirror)),
            )
        })
        .collect();
    let mut statuses: HashMap<_, _> = handles
        .into_iter()
        .filter_map(|handle| handle.join().ok())
        .collect();
    statuses.insert(MirrorName::Official, MirrorStatus::Available);
    statuses
}

/// 对单个 URL 做 HEAD 探测：404 → 不可用；其他 4xx/5xx 或网络错误 → 未知；
/// 2xx/3xx（重定向已跟随）→ 可用。
fn check(client: &Client, url: &str) -> MirrorStatus {
    match client.head(url).send() {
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

/// 为当前主机构建每个镜像的探测 URL 列表。需要发行版代号（apt）或
/// `VERSION_ID`（dnf 的 `$releasever`）；缺任一必需输入时返回 `None`
/// （探测目标无法确定 → 未知）。
fn probe_urls(host: &Host, mirror: MirrorName) -> Option<Vec<String>> {
    let target = mirror_host(mirror)?;
    let arch = runtime_arch();
    urls_for(
        host.family,
        host.codename.as_deref(),
        &arch,
        releasever().as_deref(),
        target,
    )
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

    #[test]
    fn official_is_never_probed() {
        let host = host(Family::Debian, Some("trixie"));
        assert_eq!(probe(&host, MirrorName::Official), MirrorStatus::Available);
    }

    #[test]
    fn routes_loopback_targets_to_the_direct_client() {
        let dir = std::env::temp_dir().join(format!("lkit-probe-{}", uuid::Uuid::now_v7()));
        let _guard = crate::deployment::layout::test_territory(&dir);
        let pair = ProbeClientPair::new().expect("构建双通道客户端");
        for url in [
            "http://127.0.0.1:9000/debian/dists/trixie/Release",
            "http://localhost:9000/Release",
            "http://[::1]:9000/Release",
        ] {
            assert!(
                std::ptr::eq(pair.pick(url), &pair.loopback),
                "{url} 应走回环直连通道"
            );
        }
        let external = "https://mirror.nju.edu.cn/debian/dists/trixie/Release";
        assert!(std::ptr::eq(pair.pick(external), &pair.external));
    }
}
