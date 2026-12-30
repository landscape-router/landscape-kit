use std::collections::HashMap;

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use semver::Version;
use serde::Deserialize;
use url::Url;

use super::download::{DownloadClient, validate_network_url};
use super::{
    Architecture, Asset, AssetEncoding, FrontendQuery, ProviderKind, Release, ReleaseAssets,
    RepositoryError, ResolvedFrontendAsset,
};

pub(crate) const DEFAULT_REPOSITORY: &str = "ThisSeanZhang/landscape";

const API_ROOT: &str = "https://api.github.com";
const USER_AGENT_VALUE: &str = concat!("lkit/", env!("CARGO_PKG_VERSION"));
const PRERELEASE_MAX_PAGES: usize = 3;
const PRERELEASE_PER_PAGE: usize = 30;

pub(crate) struct GithubRepository {
    repository: String,
    client: DownloadClient,
    token: Option<String>,
    #[cfg(test)]
    api_root: String,
    #[cfg(test)]
    allow_loopback_downloads: bool,
}

impl GithubRepository {
    pub(crate) fn new(repository: &str) -> Result<Self, RepositoryError> {
        validate_repository_name(repository)?;
        let client = DownloadClient::new()?;
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        Ok(Self {
            repository: repository.to_string(),
            client,
            token,
            #[cfg(test)]
            api_root: API_ROOT.to_string(),
            #[cfg(test)]
            allow_loopback_downloads: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_api_root(
        repository: &str,
        api_root: &str,
    ) -> Result<Self, RepositoryError> {
        let mut repo = Self::new(repository)?;
        repo.api_root = api_root.trim_end_matches('/').to_string();
        repo.allow_loopback_downloads = true;
        Ok(repo)
    }

    fn api_root(&self) -> &str {
        #[cfg(test)]
        {
            &self.api_root
        }
        #[cfg(not(test))]
        {
            API_ROOT
        }
    }

    fn check_download_url(&self, url: &Url) -> Result<(), RepositoryError> {
        #[cfg(test)]
        if self.allow_loopback_downloads {
            return validate_network_url(url);
        }
        validate_github_download_url(url, &self.repository)
    }
}

impl GithubRepository {
    pub(crate) async fn latest(
        &self,
        architecture: Architecture,
    ) -> Result<Option<Release>, RepositoryError> {
        let headers = github_headers(self.token.as_deref())?;
        let url = Url::parse(&format!(
            "{API_ROOT}/repos/{}/releases/latest",
            self.repository
        ))
        .map_err(RepositoryError::InvalidUrl)?;
        let Some((_, body)) = self.client.get_metadata(url, headers.clone(), true).await? else {
            return Ok(None);
        };
        let release: GithubRelease =
            serde_json::from_slice(&body).map_err(RepositoryError::InvalidJson)?;
        let Some(version) = latest_release_version(&release)? else {
            return Ok(None);
        };
        self.build_release(&headers, release, &version, architecture)
            .await
            .map(Some)
    }

    pub(crate) async fn release(
        &self,
        version: &Version,
        architecture: Architecture,
    ) -> Result<Release, RepositoryError> {
        if !version.pre.is_empty() {
            return Err(RepositoryError::InvalidRelease(format!(
                "v1 does not allow installing prerelease version {version}"
            )));
        }
        let headers = github_headers(self.token.as_deref())?;
        let release = self.release_by_tag(&headers, version).await?;
        if release.draft || release.prerelease {
            return Err(RepositoryError::InvalidRelease(format!(
                "the release for version {version} is a draft or prerelease"
            )));
        }
        self.build_release(&headers, release, version, architecture)
            .await
    }

    pub(crate) fn kind(&self) -> ProviderKind {
        ProviderKind::Github
    }

    pub(crate) fn location(&self) -> &str {
        &self.repository
    }

    /// 解析该前端源的静态压缩包资产（静态-only：不要求 webserver 二进制）。
    /// 支持固定 tag、显式 prerelease、资产名指定或唯一 `.zip` 兜底，以及
    /// `SHASUM256sum.txt` → GitHub 资产原生 `digest` 严格两级校验回退。
    pub(crate) async fn resolve_frontend_archive(
        &self,
        query: &FrontendQuery<'_>,
    ) -> Result<ResolvedFrontendAsset, RepositoryError> {
        if query.tag.is_some() && query.prerelease {
            return Err(RepositoryError::InvalidRelease(
                "frontend query cannot set both tag and prerelease".into(),
            ));
        }
        let headers = github_headers(self.token.as_deref())?;
        let release = if let Some(tag) = query.tag {
            let encoded = encode_path_segment(tag);
            let url = Url::parse(&format!(
                "{}/repos/{}/releases/tags/{encoded}",
                self.api_root(),
                self.repository
            ))
            .map_err(RepositoryError::InvalidUrl)?;
            let Some((_, body)) = self.client.get_metadata(url, headers.clone(), true).await?
            else {
                return Err(RepositoryError::InvalidRelease(format!(
                    "frontend repository {} has no release with tag {tag:?}",
                    self.repository
                )));
            };
            let release: GithubRelease =
                serde_json::from_slice(&body).map_err(RepositoryError::InvalidJson)?;
            if release.draft {
                return Err(RepositoryError::InvalidRelease(format!(
                    "release {tag:?} in frontend repository {} is a draft",
                    self.repository
                )));
            }
            if release.tag_name != tag {
                return Err(RepositoryError::InvalidRelease(format!(
                    "frontend repository {} returned tag {:?} for requested tag {tag:?}",
                    self.repository, release.tag_name
                )));
            }
            release
        } else if query.prerelease {
            self.latest_non_draft_release(&headers).await?
        } else {
            let url = Url::parse(&format!(
                "{}/repos/{}/releases/latest",
                self.api_root(),
                self.repository
            ))
            .map_err(RepositoryError::InvalidUrl)?;
            let Some((_, body)) = self.client.get_metadata(url, headers.clone(), true).await?
            else {
                return Err(RepositoryError::InvalidRelease(format!(
                    "frontend repository {} has no latest release; if it publishes prereleases try `--prerelease`, or build locally and run `lkit frontend apply <dist-dir>`",
                    self.repository
                )));
            };
            let release: GithubRelease =
                serde_json::from_slice(&body).map_err(RepositoryError::InvalidJson)?;
            if release.draft || release.prerelease {
                return Err(RepositoryError::InvalidRelease(format!(
                    "the latest release in frontend repository {} is a draft or prerelease; pass `--prerelease` or a release tag URL to use it",
                    self.repository
                )));
            }
            release
        };
        let resolved_tag = release.tag_name.clone();
        let asset = self
            .static_asset_from_release(&headers, release, query.asset)
            .await?;
        Ok(ResolvedFrontendAsset {
            asset,
            resolved_tag: Some(resolved_tag),
        })
    }

    async fn latest_non_draft_release(
        &self,
        headers: &HeaderMap,
    ) -> Result<GithubRelease, RepositoryError> {
        for page in 1..=PRERELEASE_MAX_PAGES {
            let url = Url::parse(&format!(
                "{}/repos/{}/releases?per_page={PRERELEASE_PER_PAGE}&page={page}",
                self.api_root(),
                self.repository
            ))
            .map_err(RepositoryError::InvalidUrl)?;
            let Some((_, body)) = self.client.get_metadata(url, headers.clone(), true).await?
            else {
                break;
            };
            let releases: Vec<GithubRelease> =
                serde_json::from_slice(&body).map_err(RepositoryError::InvalidJson)?;
            if let Some(release) = releases.into_iter().find(|release| !release.draft) {
                return Ok(release);
            }
            if body.len() < 4 {
                break;
            }
        }
        Err(RepositoryError::InvalidRelease(format!(
            "frontend repository {} has no published release assets; build locally and run `lkit frontend apply <dist-dir>`",
            self.repository
        )))
    }

    /// 从 release 解析静态资产（静态-only）：
    /// 1. 显式 asset > 精确 `static.zip` > 唯一上传的 `.zip` 资产；
    /// 2. `SHASUM256sum.txt` 存在时严格解析并与资产原生 `digest` 交叉核对（冲突必拒）；
    ///    仅清单资产不存在时回退使用有效的 GitHub 资产原生 `digest`。
    async fn static_asset_from_release(
        &self,
        headers: &HeaderMap,
        release: GithubRelease,
        requested_asset: Option<&str>,
    ) -> Result<Asset, RepositoryError> {
        let static_archive =
            select_frontend_zip_asset(&self.repository, &release, requested_asset)?;
        if let Some(state) = static_archive.state.as_deref()
            && state != "uploaded"
        {
            return Err(RepositoryError::InvalidRelease(format!(
                "asset {:?} in frontend repository {} is not ready (state={state:?})",
                static_archive.name, self.repository
            )));
        }
        let native_digest = parse_github_digest(static_archive.digest.as_deref())?;

        let mut checksum_matches = release
            .assets
            .iter()
            .filter(|asset| asset.name == "SHASUM256sum.txt");
        let checksum_asset = checksum_matches.next();
        if checksum_matches.next().is_some() {
            return Err(RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {} contains duplicate asset SHASUM256sum.txt",
                release.tag_name, self.repository
            )));
        }

        let static_sha = if let Some(checksum_asset) = checksum_asset {
            let checksum_url = Url::parse(&checksum_asset.browser_download_url)
                .map_err(RepositoryError::InvalidUrl)?;
            self.check_download_url(&checksum_url)?;
            let Some((_, body)) = self
                .client
                .get_metadata(checksum_url, headers.clone(), false)
                .await?
            else {
                unreachable!("required metadata does not return None");
            };
            let checksums = parse_checksums(&body)?;
            let manifest_sha = checksums.get(&static_archive.name).ok_or_else(|| {
                RepositoryError::ChecksumParse(format!(
                    "SHASUM256sum.txt is missing a checksum for {}",
                    static_archive.name
                ))
            })?;
            if let Some(digest_sha) = native_digest.as_deref()
                && digest_sha != manifest_sha
            {
                return Err(RepositoryError::ChecksumParse(format!(
                    "checksum conflict for {}: SHASUM256sum.txt reports {manifest_sha} but GitHub asset digest reports {digest_sha}",
                    static_archive.name
                )));
            }
            manifest_sha.clone()
        } else if let Some(digest_sha) = native_digest {
            digest_sha
        } else {
            return Err(RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {} provides neither SHASUM256sum.txt nor a valid sha256 digest for {}",
                release.tag_name, self.repository, static_archive.name
            )));
        };

