pub(crate) mod archive;
pub(crate) mod download;
pub(crate) mod github;
pub(crate) mod http;
#[cfg(test)]
pub(crate) mod test_server;

use std::borrow::Cow;
use std::error::Error as StdError;

use semver::Version;
use thiserror::Error;
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Architecture {
    X86_64,
    Aarch64,
    Riscv64,
    Loongarch64,
}

impl Architecture {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Riscv64 => "riscv64",
            Self::Loongarch64 => "loongarch64",
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        match key {
            "x86_64" => Some(Self::X86_64),
            "aarch64" => Some(Self::Aarch64),
            "riscv64" => Some(Self::Riscv64),
            "loongarch64" => Some(Self::Loongarch64),
            _ => None,
        }
    }

    pub(crate) fn host() -> Option<Self> {
        Self::from_key(std::env::consts::ARCH)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AssetEncoding {
    Identity,
    Zstd,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Asset {
    pub(crate) url: Url,
    pub(crate) sha256: String,
    pub(crate) size: u64,
    pub(crate) encoding: AssetEncoding,
    /// 压缩传输资产的可选解压落盘 SHA-256（来自 HTTP manifest `sha256_decompressed`）。
    pub(crate) sha256_decompressed: Option<String>,
}

impl Asset {
    pub(crate) fn checked(
        url: Url,
        sha256: String,
        size: u64,
        encoding: AssetEncoding,
    ) -> Result<Self, RepositoryError> {
        if size == 0 {
            return Err(RepositoryError::InvalidRelease(
                "asset size must be greater than 0".into(),
            ));
        }
        if !lkit_repository::is_valid_sha256(&sha256) {
            return Err(RepositoryError::InvalidRelease(
                "asset sha256 must be 64 lowercase hex characters".into(),
            ));
        }
        Ok(Self {
            url,
            sha256,
            size,
            encoding,
            sha256_decompressed: None,
        })
    }

    pub(crate) fn with_decompressed_sha256(
        mut self,
        sha256: Option<String>,
    ) -> Result<Self, RepositoryError> {
        if let Some(ref value) = sha256
            && !lkit_repository::is_valid_sha256(value)
        {
            return Err(RepositoryError::InvalidRelease(
                "asset sha256_decompressed must be 64 lowercase hex characters".into(),
            ));
        }
        self.sha256_decompressed = sha256;
        Ok(self)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct FrontendQuery<'a> {
    pub(crate) tag: Option<&'a str>,
    pub(crate) prerelease: bool,
    pub(crate) asset: Option<&'a str>,
    pub(crate) pin_sha256: Option<&'a str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedFrontendAsset {
    pub(crate) asset: Asset,
    pub(crate) resolved_tag: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReleaseAssets {
    pub(crate) webserver: Asset,
    pub(crate) static_archive: Asset,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Release {
    pub(crate) version: Version,
    pub(crate) assets: ReleaseAssets,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProviderKind {
    Github,
    Http,
}

impl ProviderKind {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Http => "http",
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        match key {
            "github" => Some(Self::Github),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

pub(crate) enum ReleaseProvider {
    Github(Box<github::GithubRepository>),
    Http(Box<http::HttpRepository>),
}

impl ReleaseProvider {
    pub(crate) async fn latest(
        &self,
        architecture: Architecture,
    ) -> Result<Option<Release>, RepositoryError> {
        match self {
            Self::Github(provider) => provider.latest(architecture).await,
            Self::Http(provider) => provider.latest(architecture).await,
        }
    }

    pub(crate) async fn release(
        &self,
        version: &Version,
        architecture: Architecture,
    ) -> Result<Release, RepositoryError> {
        match self {
            Self::Github(provider) => provider.release(version, architecture).await,
            Self::Http(provider) => provider.release(version, architecture).await,
        }
    }

    /// 解析前端源（支持固定 tag、prerelease、显式资产名与 SHA-256 锁定），
    /// 只解析静态资产，不要求后端二进制。
    pub(crate) async fn resolve_frontend_archive(
        &self,
        query: &FrontendQuery<'_>,
    ) -> Result<ResolvedFrontendAsset, RepositoryError> {
        let resolved = match self {
            Self::Github(provider) => provider.resolve_frontend_archive(query).await?,
            Self::Http(provider) => {
                if query.tag.is_some() || query.prerelease || query.asset.is_some() {
                    return Err(RepositoryError::InvalidRelease(
                        "HTTP frontend repositories do not support tag, prerelease, or asset selection"
                            .into(),
                    ));
                }
                let asset = provider.latest_static_archive().await?;
                ResolvedFrontendAsset {
                    asset,
                    resolved_tag: None,
                }
            }
        };
        if let Some(pin) = query.pin_sha256
            && resolved.asset.sha256 != pin
        {
            return Err(RepositoryError::InvalidRelease(format!(
                "frontend asset sha256 {} does not match pinned sha256 {pin}",
                resolved.asset.sha256
            )));
        }
        Ok(resolved)
    }

    /// 解析前端源 latest/stable 的 `static` 资产（静态-only，不要求 webserver）。
    #[cfg(test)]
    pub(crate) async fn latest_static_archive(&self) -> Result<Asset, RepositoryError> {
        Ok(self
            .resolve_frontend_archive(&FrontendQuery::default())
            .await?
            .asset)
    }

    pub(crate) fn kind(&self) -> ProviderKind {
        match self {
            Self::Github(_) => ProviderKind::Github,
            Self::Http(_) => ProviderKind::Http,
        }
    }

    pub(crate) fn location(&self) -> &str {
        match self {
            Self::Github(provider) => provider.location(),
            Self::Http(provider) => provider.location(),
        }
    }
}

pub(crate) fn provider_for(
    kind: ProviderKind,
    location: &str,
) -> Result<ReleaseProvider, RepositoryError> {
    Ok(match kind {
        ProviderKind::Github => {
            ReleaseProvider::Github(Box::new(github::GithubRepository::new(location)?))
        }
        ProviderKind::Http => ReleaseProvider::Http(Box::new(http::HttpRepository::new(location)?)),
    })
}

#[derive(Debug, Error)]
pub(crate) enum RepositoryError {
    #[error("invalid repository URL: {0}")]
    InvalidUrl(url::ParseError),
    #[error("unsafe repository URL: {0}")]
    UnsafeUrl(String),
    #[error("config.toml [proxy]: {0}")]
    ProxyConfig(String),
    #[error("failed to create HTTP client: {0}")]
    BuildClient(reqwest::Error),
    #[error("repository request failed: {}", format_request_error(.0))]
    Request(#[source] reqwest::Error),
    #[error("network transfer timed out: {0}")]
    Timeout(String),
    #[error("repository returned an unexpected status code: {0}")]
    UnexpectedStatus(reqwest::StatusCode),
    #[error("repository rate limited, retry after {0} seconds")]
    RateLimited(u64),
    #[error("repository metadata exceeds the 10 MiB limit")]
    MetadataTooLarge,
    #[error("repository metadata is not valid JSON: {0}")]
    InvalidJson(serde_json::Error),
    #[error("unsupported repository protocol version {0}")]
    UnsupportedProtocol(u64),
    #[error("invalid repository release entry: {0}")]
    InvalidRelease(String),
    #[error("version {version} does not exist in this repository")]
    VersionUnavailable { version: Version },
    #[error("version {version} is missing the {architecture:?} webserver asset")]
    MissingArchitecture {
        version: Version,
        architecture: Architecture,
    },
    #[error(
        "size of downloaded asset for version {version} does not match the declaration: expected {expected} bytes, got {actual} bytes"
    )]
    AssetSizeMismatch {
        version: Version,
        expected: u64,
        actual: u64,
    },
    #[error(
        "SHA-256 of asset for version {version} does not match the declaration: expected {expected}, got {actual}"
    )]
    AssetSha256Mismatch {
        version: Version,
        expected: String,
        actual: String,
    },
    #[error("file operation failed: {0}")]
    Io(std::io::Error),
    #[error("failed to decompress the webserver asset for version {version}: {reason}")]
    Decompress { version: Version, reason: String },
    #[error("failed to extract the static package for version {version}: {reason}")]
    Extract { version: Version, reason: String },
    #[error("invalid GitHub token")]
    InvalidToken,
    #[error("GitHub tag conflict: {0}")]
    TagConflict(String),
    #[error("failed to parse checksum manifest: {0}")]
    ChecksumParse(String),
}

impl RepositoryError {
    pub(crate) fn is_retryable(&self) -> bool {
        match self {
            Self::Request(error) => download::is_retryable_request_error(error),
            Self::Timeout(_) => true,
            _ => false,
        }
    }
}

const MAX_REQUEST_CAUSE_DEPTH: usize = 8;
const MAX_REQUEST_CAUSE_BYTES: usize = 256;

fn format_request_error(error: &reqwest::Error) -> String {
    let summary = request_error_summary(error);
    let mut formatted = match error.url() {
        Some(url) => format!("{summary} for url ({})", sanitize_url(url)),
        None => summary.clone().into_owned(),
    };

    if let Some(cause) = format_cause_chain(error.source(), error.is_timeout())
        && !summary.eq_ignore_ascii_case(&cause)
    {
        formatted.push_str(": ");
        formatted.push_str(&cause);
    }

    formatted
}

fn request_error_summary(error: &reqwest::Error) -> Cow<'static, str> {
    if error.is_builder() {
        Cow::Borrowed("builder error")
    } else if error.is_redirect() {
        Cow::Borrowed("error following redirect")
    } else if let Some(status) = error.status() {
        let prefix = if status.is_client_error() {
            "HTTP status client error"
        } else if status.is_server_error() {
            "HTTP status server error"
        } else {
            "HTTP status error"
        };
        Cow::Owned(format!("{prefix} ({status})"))
    } else if error.is_decode() {
        Cow::Borrowed("error decoding response body")
    } else if error.is_body() {
        Cow::Borrowed("request or response body error")
    } else if error.is_upgrade() {
        Cow::Borrowed("error upgrading connection")
    } else if error.is_request() {
        Cow::Borrowed("error sending request")
    } else if error.is_timeout() {
        Cow::Borrowed("operation timed out")
    } else {
        Cow::Borrowed("request error")
    }
}

fn sanitize_url(url: &Url) -> String {
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.into()
}

fn format_cause_chain(
    first_source: Option<&(dyn StdError + 'static)>,
    is_timeout: bool,
) -> Option<String> {
    let mut causes = Vec::new();
    let mut fallback_generic = None;
    let mut current = first_source;

    for _ in 0..MAX_REQUEST_CAUSE_DEPTH {
        let Some(cause) = current else {
            break;
        };
        let sanitized = sanitize_cause_segment(&cause.to_string());
        if !sanitized.is_empty() {
            if is_generic_wrapper_message(&sanitized) {
                if fallback_generic.is_none() {
                    fallback_generic = Some(sanitized);
                }
            } else {
                push_dedup_cause(&mut causes, sanitized);
            }
        }
        current = cause.source();
    }

    if causes.is_empty()
        && let Some(generic) = fallback_generic
    {
        causes.push(generic);
    }

    let joined = causes.join(": ");
    if joined.is_empty() {
        return is_timeout.then(|| "operation timed out".to_owned());
    }

    let truncated = truncate_utf8(&joined, MAX_REQUEST_CAUSE_BYTES);
    if is_timeout && !mentions_timeout(&truncated) {
        const TIMEOUT_SUFFIX: &str = ": operation timed out";
        let budget = MAX_REQUEST_CAUSE_BYTES.saturating_sub(TIMEOUT_SUFFIX.len());
        let prefix = truncate_utf8(&joined, budget);
        if prefix.is_empty() {
            return Some("operation timed out".to_owned());
        }
        return Some(format!("{prefix}{TIMEOUT_SUFFIX}"));
    }

    Some(truncated)
}

fn is_generic_wrapper_message(message: &str) -> bool {
    message.eq_ignore_ascii_case("error trying to connect")
        || (message.starts_with("client error (") && message.ends_with(')'))
}

fn push_dedup_cause(causes: &mut Vec<String>, next: String) {
    if let Some(prev) = causes.last_mut() {
        if prev.eq_ignore_ascii_case(&next)
            || prev
                .strip_suffix(&next)
                .is_some_and(|prefix| prefix.ends_with(": ") || prefix.ends_with(' '))
        {
            return;
        }
        if next
            .strip_prefix(prev.as_str())
            .is_some_and(|suffix| suffix.starts_with(": ") || suffix.starts_with(' '))
        {
            *prev = next;
            return;
        }
    }
    causes.push(next);
}

fn mentions_timeout(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("timeout") || lower.contains("timed out")
}

fn sanitize_cause_segment(raw: &str) -> String {
    let normalized = normalize_cause_text(raw);
    redact_embedded_urls(&normalized)
}

fn normalize_cause_text(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len());
    let mut pending_space = false;

    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !normalized.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.push(ch);
        }
    }

    normalized
}

const URL_SCHEMES: &[&str] = &["https", "http", "socks5h", "socks5", "socks4a", "socks4"];

fn redact_embedded_urls(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;

    while cursor < input.len() {
        let rest = &input[cursor..];
        let Some((rel_start, scheme_len)) = find_next_url_scheme(rest) else {
            result.push_str(rest);
            break;
        };

        let start = cursor + rel_start;
        result.push_str(&input[cursor..start]);

        let single_quoted = input[..start].ends_with('\'');
        let token_rest = &input[start..];
        let token_len = find_url_token_end(token_rest, single_quoted);
        let raw_token = &token_rest[..token_len];
        let closed_single_quote = single_quoted && token_rest[token_len..].starts_with('\'');

        let trimmed_len =
            trim_trailing_url_punctuation(raw_token, single_quoted && !closed_single_quote);
        let candidate = &raw_token[..trimmed_len];
        let trailing = &raw_token[trimmed_len..];

        if candidate.len() > scheme_len {
            result.push_str(&redact_url_candidate(candidate, scheme_len));
        } else {
            result.push_str(candidate);
        }
        result.push_str(trailing);

        cursor = start + token_len;
    }

    result
}

fn find_url_token_end(token_rest: &str, single_quoted: bool) -> usize {
    let mut paren_depth: usize = 0;
    let mut in_query_or_fragment = false;

    for (idx, ch) in token_rest.char_indices() {
        if ch.is_whitespace() || ch.is_control() || matches!(ch, '"' | '<' | '>' | '`') {
            return idx;
        }
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '?' | '#' => in_query_or_fragment = true,
            '\'' if single_quoted && paren_depth == 0 => {
                let after = &token_rest[idx + ch.len_utf8()..];
                let closes_quote = match after.chars().next() {
                    None => true,
                    Some(next) => {
                        next.is_whitespace()
                            || next.is_control()
                            || matches!(
                                next,
                                ')' | ']' | '}' | ',' | ';' | ':' | '.' | '"' | '<' | '>' | '`'
                            )
                    }
                };
                if closes_quote {
                    return idx;
                }
            }
            ',' | ';' if !in_query_or_fragment => {
                let after = &token_rest[idx + ch.len_utf8()..];
                let after_opt_quote = after.strip_prefix('\'').unwrap_or(after);
                if starts_with_url_scheme(after_opt_quote) {
                    return idx;
                }
            }
            _ => {}
        }
    }

    token_rest.len()
}

fn starts_with_url_scheme(input: &str) -> bool {
    URL_SCHEMES.iter().any(|scheme| {
        input
            .get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            && input[scheme.len()..].starts_with("://")
    })
}

fn find_next_url_scheme(input: &str) -> Option<(usize, usize)> {
    for (sep_idx, _) in input.match_indices("://") {
        for scheme in URL_SCHEMES {
            let Some(start) = sep_idx.checked_sub(scheme.len()) else {
                continue;
            };
            if !input.is_char_boundary(start) || !input[start..sep_idx].eq_ignore_ascii_case(scheme)
            {
                continue;
            }
            if let Some(prev) = input[..start].chars().next_back()
                && (prev.is_ascii_alphanumeric() || matches!(prev, '+' | '-' | '.'))
            {
                continue;
            }
            return Some((start, scheme.len() + "://".len()));
        }
    }
    None
}

fn trim_trailing_url_punctuation(token: &str, single_quoted: bool) -> usize {
    let mut end = token.len();
    loop {
        let slice = &token[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        let should_trim = match last {
            ',' | ';' | '.' | ':' => true,
            ')' => count_char(slice, ')') > count_char(slice, '('),
            ']' => count_char(slice, ']') > count_char(slice, '['),
            '}' => count_char(slice, '}') > count_char(slice, '{'),
            _ => false,
        };
        if !should_trim {
            break;
        }
        end -= last.len_utf8();
    }
    if single_quoted && token[..end].ends_with('\'') {
        end -= 1;
    }
    end
}

fn count_char(text: &str, needle: char) -> usize {
    text.chars().filter(|&ch| ch == needle).count()
}

fn redact_url_candidate(candidate: &str, scheme_len: usize) -> String {
    if let Ok(url) = Url::parse(candidate) {
        return sanitize_url(&url);
    }

    // Fallback for malformed URLs so embedded credentials, query, and fragment still cannot leak.
    let without_fragment = candidate.split('#').next().unwrap_or(candidate);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let scheme = &without_query[..scheme_len];
    let after_scheme = &without_query[scheme_len..];
    let (authority, rest) = match after_scheme.find(['/', '\\']) {
        Some(sep) => (&after_scheme[..sep], &after_scheme[sep..]),
        None => (after_scheme, ""),
    };
    let clean_authority = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    format!("{scheme}{clean_authority}{rest}")
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "...";
    if max_bytes <= ELLIPSIS.len() {
        return ELLIPSIS[..max_bytes].to_owned();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = text[..end].trim_end();
    let mut truncated = String::with_capacity(prefix.len() + ELLIPSIS.len());
    truncated.push_str(prefix);
    truncated.push_str(ELLIPSIS);
    truncated
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;
    use std::fmt;
    use std::net::TcpListener;
    use std::time::Duration;

    use super::{
        Architecture, MAX_REQUEST_CAUSE_BYTES, RepositoryError, format_cause_chain,
        sanitize_cause_segment, truncate_utf8,
    };

    #[derive(Debug)]
    struct SyntheticError {
        message: String,
        source: Option<Box<SyntheticError>>,
    }

    impl SyntheticError {
        fn new(message: impl Into<String>, source: Option<SyntheticError>) -> Self {
            Self {
                message: message.into(),
                source: source.map(Box::new),
            }
        }
    }

    impl fmt::Display for SyntheticError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl StdError for SyntheticError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.source.as_deref().map(|err| err as _)
        }
    }

    fn closed_loopback_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
        listener
            .local_addr()
            .expect("read ephemeral loopback addr")
            .port()
    }

    #[test]
    fn supported_architectures_round_trip() {
        for key in ["x86_64", "aarch64", "riscv64", "loongarch64"] {
            assert_eq!(Architecture::from_key(key).unwrap().key(), key);
        }
        assert_eq!(Architecture::from_key("s390x"), None);
        assert_eq!(Architecture::from_key("riscv32"), None);
    }

    #[tokio::test]
    async fn request_error_preserves_source_and_surfaces_connection_refused_cause() {
        let port = closed_loopback_port();
        let url = format!("http://127.0.0.1:{port}/manifest.json");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback client");
        let err = client
            .get(&url)
            .send()
            .await
            .expect_err("closed loopback port should fail");

        let repo_err = RepositoryError::Request(err);
        let source = StdError::source(&repo_err).expect("Request should preserve Error::source");
        assert!(
            source.downcast_ref::<reqwest::Error>().is_some(),
            "source should downcast to reqwest::Error"
        );

        let rendered = repo_err.to_string();
        assert!(
            rendered.contains(&url),
            "formatted error should include sanitized url: {rendered}"
        );
        let summary_only =
            format!("repository request failed: error sending request for url ({url})");
        assert_ne!(
            rendered, summary_only,
            "formatted error should include concrete underlying cause"
        );
        assert!(
            !rendered.contains("client error (Connect)"),
            "formatted error should skip generic outer hyper wrapper: {rendered}"
        );
        let lower = rendered.to_ascii_lowercase();
        assert!(
            lower.contains("refused") || lower.contains("connect"),
            "formatted error should include underlying connect/refused cause: {rendered}"
        );
    }

    #[tokio::test]
    async fn request_error_redacts_url_credentials_query_and_fragment() {
        let port = closed_loopback_port();
        let raw_url = format!(
            "http://alice:supersecret@127.0.0.1:{port}/releases/manifest.json?token=tok123&sig=xyz#frag"
        );
        let expected_url = format!("http://127.0.0.1:{port}/releases/manifest.json");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback client");
        let err = client
            .get(&raw_url)
            .send()
            .await
            .expect_err("closed loopback port should fail");

        let repo_err = RepositoryError::Request(err);
        let rendered = repo_err.to_string();
        assert!(
            rendered.contains(&expected_url),
            "formatted error should retain sanitized url: {rendered}"
        );
        for leaked in [
            "alice",
            "supersecret",
            "token=",
            "tok123",
            "sig=",
            "xyz",
            "#frag",
        ] {
            assert!(
                !rendered.contains(leaked),
                "formatted error must not leak `{leaked}`: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn request_error_surfaces_timeout_cause() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral loopback listener");
        let port = listener
            .local_addr()
            .expect("read ephemeral listener addr")
            .port();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            tokio::select! {
                _ = &mut done_rx => {}
                accepted = listener.accept() => {
                    if let Ok((_stream, _)) = accepted {
                        let _ = done_rx.await;
                    }
                }
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback client");
        let url = format!("http://127.0.0.1:{port}/manifest.json");
        let err = client
            .get(&url)
            .timeout(Duration::from_millis(100))
            .send()
            .await
            .expect_err("unresponsive loopback listener should time out");
        let _ = done_tx.send(());
        let _ = server.await;

        assert!(err.is_timeout(), "expected reqwest timeout error: {err:?}");
        let repo_err = RepositoryError::Request(err);
        let source = StdError::source(&repo_err).expect("Request should preserve Error::source");
        assert!(
            source.downcast_ref::<reqwest::Error>().is_some(),
            "source should downcast to reqwest::Error"
        );

        let rendered = repo_err.to_string();
        assert!(
            rendered.contains(&url),
            "formatted error should include url: {rendered}"
        );
        let lower = rendered.to_ascii_lowercase();
        assert!(
            lower.contains("timed out") || lower.contains("timeout"),
            "formatted error should indicate timeout: {rendered}"
        );
    }

    #[test]
    fn sanitize_cause_collapses_multiline_and_control_characters() {
        let sanitized =
            sanitize_cause_segment("  first line\r\n\tsecond\tline\x00with\x1b[31mcontrol\n  ");
        assert_eq!(sanitized, "first line second line with [31mcontrol");
        assert!(!sanitized.chars().any(char::is_control));
    }

    #[test]
    fn sanitize_cause_redacts_embedded_urls() {
        let raw = "proxy failed for (https://alice:secret@proxy.example.com:8443/v1?token=abc&sig=1#top): \
                   upstream 'HTTP://bob:pw@127.0.0.1:9000/releases/manifest.json?k=v#frag', \
                   malformed http://carol:p@ss@bad_host:notaport/path?secret=42#end.";
        let sanitized = sanitize_cause_segment(raw);

        assert!(sanitized.contains("(https://proxy.example.com:8443/v1):"));
        assert!(sanitized.contains("'http://127.0.0.1:9000/releases/manifest.json',"));
        assert!(sanitized.contains("http://bad_host:notaport/path."));
        for leaked in [
            "alice", "secret", "token=", "abc", "sig=", "#top", "bob", "pw", "k=v", "#frag",
            "carol", "p@ss", "42", "#end",
        ] {
            assert!(
                !sanitized.contains(leaked),
                "sanitized cause must not leak `{leaked}`: {sanitized}"
            );
        }
    }

    #[test]
    fn sanitize_cause_handles_apostrophes_and_single_quoted_urls() {
        let unquoted = sanitize_cause_segment(
            "failed fetching https://example.test/O'Reilly?edition=2#notes from mirror",
        );
        assert_eq!(
            unquoted,
            "failed fetching https://example.test/O'Reilly from mirror"
        );
        assert!(!unquoted.contains("edition=2"));
        assert!(!unquoted.contains("#notes"));

        let single_quoted = sanitize_cause_segment(
            "url 'https://alice:secret@example.test/path?token=1#frag' rejected",
        );
        assert_eq!(single_quoted, "url 'https://example.test/path' rejected");
        for leaked in ["alice", "secret", "token=1", "#frag"] {
            assert!(
                !single_quoted.contains(leaked),
                "single-quoted url must not leak `{leaked}`: {single_quoted}"
            );
        }

        let parenthesized_single_quoted = sanitize_cause_segment(
            "url ('https://alice:secret@example.test/path?token=1#frag'), failed",
        );
        assert_eq!(
            parenthesized_single_quoted,
            "url ('https://example.test/path'), failed"
        );
        for leaked in ["alice", "secret", "token=1", "#frag"] {
            assert!(
                !parenthesized_single_quoted.contains(leaked),
                "parenthesized single-quoted url must not leak `{leaked}`: {parenthesized_single_quoted}"
            );
        }

        let internal_quoted_parens = sanitize_cause_segment(
            "url 'https://example.test/files('guide')/download?edition=2#notes' rejected",
        );
        assert_eq!(
            internal_quoted_parens,
            "url 'https://example.test/files('guide')/download' rejected"
        );
        assert!(!internal_quoted_parens.contains("edition=2"));
        assert!(!internal_quoted_parens.contains("#notes"));

        let adjacent_single_quoted =
            sanitize_cause_segment("'https://a.test/x','https://u:p@b.test/y'");
        assert_eq!(
            adjacent_single_quoted,
            "'https://a.test/x','https://b.test/y'"
        );
        assert!(
            !adjacent_single_quoted.contains("u:p"),
            "adjacent single-quoted urls must not leak credentials: {adjacent_single_quoted}"
        );

        let adjacent_unquoted =
            sanitize_cause_segment("https://a.test/x,https://u:p@b.test/y?tok=1");
        assert_eq!(adjacent_unquoted, "https://a.test/x,https://b.test/y");
        assert!(!adjacent_unquoted.contains("u:p"));
        assert!(!adjacent_unquoted.contains("tok=1"));

        let nested_in_query = sanitize_cause_segment("https://a.test/x?next=https://u:p@b.test/y");
        assert_eq!(nested_in_query, "https://a.test/x");
        assert!(!nested_in_query.contains("u:p"));
        assert!(!nested_in_query.contains("next="));

        let single_quoted_with_apostrophe = sanitize_cause_segment(
            "url 'https://alice:secret@example.test/O'Reilly?edition=2#notes', next 'https://bob:pw@example.test/b?token=9'",
        );
        assert_eq!(
            single_quoted_with_apostrophe,
            "url 'https://example.test/O'Reilly', next 'https://example.test/b'"
        );
        for leaked in [
            "alice",
            "secret",
            "edition=2",
            "#notes",
            "bob",
            "pw",
            "token=9",
        ] {
            assert!(
                !single_quoted_with_apostrophe.contains(leaked),
                "single-quoted apostrophe url must not leak `{leaked}`: {single_quoted_with_apostrophe}"
            );
        }
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries_and_max_length() {
        let ascii = "a".repeat(MAX_REQUEST_CAUSE_BYTES + 40);
        let truncated_ascii = truncate_utf8(&ascii, MAX_REQUEST_CAUSE_BYTES);
        assert_eq!(truncated_ascii.len(), MAX_REQUEST_CAUSE_BYTES);
        assert!(truncated_ascii.ends_with("..."));

        // 100 CJK chars = 300 UTF-8 bytes; must truncate cleanly on a 3-byte char boundary.
        let cjk = "错".repeat(100);
        let truncated_cjk = truncate_utf8(&cjk, MAX_REQUEST_CAUSE_BYTES);
        assert!(truncated_cjk.len() <= MAX_REQUEST_CAUSE_BYTES);
        assert!(truncated_cjk.ends_with("..."));
        assert!(truncated_cjk.starts_with("错错错"));

        // 4-byte emoji characters.
        let emojis = "🔥".repeat(80);
        let truncated_emojis = truncate_utf8(&emojis, MAX_REQUEST_CAUSE_BYTES);
        assert!(truncated_emojis.len() <= MAX_REQUEST_CAUSE_BYTES);
        assert!(truncated_emojis.ends_with("..."));
    }

    #[test]
    fn format_cause_chain_skips_generic_wrappers_bounds_depth_and_marks_timeout() {
        let wrapped = SyntheticError::new(
            "client error (Connect)",
            Some(SyntheticError::new(
                "error trying to connect",
                Some(SyntheticError::new(
                    "invalid peer certificate: UnknownIssuer",
                    Some(SyntheticError::new(
                        "invalid peer certificate: UnknownIssuer",
                        None,
                    )),
                )),
            )),
        );
        assert_eq!(
            format_cause_chain(Some(&wrapped), false).as_deref(),
            Some("invalid peer certificate: UnknownIssuer")
        );

        // Generic-only chain falls back to the generic wrapper rather than dropping all detail.
        let generic_only = SyntheticError::new("client error (ChannelClosed)", None);
        assert_eq!(
            format_cause_chain(Some(&generic_only), false).as_deref(),
            Some("client error (ChannelClosed)")
        );

        // Depth is bounded to MAX_REQUEST_CAUSE_DEPTH (8) so deep chains cannot bloat output.
        let mut deep = SyntheticError::new("depth-12", None);
        for level in (1..12).rev() {
            deep = SyntheticError::new(format!("depth-{level}"), Some(deep));
        }
        let deep_formatted = format_cause_chain(Some(&deep), false).expect("non-empty cause");
        assert!(deep_formatted.contains("depth-1"));
        assert!(deep_formatted.contains("depth-8"));
        assert!(!deep_formatted.contains("depth-9"));
        assert!(!deep_formatted.contains("depth-12"));

        // Timeout flag explicitly adds timeout wording when the cause chain omits it,
        // even if the cause chain itself exceeds MAX_REQUEST_CAUSE_BYTES.
        let long_non_timeout = SyntheticError::new("x".repeat(MAX_REQUEST_CAUSE_BYTES + 50), None);
        let timeout_cause =
            format_cause_chain(Some(&long_non_timeout), true).expect("timeout cause");
        assert!(timeout_cause.len() <= MAX_REQUEST_CAUSE_BYTES);
        assert!(timeout_cause.ends_with(": operation timed out"));

        // Timeout with no source still reports timeout.
        assert_eq!(
            format_cause_chain(None, true).as_deref(),
            Some("operation timed out")
        );
    }
}
