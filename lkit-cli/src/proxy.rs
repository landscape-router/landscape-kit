//! 出站 HTTP 请求的代理分流规则,行为规范见 `docs/network/proxy.md`。
//!
//! lkit 的出站 client 分三个具名角色:
//! - 外部下载(`release::repository::download`)与外部镜像探测(`mirror::availability`):
//!   按请求 URL 的 host 分流——回环地址走禁用代理的直连通道,其余遵循 [proxy] 或代理环境变量;
//! - 内部验证(`service::health`、`backup::export`): 目标恒为本机 Landscape 服务,
//!   client 构建时即禁用代理,不参与分流。

use reqwest::{NoProxy, Proxy};
use serde::Deserialize;
use url::Url;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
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
            let url = Url::parse(value).map_err(|_| invalid())?;
            if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                || !value.contains("://")
                || value.contains(char::is_whitespace)
                || url.host_str().is_none_or(str::is_empty)
                || url.port() == Some(0)
                || !matches!(url.path(), "" | "/")
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid());
            }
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

fn valid_bypass(entry: &str) -> bool {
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

/// host 是否为本机回环地址。只认 URL 字面量，不做 DNS 解析；
/// 与仓库协议允许明文 HTTP 的回环集合一致(`localhost`、`127.0.0.1`、`[::1]`)。
/// `Url::host_str` 对 IPv6 返回带方括号的 `[::1]`,两种形式都认。
pub(crate) fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "::1" | "[::1]"))
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;

    fn assert_loopback(raw: &str, expected: bool) {
        let url = Url::parse(raw).expect("解析测试 URL");
        assert_eq!(is_loopback_host(url.host_str()), expected, "{url}");
    }

    #[test]
    fn classifies_loopback_literals() {
        assert_loopback("http://127.0.0.1:9000/repository/file", true);
        assert_loopback("http://localhost:9000/file", true);
        assert_loopback("http://[::1]:9000/file", true);
        assert_loopback("https://127.0.0.1:6443/api/docs", true);
    }

    #[test]
    fn classifies_external_hosts() {
        assert_loopback("https://github.com/ThisSeanZhang/landscape/releases", false);
        assert_loopback(
            "https://mirror.nju.edu.cn/debian/dists/trixie/Release",
            false,
        );
        // 私网地址不是回环,不享受直连豁免。
        assert_loopback("http://192.168.1.10:8080/file", false);
    }
}
