//! Durable, typed operations executed by the daemon without an lkit child.
pub(crate) mod bootstrap;
pub(crate) mod custom;
pub(crate) mod frontend;
mod install;
pub(crate) mod local;
mod maintenance;
mod migrate;
#[cfg(target_os = "linux")]
pub(crate) mod socket;
pub(crate) mod timeline;
pub(crate) use frontend::{
    FrontendOperationMode, FrontendOperationRequest, submit_frontend_and_wait,
    submit_local_frontend_and_wait,
};
pub(crate) use install::{InstallRequest, submit_install_and_wait};
pub(crate) use migrate::{MigrateRequest, SourceIdentity, submit_migrate_and_wait};
pub(crate) mod reinit;
use crate::deployment::transaction::Protocol;
use crate::deployment::{
    layout, lock, plan::InstallError, runtime::InstallRuntime, state, transaction,
};
pub(crate) use reinit::{ReinitRequest, submit_reinit_and_wait};
use serde::{Deserialize, Serialize};
use std::os::{
    fd::AsRawFd,
    unix::fs::{OpenOptionsExt, PermissionsExt},
};
use std::path::PathBuf;

pub(crate) const SWITCH_CAPABILITY: &str = "switch-v2.pid";
pub(crate) const SWITCH_APPROVAL_CAPABILITY: &str = "switch-v3.pid";
pub(crate) const MIGRATE_CAPABILITY: &str = "migrate-v2.pid";
pub(crate) const ASSET_CAPABILITY: &str = "asset-repair-v3.pid";
pub(crate) const BINARY_CAPABILITY: &str = "asset-repair-v4.pid";

fn error(message: impl Into<String>) -> InstallError {
    InstallError::Preflight(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Queued,
    Running,
    Recovering,
    AwaitingConfirmation,
    Succeeded,
    Failed,
    Interrupted,
    Cancelled,
}
impl Status {
    pub(crate) fn terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Interrupted | Self::Cancelled
        )
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    #[serde(rename = "repair_service")]
    Service,
    #[serde(rename = "repair_static")]
    Static,
    #[serde(rename = "repair_binary")]
    Binary,
    Switch,
    Restore,
    Uninstall,
    NetworkConfirm,
    NetworkRollback,
    TrialConfirm,
    TrialRollback,
    Reinit,
    Install,
    Migrate,
    Frontend,
    Custom,
    Bootstrap,
    Maintenance,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    #[default]
    Checking,
    Downloading,
    Preparing,
    Stopping,
    WaitingForSourceStop,
    Activating,
    Verifying,
    RollingBack,
    Finished,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetRequest {
    pub version: String,
    pub state_identity: String,
    pub repository: Option<crate::deployment::plan::RepositoryChoice>,
    pub official: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_sha256: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwitchRequest {
    pub from_version: String,
    pub state_identity: String,
    pub target: String,
    pub repository: Option<crate::deployment::plan::RepositoryChoice>,
    pub accept_service_change: bool,
    pub allow_no_backup: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub accept_custom_backend: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_probe: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub official_frontend: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<crate::workflows::switch::approval::RepositoryApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreRequest {
    pub from_version: String,
    pub state_identity: String,
    pub source: PathBuf,
    pub backup_id: String,
    pub backup_sha256: String,
    pub target_version: String,
    pub allow_no_backup: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UninstallRequest {
    pub from_version: String,
    pub state_identity: String,
    pub allow_no_backup: bool,
    pub keep_data: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadApproval {
    pub id: String,
    pub current_backend_sha256: String,
    pub authorize_root_execution: bool,
    pub accept_drift: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<UploadApproval>,
    pub schema_version: u32,
    pub id: String,
    pub kind: Kind,
    pub install_root: String,
    pub status: Status,
    pub transaction_id: Option<String>,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<crate::i18n::Language>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<AssetRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<SwitchRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uninstall: Option<UninstallRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Historical wire name shared by network and trial decisions (schema 6).
    pub network_transaction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinit: Option<ReinitRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrate: Option<MigrateRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend: Option<FrontendOperationRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<custom::CustomRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<maintenance::Request>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<crate::workflows::bootstrap::Request>,
    #[serde(default)]
    pub resolved_version: Option<String>,
    #[serde(default)]
    pub stage: Stage,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    pub cancel_cleaned: bool,
    #[serde(default)]
    pub cancellable: bool,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<u8>,
}

pub(crate) fn installation_identity(
    installed: &state::InstallState,
) -> Result<String, InstallError> {
    Ok(crate::release::artifacts::hash_str(
        &serde_json::to_string(installed).map_err(InstallError::StateWrite)?,
    ))
}

fn request_language() -> Option<crate::i18n::Language> {
    crate::daemon::require_capability("operations-v3.pid")
        .ok()
        .map(|_| crate::i18n::current())
}

pub(crate) type DownloadProgress = Option<(String, u64, Option<u64>)>;

// Transient byte progress during downloads and in-process cancel signals.
// Durable transitions still live in <id>.json; these channels avoid 100ms
// disk writes and wake SSE/download loops immediately.
static DOWNLOAD_PROGRESS: std::sync::LazyLock<tokio::sync::watch::Sender<DownloadProgress>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(None).0);
static CANCEL_NOTIFY: std::sync::LazyLock<tokio::sync::watch::Sender<Option<String>>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(None).0);

pub(crate) fn subscribe_download_progress() -> tokio::sync::watch::Receiver<DownloadProgress> {
    DOWNLOAD_PROGRESS.subscribe()
}

pub(crate) fn live_download_progress(id: &str) -> Option<(u64, Option<u64>)> {
    DOWNLOAD_PROGRESS
        .borrow()
        .as_ref()
        .filter(|(op_id, _, _)| op_id == id)
        .map(|(_, done, total)| (*done, *total))
}

fn capture_download_progress(record: &mut Record) -> bool {
    if record.status == Status::Running
        && record.stage == Stage::Downloading
        && let Some((done, total)) = live_download_progress(&record.id)
        && (done, total) != (record.downloaded_bytes, record.total_bytes)
    {
        record.downloaded_bytes = done;
        record.total_bytes = total;
        return true;
    }
    false
}

fn clear_download_progress(id: &str) {
    DOWNLOAD_PROGRESS.send_if_modified(|slot| {
        if slot.as_ref().is_some_and(|(op_id, _, _)| op_id == id) {
            *slot = None;
            true
        } else {
            false
        }
    });
}

pub(crate) fn subscribe_cancel() -> tokio::sync::watch::Receiver<Option<String>> {
    CANCEL_NOTIFY.subscribe()
}

pub(crate) fn directory() -> PathBuf {
    layout::territory_run_dir().join("operations")
}
pub(crate) fn validate_id(id: &str) -> Result<(), InstallError> {
    if uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
        Ok(())
    } else {
        Err(error("invalid operation or transaction ID"))
    }
}
fn path(id: &str) -> Result<PathBuf, InstallError> {
    validate_id(id)?;
    Ok(directory().join(format!("{id}.json")))
}
fn ensure_queue_dir(dir: &std::path::Path) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() && (meta.permissions().mode() & 0o7777) == 0o700 => {
            return Ok(());
        }
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(error("operations directory path is not a directory"));
        }
        Ok(_) => {
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)
                .map_err(InstallError::Io)?;
            handle
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(InstallError::Io)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).map_err(InstallError::Io)?;
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)
                .map_err(InstallError::Io)?;
            handle
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(InstallError::Io)?;
        }
        Err(e) => return Err(InstallError::Io(e)),
    }
    std::fs::File::open(layout::territory_run_dir())
        .and_then(|parent| parent.sync_all())
        .map_err(InstallError::Io)?;
    Ok(())
}
pub(crate) fn queue_lock() -> Result<std::fs::File, InstallError> {
    let dir = directory();
    ensure_queue_dir(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("queue.lock"))
        .map_err(InstallError::Io)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(InstallError::Io(std::io::Error::last_os_error()));
    }
    Ok(file)
}
/// Only new submissions depend on the current daemon. Reading, cancelling
/// and reconciling an existing record must still work during recovery.
fn submission_lock(capability: &str) -> Result<std::fs::File, InstallError> {
    let guard = queue_lock()?;
    crate::daemon::require_current_daemon(capability)
        .map_err(|e| InstallError::QueueReaderChanged(e.to_string()))?;
    Ok(guard)
}

