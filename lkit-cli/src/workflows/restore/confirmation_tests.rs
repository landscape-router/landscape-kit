use super::*;
use crate::network::recovery::{Action, action, startup_check_at};
use std::path::PathBuf;

const ORIGINAL_BOOT: &str = "11111111-1111-4111-8111-111111111111";
const REBOOTED: &str = "22222222-2222-4222-8222-222222222222";

struct Fixture {
    root: InstallRoot,
    directory: PathBuf,
    tx: TransactionFile,
    _territory: layout::TerritoryOverride,
}

impl Fixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("lkit-restore-confirm-{}", uuid::Uuid::now_v7()));
        let path = directory.join("install");
        std::fs::create_dir_all(&path).unwrap();
        let territory = layout::test_territory(&directory.join("territory"));
        let root = InstallRoot {
            install_root: path.clone(),
            canonical: path,
        };
        let version = semver::Version::new(1, 2, 3);
        let mut tx = TransactionFile::new_restore(&root, &version, &version).unwrap();
        tx.schema_version = 14;
        tx.phase = Phase::AwaitingNetworkConfirmation;
        tx.no_backup = true;
        tx.restore_backup = Some(transaction::BackupRef {
            backup_id: "20261117-120000-12345678".into(),
            path: "backups/20261117-120000-12345678.lkb".into(),
            sha256: "a".repeat(64),
        });
        tx.restore_confirmation = Some(RestoreConfirmation {
            boot_id: ORIGINAL_BOOT.into(),
            confirmation_deadline: now() + chrono::Duration::minutes(10),
            pending_state: format!(
                "transactions/{}/pending-restore-state.json",
                tx.transaction_id
            ),
        });
        Self {
            root,
            directory,
            tx,
            _territory: territory,
        }
    }

    fn persist(&self) {
        transaction::persist(&self.root, &self.tx).unwrap();
    }

    fn permit(&self) -> PathBuf {
        layout::territory_transactions_dir()
            .join(&self.tx.transaction_id)
            .join("restored-boot-id")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn now() -> chrono::DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-11-17T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn guarded_restore_schema_rejects_unbound_paths_boots_and_transaction_ids() {
    let fixture = Fixture::new();
    transaction::validate_transaction(&fixture.tx).unwrap();
    let guard = fixture.tx.restore_confirmation.as_ref().unwrap();
    assert_eq!(
        fixture.tx.confirmation_window(),
        Some((guard.confirmation_deadline, Some(ORIGINAL_BOOT)))
    );
    assert!(fixture.tx.is_native_restore());

    let mut invalid = Vec::new();
    let mut tx = fixture.tx.clone();
    tx.restore_confirmation.as_mut().unwrap().boot_id = "unknown-boot".into();
    invalid.push(tx);
    for path in [
        "../outside",
        "transactions/another/pending-restore-state.json",
        "/tmp/pending.json",
    ] {
        let mut tx = fixture.tx.clone();
        tx.restore_confirmation.as_mut().unwrap().pending_state = path.into();
        invalid.push(tx);
    }
    let mut tx = fixture.tx.clone();
    tx.transaction_id = "../outside".into();
    tx.log_path = format!("logs/{}.log", tx.transaction_id);
    tx.restore_confirmation.as_mut().unwrap().pending_state = format!(
        "transactions/{}/pending-restore-state.json",
        tx.transaction_id
    );
    invalid.push(tx);
    let mut tx = fixture.tx.clone();
    tx.schema_version = 9;
    invalid.push(tx);
    let mut tx = fixture.tx.clone();
    tx.restore_confirmation = None;
    invalid.push(tx);
    let mut tx = fixture.tx.clone();
    tx.operation = transaction::Operation::Reinit;
    invalid.push(tx);
    for tx in invalid {
        assert!(
            transaction::validate_transaction(&tx).is_err(),
            "unexpectedly accepted {tx:?}"
        );
    }

    // Missing guards remain valid for existing schema-v9 recovery records.
    let mut legacy = fixture.tx.clone();
    legacy.schema_version = 9;
    legacy.phase = Phase::Verifying;
    legacy.restore_confirmation = None;
    transaction::validate_transaction(&legacy).unwrap();
    assert_eq!(legacy.confirmation_window(), None);
    for phase in [Phase::AwaitingNetworkConfirmation, Phase::Finalizing] {
        legacy.phase = phase;
        assert!(transaction::validate_transaction(&legacy).is_err());
    }
}

#[test]
fn confirmation_uses_the_locked_start_time_and_requires_the_same_boot() {
    let fixture = Fixture::new();
    let guard = fixture.tx.restore_confirmation.as_ref().unwrap();
    let deadline = guard.confirmation_deadline;
    let started = deadline - chrono::Duration::seconds(5);
    check_window_at(guard, started, || Ok(ORIGINAL_BOOT.into())).unwrap();
    assert!(check_window_at(guard, started, || Ok(REBOOTED.into())).is_err());
    assert!(check_window_at(guard, deadline, || Ok(ORIGINAL_BOOT.into())).is_err());
}

#[test]
fn restore_deadline_and_reboot_rollback_but_accepted_confirmation_finishes() {
    let mut fixture = Fixture::new();
    let deadline = fixture
        .tx
        .restore_confirmation
        .as_ref()
        .unwrap()
        .confirmation_deadline;
    assert_eq!(action(&fixture.tx, now(), ORIGINAL_BOOT), Action::Wait);
    assert_eq!(
        action(&fixture.tx, deadline, ORIGINAL_BOOT),
        Action::Rollback
    );
    assert_eq!(action(&fixture.tx, now(), REBOOTED), Action::Rollback);

    fixture.tx.phase = Phase::Finalizing;
    assert_eq!(
        action(&fixture.tx, deadline + chrono::Duration::days(1), REBOOTED),
        Action::Confirm
    );
    fixture.tx.phase = Phase::RollingBack;
    assert_eq!(action(&fixture.tx, now(), ORIGINAL_BOOT), Action::Rollback);
    for phase in [Phase::Committed, Phase::RolledBack, Phase::Failed] {
        fixture.tx.phase = phase;
        assert_eq!(action(&fixture.tx, deadline, REBOOTED), Action::Wait);
    }
}

#[test]
fn restored_data_startup_requires_a_permit_for_the_current_boot() {
    let mut fixture = Fixture::new();
    fixture.persist();
    startup_check_at(ORIGINAL_BOOT, now()).unwrap();
    assert!(startup_check_at(REBOOTED, now()).is_err());
    let deadline = fixture
        .tx
        .restore_confirmation
        .as_ref()
        .unwrap()
        .confirmation_deadline;
    assert!(startup_check_at(ORIGINAL_BOOT, deadline).is_err());

    fixture.tx.phase = Phase::RollingBack;
    fixture.persist();
    assert!(startup_check_at(ORIGINAL_BOOT, now()).is_err());
    let permit = fixture.permit();
    std::fs::create_dir_all(permit.parent().unwrap()).unwrap();
    std::fs::write(&permit, ORIGINAL_BOOT).unwrap();
    assert!(startup_check_at(REBOOTED, now()).is_err());
    std::fs::write(&permit, REBOOTED).unwrap();
    startup_check_at(REBOOTED, deadline).unwrap();
    revoke_restored_start(&fixture.tx).unwrap();
    assert!(startup_check_at(REBOOTED, deadline).is_err());
    revoke_restored_start(&fixture.tx).unwrap();
    std::fs::write(&permit, REBOOTED).unwrap();

    // A permit does not override an expired window before rollback has restored data.
    fixture.tx.phase = Phase::AwaitingNetworkConfirmation;
    fixture.persist();
    assert!(startup_check_at(REBOOTED, deadline).is_err());

    // Finalizing persists the accepted decision and is completed after reboot.
    fixture.tx.phase = Phase::Finalizing;
    fixture.persist();
    std::fs::remove_file(permit).unwrap();
    startup_check_at(REBOOTED, deadline).unwrap();
}

#[test]
fn data_recovery_steps_preserve_original_data_when_rollback_is_interrupted() {
    let mut fixture = Fixture::new();
    std::fs::create_dir(fixture.root.canonical.join("releases")).unwrap();
    transaction::workspace::select(&mut fixture.tx);
    fixture.persist();
    let data = fixture.root.canonical.join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("old-marker"), b"original data").unwrap();
    std::fs::create_dir_all(layout::territory_transactions_dir().join(&fixture.tx.transaction_id))
        .unwrap();
    prepare_data_recovery(&fixture.root, &fixture.tx).unwrap();
    assert!(data_was_original(&fixture.root, &fixture.tx).unwrap());
    // Recovery before staging keeps the original data without requiring a workspace.
    sync_data_directories(&fixture.root, &fixture.tx).unwrap();

    // The normal restore stages the original directory before populating its target.
    let workspace = transaction::workspace::prepare(&fixture.root, &fixture.tx).unwrap();
    let previous = workspace.join("previous-data");
    std::fs::rename(&data, &previous).unwrap();
    std::fs::create_dir(&data).unwrap();
    record_data_saved(&fixture.root, &fixture.tx).unwrap();
    std::fs::write(data.join("target-config"), b"restored backup").unwrap();
    assert!(directory_exists(&previous).unwrap());
    assert!(!data_was_original(&fixture.root, &fixture.tx).unwrap());

    // Persist rollback progress before consuming previous-data. An interruption
    // before this rename still leaves the staged original available for retry.
    begin_data_restore(&fixture.tx).unwrap();
    assert!(directory_exists(&previous).unwrap());
    std::fs::remove_dir_all(&data).unwrap();
    std::fs::rename(&previous, &data).unwrap();
    sync_data_directories(&fixture.root, &fixture.tx).unwrap();

    // A retry after rename, before state/permit completion, keeps the restored data.
    for _ in 0..2 {
        assert!(data_was_original(&fixture.root, &fixture.tx).unwrap());
        assert!(!directory_exists(&previous).unwrap());
        assert_eq!(
            std::fs::read(data.join("old-marker")).unwrap(),
            b"original data"
        );
        assert!(!data.join("target-config").exists());
    }
}

