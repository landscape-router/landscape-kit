use super::*;
use crate::workflows::bootstrap::Request;

pub(crate) const CAPABILITY: &str = "bootstrap-v2.pid";

pub(super) fn validate(record: &Record) -> Result<(), InstallError> {
    let request = validate_payload(record)?;
    request.network.validate_persisted_install()
}

fn validate_payload(record: &Record) -> Result<&Request, InstallError> {
    let args = record
        .bootstrap
        .as_ref()
        .ok_or_else(|| error("missing backup installation request"))?;
    if record.schema_version != 12
        || !args.source.is_absolute()
        || !std::path::Path::new(&record.install_root).is_absolute()
        || !lkit_repository::is_valid_sha256(&args.sha256)
        || lkit_repository::parse_deploy_version(&args.version).is_err()
        || record.resolved_version.as_ref() != Some(&args.version)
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
    {
        return Err(error("invalid backup installation request"));
    }
    Ok(args)
}
pub(super) fn submit(root: String, request: Request) -> Result<Record, InstallError> {
    let _guard = submission_lock(CAPABILITY)?;
    let record = Record {
        upload: None,
        schema_version: 12,
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Bootstrap,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        resolved_version: Some(request.version.clone()),
        maintenance: None,
        bootstrap: Some(request),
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
    validate_payload(&record)?.network.validate_bootstrap()?;
    save(&record)?;
    Ok(record)
}
pub(crate) async fn submit_and_wait(
    root: String,
    request: Request,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    crate::daemon::require_capability(CAPABILITY)?;
    local::run(
        root,
        local::Action::Bootstrap(request),
        CAPABILITY,
        fullscreen,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::transaction::{
        NetworkTakeoverTransaction, Operation, Phase, TransactionFile,
    };
    use crate::network::config::{NetworkMode, NetworkPlan, SelectedInterface};

    #[test]
    fn legacy_equal_dhcp_endpoints_are_readable_but_rejected_on_submit_and_execution() {
        use crate::service::{host_network::TestInitManager, manager::ServiceManagerKind};

        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let root = work.0.join("target").display().to_string();
        let request = Request {
            source: work.0.join("file.lkb"),
            sha256: "a".repeat(64),
            version: "1.2.3".into(),
            network: NetworkPlan {
                mode: NetworkMode::Backup,
                selected_macs: vec![
                    SelectedInterface {
                        name: "eth0".into(),
                        mac: "02:00:00:00:00:01".into(),
                    },
                    SelectedInterface {
                        name: "eth1".into(),
                        mac: "02:00:00:00:00:02".into(),
                    },
                ],
            },
        };
        let mut queued = submit(root.clone(), request).unwrap();
        let mut legacy = read(&queued.id).unwrap().bootstrap.unwrap();
        let network = &mut queued.bootstrap.as_mut().unwrap().network;
        network.selected_macs.clear();
        assert!(validate(&queued).is_err());

        let routed = |end: &str| NetworkMode::RoutedLan {
            wan: "eth0".into(),
            wan_ipv4: None,
            lan: vec!["eth1".into()],
            management: "192.168.10.1/24".parse().unwrap(),
            dhcp_start: "192.168.10.100".parse().unwrap(),
            dhcp_end: end.parse().unwrap(),
        };
        legacy.network.mode = routed("192.168.10.100");
        assert!(submit(root, legacy.clone()).is_err());
        queued.bootstrap = Some(legacy.clone());
        save(&queued).unwrap();

        assert_eq!(read(&queued.id).unwrap().bootstrap, Some(legacy));
        let records = list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, queued.id);
        let manager = TestInitManager::new(ServiceManagerKind::Openrc, &work.0.join("etc"));
        let runtime = InstallRuntime::with_test_manager(Box::new(manager));
        assert!(process_one(&runtime).unwrap());
        let failed = read(&queued.id).unwrap();
        assert_eq!(failed.status, Status::Failed);
        assert!(failed.transaction_id.is_none());
        let message = failed.message.unwrap();
        assert!(message.contains("DHCP range end is exclusive"));
        assert_eq!(list().unwrap()[0].status, Status::Failed);

        queued.bootstrap.as_mut().unwrap().network.mode = routed("192.168.10.99");
        save(&queued).unwrap();
        assert!(read(&queued.id).is_err());
        assert!(list().unwrap().is_empty());
    }

    #[test]
    fn only_first_install_can_finish_a_bootstrap_and_it_waits_for_network_confirmation() {
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let root = crate::deployment::root::normalize_install_root(&work.0.join("target")).unwrap();
        let plan = NetworkPlan {
            mode: NetworkMode::WanDhcp { wan: "eth0".into() },
            selected_macs: vec![SelectedInterface {
                name: "eth0".into(),
                mac: "02:00:00:00:00:01".into(),
            }],
        };
        let request = Request {
            source: work.0.join("file.lkb"),
            sha256: "a".repeat(64),
            version: "1.2.3".into(),
            network: plan.clone(),
        };
        let queued = submit(root.canonical.display().to_string(), request.clone()).unwrap();
        assert_eq!(read(&queued.id).unwrap().bootstrap, Some(request));
        let mut record = claim().unwrap().unwrap();
        let mut bad = record.clone();
        bad.resolved_version = Some("1.2.4".into());
        assert!(validate(&bad).is_err());
        let mut tx = TransactionFile::new_install(&root, &semver::Version::new(1, 2, 3)).unwrap();
        tx.schema_version = 12;
        tx.operation = Operation::Restore;
        assert!(!matches_transaction(&record, &tx));
        tx.operation = Operation::Install;
        associate(&mut record, &tx).unwrap();
        transaction::begin(&root, &tx).unwrap();
        let now = chrono::Utc::now();
        let boot = uuid::Uuid::now_v7().to_string();
        tx.network_takeover = Some(NetworkTakeoverTransaction {
            boot_id: Some(boot.clone()),
            plan,
            host_services: vec![],
            network_manager: None,
            management_bridge_was_absent: false,
            backup_bridge: None,
            preserve_startup_links: true,
            confirmation_deadline: now + chrono::Duration::minutes(3),
            rollback_service: "lkit-test.service".into(),
            rollback_timer: "lkit-test.timer".into(),
            boot_rollback_service: "lkit-test-boot.service".into(),
            recovery_binary: "service/lkit-network-recovery".into(),
            pending_state: format!(
                "transactions/{}/pending-install-state.json",
                tx.transaction_id
            ),
        });
        tx.phase = Phase::AwaitingNetworkConfirmation;
        transaction::persist(&root, &tx).unwrap();
        reconcile(&mut record, Some(Ok(()))).unwrap();
        assert_eq!(record.status, Status::AwaitingConfirmation);
        assert!(!layout::territory_state_path().exists());
        use crate::network::recovery::{Action, action};
        assert_eq!(action(&tx, now, &boot), Action::Wait);
        assert_eq!(action(&tx, now, "other-boot"), Action::Rollback);
        assert_eq!(
            action(&tx, now + chrono::Duration::minutes(3), &boot),
            Action::Rollback
        );
        transaction::mark_phase(&root, &tx, Phase::RolledBack).unwrap();
        reconcile(&mut record, None).unwrap();
        assert_eq!(record.status, Status::Failed);
        assert_eq!(record.exit_code, Some(5));
    }
}