fn save(record: &Record) -> Result<(), InstallError> {
    let path = path(&record.id)?;
    crate::workflows::repair_service::atomic_write(
        &path,
        &serde_json::to_vec_pretty(record).map_err(InstallError::StateWrite)?,
        0o600,
    )
    .map_err(|error| {
        // Directory sync can fail after rename. Keep inputs for any visible
        // receipt, including when its presence cannot be determined.
        if record.status == Status::Queued && path.try_exists().unwrap_or(true) {
            InstallError::SubmissionUncertain
        } else {
            error
        }
    })?;
    if record.status == Status::Queued {
        crate::daemon::wake();
    }
    Ok(())
}
pub(crate) fn read(id: &str) -> Result<Record, InstallError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(id)?)?;
    if !file.metadata()?.is_file() {
        return Err(error("operation record must be a regular file"));
    }
    let record: Record = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|e| error(format!("invalid operation record: {e}")))?;
    validate_record(id, record)
}

pub(crate) fn validate_record(id: &str, record: Record) -> Result<Record, InstallError> {
    validate_id(id)?;
    if !(1..=14).contains(&record.schema_version) || record.id != id {
        return Err(error("operation identity or schema mismatch"));
    }
    if (record.schema_version == 14) != record.upload.is_some() {
        return Err(error("upload approval requires operation schema v14"));
    }
    if let Some(approval) = &record.upload {
        validate_id(&approval.id)?;
        if !approval.authorize_root_execution
            || !lkit_repository::is_valid_sha256(&approval.current_backend_sha256)
            || !matches!(record.kind, Kind::Custom | Kind::Restore)
        {
            return Err(error("invalid upload approval"));
        }
        if record.kind == Kind::Restore
            && !record.restore.as_ref().is_some_and(|r| {
                !r.allow_no_backup && r.source == directory().join(format!("{}.pkg", record.id))
            })
        {
            return Err(error("invalid uploaded restore source"));
        }
    }
    if let Some(id) = &record.transaction_id {
        validate_id(id)?;
    }
    if matches!(record.kind, Kind::Static | Kind::Binary) && record.schema_version != 2 {
        return Err(error("asset repair requires operation schema v2"));
    }
    if record.kind == Kind::Maintenance {
        maintenance::validate(&record)?;
        return Ok(record);
    }
    if record.maintenance.is_some() || record.schema_version == 13 {
        return Err(error("unexpected maintenance payload"));
    }
    if record.kind == Kind::Bootstrap {
        bootstrap::validate(&record)?;
        return Ok(record);
    }
    if record.bootstrap.is_some() || record.schema_version == 12 {
        return Err(error("unexpected backup installation payload"));
    }
    if record.kind == Kind::Custom {
        custom::validate(&record)?;
        return Ok(record);
    }
    if record.custom.is_some() {
        return Err(error("unexpected package payload"));
    }
    if record.kind == Kind::Frontend {
        frontend::validate_record(&record)?;
        return Ok(record);
    }
    if record.frontend.is_some() {
        return Err(error("unexpected frontend payload"));
    }
    if record.kind == Kind::Migrate {
        migrate::validate_record(&record)?;
        return Ok(record);
    }
    if record.migrate.is_some() {
        return Err(error("unexpected migration payload"));
    }
    if record.kind == Kind::Install {
        install::validate_record(&record)?;
        return Ok(record);
    }
    if record.install.is_some() {
        return Err(error("unexpected install payload"));
    }
    if record.kind == Kind::Reinit {
        reinit::validate_record(&record)?;
        return Ok(record);
    }
    if record.reinit.is_some() {
        return Err(error("unexpected reinit payload"));
    }
    if is_decision(record.kind) {
        if record.schema_version != 6
            || record.assets.is_some()
            || record.switch.is_some()
            || record.restore.is_some()
            || record.uninstall.is_some()
            || record.resolved_version.is_some()
        {
            return Err(error("invalid decision operation schema"));
        }
        validate_id(
            record
                .network_transaction
                .as_deref()
                .ok_or_else(|| error("missing decision transaction"))?,
        )?;
        if record.transaction_id.is_some() && record.transaction_id != record.network_transaction {
            return Err(error("decision transaction identity mismatch"));
        }
        return Ok(record);
    }
    if record.network_transaction.is_some() {
        return Err(error("unexpected decision payload"));
    }
    if record.kind == Kind::Uninstall {
        if record.schema_version != 5
            || record.assets.is_some()
            || record.switch.is_some()
            || record.restore.is_some()
            || record.resolved_version.is_some()
        {
            return Err(error("invalid uninstall operation schema"));
        }
        validate_uninstall(
            record
                .uninstall
                .as_ref()
                .ok_or_else(|| error("missing uninstall parameters"))?,
        )?;
        return Ok(record);
    }
    if record.uninstall.is_some() {
        return Err(error("unexpected uninstall payload"));
    }
    if record.kind == Kind::Restore {
        if !matches!(record.schema_version, 4 | 14)
            || record.assets.is_some()
            || record.switch.is_some()
            || record.resolved_version.is_some()
        {
            return Err(error("invalid restore operation schema"));
        }
        validate_restore(
            record
                .restore
                .as_ref()
                .ok_or_else(|| error("missing restore parameters"))?,
        )?;
        return Ok(record);
    }
    if record.restore.is_some() {
        return Err(error("unexpected restore payload"));
    }
    if record.kind == Kind::Switch {
        if record.schema_version != 3 || record.assets.is_some() {
            return Err(error("invalid switch operation schema"));
        }
        validate_switch(
            record
                .switch
                .as_ref()
                .ok_or_else(|| error("missing switch parameters"))?,
        )?;
        if let Some(version) = &record.resolved_version {
            crate::workflows::install::parse_stable_version(version)
                .map_err(|e| InstallError::ParameterUsage(e.to_string()))?;
        }
    } else {
        if record.switch.is_some() || record.resolved_version.is_some() {
            return Err(error("unexpected switch payload"));
        }
        validate_request(record.kind, record.assets.as_ref())?;
    }
    Ok(record)
}
fn validate_request(kind: Kind, assets: Option<&AssetRequest>) -> Result<(), InstallError> {
    match (kind, assets) {
        (Kind::Service, None) => Ok(()),
        (Kind::Static | Kind::Binary, Some(args)) => {
            if args.state_identity.len() != 64
                || !args.state_identity.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(error("invalid installation identity"));
            }
            semver::Version::parse(&args.version)
                .map_err(|_| error("invalid requested version"))?;
            if let Some(digest) = &args.replace_sha256
                && (kind != Kind::Binary || !lkit_repository::is_valid_sha256(digest))
            {
                return Err(error("invalid binary replacement approval"));
            }
            if kind == Kind::Binary && args.official {
                return Err(error("binary repair does not accept official"));
            }
            if let Some(repository) = &args.repository {
                repository.clone().resolve()?;
            }
            Ok(())
        }
        _ => Err(error(
            "repair request payload does not match operation type",
        )),
    }
}
pub(crate) fn list() -> Result<Vec<Record>, InstallError> {
    scan_queue().map(|(records, _)| records)
}