#[test]
fn publish_awaiting_confirmation_updates_deadline_and_phase_atomically_without_rewinding() {
    let mut fixture = Fixture::new();
    // Simulate restore_prepared retaining its original Preparing handle while on-disk
    // phase advances through Prepared -> Stopping -> Activating -> Verifying.
    fixture.tx.phase = Phase::Preparing;
    let initial_deadline = now() + chrono::Duration::minutes(5);
    let refreshed_deadline = now() + chrono::Duration::minutes(15);
    fixture
        .tx
        .restore_confirmation
        .as_mut()
        .unwrap()
        .confirmation_deadline = initial_deadline;
    transaction::begin(&fixture.root, &fixture.tx).unwrap();
    transaction::mark_phase(&fixture.root, &fixture.tx, Phase::Prepared).unwrap();
    transaction::mark_phase(&fixture.root, &fixture.tx, Phase::Stopping).unwrap();
    transaction::mark_phase(&fixture.root, &fixture.tx, Phase::Activating).unwrap();
    transaction::mark_phase(&fixture.root, &fixture.tx, Phase::Verifying).unwrap();
    assert_eq!(
        fixture.tx.phase,
        Phase::Preparing,
        "in-memory handle mimics restore_prepared's retained Preparing struct"
    );

    let pending_state: state::InstallState = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "layout_version": 2,
        "install_root": fixture.root.install_root,
        "canonical_install_root": fixture.root.canonical,
        "active_version": "1.2.3",
        "assets": {
            "webserver": {"architecture": "x86_64", "sha256": "a".repeat(64), "size": 1},
            "static_archive": {"sha256": "b".repeat(64), "size": 1}
        },
        "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
        "service": {
            "manager": "systemd",
            "registered": true,
            "enabled": true,
            "verified": true,
            "definition_path": "service/landscape-router.service",
            "definition_sha256": "c".repeat(64)
        },
        "last_transaction_id": fixture.tx.transaction_id,
        "committed_at": now()
    }))
    .unwrap();

    super::super::publish_awaiting_confirmation(
        &fixture.root,
        &mut fixture.tx,
        &pending_state,
        refreshed_deadline,
    )
    .unwrap();

    let on_disk = transaction::find_unfinished(&fixture.root)
        .unwrap()
        .unwrap();
    assert_eq!(on_disk.phase, Phase::AwaitingNetworkConfirmation);
    assert_eq!(fixture.tx.phase, Phase::AwaitingNetworkConfirmation);
    assert_eq!(
        on_disk
            .restore_confirmation
            .as_ref()
            .unwrap()
            .confirmation_deadline,
        refreshed_deadline
    );
    let log = std::fs::read_to_string(layout::territory_relative(&fixture.tx.log_path)).unwrap();
    let phases: Vec<_> = log.lines().collect();
    assert_eq!(
        phases,
        vec![
            "phase: preparing",
            "phase: prepared",
            "phase: stopping",
            "phase: activating",
            "phase: verifying",
            "phase: awaiting_network_confirmation",
        ]
    );
    assert!(
        layout::territory_relative(&on_disk.restore_confirmation.unwrap().pending_state).is_file()
    );
}

