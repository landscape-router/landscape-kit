use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::*;
use crate::deployment::config::FrontendSource;
use crate::deployment::plan::RepositoryChoice;

pub(crate) const FRONTEND_CAPABILITY: &str = "frontend-v1.pid";
pub(crate) const MAX_STAGED_FRONTEND_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_STAGED_QUEUE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum FrontendOperationMode {
    Official {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<RepositoryChoice>,
        expected_config_fingerprint: String,
    },
    RemoteSource {
        source: FrontendSource,
        preview_sha256: String,
        expected_config_fingerprint: String,
    },
    LocalArchive {
        archive_sha256: String,
        archive_size: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrontendOperationRequest {
    pub version: String,
    pub state_identity: String,
    pub mode: FrontendOperationMode,
}

pub(crate) fn official_repository(
    explicit: Option<&RepositoryChoice>,
) -> Result<crate::deployment::plan::ProviderSpec, InstallError> {
    let choice = match explicit {
        Some(choice) => choice.clone(),
        None => crate::deployment::config::resolve_default_choice()?,
    };
    let spec = choice.resolve()?;
    if crate::deployment::legality::is_trusted_official_source(spec.kind, &spec.location) {
        Ok(spec)
    } else if explicit.is_some() {
        Err(InstallError::ParameterUsage(
            "official pages require the official GitHub repository or mirror".into(),
        ))
    } else {
        RepositoryChoice::Mirror.resolve()
    }
}

fn validate_sha256_field(value: &str, label: &str) -> Result<(), InstallError> {
    if !lkit_repository::is_valid_sha256(value) {
        return Err(error(format!(
            "{label} must be 64 lowercase hexadecimal characters"
        )));
    }
    Ok(())
}

pub(super) fn validate(args: &FrontendOperationRequest) -> Result<(), InstallError> {
    lkit_repository::parse_deploy_version(&args.version).map_err(|e| error(e.to_string()))?;
    validate_sha256_field(&args.state_identity, "frontend installation identity")?;
    match &args.mode {
        FrontendOperationMode::Official {
            repository,
            expected_config_fingerprint,
        } => {
            if let Some(repository) = repository {
                official_repository(Some(repository))?;
            }
            validate_sha256_field(expected_config_fingerprint, "frontend config fingerprint")?;
        }
        FrontendOperationMode::RemoteSource {
            source,
            preview_sha256,
            expected_config_fingerprint,
        } => {
            validate_sha256_field(preview_sha256, "frontend preview")?;
            if source.id.is_empty() || source.id == crate::deployment::config::FRONTEND_OFFICIAL {
                return Err(error("invalid frontend source id"));
            }
            if source.tag.is_some() && source.prerelease {
                return Err(error("frontend source cannot set both tag and prerelease"));
            }
            if let Some(pin) = source.pin_sha256.as_deref() {
                validate_sha256_field(pin, "frontend pin_sha256")?;
            }
            crate::release::repository::provider_for(source.provider_kind(), &source.location)?;
            validate_sha256_field(expected_config_fingerprint, "frontend config fingerprint")?;
        }
        FrontendOperationMode::LocalArchive {
            archive_sha256,
            archive_size,
        } => {
            validate_sha256_field(archive_sha256, "staged frontend archive sha256")?;
            if *archive_size == 0 || *archive_size > MAX_STAGED_FRONTEND_ARCHIVE_BYTES {
                return Err(error(format!(
                    "staged frontend archive size {} is outside 1..={MAX_STAGED_FRONTEND_ARCHIVE_BYTES}",
                    archive_size
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_record(record: &Record) -> Result<(), InstallError> {
    if record.schema_version != 10
        || record.assets.is_some()
        || record.switch.is_some()
        || record.restore.is_some()
        || record.uninstall.is_some()
        || record.network_transaction.is_some()
        || record.reinit.is_some()
        || record.install.is_some()
        || record.migrate.is_some()
        || record.resolved_version.is_some()
    {
        return Err(error("invalid frontend operation schema"));
    }
    validate(
        record
            .frontend
            .as_ref()
            .ok_or_else(|| error("missing frontend parameters"))?,
    )
}

pub(super) fn pkg_path(id: &str) -> Result<PathBuf, InstallError> {
    validate_id(id)?;
    Ok(directory().join(format!("{id}.pkg")))
}

pub(super) fn remove_pkg(record: &Record) -> Result<(), InstallError> {
    if !matches!(record.kind, Kind::Frontend | Kind::Custom) && record.upload.is_none() {
        return Ok(());
    }
    match std::fs::remove_file(pkg_path(&record.id)?) {
        Ok(()) => std::fs::File::open(directory())
            .and_then(|f| f.sync_all())
            .map_err(InstallError::Io),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(InstallError::Io(e)),
    }
}

/// 在不持有 `queue.lock` 的情况下把本地前端包独占复制到私有队列目录，计算
/// 最终落盘字节的 SHA-256 与大小，返回临时路径与校验身份。
pub(super) fn stage_archive_unlocked(
    source: &Path,
    limit: u64,
) -> Result<(PathBuf, String, u64, std::fs::File), InstallError> {
    let dir = directory();
    std::fs::create_dir_all(&dir).map_err(InstallError::Io)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(InstallError::Io)?;
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)
        .map_err(InstallError::Io)?;
    let meta = input.metadata().map_err(InstallError::Io)?;
    if !meta.file_type().is_file() {
        return Err(InstallError::ParameterUsage(format!(
            "{} must be a regular file",
            source.display()
        )));
    }
    if meta.len() == 0 || meta.len() > limit {
        return Err(InstallError::ParameterUsage(format!(
            "archive size {} exceeds limit {}",
            meta.len(),
            limit
        )));
    }

    let tmp = dir.join(format!(".staging-{}.pkg.tmp", uuid::Uuid::now_v7()));
    let guard = queue_lock()?;
    check_queue_pkg_quota(meta.len())?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(InstallError::Io)?;

    output
        .lock()
        .and_then(|_| output.set_len(meta.len()))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
    drop(guard);
    let result = (|| -> Result<(String, u64), InstallError> {
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = input.read(&mut buf).map_err(InstallError::Io)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > meta.len() {
                return Err(InstallError::ParameterUsage(
                    "archive grew during staging".into(),
                ));
            }
            hasher.update(&buf[..n]);
            std::io::Write::write_all(&mut output, &buf[..n]).map_err(InstallError::Io)?;
        }
        if total != meta.len() {
            return Err(InstallError::ParameterUsage(
                "archive shrank during staging".into(),
            ));
        }
        output.sync_all().map_err(InstallError::Io)?;
        Ok((crate::release::artifacts::hex(&hasher.finalize()), total))
    })();

    match result {
        Ok((sha, size)) => Ok((tmp, sha, size, output)),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

pub(super) fn check_queue_pkg_quota(additional_bytes: u64) -> Result<(), InstallError> {
    let mut used: u64 = 0;
    for entry in std::fs::read_dir(directory()).map_err(InstallError::Io)? {
        let path = entry.map_err(InstallError::Io)?.path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.ends_with(".pkg")
                || n.ends_with(".pkg.tmp")
                || (n.starts_with(".upload-") && n.ends_with(".part"))
        }) {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => used = used.saturating_add(meta.len()),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(InstallError::Io(e)),
            }
        }
    }
    if used.saturating_add(additional_bytes) > MAX_STAGED_QUEUE_BYTES {
        return Err(InstallError::QueueQuotaExceeded);
    }
    Ok(())
}

/// 在同一已打开 FD 上复核暂存 `.pkg` 的大小与 SHA-256，拷贝至事务目录后删除原暂存文件。
pub(crate) fn take_staged_archive(
    record: &Record,
    expected_sha256: &str,
    expected_size: u64,
    destination: &Path,
) -> Result<(), InstallError> {
    let staged = pkg_path(&record.id)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&staged)
        .map_err(InstallError::Io)?;
    let meta = file.metadata().map_err(InstallError::Io)?;
    if !meta.file_type().is_file() {
        return Err(error("staged frontend archive must be a regular file"));
    }
    if meta.len() != expected_size {
        return Err(error(format!(
            "staged frontend archive size {} does not match expected {expected_size}",
            meta.len()
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut read_total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(InstallError::Io)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read_total = read_total.saturating_add(n as u64);
    }
    let actual_sha = crate::release::artifacts::hex(&hasher.finalize());
    if read_total != expected_size || actual_sha != expected_sha256 {
        return Err(error(
            "staged frontend archive sha256 mismatch; refusing to apply",
        ));
    }
    file.seek(SeekFrom::Start(0)).map_err(InstallError::Io)?;
    let mut dest = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(InstallError::Io)?;
    std::io::copy(&mut file, &mut dest).map_err(InstallError::Io)?;
    dest.sync_all().map_err(InstallError::Io)?;
    drop(file);
    remove_pkg(record)?;
    Ok(())
}

pub(crate) fn submit_remote_or_official(
    root: String,
    args: FrontendOperationRequest,
) -> Result<Record, InstallError> {
    if matches!(args.mode, FrontendOperationMode::LocalArchive { .. }) {
        return Err(error(
            "use submit_local_archive for local frontend archives",
        ));
    }
    validate(&args)?;
    let _guard = submission_lock(FRONTEND_CAPABILITY)?;
    let record = build_record(root, args);
    save(&record)?;
    Ok(record)
}

pub(crate) fn submit_local_archive(
    root: String,
    version: String,
    state_identity: String,
    source_zip: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<Record, InstallError> {
    let (staged_tmp, archive_sha256, archive_size, _lease) =
        stage_archive_unlocked(source_zip, MAX_STAGED_FRONTEND_ARCHIVE_BYTES)?;
    if archive_sha256 != expected_sha256 || archive_size != expected_size {
        std::fs::remove_file(&staged_tmp)?;
        return Err(InstallError::ArchiveChanged);
    }
    let args = FrontendOperationRequest {
        version,
        state_identity,
        mode: FrontendOperationMode::LocalArchive {
            archive_sha256,
            archive_size,
        },
    };
    if let Err(err) = validate(&args) {
        let _ = std::fs::remove_file(&staged_tmp);
        return Err(err);
    }
    let _guard = submission_lock(FRONTEND_CAPABILITY).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged_tmp);
    })?;
    let record = build_record(root, args);
    let final_pkg = pkg_path(&record.id)?;
    if let Err(err) = std::fs::rename(&staged_tmp, &final_pkg) {
        let _ = std::fs::remove_file(&staged_tmp);
        return Err(InstallError::Io(err));
    }
    if let Err(err) = save(&record) {
        let _ = remove_pkg(&record);
        return Err(err);
    }
    Ok(record)
}

fn build_record(root: String, args: FrontendOperationRequest) -> Record {
    Record {
        upload: None,
        schema_version: 10,
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Frontend,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch: None,
        restore: None,
        uninstall: None,
        network_transaction: None,
        reinit: None,
        install: None,
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: Some(args),
        resolved_version: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    }
}

pub(crate) async fn submit_frontend_and_wait(
    runtime: &InstallRuntime,
    args: FrontendOperationRequest,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(error("frontend operations require root"));
    }
    crate::daemon::require_capability(FRONTEND_CAPABILITY)?;
    let root =
        state::discover_landscape_root()?.ok_or_else(|| error("no Landscape installation"))?;
    local::run(
        root.canonical.to_string_lossy().into_owned(),
        local::Action::Frontend(args),
        FRONTEND_CAPABILITY,
        fullscreen,
    )
    .await
}

pub(crate) async fn submit_local_frontend_and_wait(
    runtime: &InstallRuntime,
    version: String,
    state_identity: String,
    source_zip: &Path,
    sha256: String,
    size: u64,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(error("frontend apply requires root"));
    }
    crate::daemon::require_capability(FRONTEND_CAPABILITY)?;
    let root =
        state::discover_landscape_root()?.ok_or_else(|| error("no Landscape installation"))?;
    local::run(
        root.canonical.to_string_lossy().into_owned(),
        local::Action::Archive {
            version,
            state_identity,
            path: std::path::absolute(source_zip)?,
            sha256,
            size,
        },
        FRONTEND_CAPABILITY,
        fullscreen,
    )
    .await
}
