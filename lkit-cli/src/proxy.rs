//! 出站 HTTP 请求的代理分流规则,行为规范见 `docs/network/proxy.md`。
//!
//! lkit 的出站 client 分三个具名角色:
//! - 外部下载(`release::repository::download`)与外部镜像探测(`mirror::availability`):
//!   按请求 URL 的 host 分流——回环地址走禁用代理的直连通道,其余遵循 [proxy] 或代理环境变量;
//! - 内部验证(`service::health`、`backup::export`): 目标恒为本机 Landscape 服务,
//!   client 构建时即禁用代理,不参与分流。

use std::net::{IpAddr, Ipv6Addr};

use reqwest::{NoProxy, Proxy};
use serde::Deserialize;
use url::Url;

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProxyMode {
    Environment,
    #[default]
    Manual,
    Direct,
}

impl ProxyMode {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::Manual => "manual",
            Self::Direct => "direct",
        }
    }
}

// A missing section inherits the environment. A handwritten [proxy] with
// endpoints and no mode is manual. Never include endpoint credentials in Debug.
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct ProxySection {
    #[serde(default)]
    pub mode: ProxyMode,
    pub all: Option<String>,
    pub https: Option<String>,
    pub http: Option<String>,
    #[serde(default)]
    pub no_proxy: Vec<String>,
}

impl Default for ProxySection {
    fn default() -> Self {
        Self {
            mode: ProxyMode::Environment,
            all: None,
            https: None,
            http: None,
            no_proxy: vec![],
        }
    }
}

impl ProxySection {
    /// None keeps reqwest's environment matcher. Some (including an empty
    /// list) replaces it completely so CLI and daemon cannot mix policies.
    pub(crate) fn rules(&self) -> Result<Option<Vec<Proxy>>, String> {
        match self.mode {
            ProxyMode::Environment => {
                let bypass = std::env::var("NO_PROXY")
                    .or_else(|_| std::env::var("no_proxy"))
                    .unwrap_or_default();
                // hyper-util matches '*' against domains only, not IP literals.
                return Ok(bypass.split(',').any(|s| s.trim() == "*").then(Vec::new));
            }
            ProxyMode::Direct => return Ok(Some(vec![])),
            ProxyMode::Manual => {}
        }
        if !self.no_proxy.iter().all(|entry| valid_bypass(entry)) {
            return Err(crate::tr!(crate::keys::CONSOLE_PROXY_INVALID_BYPASS));
        }
        let bypass = self.no_proxy.join(",");
        let mut rules = vec![];
        for (field, value) in [
            ("https", &self.https),
            ("http", &self.http),
            ("all", &self.all),
        ] {
            let Some(value) = value else { continue };
            let invalid = || crate::tr!(crate::keys::CONSOLE_PROXY_INVALID_URL, field = field);
            let url = endpoint(value).ok_or_else(invalid)?;
            let proxy = match field {
                "https" => Proxy::https(url),
                "http" => Proxy::http(url),
                _ => Proxy::all(url),
            }
            .map_err(|_| invalid())?;
            rules.push(proxy.no_proxy(NoProxy::from_string(&bypass)));
        }
        if rules.is_empty() {
            return Err(crate::tr!(crate::keys::CONSOLE_PROXY_MISSING));
        }
        if self.no_proxy.iter().any(|entry| entry.trim() == "*") {
            rules.clear();
        }
        Ok(Some(rules))
    }
}

pub(crate) fn endpoint(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        || !value.contains("://")
        || value.contains(char::is_whitespace)
        || url.host_str().is_none_or(str::is_empty)
        || url.port() == Some(0)
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
}

pub(crate) fn valid_bypass(entry: &str) -> bool {
    use std::net::IpAddr;
    let entry = entry.trim();
    if entry == "*" || entry.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some((ip, bits)) = entry.split_once('/') {
        return matches!(
            (ip.parse::<IpAddr>(), bits.parse::<u8>()),
            (Ok(IpAddr::V4(_)), Ok(0..=32)) | (Ok(IpAddr::V6(_)), Ok(0..=128))
        );
    }
    entry
        .strip_prefix('.')
        .unwrap_or(entry)
        .split('.')
        .all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    if let Some(ipv6) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ipv6.parse::<Ipv6Addr>().ok().map(IpAddr::V6);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip);
    }
    match url::Host::parse(host).ok()? {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(v4)),
        url::Host::Ipv6(v6) => Some(IpAddr::V6(v6)),
        url::Host::Domain(_) => None,
    }
}

