use crate::daemon_operations::timeline::Step;
use crate::workflows::operation_control as control;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::plan::InstallError;
use super::repository::download::{
    DownloadClient, MAX_DECOMPRESSED_BYTES, decompress_zstd, extract_static_archive,
};
use super::repository::{Architecture, AssetEncoding, Release, RepositoryError};
use super::root::InstallRoot;

pub(crate) const WEBSERVER_BINARY: &str = "landscape-webserver";
pub(crate) const STATIC_DIR: &str = "static";

pub(crate) struct BuiltRelease {
    pub frontend: Option<crate::deployment::state::FrontendState>,
    pub webserver_sha256: String,
    pub webserver_size: u64,
    /// The on-disk binary came from a verified download or matched a known repository digest.
    pub decompressed_verified: bool,
}

struct StagingDirCleanup {
    path: Option<PathBuf>,
}

impl StagingDirCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagingDirCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub(crate) async fn build_release(
    root: &InstallRoot,
    release: &Release,
) -> Result<BuiltRelease, InstallError> {
    build_release_with_policy(root, release, false).await
}
pub(crate) async fn build_release_with_policy(
    root: &InstallRoot,
    release: &Release,
    official: bool,
) -> Result<BuiltRelease, InstallError> {
    let version = &release.version;
    let releases_dir = crate::backup::rollback::resolve_in_root_releases_dir(root, true)?;
    let final_path = releases_dir.join(version.to_string());
    control::step(Step::CheckingCache);
    if let Some(mut built) = reuse_existing_release(&final_path, release)? {
        control::step(Step::ReusingCache);
        control::step(Step::PreparingFrontend);
        if !official {
            built.frontend = crate::frontend::apply_frontend(version, &final_path).await?;
        }
        if built.frontend.is_none() {
            crate::frontend::ensure_official_static_dir(version, &final_path)?;
        }
        return Ok(built);
    }
    let tmp = releases_dir.join(format!(
        ".install-{version}-{}-{}.tmp",
        std::process::id(),
        Uuid::now_v7()
    ));
    std::fs::create_dir(&tmp).map_err(InstallError::Io)?;
    let mut tmp_cleanup = StagingDirCleanup::new(tmp.clone());
    let mut built = build_release_inner(release, &tmp).await?;
    control::step(Step::PreparingFrontend);
    if !official {
        built.frontend = crate::frontend::apply_frontend(version, &tmp).await?;
    }
    match std::fs::symlink_metadata(&final_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(&tmp, &final_path)?;
            tmp_cleanup.disarm();
        }
        Ok(_)
            if release.assets.webserver.encoding == AssetEncoding::Zstd
                && release.assets.webserver.sha256_decompressed.is_none() =>
        {
            // The inline workflow shares its build directory with the cache. Keep the
            // existing directory only when its binary matches the newly verified download.
            let mut verified = release.clone();
            verified.assets.webserver.sha256_decompressed = Some(built.webserver_sha256.clone());
            reuse_existing_release(&final_path, &verified)?
                .ok_or_else(|| InstallError::ReleaseExists(version.to_string()))?;
            crate::frontend::replace_static_dir(&final_path, &tmp.join(STATIC_DIR))?;
        }
        Ok(_) => return Err(InstallError::ReleaseExists(version.to_string())),
        Err(error) => return Err(error.into()),
    }
    Ok(built)
}

fn is_missing_or_not_dir(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
        || error.kind() == std::io::ErrorKind::NotADirectory
        || error.raw_os_error() == Some(libc::ENOTDIR)
}