#[tokio::test]
async fn rollback_restore_rejects_symlink_tx_dir_before_revoking_restored_boot_id() {
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, ServiceBefore, ServiceManager, ServiceManagerKind, SystemRegistration,
    };
    use std::path::Path;

    struct NoopDocs;
    impl DocsProbe for NoopDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct UnexpectedService(PathBuf);
    impl ServiceManager for UnexpectedService {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            panic!("rollback_restore must fail before touching service manager")
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
            panic!("unexpected render_definition")
        }
        fn validate_definition(
            &self,
            _: ManagedService,
            _: &str,
            _: &Path,
        ) -> Result<(), InstallError> {
            panic!("unexpected validate_definition")
        }
        fn query_registration(
            &self,
            _: ManagedService,
        ) -> Result<SystemRegistration, InstallError> {
            panic!("unexpected query_registration")
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            panic!("unexpected register")
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            panic!("unexpected unregister")
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            panic!("unexpected is_enabled")
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("unexpected enable")
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("unexpected disable")
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            panic!("unexpected is_active")
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            panic!("unexpected active_state")
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("unexpected start")
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("unexpected stop")
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("unexpected restart")
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            panic!("unexpected main_pid")
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            _: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            panic!("unexpected restore_registration")
        }
        fn resolv_conf(&self) -> &Path {
            &self.0
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let mut fixture = Fixture::new();
    fixture.tx.phase = Phase::Prepared;
    transaction::begin(&fixture.root, &fixture.tx).unwrap();

    let outside = fixture.directory.join("outside-target");
    std::fs::create_dir_all(&outside).unwrap();
    let outside_permit = outside.join("restored-boot-id");
    std::fs::write(&outside_permit, ORIGINAL_BOOT).unwrap();

    let tx_dir = layout::territory_transactions_dir().join(&fixture.tx.transaction_id);
    std::os::unix::fs::symlink(&outside, &tx_dir).unwrap();

    let manager = UnexpectedService(fixture.directory.join("resolv.conf"));
    let health = HealthOptions {
        docs: NoopDocs,
        ports: Vec::new(),
        startup_timeout: std::time::Duration::from_secs(1),
        stable_duration: std::time::Duration::ZERO,
    };

    let err = super::super::rollback_restore(&fixture.root, &fixture.tx, &manager, &health)
        .await
        .unwrap_err();
    assert!(
        matches!(err, InstallError::CorruptedTransaction(_)),
        "expected CorruptedTransaction for symlinked tx_dir, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_permit).unwrap(),
        ORIGINAL_BOOT,
        "rollback_restore must NOT delete restored-boot-id inside symlink target"
    );
    assert!(
        !outside.join("data-recovery.json").exists(),
        "rollback_restore must NOT write data-recovery.json into symlink target"
    );
    let on_disk = transaction::find_unfinished(&fixture.root)
        .unwrap()
        .unwrap();
    assert_eq!(
        on_disk.phase,
        Phase::Prepared,
        "symlink rejection must happen before phase mutation"
    );
}

#[tokio::test]
async fn same_version_rollback_restore_recovers_original_release_after_interrupted_exchange_and_fallback()
 {
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, Registration, RegistrationKind, ServiceBefore, ServiceManager,
        ServiceManagerKind, SystemRegistration,
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HealthyDocs;
    impl DocsProbe for HealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct InMemoryManager {
        resolv: PathBuf,
        running: AtomicBool,
        enabled: AtomicBool,
        boot_id: String,
    }
    impl ServiceManager for InMemoryManager {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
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
            Ok(SystemRegistration::Missing)
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.enabled.load(Ordering::SeqCst))
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.running.load(Ordering::SeqCst))
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            startup_check_at(&self.boot_id, now())?;
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                std::process::id()
            } else {
                0
            })
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            before: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            self.enabled.store(before.enabled, Ordering::SeqCst);
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    for use_exchange in [true, false] {
        let mut fixture = Fixture::new();
        transaction::workspace::select(&mut fixture.tx);
        fixture.tx.phase = Phase::Activating;
        fixture.tx.systemd_before = Some(ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some(
                    fixture
                        .root
                        .canonical
                        .join("service/landscape-router.service")
                        .display()
                        .to_string(),
                ),
            },
            enabled: true,
            active: true,
            systemd_links: None,
        });
        transaction::begin(&fixture.root, &fixture.tx).unwrap();

        let rel = fixture.root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(rel.join("static")).unwrap();
        std::fs::write(rel.join("landscape-webserver"), b"original-1.2.3-binary").unwrap();
        std::fs::write(rel.join("static/index.html"), b"original-index").unwrap();
        std::fs::write(rel.join("static.zip"), b"original-zip").unwrap();
        std::os::unix::fs::symlink("releases/1.2.3", fixture.root.canonical.join("current"))
            .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("service")).unwrap();
        std::fs::write(
            fixture
                .root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\n",
        )
        .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("data")).unwrap();
        std::fs::write(fixture.root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(fixture.root.canonical.join("data/landscape.toml"), b"").unwrap();
        std::fs::write(
            fixture.root.canonical.join("data/landscape_db.sqlite"),
            b"original-db",
        )
        .unwrap();

        let snapshot: state::InstallState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "layout_version": 2,
            "install_root": fixture.root.install_root,
            "canonical_install_root": fixture.root.canonical,
            "active_version": "1.2.3",
            "assets": {
                "webserver": {"architecture": "x86_64", "sha256": "a".repeat(64), "size": 21},
                "static_archive": {"sha256": "b".repeat(64), "size": 12}
            },
            "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
            "service": {
                "manager": "systemd",
                "registered": true,
                "enabled": true,
                "verified": true,
                "definition_path": "service/landscape-router.service",
                "definition_sha256": "c".repeat(64)
            },
            "last_transaction_id": null,
            "committed_at": now()
        }))
        .unwrap();
        super::super::rollback_util::write_state_snapshot(
            &fixture.root,
            &fixture.tx.transaction_id,
            &snapshot,
        )
        .unwrap();
        prepare_data_recovery(&fixture.root, &fixture.tx).unwrap();
        let workspace = transaction::workspace::prepare(&fixture.root, &fixture.tx).unwrap();
        super::super::rollback_util::move_data_aside(
            &fixture.root.canonical.join("data"),
            &workspace.join("previous-data"),
        )
        .unwrap();
        record_data_saved(&fixture.root, &fixture.tx).unwrap();

        // Simulate crash mid-rebuild_release_from_backup right after RENAME_EXCHANGE or right
        // after fallback displacement (before replaced-release reconciliation ran).
        super::super::rollback_util::plant_interrupted_release_rebuild_for_test(
            &fixture.root,
            &workspace,
            "1.2.3",
            b"provisional-1.2.3-binary",
            use_exchange,
        )
        .unwrap();
        assert!(
            !workspace.join("replaced-release").exists(),
            "interruption occurs before replaced-release exists"
        );
        if use_exchange {
            assert_eq!(
                std::fs::read(rel.join("landscape-webserver")).unwrap(),
                b"provisional-1.2.3-binary"
            );
        } else {
            assert!(
                !rel.exists(),
                "fallback displacement left live release absent"
            );
        }

        let manager = InMemoryManager {
            resolv: fixture.directory.join("resolv.conf"),
            running: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            boot_id: ORIGINAL_BOOT.into(),
        };
        let health = HealthOptions {
            docs: HealthyDocs,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(1),
            stable_duration: std::time::Duration::ZERO,
        };

        super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &fixture.tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(rel.join("landscape-webserver")).unwrap(),
            b"original-1.2.3-binary",
            "same-version rollback_restore must restore original release (use_exchange={use_exchange})"
        );
        assert_eq!(
            std::fs::read(fixture.root.canonical.join("data/landscape_db.sqlite")).unwrap(),
            b"original-db"
        );
        assert!(
            transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            state::load_state(&fixture.root)
                .unwrap()
                .unwrap()
                .active_version,
            "1.2.3"
        );
    }
}