fn scan_queue() -> Result<(Vec<Record>, bool), InstallError> {
    let entries = match std::fs::read_dir(directory()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], false)),
        Err(e) => return Err(InstallError::Io(e)),
    };
    let mut records = vec![];
    let mut has_private_inputs = false;
    for entry in entries {
        let path = entry.map_err(InstallError::Io)?.path();
        has_private_inputs |= path
            .extension()
            .is_some_and(|ext| ext == "password" || ext == "pkg")
            || path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".pkg.tmp"));
        if path.extension().is_some_and(|ext| ext == "json") {
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            match read(id) {
                Ok(record) => records.push(record),
                Err(_) => eprintln!(
                    "lkit daemon: skipping unreadable or incompatible operation record {path:?}"
                ),
            }
        }
    }
    records.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((records, has_private_inputs))
}
#[cfg(test)]
pub(crate) fn submit(root: String) -> Result<Record, InstallError> {
    submit_request(root, Kind::Service, None)
}
fn submit_request(
    root: String,
    kind: Kind,
    assets: Option<AssetRequest>,
) -> Result<Record, InstallError> {
    submit_operation(root, kind, assets, None)
}
fn validate_switch(args: &SwitchRequest) -> Result<(), InstallError> {
    use crate::deployment::plan::{RepositoryChoice, TargetVersion};
    let target = TargetVersion::parse(&args.target)?;
    if let Some(approval) = &args.approval {
        let from = lkit_repository::parse_deploy_version(&args.from_version)
            .map_err(|e| error(e.to_string()))?;
        if !matches!(target, TargetVersion::Version(version) if version > from && version.to_string() == args.target)
            || matches!(args.repository, None | Some(RepositoryChoice::Mirror))
            || args.official_frontend
        {
            return Err(error(
                "planned switch requires an exact upgrade, repository and frontend decision",
            ));
        }
        approval.validate()?;
    }
    validate_request(
        Kind::Binary,
        Some(&AssetRequest {
            version: args.from_version.clone(),
            state_identity: args.state_identity.clone(),
            repository: args.repository.clone(),
            official: false,
            replace_sha256: None,
        }),
    )
}

fn repair_capability(kind: Kind) -> &'static str {
    match kind {
        Kind::Service => "operations-v2.pid",
        Kind::Binary => BINARY_CAPABILITY,
        _ => ASSET_CAPABILITY,
    }
}

fn switch_capability(args: &SwitchRequest) -> &'static str {
    if args.approval.is_some() {
        SWITCH_APPROVAL_CAPABILITY
    } else {
        SWITCH_CAPABILITY
    }
}
fn submit_operation(
    root: String,
    kind: Kind,
    assets: Option<AssetRequest>,
    switch: Option<SwitchRequest>,
) -> Result<Record, InstallError> {
    if kind == Kind::Switch {
        validate_switch(
            switch
                .as_ref()
                .ok_or_else(|| error("missing switch parameters"))?,
        )?;
        if assets.is_some() {
            return Err(error("unexpected repair parameters"));
        }
    } else {
        if switch.is_some() {
            return Err(error("unexpected switch parameters"));
        }
        validate_request(kind, assets.as_ref())?;
    }
    let _guard = submission_lock(
        switch
            .as_ref()
            .map(switch_capability)
            .unwrap_or_else(|| repair_capability(kind)),
    )?;
    let record = Record {
        upload: None,
        schema_version: if kind == Kind::Switch { 3 } else { 2 },
        id: uuid::Uuid::now_v7().to_string(),
        kind,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets,
        switch,
        restore: None,
        uninstall: None,
        network_transaction: None,
        reinit: None,
        install: None,
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: None,
        resolved_version: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    };
    save(&record)?;
    Ok(record)
}
pub(crate) async fn request_cancel(id: &str) -> Result<Record, InstallError> {
    #[cfg(target_os = "linux")]
    {
        crate::daemon_client::submit(crate::daemon_client::Request::Cancel {
            operation_id: id.into(),
        })
        .await?;
        read(id)
    }
    #[cfg(not(target_os = "linux"))]
    cancel(id)
}

pub(crate) fn cancel(id: &str) -> Result<Record, InstallError> {
    let _guard = queue_lock()?;
    let mut record = read(id)?;
    match record.status {
        Status::Cancelled => return Ok(record),
        Status::Queued => {
            reinit::remove_input(&record)?;
            frontend::remove_pkg(&record)?;
            record.status = Status::Cancelled;
            record.stage = Stage::Finished;
            record.cancel_cleaned = true;
            record.exit_code = Some(130);
            record.cancellable = false;
        }
        Status::Running
            if record.kind != Kind::Service
                && record.stage == Stage::Downloading
                && record.cancellable =>
        {
            if record.cancel_requested {
                CANCEL_NOTIFY.send_replace(Some(record.id.clone()));
                return Ok(record);
            }
            capture_download_progress(&mut record);
        }
        _ => {
            return Err(InstallError::ParameterUsage(
                "operation can only be cancelled while queued or downloading".into(),
            ));
        }
    }
    record.cancel_requested = true;
    record.revision += 1;
    save(&record)?;
    if record.status == Status::Running {
        CANCEL_NOTIFY.send_replace(Some(record.id.clone()));
    }
    Ok(record)
}
fn claim() -> Result<Option<Record>, InstallError> {
    claim_kind(false)
}
#[cfg(test)]
pub(crate) fn claim_for_test(root: String) -> Record {
    submit(root).unwrap();
    claim().unwrap().unwrap()
}
fn claim_kind(decision: bool) -> Result<Option<Record>, InstallError> {
    let _guard = queue_lock()?;
    let records = list()?;
    if records.iter().any(|r| {
        matches!(
            r.status,
            Status::Running | Status::Recovering | Status::AwaitingConfirmation
        ) && (!decision || is_decision(r.kind))
    }) {
        return Ok(None);
    }
    let Some(mut record) = records
        .into_iter()
        .find(|r| r.status == Status::Queued && is_decision(r.kind) == decision)
    else {
        return Ok(None);
    };
    record.status = Status::Running;
    record.cancellable = false;
    record.revision += 1;
    save(&record)?;
    Ok(Some(record))
}
fn matches_transaction(record: &Record, tx: &transaction::TransactionFile) -> bool {
    record.install_root == tx.canonical_install_root
        && match record.kind {
            Kind::Custom => {
                tx.target_version == record.resolved_version
                    && match &record.switch {
                        Some(s) => {
                            tx.is_native_switch()
                                && tx.from_version.as_ref() == Some(&s.from_version)
                        }
                        None => tx.uses(Protocol::Install),
                    }
            }
            Kind::Migrate => {
                tx.uses(Protocol::Migrate)
                    && record
                        .migrate
                        .as_ref()
                        .is_some_and(|args| tx.target_version.as_deref() == Some(&args.version))
            }
            Kind::Install | Kind::Bootstrap => {
                tx.uses(Protocol::Install)
                    && tx.target_version == record.resolved_version
                    && record
                        .bootstrap
                        .as_ref()
                        .is_none_or(|request| match &tx.network_takeover {
                            Some(network) => {
                                network.plan == request.network && network.boot_id.is_some()
                            }
                            None => matches!(
                                tx.phase,
                                transaction::Phase::Preparing | transaction::Phase::Failed
                            ),
                        })
            }
            Kind::Reinit => {
                tx.uses(Protocol::Reinit)
                    && record
                        .reinit
                        .as_ref()
                        .is_some_and(|args| tx.from_version.as_deref() == Some(&args.from_version))
            }
            Kind::TrialConfirm | Kind::TrialRollback => {
                record.network_transaction.as_deref() == Some(&tx.transaction_id)
                    && tx.uses(Protocol::ProtectedSwitch)
                    && tx.operation == transaction::Operation::Switch
            }
            Kind::NetworkConfirm | Kind::NetworkRollback => {
                record.network_transaction.as_deref() == Some(&tx.transaction_id)
                    && tx.confirmation_window().is_some()
                    && matches!(
                        tx.operation,
                        transaction::Operation::Install
                            | transaction::Operation::Reinit
                            | transaction::Operation::Restore
                    )
            }
            Kind::Switch => {
                tx.uses(Protocol::Switch)
                    && tx.from_version.as_deref()
                        == record
                            .switch
                            .as_ref()
                            .map(|args| args.from_version.as_str())
                    && tx.target_version == record.resolved_version
            }
            Kind::Uninstall => {
                tx.uses(Protocol::Uninstall)
                    && record.uninstall.as_ref().is_some_and(|args| {
                        tx.from_version.as_deref() == Some(&args.from_version)
                            && tx.uninstall_keep_data == args.keep_data
                    })
            }
            Kind::Restore => {
                tx.is_native_restore()
                    && record.restore.as_ref().is_some_and(|args| {
                        tx.from_version.as_deref() == Some(&args.from_version)
                            && tx.target_version.as_deref() == Some(&args.target_version)
                    })
            }
            Kind::Maintenance => false,
            Kind::Service => tx.uses(Protocol::ServiceRepair),
            Kind::Static | Kind::Frontend => {
                tx.uses(Protocol::AssetRepair) && tx.target_version.is_none()
            }
            Kind::Binary => {
                (tx.uses(Protocol::AssetRepair) || tx.uses(Protocol::VerifyBackend))
                    && tx.target_version.as_deref()
                        == record.assets.as_ref().map(|a| a.version.as_str())
            }
        }
}
fn associate(record: &mut Record, tx: &transaction::TransactionFile) -> Result<(), InstallError> {
    associate_id(&record.id, tx)?;
    *record = read(&record.id)?;
    Ok(())
}
pub(crate) fn associate_id(
    id: &str,
    tx: &transaction::TransactionFile,
) -> Result<(), InstallError> {
    let _guard = queue_lock()?;
    let mut record = read(id)?;
    if record.status != Status::Running
        || record.transaction_id.is_some()
        || !matches_transaction(&record, tx)
    {
        return Err(error(
            "transaction does not belong to this running operation",
        ));
    }
    record.transaction_id = Some(tx.transaction_id.clone());
    record.revision += 1;
    save(&record)
}
pub(crate) fn set_stage(id: &str, stage: Stage) -> Result<(), InstallError> {
    let _guard = queue_lock()?;
    let mut record = read(id)?;
    if record.status != Status::Running {
        return Err(error("operation is not running"));
    }
    if record.cancel_requested {
        return Err(error("download cancellation requested"));
    }
    capture_download_progress(&mut record);
    record.stage = stage;
    record.cancellable = stage == Stage::Downloading && record.kind != Kind::Service;
    record.revision += 1;
    save(&record)?;
    if stage == Stage::Downloading {
        DOWNLOAD_PROGRESS.send_replace(Some((
            id.to_owned(),
            record.downloaded_bytes,
            record.total_bytes,
        )));
    } else {
        clear_download_progress(id);
    }
    drop(_guard);
    timeline::record(id, timeline::Event::Stage(stage));
    Ok(())
}
pub(crate) fn set_progress(id: &str, position: u64, total: u64) -> Result<(), InstallError> {
    let total = (total != 0).then_some(total);
    DOWNLOAD_PROGRESS.send_if_modified(|slot| {
        let Some((op_id, done, current_total)) = slot.as_mut() else {
            return false;
        };
        if op_id != id || (*done == position && *current_total == total) {
            return false;
        }
        *done = position;
        *current_total = total;
        true
    });
    Ok(())
}
fn read_transaction(record: &Record) -> Result<Option<transaction::TransactionFile>, InstallError> {
    let Some(id) = &record.transaction_id else {
        return Ok(None);
    };
    read_transaction_by_id(record, id)
}