        let static_url = Url::parse(&static_archive.browser_download_url)
            .map_err(RepositoryError::InvalidUrl)?;
        self.check_download_url(&static_url)?;
        Asset::checked(
            static_url,
            static_sha,
            static_archive.size,
            AssetEncoding::Identity,
        )
    }

    async fn release_by_tag(
        &self,
        headers: &HeaderMap,
        version: &Version,
    ) -> Result<GithubRelease, RepositoryError> {
        let canonical = version.to_string();
        let with_v = format!("v{canonical}");
        let bare = self.fetch_tag(headers, &canonical).await?;
        let prefixed = self.fetch_tag(headers, &with_v).await?;
        match (bare, prefixed) {
            (Some(_), Some(_)) => Err(RepositoryError::TagConflict(format!(
                "tags {canonical} and {with_v} both exist"
            ))),
            (Some(release), None) | (None, Some(release)) => Ok(release),
            (None, None) => Err(RepositoryError::VersionUnavailable {
                version: version.clone(),
            }),
        }
    }

    /// 只读查询指定 stable 版本后端在官方 Release `SHASUM256sum.txt` 中声明的
    /// 落盘原始二进制 SHA-256（仅读取元数据，不下载二进制）。
    /// 返回 `Ok(None)` 表示该版本或架构不在该仓库存在。
    pub(crate) async fn official_webserver_sha256(
        &self,
        version: &Version,
        architecture: Architecture,
    ) -> Result<Option<String>, RepositoryError> {
        if !version.pre.is_empty() || !version.build.is_empty() {
            return Ok(None);
        }
        let headers = github_headers(self.token.as_deref())?;
        let release = match self.release_by_tag(&headers, version).await {
            Ok(release) => release,
            Err(RepositoryError::VersionUnavailable { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        if release.draft || release.prerelease {
            return Ok(None);
        }
        let asset_name = webserver_asset_name(architecture);
        let Some(checksum_asset) = unique_asset(&release.assets, "SHASUM256sum.txt", version)?
        else {
            return Err(RepositoryError::InvalidRelease(format!(
                "release {version} is missing SHASUM256sum.txt"
            )));
        };
        let checksum_url = Url::parse(&checksum_asset.browser_download_url)
            .map_err(RepositoryError::InvalidUrl)?;
        self.check_download_url(&checksum_url)?;
        let Some((_, body)) = self
            .client
            .get_metadata(checksum_url, headers, false)
            .await?
        else {
            unreachable!("required metadata does not return None");
        };
        let checksums = parse_checksums(&body)?;
        Ok(checksums.get(asset_name).cloned())
    }

    async fn fetch_tag(
        &self,
        headers: &HeaderMap,
        tag: &str,
    ) -> Result<Option<GithubRelease>, RepositoryError> {
        let url = Url::parse(&format!(
            "{}/repos/{}/releases/tags/{tag}",
            self.api_root(),
            self.repository
        ))
        .map_err(RepositoryError::InvalidUrl)?;
        match self.client.get_metadata(url, headers.clone(), true).await? {
            None => Ok(None),
            Some((_, body)) => serde_json::from_slice(&body)
                .map(Some)
                .map_err(RepositoryError::InvalidJson),
        }
    }

    async fn build_release(
        &self,
        headers: &HeaderMap,
        release: GithubRelease,
        version: &Version,
        architecture: Architecture,
    ) -> Result<Release, RepositoryError> {
        let asset_name = webserver_asset_name(architecture);
        let webserver = unique_asset(&release.assets, asset_name, version)?.ok_or_else(|| {
            RepositoryError::MissingArchitecture {
                version: version.clone(),
                architecture,
            }
        })?;
        let static_archive =
            unique_asset(&release.assets, "static.zip", version)?.ok_or_else(|| {
                RepositoryError::InvalidRelease(format!(
                    "release {version} is missing the static.zip asset"
                ))
            })?;
        let checksum_asset = unique_asset(&release.assets, "SHASUM256sum.txt", version)?
            .ok_or_else(|| {
                RepositoryError::InvalidRelease(format!(
                    "release {version} is missing SHASUM256sum.txt"
                ))
            })?;

        let checksum_url = Url::parse(&checksum_asset.browser_download_url)
            .map_err(RepositoryError::InvalidUrl)?;
        validate_github_download_url(&checksum_url, &self.repository)?;
        let Some((_, body)) = self
            .client
            .get_metadata(checksum_url, headers.clone(), false)
            .await?
        else {
            unreachable!("必填元数据不会返回 None")
        };
        let checksums = parse_checksums(&body)?;
        let webserver_sha = checksums.get(asset_name).ok_or_else(|| {
            RepositoryError::ChecksumParse(format!(
                "SHASUM256sum.txt is missing a checksum for {asset_name}"
            ))
        })?;
        let static_sha = checksums.get("static.zip").ok_or_else(|| {
            RepositoryError::ChecksumParse(
                "SHASUM256sum.txt is missing a checksum for static.zip".into(),
            )
        })?;

        let webserver_url =
            Url::parse(&webserver.browser_download_url).map_err(RepositoryError::InvalidUrl)?;
        validate_github_download_url(&webserver_url, &self.repository)?;
        let static_url = Url::parse(&static_archive.browser_download_url)
            .map_err(RepositoryError::InvalidUrl)?;
        validate_github_download_url(&static_url, &self.repository)?;

        Ok(Release {
            version: version.clone(),
            assets: ReleaseAssets {
                webserver: Asset::checked(
                    webserver_url,
                    webserver_sha.clone(),
                    webserver.size,
                    AssetEncoding::Identity,
                )?,
                static_archive: Asset::checked(
                    static_url,
                    static_sha.clone(),
                    static_archive.size,
                    AssetEncoding::Identity,
                )?,
            },
        })
    }
}

fn webserver_asset_name(architecture: Architecture) -> &'static str {
    match architecture {
        Architecture::X86_64 => "landscape-webserver-x86_64",
        Architecture::Aarch64 => "landscape-webserver-aarch64",
        Architecture::Riscv64 => "landscape-webserver-riscv64-static",
        Architecture::Loongarch64 => "landscape-webserver-loongarch64-static",
    }
}

fn github_headers(token: Option<&str>) -> Result<HeaderMap, RepositoryError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_VALUE));
    headers.insert(
        HeaderName::from_static("x-github-api-version"),
        HeaderValue::from_static("2022-11-28"),
    );
    if let Some(token) = token {
        let value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            RepositoryError::UnsafeUrl("GITHUB_TOKEN contains invalid characters".into())
        })?;
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

