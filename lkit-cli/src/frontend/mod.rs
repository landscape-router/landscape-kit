//! 自定义前端应用:配置了激活的自定义前端源时,解析其 latest/stable 的
//! `static.zip` 资产,下载校验解压后原子替换目标版本目录的 `static/`。
//! `static.zip` 官方基线文件保持不变;结构安全校验与来源无关、永远强制。
//! 源不可达或元数据非法时阻断整个命令(调用方提示逃生路径)。

pub(crate) mod archive;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chrono::Utc;
use semver::Version;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::deployment::config::{self, FrontendSource, RepositorySourceKind};
use crate::deployment::plan::InstallError;
use crate::deployment::state::{FrontendOrigin, FrontendState};
use crate::release::artifacts::STATIC_DIR;
use crate::release::repository::download::{
    DownloadClient, extract_frontend_archive, extract_static_archive,
};
use crate::release::repository::{Asset, FrontendQuery, ProviderKind, provider_for};

struct DirCleanup(PathBuf);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn parent_dir(path: &Path) -> io::Result<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no parent directory", path.display()),
        )),
    }
}

/// 若配置了激活的自定义前端源，解析其资产并应用到 `target`：
/// 下载校验解压后原子替换 `target/static`（`static/` 100% 归前端所有）。
/// 返回 `Ok(Some(FrontendState))` 表示已应用自定义前端；`Ok(None)` 表示未配置
/// 自定义前端源（官方前端）。
pub(crate) async fn apply_frontend(
    backend_version: &Version,
    target: &Path,
) -> Result<Option<FrontendState>, InstallError> {
    parent_dir(target)?;
    let Some(source) = config::resolve_active_frontend()? else {
        return Ok(None);
    };
    apply_frontend_source(&source, backend_version, target)
        .await
        .map(Some)
}

pub(crate) async fn apply_frontend_source(
    source: &FrontendSource,
    backend_version: &Version,
    target: &Path,
) -> Result<FrontendState, InstallError> {
    // 工作目录放在 target 同级（与 `.install-<version>-*.tmp` 同区），不依赖地盘。
    let parent = parent_dir(target).map_err(InstallError::Io)?;
    let work = parent.join(format!(
        ".frontend-{backend_version}-{}-{}.tmp",
        std::process::id(),
        Uuid::now_v7()
    ));
    std::fs::create_dir(&work).map_err(InstallError::Io)?;
    let _cleanup = DirCleanup(work.clone());
    let frontend_state = fetch_from_source(source, backend_version, &work).await?;
    replace_static_dir(target, &work.join(STATIC_DIR))?;
    Ok(frontend_state)
}

/// 当未配置自定义前端且复用了既有版本目录时，从已校验的官方 `target/static.zip`
/// 重建 `target/static/`，防止切回 `official` 后缓存复用复活旧第三方前端页面。
pub(crate) fn ensure_official_static_dir(
    backend_version: &Version,
    target: &Path,
) -> Result<(), InstallError> {
    let static_zip = target.join("static.zip");
    let size = std::fs::metadata(&static_zip)
        .map_err(InstallError::Io)?
        .len();
    let parent = parent_dir(target).map_err(InstallError::Io)?;
    let work = parent.join(format!(
        ".frontend-official-{backend_version}-{}-{}.tmp",
        std::process::id(),
        Uuid::now_v7()
    ));
    std::fs::create_dir(&work).map_err(InstallError::Io)?;
    let _cleanup = DirCleanup(work.clone());
    extract_static_archive(backend_version, &static_zip, size, &work.join(STATIC_DIR))?;
    replace_static_dir(target, &work.join(STATIC_DIR))
}

/// 解析激活的自定义前端源并下载校验解压到 `target_dir/static`。
/// 返回 `Ok(None)` 表示未配置自定义前端源（官方前端）；`Ok(Some(state))` 表示已应用。
pub(crate) async fn fetch_active_frontend(
    backend_version: &Version,
    target_dir: &Path,
) -> Result<Option<FrontendState>, InstallError> {
    let Some(source) = config::resolve_active_frontend()? else {
        return Ok(None);
    };
    let state = fetch_from_source(&source, backend_version, target_dir).await?;
    Ok(Some(state))
}

