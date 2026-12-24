use super::*;
use crate::daemon_operations::timeline::Step;
use crate::daemon_operations::{Record, Stage};
use crate::deployment::{
    state as installation,
    transaction::{self, TransactionFile},
};
use crate::service::manager::ServiceManagerKind;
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

pub(crate) fn recover(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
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
    transaction::mark_phase(root, tx, Phase::RollingBack)?;
    if manager.is_active(ManagedService::LandscapeRouter)? {
        manager.stop_and_wait(ManagedService::LandscapeRouter, &|| {
            manager
                .is_active(ManagedService::LandscapeRouter)
                .is_ok_and(|active| !active)
        })?;
    }
    let origin = root.canonical.join("service/landscape-router.service");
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

pub(crate) async fn run_operation(
    runtime: &InstallRuntime,
    record: &Record,
) -> Result<u8, InstallError> {
    control::step(Step::CheckingInstallation);
    let args = record
        .install
        .as_ref()
        .ok_or_else(|| failure("missing install parameters"))?;
    let root = crate::deployment::root::normalize_install_root(Path::new(&record.install_root))?;
    if root.canonical.to_string_lossy() != record.install_root {
        return Err(failure("install root changed since submission"));
    }
    validate_root(&root)?;
    let manager = runtime.service_manager.as_ref();
    require_manager(manager)?;
    if !matches!(
        manager.query_registration(ManagedService::LandscapeRouter)?,
        crate::service::manager::SystemRegistration::Missing
    ) {
        return Err(failure(
            "existing Landscape service registration prevents first install",
        ));
    }
    crate::commands::manage::check_host_conflicts(
        crate::deployment::plan::StatePresence::FirstInstall,
        &root.canonical,
        &None,
        runtime,
        false,
        args.network.is_some(),
    )?;
    run_preflight(
        &root.canonical,
        None,
        false,
        runtime,
        args.network.is_some(),
    )?;
    if let Some(network) = &args.network {
        crate::network::takeover::preflight(runtime)?;
        crate::network::takeover::verify_interfaces(network, runtime)?;
        ensure_network_takeover_data_empty(&root)?;
    }
    let password = crate::daemon_operations::reinit::take_password(record, runtime.managed_uid)?;
    let credentials = Credentials {
        admin_user: args.admin_user.clone(),
        password,
    };
    control::step(Step::ResolvingVersion);
    let source = args.repository.clone().resolve()?;
    let provider = crate::release::repository::provider_for(source.kind, &source.location)?;
    let architecture = Architecture::host().ok_or_else(|| failure("unsupported architecture"))?;
    let release = match TargetVersion::parse(&args.target)? {
        TargetVersion::Latest => provider
            .latest(architecture)
            .await?
            .ok_or(InstallError::NoStableVersion)?,
        TargetVersion::Version(version) => provider.release(&version, architecture).await?,
    };
    control::resolved_version(&release.version.to_string())?;
    let mut tx = TransactionFile::new_install(&root, &release.version)?;
    tx.schema_version = 12;
    control::associate(&tx)?;
    transaction::begin(&root, &tx)?;
    std::fs::create_dir_all(directory(&tx)).map_err(InstallError::Io)?;
    std::fs::set_permissions(directory(&tx), std::fs::Permissions::from_mode(0o700))
        .map_err(InstallError::Io)?;
    let result: Result<bool, InstallError> = async {
        let built =
            control::download(crate::workflows::switch::build_staged(&root, &tx, &release)).await?;
        control::phase(Stage::Preparing)?;
        control::step(Step::SavingRecovery);
        snapshot(&root, &tx, manager.kind())?;
        let captured = capture_before(manager, ManagedService::LandscapeRouter)?;
        if captured.registration.kind != crate::service::manager::RegistrationKind::Missing
            || captured.active
        {
            return Err(failure(
                "existing Landscape service state prevents first install",
            ));
        }
        tx.systemd_before = Some(captured);
        let backup = format!("backups/{}/host/resolv.conf", tx.transaction_id);
        resolv::backup(manager.resolv_conf(), &layout::territory_relative(&backup))?;
        tx.resolv_conf_backup = Some(backup);
        if let Some(network) = &args.network {
            tx.network_takeover = Some(crate::network::takeover::prepare_transaction(
                &tx.transaction_id,
                network,
                runtime,
            )?);
        }
        transaction::persist(&root, &tx)?;
        transaction::mark_phase(&root, &tx, Phase::Prepared)?;
        let staged = directory(&tx).join("target");
        let staged_root = InstallRoot {
            canonical: staged.clone(),
            install_root: staged,
        };
        control::step(Step::WritingConfiguration);
        let init = build_init_config(
            &staged_root,
            &release.version,
            &credentials,
            args.network.as_ref(),
        )?;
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
        let unit_sha = write_unit_origin(
            &root,
            manager,
            ManagedService::LandscapeRouter,
            &manager.render_definition(ManagedService::LandscapeRouter, &root.canonical)?,
        )?;
        if let Some(network) = &tx.network_takeover {
            crate::network::takeover::arm_recovery(&root, network, runtime)?;
            transaction::mark_phase(&root, &tx, Phase::Stopping)?;
            control::phase(Stage::Stopping)?;
            control::step(Step::TakingOverNetwork);
            crate::network::takeover::stop_host_services(network, manager)?;
            crate::network::takeover::clear_selected_lan_addresses(
                &network.plan,
                &runtime.ip_command,
            )?;
        }
        transaction::mark_phase(&root, &tx, Phase::Activating)?;
        control::phase(Stage::Activating)?;
        control::step(Step::ActivatingRelease);
        activate_current(&root, &release.version)?;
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
        let mut installed = build_state(&root, &release, architecture, &built, &activation);
        installed.last_transaction_id = Some(tx.transaction_id.clone());
        if let Some(network) = &tx.network_takeover {
            control::step(Step::SavingPendingState);
            crate::network::takeover::write_pending_state(&root, network, &installed)?;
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
            control::message(&crate::tr!(key, version = release.version))?;
            Ok(0)
        }
        Err(error) => {
            let stored = transaction::find_unfinished(&root)?;
            if let Some(tx) = stored {
                control::step(Step::Restoring);
                recover(&root, &tx, manager)?;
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
        use crate::service::manager::SystemRegistration;
        use crate::service::{openrc::Openrc, sysvinit::Sysvinit};
        use std::str::FromStr;

        for openrc in [true, false] {
            let temp = std::env::temp_dir().join(format!(
                "lkit-install-init-recover-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&temp.join("territory"));
            let root =
                crate::deployment::root::normalize_install_root(&temp.join("landscape")).unwrap();
            let etc = temp.join("etc");
            let init = etc.join("init.d");
            let bin = temp.join("bin");
            let state = temp.join("state");
            std::fs::create_dir_all(&init).unwrap();
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(&state).unwrap();

            let resolv_conf = etc.join("resolv.conf");
            std::fs::write(&resolv_conf, b"nameserver 192.0.2.53\n").unwrap();

            let networking_script = init.join("networking");
            std::fs::write(
                &networking_script,
                format!(
                    "#!/bin/sh\nset -eu\nflag=\"{}/networking.active\"\ncase \"$1\" in\n  start) : >\"$flag\" ;;\n  stop) rm -f \"$flag\" ;;\n  status) test -f \"$flag\" || exit 3 ;;\n  *) exit 1 ;;\nesac\n",
                    state.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&networking_script, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            std::fs::write(state.join("networking.active"), b"").unwrap();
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

            let manager: Box<dyn ServiceManager> = if openrc {
                let rc_service = bin.join("rc-service");
                std::fs::write(
                    &rc_service,
                    format!(
                        "#!/bin/sh\nset -eu\nsvc=\"$1\"\nverb=\"$2\"\nscript=\"{}/$svc\"\nflag=\"{}/$svc.active\"\ncase \"$verb\" in\n  start) test -e \"$script\" && : >\"$flag\" ;;\n  stop) test -e \"$script\" && rm -f \"$flag\" ;;\n  status) if test -f \"$flag\"; then exit 0; else exit 3; fi ;;\n  *) exit 1 ;;\nesac\n",
                        init.display(),
                        state.display()
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&rc_service, std::fs::Permissions::from_mode(0o755))
                    .unwrap();

                let rc_update = bin.join("rc-update");
                std::fs::write(
                    &rc_update,
                    format!(
                        "#!/bin/sh\nset -eu\ncase \"$1\" in\n  add)\n    mkdir -p \"{0}/runlevels/$3\"\n    ln -sf \"{1}/$2\" \"{0}/runlevels/$3/$2\"\n    ;;\n  del)\n    rm -f \"{0}/runlevels/$3/$2\"\n    ;;\n  show)\n    if test -L \"{0}/runlevels/default/landscape-router.service\"; then\n      echo \" landscape-router.service | default\"\n    fi\n    ;;\n  *) exit 1 ;;\nesac\n",
                        etc.display(),
                        init.display()
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&rc_update, std::fs::Permissions::from_mode(0o755))
                    .unwrap();

                Box::new(Openrc {
                    rc_service,
                    rc_update,
                    init_d_dir: init.clone(),
                    resolv_conf: resolv_conf.clone(),
                })
            } else {
                let update_rc_d = bin.join("update-rc.d");
                std::fs::write(
                    &update_rc_d,
                    format!(
                        "#!/bin/sh\nset -eu\nsvc=\"$1\"\naction=\"$2\"\ncase \"$action\" in\n  defaults|enable)\n    mkdir -p \"{0}/rc2.d\" \"{0}/rc0.d\"\n    ln -sf \"../init.d/$svc\" \"{0}/rc2.d/S20$svc\"\n    ln -sf \"../init.d/$svc\" \"{0}/rc0.d/K80$svc\"\n    ;;\n  disable)\n    rm -f \"{0}/rc2.d/S20$svc\"\n    ;;\n  *) exit 1 ;;\nesac\n",
                        etc.display()
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&update_rc_d, std::fs::Permissions::from_mode(0o755))
                    .unwrap();

                Box::new(Sysvinit {
                    update_rc_d,
                    init_d_dir: init.clone(),
                    rc_d_glob: etc.join("rc?.d"),
                    resolv_conf: resolv_conf.clone(),
                })
            };

            let version = semver::Version::new(1, 0, 0);
            let mut tx = TransactionFile::new_install(&root, &version).unwrap();
            tx.schema_version = 12;
            transaction::begin(&root, &tx).unwrap();
            std::fs::create_dir_all(directory(&tx)).unwrap();

            snapshot(&root, &tx, manager.kind()).unwrap();
            tx.systemd_before =
                Some(capture_before(manager.as_ref(), ManagedService::LandscapeRouter).unwrap());
            let backup = format!("backups/{}/host/resolv.conf", tx.transaction_id);
            resolv::backup(manager.resolv_conf(), &layout::territory_relative(&backup)).unwrap();
            tx.resolv_conf_backup = Some(backup);

            let host_services =
                crate::service::host_network::inspect_all(manager.as_ref()).unwrap();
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
                manager.as_ref(),
                ManagedService::LandscapeRouter,
                &definition,
            )
            .unwrap();

            crate::network::takeover::stop_host_services(
                tx.network_takeover.as_ref().unwrap(),
                manager.as_ref(),
            )
            .unwrap();
            assert!(!state.join("networking.active").exists());
            assert!(std::fs::symlink_metadata(&host_link).is_err());

            transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            tx.phase = Phase::Activating;
            activate_current(&root, &version).unwrap();
            let origin = root.canonical.join("service/landscape-router.service");
            manager
                .register(ManagedService::LandscapeRouter, &origin)
                .unwrap();
            manager.enable(ManagedService::LandscapeRouter).unwrap();
            if openrc {
                std::fs::write(state.join("landscape-router.service.active"), b"").unwrap();
                assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            }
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
            assert!(recover(&root, &tx, manager.as_ref()).is_err());
            assert!(origin.is_file());
            assert!(std::fs::symlink_metadata(root.canonical.join("current")).is_ok());
            assert!(root.canonical.join("data/landscape_init.toml").is_file());
            std::fs::remove_file(&conflict_link).unwrap();

            recover(&root, &tx, manager.as_ref()).unwrap();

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
            assert!(state.join("networking.active").exists());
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