// A crash can occur between claiming a rollback and associating its transaction.
// Only follow the exact accepted target, and never replay a confirmation.
fn rollback_evidence(
    record: &Record,
) -> Result<Option<transaction::TransactionFile>, InstallError> {
    use transaction::Phase;
    if matches!(record.kind, Kind::NetworkRollback | Kind::TrialRollback)
        && let Some(id) = record.network_transaction.as_deref()
    {
        return Ok(read_transaction_by_id(record, id)?
            .filter(|tx| matches!(tx.phase, Phase::RollingBack | Phase::RolledBack)));
    }
    Ok(None)
}

fn read_transaction_by_id(
    record: &Record,
    id: &str,
) -> Result<Option<transaction::TransactionFile>, InstallError> {
    validate_id(id)?;
    let path = layout::territory_transactions_dir().join(format!("{id}.json"));
    let tx = match transaction::read_record(&path) {
        Ok(tx) => tx,
        Err(InstallError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !matches_transaction(record, &tx) {
        return Err(InstallError::CorruptedTransactionRecord(
            "transaction identity mismatch".into(),
        ));
    }
    Ok(Some(tx))
}
fn cleanup_cancel(
    record: &mut Record,
    tx: &transaction::TransactionFile,
) -> Result<(), InstallError> {
    if record.stage != Stage::Downloading
        || !matches!(
            tx.phase,
            transaction::Phase::Preparing | transaction::Phase::Failed
        )
    {
        return Err(error(
            "cannot prove cancellation preceded installation changes",
        ));
    }
    let root = crate::deployment::root::normalize_install_root(std::path::Path::new(
        &record.install_root,
    ))?;
    if matches!(
        record.kind,
        Kind::Switch | Kind::Install | Kind::Bootstrap | Kind::Custom
    ) {
        crate::workflows::switch::cleanup_preparing(&root, tx)?;
    } else {
        crate::workflows::repair::cleanup_preparing(&root, tx)?;
    }
    record.cancel_cleaned = true;
    Ok(())
}

/// Keep the transaction retryable while allowing a waiting rollback client to exit.
pub(crate) fn record_trial_rollback_failure(
    tx: &transaction::TransactionFile,
    failure: &InstallError,
) -> Result<(), InstallError> {
    let _guard = queue_lock()?;
    for mut record in list()?.into_iter().filter(|r| {
        matches!(r.kind, Kind::Custom | Kind::TrialRollback)
            && r.transaction_id.as_ref() == Some(&tx.transaction_id)
            && matches_transaction(r, tx)
            && !r.status.terminal()
    }) {
        record.status = Status::Recovering;
        record.stage = Stage::RollingBack;
        record.cancellable = false;
        record.exit_code = Some(6);
        record.message = Some(crate::i18n::with_language(
            record.language.unwrap_or_else(crate::i18n::current),
            || crate::workflows::trial::rollback_reason(failure),
        ));
        record.revision += 1;
        save(&record)?;
    }
    Ok(())
}

/// Reconcile durable evidence, never replay the workflow after a crash.
fn reconcile(record: &mut Record, result: Option<Result<(), String>>) -> Result<(), InstallError> {
    reinit::remove_input(record)?;
    frontend::remove_pkg(record)?;
    let exit_code = record.exit_code;
    {
        let _guard = queue_lock()?;
        *record = read(&record.id)?;
        // Cancellation and failure can bypass set_stage. Fold the last sample
        // into the write that closes cancellation, after reloading its intent.
        let progress_changed = capture_download_progress(record);
        if record.cancellable || progress_changed {
            record.cancellable = false;
            record.revision += 1;
            save(record)?;
        }
        clear_download_progress(&record.id);
    }
    let before = (
        record.status,
        record.stage,
        record.cancellable,
        record.cancel_cleaned,
        record.transaction_id.clone(),
        record.message.clone(),
        record.exit_code,
    );
    record.exit_code = exit_code.or(record.exit_code);
    let previous_status = record.status;
    let recovered = result.is_none();
    let execution_failed = result.as_ref().is_some_and(|r| r.is_err());
    let transaction = if record.transaction_id.is_none() && recovered {
        rollback_evidence(record).inspect(|tx| {
            record.transaction_id = tx.as_ref().map(|tx| tx.transaction_id.clone());
        })
    } else {
        read_transaction(record)
    };
    let evidence = transaction.and_then(|tx| {
        if record.cancel_requested
            && !record.cancel_cleaned
            && let Some(tx) = &tx
        {
            cleanup_cancel(record, tx)?;
        }
        // Older CLIs can confirm the trial without cleaning the publication.
        // Reconcile under the installation lock before acknowledging success.
        if let Some(tx) = &tx
            && record.kind == Kind::Custom
            && record
                .custom
                .as_ref()
                .is_some_and(|request| request.trial.is_some())
            && tx.phase == Phase::Committed
            && tx.uses(Protocol::ProtectedSwitch)
            && tx.from_version != tx.target_version
        {
            let root = crate::deployment::root::normalize_install_root(std::path::Path::new(
                &record.install_root,
            ))?;
            crate::workflows::switch::cleanup_publication(&root, tx)?;
        }
        Ok(tx.map(|tx| tx.phase))
    });
    use transaction::Phase;
    let rolled_back = matches!(evidence, Ok(Some(Phase::RolledBack)));
    record.status = match evidence {
        Ok(_) if record.cancel_cleaned => Status::Cancelled,
        Ok(Some(Phase::AwaitingTrialConfirmation)) if record.kind == Kind::Custom => {
            Status::AwaitingConfirmation
        }
        Ok(Some(Phase::AwaitingNetworkConfirmation))
            if matches!(
                record.kind,
                Kind::Reinit | Kind::Install | Kind::Bootstrap | Kind::Custom | Kind::Restore
            ) =>
        {
            Status::AwaitingConfirmation
        }
        Ok(Some(Phase::AwaitingNetworkConfirmation | Phase::AwaitingTrialConfirmation))
            if is_decision(record.kind) =>
        {
            if result.is_some() {
                Status::Failed
            } else {
                Status::Interrupted
            }
        }
        Ok(Some(Phase::Committed))
            if matches!(record.kind, Kind::NetworkRollback | Kind::TrialRollback) =>
        {
            Status::Failed
        }
        Ok(Some(Phase::RolledBack))
            if matches!(record.kind, Kind::NetworkRollback | Kind::TrialRollback) =>
        {
            Status::Succeeded
        }
        Ok(Some(Phase::Committed)) => Status::Succeeded,
        Ok(Some(Phase::RolledBack | Phase::Failed)) => Status::Failed,
        Ok(Some(_)) => Status::Recovering,
        Ok(None) => match result.as_ref() {
            Some(Ok(()))
                if record.transaction_id.is_none()
                    && matches!(
                        record.kind,
                        Kind::Service | Kind::Switch | Kind::Binary | Kind::Maintenance
                    ) =>
            {
                Status::Succeeded
            }
            Some(Err(_)) => Status::Failed,
            _ => Status::Interrupted,
        },
        Err(e) => {
            if e.is_persisted_corruption() {
                record.exit_code = Some(6);
            }
            record.message = Some(e.to_string());
            Status::Recovering
        }
    };
    if previous_status == Status::Recovering && record.status == Status::AwaitingConfirmation {
        record.exit_code = None;
        record.message = None;
    }
    if let Some(Err(message)) = result {
        if record.status == Status::Recovering {
            record.exit_code = Some(6);
        }
        record.message = Some(message);
    }
    if record.status.terminal() {
        record.cancellable = false;
        record.stage = Stage::Finished;
        record.exit_code = Some(match record.status {
            Status::Succeeded => 0,
            Status::Cancelled => 130,
            _ if rolled_back => {
                if matches!(
                    record.kind,
                    Kind::Binary
                        | Kind::Custom
                        | Kind::Bootstrap
                        | Kind::Switch
                        | Kind::Restore
                        | Kind::Reinit
                        | Kind::Migrate
                ) {
                    5
                } else {
                    1
                }
            }
            _ => record.exit_code.unwrap_or(1),
        });
    }
    if record.status.terminal()
        && (recovered || (record.status == Status::Succeeded && execution_failed))
    {
        let key = match record.status {
            Status::Succeeded => Some(crate::keys::operation::COMPLETED),
            Status::Failed if rolled_back => Some(crate::keys::operation::ROLLED_BACK),
            Status::Failed => Some(crate::keys::operation::FAILED),
            Status::Interrupted => Some(crate::keys::operation::INTERRUPTED),
            _ => None,
        };
        if let Some(key) = key {
            record.message = Some(crate::i18n::with_language(
                record.language.unwrap_or_else(crate::i18n::current),
                || crate::tr!(key),
            ));
        }
    }
    let changed = (
        record.status,
        record.stage,
        record.cancellable,
        record.cancel_cleaned,
        &record.transaction_id,
        &record.message,
        record.exit_code,
    ) != (
        before.0, before.1, before.2, before.3, &before.4, &before.5, before.6,
    );
    if changed {
        record.revision += 1;
        let _guard = queue_lock()?;
        save(record)?;
        drop(_guard);
    }
    if record.status != previous_status {
        timeline::record(&record.id, timeline::Event::Status(record.status));
    }
    Ok(())
}

/// Returns whether an operation was executed or remains blocked on recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessOutcome {
    Idle,
    Blocked,
    Executed,
}

#[cfg(test)]
pub(crate) fn process_one(runtime: &InstallRuntime) -> Result<bool, InstallError> {
    Ok(!matches!(
        process_one_outcome(runtime)?,
        ProcessOutcome::Idle
    ))
}

fn ready_root() -> Result<Option<crate::deployment::root::InstallRoot>, InstallError> {
    let root = match state::discover_landscape_root()? {
        Some(root) => Some(root),
        None => state::discover_landscape_root_from_unfinished_transaction()?,
    };
    if let Some(root) = &root
        && let Some(tx) = transaction::find_unfinished(root)?
    {
        return Err(InstallError::BlockedByTransaction(tx.transaction_id));
    }
    Ok(root)
}

pub(crate) fn process_one_outcome(
    runtime: &InstallRuntime,
) -> Result<ProcessOutcome, InstallError> {
    // A new submission after this read will be picked up on the next poll.
    // Private inputs without a record still require orphan cleanup under lock.
    if let Ok((records, false)) = scan_queue()
        && records.iter().all(|record| record.status.terminal())
    {
        // Let restart tests observe an actual scheduler pass over their receipts.
        #[cfg(feature = "test-support")]
        if !records.is_empty() {
            crate::workflows::operation_control::checkpoint("terminal-queue")?;
        }
        return Ok(ProcessOutcome::Idle);
    }
    let _install_lock = match lock::acquire_install_lock() {
        Ok(lock) => lock,
        Err(InstallError::LockBusy) => return Ok(ProcessOutcome::Idle),
        Err(e) => return Err(e),
    };
    reinit::cleanup_orphan_inputs()?;
    for mut record in list()? {
        if matches!(
            record.status,
            Status::Running | Status::Recovering | Status::AwaitingConfirmation
        ) {
            reconcile(&mut record, None)?;
        }
    }
    if let Some(record) = claim_kind(true)? {
        execute_record(record, |record| execute_decision(runtime, record))?;
        return Ok(ProcessOutcome::Executed);
    }
    {
        let pending = list()?;
        if pending.iter().any(|r| {
            matches!(
                r.status,
                Status::Running | Status::Recovering | Status::AwaitingConfirmation
            )
        }) {
            // Observe the same queue snapshot that prevented a new claim.
            #[cfg(feature = "test-support")]
            if pending.iter().any(|r| r.status == Status::Recovering)
                && pending.iter().any(|r| r.status == Status::Queued)
            {
                crate::workflows::operation_control::checkpoint("recovery-blocked")?;
            }
            return Ok(ProcessOutcome::Blocked);
        }
    }
    // Keep transient I/O failures retryable. Persist corruption as the queued
    // request's failure so its observer can exit without executing the workflow.
    let root = match ready_root() {
        Err(InstallError::BlockedByTransaction(_)) => return Ok(ProcessOutcome::Idle),
        Err(e) if !e.is_persisted_corruption() => return Err(e),
        result => result,
    };
    let executed = execute_next(|record| {
        let root = root?;
        if !matches!(
            record.kind,
            Kind::Install | Kind::Bootstrap | Kind::Migrate | Kind::Custom
        ) {
            let root = root
                .as_ref()
                .ok_or_else(|| error("no Landscape installation"))?;
            if record.install_root != root.canonical.to_string_lossy() {
                return Err(error("installation changed since submission"));
            }
        }
        if record.kind == Kind::Service {
            return crate::workflows::repair_service::run_locked(runtime, &mut |tx| {
                associate(record, tx)
            });
        }
        let _control = crate::workflows::operation_control::enter(&record.id);
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(InstallError::Io)?;
        if record.kind == Kind::Maintenance {
            return executor.block_on(maintenance::run_locked(runtime, record));
        }
        let code = if record.kind == Kind::Custom {
            if record.switch.is_some() {
                executor.block_on(crate::workflows::switch::run_operation(runtime, record))?
            } else {
                executor.block_on(crate::workflows::install::run_operation(runtime, record))?
            }
        } else if record.kind == Kind::Migrate {
            executor.block_on(crate::workflows::migrate::native::run_operation(
                runtime, record,
            ))?
        } else if matches!(record.kind, Kind::Install | Kind::Bootstrap) {
            executor.block_on(crate::workflows::install::run_operation(runtime, record))?
        } else if record.kind == Kind::Reinit {
            executor.block_on(crate::workflows::reinit::run_operation(runtime, record))?
        } else if record.kind == Kind::Uninstall {
            executor.block_on(crate::workflows::uninstall::run_operation(runtime, record))?
        } else if record.kind == Kind::Restore {
            executor.block_on(crate::workflows::restore::run_operation(runtime, record))?
        } else if record.kind == Kind::Switch {
            executor.block_on(crate::workflows::switch::run_operation(runtime, record))?
        } else if record.kind == Kind::Frontend {
            executor.block_on(crate::workflows::repair::run_frontend_operation(
                runtime, record,
            ))?
        } else {
            executor.block_on(crate::workflows::repair::run_assets(runtime, record))?
        };
        record.exit_code = Some(code);
        if code == 0 {
            Ok(())
        } else {
            Err(error(read(&record.id)?.message.unwrap_or_else(|| {
                format!("operation finished with exit code {code}")
            })))
        }
    })?;
    Ok(if executed {
        ProcessOutcome::Executed
    } else {
        ProcessOutcome::Idle
    })
}
fn execute_next(
    execute: impl FnOnce(&mut Record) -> Result<(), InstallError>,
) -> Result<bool, InstallError> {
    let Some(record) = claim()? else {
        return Ok(false);
    };
    execute_record(record, execute)
}
pub(crate) fn invalidate_service_status() {
    #[cfg(target_os = "linux")]
    maintenance::SERVICE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
}

fn execute_record(
    mut record: Record,
    execute: impl FnOnce(&mut Record) -> Result<(), InstallError>,
) -> Result<bool, InstallError> {
    timeline::record(&record.id, timeline::Event::Status(Status::Running));
    let language = record.language.unwrap_or_else(crate::i18n::current);
    let result = crate::i18n::with_language(language, || execute(&mut record)).map_err(|e| {
        record
            .exit_code
            .get_or_insert_with(|| e.management_exit_code());
        e.to_string()
    });
    #[cfg(feature = "test-support")]
    if result.is_ok()
        && matches!(
            record.kind,
            Kind::Static
                | Kind::Binary
                | Kind::Custom
                | Kind::Bootstrap
                | Kind::Frontend
                | Kind::Switch
                | Kind::Restore
                | Kind::Uninstall
                | Kind::NetworkConfirm
                | Kind::NetworkRollback
                | Kind::Install
                | Kind::Migrate
        )
    {
        crate::workflows::operation_control::checkpoint("before-result")?;
    }
    // Invalidate before publishing the outcome, including a failed activation.
    if record.kind != Kind::Maintenance
        || matches!(
            record.maintenance.as_ref().map(|m| &m.action),
            Some(maintenance::Action::Restart { .. })
        )
    {
        invalidate_service_status();
    }
    reconcile(&mut record, Some(result))?;
    Ok(true)
}
pub(crate) async fn submit_and_wait(
    runtime: &InstallRuntime,
    kind: Kind,
    repository: Option<crate::deployment::plan::RepositoryChoice>,
    official: bool,
    yes: bool,
) -> Result<u8, InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(error("repair requires root"));
    }
    let capability = repair_capability(kind);
    crate::daemon::require_capability(capability)?;
    let root =
        state::discover_landscape_root()?.ok_or_else(|| error("no Landscape installation"))?;
    let assets = if kind == Kind::Service {
        None
    } else {
        let installed =
            state::load_state(&root)?.ok_or_else(|| error("missing installation state"))?;
        let state_identity = installation_identity(&installed)?;
        let replace_sha256 = if kind == Kind::Binary {
            crate::workflows::repair::replacement_approval(
                &root,
                &installed,
                repository.as_ref(),
                yes,
            )
            .await?
        } else {
            None
        };
        Some(AssetRequest {
            replace_sha256,
            version: installed.active_version,
            state_identity,
            repository,
            official,
        })
    };
    local::run(
        root.canonical.to_string_lossy().into_owned(),
        local::Action::Repair { kind, assets },
        capability,
        false,
    )
    .await
}

