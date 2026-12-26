use super::export;
use super::lkb::{self, BackupProgress};
use crate::deployment::transaction::BackupRef;
use crate::deployment::{
    layout, legality, plan::InstallError, root::InstallRoot, state::InstallState,
};
use crate::release::artifacts::WEBSERVER_BINARY;
use crate::service::manager::ServiceManager;

pub(crate) enum Purpose<'a> {
    Manual(&'a mut dyn FnMut(BackupProgress)),
    Protection {
        manager: &'a dyn ServiceManager,
        expected_sha256: Option<&'a str>,
    },
}

/// Capture the live configuration while the caller holds the install lock.
pub(crate) async fn create(
    root: &InstallRoot,
    state: &InstallState,
    export_base_url: &str,
    token: &dyn Fn() -> Result<String, InstallError>,
    remark: &str,
    purpose: Purpose<'_>,
) -> Result<BackupRef, InstallError> {
    let (manager, expected_sha256, mut progress) = match purpose {
        Purpose::Manual(progress) => (None, None, Some(progress)),
        Purpose::Protection {
            manager,
            expected_sha256,
        } => (Some(manager), expected_sha256, None),
    };
    crate::workflows::install::check_initialization(root, state)?;
    let version =
        lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
            InstallError::CorruptedState(format!("invalid active version: {error}"))
        })?;
    let backend = legality::build_backup_backend_metadata(root, state)?;
    if expected_sha256.is_some_and(|expected| expected != backend.binary_sha256) {
        return Err(InstallError::Preflight(
            "the active backend changed during preparation; confirm the current disk digest and retry"
                .into(),
        ));
    }
    let running = manager.filter(|_| backend.drifted_at_backup);
    let running_pid = running
        .map(|manager| legality::verify_running_backend(manager, &backend.binary_sha256))
        .transpose()?;
    if let Some(callback) = progress.as_mut() {
        callback(BackupProgress::Exporting);
    }
    let exported = export::export_config(export_base_url, &token()?).await?;
    if exported.version != state.active_version {
        return Err(InstallError::ExportFailed(format!(
            "exported version {} does not match the running version {}",
            exported.version, state.active_version
        )));
    }
    exported.validate_content()?;
    if let Some(manager) = running
        && Some(legality::verify_running_backend(
            manager,
            &backend.binary_sha256,
        )?) != running_pid
    {
        return Err(InstallError::Preflight(
            "the managed backend process changed during config export".into(),
        ));
    }

    let release = root.canonical.join("releases").join(&state.active_version);
    lkb::create_backup_with_backend(
        &layout::territory_backups_dir(),
        &version,
        crate::workflows::install::architecture_from_state(state).key(),
        &release.join(WEBSERVER_BINARY),
        &exported.content,
        &release.join("static"),
        &root.canonical.join("data/geo_tmp"),
        remark,
        manager.is_some(),
        Some(backend),
        lkb::interface_evidence(root).as_deref(),
        progress,
    )
}