pub(crate) fn validate_repository_name(repository: &str) -> Result<(), RepositoryError> {
    let mut parts = repository.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty()
        || name.is_empty()
        || parts.next().is_some()
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(RepositoryError::InvalidRelease(
            "GitHub repository must use owner/repo format".into(),
        ));
    }
    Ok(())
}

fn validate_github_download_url(url: &Url, repository: &str) -> Result<(), RepositoryError> {
    validate_network_url(url)?;
    let prefix = format!("/{repository}/releases/download/");
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.port_or_known_default() != Some(443)
        || url.fragment().is_some()
        || !url.path().starts_with(&prefix)
    {
        return Err(RepositoryError::UnsafeUrl(
            "GitHub asset URL must point into the current repository's release download directory"
                .into(),
        ));
    }
    Ok(())
}

fn unique_asset<'a>(
    assets: &'a [GithubAsset],
    name: &str,
    version: &Version,
) -> Result<Option<&'a GithubAsset>, RepositoryError> {
    let mut matches = assets.iter().filter(|asset| asset.name == name);
    let asset = matches.next();
    if matches.next().is_some() {
        return Err(RepositoryError::InvalidRelease(format!(
            "release {version} contains duplicate asset {name}"
        )));
    }
    Ok(asset)
}

fn parse_tag(tag: &str) -> Option<Version> {
    let value = tag.strip_prefix('v').unwrap_or(tag);
    let version = Version::parse(value).ok()?;
    if version.to_string() != value || !version.pre.is_empty() {
        return None;
    }
    Some(version)
}