/// 按已解析的前端源下载校验解压到 `target_dir/static`，并返回实际落盘前端身份。
pub(crate) async fn fetch_from_source(
    source: &FrontendSource,
    backend_version: &Version,
    target_dir: &Path,
) -> Result<FrontendState, InstallError> {
    let provider = provider_for(source.provider_kind(), &source.location)?;
    let query = FrontendQuery {
        tag: source.tag.as_deref(),
        prerelease: source.prerelease,
        asset: source.asset.as_deref(),
        pin_sha256: source.pin_sha256.as_deref(),
    };
    let resolved = provider
        .resolve_frontend_archive(&query)
        .await
        .map_err(|error| {
            InstallError::FrontendSource(format!(
                "unable to resolve the active frontend source {}: {error}; remove the [frontend] section or run `lkit frontend select official` to fall back to the official frontend",
                source.display_name()
            ))
        })?;
    fetch_frontend_static(backend_version, &resolved.asset, target_dir).await?;
    let static_dir = target_dir.join(STATIC_DIR);
    let metadata = read_frontend_metadata(&static_dir);
    warn_api_compatibility(source, &static_dir, backend_version);
    let tree_sha256 = crate::workflows::repair_snapshot::tree_digest(&static_dir).ok();
    let origin = match source.kind {
        RepositorySourceKind::Github => FrontendOrigin::Github,
        RepositorySourceKind::Http => FrontendOrigin::Http,
    };
    Ok(FrontendState {
        origin,
        source_id: Some(source.id.clone()),
        location: Some(source.location.clone()),
        resolved_tag: resolved.resolved_tag,
        asset_sha256: Some(resolved.asset.sha256),
        tree_sha256,
        name: metadata.name.or_else(|| source.name.clone()),
        version: metadata.version,
        applied_at: Some(Utc::now()),
    })
}

/// 下载并校验第三方前端压缩包，解压到 `target_dir/static`（兼容嵌套 `static/` 与
/// 扁平根目录 `index.html` 两种布局，并强制原始中央目录防重复检查）。
async fn fetch_frontend_static(
    version: &Version,
    asset: &Asset,
    target_dir: &Path,
) -> Result<(), InstallError> {
    if asset.size > crate::daemon_operations::frontend::MAX_STAGED_FRONTEND_ARCHIVE_BYTES {
        return Err(InstallError::ParameterUsage(
            "frontend archive exceeds 128 MiB".into(),
        ));
    }
    let client = DownloadClient::new()?;
    crate::workflows::operation_control::step(
        crate::daemon_operations::timeline::Step::DownloadingStatic,
    );
    let static_zip = target_dir.join("static.zip");
    client
        .download_asset(
            version,
            asset,
            "Landscape frontend static assets",
            &static_zip,
        )
        .await?;
    crate::workflows::operation_control::step(
        crate::daemon_operations::timeline::Step::UnpackingStatic,
    );
    extract_frontend_archive(
        version,
        &static_zip,
        asset.size,
        &target_dir.join(STATIC_DIR),
    )?;
    Ok(())
}

pub(crate) fn sync_parents(a: &Path, b: &Path) -> Result<(), InstallError> {
    let (a, b) = (parent_dir(a)?, parent_dir(b)?);
    std::fs::File::open(a)?.sync_all()?;
    if a != b {
        std::fs::File::open(b)?.sync_all()?;
    }
    Ok(())
}

/// 原子替换 `target/static`：同文件系统优先使用 Linux `renameat2(RENAME_EXCHANGE)`
/// 实现无缺失窗口交换，内核或文件系统不支持时回退至改名让位并在失败时恢复旧目录。
pub(crate) fn replace_static_dir(target: &Path, new_static: &Path) -> Result<(), InstallError> {
    let live = target.join(STATIC_DIR);
    match std::fs::symlink_metadata(&live) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::rename(new_static, &live)?;
            sync_parents(new_static, &live)
        }
        Err(error) => Err(InstallError::Io(error)),
        Ok(metadata) if metadata.file_type().is_dir() => {
            if try_rename_exchange(new_static, &live)? {
                sync_parents(new_static, &live)?;
                let _ = std::fs::remove_dir_all(new_static);
                return Ok(());
            }
            let backup = target.join(format!(
                ".frontend-old-static-{}-{}",
                std::process::id(),
                Uuid::now_v7()
            ));
            std::fs::rename(&live, &backup).map_err(InstallError::Io)?;
            if let Err(error) = std::fs::rename(new_static, &live) {
                let _ = std::fs::rename(&backup, &live);
                sync_parents(&backup, &live)?;
                return Err(InstallError::Io(error));
            }
            sync_parents(new_static, &live)?;
            let _ = std::fs::remove_dir_all(&backup);
            Ok(())
        }
        Ok(_) => Err(InstallError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to replace non-directory static path {}",
                live.display()
            ),
        ))),
    }
}

