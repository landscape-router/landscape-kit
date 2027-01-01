use super::*;
use crate::daemon_operations::timeline::Step;
use crate::daemon_operations::{Record, Stage};
use crate::deployment::transaction::Protocol;
use crate::deployment::{
    state as installation,
    transaction::{self, TransactionFile},
};
use crate::service::manager::ServiceManagerKind;
use crate::workflows::input::ReleaseInput;
use crate::workflows::{operation_control as control, repair_snapshot};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn failure(message: &str) -> InstallError {
    InstallError::Preflight(message.into())
}
fn directory(tx: &TransactionFile) -> PathBuf {
    layout::territory_transactions_dir().join(&tx.transaction_id)
}
fn remove(path: &Path) -> Result<(), InstallError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(InstallError::Io(e)),
    };
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
    .map_err(InstallError::Io)
}
fn copy_tree(source: &Path, target: &Path) -> Result<(), InstallError> {
    let metadata = std::fs::symlink_metadata(source).map_err(InstallError::Io)?;
    if !metadata.is_dir() {
        return Err(failure("snapshot source must be a directory"));
    }
    std::fs::create_dir_all(target).map_err(InstallError::Io)?;
    for entry in std::fs::read_dir(source).map_err(InstallError::Io)? {
        let entry = entry.map_err(InstallError::Io)?;
        let kind = entry.file_type().map_err(InstallError::Io)?;
        let output = target.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &output)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), output).map_err(InstallError::Io)?;
        } else {
            return Err(failure("snapshot contains a non-regular entry"));
        }
    }
    std::fs::set_permissions(target, metadata.permissions()).map_err(InstallError::Io)
}
pub(crate) fn validate_root(root: &InstallRoot) -> Result<(), InstallError> {
    if installation::read_state()?.is_some() {
        return Err(InstallError::ParameterUsage(
            "Landscape is already installed; uninstall it before installing again".into(),
        ));
    }
    if root.canonical.exists() {
        crate::deployment::root::verify_landscape_root_clean(root)?;
    }
    if std::fs::symlink_metadata(root.canonical.join("current")).is_ok() {
        return Err(failure(
            "installation root already contains current; recover the existing deployment first",
        ));
    }
    crate::deployment::plan::validate_applicability(
        crate::deployment::plan::StatePresence::FirstInstall,
        &root.canonical,
        crate::deployment::plan::UsageFlags {
            admin_user: true,
            password_file: true,
            ..Default::default()
        },
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preimage {
    schema_version: u32,
    transaction_id: String,
    root: String,
    backend: ServiceManagerKind,
    // Ordered data, service, target release. None means absent before installation.
    directories: Vec<Option<String>>,
}
fn targets(tx: &TransactionFile) -> Result<[&str; 3], InstallError> {
    Ok([
        "data",
        "service",
        tx.target_release
            .as_deref()
            .ok_or_else(|| failure("missing install target"))?,
    ])
}
fn snapshot(
    root: &InstallRoot,
    tx: &TransactionFile,
    backend: ServiceManagerKind,
) -> Result<(), InstallError> {
    let dir = directory(tx).join("before");
    std::fs::create_dir_all(&dir).map_err(InstallError::Io)?;
    let mut directories = vec![];
    for (index, name) in targets(tx)?.iter().enumerate() {
        let source = root.canonical.join(name);
        let saved = dir.join(index.to_string());
        match std::fs::symlink_metadata(&source) {
            Ok(meta) if meta.is_dir() => {
                copy_tree(&source, &saved)?;
                directories.push(Some(repair_snapshot::tree_digest(&saved)?));
            }
            Ok(_) => return Err(failure("install preimage must contain regular directories")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => directories.push(None),
            Err(e) => return Err(InstallError::Io(e)),
        }
    }
    repair_snapshot::sync_tree(&dir)?;
    let snapshot = Preimage {
        schema_version: 1,
        transaction_id: tx.transaction_id.clone(),
        root: tx.canonical_install_root.clone(),
        backend,
        directories,
    };
    crate::workflows::repair_service::atomic_write(
        &directory(tx).join("install-preimage.json"),
        &serde_json::to_vec(&snapshot).map_err(InstallError::StateWrite)?,
        0o600,
    )
}
fn load_preimage(
    root: &InstallRoot,
    tx: &TransactionFile,
    backend: ServiceManagerKind,
) -> Result<Preimage, InstallError> {
    let before: Preimage = serde_json::from_slice(
        &std::fs::read(directory(tx).join("install-preimage.json")).map_err(InstallError::Io)?,
    )
    .map_err(|_| failure("invalid install recovery snapshot"))?;
    if before.schema_version != 1
        || before.transaction_id != tx.transaction_id
        || before.root != root.canonical.to_string_lossy()
        || before.backend != backend
        || before.directories.len() != 3
    {
        return Err(failure("install recovery identity or backend mismatch"));
    }
    for (index, hash) in before.directories.iter().enumerate() {
        if let Some(hash) = hash
            && repair_snapshot::tree_digest(&directory(tx).join("before").join(index.to_string()))?
                != *hash
        {
            return Err(failure("install preimage corrupted"));
        }
    }
    Ok(before)
}

struct ValidatedRollback<'a> {
    before: Preimage,
    service: &'a crate::service::manager::ServiceBefore,
    origin: PathBuf,
    currently_active: bool,
}

fn validate_rollback_with<'a>(
    root: &InstallRoot,
    tx: &'a TransactionFile,
    manager: &dyn ServiceManager,
    router_process_live: &dyn Fn(&Path) -> Result<bool, InstallError>,
) -> Result<ValidatedRollback<'a>, InstallError> {
    let before = load_preimage(root, tx, manager.kind())?;
    let service = tx
        .systemd_before
        .as_ref()
        .ok_or_else(|| failure("install service snapshot missing"))?;
    match std::fs::symlink_metadata(root.canonical.join("current")) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target =
                std::fs::read_link(root.canonical.join("current")).map_err(InstallError::Io)?;
            if Some(target.as_path()) != tx.target_release.as_deref().map(Path::new) {
                return Err(failure("current changed outside the install transaction"));
            }
        }
        Ok(_) => return Err(failure("current is not an installation symlink")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(InstallError::Io(e)),
    }
    let origin = root.canonical.join("service/landscape-router.service");
    match service.registration.kind {
        crate::service::manager::RegistrationKind::Missing => {
            if service.registration.target.is_some() {
                return Err(failure(
                    "invalid install service snapshot: unexpected target on missing registration",
                ));
            }
            if service.active {
                return Err(failure(
                    "invalid install service snapshot: active service without registration",
                ));
            }
        }
        crate::service::manager::RegistrationKind::Symlink => {
            if service.registration.target.as_deref().map(Path::new) != Some(origin.as_path()) {
                return Err(failure(
                    "foreign Landscape service registration prevents install rollback",
                ));
            }
        }
    }
    let has_matching_registration = match manager
        .query_registration(ManagedService::LandscapeRouter)?
    {
        crate::service::manager::SystemRegistration::Missing => false,
        crate::service::manager::SystemRegistration::Symlink { target } if target == origin => true,
        _ => {
            return Err(failure(
                "foreign Landscape service registration prevents install rollback",
            ));
        }
    };
    let currently_active = manager.is_active(ManagedService::LandscapeRouter)?;
    if currently_active && !has_matching_registration {
        return Err(failure(
            "unexplained active Landscape service without matching registration prevents rollback",
        ));
    }
    let origin_exists = std::fs::symlink_metadata(&origin)
        .map(|meta| meta.file_type().is_file())
        .unwrap_or(false);
    let registration_missing_or_dangling = !has_matching_registration || !origin_exists;
    if registration_missing_or_dangling
        && (currently_active || router_process_live(&root.canonical)?)
    {
        return Err(failure(
            "live Landscape router process with missing or dangling registration prevents destructive rollback",
        ));
    }
    Ok(ValidatedRollback {
        before,
        service,
        origin,
        currently_active,
    })
}