fn latest_release_version(release: &GithubRelease) -> Result<Option<Version>, RepositoryError> {
    if release.draft || release.prerelease {
        return Err(RepositoryError::InvalidRelease(
            "GitHub latest release must not be a draft or prerelease".into(),
        ));
    }
    Ok(parse_tag(&release.tag_name))
}

/// 严格解析 GNU `sha256sum` 文本格式：每行 64 位小写十六进制、空格或星号、
/// 文件名。返回文件名基名到摘要的映射。
fn parse_checksums(body: &[u8]) -> Result<HashMap<String, String>, RepositoryError> {
    let text = std::str::from_utf8(body).map_err(|_| {
        RepositoryError::ChecksumParse("checksum manifest is not valid UTF-8".into())
    })?;
    let mut map = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let line_number = index + 1;
        let bytes = line.as_bytes();
        if bytes.len() < 67 {
            return Err(RepositoryError::ChecksumParse(format!(
                "line {line_number} has an invalid format"
            )));
        }
        let hex = &bytes[..64];
        if !hex
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        {
            return Err(RepositoryError::ChecksumParse(format!(
                "line {line_number} checksum is not 64 lowercase hex characters"
            )));
        }
        if bytes[64] != b' ' || !matches!(bytes[65], b' ' | b'*') {
            return Err(RepositoryError::ChecksumParse(format!(
                "line {line_number} is missing the GNU sha256sum separator"
            )));
        }
        let name = &line[66..];
        if name.is_empty()
            || name.starts_with('\\')
            || name.contains('/')
            || name == "."
            || name == ".."
        {
            return Err(RepositoryError::ChecksumParse(format!(
                "line {line_number} has an invalid file name"
            )));
        }
        if map
            .insert(name.to_string(), String::from_utf8_lossy(hex).to_string())
            .is_some()
        {
            return Err(RepositoryError::ChecksumParse(format!(
                "line {line_number} contains duplicate file name {name}"
            )));
        }
    }
    Ok(map)
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    digest: Option<String>,
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn select_frontend_zip_asset<'a>(
    repository: &str,
    release: &'a GithubRelease,
    requested_asset: Option<&str>,
) -> Result<&'a GithubAsset, RepositoryError> {
    if let Some(name) = requested_asset {
        let mut matches = release.assets.iter().filter(|asset| asset.name == name);
        let asset = matches.next().ok_or_else(|| {
            RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {repository} is missing asset {name:?}",
                release.tag_name
            ))
        })?;
        if matches.next().is_some() {
            return Err(RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {repository} contains duplicate asset {name:?}",
                release.tag_name
            )));
        }
        return Ok(asset);
    }

    let mut exact = release
        .assets
        .iter()
        .filter(|asset| asset.name == "static.zip");
    if let Some(asset) = exact.next() {
        if exact.next().is_some() {
            return Err(RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {repository} contains duplicate asset static.zip",
                release.tag_name
            )));
        }
        return Ok(asset);
    }

    let zip_assets: Vec<&GithubAsset> = release
        .assets
        .iter()
        .filter(|asset| {
            [".zip", ".tar", ".tar.gz", ".tar.zst"]
                .iter()
                .any(|ext| asset.name.to_ascii_lowercase().ends_with(ext))
        })
        .collect();
    match zip_assets.as_slice() {
        [only] => Ok(*only),
        [] => Err(RepositoryError::InvalidRelease(format!(
            "release {} in frontend repository {repository} has no uploaded zip or tar frontend asset",
            release.tag_name
        ))),
        many => {
            let names = many
                .iter()
                .map(|asset| asset.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(RepositoryError::InvalidRelease(format!(
                "release {} in frontend repository {repository} contains multiple frontend archives ({names}); pass `--asset <NAME>` to select one",
                release.tag_name
            )))
        }
    }
}