fn valid_domain_labels(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

/// host 是否为合法的 IP 字面量或域名标签(拒绝空标签、重复 `.` 及非法字符，
/// 避免与 `libnss_myhostname` 等解析器产生 `.localhost` / `foo..localhost` 边界差异)。
pub(crate) fn is_valid_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    if parse_host_ip(host).is_some() {
        return true;
    }
    if host.starts_with('[') || host.ends_with(']') {
        return false;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    valid_domain_labels(name)
}

/// host 是否为本机回环地址。只认 URL 字面量，不做 DNS 解析；
/// 覆盖 `localhost`/`*.localhost`(大小写不敏感、允许单个结尾 `.`)、
/// `127.0.0.0/8`、`::1` 及 IPv4 映射回环 `::ffff:127.0.0.0/104`(带或不带方括号)，
/// 与仓库协议允许明文 HTTP 的回环集合一致。
pub(crate) fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    if let Some(ip) = parse_host_ip(host) {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    name.to_ascii_lowercase()
        .strip_suffix(".localhost")
        .is_some_and(valid_domain_labels)
}

/// host 是否为未指定地址(`0.0.0.0`、`::`、`::ffff:0.0.0.0`，带或不带方括号)。
/// Linux 上连接未指定地址会路由至本机监听服务，出站下载与探测均须拒绝。
pub(crate) fn is_unspecified_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    match parse_host_ip(host) {
        Some(IpAddr::V4(v4)) => v4.is_unspecified(),
        Some(IpAddr::V6(v6)) => {
            v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;

    fn assert_loopback(raw: &str, expected: bool) {
        let url = Url::parse(raw).expect("解析测试 URL");
        assert_eq!(is_loopback_host(url.host_str()), expected, "{raw} -> {url}");
    }

    fn assert_unspecified(raw: &str, expected: bool) {
        let url = Url::parse(raw).expect("解析测试 URL");
        assert_eq!(
            is_unspecified_host(url.host_str()),
            expected,
            "{raw} -> {url}"
        );
    }

    #[test]
    fn classifies_loopback_literals() {
        for raw in [
            "http://127.0.0.1:9000/repository/file",
            "http://127.0.0.2:9000/repository/file",
            "http://127.255.255.254:9000/repository/file",
            "http://127.1:9000/repository/file",
            "http://0x7f000001:9000/repository/file",
            "http://localhost:9000/file",
            "http://LOCALHOST:9000/file",
            "http://localhost.:9000/file",
            "http://LOCALHOST.:9000/file",
            "http://api.localhost:9000/file",
            "http://sub.api.LOCALHOST.:9000/file",
            "http://[::1]:9000/file",
            "http://[0:0:0:0:0:0:0:1]:9000/file",
            "https://127.0.0.1:6443/api/docs",
            "https://[::ffff:127.0.0.1]:6443/api/docs",
            "https://[::ffff:127.0.0.2]:6443/api/docs",
            "https://[::ffff:7f00:1]:6443/api/docs",
        ] {
            assert_loopback(raw, true);
        }

        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "127.1",
            "::1",
            "[::1]",
            "0:0:0:0:0:0:0:1",
            "[0:0:0:0:0:0:0:1]",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "[::ffff:7f00:1]",
            "localhost",
            "LOCALHOST",
            "localhost.",
            "LOCALHOST.",
            "api.localhost",
            "a-1.b_2.LOCALHOST.",
        ] {
            assert!(is_loopback_host(Some(host)), "raw host {host}");
        }
    }

    #[test]
    fn classifies_external_hosts() {
        for raw in [
            "https://github.com/ThisSeanZhang/landscape/releases",
            "https://mirror.nju.edu.cn/debian/dists/trixie/Release",
            // 私网地址不是回环,不享受直连豁免。
            "http://192.168.1.10:8080/file",
            "https://[::ffff:192.168.1.10]:8443/file",
            "https://notlocalhost:8443/file",
            "https://localhost.example.com/file",
            "http://.localhost:9000/file",
            "http://foo..localhost:9000/file",
            "http://localhost..:9000/file",
            "https://0.0.0.0:6443/file",
            "https://[::]:6443/file",
            "https://[::ffff:0.0.0.0]:6443/file",
        ] {
            assert_loopback(raw, false);
        }

        assert!(!is_loopback_host(None));
        for host in [
            "",
            ".localhost",
            ".localhost.",
            "foo..localhost",
            ".foo.localhost",
            "localhost..",
            "foo~bar.localhost",
            "bad host.localhost",
            "evil.com/api.localhost",
            "[127.0.0.1]",
            "0.0.0.0",
            "::",
            "[::]",
            "[::ffff:0.0.0.0]",
        ] {
            assert!(!is_loopback_host(Some(host)), "raw host {host}");
        }
    }

    #[test]
    fn validates_host_syntax_consistently() {
        for valid in [
            "github.com",
            "mirror.nju.edu.cn.",
            "localhost",
            "api.localhost.",
            "a-1.b_2.example",
            "127.0.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(is_valid_host(Some(valid)), "expected valid host: {valid}");
        }
        assert!(!is_valid_host(None));
        for invalid in [
            "",
            ".localhost",
            "foo..localhost",
            "localhost..",
            "foo~bar.localhost",
            "[::1",
            "::1]",
            "[127.0.0.1]",
            "[fe80::1%25eth0]",
            &format!("{}.example.com", "a".repeat(64)),
        ] {
            assert!(
                !is_valid_host(Some(invalid)),
                "expected invalid host: {invalid}"
            );
        }
    }

    #[test]
    fn classifies_unspecified_hosts() {
        for raw in [
            "http://0.0.0.0:9000/file",
            "https://0.0.0.0:6443/file",
            "http://0:9000/file",
            "https://[::]:6443/file",
            "https://[0:0:0:0:0:0:0:0]:6443/file",
            "https://[::ffff:0.0.0.0]:6443/file",
            "https://[::ffff:0:0]:6443/file",
        ] {
            assert_unspecified(raw, true);
        }

        for host in [
            "0.0.0.0",
            "0",
            "::",
            "[::]",
            "0:0:0:0:0:0:0:0",
            "[0:0:0:0:0:0:0:0]",
            "::ffff:0.0.0.0",
            "[::ffff:0.0.0.0]",
            "[::ffff:0:0]",
        ] {
            assert!(is_unspecified_host(Some(host)), "raw host {host}");
        }

        assert!(!is_unspecified_host(None));
        for host in [
            "",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "localhost",
            "api.localhost",
            "192.168.1.1",
            "[2001:db8::1]",
            "[0.0.0.0]",
        ] {
            assert!(!is_unspecified_host(Some(host)), "raw host {host}");
        }
    }
}