/// Validate native schema-v12 install rollback ownership and preimage preconditions
/// before advancing the transaction journal to `Phase::RollingBack`.
pub(crate) fn validate_rollback_preconditions(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    if installation::load_state(root)?.is_some() {
        return Err(failure("committed installation prevents network rollback"));
    }
    if tx.phase == Phase::Preparing {
        return Ok(());
    }
    validate_rollback_with(root, tx, manager, &|canonical_root| {
        manager.has_live_router_process(canonical_root)
    })
    .map(|_| ())
}

pub(crate) fn recover(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    recover_with_liveness(root, tx, manager, &|canonical_root| {
        manager.has_live_router_process(canonical_root)
    })
}

fn recover_with_liveness(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
    router_process_live: &dyn Fn(&Path) -> Result<bool, InstallError>,
) -> Result<(), InstallError> {
    if let Some(state) = installation::load_state(root)? {
        if state.last_transaction_id.as_deref() == Some(&tx.transaction_id)
            && Some(&state.active_version) == tx.target_version.as_ref()
            && state.service.manager == manager.kind()
        {
            return transaction::mark_phase(root, tx, Phase::Committed);
        }
        return Err(failure("another committed installation prevents rollback"));
    }
    if tx.phase == Phase::Preparing {
        return crate::workflows::switch::cleanup_preparing(root, tx);
    }
    let ValidatedRollback {
        before,
        service,
        origin,
        currently_active,
    } = validate_rollback_with(root, tx, manager, router_process_live)?;
    transaction::mark_phase(root, tx, Phase::RollingBack)?;
    if currently_active {
        manager.stop_and_wait(ManagedService::LandscapeRouter, &|| {
            manager
                .is_active(ManagedService::LandscapeRouter)
                .is_ok_and(|active| !active)
        })?;
    }
    if router_process_live(&root.canonical)? {
        return Err(failure(
            "live Landscape router process prevents destructive install rollback",
        ));
    }
    let unregister_before_cleanup = service.registration.kind
        == crate::service::manager::RegistrationKind::Missing
        && !service.active;
    if unregister_before_cleanup {
        manager.restore_before(ManagedService::LandscapeRouter, service, &origin)?;
    }
    remove(&root.canonical.join("current"))?;
    for (index, name) in targets(tx)?.iter().enumerate() {
        let target = root.canonical.join(name);
        remove(&target)?;
        if before.directories[index].is_some() {
            copy_tree(
                &directory(tx).join("before").join(index.to_string()),
                &target,
            )?;
            repair_snapshot::sync_tree(&target)?;
        }
    }
    if !unregister_before_cleanup {
        manager.restore_before(ManagedService::LandscapeRouter, service, &origin)?;
    }
    if let Some(path) = &tx.resolv_conf_backup {
        resolv::restore(manager.resolv_conf(), &layout::territory_relative(path))?;
    }
    if let Some(network) = &tx.network_takeover {
        crate::network::takeover::cleanup_failed_takeover(root, network, manager)?;
        remove(&layout::territory_relative(&network.pending_state))?;
    }
    remove(
        &root
            .canonical
            .join("releases")
            .join(format!(".native-install-{}.tmp", tx.transaction_id)),
    )?;
    std::fs::File::open(&root.canonical)
        .and_then(|f| f.sync_all())
        .map_err(InstallError::Io)?;
    transaction::mark_phase(root, tx, Phase::RolledBack)
}

pub(crate) fn ensure_clean_first_install_service(
    manager: &dyn ServiceManager,
) -> Result<crate::service::manager::ServiceBefore, InstallError> {
    if !matches!(
        manager.query_registration(ManagedService::LandscapeRouter)?,
        crate::service::manager::SystemRegistration::Missing
    ) {
        return Err(failure(
            "existing Landscape service registration prevents first install",
        ));
    }
    let captured = capture_before(manager, ManagedService::LandscapeRouter)?;
    if captured.registration.kind != crate::service::manager::RegistrationKind::Missing
        || captured.enabled
        || captured.active
    {
        return Err(failure(
            "existing Landscape service state prevents first install",
        ));
    }
    if let Some(raw_links) = manager.startup_links(ManagedService::LandscapeRouter)? {
        let links: Vec<(PathBuf, PathBuf)> = serde_json::from_str(&raw_links)
            .map_err(|err| failure(&format!("invalid startup links snapshot: {err}")))?;
        if !links.is_empty() {
            return Err(failure(
                "existing Landscape service startup links prevent first install",
            ));
        }
    }
    Ok(captured)
}