pub(crate) async fn submit_switch_and_wait(
    runtime: &InstallRuntime,
    args: SwitchRequest,
) -> Result<u8, InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(error("switch requires root"));
    }
    let capability = switch_capability(&args);
    crate::daemon::require_capability(capability)?;
    let root =
        state::discover_landscape_root()?.ok_or_else(|| error("no Landscape installation"))?;
    local::run(
        root.canonical.to_string_lossy().into_owned(),
        local::Action::Switch(args),
        capability,
        false,
    )
    .await
}
fn validate_uninstall(args: &UninstallRequest) -> Result<(), InstallError> {
    if args.state_identity.len() != 64
        || !args.state_identity.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(error("invalid uninstall installation identity"));
    }
    lkit_repository::parse_deploy_version(&args.from_version).map_err(|e| error(e.to_string()))?;
    Ok(())
}
fn submit_uninstall(root: String, args: UninstallRequest) -> Result<Record, InstallError> {
    validate_uninstall(&args)?;
    let _guard = submission_lock("uninstall-v1.pid")?;
    let record = Record {
        upload: None,
        schema_version: 5,
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Uninstall,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch: None,
        restore: None,
        uninstall: Some(args),
        network_transaction: None,
        reinit: None,
        install: None,
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: None,
        resolved_version: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    };
    save(&record)?;
    Ok(record)
}
pub(crate) async fn submit_uninstall_and_wait(
    root: String,
    args: UninstallRequest,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    crate::daemon::require_capability("uninstall-v1.pid")?;
    local::run(
        root,
        local::Action::Uninstall(args),
        "uninstall-v1.pid",
        fullscreen,
    )
    .await
}
fn validate_restore(args: &RestoreRequest) -> Result<(), InstallError> {
    for hash in [&args.state_identity, &args.backup_sha256] {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(error("invalid restore identity"));
        }
    }
    if !args.source.is_absolute() {
        return Err(error("restore source must be absolute"));
    }
    if !crate::backup::lkb::backup_id_format_ok(&args.backup_id) {
        return Err(error("invalid backup ID"));
    }
    for version in [&args.from_version, &args.target_version] {
        lkit_repository::parse_deploy_version(version).map_err(|e| error(e.to_string()))?;
    }
    Ok(())
}
fn submit_restore(root: String, args: RestoreRequest) -> Result<Record, InstallError> {
    validate_restore(&args)?;
    let _guard = submission_lock("restore-v2.pid")?;
    let record = restore_record(root, args, uuid::Uuid::now_v7().to_string());
    save(&record)?;
    Ok(record)
}
fn restore_record(root: String, args: RestoreRequest, id: String) -> Record {
    Record {
        upload: None,
        schema_version: 4,
        id,
        kind: Kind::Restore,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch: None,
        restore: Some(args),
        uninstall: None,
        network_transaction: None,
        reinit: None,
        install: None,
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: None,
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
pub(crate) async fn submit_restore_and_wait(
    root: String,
    args: RestoreRequest,
    full_screen: bool,
) -> Result<u8, InstallError> {
    crate::daemon::require_capability("restore-v2.pid")?;
    local::run(
        root,
        local::Action::Restore(args),
        "restore-v2.pid",
        full_screen,
    )
    .await
}
pub(crate) async fn submit_confirmed_switch_and_wait(
    runtime: &InstallRuntime,
    root: String,
    args: SwitchRequest,
    full_screen: bool,
) -> Result<u8, InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(error("update requires root"));
    }
    if args.approval.is_none() {
        return Err(error("missing switch approval"));
    }
    let capability = switch_capability(&args);
    crate::daemon::require_capability(capability)?;
    local::run(root, local::Action::Switch(args), capability, full_screen).await
}
pub(crate) fn set_message(id: &str, message: &str) -> Result<(), InstallError> {
    let _guard = queue_lock()?;
    let mut record = read(id)?;
    if record.status != Status::Running {
        return Err(error("operation is not running"));
    }
    record.message = Some(message.into());
    record.revision += 1;
    save(&record)
}
pub(crate) fn resolve_switch_version(id: &str, version: &str) -> Result<(), InstallError> {
    crate::workflows::install::parse_stable_version(version)
        .map_err(|e| InstallError::ParameterUsage(e.to_string()))?;
    let _guard = queue_lock()?;
    let mut record = read(id)?;
    if !matches!(record.kind, Kind::Switch | Kind::Install)
        || record.status != Status::Running
        || record.resolved_version.is_some()
    {
        return Err(error("cannot resolve switch target"));
    }
    record.resolved_version = Some(version.into());
    record.revision += 1;
    save(&record)
}
/// A displayable outcome is not necessarily terminal: pending confirmation and
/// failed recovery can still change while the full-screen page is connected.
pub(crate) fn observed_outcome(record: &Record) -> Option<(u8, bool)> {
    let pending = record.status == Status::AwaitingConfirmation;
    (record.status.terminal()
        || pending
        || (record.status == Status::Recovering && record.exit_code == Some(6)))
    .then(|| {
        (
            record
                .exit_code
                .unwrap_or(if record.status == Status::Succeeded || pending {
                    0
                } else {
                    1
                }),
            pending,
        )
    })
}