fn try_rename_exchange(a: &Path, b: &Path) -> Result<bool, InstallError> {
    let a_cstr = CString::new(a.as_os_str().as_bytes()).map_err(|_| {
        InstallError::Io(io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))
    })?;
    let b_cstr = CString::new(b.as_os_str().as_bytes()).map_err(|_| {
        InstallError::Io(io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))
    })?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a_cstr.as_ptr(),
            libc::AT_FDCWD,
            b_cstr.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::EXDEV) => Ok(false),
        _ => Err(InstallError::Io(error)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FrontendCompatibility {
    Compatible,
    BackendTooOld,
    BackendTooNew,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub(crate) struct FrontendMetadata {
    pub(crate) description: Option<String>,
    pub(crate) author: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(default)]
    pub(crate) api_min_version: Option<String>,
    #[serde(default)]
    pub(crate) api_max_version: Option<String>,
}

pub(crate) fn read_frontend_metadata(static_dir: &Path) -> FrontendMetadata {
    let path = static_dir.join("frontend.json");
    archive::read_local_metadata(&path).unwrap_or_default()
}

/// 检查已解压前端的 `frontend.json` 兼容区间（`api_min_version` / `api_max_version`）
/// 是否覆盖目标后端版本；不兼容时返回可读警告文本。
pub(crate) fn compatibility_warning(
    display_name: &str,
    static_dir: &Path,
    backend: &Version,
) -> Option<String> {
    let metadata = read_frontend_metadata(static_dir);
    metadata.warning(display_name, backend)
}
impl FrontendMetadata {
    pub(crate) fn compatibility(&self, backend: &Version) -> FrontendCompatibility {
        if let Some(minimum) = self
            .api_min_version
            .as_deref()
            .and_then(|value| lkit_repository::parse_deploy_version(value).ok())
            && minimum > *backend
        {
            return FrontendCompatibility::BackendTooOld;
        }
        if let Some(maximum) = self
            .api_max_version
            .as_deref()
            .and_then(|value| lkit_repository::parse_deploy_version(value).ok())
            && *backend > maximum
        {
            return FrontendCompatibility::BackendTooNew;
        }
        FrontendCompatibility::Compatible
    }

    pub fn warning(&self, display_name: &str, backend: &Version) -> Option<String> {
        let metadata = self;
        let version_label = metadata.version.as_deref().unwrap_or("(no version)");
        if let Some(minimum) = metadata
            .api_min_version
            .as_deref()
            .and_then(|value| lkit_repository::parse_deploy_version(value).ok())
            && minimum > *backend
        {
            return Some(format!(
                "frontend: {display_name} {version_label} declares api_min_version {minimum}, which is newer than Landscape {backend}; the frontend may be incompatible"
            ));
        }
        if let Some(maximum) = metadata
            .api_max_version
            .as_deref()
            .and_then(|value| lkit_repository::parse_deploy_version(value).ok())
            && *backend > maximum
        {
            return Some(format!(
                "frontend: {display_name} {version_label} declares api_max_version {maximum}, which is older than Landscape {backend}; the frontend may be incompatible"
            ));
        }
        None
    }
}
fn warn_api_compatibility(source: &FrontendSource, static_dir: &Path, backend: &Version) {
    if let Some(warning) = compatibility_warning(source.display_name(), static_dir, backend) {
        eprintln!("{warning}");
    }
}

impl FrontendSource {
    pub(crate) fn provider_kind(&self) -> ProviderKind {
        match self.kind {
            config::RepositorySourceKind::Github => ProviderKind::Github,
            config::RepositorySourceKind::Http => ProviderKind::Http,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lkit-frontend-{name}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn has_frontend_temp_entries(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".frontend-")
            })
    }

    #[test]
    fn replaces_static_dir_atomically() {
        let temp = unique_temp_dir("replace");
        std::fs::create_dir_all(temp.join("static")).unwrap();
        std::fs::create_dir_all(temp.join("new-static")).unwrap();
        std::fs::write(temp.join("static/index.html"), b"old").unwrap();
        std::fs::write(temp.join("new-static/index.html"), b"new").unwrap();
        replace_static_dir(&temp, &temp.join("new-static")).unwrap();
        assert_eq!(
            std::fs::read(temp.join("static/index.html")).unwrap(),
            b"new"
        );
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn replaces_missing_static_dir_directly() {
        let temp = unique_temp_dir("missing-live");
        std::fs::create_dir_all(temp.join("new-static")).unwrap();
        std::fs::write(temp.join("new-static/index.html"), b"fresh").unwrap();
        replace_static_dir(&temp, &temp.join("new-static")).unwrap();
        assert_eq!(
            std::fs::read(temp.join("static/index.html")).unwrap(),
            b"fresh"
        );
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn restores_old_static_when_replacement_fails() {
        let temp = unique_temp_dir("fail");
        std::fs::create_dir_all(temp.join("static")).unwrap();
        std::fs::write(temp.join("static/index.html"), b"old").unwrap();
        let missing_source = temp.join("missing-new-static");
        let error = replace_static_dir(&temp, &missing_source).unwrap_err();
        assert!(matches!(error, InstallError::Io(_)));
        assert_eq!(
            std::fs::read(temp.join("static/index.html")).unwrap(),
            b"old",
            "the old static dir must be restored after a failed swap"
        );
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_symlinked_static_dir_with_valid_target_without_modifying_it() {
        let temp = unique_temp_dir("symlink-valid");
        let outside = temp.join("outside-static");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("index.html"), b"outside").unwrap();
        let live = temp.join("static");
        std::os::unix::fs::symlink(&outside, &live).unwrap();
        let new_static = temp.join("new-static");
        std::fs::create_dir_all(&new_static).unwrap();
        std::fs::write(new_static.join("index.html"), b"new").unwrap();

        let error = replace_static_dir(&temp, &new_static).unwrap_err();
        assert!(matches!(error, InstallError::Io(io) if io.kind() == io::ErrorKind::InvalidInput));
        assert!(
            std::fs::symlink_metadata(&live)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&live).unwrap(), outside);
        assert_eq!(
            std::fs::read(outside.join("index.html")).unwrap(),
            b"outside"
        );
        assert!(new_static.is_dir());
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_dangling_symlinked_static_dir_without_modifying_it() {
        let temp = unique_temp_dir("symlink-dangling");
        let dangling_target = temp.join("does-not-exist");
        let live = temp.join("static");
        std::os::unix::fs::symlink(&dangling_target, &live).unwrap();
        let new_static = temp.join("new-static");
        std::fs::create_dir_all(&new_static).unwrap();
        std::fs::write(new_static.join("index.html"), b"new").unwrap();

        let error = replace_static_dir(&temp, &new_static).unwrap_err();
        assert!(matches!(error, InstallError::Io(io) if io.kind() == io::ErrorKind::InvalidInput));
        assert!(
            std::fs::symlink_metadata(&live)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&live).unwrap(), dangling_target);
        assert!(new_static.is_dir());
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_regular_file_static_path_without_modifying_it() {
        let temp = unique_temp_dir("file-live");
        let live = temp.join("static");
        std::fs::write(&live, b"regular-file").unwrap();
        let new_static = temp.join("new-static");
        std::fs::create_dir_all(&new_static).unwrap();
        std::fs::write(new_static.join("index.html"), b"new").unwrap();

        let error = replace_static_dir(&temp, &new_static).unwrap_err();
        assert!(matches!(error, InstallError::Io(io) if io.kind() == io::ErrorKind::InvalidInput));
        assert_eq!(std::fs::read(&live).unwrap(), b"regular-file");
        assert!(new_static.is_dir());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn apply_frontend_rejects_target_without_parent() {
        let backend = Version::new(0, 19, 2);
        let error = apply_frontend(&backend, Path::new("/")).await.unwrap_err();
        assert!(matches!(error, InstallError::Io(io) if io.kind() == io::ErrorKind::InvalidInput));
    }

    #[test]
    fn ignores_absent_or_invalid_frontend_metadata() {
        let temp = unique_temp_dir("meta");
        let source = FrontendSource {
            id: "test".into(),
            name: None,
            kind: config::RepositorySourceKind::Http,
            location: "https://example.com/ui/".into(),
            tag: None,
            prerelease: false,
            asset: None,
            pin_sha256: None,
        };
        let backend = Version::new(0, 19, 2);
        warn_api_compatibility(&source, &temp, &backend);
        std::fs::write(temp.join("frontend.json"), b"not json").unwrap();
        warn_api_compatibility(&source, &temp, &backend);
        std::fs::write(
            temp.join("frontend.json"),
            b"{\"api_min_version\":\"0.20.0\"}",
        )
        .unwrap();
        assert!(compatibility_warning("test", &temp, &backend).is_some());
        std::fs::write(
            temp.join("frontend.json"),
            b"{\"api_min_version\":\"0.18.0\",\"api_max_version\":\"0.19.0\"}",
        )
        .unwrap();
        assert!(compatibility_warning("test", &temp, &backend).is_some());
        std::fs::write(
            temp.join("frontend.json"),
            b"{\"api_min_version\":\"0.18.0\",\"api_max_version\":\"0.20.0\"}",
        )
        .unwrap();
        assert!(compatibility_warning("test", &temp, &backend).is_none());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn applies_the_active_frontend_source_end_to_end() {
        use std::io::Write;

        use crate::deployment::layout;
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let temp = unique_temp_dir("e2e");
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = layout::test_territory(&territory);

        // 前端源:stable 通道 + 只声明 static 的 manifest + static.zip。
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "static/index.html",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"<h1>custom</h1>").unwrap();
        let zip_bytes = zip.finish().unwrap().into_inner();
        let (sha, size) = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&zip_bytes);
            let hex = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            (hex, zip_bytes.len() as u64)
        };
        let files = std::collections::HashMap::from([
            ("/repository.json".to_string(), br#"{"protocol_version":1}"#.to_vec()),
            (
                "/channels/stable.json".to_string(),
                br#"{"protocol_version":1,"version":"1.0.0"}"#.to_vec(),
            ),
            (
                "/releases/1.0.0/manifest.json".to_string(),
                format!(
                    r#"{{"protocol_version":1,"version":"1.0.0","assets":{{"webserver":{{}},"static":{{"url":"static.zip","sha256":"{sha}","size":{size}}}}}}}"#
                )
                .into_bytes(),
            ),
            ("/releases/1.0.0/static.zip".to_string(), zip_bytes),
        ]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });

        std::fs::write(
            territory.join("config.toml"),
            format!(
                "schema_version = 1\n\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n\n[frontend]\nactive = \"custom\"\n\n[[frontend.sources]]\nid = \"custom\"\nkind = \"http\"\nlocation = \"{}\"\n",
                server.base
            ),
        )
        .unwrap();

        // 目标目录预置官方 static,apply 后应被自定义前端替换。
        std::fs::create_dir_all(temp.join("target/static")).unwrap();
        std::fs::write(temp.join("target/static/index.html"), b"<h1>official</h1>").unwrap();
        let backend = Version::new(0, 19, 2);
        apply_frontend(&backend, &temp.join("target"))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(temp.join("target/static/index.html")).unwrap(),
            b"<h1>custom</h1>"
        );
        assert!(!has_frontend_temp_entries(&temp));
        assert!(!has_frontend_temp_entries(&temp.join("target")));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn apply_frontend_is_a_noop_without_a_configured_source() {
        use crate::deployment::layout;

        let temp = unique_temp_dir("noop");
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = layout::test_territory(&territory);
        std::fs::create_dir_all(temp.join("target/static")).unwrap();
        std::fs::write(temp.join("target/static/index.html"), b"<h1>official</h1>").unwrap();
        let backend = Version::new(0, 19, 2);
        apply_frontend(&backend, &temp.join("target"))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(temp.join("target/static/index.html")).unwrap(),
            b"<h1>official</h1>",
            "no [frontend] section must leave the official pages untouched"
        );
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn apply_frontend_blocks_on_unreachable_source_with_escape_hint() {
        use crate::deployment::layout;

        let temp = unique_temp_dir("block");
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = layout::test_territory(&territory);
        std::fs::write(
            territory.join("config.toml"),
            "schema_version = 1\n\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n\n[frontend]\nactive = \"custom\"\n\n[[frontend.sources]]\nid = \"custom\"\nkind = \"http\"\nlocation = \"http://127.0.0.1:1/ui/\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(temp.join("target/static")).unwrap();
        std::fs::write(temp.join("target/static/index.html"), b"<h1>official</h1>").unwrap();
        let backend = Version::new(0, 19, 2);
        let error = apply_frontend(&backend, &temp.join("target"))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("frontend select official"),
            "the error must point to the escape path: {message}"
        );
        assert_eq!(
            std::fs::read(temp.join("target/static/index.html")).unwrap(),
            b"<h1>official</h1>",
            "a blocked apply must leave the official pages untouched"
        );
        assert!(!has_frontend_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }
}
