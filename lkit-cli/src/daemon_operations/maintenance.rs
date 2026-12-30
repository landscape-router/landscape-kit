//! Non-transactional operations. A claimed request is never replayed after a crash.
use super::*;
use crate::backup::lkb::{backup_id_format_ok, validate_remark};
use crate::commands::backup;
use crate::service::manager::ManagedService;

#[cfg(target_os = "linux")]
pub(crate) static SERVICE_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub state_identity: String,
    pub action: Action,
    pub created_backup_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Restart {
        backend_sha256: String,
    },
    Reconcile {
        repository: Option<crate::deployment::plan::RepositoryChoice>,
        approved: Option<String>,
    },
    Create {
        remark: String,
    },
    Delete {
        backup_id: String,
    },
}

pub(super) fn validate(record: &Record) -> Result<(), InstallError> {
    let request = record
        .maintenance
        .as_ref()
        .ok_or_else(|| error("missing maintenance request"))?;
    if record.schema_version != 13
        || !std::path::Path::new(&record.install_root).is_absolute()
        || !lkit_repository::is_valid_sha256(&request.state_identity)
        || record.transaction_id.is_some()
        || record.resolved_version.is_some()
        || record.bootstrap.is_some()
        || record.custom.is_some()
        || record.frontend.is_some()
        || record.install.is_some()
        || record.migrate.is_some()
        || record.network_transaction.is_some()
        || record.switch.is_some()
        || record.assets.is_some()
        || record.reinit.is_some()
        || record.restore.is_some()
        || record.uninstall.is_some()
        || request.created_backup_id.as_ref().is_some_and(|id| {
            !matches!(request.action, Action::Create { .. })
                || !backup_id_format_ok(id)
                || record.status == Status::Queued
        })
    {
        return Err(error("invalid maintenance request"));
    }
    match &request.action {
        Action::Restart { backend_sha256 } if !lkit_repository::is_valid_sha256(backend_sha256) => {
            Err(error("invalid restart backend digest"))
        }
        Action::Reconcile {
            repository,
            approved,
        } => {
            if approved
                .as_ref()
                .is_some_and(|s| !lkit_repository::is_valid_sha256(s))
            {
                return Err(InstallError::ParameterUsage(
                    "invalid service digest".into(),
                ));
            }
            if let Some(choice) = repository {
                choice.clone().resolve()?;
            }
            Ok(())
        }
        Action::Create { remark } => validate_remark(remark),
        Action::Delete { backup_id } if !backup_id_format_ok(backup_id) => {
            Err(error("invalid backup ID"))
        }
        _ => Ok(()),
    }
}

pub(super) fn submit(
    root: String,
    state_identity: String,
    action: Action,
) -> Result<Record, InstallError> {
    let _guard = submission_lock("operations-v3.pid")?;
    let record = Record {
        upload: None,
        schema_version: 13,
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Maintenance,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        resolved_version: None,
        maintenance: Some(Request {
            state_identity,
            action,
            created_backup_id: None,
        }),
        bootstrap: None,
        assets: None,
        switch: None,
        restore: None,
        uninstall: None,
        reinit: None,
        install: None,
        migrate: None,
        custom: None,
        frontend: None,
        network_transaction: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    };
    validate(&record)?;
    save(&record)?;
    Ok(record)
}

pub(super) async fn run_locked(
    runtime: &InstallRuntime,
    record: &Record,
) -> Result<(), InstallError> {
    let request = record
        .maintenance
        .as_ref()
        .ok_or_else(|| error("missing maintenance request"))?;
    let root = crate::deployment::root::normalize_install_root(std::path::Path::new(
        &record.install_root,
    ))?;
    let installed = state::load_state(&root)?.ok_or_else(|| error("missing installation"))?;
    if installation_identity(&installed)? != request.state_identity {
        return Err(error("installation changed since submission"));
    }
    match &request.action {
        Action::Reconcile {
            repository,
            approved,
        } => {
            let msg = crate::commands::reconcile::run_locked(
                &root,
                &installed,
                runtime,
                repository.clone(),
                approved.as_deref(),
            )
            .await?;
            set_message(&record.id, &msg)
        }
        Action::Restart { backend_sha256 } => {
            crate::workflows::restore::validate_managed_router(runtime, &root, &installed)?;
            let backend = crate::deployment::legality::inspect_restart_backend(&root, &installed)?;
            if backend.disk_sha256 != *backend_sha256 {
                return Err(error("backend changed since restart approval"));
            }
            set_stage(&record.id, Stage::Activating)?;
            let result = runtime
                .service_manager
                .restart(ManagedService::LandscapeRouter);
            #[cfg(target_os = "linux")]
            SERVICE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
            result
        }
        Action::Create { remark } => {
            set_stage(&record.id, Stage::Preparing)?;
            #[cfg(feature = "test-support")]
            crate::workflows::operation_control::checkpoint("backup-preparing")?;
            let metadata =
                backup::create_manual_backup_locked(&root, runtime, remark, None, |_progress| {
                    #[cfg(target_os = "linux")]
                    socket::events::progress(&record.id, _progress);
                })
                .await?;
            let _guard = queue_lock()?;
            let mut current = read(&record.id)?;
            current
                .maintenance
                .as_mut()
                .ok_or_else(|| error("missing maintenance request"))?
                .created_backup_id = Some(metadata.backup_id);
            current.revision += 1;
            save(&current)
        }
        Action::Delete { backup_id } => backup::delete_backup(&root, backup_id),
    }
}