pub(crate) fn announce(id: &str) {
    eprintln!("lkit: operation {id} (query with `lkit operation status {id}`)");
}

fn cli_progress(record: &Record) -> String {
    let phase = format!("{:?} {:?}", record.status, record.stage);
    match (record.downloaded_bytes, record.total_bytes) {
        (0, None) => phase,
        (done, None) => format!("{phase} {done} bytes"),
        (done, Some(total)) => format!("{phase} {done} / {total} bytes"),
    }
}

fn cli_message(record: &Record) -> Option<&str> {
    // Uninstall saves its receipt while still running. Wait for the result
    // before choosing stdout (success) or stderr (failure).
    if record.kind == Kind::Uninstall && observed_outcome(record).is_none() {
        return None;
    }
    record.message.as_deref()
}

// The observer may have a different environment than the daemon, or have
// reconnected to a transaction created before the daemon was restarted.
fn confirmation_notice(record: &Record) -> Option<String> {
    if record.status != Status::AwaitingConfirmation {
        return None;
    }
    let tx = read_transaction(record).ok()??;
    let (deadline, _) = tx.confirmation_window()?;
    Some(crate::tr!(
        crate::keys::CONSOLE_TAKEOVER_PENDING_DEADLINE,
        deadline = deadline.to_rfc3339()
    ))
}