fn require_real_dir(path: &Path, version: &semver::Version) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(InstallError::ReleaseExists(version.to_string())),
        Err(error) if is_missing_or_not_dir(&error) => {
            Err(InstallError::ReleaseExists(version.to_string()))
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn require_real_file(path: &Path, version: &semver::Version) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => Err(InstallError::ReleaseExists(version.to_string())),
        Err(error) if is_missing_or_not_dir(&error) => {
            Err(InstallError::ReleaseExists(version.to_string()))
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn hash_regular_file(
    path: &Path,
    version: &semver::Version,
) -> Result<(String, u64), InstallError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            if is_missing_or_not_dir(&error)
                || error.kind() == std::io::ErrorKind::IsADirectory
                || error.raw_os_error() == Some(libc::ELOOP)
            {
                InstallError::ReleaseExists(version.to_string())
            } else {
                InstallError::Io(error)
            }
        })?;
    if !file
        .metadata()
        .map_err(InstallError::Io)?
        .file_type()
        .is_file()
    {
        return Err(InstallError::ReleaseExists(version.to_string()));
    }
    hash_reader(file)
}

/// A cache hit requires a matching disk digest, host ELF architecture, and static archive.
/// A missing directory or a Zstd manifest without a disk digest requires a fresh download.
pub(crate) fn reuse_existing_release(
    final_path: &Path,
    release: &Release,
) -> Result<Option<BuiltRelease>, InstallError> {
    let metadata = match std::fs::symlink_metadata(final_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    };
    if !metadata.file_type().is_dir() {
        return Err(InstallError::ReleaseExists(release.version.to_string()));
    }
    let binary = final_path.join(WEBSERVER_BINARY);
    let static_dir = final_path.join(STATIC_DIR);
    let static_zip = final_path.join("static.zip");
    require_real_file(&binary, &release.version)?;
    require_real_dir(&static_dir, &release.version)?;
    require_real_file(&static_dir.join("index.html"), &release.version)?;
    require_real_file(&static_zip, &release.version)?;

    let (static_sha, static_size) = hash_regular_file(&static_zip, &release.version)?;
    let archive = &release.assets.static_archive;
    if static_sha != archive.sha256 || static_size != archive.size {
        return Err(InstallError::ReleaseExists(release.version.to_string()));
    }
    let webserver = &release.assets.webserver;
    let expected_sha256 = match webserver.encoding {
        AssetEncoding::Identity => webserver.sha256.as_str(),
        AssetEncoding::Zstd => match webserver.sha256_decompressed.as_deref() {
            Some(digest) => digest,
            None => return Ok(None),
        },
    };
    let (webserver_sha256, webserver_size) = hash_regular_file(&binary, &release.version)?;
    if webserver_sha256 != expected_sha256
        || (webserver.encoding == AssetEncoding::Identity && webserver_size != webserver.size)
        || verify_host_binary(&binary).is_err()
    {
        return Err(InstallError::ReleaseExists(release.version.to_string()));
    }
    Ok(Some(BuiltRelease {
        frontend: None,
        webserver_sha256,
        webserver_size,
        decompressed_verified: true,
    }))
}

pub(crate) fn verify_host_binary(binary: &Path) -> Result<(), InstallError> {
    let actual = crate::package::elf(binary).map_err(|error| {
        RepositoryError::InvalidRelease(format!("invalid webserver executable: {error}"))
    })?;
    if Some(actual) != Architecture::host() {
        return Err(RepositoryError::InvalidRelease(format!(
            "webserver ELF architecture {} does not match host {}",
            actual.key(),
            std::env::consts::ARCH,
        ))
        .into());
    }
    Ok(())
}

async fn build_release_inner(release: &Release, tmp: &Path) -> Result<BuiltRelease, InstallError> {
    let built = fetch_webserver_asset(release, tmp).await?;
    verify_host_binary(&tmp.join(WEBSERVER_BINARY))?;
    fetch_static_asset(release, tmp).await?;
    Ok(built)
}

