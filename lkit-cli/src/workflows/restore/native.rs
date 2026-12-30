use super::*;
use crate::daemon_operations::{Record, RestoreRequest};
use crate::deployment::runtime::InstallRuntime;

pub(crate) async fn run_operation(
    runtime: &InstallRuntime,
    record: &Record,
) -> Result<u8, InstallError> {
    let request = record
        .restore
        .as_ref()
        .ok_or_else(|| InstallError::ParameterUsage("missing restore parameters".into()))?;
    let root =
        super::super::root::normalize_install_root(std::path::Path::new(&record.install_root))?;
    let installed = super::super::state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation".into()))?;
    if installed.active_version != request.from_version
        || crate::daemon_operations::installation_identity(&installed)? != request.state_identity
    {
        return Err(InstallError::Preflight(
            "installation state changed since restore confirmation".into(),
        ));
    }
    if let Some(approval) = &record.upload
        && crate::deployment::legality::inspect_backend(&root, &installed)?.disk_sha256
            != approval.current_backend_sha256
    {
        return Err(InstallError::Preflight(
            "backend changed since backup preview".into(),
        ));
    }
    validate_managed_router(runtime, &root, &installed)?;
    let manager = runtime.service_manager.as_ref();
    let args = request.workflow_args();
    let prepared = prepare_restore(&root, &installed, &args)?;
    if record.upload.as_ref().is_some_and(|a| !a.accept_drift)
        && prepared
            .metadata
            .backend
            .as_ref()
            .is_some_and(|b| b.drifted_at_backup)
    {
        return Err(InstallError::UserRefused(
            "backup drift requires confirmation".into(),
        ));
    }
    if prepared.sha256 != request.backup_sha256
        || prepared.metadata.landscape_version != request.target_version
        || prepared.metadata.backup_id != request.backup_id
    {
        return Err(InstallError::InvalidBackup(
            "backup changed since restore confirmation".into(),
        ));
    }
    let health = runtime.health_options()?;
    let options = RestoreOptions {
        export_base_url: runtime.export_base_url.clone(),
        token: &|| {
            crate::backup::export::read_api_token(
                &root.canonical.join("data/landscape_api_token"),
                runtime.managed_uid,
            )
        },
        confirm: &|_| {
            Err(InstallError::Preflight(
                "daemon cannot read terminal input".into(),
            ))
        },
        health: &health,
    };
    match restore_prepared(
        &root,
        &installed,
        manager,
        &args,
        &options,
        prepared,
        Some(runtime),
    )
    .await?
    {
        RestoreOutcome::AwaitingConfirmation => {
            control::message(&crate::tr!(crate::keys::RESTORE_AWAITING_CONFIRMATION))?;
            Ok(0)
        }
        RestoreOutcome::Committed { version, backup_id } => {
            control::message(&crate::tr!(
                crate::keys::RESTORE_COMMITTED,
                version = version,
                backup_id = backup_id
            ))?;
            Ok(0)
        }
        RestoreOutcome::RolledBack { version } => {
            control::message(&crate::tr!(
                crate::keys::RESTORE_FAILED_ROLLED_BACK,
                version = version
            ))?;
            Ok(5)
        }
        RestoreOutcome::RollbackFailed { version, reason } => {
            control::message(&crate::tr!(
                crate::keys::RESTORE_FAILED_ROLLBACK_FAILED,
                version = version,
                reason = reason
            ))?;
            Ok(6)
        }
    }
}

pub(crate) fn validate_managed_router(
    runtime: &InstallRuntime,
    root: &InstallRoot,
    installed: &InstallState,
) -> Result<(), InstallError> {
    let manager = runtime.service_manager.as_ref();
    if installed.service.manager != manager.kind()
        || !matches!(
            manager.probe(),
            super::super::manager::Availability::Available { .. }
        )
    {
        return Err(InstallError::Preflight(
            "matching service backend is unavailable".into(),
        ));
    }
    let origin = root.canonical.join("service/landscape-router.service");
    if !matches!(manager.query_registration(ManagedService::LandscapeRouter)?, super::super::manager::SystemRegistration::Symlink { target } if target == origin)
    {
        return Err(InstallError::Preflight(
            "service registration is not owned by this installation".into(),
        ));
    }
    validate_service_definition(
        manager,
        &root.canonical,
        &std::fs::read_to_string(&origin).map_err(InstallError::Io)?,
        runtime.test_runtime_path.is_some(),
    )?;
    if runtime.test_runtime_path.is_none() && !manager.router_startup_protected(&origin)? {
        return Err(InstallError::Preflight("registered service lacks the recovery startup check; run `lkit repair service` before restore or restart".into()));
    }
    Ok(())
}