#[cfg(target_os = "linux")]
async fn refresh_observation(
    updates: &mut tokio::sync::watch::Receiver<Option<crate::daemon_client::operations::Update>>,
    current: &mut Record,
    presentation: &mut Option<crate::interaction::presentation::OperationPresentation>,
) -> Result<(), InstallError> {
    use crate::daemon_client::operations::{Refresh, refresh};

    let tick = tokio::time::sleep(std::time::Duration::from_millis(200));
    if current.status.terminal() {
        tick.await;
        return Ok(());
    }
    tokio::select! {
        result = refresh(updates, current) => {
            if result? == Refresh::Detached {
                // Report the receipt once via the CLI. A closed watch cannot
                // refresh a dialog or wait for another revision.
                *presentation = None;
                eprintln!("lkit: {}", crate::tr!("tasks.disconnected", id = &current.id));
            }
        }
        _ = tick, if presentation.is_some() || crate::cli::debug_enabled() => {}
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn recheck_action(
    updates: &tokio::sync::watch::Receiver<Option<crate::daemon_client::operations::Update>>,
    current: &mut Record,
    action: crate::interaction::presentation::PresentationAction,
) -> Result<Option<crate::interaction::presentation::PresentationAction>, InstallError> {
    use crate::interaction::presentation::PresentationAction::{Close, ConfirmTakeover};

    // The stream can be reconnecting or closed with an unread final update.
    // A close always belongs to this observer; a confirmation belongs to the
    // exact pending transaction the user saw.
    if matches!(action, Close | ConfirmTakeover) {
        let latest = read(&current.id)?;
        if latest.kind != current.kind {
            return Err(error(format!("operation {} changed type", current.id)));
        }
        let same_target = latest.transaction_id == current.transaction_id;
        *current = latest;
        if action == Close {
            return Ok(Some(Close));
        }
        if !same_target || observed_outcome(current) != Some((0, true)) {
            return Ok(None);
        }
    }
    Ok(updates.has_changed().is_ok().then_some(action))
}

async fn wait_for_result(
    record: Record,
    _capability: &str,
    full_screen: bool,
) -> Result<u8, InstallError> {
    use crate::interaction::presentation::{
        OperationPresentation, PresentationAction, operation_screen,
    };
    announce(&record.id);
    let command = if record.kind == Kind::Uninstall {
        "uninstall"
    } else if record.kind == Kind::Install {
        "install"
    } else if record.kind == Kind::Reinit {
        "reinit"
    } else if matches!(record.kind, Kind::Restore | Kind::Bootstrap) {
        "restore"
    } else {
        "update"
    };
    let mut presentation = full_screen
        .then(|| OperationPresentation::new(true, operation_screen(command)))
        .filter(|screen| screen.is_full_screen());
    if let Some(screen) = &mut presentation {
        screen.capture_log(&format!("Operation {}", record.id));
    }
    let mut last_observed = None;
    #[cfg(not(target_os = "linux"))]
    let mut unavailable_since = None;
    #[cfg(target_os = "linux")]
    let mut updates = crate::daemon_client::operations::track(&record.id)?;
    let mut current = record;
    let mut displayed = None;
    let mut displayed_message = None;
    let mut event_sequence = 0;
    let mut debug_revision = None;
    let mut log_error_reported = false;
    loop {
        if presentation.is_some() || crate::cli::debug_enabled() {
            match timeline::read_events(&current.id) {
                Ok(entries) => {
                    for entry in entries.iter().filter(|e| e.sequence > event_sequence) {
                        if let Some(screen) = &mut presentation {
                            screen.capture_event(entry);
                        } else {
                            eprintln!("[debug] {}", entry.display());
                        }
                    }
                    if let Some(entry) = entries.last() {
                        event_sequence = entry.sequence;
                    }
                }
                Err(_) if !log_error_reported => {
                    let warning = "operation timeline unavailable; continuing to observe the operation record";
                    if let Some(screen) = &mut presentation {
                        screen.capture_log(warning);
                    } else {
                        eprintln!("[debug] {warning}");
                    }
                    log_error_reported = true;
                }
                Err(_) => {}
            }
        }
        if presentation.is_none()
            && crate::cli::debug_enabled()
            && debug_revision != Some(current.revision)
        {
            eprintln!("{}", timeline::debug_snapshot(&current));
            debug_revision = Some(current.revision);
        }
        let mut closed = false;
        if let Some(screen) = &mut presentation {
            let observed = (
                current.revision,
                current.downloaded_bytes,
                current.total_bytes,
            );
            if last_observed != Some(observed) {
                screen.observe_operation(&current);
                if let Some(notice) = confirmation_notice(&current) {
                    screen.capture_log(&notice);
                }
                last_observed = Some(observed);
            }
            let action = screen.poll_action().map_err(error)?;
            #[cfg(target_os = "linux")]
            let action = match action {
                Some(action) => recheck_action(&updates, &mut current, action)?,
                None => None,
            };
            let outcome = observed_outcome(&current);
            match action {
                Some(PresentationAction::Stop) => match request_cancel(&current.id).await {
                    Ok(_) => screen.cancel_requested(),
                    Err(e) => {
                        screen.capture_log(&e.to_string());
                        screen.ignore_stop();
                    }
                },
                Some(PresentationAction::Close) => {
                    screen.finish();
                    if outcome.is_none() {
                        eprintln!(
                            "lkit: detached; query operation {} for its result",
                            current.id
                        );
                        return Ok(130);
                    }
                    closed = true;
                }
                Some(PresentationAction::ConfirmTakeover) if outcome == Some((0, true)) => {
                    screen.finish();
                    let tx = current
                        .transaction_id
                        .clone()
                        .ok_or_else(|| error("missing network transaction"))?;
                    return Box::pin(submit_network_and_wait(
                        current.install_root.clone(),
                        Kind::NetworkConfirm,
                        tx,
                    ))
                    .await;
                }
                _ => {}
            }
        }
        if closed {
            presentation = None;
        }
        if presentation.is_none() {
            let outcome = observed_outcome(&current);
            let progress = (
                current.status,
                current.stage,
                current.downloaded_bytes,
                current.total_bytes,
            );
            if displayed != Some(progress) {
                eprintln!("lkit: {}", cli_progress(&current));
                displayed = Some(progress);
            }
            let message = cli_message(&current);
            if displayed_message.as_deref() != message {
                if let Some(message) = message {
                    if current.kind == Kind::Uninstall && matches!(outcome, Some((0, _))) {
                        println!("uninstall: {message}");
                    } else {
                        eprintln!("lkit: {message}");
                    }
                }
                displayed_message = message.map(str::to_owned);
            }
            if let Some((code, _)) = outcome {
                if let Some(notice) = confirmation_notice(&current) {
                    eprintln!("lkit: {notice}");
                }
                return Ok(code);
            }
        }

        #[cfg(target_os = "linux")]
        refresh_observation(&mut updates, &mut current, &mut presentation).await?;
        #[cfg(not(target_os = "linux"))]
        {
            if !current.status.terminal() && crate::daemon::require_capability(_capability).is_err()
            {
                let since = unavailable_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= std::time::Duration::from_secs(30) {
                    return Err(error(format!(
                        "daemon unavailable; operation {} remains recorded; query its status after daemon recovery",
                        current.id
                    )));
                }
            } else {
                unavailable_since = None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            current = read(&current.id)?;
        }
    }
}

#[cfg(test)]
mod tests;

fn is_decision(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::NetworkConfirm | Kind::NetworkRollback | Kind::TrialConfirm | Kind::TrialRollback
    )
}
#[cfg(any(test, not(target_os = "linux")))]
fn submit_network(
    root: String,
    kind: Kind,
    transaction_id: String,
) -> Result<Record, InstallError> {
    enqueue_decision(kind, transaction_id, || Ok(root)).map_err(|e| match e {
        DecisionError::Conflict(id) => {
            error(format!("network decision conflicts with operation {id}"))
        }
        DecisionError::Other(e) => e,
    })
}

enum DecisionError {
    Conflict(String),
    Other(InstallError),
}

impl From<InstallError> for DecisionError {
    fn from(value: InstallError) -> Self {
        Self::Other(value)
    }
}

// All submission paths share this critical section. A lost reply can be
// recovered even after the worker has committed and removed the pending state.
fn enqueue_decision(
    kind: Kind,
    transaction_id: String,
    resolve_root: impl FnOnce() -> Result<String, InstallError>,
) -> Result<Record, DecisionError> {
    if !is_decision(kind) {
        return Err(error("invalid decision kind").into());
    }
    validate_id(&transaction_id)?;
    let _guard = submission_lock(
        if matches!(kind, Kind::TrialConfirm | Kind::TrialRollback) {
            custom::CAPABILITY
        } else {
            "network-operations-v1.pid"
        },
    )?;
    if let Some(existing) = list()?.into_iter().rev().find(|r| {
        is_decision(r.kind)
            && r.network_transaction.as_ref() == Some(&transaction_id)
            && (!r.status.terminal() || r.status == Status::Succeeded)
    }) {
        return if existing.kind == kind {
            Ok(existing)
        } else {
            Err(DecisionError::Conflict(existing.id))
        };
    }
    let root = resolve_root()?;
    let record = Record {
        upload: None,
        schema_version: 6,
        id: uuid::Uuid::now_v7().to_string(),
        kind,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch: None,
        restore: None,
        uninstall: None,
        network_transaction: Some(transaction_id),
        reinit: None,
        install: None,
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: None,
        resolved_version: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    };
    save(&record)?;
    Ok(record)
}
pub(crate) async fn submit_reconcile(
    root: String,
    state_identity: String,
    repository: Option<crate::deployment::plan::RepositoryChoice>,
    approved: Option<String>,
) -> Result<u8, InstallError> {
    local::run(
        root,
        local::Action::Reconcile {
            state_identity,
            repository,
            approved,
        },
        "operations-v3.pid",
        false,
    )
    .await
}

pub(crate) async fn submit_trial_and_wait(
    confirm: bool,
    transaction_id: String,
) -> Result<u8, InstallError> {
    crate::daemon::require_capability(custom::CAPABILITY)?;
    #[cfg(target_os = "linux")]
    let record = {
        use crate::daemon_client::{self, Request};
        let id = daemon_client::submit(Request::Trial {
            transaction_id,
            confirm,
        })
        .await?;
        read(&id)?
    };
    #[cfg(not(target_os = "linux"))]
    let record = {
        let (root, tx) = crate::network::takeover::current_transaction()?;
        crate::workflows::trial::validate_decision(&tx, confirm)?;
        submit_network(
            root.canonical.to_string_lossy().into_owned(),
            if confirm {
                Kind::TrialConfirm
            } else {
                Kind::TrialRollback
            },
            transaction_id,
        )?
    };
    wait_for_result(record, custom::CAPABILITY, false).await
}

pub(crate) async fn submit_network_and_wait(
    root: String,
    kind: Kind,
    transaction_id: String,
) -> Result<u8, InstallError> {
    #[cfg(target_os = "linux")]
    {
        let _ = root;
        request_network_and_wait(kind, transaction_id).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        crate::daemon::require_capability("network-operations-v1.pid")?;
        wait_for_result(
            submit_network(root, kind, transaction_id)?,
            "network-operations-v1.pid",
            false,
        )
        .await
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn request_network_and_wait(
    kind: Kind,
    transaction_id: String,
) -> Result<u8, InstallError> {
    use crate::daemon_client::Request;
    let language = crate::i18n::current();
    let request = match kind {
        Kind::NetworkConfirm => Request::Confirm {
            transaction_id,
            language,
        },
        Kind::NetworkRollback => Request::Rollback {
            transaction_id,
            language,
        },
        _ => return Err(error("invalid network action")),
    };
    let id = crate::daemon_client::submit(request).await?;
    wait_for_result(read(&id)?, "network-operations-v1.pid", false).await
}
fn execute_decision(runtime: &InstallRuntime, record: &mut Record) -> Result<(), InstallError> {
    let root = crate::deployment::root::normalize_install_root(std::path::Path::new(
        &record.install_root,
    ))?;
    // Recovery runs before the queue worker. It may already have fulfilled
    // this accepted rollback. Never apply that receipt to a newer transaction.
    if let Some(tx) = rollback_evidence(record)?
        && (tx.phase == transaction::Phase::RolledBack || record.kind == Kind::TrialRollback)
    {
        return associate(record, &tx);
    }
    let tx = transaction::find_unfinished(&root)?
        .ok_or_else(|| InstallError::ParameterUsage("no pending decision".into()))?;
    if !matches_transaction(record, &tx) {
        return Err(InstallError::ParameterUsage(
            "transaction changed since submission".into(),
        ));
    }
    if matches!(record.kind, Kind::TrialConfirm | Kind::TrialRollback) {
        let confirm = record.kind == Kind::TrialConfirm;
        crate::workflows::trial::validate_decision(&tx, confirm)?;
        associate(record, &tx)?;
        set_stage(
            &record.id,
            if confirm {
                Stage::Verifying
            } else {
                Stage::RollingBack
            },
        )?;
        return crate::workflows::trial::decide_locked(&root, &tx, confirm, runtime);
    }
    // A rejected confirmation must not turn into a recovering operation that
    // waits forever for another session to decide the takeover's outcome.
    crate::network::takeover::validate_action(&tx, record.kind == Kind::NetworkConfirm)?;
    associate(record, &tx)?;
    set_stage(
        &record.id,
        if record.kind == Kind::NetworkConfirm {
            Stage::Verifying
        } else {
            Stage::RollingBack
        },
    )?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(InstallError::Io)?;
    let result = if record.kind == Kind::NetworkConfirm {
        executor.block_on(crate::network::takeover::confirm(&root, runtime))
    } else {
        executor.block_on(crate::network::takeover::rollback(&root, runtime, false))
    };
    if result.is_err() {
        record.exit_code = Some(6);
    }
    result
}