/// 下载并校验后端资产,解压到 `target_dir/landscape-webserver` 并设置执行权限。
/// 返回落盘后端的实际摘要与大小。
pub(crate) async fn fetch_webserver_asset(
    release: &Release,
    target_dir: &Path,
) -> Result<BuiltRelease, InstallError> {
    let client = DownloadClient::new()?;
    let webserver = &release.assets.webserver;
    control::step(Step::DownloadingBinary);
    let webserver_raw = target_dir.join("webserver.download");
    client
        .download_asset(
            &release.version,
            webserver,
            "Landscape webserver",
            &webserver_raw,
        )
        .await?;
    control::step(Step::UnpackingBinary);
    let webserver_binary = target_dir.join(WEBSERVER_BINARY);
    match webserver.encoding {
        AssetEncoding::Zstd => {
            if let Err(error) = decompress_zstd(
                &release.version,
                &webserver_raw,
                &webserver_binary,
                MAX_DECOMPRESSED_BYTES,
            ) {
                let _ = std::fs::remove_file(&webserver_raw);
                return Err(error.into());
            }
            std::fs::remove_file(&webserver_raw).map_err(InstallError::Io)?;
        }
        AssetEncoding::Identity => {
            std::fs::rename(&webserver_raw, &webserver_binary).map_err(InstallError::Io)?;
        }
    }
    set_mode(&webserver_binary, 0o755)?;
    let (webserver_sha256, webserver_size) = hash_file(&webserver_binary)?;
    if let Some(expected) = webserver.sha256_decompressed.as_deref()
        && webserver_sha256 != expected
    {
        let _ = std::fs::remove_file(&webserver_binary);
        return Err(InstallError::Repository(RepositoryError::ChecksumParse(
            format!(
                "decompressed webserver sha256 {webserver_sha256} does not match manifest sha256_decompressed {expected}"
            ),
        )));
    }
    Ok(BuiltRelease {
        frontend: None,
        webserver_sha256,
        webserver_size,
        decompressed_verified: true,
    })
}

/// 下载并校验静态压缩包,解压到 `target_dir/static`。
pub(crate) async fn fetch_static_asset(
    release: &Release,
    target_dir: &Path,
) -> Result<(), InstallError> {
    let client = DownloadClient::new()?;
    control::step(Step::DownloadingStatic);
    let static_archive = &release.assets.static_archive;
    let static_zip = target_dir.join("static.zip");
    client
        .download_asset(
            &release.version,
            static_archive,
            "Landscape static assets",
            &static_zip,
        )
        .await?;
    control::step(Step::UnpackingStatic);
    extract_static_archive(
        &release.version,
        &static_zip,
        static_archive.size,
        &target_dir.join(STATIC_DIR),
    )?;
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), InstallError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(InstallError::Io)
}

pub(crate) fn hash_file(path: &Path) -> Result<(String, u64), InstallError> {
    let file = std::fs::File::open(path).map_err(InstallError::Io)?;
    hash_reader(file)
}

/// Hash exactly what the consumer reads, including when the source is being replaced.
pub(crate) struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}
impl<R> HashingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }
    pub fn finish(self) -> String {
        hex(&self.hasher.finalize())
    }
}
impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