#[tokio::test]
async fn cross_version_rollback_restore_recovers_existing_target_release_after_interrupted_exchange_and_fallback()
 {
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, Registration, RegistrationKind, ServiceBefore, ServiceManager,
        ServiceManagerKind, SystemRegistration,
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HealthyDocs;
    impl DocsProbe for HealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct InMemoryManager {
        resolv: PathBuf,
        running: AtomicBool,
        enabled: AtomicBool,
        boot_id: String,
    }
    impl ServiceManager for InMemoryManager {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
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
            Ok(SystemRegistration::Missing)
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.enabled.load(Ordering::SeqCst))
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.running.load(Ordering::SeqCst))
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            startup_check_at(&self.boot_id, now())?;
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                std::process::id()
            } else {
                0
            })
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            before: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            self.enabled.store(before.enabled, Ordering::SeqCst);
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    for use_exchange in [true, false] {
        let mut fixture = Fixture::new();
        // Cross-version restore: active 1.2.3 restoring onto an already-existing 2.0.0 release.
        fixture.tx.from_version = Some("1.2.3".into());
        fixture.tx.target_version = Some("2.0.0".into());
        fixture.tx.previous_current = Some("releases/1.2.3".into());
        fixture.tx.target_release = Some("releases/2.0.0".into());
        transaction::workspace::select(&mut fixture.tx);
        fixture.tx.phase = Phase::Activating;
        fixture.tx.systemd_before = Some(ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some(
                    fixture
                        .root
                        .canonical
                        .join("service/landscape-router.service")
                        .display()
                        .to_string(),
                ),
            },
            enabled: true,
            active: true,
            systemd_links: None,
        });
        transaction::begin(&fixture.root, &fixture.tx).unwrap();

        let rel_123 = fixture.root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(rel_123.join("static")).unwrap();
        std::fs::write(
            rel_123.join("landscape-webserver"),
            b"original-1.2.3-binary",
        )
        .unwrap();
        std::fs::write(rel_123.join("static/index.html"), b"1.2.3-index").unwrap();
        std::fs::write(rel_123.join("static.zip"), b"1.2.3-zip").unwrap();

        let rel_200 = fixture.root.canonical.join("releases/2.0.0");
        std::fs::create_dir_all(rel_200.join("static")).unwrap();
        std::fs::write(
            rel_200.join("landscape-webserver"),
            b"original-2.0.0-binary",
        )
        .unwrap();
        std::fs::write(rel_200.join("static/index.html"), b"2.0.0-index").unwrap();
        std::fs::write(rel_200.join("static.zip"), b"2.0.0-zip").unwrap();

        std::os::unix::fs::symlink("releases/1.2.3", fixture.root.canonical.join("current"))
            .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("service")).unwrap();
        std::fs::write(
            fixture
                .root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\n",
        )
        .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("data")).unwrap();
        std::fs::write(fixture.root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(fixture.root.canonical.join("data/landscape.toml"), b"").unwrap();
        std::fs::write(
            fixture.root.canonical.join("data/landscape_db.sqlite"),
            b"original-db",
        )
        .unwrap();

        let snapshot: state::InstallState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "layout_version": 2,
            "install_root": fixture.root.install_root,
            "canonical_install_root": fixture.root.canonical,
            "active_version": "1.2.3",
            "assets": {
                "webserver": {"architecture": "x86_64", "sha256": "a".repeat(64), "size": 21},
                "static_archive": {"sha256": "b".repeat(64), "size": 9}
            },
            "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
            "service": {
                "manager": "systemd",
                "registered": true,
                "enabled": true,
                "verified": true,
                "definition_path": "service/landscape-router.service",
                "definition_sha256": "c".repeat(64)
            },
            "last_transaction_id": null,
            "committed_at": now()
        }))
        .unwrap();
        super::super::rollback_util::write_state_snapshot(
            &fixture.root,
            &fixture.tx.transaction_id,
            &snapshot,
        )
        .unwrap();
        prepare_data_recovery(&fixture.root, &fixture.tx).unwrap();
        let workspace = transaction::workspace::prepare(&fixture.root, &fixture.tx).unwrap();
        super::super::rollback_util::move_data_aside(
            &fixture.root.canonical.join("data"),
            &workspace.join("previous-data"),
        )
        .unwrap();
        record_data_saved(&fixture.root, &fixture.tx).unwrap();

        // Interrupt cross-version restore immediately after replacing existing `releases/2.0.0`.
        super::super::rollback_util::plant_interrupted_release_rebuild_for_test(
            &fixture.root,
            &workspace,
            "2.0.0",
            b"provisional-2.0.0-binary",
            use_exchange,
        )
        .unwrap();
        assert!(!workspace.join("replaced-release").exists());

        let manager = InMemoryManager {
            resolv: fixture.directory.join("resolv.conf"),
            running: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            boot_id: ORIGINAL_BOOT.into(),
        };
        let health = HealthOptions {
            docs: HealthyDocs,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(1),
            stable_duration: std::time::Duration::ZERO,
        };

        super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &fixture.tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await
        .unwrap();

        // 1. Active installation restored to 1.2.3.
        assert_eq!(
            std::fs::read_link(fixture.root.canonical.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert_eq!(
            state::load_state(&fixture.root)
                .unwrap()
                .unwrap()
                .active_version,
            "1.2.3"
        );
        assert_eq!(
            std::fs::read(fixture.root.canonical.join("data/landscape_db.sqlite")).unwrap(),
            b"original-db"
        );
        assert!(
            transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );

        // 2. Existing 2.0.0 release must be restored intact, with no `.rebuild-*` leftovers.
        assert_eq!(
            std::fs::read(rel_200.join("landscape-webserver")).unwrap(),
            b"original-2.0.0-binary",
            "cross-version rollback must restore displaced original 2.0.0 release (use_exchange={use_exchange})"
        );
        assert!(!workspace.join("release-rebuild.json").exists());
        assert!(!workspace.join("replaced-release").exists());
        let leftover_temps: Vec<_> = std::fs::read_dir(fixture.root.canonical.join("releases"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(".rebuild-") || name.starts_with(".provisional-")
            })
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "no .rebuild-* or .provisional-* leftovers may remain: {leftover_temps:?}"
        );
    }
}