pub(crate) async fn run_operation(
    runtime: &InstallRuntime,
    record: &Record,
) -> Result<u8, InstallError> {
    control::step(Step::CheckingInstallation);
    let (admin, network) = if let Some(request) = &record.bootstrap {
        (None, Some(&request.network))
    } else if let Some(a) = &record.custom {
        (
            Some(
                a.admin_user
                    .as_ref()
                    .ok_or_else(|| failure("missing administrator"))?,
            ),
            a.network.as_ref(),
        )
    } else {
        let args = record
            .install
            .as_ref()
            .ok_or_else(|| failure("missing install parameters"))?;
        (Some(&args.admin_user), args.network.as_ref())
    };
    let root = crate::deployment::root::normalize_install_root(Path::new(&record.install_root))?;
    if root.canonical.to_string_lossy() != record.install_root {
        return Err(failure("install root changed since submission"));
    }
    if record.bootstrap.is_some() {
        crate::workflows::bootstrap::validate_root(&root)?;
    } else {
        validate_root(&root)?;
    }
    let manager = runtime.service_manager.as_ref();
    require_manager(manager)?;
    ensure_clean_first_install_service(manager)?;
    crate::commands::manage::check_host_conflicts(
        crate::deployment::plan::StatePresence::FirstInstall,
        &root.canonical,
        &None,
        runtime,
        false,
        network.is_some(),
    )?;
    run_preflight(&root.canonical, None, false, runtime, network.is_some())?;
    if let Some(network) = network {
        crate::network::takeover::preflight(runtime)?;
        crate::network::takeover::verify_interfaces(network, runtime)?;
        ensure_network_takeover_data_empty(&root)?;
    }
    let credentials = if let Some(admin) = admin {
        Some(Credentials {
            admin_user: admin.clone(),
            password: crate::daemon_operations::reinit::take_password(record, runtime.managed_uid)?,
        })
    } else {
        None
    };
    control::step(Step::ResolvingVersion);
    let architecture = Architecture::host().ok_or_else(|| failure("unsupported architecture"))?;
    let (input, provider) = if let Some(request) = &record.bootstrap {
        let backup = crate::workflows::bootstrap::Backup::open(&request.source, Some(request))?;
        (ReleaseInput::Backup(Box::new(backup)), None)
    } else if record.custom.is_some() {
        (ReleaseInput::custom(record)?, None)
    } else {
        let args = record.install.as_ref().unwrap();
        let source = args.repository.clone().resolve()?;
        let provider = crate::release::repository::provider_for(source.kind, &source.location)?;
        let release = match TargetVersion::parse(&args.target)? {
            TargetVersion::Latest => provider
                .latest(architecture)
                .await?
                .ok_or(InstallError::NoStableVersion)?,
            TargetVersion::Version(version) => provider.release(&version, architecture).await?,
        };
        control::resolved_version(&release.version.to_string())?;
        (
            ReleaseInput::Repository(Box::new(release), false),
            Some(provider),
        )
    };
    let version = input.version()?;
    if !matches!(input, ReleaseInput::Backup(_)) {
        crate::network::config_cli::require_install_version(&version)?;
    }
    let mut tx = TransactionFile::new_install(&root, &version)?;
    tx.select_protocol(Protocol::Install);
    control::associate(&tx)?;
    transaction::begin(&root, &tx)?;
    std::fs::create_dir_all(directory(&tx)).map_err(InstallError::Io)?;
    std::fs::set_permissions(directory(&tx), std::fs::Permissions::from_mode(0o700))
        .map_err(InstallError::Io)?;
    let result: Result<bool, InstallError> = async {
        let identity = provider.as_ref().map(|p| (p.kind(), p.location()));
        let prepared = input.stage(&root, &tx, true, identity).await?;
        let built = prepared.built;
        control::phase(Stage::Preparing)?;
        control::step(Step::SavingRecovery);
        snapshot(&root, &tx, manager.kind())?;
        tx.systemd_before = Some(ensure_clean_first_install_service(manager)?);
        let backup = format!("backups/{}/host/resolv.conf", tx.transaction_id);
        resolv::backup(manager.resolv_conf(), &layout::territory_relative(&backup))?;
        tx.resolv_conf_backup = Some(backup);
        if let Some(network) = network {
            let scoped = record
                .install
                .as_ref()
                .and_then(|args| args.interface_manager)
                .map(|manager| {
                    crate::network::interfaces::capture(
                        runtime,
                        network,
                        &tx.transaction_id,
                        manager,
                    )
                })
                .transpose()?;
            let takeover = crate::network::takeover::prepare_scoped(
                &tx.transaction_id,
                network,
                runtime,
                scoped,
            )?;
            if takeover.interface_lease.is_some() {
                tx.select_protocol(Protocol::InterfaceInstall);
            }
            tx.network_takeover = Some(takeover);
        }
        transaction::persist(&root, &tx)?;
        transaction::mark_phase(&root, &tx, Phase::Prepared)?;
        let staged = directory(&tx).join("target");
        let staged_root = InstallRoot {
            canonical: staged.clone(),
            install_root: staged,
        };
        control::step(Step::WritingConfiguration);
        let init = if let ReleaseInput::Backup(backup) = &input {
            backup.init.clone()
        } else {
            let credentials = credentials
                .as_ref()
                .ok_or_else(|| failure("missing install credentials"))?;
            build_init_config(&staged_root, &version, credentials, network).await?
        };
        let source = staged_root
            .canonical
            .join(tx.target_release.as_ref().unwrap());
        let target = root.canonical.join(tx.target_release.as_ref().unwrap());
        let temp = root
            .canonical
            .join("releases")
            .join(format!(".native-install-{}.tmp", tx.transaction_id));
        control::step(Step::PublishingRelease);
        #[cfg(feature = "test-support")]
        control::checkpoint("install-before-publish")?;
        copy_tree(&source, &temp)?;
        repair_snapshot::sync_tree(&temp)?;
        remove(&target)?;
        std::fs::rename(&temp, &target).map_err(InstallError::Io)?;
        #[cfg(feature = "test-support")]
        control::checkpoint("install-published")?;
        write_init_config(&root, &init)?;
        if let ReleaseInput::Backup(backup) = &input {
            backup.copy_geo(&root)?;
        }
        let unit_sha = write_unit_origin(
            &root,
            manager,
            ManagedService::LandscapeRouter,
            &manager.render_definition(ManagedService::LandscapeRouter, &root.canonical)?,
        )?;
        if let Some(network) = &mut tx.network_takeover {
            if record.bootstrap.is_some() {
                crate::network::takeover::verify_interfaces(&network.plan, runtime)?;
            }
            crate::network::takeover::arm_recovery(&root, network, runtime)?;
            if let Some(lease) = &mut network.interface_lease {
                lease.stage = crate::network::interfaces::Stage::Applying;
            }
            transaction::mark_phase(&root, &tx, Phase::Stopping)?;
            let network = tx.network_takeover.as_ref().unwrap();
            control::phase(Stage::Stopping)?;
            control::step(Step::TakingOverNetwork);
            crate::network::takeover::stop_host_services(network, manager)?;
            if network.interface_lease.is_none() {
                crate::network::takeover::clear_selected_lan_addresses(
                    &network.plan,
                    &runtime.ip_command,
                )?;
            }
            if let Some(lease) = tx
                .network_takeover
                .as_mut()
                .and_then(|n| n.interface_lease.as_mut())
            {
                lease.stage = crate::network::interfaces::Stage::Acquired;
            }
        }
        transaction::mark_phase(&root, &tx, Phase::Activating)?;
        control::phase(Stage::Activating)?;
        control::step(Step::ActivatingRelease);
        activate_current(&root, &version)?;
        #[cfg(feature = "test-support")]
        control::checkpoint("install-activated")?;
        control::step(Step::RegisteringService);
        manager.register(
            ManagedService::LandscapeRouter,
            &root.canonical.join("service/landscape-router.service"),
        )?;
        manager.enable(ManagedService::LandscapeRouter)?;
        control::step(Step::StartingService);
        #[cfg(feature = "test-support")]
        control::checkpoint("install-before-start")?;
        manager.start(ManagedService::LandscapeRouter)?;
        transaction::mark_phase(&root, &tx, Phase::Verifying)?;
        control::phase(Stage::Verifying)?;
        let expected_pid = manager.main_pid(ManagedService::LandscapeRouter)?;
        if expected_pid == 0 {
            return Err(failure("installation did not start Landscape"));
        }
        let health = runtime.health_options()?;
        let data = root.canonical.join("data");
        let options = health::StartupOptions {
            ports: &health.ports,
            expected_pid,
            docs: &health.docs,
            unit_state: Some(&|| manager.active_state(ManagedService::LandscapeRouter).ok()),
            init_required: true,
            data_dir: &data,
            startup_timeout: health.startup_timeout,
            stable_duration: health.stable_duration,
        };
        control::step(Step::WaitingForHealth);
        health::wait_for_startup(&options).await?;
        control::step(Step::ObservingStability);
        health::observe_stable(&options).await?;
        let activation = UnitActivation {
            unit_sha: unit_sha.clone(),
            initialization: InitializationState {
                status: InitStatus::Complete,
                lock_present: true,
                initialized_at: Some(Utc::now()),
            },
            service: ServiceState {
                manager: manager.kind(),
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: Some(unit_sha),
            },
        };
        let mut installed = build_state(
            &root,
            &version,
            prepared.archive,
            architecture,
            &built,
            &activation,
        );
        if let Some(provider) = &provider {
            installed.assets.webserver.official_verification = Some(
                crate::deployment::legality::verification_for_deployed_release(
                    provider,
                    &built.webserver_sha256,
                    built.decompressed_verified,
                ),
            );
        }
        input
            .verify_custom(&mut installed, &runtime.export_base_url, &|| {
                crate::backup::export::read_api_token(
                    &data.join("landscape_api_token"),
                    runtime.managed_uid,
                )
            })
            .await?;
        installed.last_transaction_id = Some(tx.transaction_id.clone());
        if let Some(network) = &mut tx.network_takeover {
            if let Some(lease) = &network.interface_lease {
                lease.verify(manager)?;
            }
            control::step(Step::SavingPendingState);
            crate::network::takeover::write_pending_state(&root, network, &installed)?;
            crate::network::takeover::refresh_confirmation_deadline(network, runtime)?;
            transaction::mark_phase(&root, &tx, Phase::AwaitingNetworkConfirmation)?;
            #[cfg(feature = "test-support")]
            control::checkpoint("install-awaiting")?;
            Ok(true)
        } else {
            control::step(Step::Committing);
            installation::write_state(&root, &installed)?;
            #[cfg(feature = "test-support")]
            control::checkpoint("install-state-written")?;
            transaction::mark_phase(&root, &tx, Phase::Committed)?;
            Ok(false)
        }
    }
    .await;
    match result {
        Ok(pending) => {
            let key = if pending {
                crate::keys::INSTALL_NATIVE_AWAITING
            } else {
                crate::keys::INSTALL_NATIVE_COMPLETE
            };
            control::message(&crate::tr!(key, version = version))?;
            Ok(0)
        }
        Err(error) => {
            let stored = transaction::find_unfinished(&root)?;
            if let Some(tx) = stored {
                control::step(Step::Restoring);
                let activated = matches!(tx.phase, Phase::Activating | Phase::Verifying);
                if let Err(e) = recover(&root, &tx, manager) {
                    control::message(&e.to_string())?;
                    return Ok(6);
                }
                if activated && record.custom.is_some() {
                    control::message(&error.to_string())?;
                    return Ok(5);
                }
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_preimages_preserve_cached_files_and_modes_and_reject_corruption() {
        let temp =
            std::env::temp_dir().join(format!("lkit-install-preimage-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&temp.join("territory"));
        let root =
            crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
        let data = root.canonical.join("data/private");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(data.join("marker"), b"original").unwrap();
        let mut tx = TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
        tx.schema_version = 12;
        let cache = root.canonical.join("releases/1.0.0");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("static.zip"), b"cached").unwrap();
        snapshot(&root, &tx, ServiceManagerKind::Openrc).unwrap();
        let before = load_preimage(&root, &tx, ServiceManagerKind::Openrc).unwrap();
        assert!(before.directories[0].is_some());
        assert!(before.directories[1].is_none());
        assert!(before.directories[2].is_some());
        assert_eq!(
            std::fs::metadata(directory(&tx).join("before/0/private"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(load_preimage(&root, &tx, ServiceManagerKind::Systemd).is_err());
        std::fs::write(directory(&tx).join("before/2/static.zip"), b"corrupted").unwrap();
        assert!(load_preimage(&root, &tx, ServiceManagerKind::Openrc).is_err());
        assert_eq!(std::fs::read(cache.join("static.zip")).unwrap(), b"cached");
        std::fs::remove_dir_all(temp).unwrap();
    }
    #[test]
    fn root_with_current_is_never_treated_as_a_clean_installation() {
        let temp = std::env::temp_dir().join(format!("lkit-install-root-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&temp.join("territory"));
        let root =
            crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
        assert!(validate_root(&root).is_ok());
        std::fs::create_dir_all(&root.canonical).unwrap();
        std::os::unix::fs::symlink("releases/missing", root.canonical.join("current")).unwrap();
        assert!(validate_root(&root).is_err());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn first_install_recover_cleans_init_registration_and_restores_host_state() {
        use crate::deployment::transaction::NetworkTakeoverTransaction;
        use crate::network::config::{Ipv4Cidr, NetworkMode, NetworkPlan, SelectedInterface};
        use crate::service::host_network::TestInitManager;
        use crate::service::manager::SystemRegistration;
        use std::str::FromStr;

        for kind in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            let openrc = kind == ServiceManagerKind::Openrc;
            let temp = std::env::temp_dir().join(format!(
                "lkit-install-init-recover-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&temp.join("territory"));
            let root =
                crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
            let etc = temp.join("etc");
            let init = etc.join("init.d");
            std::fs::create_dir_all(&init).unwrap();

            let resolv_conf = etc.join("resolv.conf");
            std::fs::write(&resolv_conf, b"nameserver 192.0.2.53\n").unwrap();

            std::fs::write(init.join("networking"), b"fake-host-networking-script\n").unwrap();
            let host_link = if openrc {
                let dir = etc.join("runlevels/default");
                std::fs::create_dir_all(&dir).unwrap();
                let link = dir.join("networking");
                std::os::unix::fs::symlink("../../init.d/networking", &link).unwrap();
                link
            } else {
                let dir = etc.join("rc2.d");
                std::fs::create_dir_all(&dir).unwrap();
                let link = dir.join("S12networking");
                std::os::unix::fs::symlink("../init.d/networking", &link).unwrap();
                link
            };

            let manager = TestInitManager::new(kind, &etc);
            manager.set_host_active("networking", true);

            let version = semver::Version::new(1, 0, 0);
            let mut tx = TransactionFile::new_install(&root, &version).unwrap();
            tx.schema_version = 12;
            transaction::begin(&root, &tx).unwrap();
            std::fs::create_dir_all(directory(&tx)).unwrap();

            snapshot(&root, &tx, manager.kind()).unwrap();
            tx.systemd_before = Some(ensure_clean_first_install_service(&manager).unwrap());
            let backup = format!("backups/{}/host/resolv.conf", tx.transaction_id);
            resolv::backup(manager.resolv_conf(), &layout::territory_relative(&backup)).unwrap();
            tx.resolv_conf_backup = Some(backup);

            let host_services = crate::service::host_network::inspect_all(&manager).unwrap();
            let pending_state = format!(
                "transactions/{}/pending-install-state.json",
                tx.transaction_id
            );
            tx.network_takeover = Some(NetworkTakeoverTransaction {
                boot_id: Some("11111111-1111-4111-8111-111111111111".into()),
                plan: NetworkPlan {
                    mode: NetworkMode::WanOnly {
                        wan: "eth0".into(),
                        address: Ipv4Cidr::from_str("198.51.100.10/24").unwrap(),
                        gateway: "198.51.100.1".parse().unwrap(),
                    },
                    selected_macs: vec![SelectedInterface {
                        name: "eth0".into(),
                        mac: "52:54:00:00:00:01".into(),
                    }],
                },
                host_services,
                network_manager: Some(Vec::new()),
                management_bridge_was_absent: false,
                interface_lease: None,
                preserve_startup_links: true,
                confirmation_deadline: Utc::now() + chrono::Duration::minutes(3),
                rollback_service: format!("lkit-network-{}-rollback.service", tx.transaction_id),
                rollback_timer: format!("lkit-network-{}-rollback.timer", tx.transaction_id),
                boot_rollback_service: format!(
                    "lkit-network-{}-boot-rollback.service",
                    tx.transaction_id
                ),
                recovery_binary: "service/lkit-network-recovery".into(),
                pending_state: pending_state.clone(),
            });
            transaction::persist(&root, &tx).unwrap();
            transaction::mark_phase(&root, &tx, Phase::Prepared).unwrap();

            let release_dir = root.canonical.join("releases/1.0.0");
            std::fs::create_dir_all(&release_dir).unwrap();
            std::fs::write(release_dir.join("landscape-webserver"), b"binary").unwrap();
            std::fs::create_dir_all(root.canonical.join("data")).unwrap();
            std::fs::write(root.canonical.join("data/landscape_init.toml"), b"init").unwrap();
            let definition = manager
                .render_definition(ManagedService::LandscapeRouter, &root.canonical)
                .unwrap();
            write_unit_origin(
                &root,
                &manager,
                ManagedService::LandscapeRouter,
                &definition,
            )
            .unwrap();

            crate::network::takeover::stop_host_services(
                tx.network_takeover.as_ref().unwrap(),
                &manager,
            )
            .unwrap();
            assert!(!manager.is_host_active("networking"));
            assert!(std::fs::symlink_metadata(&host_link).is_err());

            transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            tx.phase = Phase::Activating;
            activate_current(&root, &version).unwrap();
            let origin = root.canonical.join("service/landscape-router.service");
            manager
                .register(ManagedService::LandscapeRouter, &origin)
                .unwrap();
            manager.enable(ManagedService::LandscapeRouter).unwrap();
            manager.start(ManagedService::LandscapeRouter).unwrap();
            assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            std::fs::write(&resolv_conf, b"nameserver 127.0.0.1\n").unwrap();
            std::fs::write(layout::territory_relative(&pending_state), b"{}").unwrap();

            let managed_links = if openrc {
                vec![etc.join("runlevels/default/landscape-router.service")]
            } else {
                vec![
                    etc.join("rc2.d/S20landscape-router.service"),
                    etc.join("rc0.d/K80landscape-router.service"),
                ]
            };
            assert!(
                managed_links
                    .iter()
                    .all(|link| std::fs::symlink_metadata(link).is_ok())
            );

            // A foreign startup link conflict must fail before deleting current/service/data.
            let conflict_link = if openrc {
                let dir = etc.join("runlevels/boot");
                std::fs::create_dir_all(&dir).unwrap();
                let link = dir.join("landscape-router.service");
                std::os::unix::fs::symlink("../../init.d/networking", &link).unwrap();
                link
            } else {
                let dir = etc.join("rc3.d");
                std::fs::create_dir_all(&dir).unwrap();
                let link = dir.join("S99landscape-router.service");
                std::os::unix::fs::symlink("../init.d/networking", &link).unwrap();
                link
            };
            assert!(recover(&root, &tx, &manager).is_err());
            assert!(origin.is_file());
            assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
            assert!(root.canonical.join("data/landscape_init.toml").is_file());
            std::fs::remove_file(&conflict_link).unwrap();

            // Retry after partial failure recovers cleanly, unregisters before removing origin,
            // and restores resolv.conf + host network service links and running state.
            recover(&root, &tx, &manager).unwrap();

            assert_eq!(
                manager
                    .query_registration(ManagedService::LandscapeRouter)
                    .unwrap(),
                SystemRegistration::Missing
            );
            assert!(std::fs::symlink_metadata(init.join("landscape-router.service")).is_err());
            assert!(
                managed_links
                    .iter()
                    .all(|link| std::fs::symlink_metadata(link).is_err())
            );
            assert!(!manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
            assert!(!manager.is_active(ManagedService::LandscapeRouter).unwrap());
            assert!(!root.canonical.join("service").exists());
            assert!(!root.canonical.join("data").exists());
            assert!(!root.canonical.join("releases/1.0.0").exists());
            assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_err());
            assert_eq!(
                std::fs::read(&resolv_conf).unwrap(),
                b"nameserver 192.0.2.53\n"
            );
            assert!(manager.is_host_active("networking"));
            assert!(std::fs::symlink_metadata(&host_link).is_ok());
            assert!(!layout::territory_relative(&pending_state).exists());
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            let persisted: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    layout::territory_transactions_dir()
                        .join(format!("{}.json", tx.transaction_id)),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(persisted["phase"], "rolled_back");

            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[test]
    fn first_install_recover_rejects_foreign_registration_or_unexplained_active_service_before_mutation()
     {
        use crate::service::host_network::TestInitManager;

        for kind in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            let temp = std::env::temp_dir()
                .join(format!("lkit-install-foreign-reg-{}", uuid::Uuid::now_v7()));
            let _guard = layout::test_territory(&temp.join("territory"));
            let root =
                crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
            let etc = temp.join("etc");
            let init = etc.join("init.d");
            std::fs::create_dir_all(&init).unwrap();

            let manager = TestInitManager::new(kind, &etc);
            let version = semver::Version::new(1, 0, 0);
            let mut tx = TransactionFile::new_install(&root, &version).unwrap();
            tx.schema_version = 12;
            transaction::begin(&root, &tx).unwrap();
            std::fs::create_dir_all(directory(&tx)).unwrap();
            snapshot(&root, &tx, manager.kind()).unwrap();
            tx.systemd_before = Some(ensure_clean_first_install_service(&manager).unwrap());
            transaction::persist(&root, &tx).unwrap();
            transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            tx.phase = Phase::Activating;

            std::fs::create_dir_all(root.canonical.join("releases/1.0.0")).unwrap();
            std::fs::create_dir_all(root.canonical.join("service")).unwrap();
            std::fs::write(
                root.canonical.join("service/landscape-router.service"),
                b"managed-script",
            )
            .unwrap();
            activate_current(&root, &version).unwrap();

            // 1. Foreign regular-file registration while service reports active:
            // must reject BEFORE stopping the foreign service or mutating phase/files.
            let reg_path = init.join("landscape-router.service");
            std::fs::write(&reg_path, b"foreign-regular-file").unwrap();
            manager.set_managed_active(ManagedService::LandscapeRouter, true);
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("foreign Landscape service registration"),
                "unexpected error: {err}"
            );
            assert!(
                manager.is_active(ManagedService::LandscapeRouter).unwrap(),
                "foreign service must not be stopped"
            );
            assert!(manager.lifecycle_calls().is_empty());
            assert_eq!(
                transaction::find_unfinished(&root).unwrap().unwrap().phase,
                Phase::Activating
            );
            assert!(
                root.canonical
                    .join("service/landscape-router.service")
                    .is_file()
            );

            // 2. Foreign symlink registration pointing to another script while active:
            // must also reject BEFORE stopping or mutating phase/files.
            std::fs::remove_file(&reg_path).unwrap();
            let foreign_origin = temp.join("foreign/router.service");
            std::fs::create_dir_all(foreign_origin.parent().unwrap()).unwrap();
            std::fs::write(&foreign_origin, b"foreign-symlink-target").unwrap();
            std::os::unix::fs::symlink(&foreign_origin, &reg_path).unwrap();
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("foreign Landscape service registration"),
                "unexpected error: {err}"
            );
            assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            assert!(manager.lifecycle_calls().is_empty());
            std::fs::remove_file(&reg_path).unwrap();

            // 3. Missing registration with unexplained active service:
            // must reject BEFORE stopping or mutating phase/files.
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("unexplained active Landscape service"),
                "unexpected error: {err}"
            );
            assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            assert!(manager.lifecycle_calls().is_empty());

            // Once unexplained active state clears, rollback completes cleanly.
            manager.set_managed_active(ManagedService::LandscapeRouter, false);
            recover(&root, &tx, &manager).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());

            // 4. Historical snapshot AND live registration both pointing to a foreign service target:
            // must ALSO reject BEFORE stopping the foreign service or mutating phase/files.
            manager.set_managed_active(ManagedService::LandscapeRouter, true);
            let foreign_origin = temp.join("foreign/historical-router.service");
            std::fs::create_dir_all(foreign_origin.parent().unwrap()).unwrap();
            std::fs::write(&foreign_origin, b"foreign-historical").unwrap();
            std::os::unix::fs::symlink(&foreign_origin, &reg_path).unwrap();

            let mut tx_hist = TransactionFile::new_install(&root, &version).unwrap();
            tx_hist.schema_version = 12;
            transaction::begin(&root, &tx_hist).unwrap();
            std::fs::create_dir_all(directory(&tx_hist)).unwrap();
            snapshot(&root, &tx_hist, manager.kind()).unwrap();
            tx_hist.systemd_before = Some(crate::service::manager::ServiceBefore {
                registration: crate::service::manager::Registration {
                    kind: crate::service::manager::RegistrationKind::Symlink,
                    target: Some(foreign_origin.display().to_string()),
                },
                enabled: true,
                active: true,
                systemd_links: None,
            });
            transaction::persist(&root, &tx_hist).unwrap();
            transaction::mark_phase(&root, &tx_hist, Phase::Activating).unwrap();
            tx_hist.phase = Phase::Activating;

            let err = recover(&root, &tx_hist, &manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("foreign Landscape service registration"),
                "unexpected error: {err}"
            );
            assert!(
                manager.is_active(ManagedService::LandscapeRouter).unwrap(),
                "historical foreign service must not be stopped"
            );
            assert!(manager.lifecycle_calls().is_empty());
            assert_eq!(
                transaction::find_unfinished(&root).unwrap().unwrap().phase,
                Phase::Activating
            );

            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[test]
    fn openrc_missing_or_dangling_registration_with_live_router_process_refuses_destructive_cleanup()
     {
        use crate::service::host_network::TestInitManager;

        let temp = std::env::temp_dir().join(format!(
            "lkit-openrc-live-router-guard-{}",
            uuid::Uuid::now_v7()
        ));
        let _guard = layout::test_territory(&temp.join("territory"));
        let root =
            crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
        let etc = temp.join("etc");
        let init = etc.join("init.d");
        std::fs::create_dir_all(&init).unwrap();

        let manager = TestInitManager::new(ServiceManagerKind::Openrc, &etc);
        let version = semver::Version::new(1, 0, 0);
        let mut tx = TransactionFile::new_install(&root, &version).unwrap();
        tx.schema_version = 12;
        transaction::begin(&root, &tx).unwrap();
        std::fs::create_dir_all(directory(&tx)).unwrap();
        snapshot(&root, &tx, manager.kind()).unwrap();
        tx.systemd_before = Some(ensure_clean_first_install_service(&manager).unwrap());
        transaction::persist(&root, &tx).unwrap();
        transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
        tx.phase = Phase::Activating;

        std::fs::create_dir_all(root.canonical.join("releases/1.0.0")).unwrap();
        std::fs::write(
            root.canonical.join("releases/1.0.0/landscape-webserver"),
            b"bin",
        )
        .unwrap();
        std::fs::create_dir_all(root.canonical.join("data")).unwrap();
        std::fs::write(root.canonical.join("data/landscape_init.toml"), b"init").unwrap();
        activate_current(&root, &version).unwrap();

        let origin = root.canonical.join("service/landscape-router.service");

        // OpenRC reports `is_active == false` when registration is missing or dangling,
        // while the independent router process liveness probe sees the running router.
        manager.set_managed_active(ManagedService::LandscapeRouter, false);
        manager.set_live_router_process(&root.canonical, true);

        // Case 1: Registration Missing + live router process -> refuses cleanup before phase/file mutation.
        let err = recover(&root, &tx, &manager).unwrap_err();
        assert!(
            err.to_string().contains("live Landscape router process"),
            "unexpected error: {err}"
        );
        assert_eq!(
            transaction::find_unfinished(&root).unwrap().unwrap().phase,
            Phase::Activating
        );
        assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
        assert!(root.canonical.join("data/landscape_init.toml").is_file());
        assert!(
            root.canonical
                .join("releases/1.0.0/landscape-webserver")
                .is_file()
        );

        // Case 2: Dangling registration (`/etc/init.d/landscape-router.service -> origin`, `origin` missing)
        // + live router process -> refuses cleanup without unlinking registration or deleting directories.
        let reg_path = init.join("landscape-router.service");
        std::os::unix::fs::symlink(&origin, &reg_path).unwrap();
        assert!(!origin.exists());
        let err = recover(&root, &tx, &manager).unwrap_err();
        assert!(
            err.to_string().contains("live Landscape router process"),
            "unexpected error: {err}"
        );
        assert!(std::fs::symlink_metadata(&reg_path).is_ok());
        assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
        assert!(root.canonical.join("data/landscape_init.toml").is_file());

        // Once the live router process has exited, rollback cleans up the dangling registration and directories.
        manager.set_live_router_process(&root.canonical, false);
        recover(&root, &tx, &manager).unwrap();
        assert!(std::fs::symlink_metadata(&reg_path).is_err());
        assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_err());
        assert!(!root.canonical.join("data").exists());
        assert!(transaction::find_unfinished(&root).unwrap().is_none());

        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn systemd_and_sysvinit_missing_or_dangling_registration_with_live_router_refuse_rollback_before_phase_change()
     {
        use crate::service::host_network::TestInitManager;
        use crate::service::manager::{
            Availability, Registration, RegistrationKind, ServiceBefore, SystemRegistration,
        };
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Systemd with missing or dangling registration and an independently live router process
        // must refuse destructive directory cleanup before advancing transaction phase.
        struct FakeSystemdManager {
            resolv: PathBuf,
            registration: Mutex<SystemRegistration>,
            live_router: AtomicBool,
        }
        impl ServiceManager for FakeSystemdManager {
            fn kind(&self) -> ServiceManagerKind {
                ServiceManagerKind::Systemd
            }
            fn probe(&self) -> Availability {
                Availability::Available {
                    version: "255".into(),
                }
            }
            fn service_name(&self, _: ManagedService) -> &str {
                "landscape-router.service"
            }
            fn render_definition(
                &self,
                _: ManagedService,
                _: &Path,
            ) -> Result<String, InstallError> {
                Ok(String::new())
            }
            fn validate_definition(
                &self,
                _: ManagedService,
                _: &str,
                _: &Path,
            ) -> Result<(), InstallError> {
                Ok(())
            }
            fn query_registration(
                &self,
                _: ManagedService,
            ) -> Result<SystemRegistration, InstallError> {
                Ok(self.registration.lock().unwrap().clone())
            }
            fn register(&self, _: ManagedService, origin: &Path) -> Result<(), InstallError> {
                *self.registration.lock().unwrap() = SystemRegistration::Symlink {
                    target: origin.to_path_buf(),
                };
                Ok(())
            }
            fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
                *self.registration.lock().unwrap() = SystemRegistration::Missing;
                Ok(())
            }
            fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(false)
            }
            fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(false)
            }
            fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
                Ok("inactive".into())
            }
            fn start(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
                Ok(0)
            }
            fn has_live_router_process(&self, _: &Path) -> Result<bool, InstallError> {
                Ok(self.live_router.load(Ordering::SeqCst))
            }
            fn restore_registration(
                &self,
                service: ManagedService,
                _: &ServiceBefore,
                origin: &Path,
            ) -> Result<(), InstallError> {
                self.unregister(service, origin)
            }
            fn resolv_conf(&self) -> &Path {
                &self.resolv
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        {
            let temp = std::env::temp_dir().join(format!(
                "lkit-systemd-live-router-guard-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&temp.join("territory"));
            let root =
                crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
            let version = semver::Version::new(1, 0, 0);
            let mut tx = TransactionFile::new_install(&root, &version).unwrap();
            tx.schema_version = 12;
            transaction::begin(&root, &tx).unwrap();
            std::fs::create_dir_all(directory(&tx)).unwrap();
            snapshot(&root, &tx, ServiceManagerKind::Systemd).unwrap();
            tx.systemd_before = Some(ServiceBefore {
                registration: Registration {
                    kind: RegistrationKind::Missing,
                    target: None,
                },
                enabled: false,
                active: false,
                systemd_links: None,
            });
            transaction::persist(&root, &tx).unwrap();
            transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            tx.phase = Phase::Activating;

            std::fs::create_dir_all(root.canonical.join("releases/1.0.0")).unwrap();
            std::fs::write(
                root.canonical.join("releases/1.0.0/landscape-webserver"),
                b"bin",
            )
            .unwrap();
            std::fs::create_dir_all(root.canonical.join("data")).unwrap();
            std::fs::write(root.canonical.join("data/landscape_init.toml"), b"init").unwrap();
            activate_current(&root, &version).unwrap();
            let origin = root.canonical.join("service/landscape-router.service");

            let manager = FakeSystemdManager {
                resolv: temp.join("resolv.conf"),
                registration: Mutex::new(SystemRegistration::Missing),
                live_router: AtomicBool::new(true),
            };

            // Missing registration + live router process -> refused!
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(err.to_string().contains("live Landscape router process"));
            assert_eq!(
                transaction::find_unfinished(&root).unwrap().unwrap().phase,
                Phase::Activating
            );
            assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
            assert!(root.canonical.join("data/landscape_init.toml").is_file());

            // Dangling registration (origin missing) + live router process -> refused!
            *manager.registration.lock().unwrap() = SystemRegistration::Symlink {
                target: origin.clone(),
            };
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(err.to_string().contains("live Landscape router process"));
            assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
            assert!(root.canonical.join("data/landscape_init.toml").is_file());

            // Once the live router process stops, cleanup completes cleanly.
            manager.live_router.store(false, Ordering::SeqCst);
            recover(&root, &tx, &manager).unwrap();
            assert!(!root.canonical.join("data").exists());
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            std::fs::remove_dir_all(temp).unwrap();
        }

        // 2. SysVinit with dangling registration (origin file missing) AND `currently_active == true`
        // must be rejected by `validate_rollback_preconditions` and `recover` BEFORE advancing phase
        // or calling `stop()`.
        {
            let temp = std::env::temp_dir().join(format!(
                "lkit-sysvinit-dangling-active-guard-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&temp.join("territory"));
            let root =
                crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
            let etc = temp.join("etc");
            let init = etc.join("init.d");
            std::fs::create_dir_all(&init).unwrap();

            let manager = TestInitManager::new(ServiceManagerKind::Sysvinit, &etc);
            let version = semver::Version::new(1, 0, 0);
            let mut tx = TransactionFile::new_install(&root, &version).unwrap();
            tx.schema_version = 12;
            transaction::begin(&root, &tx).unwrap();
            std::fs::create_dir_all(directory(&tx)).unwrap();
            snapshot(&root, &tx, ServiceManagerKind::Sysvinit).unwrap();
            tx.systemd_before = Some(ensure_clean_first_install_service(&manager).unwrap());
            transaction::persist(&root, &tx).unwrap();
            transaction::mark_phase(&root, &tx, Phase::AwaitingNetworkConfirmation).unwrap();
            tx.phase = Phase::AwaitingNetworkConfirmation;

            let origin = root.canonical.join("service/landscape-router.service");
            let reg_path = init.join("landscape-router.service");
            std::os::unix::fs::symlink(&origin, &reg_path).unwrap();
            assert!(!origin.exists());
            manager.set_managed_active(ManagedService::LandscapeRouter, true);

            let err = validate_rollback_preconditions(&root, &tx, &manager).unwrap_err();
            assert!(err.to_string().contains("live Landscape router process"));
            let err = recover(&root, &tx, &manager).unwrap_err();
            assert!(err.to_string().contains("live Landscape router process"));
            assert_eq!(
                transaction::find_unfinished(&root).unwrap().unwrap().phase,
                Phase::AwaitingNetworkConfirmation
            );
            assert!(manager.lifecycle_calls().is_empty());

            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[test]
    fn first_install_preflight_rejects_dangling_k_only_and_foreign_startup_links() {
        use crate::service::host_network::TestInitManager;

        // 1. Dangling OpenRC runlevel link (registration Missing, is_enabled() == false).
        {
            let temp = std::env::temp_dir().join(format!(
                "lkit-preflight-dangling-openrc-{}",
                uuid::Uuid::now_v7()
            ));
            let etc = temp.join("etc");
            std::fs::create_dir_all(etc.join("init.d")).unwrap();
            std::fs::create_dir_all(etc.join("runlevels/default")).unwrap();
            let dangling = etc.join("runlevels/default/landscape-router.service");
            std::os::unix::fs::symlink("../../init.d/landscape-router.service", &dangling).unwrap();

            let manager = TestInitManager::new(ServiceManagerKind::Openrc, &etc);
            assert!(!manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
            let err = ensure_clean_first_install_service(&manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("existing Landscape service startup links prevent first install"),
                "unexpected error: {err}"
            );

            // Foreign OpenRC link in another runlevel (`boot`) pointing to another service.
            std::fs::remove_file(&dangling).unwrap();
            std::fs::write(etc.join("init.d/networking"), b"networking").unwrap();
            std::fs::create_dir_all(etc.join("runlevels/boot")).unwrap();
            let foreign = etc.join("runlevels/boot/landscape-router.service");
            std::os::unix::fs::symlink("../../init.d/networking", &foreign).unwrap();
            let err = ensure_clean_first_install_service(&manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("existing Landscape service startup links prevent first install"),
                "unexpected error: {err}"
            );

            std::fs::remove_file(&foreign).unwrap();
            assert!(ensure_clean_first_install_service(&manager).is_ok());
            std::fs::remove_dir_all(temp).unwrap();
        }

        // 2. SysVinit K-only link and foreign matching link (registration Missing, is_enabled() == false).
        {
            let temp = std::env::temp_dir().join(format!(
                "lkit-preflight-sysv-links-{}",
                uuid::Uuid::now_v7()
            ));
            let etc = temp.join("etc");
            std::fs::create_dir_all(etc.join("init.d")).unwrap();
            std::fs::create_dir_all(etc.join("rc0.d")).unwrap();
            std::fs::create_dir_all(etc.join("rc2.d")).unwrap();

            let k_only = etc.join("rc0.d/K80landscape-router.service");
            std::os::unix::fs::symlink("../init.d/landscape-router.service", &k_only).unwrap();

            let manager = TestInitManager::new(ServiceManagerKind::Sysvinit, &etc);
            assert!(!manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
            let err = ensure_clean_first_install_service(&manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("existing Landscape service startup links prevent first install"),
                "unexpected error: {err}"
            );

            std::fs::remove_file(&k_only).unwrap();
            std::fs::write(etc.join("init.d/networking"), b"networking").unwrap();
            let foreign_s = etc.join("rc2.d/S20landscape-router.service");
            std::os::unix::fs::symlink("../init.d/networking", &foreign_s).unwrap();
            assert!(!manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
            let err = ensure_clean_first_install_service(&manager).unwrap_err();
            assert!(
                err.to_string()
                    .contains("existing Landscape service startup links prevent first install"),
                "unexpected error: {err}"
            );

            std::fs::remove_file(&foreign_s).unwrap();
            assert!(ensure_clean_first_install_service(&manager).is_ok());
            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[test]
    fn recover_restores_preimage_service_dir_before_restore_before_when_registration_was_symlink() {
        use crate::service::manager::{
            Availability, Registration, RegistrationKind, ServiceBefore, SystemRegistration,
        };
        use std::sync::Mutex;

        struct RecordingManager {
            origin: PathBuf,
            resolv: PathBuf,
            seen_origin_on_restore: Mutex<Option<Vec<u8>>>,
        }

        impl ServiceManager for RecordingManager {
            fn kind(&self) -> ServiceManagerKind {
                ServiceManagerKind::Openrc
            }
            fn probe(&self) -> Availability {
                Availability::Available {
                    version: "fake".into(),
                }
            }
            fn service_name(&self, _: ManagedService) -> &str {
                "landscape-router.service"
            }
            fn render_definition(
                &self,
                _: ManagedService,
                _: &Path,
            ) -> Result<String, InstallError> {
                Ok(String::new())
            }
            fn validate_definition(
                &self,
                _: ManagedService,
                _: &str,
                _: &Path,
            ) -> Result<(), InstallError> {
                Ok(())
            }
            fn query_registration(
                &self,
                _: ManagedService,
            ) -> Result<SystemRegistration, InstallError> {
                Ok(SystemRegistration::Symlink {
                    target: self.origin.clone(),
                })
            }
            fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
                Ok(())
            }
            fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
                Ok(())
            }
            fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(false)
            }
            fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(false)
            }
            fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
                Ok("inactive".into())
            }
            fn start(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
                Ok(())
            }
            fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
                Ok(0)
            }
            fn restore_registration(
                &self,
                _: ManagedService,
                _: &ServiceBefore,
                origin: &Path,
            ) -> Result<(), InstallError> {
                *self.seen_origin_on_restore.lock().unwrap() =
                    Some(std::fs::read(origin).map_err(InstallError::Io)?);
                Ok(())
            }
            fn resolv_conf(&self) -> &Path {
                &self.resolv
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let temp = std::env::temp_dir().join(format!(
            "lkit-native-install-preimage-order-{}",
            uuid::Uuid::now_v7()
        ));
        let _territory = layout::test_territory(&temp.join("territory"));
        let root_dir = temp.join("landscape");
        std::fs::create_dir_all(root_dir.join("service")).unwrap();
        let root = crate::deployment::root::normalize_install_root(&root_dir).unwrap();
        let origin = root.canonical.join("service/landscape-router.service");
        std::fs::write(&origin, b"original-preimage-script").unwrap();

        let mut tx = TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
        tx.schema_version = 12;
        transaction::begin(&root, &tx).unwrap();
        snapshot(&root, &tx, ServiceManagerKind::Openrc).unwrap();
        tx.systemd_before = Some(ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some(origin.display().to_string()),
            },
            enabled: false,
            active: false,
            systemd_links: None,
        });
        transaction::persist(&root, &tx).unwrap();
        transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
        tx.phase = Phase::Activating;

        // Simulate install overwriting the pre-existing script before failing.
        std::fs::write(&origin, b"new-install-script").unwrap();

        let manager = RecordingManager {
            origin: origin.clone(),
            resolv: temp.join("resolv.conf"),
            seen_origin_on_restore: Mutex::new(None),
        };
        recover(&root, &tx, &manager).unwrap();

        assert_eq!(
            manager.seen_origin_on_restore.lock().unwrap().as_deref(),
            Some(b"original-preimage-script".as_slice()),
            "restore_before must see the restored preimage script when registration was Symlink"
        );
        assert_eq!(std::fs::read(&origin).unwrap(), b"original-preimage-script");
        std::fs::remove_dir_all(temp).unwrap();
    }
}