fn validate_service_definition(
    manager: &dyn ServiceManager,
    root: &std::path::Path,
    definition: &str,
    test_runtime: bool,
) -> Result<(), InstallError> {
    manager.validate_definition(ManagedService::LandscapeRouter, definition, root)?;
    if !test_runtime && !crate::service::manager::has_startup_check(manager.kind(), definition) {
        return Err(InstallError::Preflight("Landscape service definition lacks the recovery startup check; run `lkit repair service` before restore or restart".into()));
    }
    Ok(())
}

impl RestoreRequest {
    pub(crate) fn workflow_args(&self) -> RestoreArgs {
        RestoreArgs {
            backup_id: None,
            file_path: Some(self.source.clone()),
            allow_no_backup: self.allow_no_backup,
            yes: true,
            console_confirmed: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_requires_recovery_startup_check_for_all_service_backends() {
        use crate::service::{openrc::Openrc, systemd::Systemd, sysvinit::Sysvinit};

        let temp = super::super::tests::temp_root("native-startup-check");
        let _guard = layout::test_territory(&temp.join("territory"));
        let root = temp.join("install");
        let managers: [Box<dyn ServiceManager>; 3] = [
            Box::new(Systemd {
                systemctl: temp.join("systemctl"),
                system_unit_dir: temp.join("systemd"),
                run_systemd_dir: temp.join("run/systemd"),
                pid1_is_systemd: true,
                resolv_conf: temp.join("resolv.conf"),
            }),
            Box::new(Openrc {
                rc_service: temp.join("rc-service"),
                rc_update: temp.join("rc-update"),
                init_d_dir: temp.join("init.d"),
                resolv_conf: temp.join("resolv.conf"),
            }),
            Box::new(Sysvinit {
                update_rc_d: temp.join("update-rc.d"),
                init_d_dir: temp.join("init.d"),
                rc_d_glob: temp.join("rc?.d"),
                resolv_conf: temp.join("resolv.conf"),
            }),
        ];
        for manager in managers {
            let definition = manager
                .render_definition(ManagedService::LandscapeRouter, &root)
                .unwrap();
            validate_service_definition(manager.as_ref(), &root, &definition, false).unwrap();
            let legacy = definition
                .lines()
                .filter(|line| !line.contains("network startup-check"))
                .collect::<Vec<_>>()
                .join("\n");
            // General definition validation permits old deployments for repair;
            // guarded restore requires the independent startup protection.
            manager
                .validate_definition(ManagedService::LandscapeRouter, &legacy, &root)
                .unwrap();
            let error =
                validate_service_definition(manager.as_ref(), &root, &legacy, false).unwrap_err();
            assert!(matches!(error, InstallError::Preflight(_)));
            assert!(
                error
                    .to_string()
                    .contains("run `lkit repair service` before restore"),
                "{:?}: {error}",
                manager.kind()
            );
            validate_service_definition(manager.as_ref(), &root, &legacy, true).unwrap();
            let foreign = legacy.replace("current/landscape-webserver", "foreign/webserver");
            assert!(
                validate_service_definition(manager.as_ref(), &root, &foreign, true).is_err(),
                "fixture bypass must retain executable ownership validation"
            );
        }
        assert!(!layout::territory_transactions_dir().exists());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn verified_restore_hash_covers_the_exact_bytes_consumed() {
        use sha2::{Digest, Sha256};
        let temp = super::super::tests::temp_root("native-confirmation");
        let _guard = layout::test_territory(&temp.join("territory"));
        let root =
            super::super::super::root::normalize_install_root(&temp.join("install")).unwrap();
        let installed = super::super::tests::install_state(
            &root,
            "1.3.0",
            super::super::tests::PAYLOAD_1_3_0,
            super::super::tests::ZIP_1_3_0,
        );
        let (backup, bytes) = super::super::tests::create_target_backup(&root);
        let args = RestoreArgs {
            backup_id: Some(backup.backup_id),
            file_path: None,
            yes: true,
            console_confirmed: false,
            allow_no_backup: false,
        };
        let mut prepared = prepare_restore(&root, &installed, &args).unwrap();
        assert_eq!(
            prepared.sha256,
            crate::release::artifacts::hex(&Sha256::digest(&bytes))
        );
        assert_eq!(prepared.metadata.landscape_version, "1.2.3");
        // The container checksum covers the payload, not the version in the header.
        let mut conflicting = bytes;
        let offset = conflicting.windows(5).position(|w| w == b"1.2.3").unwrap();
        conflicting[offset..offset + 5].copy_from_slice(b"1.2.4");
        assert_eq!(verify_lkb(&conflicting).unwrap().landscape_version, "1.2.4");
        let path = layout::territory_backups_dir()
            .join(format!("{}.lkb", args.backup_id.as_ref().unwrap()));
        let mut copied = prepare_restore(&root, &installed, &args).unwrap();
        let snapshot = temp.join("verified.lkb");
        copied.snapshot(&snapshot).unwrap();
        std::fs::write(&path, &conflicting).unwrap();
        copied.extract(&temp.join("unchanged-copy")).unwrap();
        std::fs::write(&snapshot, &conflicting).unwrap();
        assert!(matches!(
            copied.extract(&temp.join("changed-copy")),
            Err(InstallError::InvalidBackup(message)) if message.contains("changed during extraction")
        ));
        assert!(matches!(
            prepared.snapshot(&temp.join("snapshot.lkb")),
            Err(InstallError::InvalidBackup(_))
        ));
        assert!(matches!(prepare_restore(&root, &installed, &args),
            Err(InstallError::InvalidBackup(message)) if message.contains("landscape_init.toml")));
        assert!(!layout::territory_transactions_dir().exists());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn restored_version_activation_and_running_program_must_agree() {
        use super::super::tests::{activate_version, export_server, install_state};
        use crate::workflows::repair::tests::FakeManager;
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let root = crate::deployment::root::normalize_install_root(&work.0.join("target")).unwrap();
        let state = install_state(&root, "1.2.3", b"restored", b"zip");
        activate_version(&root, "1.2.3", b"restored", b"zip");
        let server = export_server("1.2.3".into());
        let token = || Ok("test-token".to_owned());
        crate::workflows::input::verify_backup_version(&server.base, &token, &state.active_version)
            .await
            .unwrap();
        assert!(
            matches!(crate::workflows::input::verify_backup_version(&server.base, &token, "1.2.4").await,
            Err(InstallError::ExportFailed(message)) if message.contains("running version"))
        );
        let manager = FakeManager::new(&root.canonical, state.service.manager)
            .with_running_binary(b"restored");
        let pid = std::process::id();
        verify_restore_identity(&root, &state, &manager, pid).unwrap();
        assert!(verify_restore_identity(&root, &state, &manager, 0).is_err());
        let other =
            FakeManager::new(&root.canonical, state.service.manager).with_running_binary(b"other");
        assert!(verify_restore_identity(&root, &state, &other, pid).is_err());
        activate_version(&root, "1.3.0", b"restored", b"zip");
        assert!(verify_restore_identity(&root, &state, &manager, pid).is_err());
    }
    #[test]
    fn external_and_legacy_backups_do_not_grant_official_status() {
        use crate::deployment::state::OfficialVerification;
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let root = crate::deployment::root::normalize_install_root(&work.0.join("target")).unwrap();
        let state = super::super::tests::install_state(&root, "1.3.0", b"current", b"zip");
        let (_, bytes) = super::super::tests::create_target_backup(&root);
        let dir = work.0.join("unpack");
        let mut meta = extract_lkb(&bytes, &dir).unwrap();
        use crate::workflows::repair_snapshot::tree_digest;
        use std::os::unix::fs::PermissionsExt;
        let live = root.canonical.join("releases/1.2.3");
        rollback_util::copy_tree_into(&dir, &live).unwrap();
        let pages = live.join("static");
        std::fs::set_permissions(&pages, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(
            tree_digest(&pages).unwrap(),
            tree_digest(&dir.join("static")).unwrap()
        );
        let tx = TransactionFile::new_restore(
            &root,
            &semver::Version::new(1, 3, 0),
            &semver::Version::new(1, 2, 3),
        )
        .unwrap();
        let restore = |m: &BackupMetadata| build_restore_state(&root, &state, &tx, m, &dir, None);
        let legacy = restore(&meta).unwrap();
        assert_eq!(
            legacy.frontend.as_ref().unwrap().tree_sha256,
            Some(tree_digest(&pages).unwrap())
        );
        assert_eq!(
            legacy.assets.webserver.official_verification,
            Some(OfficialVerification::Unverified)
        );
        let sha = legacy.assets.webserver.sha256;
        meta.backend = Some(Box::new(crate::backup::lkb::BackupBackendMetadata {
            binary_sha256: sha.clone(),
            official_sha256: Some(sha),
            drifted_at_backup: false,
            original_anchor_sha256: None,
        }));
        assert_eq!(
            restore(&meta)
                .unwrap()
                .assets
                .webserver
                .official_verification,
            Some(OfficialVerification::Unverified)
        );
        meta.backend.as_mut().unwrap().binary_sha256 = "0".repeat(64);
        assert!(restore(&meta).is_err());
    }
}