#[tokio::test]
async fn cross_version_v14_rollback_retry_with_protection_backup_keeps_target_release_intact() {
    use crate::backup::lkb;
    use crate::backup::rollback::RebuildScope;
    use crate::deployment::artifacts::{hash_file, hex};
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, Registration, RegistrationKind, ServiceBefore, ServiceManager,
        ServiceManagerKind, SystemRegistration,
    };
    use sha2::{Digest, Sha256};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HealthyDocs;
    impl DocsProbe for HealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct ToggleStartManager {
        root: PathBuf,
        resolv: PathBuf,
        running: AtomicBool,
        enabled: AtomicBool,
        fail_start: AtomicBool,
        boot_id: String,
    }
    impl ServiceManager for ToggleStartManager {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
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
            Ok(SystemRegistration::Missing)
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.enabled.load(Ordering::SeqCst))
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.running.load(Ordering::SeqCst))
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            startup_check_at(&self.boot_id, now())?;
            if self.fail_start.load(Ordering::SeqCst) {
                return Err(InstallError::Systemd("simulated start failure".into()));
            }
            let data = self.root.join("data");
            std::fs::create_dir_all(&data).map_err(InstallError::Io)?;
            std::fs::write(data.join("landscape_init.lock"), b"").map_err(InstallError::Io)?;
            std::fs::write(data.join("landscape.toml"), b"").map_err(InstallError::Io)?;
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                std::process::id()
            } else {
                0
            })
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            before: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            self.enabled.store(before.enabled, Ordering::SeqCst);
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let setup_legacy_v14_protection_case = |binary_bytes: &[u8]| {
        let mut fixture = Fixture::new();
        // Legacy v14 cross-version restore (1.2.3 -> 2.0.0) without data-recovery.json,
        // missing `previous-data`, valid protection `.lkb` for 1.2.3, empty 1.2.3/static.zip,
        // and intact existing releases/2.0.0.
        fixture.tx.from_version = Some("1.2.3".into());
        fixture.tx.target_version = Some("2.0.0".into());
        fixture.tx.previous_current = Some("releases/1.2.3".into());
        fixture.tx.target_release = Some("releases/2.0.0".into());
        fixture.tx.no_backup = false;
        transaction::workspace::select(&mut fixture.tx);
        fixture.tx.phase = Phase::Activating;
        fixture.tx.systemd_before = Some(ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some(
                    fixture
                        .root
                        .canonical
                        .join("service/landscape-router.service")
                        .display()
                        .to_string(),
                ),
            },
            enabled: true,
            active: true,
            systemd_links: None,
        });

        let backup_src = fixture.directory.join("protection-source");
        std::fs::create_dir_all(backup_src.join("static")).unwrap();
        std::fs::create_dir_all(backup_src.join("geo_tmp")).unwrap();
        std::fs::write(backup_src.join("landscape-webserver"), binary_bytes).unwrap();
        std::fs::write(backup_src.join("static/index.html"), b"rebuilt-1.2.3-index").unwrap();
        std::fs::write(backup_src.join("geo_tmp/geo.dat"), b"geo").unwrap();
        let protection_ref = lkb::create_backup(
            &layout::territory_backups_dir(),
            &semver::Version::new(1, 2, 3),
            "x86_64",
            &backup_src.join("landscape-webserver"),
            "version = \"1.2.3\"\n",
            &backup_src.join("static"),
            &backup_src.join("geo_tmp"),
            "protection backup",
            false,
            None,
        )
        .unwrap();
        fixture.tx.backup = Some(protection_ref);
        transaction::begin(&fixture.root, &fixture.tx).unwrap();

        let rel_123 = fixture.root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(rel_123.join("static")).unwrap();
        std::fs::write(rel_123.join("landscape-webserver"), b"damaged-1.2.3-bin").unwrap();
        std::fs::write(rel_123.join("static/index.html"), b"old-idx").unwrap();
        std::fs::write(rel_123.join("static.zip"), b"").unwrap();

        let rel_200 = fixture.root.canonical.join("releases/2.0.0");
        std::fs::create_dir_all(rel_200.join("static")).unwrap();
        std::fs::write(
            rel_200.join("landscape-webserver"),
            b"original-2.0.0-binary",
        )
        .unwrap();
        std::fs::write(rel_200.join("static/index.html"), b"2.0.0-index").unwrap();
        std::fs::write(rel_200.join("static.zip"), b"2.0.0-zip").unwrap();

        std::os::unix::fs::symlink("releases/2.0.0", fixture.root.canonical.join("current"))
            .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("service")).unwrap();
        std::fs::write(
            fixture
                .root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\n",
        )
        .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("data")).unwrap();
        std::fs::write(
            fixture.root.canonical.join("data/landscape_db.sqlite"),
            b"provisional-db",
        )
        .unwrap();

        let bin_sha = hex(&Sha256::digest(binary_bytes));
        let snapshot: state::InstallState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "layout_version": 2,
            "install_root": fixture.root.install_root,
            "canonical_install_root": fixture.root.canonical,
            "active_version": "1.2.3",
            "assets": {
                "webserver": {"architecture": "x86_64", "sha256": bin_sha, "size": binary_bytes.len()},
                "static_archive": {"sha256": "b".repeat(64), "size": 9}
            },
            "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
            "service": {
                "manager": "systemd",
                "registered": true,
                "enabled": true,
                "verified": true,
                "definition_path": "service/landscape-router.service",
                "definition_sha256": "c".repeat(64)
            },
            "last_transaction_id": null,
            "committed_at": now()
        }))
        .unwrap();
        super::super::rollback_util::write_state_snapshot(
            &fixture.root,
            &fixture.tx.transaction_id,
            &snapshot,
        )
        .unwrap();
        let workspace = transaction::workspace::prepare(&fixture.root, &fixture.tx).unwrap();
        (fixture, workspace, rel_123, rel_200)
    };

    let health = HealthOptions {
        docs: HealthyDocs,
        ports: Vec::new(),
        startup_timeout: std::time::Duration::from_secs(1),
        stable_duration: std::time::Duration::ZERO,
    };

    // Part A: First rollback rebuilds 1.2.3 from the protection backup, then fails at service
    // startup. Retrying rollback must NOT overwrite releases/2.0.0 with the displaced 1.2.3.
    {
        let rebuilt_bin = b"rebuilt-1.2.3-from-lkb";
        let (fixture, workspace, rel_123, rel_200) = setup_legacy_v14_protection_case(rebuilt_bin);
        let manager = ToggleStartManager {
            root: fixture.root.canonical.clone(),
            resolv: fixture.directory.join("resolv.conf"),
            running: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            fail_start: AtomicBool::new(true),
            boot_id: ORIGINAL_BOOT.into(),
        };

        let first = super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &fixture.tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await;
        assert!(matches!(first, Err(InstallError::Systemd(_))));
        assert!(
            workspace.join("replaced-release-rollback").is_dir(),
            "protection rollback must archive displaced 1.2.3 into replaced-release-rollback"
        );
        assert!(
            !workspace.join("replaced-release").exists(),
            "protection rollback must not pollute forward restore's replaced-release slot"
        );
        assert_eq!(
            std::fs::read(rel_200.join("landscape-webserver")).unwrap(),
            b"original-2.0.0-binary"
        );

        // Retry with service start succeeding.
        manager.fail_start.store(false, Ordering::SeqCst);
        let on_disk_tx = transaction::find_unfinished(&fixture.root)
            .unwrap()
            .expect("v14 rollback failure must stay in RollingBack for retry");
        assert_eq!(on_disk_tx.phase, Phase::RollingBack);

        super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &on_disk_tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_link(fixture.root.canonical.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert_eq!(
            std::fs::read(rel_123.join("landscape-webserver")).unwrap(),
            rebuilt_bin
        );
        let (disk_static_sha, disk_static_size) = hash_file(&rel_123.join("static.zip")).unwrap();
        assert!(disk_static_size > 0);
        let committed = state::load_state(&fixture.root).unwrap().unwrap();
        assert_eq!(committed.active_version, "1.2.3");
        assert_eq!(committed.assets.static_archive.sha256, disk_static_sha);
        assert_eq!(committed.assets.static_archive.size, disk_static_size);
        assert_eq!(
            std::fs::read(rel_200.join("landscape-webserver")).unwrap(),
            b"original-2.0.0-binary",
            "retrying cross-version v14 rollback must leave releases/2.0.0 intact"
        );
        assert!(
            transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
    }

    // Part B: Interrupted protection-backup rebuild right before removing
    // `release-rebuild-rollback.json` (both RENAME_EXCHANGE and Fallback displacement).
    // Retrying rollback must not fail with version mismatch in `restore_replaced_target_release`,
    // must reconcile the protection rollback marker, and must keep `releases/2.0.0` intact.
    for use_exchange in [true, false] {
        let rebuilt_bin = b"rebuilt-1.2.3-after-marker-crash";
        let (fixture, workspace, rel_123, rel_200) = setup_legacy_v14_protection_case(rebuilt_bin);
        super::super::rollback_util::plant_interrupted_release_rebuild_in_scope_for_test(
            &fixture.root,
            &workspace,
            "1.2.3",
            rebuilt_bin,
            use_exchange,
            RebuildScope::RestoreProtectionRollback,
        )
        .unwrap();
        assert!(workspace.join("release-rebuild-rollback.json").exists());
        assert!(!workspace.join("release-rebuild.json").exists());

        let manager = ToggleStartManager {
            root: fixture.root.canonical.clone(),
            resolv: fixture.directory.join("resolv.conf"),
            running: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            fail_start: AtomicBool::new(false),
            boot_id: ORIGINAL_BOOT.into(),
        };

        super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &fixture.tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_link(fixture.root.canonical.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert_eq!(
            std::fs::read(rel_123.join("landscape-webserver")).unwrap(),
            rebuilt_bin
        );
        assert_eq!(
            std::fs::read(rel_200.join("landscape-webserver")).unwrap(),
            b"original-2.0.0-binary",
            "retrying after interrupted protection-rollback marker must keep 2.0.0 intact (use_exchange={use_exchange})"
        );
        assert!(!workspace.join("release-rebuild-rollback.json").exists());
        assert!(
            workspace.join("replaced-release-rollback").is_dir(),
            "interrupted protection-rollback displaced 1.2.3 must be archived in replaced-release-rollback"
        );
        assert!(
            transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn restore_preflight_rejects_file_and_symlink_target_before_stopping_service() {
    use crate::backup::lkb;
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, ServiceBefore, ServiceManager, ServiceManagerKind, SystemRegistration,
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct HealthyDocs;
    impl DocsProbe for HealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct PanicOnStopManager {
        origin: PathBuf,
        resolv: PathBuf,
        stop_calls: AtomicUsize,
    }
    impl ServiceManager for PanicOnStopManager {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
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
            Ok(true)
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(true)
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok("active".into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("start() must not be called when release target is invalid");
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            panic!("stop() must not be called when release target is invalid");
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("restart() must not be called");
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(std::process::id())
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            _: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let fixture = Fixture::new();
    let releases = fixture.root.canonical.join("releases");
    std::fs::create_dir_all(releases.join("1.2.3/static")).unwrap();
    std::fs::write(releases.join("1.2.3/landscape-webserver"), b"v1.2.3").unwrap();
    std::fs::write(releases.join("1.2.3/static/index.html"), b"idx").unwrap();
    std::fs::write(releases.join("1.2.3/static.zip"), b"zip").unwrap();
    std::os::unix::fs::symlink("releases/1.2.3", fixture.root.canonical.join("current")).unwrap();
    std::fs::create_dir_all(fixture.root.canonical.join("service")).unwrap();
    let unit_origin = fixture
        .root
        .canonical
        .join("service/landscape-router.service");
    std::fs::write(&unit_origin, b"[Unit]\n").unwrap();
    std::fs::create_dir_all(fixture.root.canonical.join("data")).unwrap();

    // Build a valid 2.0.0 target backup `.lkb`.
    let src = fixture.directory.join("target-2.0.0-source");
    std::fs::create_dir_all(src.join("static")).unwrap();
    std::fs::create_dir_all(src.join("geo_tmp")).unwrap();
    std::fs::write(
        src.join("landscape-webserver"),
        crate::package::tests::synthetic_elf(62),
    )
    .unwrap();
    std::fs::write(src.join("static/index.html"), b"2.0.0-idx").unwrap();
    let target_backup = lkb::create_backup(
        &layout::territory_backups_dir(),
        &semver::Version::new(2, 0, 0),
        "x86_64",
        &src.join("landscape-webserver"),
        "version = \"2.0.0\"\n",
        &src.join("static"),
        &src.join("geo_tmp"),
        "target 2.0.0",
        false,
        None,
    )
    .unwrap();

    let installed: state::InstallState = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "layout_version": 2,
        "install_root": fixture.root.install_root,
        "canonical_install_root": fixture.root.canonical,
        "active_version": "1.2.3",
        "assets": {
            "webserver": {"architecture": "x86_64", "sha256": "a".repeat(64), "size": 6},
            "static_archive": {"sha256": "b".repeat(64), "size": 3}
        },
        "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
        "service": {
            "manager": "systemd",
            "registered": true,
            "enabled": true,
            "verified": true,
            "definition_path": "service/landscape-router.service",
            "definition_sha256": "c".repeat(64)
        },
        "last_transaction_id": null,
        "committed_at": now()
    }))
    .unwrap();

    let manager = PanicOnStopManager {
        origin: unit_origin,
        resolv: fixture.directory.join("resolv.conf"),
        stop_calls: AtomicUsize::new(0),
    };
    let health = HealthOptions {
        docs: HealthyDocs,
        ports: Vec::new(),
        startup_timeout: std::time::Duration::from_secs(1),
        stable_duration: std::time::Duration::ZERO,
    };
    let args = super::super::RestoreArgs {
        backup_id: Some(target_backup.backup_id.clone()),
        file_path: None,
        allow_no_backup: true,
        yes: true,
        console_confirmed: true,
    };
    let no_token = || Err(InstallError::Preflight("skip export".into()));
    let yes = |_: &str| Ok(true);
    let options = super::super::RestoreOptions {
        export_base_url: "http://127.0.0.1:0".into(),
        token: &no_token,
        confirm: &yes,
        health: &health,
    };

    // (a) Regular file at releases/2.0.0 rejected in preflight before stopping service.
    let target_path = releases.join("2.0.0");
    std::fs::write(&target_path, b"stray-file").unwrap();
    let err = super::super::restore_version(&fixture.root, &installed, &manager, &args, &options)
        .await
        .unwrap_err();
    assert!(matches!(err, InstallError::Preflight(_)), "got {err:?}");
    assert_eq!(manager.stop_calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&target_path).unwrap(), b"stray-file");
    assert!(
        transaction::find_unfinished(&fixture.root)
            .unwrap()
            .is_none()
    );

    // (b) Symlink at releases/2.0.0 rejected in preflight before stopping service.
    std::fs::remove_file(&target_path).unwrap();
    let outside_dir = fixture.directory.join("outside-target");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("marker"), b"keep").unwrap();
    std::os::unix::fs::symlink(&outside_dir, &target_path).unwrap();
    let err = super::super::restore_version(&fixture.root, &installed, &manager, &args, &options)
        .await
        .unwrap_err();
    assert!(matches!(err, InstallError::Preflight(_)), "got {err:?}");
    assert_eq!(manager.stop_calls.load(Ordering::SeqCst), 0);
    assert!(
        std::fs::symlink_metadata(&target_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(outside_dir.join("marker")).unwrap(), b"keep");
    assert!(
        transaction::find_unfinished(&fixture.root)
            .unwrap()
            .is_none()
    );

    // (c) Defense in depth: symlink planted AFTER prepare_restore is rejected by restore_prepared
    //     before stopping the service and marks the transaction failed cleanly.
    std::fs::remove_file(&target_path).unwrap();
    let prepared = super::super::prepare_restore(&fixture.root, &installed, &args).unwrap();
    std::os::unix::fs::symlink(&outside_dir, &target_path).unwrap();
    let err = super::super::restore_prepared(
        &fixture.root,
        &installed,
        &manager,
        &args,
        &options,
        prepared,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, InstallError::Preflight(_)), "got {err:?}");
    assert_eq!(manager.stop_calls.load(Ordering::SeqCst), 0);
    assert!(
        std::fs::symlink_metadata(&target_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        transaction::find_unfinished(&fixture.root)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn legacy_v9_rollback_retry_resumes_interrupted_protection_rebuild_instead_of_dangling_current()
 {
    use crate::backup::lkb;
    use crate::backup::rollback::RebuildScope;
    use crate::deployment::artifacts::{hash_file, hex};
    use crate::service::health::{DocsProbe, HealthOptions};
    use crate::service::manager::{
        Availability, Registration, RegistrationKind, ServiceBefore, ServiceManager,
        ServiceManagerKind, SystemRegistration,
    };
    use sha2::{Digest, Sha256};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HealthyDocs;
    impl DocsProbe for HealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct InactiveMemoryManager {
        resolv: PathBuf,
        enabled: AtomicBool,
    }
    impl ServiceManager for InactiveMemoryManager {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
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
            Ok(SystemRegistration::Missing)
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            Ok(())
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.enabled.load(Ordering::SeqCst))
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.enabled.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(false)
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok("inactive".into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("inactive service must not be started during rollback");
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            Ok(())
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("inactive service must not be restarted");
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(0)
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            before: &ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            self.enabled.store(before.enabled, Ordering::SeqCst);
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let health = HealthOptions {
        docs: HealthyDocs,
        ports: Vec::new(),
        startup_timeout: std::time::Duration::from_secs(1),
        stable_duration: std::time::Duration::ZERO,
    };

    // Test both interruption points on a legacy v9 transaction with an inactive service:
    // (a) interrupted during protection fallback displacement (empty `data` created, `releases/1.2.3`
    //     displaced to `.rebuild-1.2.3-*.displaced`, `release-rebuild-rollback.json` on disk);
    // (b) interrupted right after recording `protection-rollback.intent` and creating empty `data`
    //     before writing `release-rebuild-rollback.json` (with `releases/1.2.3` missing).
    for interrupt_after_displacement in [true, false] {
        let mut fixture = Fixture::new();
        let rebuilt_bin = b"rebuilt-v9-1.2.3-binary";
        fixture.tx.schema_version = 9;
        fixture.tx.restore_confirmation = None;
        fixture.tx.from_version = Some("1.2.3".into());
        fixture.tx.target_version = Some("2.0.0".into());
        fixture.tx.previous_current = Some("releases/1.2.3".into());
        fixture.tx.target_release = Some("releases/2.0.0".into());
        fixture.tx.no_backup = false;
        fixture.tx.phase = Phase::RollingBack;
        transaction::workspace::select(&mut fixture.tx);
        fixture.tx.systemd_before = Some(ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some(
                    fixture
                        .root
                        .canonical
                        .join("service/landscape-router.service")
                        .display()
                        .to_string(),
                ),
            },
            enabled: false,
            active: false,
            systemd_links: None,
        });

        let backup_src = fixture.directory.join("v9-protection-source");
        std::fs::create_dir_all(backup_src.join("static")).unwrap();
        std::fs::create_dir_all(backup_src.join("geo_tmp")).unwrap();
        std::fs::write(backup_src.join("landscape-webserver"), rebuilt_bin).unwrap();
        std::fs::write(backup_src.join("static/index.html"), b"v9-rebuilt-index").unwrap();
        std::fs::write(backup_src.join("geo_tmp/geo.dat"), b"v9-geo").unwrap();
        let protection_ref = lkb::create_backup(
            &layout::territory_backups_dir(),
            &semver::Version::new(1, 2, 3),
            "x86_64",
            &backup_src.join("landscape-webserver"),
            "version = \"1.2.3\"\nrestored_from = \"v9-protection\"\n",
            &backup_src.join("static"),
            &backup_src.join("geo_tmp"),
            "v9 protection backup",
            false,
            None,
        )
        .unwrap();
        fixture.tx.backup = Some(protection_ref);
        transaction::begin(&fixture.root, &fixture.tx).unwrap();

        let rel_123 = fixture.root.canonical.join("releases/1.2.3");
        let rel_200 = fixture.root.canonical.join("releases/2.0.0");
        std::fs::create_dir_all(rel_200.join("static")).unwrap();
        std::fs::write(
            rel_200.join("landscape-webserver"),
            b"original-2.0.0-binary",
        )
        .unwrap();
        std::fs::write(rel_200.join("static/index.html"), b"2.0.0-index").unwrap();
        std::fs::write(rel_200.join("static.zip"), b"2.0.0-zip").unwrap();
        std::os::unix::fs::symlink("releases/2.0.0", fixture.root.canonical.join("current"))
            .unwrap();
        std::fs::create_dir_all(fixture.root.canonical.join("service")).unwrap();
        std::fs::write(
            fixture
                .root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\n",
        )
        .unwrap();

        let bin_sha = hex(&Sha256::digest(rebuilt_bin));
        let snapshot: state::InstallState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "layout_version": 2,
            "install_root": fixture.root.install_root,
            "canonical_install_root": fixture.root.canonical,
            "active_version": "1.2.3",
            "assets": {
                "webserver": {"architecture": "x86_64", "sha256": bin_sha, "size": rebuilt_bin.len()},
                "static_archive": {"sha256": "b".repeat(64), "size": 9}
            },
            "initialization": {"status": "complete", "lock_present": true, "initialized_at": now()},
            "service": {
                "manager": "systemd",
                "registered": true,
                "enabled": false,
                "verified": true,
                "definition_path": "service/landscape-router.service",
                "definition_sha256": "c".repeat(64)
            },
            "last_transaction_id": null,
            "committed_at": now()
        }))
        .unwrap();
        super::super::rollback_util::write_state_snapshot(
            &fixture.root,
            &fixture.tx.transaction_id,
            &snapshot,
        )
        .unwrap();
        let workspace = transaction::workspace::prepare(&fixture.root, &fixture.tx).unwrap();
        assert!(!workspace.join("previous-data").exists());

        // Simulate Attempt 1 having already created the empty `data` directory via `move_data_aside`.
        std::fs::create_dir_all(fixture.root.canonical.join("data")).unwrap();

        if interrupt_after_displacement {
            // Seed damaged 1.2.3 and simulate Fallback displacement interruption with
            // `release-rebuild-rollback.json` on disk (without even requiring intent file).
            std::fs::create_dir_all(rel_123.join("static")).unwrap();
            std::fs::write(rel_123.join("landscape-webserver"), b"damaged-1.2.3").unwrap();
            std::fs::write(rel_123.join("static/index.html"), b"old").unwrap();
            std::fs::write(rel_123.join("static.zip"), b"").unwrap();
            super::super::rollback_util::plant_interrupted_release_rebuild_in_scope_for_test(
                &fixture.root,
                &workspace,
                "1.2.3",
                rebuilt_bin,
                false,
                RebuildScope::RestoreProtectionRollback,
            )
            .unwrap();
            assert!(!rel_123.exists(), "fallback displacement left 1.2.3 absent");
            assert!(workspace.join("release-rebuild-rollback.json").exists());
        } else {
            // Interrupted right after recording durable intent and creating empty `data`,
            // while `releases/1.2.3` is absent and no rebuild marker exists yet.
            super::super::rollback_util::record_protection_rollback_intent(&workspace).unwrap();
            assert!(!rel_123.exists());
            assert!(workspace.join("protection-rollback.intent").exists());
        }

        let manager = InactiveMemoryManager {
            resolv: fixture.directory.join("resolv.conf"),
            enabled: AtomicBool::new(false),
        };

        super::super::rollback::rollback_restore_in_boot(
            &fixture.root,
            &fixture.tx,
            &manager,
            &health,
            ORIGINAL_BOOT,
        )
        .await
        .unwrap();

        // Must NOT leave dangling `current`: `releases/1.2.3` must be fully rebuilt from `.lkb`.
        assert_eq!(
            std::fs::read_link(fixture.root.canonical.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert!(
            rel_123.is_dir(),
            "current must not dangle after legacy v9 protection rollback retry (interrupt_after_displacement={interrupt_after_displacement})"
        );
        assert_eq!(
            std::fs::read(rel_123.join("landscape-webserver")).unwrap(),
            rebuilt_bin
        );
        assert_eq!(
            std::fs::read(rel_123.join("static/index.html")).unwrap(),
            b"v9-rebuilt-index"
        );
        let (disk_static_sha, disk_static_size) = hash_file(&rel_123.join("static.zip")).unwrap();
        assert!(disk_static_size > 0);
        assert_eq!(
            std::fs::read_to_string(fixture.root.canonical.join("data/landscape_init.toml"))
                .unwrap(),
            "version = \"1.2.3\"\nrestored_from = \"v9-protection\"\n"
        );
        let committed = state::load_state(&fixture.root).unwrap().unwrap();
        assert_eq!(committed.active_version, "1.2.3");
        assert_eq!(committed.assets.static_archive.sha256, disk_static_sha);
        assert_eq!(committed.assets.static_archive.size, disk_static_size);
        assert!(!committed.service.verified);
        assert_eq!(
            std::fs::read(rel_200.join("landscape-webserver")).unwrap(),
            b"original-2.0.0-binary",
            "existing 2.0.0 release must remain intact"
        );
        assert!(!workspace.join("protection-rollback.intent").exists());
        assert!(!workspace.join("release-rebuild-rollback.json").exists());
        assert!(
            transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
    }
}
