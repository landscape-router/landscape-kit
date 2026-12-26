use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u64 = 1;
pub const MAX_DEPLOY_VERSION_LEN: usize = 64;
pub const WEBSERVER_X86_64: &str = "landscape-webserver-x86_64.zst";
pub const WEBSERVER_AARCH64: &str = "landscape-webserver-aarch64.zst";
pub const STATIC_ARCHIVE: &str = "static.zip";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RepositoryDescriptor {
    pub protocol_version: u64,
}

impl RepositoryDescriptor {
    pub fn v1() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
        }
    }

    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_protocol(self.protocol_version)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StableChannel {
    pub protocol_version: u64,
    pub version: String,
}

impl StableChannel {
    pub fn new(version: &Version) -> Result<Self, ProtocolError> {
        validate_stable_version(version)?;
        Ok(Self {
            protocol_version: PROTOCOL_VERSION,
            version: version.to_string(),
        })
    }

    pub fn parsed_version(&self) -> Result<Version, ProtocolError> {
        validate_protocol(self.protocol_version)?;
        parse_stable_version(&self.version)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReleaseManifest {
    pub protocol_version: u64,
    pub version: String,
    pub assets: RepositoryAssets,
}

impl ReleaseManifest {
    pub fn new(version: &Version, assets: RepositoryAssets) -> Result<Self, ProtocolError> {
        validate_stable_version(version)?;
        Ok(Self {
            protocol_version: PROTOCOL_VERSION,
            version: version.to_string(),
            assets,
        })
    }

    pub fn parsed_version(&self) -> Result<Version, ProtocolError> {
        validate_protocol(self.protocol_version)?;
        parse_stable_version(&self.version)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RepositoryAssets {
    pub webserver: WebserverAssets,
    #[serde(rename = "static")]
    pub static_archive: RepositoryAsset,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebserverAssets {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x86_64: Option<RepositoryAsset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aarch64: Option<RepositoryAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub riscv64: Option<RepositoryAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loongarch64: Option<RepositoryAsset>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RepositoryAsset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_decompressed: Option<String>,
}

impl RepositoryAsset {
    pub fn new(url: String, sha256: String, size: u64) -> Result<Self, ProtocolError> {
        if size == 0 {
            return Err(ProtocolError::InvalidAssetSize);
        }
        if !is_valid_sha256(&sha256) {
            return Err(ProtocolError::InvalidSha256);
        }
        Ok(Self {
            url,
            sha256,
            size,
            sha256_decompressed: None,
        })
    }

    pub fn with_decompressed_sha256(mut self, sha256: String) -> Result<Self, ProtocolError> {
        if !is_valid_sha256(&sha256) {
            return Err(ProtocolError::InvalidSha256);
        }
        self.sha256_decompressed = Some(sha256);
        Ok(self)
    }

    pub fn validate_decompressed_sha256(&self) -> Result<(), ProtocolError> {
        if let Some(sha256) = &self.sha256_decompressed
            && !is_valid_sha256(sha256)
        {
            return Err(ProtocolError::InvalidSha256);
        }
        Ok(())
    }
}

pub fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn parse_deploy_version(value: &str) -> Result<Version, ProtocolError> {
    if value.len() > MAX_DEPLOY_VERSION_LEN {
        return Err(ProtocolError::VersionTooLong(value.len()));
    }
    let version = Version::parse(value).map_err(ProtocolError::InvalidVersion)?;
    validate_deploy_version(&version)?;
    if version.to_string() != value {
        return Err(ProtocolError::NonCanonicalVersion(value.into()));
    }
    Ok(version)
}

pub fn validate_deploy_version(version: &Version) -> Result<(), ProtocolError> {
    if !version.build.is_empty() {
        return Err(ProtocolError::BuildMetadataUnsupported(version.clone()));
    }
    let rendered = version.to_string();
    if rendered.len() > MAX_DEPLOY_VERSION_LEN {
        return Err(ProtocolError::VersionTooLong(rendered.len()));
    }
    Ok(())
}

pub fn parse_stable_version(value: &str) -> Result<Version, ProtocolError> {
    let version = Version::parse(value).map_err(ProtocolError::InvalidVersion)?;
    validate_stable_version(&version)?;
    if version.to_string() != value {
        return Err(ProtocolError::NonCanonicalVersion(value.into()));
    }
    Ok(version)
}

pub fn validate_stable_version(version: &Version) -> Result<(), ProtocolError> {
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(ProtocolError::UnstableVersion(version.clone()));
    }
    Ok(())
}

pub fn validate_protocol(protocol_version: u64) -> Result<(), ProtocolError> {
    if protocol_version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(ProtocolError::UnsupportedProtocol(protocol_version))
    }
}

pub fn zip_path_parts(relative: &str) -> Result<Vec<&str>, ZipPathError> {
    if relative.starts_with('/') {
        return Err(ZipPathError::AbsolutePath);
    }
    if relative.contains('\\') || relative.contains('\0') {
        return Err(ZipPathError::InvalidCharacters);
    }
    let mut parts = Vec::new();
    for part in relative.split('/') {
        if part.is_empty() {
            continue;
        }
        if matches!(part, "." | "..") {
            return Err(ZipPathError::DotComponent);
        }
        if part.contains(':') {
            return Err(ZipPathError::DrivePrefix);
        }
        parts.push(part);
    }
    Ok(parts)
}

/// 严格 ZIP 路径分段校验：拒绝绝对路径、空中间段（重复 `/`）、`.`/`..`、
/// 盘符与反斜杠/空字节；仅允许单个末尾 `/`（目录条目）。
pub fn strict_zip_path_parts(raw: &str) -> Result<Vec<&str>, ZipPathError> {
    if raw.starts_with('/') {
        return Err(ZipPathError::AbsolutePath);
    }
    if raw.contains('\\') || raw.contains('\0') {
        return Err(ZipPathError::InvalidCharacters);
    }
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() {
            return Err(ZipPathError::EmptyComponent);
        }
        if matches!(part, "." | "..") {
            return Err(ZipPathError::DotComponent);
        }
        if part.contains(':') {
            return Err(ZipPathError::DrivePrefix);
        }
        parts.push(part);
    }
    Ok(parts)
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ZipPathError {
    #[error("path must not be absolute")]
    AbsolutePath,
    #[error("path contains empty path segments")]
    EmptyComponent,
    #[error("path contains invalid characters")]
    InvalidCharacters,
    #[error("path contains . or .. components")]
    DotComponent,
    #[error("path contains a drive prefix")]
    DrivePrefix,
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unsupported repository protocol version {0}")]
    UnsupportedProtocol(u64),
    #[error("invalid semantic version: {0}")]
    InvalidVersion(semver::Error),
    #[error("version must use canonical SemVer: {0}")]
    NonCanonicalVersion(String),
    #[error("prerelease and build metadata are not supported: {0}")]
    UnstableVersion(Version),
    #[error("build metadata is not supported: {0}")]
    BuildMetadataUnsupported(Version),
    #[error("version string length {0} exceeds maximum {MAX_DEPLOY_VERSION_LEN}")]
    VersionTooLong(usize),
    #[error("asset size must be greater than zero")]
    InvalidAssetSize,
    #[error("asset sha256 must contain 64 lowercase hexadecimal characters")]
    InvalidSha256,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_stable_version() {
        assert_eq!(
            parse_stable_version("1.2.3").unwrap(),
            Version::new(1, 2, 3)
        );
    }

    #[test]
    fn rejects_prerelease_and_build_versions() {
        assert!(parse_stable_version("1.2.3-beta.1").is_err());
        assert!(parse_stable_version("1.2.3+build.1").is_err());
    }

    #[test]
    fn creates_valid_asset() {
        let asset = RepositoryAsset::new("static.zip".into(), "a".repeat(64), 42).unwrap();
        assert_eq!(asset.size, 42);
    }

    #[test]
    fn validates_deploy_versions_with_prerelease_and_length_limit() {
        assert_eq!(
            parse_deploy_version("0.30.0-dev.42").unwrap(),
            Version::parse("0.30.0-dev.42").unwrap()
        );
        assert_eq!(
            parse_deploy_version("1.2.3").unwrap(),
            Version::new(1, 2, 3)
        );
        assert!(matches!(
            parse_deploy_version("1.2.3+build.1"),
            Err(ProtocolError::BuildMetadataUnsupported(_))
        ));
        let too_long = format!("1.2.3-{}", "a".repeat(MAX_DEPLOY_VERSION_LEN));
        assert!(matches!(
            parse_deploy_version(&too_long),
            Err(ProtocolError::VersionTooLong(_))
        ));
    }

    #[test]
    fn validates_optional_decompressed_sha256() {
        let asset = RepositoryAsset::new("a.zst".into(), "a".repeat(64), 42)
            .unwrap()
            .with_decompressed_sha256("b".repeat(64))
            .unwrap();
        assert_eq!(asset.sha256_decompressed.as_deref(), Some(&*"b".repeat(64)));
        assert!(asset.validate_decompressed_sha256().is_ok());
        assert!(
            RepositoryAsset::new("a.zst".into(), "a".repeat(64), 42)
                .unwrap()
                .with_decompressed_sha256("INVALID".into())
                .is_err()
        );
    }

    #[test]
    fn validates_zip_relative_paths() {
        assert_eq!(
            zip_path_parts("assets/app.js").unwrap(),
            ["assets", "app.js"]
        );
        assert_eq!(
            zip_path_parts("assets//app.js").unwrap(),
            ["assets", "app.js"]
        );
        assert_eq!(zip_path_parts("/app.js"), Err(ZipPathError::AbsolutePath));
        assert_eq!(zip_path_parts("../app.js"), Err(ZipPathError::DotComponent));
        assert_eq!(zip_path_parts("C:/app.js"), Err(ZipPathError::DrivePrefix));
        assert_eq!(
            zip_path_parts("assets\\app.js"),
            Err(ZipPathError::InvalidCharacters)
        );
        assert_eq!(
            strict_zip_path_parts("assets/app.js").unwrap(),
            ["assets", "app.js"]
        );
        assert_eq!(strict_zip_path_parts("assets/").unwrap(), ["assets"]);
        assert_eq!(
            strict_zip_path_parts("/assets/app.js"),
            Err(ZipPathError::AbsolutePath)
        );
        assert_eq!(
            strict_zip_path_parts("assets//app.js"),
            Err(ZipPathError::EmptyComponent)
        );
    }
}