pub(crate) fn hash_reader(file: impl Read) -> Result<(String, u64), InstallError> {
    let mut reader = HashingReader::new(file);
    let size = std::io::copy(&mut reader, &mut std::io::sink())?;
    Ok((reader.finish(), size))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn hash_str(content: &str) -> String {
    hex(&Sha256::digest(content.as_bytes()))
}

fn hash(content: &str) -> String {
    hash_str(content)
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;
    use crate::release::repository::{Asset, AssetEncoding, Release, ReleaseAssets};

    static BINARY: std::sync::LazyLock<[u8; 128]> =
        std::sync::LazyLock::new(crate::package::tests::host_elf);

    fn valid_static_zip(index_html: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("static/index.html", options).unwrap();
        writer.write_all(index_html).unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn version() -> semver::Version {
        semver::Version::new(1, 2, 3)
    }

    fn temp_root(name: &str) -> (InstallRoot, crate::deployment::layout::TerritoryOverride) {
        let root = std::env::temp_dir().join(format!(
            "lkit-artifacts-test-{name}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let territory = root.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        (
            InstallRoot {
                install_root: root.clone(),
                canonical: root,
            },
            guard,
        )
    }

    fn sha256_bytes(bytes: &[u8]) -> (String, u64) {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        (hex(&hasher.finalize()), bytes.len() as u64)
    }

    fn asset(url: &str, bytes: &[u8]) -> Asset {
        let (sha, size) = sha256_bytes(bytes);
        Asset::checked(Url::parse(url).unwrap(), sha, size, AssetEncoding::Identity).unwrap()
    }

    fn release(webserver: Asset, static_archive: Asset) -> Release {
        Release {
            version: version(),
            assets: ReleaseAssets {
                webserver,
                static_archive,
            },
        }
    }

    fn write_trusted_dir(final_dir: &std::path::Path, binary: &[u8], static_zip: &[u8]) {
        let static_dir = final_dir.join(STATIC_DIR);
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(final_dir.join(WEBSERVER_BINARY), binary).unwrap();
        std::fs::write(final_dir.join("static.zip"), static_zip).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html></html>").unwrap();
    }

    fn has_install_staging_dirs(releases_dir: &Path) -> bool {
        std::fs::read_dir(releases_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".install-"))
    }

    #[tokio::test]
    async fn reuses_trusted_existing_release_without_downloading() {
        let (root, _guard) = temp_root("reuse-trusted");
        let final_dir = root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(&final_dir).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
        // 写入旧第三方页面，验证切回官方后复用缓存会从官方 static.zip 重建 static/，不会复活旧第三方页面。
        std::fs::write(
            final_dir.join(STATIC_DIR).join("index.html"),
            b"<html>stale-custom</html>",
        )
        .unwrap();
        let release = release(
            Asset::checked(
                Url::parse("https://example.com/landscape-webserver.zst").unwrap(),
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                1,
                AssetEncoding::Zstd,
            )
            .unwrap()
            .with_decompressed_sha256(Some(sha256_bytes(BINARY.as_slice()).0))
            .unwrap(),
            asset("https://example.com/static.zip", &static_zip),
        );
        let (expected_sha, expected_size) = sha256_bytes(BINARY.as_slice());
        let built = build_release(&root, &release).await.unwrap();
        assert_eq!(built.webserver_sha256, expected_sha);
        assert_eq!(built.webserver_size, expected_size);
        assert_eq!(
            std::fs::read(final_dir.join(WEBSERVER_BINARY)).unwrap(),
            BINARY.as_slice()
        );
        assert_eq!(
            std::fs::read(final_dir.join(STATIC_DIR).join("index.html")).unwrap(),
            b"<html>official</html>",
            "reusing a cached release with official frontend must rebuild static/ from official static.zip"
        );
        assert!(!has_install_staging_dirs(&root.canonical.join("releases")));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn cached_release_with_an_old_marker_can_be_rolled_back_and_retried() {
        use crate::deployment::transaction::{self, Protocol, TransactionFile};
        use crate::workflows::switch;
        let (root, _guard) = temp_root("reuse-after-trial");
        let target = root.canonical.join("releases/1.2.3");
        let zip = valid_static_zip(b"release pages");
        write_trusted_dir(&target, BINARY.as_slice(), &zip);
        let marker = target.join(".lkit-switch-candidate");
        std::fs::write(&marker, "old").unwrap();
        let release = release(
            asset("http://127.0.0.1/binary", BINARY.as_slice()),
            asset("http://127.0.0.1/static.zip", &zip),
        );
        std::fs::create_dir_all(root.canonical.join("releases/1.0.0")).unwrap();
        crate::backup::rollback::restore_current(&root, "releases/1.0.0").unwrap();
        for retry in [false, true] {
            let mut tx =
                TransactionFile::new_switch(&root, &semver::Version::new(1, 0, 0), &version())
                    .unwrap();
            tx.select_protocol(Protocol::ProtectedSwitch);
            transaction::workspace::select(&mut tx);
            transaction::workspace::prepare(&root, &tx).unwrap();
            switch::build_staged(&root, &tx, &release, true)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&marker).unwrap(), b"old");
            switch::publish_staged(&root, &tx).unwrap();
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), tx.transaction_id);
            crate::backup::rollback::restore_current(&root, "releases/1.2.3").unwrap();
            if retry {
                switch::cleanup_publication(&root, &tx).unwrap();
                assert!(!marker.exists());
            } else {
                switch::rollback_staged(&root, &tx).unwrap();
                assert_eq!(std::fs::read(&marker).unwrap(), b"old");
            }
        }
        std::fs::remove_dir_all(root.canonical).unwrap();
    }

    #[tokio::test]
    async fn staged_zstd_without_disk_digest_downloads_instead_of_copying_cache() {
        use crate::deployment::transaction::TransactionFile;
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let compressed = zstd::encode_all(BINARY.as_slice(), 1).unwrap();
        let static_zip = valid_static_zip(b"published page");
        let old = [BINARY.as_slice(), b"different same-version build"].concat();
        let (root, _guard) = temp_root("unverified-zstd-cache");
        let final_dir = root.canonical.join("releases/1.2.3");
        write_trusted_dir(&final_dir, &old, &static_zip);

        let (sha256, size) = sha256_bytes(&compressed);
        let web_zip = static_zip.clone();
        let server = TestServer::start(move |path| match path {
            "/binary.zst" => TestResponse::ok(compressed.clone()),
            "/static.zip" => TestResponse::ok(web_zip.clone()),
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let release = release(
            Asset::checked(
                Url::parse(&format!("{}/binary.zst", server.base)).unwrap(),
                sha256,
                size,
                AssetEncoding::Zstd,
            )
            .unwrap(),
            asset(&format!("{}/static.zip", server.base), &static_zip),
        );
        assert!(
            reuse_existing_release(&final_dir, &release)
                .unwrap()
                .is_none()
        );
        let tx =
            TransactionFile::new_switch(&root, &semver::Version::new(1, 0, 0), &version()).unwrap();
        let built = crate::workflows::switch::build_staged(&root, &tx, &release, true)
            .await
            .unwrap();
        let staged = crate::deployment::layout::territory_transactions_dir()
            .join(tx.transaction_id)
            .join("target/releases/1.2.3");
        assert!(built.decompressed_verified);
        assert_eq!(built.webserver_sha256, sha256_bytes(BINARY.as_slice()).0);
        assert_eq!(
            std::fs::read(staged.join(WEBSERVER_BINARY)).unwrap(),
            BINARY.as_slice()
        );
        assert_eq!(
            std::fs::read(final_dir.join(WEBSERVER_BINARY)).unwrap(),
            old
        );
        assert_eq!(server.request_paths(), ["/binary.zst", "/static.zip"]);
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn matching_digest_does_not_bypass_webserver_architecture_check() {
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let foreign = crate::package::tests::foreign_elf();
        let server = TestServer::start(move |path| match path {
            "/binary" => TestResponse::ok(foreign.to_vec()),
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let static_zip = valid_static_zip(b"published page");
        let release = release(
            asset(&format!("{}/binary", server.base), &foreign),
            asset(&format!("{}/static.zip", server.base), &static_zip),
        );
        let (root, _guard) = temp_root("cache-foreign-elf");
        let final_dir = root.canonical.join("releases/1.2.3");
        write_trusted_dir(&final_dir, &foreign, &static_zip);
        assert!(matches!(
            reuse_existing_release(&final_dir, &release),
            Err(InstallError::ReleaseExists(_))
        ));
        assert!(server.request_paths().is_empty());
        std::fs::remove_dir_all(&final_dir).unwrap();
        assert!(matches!(
            build_release(&root, &release).await,
            Err(InstallError::Repository(RepositoryError::InvalidRelease(_)))
        ));
        assert_eq!(server.request_paths(), ["/binary"]);
        assert!(!final_dir.exists());
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn reuses_identity_release_when_binary_matches_manifest() {
        let (root, _guard) = temp_root("reuse-identity");
        let final_dir = root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(&final_dir).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
        let release = release(
            asset("https://example.com/landscape-webserver", BINARY.as_slice()),
            asset("https://example.com/static.zip", &static_zip),
        );
        let (expected_sha, expected_size) = sha256_bytes(BINARY.as_slice());
        let built = build_release(&root, &release).await.unwrap();
        assert_eq!(built.webserver_sha256, expected_sha);
        assert_eq!(built.webserver_size, expected_size);
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn blocks_existing_release_when_static_archive_disagrees() {
        let (root, _guard) = temp_root("reuse-static-mismatch");
        let final_dir = root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(&final_dir).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
        let release = release(
            asset("https://example.com/landscape-webserver", BINARY.as_slice()),
            asset("https://example.com/static.zip", b"other-content"),
        );
        assert!(matches!(
            build_release(&root, &release).await,
            Err(InstallError::ReleaseExists(_))
        ));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn blocks_identity_release_when_binary_drifted() {
        let (root, _guard) = temp_root("reuse-binary-drift");
        let final_dir = root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(&final_dir).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
        let release = release(
            asset(
                "https://example.com/landscape-webserver",
                b"manifest-binary",
            ),
            asset("https://example.com/static.zip", &static_zip),
        );
        assert!(matches!(
            build_release(&root, &release).await,
            Err(InstallError::ReleaseExists(_))
        ));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn blocks_symlink_release_directory() {
        let (root, _guard) = temp_root("reuse-symlink");
        let releases = root.canonical.join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let outside = root.canonical.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, releases.join("1.2.3")).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        let release = release(
            asset("https://example.com/landscape-webserver", BINARY.as_slice()),
            asset("https://example.com/static.zip", &static_zip),
        );
        assert!(matches!(
            build_release(&root, &release).await,
            Err(InstallError::ReleaseExists(_))
        ));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[test]
    fn reuse_existing_release_rejects_symlinked_required_entries() {
        let static_zip = valid_static_zip(b"<html>official</html>");
        let rel = release(
            asset("https://example.com/landscape-webserver", BINARY.as_slice()),
            asset("https://example.com/static.zip", &static_zip),
        );

        // 1. Symlinked landscape-webserver
        {
            let (root, _guard) = temp_root("reuse-symlink-binary");
            let final_dir = root.canonical.join("releases/1.2.3");
            write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
            let outside = root.canonical.join("outside-binary");
            std::fs::write(&outside, BINARY.as_slice()).unwrap();
            std::fs::remove_file(final_dir.join(WEBSERVER_BINARY)).unwrap();
            std::os::unix::fs::symlink(&outside, final_dir.join(WEBSERVER_BINARY)).unwrap();
            assert!(matches!(
                reuse_existing_release(&final_dir, &rel),
                Err(InstallError::ReleaseExists(_))
            ));
            let _ = std::fs::remove_dir_all(&root.install_root);
        }

        // 2. Symlinked static directory
        {
            let (root, _guard) = temp_root("reuse-symlink-static-dir");
            let final_dir = root.canonical.join("releases/1.2.3");
            write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
            let outside_static = root.canonical.join("outside-static");
            std::fs::create_dir_all(&outside_static).unwrap();
            std::fs::write(outside_static.join("index.html"), b"<html></html>").unwrap();
            std::fs::remove_dir_all(final_dir.join(STATIC_DIR)).unwrap();
            std::os::unix::fs::symlink(&outside_static, final_dir.join(STATIC_DIR)).unwrap();
            assert!(matches!(
                reuse_existing_release(&final_dir, &rel),
                Err(InstallError::ReleaseExists(_))
            ));
            let _ = std::fs::remove_dir_all(&root.install_root);
        }

        // 3. Symlinked static/index.html
        {
            let (root, _guard) = temp_root("reuse-symlink-index");
            let final_dir = root.canonical.join("releases/1.2.3");
            write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
            let outside_index = root.canonical.join("outside-index.html");
            std::fs::write(&outside_index, b"<html></html>").unwrap();
            std::fs::remove_file(final_dir.join(STATIC_DIR).join("index.html")).unwrap();
            std::os::unix::fs::symlink(
                &outside_index,
                final_dir.join(STATIC_DIR).join("index.html"),
            )
            .unwrap();
            assert!(matches!(
                reuse_existing_release(&final_dir, &rel),
                Err(InstallError::ReleaseExists(_))
            ));
            let _ = std::fs::remove_dir_all(&root.install_root);
        }

        // 4. Symlinked static.zip
        {
            let (root, _guard) = temp_root("reuse-symlink-static-zip");
            let final_dir = root.canonical.join("releases/1.2.3");
            write_trusted_dir(&final_dir, BINARY.as_slice(), &static_zip);
            let outside_zip = root.canonical.join("outside-static.zip");
            std::fs::write(&outside_zip, &static_zip).unwrap();
            std::fs::remove_file(final_dir.join("static.zip")).unwrap();
            std::os::unix::fs::symlink(&outside_zip, final_dir.join("static.zip")).unwrap();
            assert!(matches!(
                reuse_existing_release(&final_dir, &rel),
                Err(InstallError::ReleaseExists(_))
            ));
            let _ = std::fs::remove_dir_all(&root.install_root);
        }
    }

    #[tokio::test]
    async fn blocks_incomplete_existing_release_directory() {
        let (root, _guard) = temp_root("reuse-incomplete");
        std::fs::create_dir_all(root.canonical.join("releases/1.2.3")).unwrap();
        let static_zip = valid_static_zip(b"<html>official</html>");
        let release = release(
            asset("https://example.com/landscape-webserver", BINARY.as_slice()),
            asset("https://example.com/static.zip", &static_zip),
        );
        assert!(matches!(
            build_release(&root, &release).await,
            Err(InstallError::ReleaseExists(_))
        ));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn downloads_when_target_release_directory_is_missing() {
        use std::collections::HashMap;
        use std::io::Write;

        use crate::release::repository::test_server::{TestResponse, TestServer};

        let static_zip = {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("static/index.html", options).unwrap();
            writer.write_all(b"<h1>hello</h1>").unwrap();
            writer.finish().unwrap().into_inner()
        };
        let files = HashMap::from([
            ("/landscape-webserver".to_string(), BINARY.to_vec()),
            ("/static.zip".to_string(), static_zip.clone()),
        ]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let (binary_sha, binary_size) = sha256_bytes(BINARY.as_slice());
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let release = release(
            Asset::checked(
                Url::parse(&format!("{}/landscape-webserver", server.base)).unwrap(),
                binary_sha.clone(),
                binary_size,
                AssetEncoding::Identity,
            )
            .unwrap(),
            Asset::checked(
                Url::parse(&format!("{}/static.zip", server.base)).unwrap(),
                static_sha,
                static_size,
                AssetEncoding::Identity,
            )
            .unwrap(),
        );
        let (root, _guard) = temp_root("no-existing");
        let built = build_release(&root, &release).await.unwrap();
        assert_eq!(built.webserver_sha256, binary_sha);
        assert_eq!(built.webserver_size, binary_size);
        assert_eq!(
            std::fs::read(root.canonical.join("releases/1.2.3/landscape-webserver")).unwrap(),
            BINARY.as_slice()
        );
        assert!(
            root.canonical
                .join("releases/1.2.3/static/index.html")
                .is_file()
        );
        assert!(!has_install_staging_dirs(&root.canonical.join("releases")));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn build_release_zstd_removes_download_artifact_and_staging_dirs() {
        use std::collections::HashMap;
        use std::io::Write;

        use crate::release::repository::test_server::{TestResponse, TestServer};

        let compressed_binary = zstd::encode_all(BINARY.as_slice(), 1).unwrap();
        let static_zip = {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("static/index.html", options).unwrap();
            writer.write_all(b"<h1>hello</h1>").unwrap();
            writer.finish().unwrap().into_inner()
        };
        let files = HashMap::from([
            (
                "/landscape-webserver.zst".to_string(),
                compressed_binary.clone(),
            ),
            ("/static.zip".to_string(), static_zip.clone()),
        ]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let (compressed_sha, compressed_size) = sha256_bytes(&compressed_binary);
        let (binary_sha, binary_size) = sha256_bytes(BINARY.as_slice());
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let release = release(
            Asset::checked(
                Url::parse(&format!("{}/landscape-webserver.zst", server.base)).unwrap(),
                compressed_sha,
                compressed_size,
                AssetEncoding::Zstd,
            )
            .unwrap(),
            Asset::checked(
                Url::parse(&format!("{}/static.zip", server.base)).unwrap(),
                static_sha,
                static_size,
                AssetEncoding::Identity,
            )
            .unwrap(),
        );
        let (root, _guard) = temp_root("zstd-cleanup");
        let built = build_release(&root, &release).await.unwrap();
        assert_eq!(built.webserver_sha256, binary_sha);
        assert_eq!(built.webserver_size, binary_size);
        let final_dir = root.canonical.join("releases/1.2.3");
        assert_eq!(
            std::fs::read(final_dir.join(WEBSERVER_BINARY)).unwrap(),
            BINARY.as_slice()
        );
        assert!(
            !final_dir.join("webserver.download").exists(),
            "zstd download artifact must not remain in final release directory"
        );
        assert!(!has_install_staging_dirs(&root.canonical.join("releases")));
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn fetch_webserver_asset_cleans_up_raw_download_on_decompress_failure() {
        use std::collections::HashMap;

        use crate::release::repository::RepositoryError;
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let corrupt_zstd = b"not-a-valid-zstd-frame".to_vec();
        let files = HashMap::from([("/landscape-webserver.zst".to_string(), corrupt_zstd.clone())]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let (corrupt_sha, corrupt_size) = sha256_bytes(&corrupt_zstd);
        let static_zip = valid_static_zip(b"<html>official</html>");
        let release = release(
            Asset::checked(
                Url::parse(&format!("{}/landscape-webserver.zst", server.base)).unwrap(),
                corrupt_sha,
                corrupt_size,
                AssetEncoding::Zstd,
            )
            .unwrap(),
            asset("https://example.com/static.zip", &static_zip),
        );
        let (root, _guard) = temp_root("zstd-fail-cleanup");
        let target_dir = root.canonical.join("stage");
        std::fs::create_dir_all(&target_dir).unwrap();
        let error = fetch_webserver_asset(&release, &target_dir)
            .await
            .err()
            .expect("corrupt zstd download must fail decompression");
        assert!(matches!(
            error,
            InstallError::Repository(RepositoryError::Decompress { .. })
        ));
        assert!(!target_dir.join("webserver.download").exists());
        assert!(!target_dir.join(WEBSERVER_BINARY).exists());
        let _ = std::fs::remove_dir_all(&root.install_root);
    }

    #[tokio::test]
    async fn build_release_cleans_up_staging_dir_on_download_failure() {
        use std::collections::HashMap;

        use crate::release::repository::test_server::{TestResponse, TestServer};

        // Webserver download succeeds into the staging dir, then static.zip returns 404.
        let files = HashMap::from([("/landscape-webserver".to_string(), BINARY.to_vec())]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let (binary_sha, binary_size) = sha256_bytes(BINARY.as_slice());
        let static_zip = valid_static_zip(b"<html>official</html>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let release = release(
            Asset::checked(
                Url::parse(&format!("{}/landscape-webserver", server.base)).unwrap(),
                binary_sha,
                binary_size,
                AssetEncoding::Identity,
            )
            .unwrap(),
            Asset::checked(
                Url::parse(&format!("{}/static.zip", server.base)).unwrap(),
                static_sha,
                static_size,
                AssetEncoding::Identity,
            )
            .unwrap(),
        );
        let (root, _guard) = temp_root("staging-fail-cleanup");
        let error = build_release(&root, &release)
            .await
            .err()
            .expect("missing static.zip must fail build_release");
        assert!(matches!(error, InstallError::Repository(_)));
        let releases_dir = root.canonical.join("releases");
        assert!(!releases_dir.join("1.2.3").exists());
        assert!(
            !has_install_staging_dirs(&releases_dir),
            "failed build_release must remove randomized .install-* staging directories"
        );
        let _ = std::fs::remove_dir_all(&root.install_root);
    }
}