fn parse_github_digest(digest: Option<&str>) -> Result<Option<String>, RepositoryError> {
    let Some(raw) = digest else {
        return Ok(None);
    };
    let Some(hex) = raw.strip_prefix("sha256:") else {
        return Err(RepositoryError::ChecksumParse(format!(
            "unsupported GitHub asset digest format {raw:?}"
        )));
    };
    if !lkit_repository::is_valid_sha256(hex) {
        return Err(RepositoryError::ChecksumParse(format!(
            "GitHub asset digest {raw:?} is not 64 lowercase hex characters"
        )));
    }
    Ok(Some(hex.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_with_and_without_v() {
        assert_eq!(
            parse_tag("0.19.2").unwrap(),
            Version::parse("0.19.2").unwrap()
        );
        assert_eq!(
            parse_tag("v0.19.2").unwrap(),
            Version::parse("0.19.2").unwrap()
        );
        assert_eq!(parse_tag("v0.19.2-rc.1"), None);
        assert_eq!(parse_tag("0.19"), None);
        assert_eq!(parse_tag("release-0.19.2"), None);
    }

    #[test]
    fn validates_latest_release_version() {
        let release = GithubRelease {
            tag_name: "v1.2.3".into(),
            draft: false,
            prerelease: false,
            assets: Vec::new(),
        };
        assert_eq!(
            latest_release_version(&release).unwrap(),
            Some(Version::new(1, 2, 3))
        );

        let invalid_tag = GithubRelease {
            tag_name: "latest".into(),
            draft: false,
            prerelease: false,
            assets: Vec::new(),
        };
        assert!(latest_release_version(&invalid_tag).unwrap().is_none());

        let prerelease = GithubRelease {
            tag_name: "1.2.3".into(),
            draft: false,
            prerelease: true,
            assets: Vec::new(),
        };
        assert!(latest_release_version(&prerelease).is_err());
    }

    #[test]
    fn parses_checksums() {
        let body = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  landscape-webserver-x86_64\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *static.zip\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  landscape-webserver-aarch64\n";
        let map = parse_checksums(body).unwrap();
        assert_eq!(map.len(), 3);
        assert!(map.contains_key("landscape-webserver-x86_64"));
        assert!(map.contains_key("static.zip"));
        assert!(map.contains_key("landscape-webserver-aarch64"));
    }

    #[test]
    fn rejects_malformed_checksums() {
        let upper = b"0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF  landscape-webserver-x86_64\n";
        assert!(parse_checksums(upper).is_err());

        let no_separator = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/landscape-webserver-x86_64\n";
        assert!(parse_checksums(no_separator).is_err());

        let not_utf8 = [0xFFu8; 66];
        assert!(parse_checksums(&not_utf8).is_err());
    }

    #[test]
    fn rejects_checksum_paths_and_duplicates() {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(parse_checksums(format!("{digest}  ./asset\n").as_bytes()).is_err());
        assert!(parse_checksums(format!("{digest}  asset\n{digest} *asset\n").as_bytes()).is_err());
    }

    #[test]
    fn validates_repository_names() {
        assert!(validate_repository_name("owner/repo").is_ok());
        assert!(validate_repository_name("owner").is_err());
        assert!(validate_repository_name("owner/repo/extra").is_err());
        assert!(validate_repository_name("owner/re po").is_err());
    }

    #[test]
    fn validates_release_download_urls() {
        let valid = Url::parse("https://github.com/owner/repo/releases/download/v1.2.3/static.zip")
            .unwrap();
        assert!(validate_github_download_url(&valid, "owner/repo").is_ok());
        let wrong_repository =
            Url::parse("https://github.com/other/repo/releases/download/v1.2.3/static.zip")
                .unwrap();
        assert!(validate_github_download_url(&wrong_repository, "owner/repo").is_err());
    }

    #[tokio::test]
    async fn resolves_frontend_with_digest_fallback_single_zip_and_conflicts() {
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let good_sha = "1".repeat(64);
        let bad_sha = "2".repeat(64);
        let good_sha_clone = good_sha.clone();
        let bad_sha_clone = bad_sha.clone();

        let server = TestServer::start(move |path| {
            match path {
            // 1. 无 SHASUM256sum.txt，单 .zip 资产回退使用 GitHub 原生 digest
            "/repos/Cloud370/landscape-vista/releases/tags/v0.1.0-alpha.1" => TestResponse::ok(
                format!(
                    r#"{{
                        "tag_name": "v0.1.0-alpha.1",
                        "draft": false,
                        "prerelease": true,
                        "assets": [{{
                            "name": "landscape-vista-v0.1.0-alpha.1.zip",
                            "size": 1234,
                            "state": "uploaded",
                            "digest": "sha256:{good_sha_clone}",
                            "browser_download_url": "http://127.0.0.1:9/download/vista.zip"
                        }}]
                    }}"#
                )
                .into_bytes(),
            ),
            // 2. 清单与 digest 冲突 -> 必须拒绝
            "/repos/conflict/ui/releases/latest" => TestResponse::ok(
                format!(
                    r#"{{
                        "tag_name": "v1.0.0",
                        "draft": false,
                        "prerelease": false,
                        "assets": [
                            {{
                                "name": "static.zip",
                                "size": 100,
                                "state": "uploaded",
                                "digest": "sha256:{good_sha_clone}",
                                "browser_download_url": "http://127.0.0.1:9/static.zip"
                            }},
                            {{
                                "name": "SHASUM256sum.txt",
                                "size": 80,
                                "state": "uploaded",
                                "browser_download_url": "__BASE__/conflict-sums.txt"
                            }}
                        ]
                    }}"#
                )
                .into_bytes(),
            ),
            "/conflict-sums.txt" => {
                TestResponse::ok(format!("{bad_sha_clone}  static.zip\n").into_bytes())
            }
            // 3. 多个 .zip 资产 -> 缺 --asset 拒绝，指定 --asset 通过
            "/repos/multi/ui/releases/latest" => TestResponse::ok(
                format!(
                    r#"{{
                        "tag_name": "v2.0.0",
                        "draft": false,
                        "prerelease": false,
                        "assets": [
                            {{
                                "name": "ui-a.zip",
                                "size": 100,
                                "state": "uploaded",
                                "digest": "sha256:{good_sha_clone}",
                                "browser_download_url": "http://127.0.0.1:9/ui-a.zip"
                            }},
                            {{
                                "name": "ui-b.zip",
                                "size": 200,
                                "state": "uploaded",
                                "digest": "sha256:{bad_sha_clone}",
                                "browser_download_url": "http://127.0.0.1:9/ui-b.zip"
                            }}
                        ]
                    }}"#
                )
                .into_bytes(),
            ),
            // 4. prerelease 列表选择首个非 draft
            "/repos/pre/ui/releases?per_page=30&page=1" => TestResponse::ok(
                format!(
                    r#"[
                        {{"tag_name": "v0.2.0-draft", "draft": true, "prerelease": true, "assets": []}},
                        {{
                            "tag_name": "v0.2.0-rc.1",
                            "draft": false,
                            "prerelease": true,
                            "assets": [{{
                                "name": "static.zip",
                                "size": 555,
                                "state": "uploaded",
                                "digest": "sha256:{good_sha_clone}",
                                "browser_download_url": "http://127.0.0.1:9/pre.zip"
                            }}]
                        }}
                    ]"#
                )
                .into_bytes(),
            ),
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        }
        });

        // 1. 固定 prerelease tag + 单 zip + digest 回退
        let vista =
            GithubRepository::with_test_api_root("Cloud370/landscape-vista", &server.base).unwrap();
        let resolved = vista
            .resolve_frontend_archive(&FrontendQuery {
                tag: Some("v0.1.0-alpha.1"),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resolved.resolved_tag.as_deref(), Some("v0.1.0-alpha.1"));
        assert_eq!(resolved.asset.sha256, good_sha);

        // 2. 多个 .zip 资产
        let multi = GithubRepository::with_test_api_root("multi/ui", &server.base).unwrap();
        let err = multi
            .resolve_frontend_archive(&FrontendQuery::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ui-a.zip"));
        assert!(err.to_string().contains("ui-b.zip"));
        let selected = multi
            .resolve_frontend_archive(&FrontendQuery {
                asset: Some("ui-b.zip"),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(selected.asset.sha256, bad_sha);

        // 3. prerelease = true 选择首个非 draft
        let pre = GithubRepository::with_test_api_root("pre/ui", &server.base).unwrap();
        let resolved = pre
            .resolve_frontend_archive(&FrontendQuery {
                prerelease: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resolved.resolved_tag.as_deref(), Some("v0.2.0-rc.1"));

        // 4. 清单与 digest 冲突拒绝（用独立 server 替换 __BASE__）
        let conflict_good = good_sha.clone();
        let conflict_bad = bad_sha.clone();
        let conflict_server = TestServer::start(move |path| match path {
            "/conflict-sums.txt" => {
                TestResponse::ok(format!("{conflict_bad}  static.zip\n").into_bytes())
            }
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let sums_url = format!("{}/conflict-sums.txt", conflict_server.base);
        let api_server = TestServer::start(move |path| match path {
            "/repos/conflict/ui/releases/latest" => TestResponse::ok(
                format!(
                    r#"{{
                        "tag_name": "v1.0.0",
                        "draft": false,
                        "prerelease": false,
                        "assets": [
                            {{
                                "name": "static.zip",
                                "size": 100,
                                "state": "uploaded",
                                "digest": "sha256:{conflict_good}",
                                "browser_download_url": "http://127.0.0.1:9/static.zip"
                            }},
                            {{
                                "name": "SHASUM256sum.txt",
                                "size": 80,
                                "state": "uploaded",
                                "browser_download_url": "{sums_url}"
                            }}
                        ]
                    }}"#
                )
                .into_bytes(),
            ),
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let conflict =
            GithubRepository::with_test_api_root("conflict/ui", &api_server.base).unwrap();
        let err = conflict
            .resolve_frontend_archive(&FrontendQuery::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("conflict"), "unexpected: {err}");
    }
}
