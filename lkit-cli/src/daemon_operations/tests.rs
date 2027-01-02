use super::*;
use crate::deployment::root::normalize_install_root;

#[test]
fn cli_message_waits_for_the_uninstall_outcome_even_when_the_receipt_arrives_first() {
    let fixture = Fixture::new();
    let mut record = fixture.submit();
    record.status = Status::Running;
    record.message = Some("progress".into());
    assert_eq!(cli_message(&record), Some("progress"));
    record.kind = Kind::Uninstall;
    record.message = Some("removed version".into());
    assert_eq!(cli_message(&record), None);
    record.status = Status::Succeeded;
    assert_eq!(cli_message(&record), Some("removed version"));
    record.status = Status::Failed;
    record.message = Some("uninstall failed".into());
    assert_eq!(cli_message(&record), Some("uninstall failed"));
}

#[test]
fn cli_progress_only_shows_available_byte_counts() {
    let fixture = Fixture::new();
    let mut record = fixture.submit();
    assert_eq!(cli_progress(&record), "Queued Checking");
    record.status = Status::Running;
    record.stage = Stage::Downloading;
    record.downloaded_bytes = 42;
    assert_eq!(cli_progress(&record), "Running Downloading 42 bytes");
    record.total_bytes = Some(100);
    assert_eq!(cli_progress(&record), "Running Downloading 42 / 100 bytes");
}

pub(super) struct Fixture {
    _guard: layout::TerritoryOverride,
    _reader: std::fs::File,
    dir: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("lkit-operations-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            _guard: layout::test_territory(&dir.join("territory")),
            _reader: crate::daemon::test_queue_reader(),
            dir,
        }
    }
    fn submit(&self) -> Record {
        submit(self.dir.join("landscape").to_string_lossy().into_owned()).unwrap()
    }
    fn transaction(&self, record: &mut Record) -> transaction::TransactionFile {
        let root = normalize_install_root(&self.dir.join("landscape")).unwrap();
        let mut tx =
            transaction::TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0))
                .unwrap();
        tx.schema_version = 6;
        tx.operation = transaction::Operation::RepairService;
        tx.target_release = None;
        tx.systemd_before = Some(crate::service::manager::ServiceBefore {
            systemd_links: None,
            active: false,
            enabled: false,
            registration: crate::service::manager::Registration {
                kind: crate::service::manager::RegistrationKind::Missing,
                target: None,
            },
        });
        associate(record, &tx).unwrap();
        tx
    }
    pub(super) fn write_tx(&self, tx: &transaction::TransactionFile) {
        std::fs::create_dir_all(layout::territory_transactions_dir()).unwrap();
        std::fs::write(
            layout::territory_transactions_dir().join(format!("{}.json", tx.transaction_id)),
            serde_json::to_vec(tx).unwrap(),
        )
        .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn fifo_cancellation_and_terminal_records_are_never_executed_twice() {
    let f = Fixture::new();
    let first = f.submit();
    let second = f.submit();
    let third = f.submit();
    assert_eq!(cancel(&second.id).unwrap().status, Status::Cancelled);
    let mut calls = vec![];
    for _ in 0..4 {
        execute_next(|r| {
            calls.push(r.id.clone());
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(calls, vec![first.id.clone(), third.id.clone()]);
    assert_eq!(read(&first.id).unwrap().status, Status::Succeeded);
    assert_eq!(read(&second.id).unwrap().status, Status::Cancelled);
    assert!(cancel(&first.id).is_err());
    assert_eq!(
        std::fs::metadata(directory()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(path(&first.id).unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
#[test]
fn running_operation_blocks_claim_and_rejects_cancel_but_allows_queries() {
    let f = Fixture::new();
    let first = f.submit();
    f.submit();
    let record = claim().unwrap().unwrap();
    assert_eq!(record.id, first.id);
    assert!(claim().unwrap().is_none());
    assert!(cancel(&first.id).is_err());
    let _lock = lock::acquire_install_lock().unwrap();
    assert_eq!(list().unwrap().len(), 2);
    assert_eq!(read(&first.id).unwrap().status, Status::Running);
}
#[test]
fn crash_before_transaction_is_interrupted_without_replay() {
    let f = Fixture::new();
    f.submit();
    let mut record = claim().unwrap().unwrap();
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Interrupted);
    assert!(!execute_next(|_| panic!("must not replay")).unwrap());
}

#[test]
fn restart_keeps_a_partial_backup_receipt_without_replaying_the_create() {
    use crate::service::{host_network::TestInitManager, manager::ServiceManagerKind};

    let f = Fixture::new();
    let manager = TestInitManager::new(ServiceManagerKind::Openrc, &f.dir.join("etc"));
    let runtime = InstallRuntime::with_test_manager(Box::new(manager));
    let queued = maintenance::submit(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        "a".repeat(64),
        maintenance::Action::Create {
            remark: String::new(),
        },
    )
    .unwrap();
    let mut claimed = claim().unwrap().unwrap();
    let backup = "20260101-000000-1234abcd";
    claimed.maintenance.as_mut().unwrap().created_backup_id = Some(backup.into());
    claimed.revision += 1;
    save(&claimed).unwrap();

    // Simulate restart between publishing the archive ID and recording success.
    assert!(!process_one(&runtime).unwrap());
    let receipt = read(&queued.id).unwrap();
    assert_eq!(receipt.status, Status::Interrupted);
    assert_eq!(
        receipt.maintenance.unwrap().created_backup_id.as_deref(),
        Some(backup)
    );
    assert!(!process_one(&runtime).unwrap());
    assert_eq!(read(&queued.id).unwrap().revision, receipt.revision);
    assert_eq!(list().unwrap().len(), 1);
}

#[test]
fn association_is_durable_before_transaction_exists_and_missing_transaction_is_interrupted() {
    let f = Fixture::new();
    f.submit();
    let mut record = claim().unwrap().unwrap();
    let tx = f.transaction(&mut record);
    assert_eq!(
        read(&record.id).unwrap().transaction_id.as_deref(),
        Some(tx.transaction_id.as_str())
    );
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Interrupted);
}
#[test]
fn crash_after_commit_or_rollback_uses_transaction_and_never_replays() {
    for (phase, expected) in [
        (transaction::Phase::Committed, Status::Succeeded),
        (transaction::Phase::RolledBack, Status::Failed),
        (transaction::Phase::Failed, Status::Failed),
    ] {
        let f = Fixture::new();
        f.submit();
        let mut record = claim().unwrap().unwrap();
        let mut tx = f.transaction(&mut record);
        tx.phase = phase;
        f.write_tx(&tx);
        reconcile(&mut record, None).unwrap();
        assert_eq!(record.status, expected, "{:?}", record.message);
        assert!(!execute_next(|_| panic!("must not replay")).unwrap());
    }
}
#[test]
fn unfinished_transaction_blocks_new_work_until_recovery_commits() {
    let f = Fixture::new();
    f.submit();
    let mut record = claim().unwrap().unwrap();
    f.submit();
    let mut tx = f.transaction(&mut record);
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Recovering);
    assert!(!execute_next(|_| panic!("must wait for recovery")).unwrap());
    tx.phase = transaction::Phase::Committed;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Succeeded);
    let mut count = 0;
    assert!(
        execute_next(|_| {
            count += 1;
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(count, 1);
}
#[test]
fn corrupt_or_foreign_transaction_cannot_be_reported_as_success() {
    let f = Fixture::new();
    f.submit();
    let mut record = claim().unwrap().unwrap();
    let mut tx = f.transaction(&mut record);
    tx.phase = transaction::Phase::Committed;
    tx.canonical_install_root = "/another/installation".into();
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Recovering);
    assert_eq!(observed_outcome(&record), Some((6, false)));
    let path = layout::territory_transactions_dir().join(format!("{}.json", tx.transaction_id));
    std::fs::write(path, "broken").unwrap();
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Recovering);
    assert_eq!(
        observed_outcome(&read(&record.id).unwrap()),
        Some((6, false))
    );
    assert!(record.message.as_deref().unwrap().contains(".json"));
    assert!(claim().unwrap().is_none());
    tx.canonical_install_root.clone_from(&record.install_root);
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(observed_outcome(&record), Some((0, false)));
}
#[test]
fn live_failure_is_terminal_and_committed_evidence_wins_over_returned_error() {
    let f = Fixture::new();
    let first = f.submit();
    execute_next(|_| Err(error("preflight rejected"))).unwrap();
    assert_eq!(read(&first.id).unwrap().status, Status::Failed);
    let second = f.submit();
    execute_next(|r| {
        let mut tx = f.transaction(r);
        tx.phase = transaction::Phase::Committed;
        f.write_tx(&tx);
        Err(error("late failure"))
    })
    .unwrap();
    assert_eq!(read(&second.id).unwrap().status, Status::Succeeded);
}
#[test]
fn queue_skips_corrupt_and_unreadable_records_and_runs_valid_work() {
    let f = Fixture::new();
    let record = f.submit();
    let unreadable = f.submit();
    let valid = f.submit();
    assert!(read("../state").is_err());
    assert!(cancel("../state").is_err());
    std::fs::write(path(&record.id).unwrap(), b"broken").unwrap();
    let file = path(&unreadable.id).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(file).unwrap();
    assert!(read(&record.id).is_err());
    assert!(
        execute_next(|r| {
            assert_eq!(r.id, valid.id);
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(read(&valid.id).unwrap().status, Status::Succeeded);
}

fn asset_request() -> AssetRequest {
    AssetRequest {
        version: "1.2.3".into(),
        state_identity: "a".repeat(64),
        repository: None,
        official: false,
        replace_sha256: None,
    }
}
fn queued_asset(f: &Fixture, kind: Kind) -> Record {
    submit_request(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        kind,
        Some(asset_request()),
    )
    .unwrap()
}
fn preparing_asset(f: &Fixture, record: &mut Record) -> transaction::TransactionFile {
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx = transaction::TransactionFile::new_repair_static(&root).unwrap();
    tx.schema_version = 7;
    associate(record, &tx).unwrap();
    transaction::begin(&root, &tx).unwrap();
    tx
}
#[test]
fn typed_requests_validate_payloads_and_preserve_repository_choices() {
    use crate::deployment::plan::RepositoryChoice;
    let f = Fixture::new();
    assert!(submit_request(f.dir.to_string_lossy().into_owned(), Kind::Binary, None).is_err());
    assert!(validate_request(Kind::Service, Some(&asset_request())).is_err());
    let mut invalid = asset_request();
    invalid.official = true;
    assert!(validate_request(Kind::Binary, Some(&invalid)).is_err());
    for choice in [
        None,
        Some(RepositoryChoice::Mirror),
        Some(RepositoryChoice::Github(
            "landscape-router/landscape".into(),
        )),
        Some(RepositoryChoice::Http(
            "https://example.com/repository".into(),
        )),
    ] {
        let request = AssetRequest {
            repository: choice.clone(),
            ..asset_request()
        };
        let record = submit_request(
            f.dir.to_string_lossy().into_owned(),
            Kind::Static,
            Some(request),
        )
        .unwrap();
        assert_eq!(read(&record.id).unwrap().assets.unwrap().repository, choice);
    }
    assert!(
        serde_json::from_str::<AssetRequest>(
            r#"{"version":"1.2.3","repository":null,"official":false,"argv":["shell"]}"#
        )
        .is_err()
    );
}
#[test]
fn cancellation_wins_before_preparation_and_cannot_be_overwritten() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    let mut record = claim().unwrap().unwrap();
    let tx = preparing_asset(&f, &mut record);
    set_stage(&record.id, Stage::Downloading).unwrap();
    set_progress(&record.id, 3, 10).unwrap();
    let accepted = cancel(&record.id).unwrap();
    assert!(accepted.cancel_requested);
    assert_eq!(
        (accepted.downloaded_bytes, accepted.total_bytes),
        (3, Some(10))
    );
    assert_eq!(cancel(&record.id).unwrap().revision, accepted.revision);
    assert_eq!(accepted.status, Status::Running);
    // The download may report one more sample before it observes cancellation.
    set_progress(&record.id, 5, 10).unwrap();
    assert!(set_stage(&record.id, Stage::Preparing).is_err());
    let dir = layout::territory_transactions_dir().join(&tx.transaction_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("partial"), "partial").unwrap();
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Cancelled);
    assert_eq!(record.exit_code, Some(130));
    assert!(record.cancel_cleaned);
    let saved = read(&record.id).unwrap();
    assert_eq!((saved.downloaded_bytes, saved.total_bytes), (5, Some(10)));
    assert_eq!(live_download_progress(&record.id), None);
    assert!(!dir.exists());
    assert_eq!(cancel(&record.id).unwrap().status, Status::Cancelled);
    assert!(!execute_next(|_| panic!("cancelled request must not execute")).unwrap());
}

#[test]
fn failed_download_keeps_the_last_sample_without_a_stage_transition() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    let mut record = claim().unwrap().unwrap();
    set_stage(&record.id, Stage::Downloading).unwrap();
    set_progress(&record.id, 17, 0).unwrap();
    reconcile(&mut record, Some(Err("download failed".into()))).unwrap();

    let saved = read(&record.id).unwrap();
    assert_eq!(saved.status, Status::Failed);
    assert_eq!(saved.stage, Stage::Finished);
    assert_eq!((saved.downloaded_bytes, saved.total_bytes), (17, None));
    assert_eq!(live_download_progress(&record.id), None);
    set_progress(&record.id, 20, 25).unwrap();
    assert_eq!(read(&record.id).unwrap().downloaded_bytes, 17);
}

#[test]
fn preparation_wins_before_cancel_and_terminal_progress_is_immutable() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    let mut record = claim().unwrap().unwrap();
    set_stage(&record.id, Stage::Downloading).unwrap();
    let downloading_bytes = std::fs::read(path(&record.id).unwrap()).unwrap();
    set_progress(&record.id, 5, 10).unwrap();
    // Transient download bytes stay in memory without rewriting <id>.json.
    assert_eq!(
        std::fs::read(path(&record.id).unwrap()).unwrap(),
        downloading_bytes
    );
    assert_eq!(live_download_progress(&record.id), Some((5, Some(10))));
    let downloading = read(&record.id).unwrap();
    assert!(downloading.cancellable);
    set_stage(&record.id, Stage::Preparing).unwrap();
    assert_eq!(live_download_progress(&record.id), None);
    let prepared = read(&record.id).unwrap();
    assert_eq!(prepared.downloaded_bytes, 5);
    assert_eq!(prepared.total_bytes, Some(10));
    assert!(cancel(&record.id).is_err());
    reconcile(
        &mut record,
        Some(Err("download complete; preflight rejected".into())),
    )
    .unwrap();
    let before = std::fs::read(path(&record.id).unwrap()).unwrap();
    set_progress(&record.id, 10, 10).unwrap();
    assert_eq!(live_download_progress(&record.id), None);
    assert!(set_stage(&record.id, Stage::Downloading).is_err());
    assert_eq!(std::fs::read(path(&record.id).unwrap()).unwrap(), before);
    assert!(record.revision > downloading.revision);
}

#[test]
fn queue_lock_tightens_broad_permissions_and_rejects_symlinks() {
    let f = Fixture::new();
    let dir = directory();
    // First lock creates directory with 0700.
    let _guard = queue_lock().unwrap();
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    drop(_guard);

    // Broad permissions are tightened back to 0700.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _guard = queue_lock().unwrap();
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    drop(_guard);

    // Symlink in place of operations directory is rejected.
    std::fs::remove_dir_all(&dir).unwrap();
    let outside = f.dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    assert!(queue_lock().is_err());
}

#[tokio::test]
async fn in_memory_cancel_wakes_download_before_disk_fallback_tick() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    queued_asset(&f, Kind::Static);
    let running = claim().unwrap().unwrap();
    let queued_other = list()
        .unwrap()
        .into_iter()
        .find(|r| r.id != running.id)
        .unwrap();
    let id = running.id.clone();

    let cancel_id = id.clone();
    let other_id = queued_other.id.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        cancel(&cancel_id).unwrap();
        // Cancelling a separate queued operation must not clobber the active download's cancel signal.
        cancel(&other_id).unwrap();
    });

    let started = std::time::Instant::now();
    let result = {
        let _guard = crate::workflows::operation_control::enter(&id);
        crate::workflows::operation_control::download(std::future::pending::<
            Result<(), InstallError>,
        >())
        .await
    };
    canceller.await.unwrap();
    assert!(matches!(result, Err(InstallError::UserRefused(_))));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(700),
        "expected immediate in-memory cancel, took {:?}",
        started.elapsed()
    );
}
#[test]
fn interrupted_cancel_retries_cleanup_and_cannot_hide_modified_transactions() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    let mut record = claim().unwrap().unwrap();
    let mut tx = preparing_asset(&f, &mut record);
    set_stage(&record.id, Stage::Downloading).unwrap();
    cancel(&record.id).unwrap();
    set_progress(&record.id, 8, 12).unwrap();
    let dir = layout::territory_transactions_dir().join(&tx.transaction_id);
    std::fs::write(&dir, "cannot remove as directory").unwrap();
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Recovering);
    assert_eq!(read(&record.id).unwrap().downloaded_bytes, 8);
    assert!(!record.cancel_cleaned);
    assert!(claim().unwrap().is_none());
    std::fs::remove_file(&dir).unwrap();
    tx.phase = transaction::Phase::Activating;
    tx.static_backup = Some(transaction::StaticBackupRef {
        path: format!("transactions/{}/static-backup", tx.transaction_id),
        target: "releases/1.2.3/static".into(),
    });
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Recovering);
    tx.phase = transaction::Phase::Preparing;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Cancelled);
    assert_eq!((record.downloaded_bytes, record.total_bytes), (8, Some(12)));
}
#[tokio::test]
async fn cooperative_download_cancellation_drops_the_pending_future() {
    let f = Fixture::new();
    let record = queued_asset(&f, Kind::Static);
    claim().unwrap().unwrap();
    let _control = crate::workflows::operation_control::enter(&record.id);
    let (result, ()) = tokio::join!(
        crate::workflows::operation_control::download(std::future::pending::<
            Result<(), InstallError>,
        >()),
        async {
            tokio::task::yield_now().await;
            cancel(&record.id).unwrap();
        }
    );
    assert!(result.is_err());
    assert!(set_stage(&record.id, Stage::Preparing).is_err());
}

#[test]
fn committed_asset_transaction_is_reported_once_without_reexecuting() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Static);
    let mut record = claim().unwrap().unwrap();
    let mut tx = preparing_asset(&f, &mut record);
    tx.static_backup = Some(transaction::StaticBackupRef {
        path: format!("transactions/{}/static-backup", tx.transaction_id),
        target: "releases/1.2.3/static".into(),
    });
    tx.phase = transaction::Phase::Committed;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Succeeded);
    assert_eq!(record.exit_code, Some(0));
    assert!(!execute_next(|_| panic!("must not execute committed repair")).unwrap());
}

fn queued_switch(f: &Fixture, target: &str) -> Record {
    submit_operation(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        Kind::Switch,
        None,
        Some(SwitchRequest {
            official_frontend: false,
            approval: None,
            from_version: "1.0.0".into(),
            state_identity: "a".repeat(64),
            target: target.into(),
            repository: None,
            accept_service_change: false,
            allow_no_backup: false,
            accept_custom_backend: false,
            no_probe: false,
        }),
    )
    .unwrap()
}
fn trial_record(f: &Fixture) -> (Record, transaction::TransactionFile) {
    let mut r = queued_switch(f, "2.0.0");
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx = transaction::TransactionFile::new_switch(
        &root,
        &semver::Version::new(1, 0, 0),
        &semver::Version::new(2, 0, 0),
    )
    .unwrap();
    tx.schema_version = 15;
    transaction::workspace::select(&mut tx);
    tx.phase = transaction::Phase::RollingBack;
    r.schema_version = 11;
    r.kind = Kind::Custom;
    r.status = Status::AwaitingConfirmation;
    r.transaction_id = Some(tx.transaction_id.clone());
    r.resolved_version = Some("2.0.0".into());
    r.custom = Some(custom::CustomRequest {
        version: "2.0.0".into(),
        sha256: "a".repeat(64),
        admin_user: None,
        network: None,
        keep_frontend: false,
        accept_drift: false,
        no_probe: true,
        authorized: true,
        allow_same_version: false,
        trial: Some(60),
    });
    save(&r).unwrap();
    (r, tx)
}

#[test]
fn old_cli_confirmation_finishes_publication_before_the_daemon_receipt() {
    use crate::workflows::switch;
    let f = Fixture::new();
    let (mut record, mut tx) = trial_record(&f);
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    tx.phase = transaction::Phase::AwaitingTrialConfirmation;
    tx.backup = Some(transaction::BackupRef {
        backup_id: "saved".into(),
        path: "backups/saved.lkb".into(),
        sha256: "d".repeat(64),
    });
    let target = root.canonical.join("releases/2.0.0");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("cache"), "old").unwrap();
    let workspace = transaction::workspace::prepare(&root, &tx).unwrap();
    let source = crate::backup::rollback::ensure_transaction_dir(&tx.transaction_id)
        .unwrap()
        .join("target/releases/2.0.0");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("landscape-webserver"), "candidate").unwrap();
    switch::publish_staged(&root, &tx).unwrap();
    crate::backup::rollback::restore_current(&root, "releases/2.0.0").unwrap();
    assert!(workspace.join("switch-previous/cache").exists());
    assert!(target.join(".lkit-switch-candidate").exists());
    tx.phase = transaction::Phase::Committed;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Succeeded, "{:?}", record.message);
    assert!(!workspace.join("switch-previous").exists());
    assert!(!target.join(".lkit-switch-candidate").exists());
    assert_eq!(
        std::fs::read(target.join("landscape-webserver")).unwrap(),
        b"candidate"
    );
}

#[test]
fn trial_rollback_failure_persists_exit_six_without_ending_recovery() {
    let f = Fixture::new();
    let (mut r, tx) = trial_record(&f);
    r.language = Some(crate::i18n::Language::Zh);
    save(&r).unwrap();
    record_trial_rollback_failure(&tx, &InstallError::HealthCheck("private".into())).unwrap();
    let failed = read(&r.id).unwrap();
    assert_eq!(failed.status, Status::Recovering);
    assert_eq!(failed.exit_code, Some(6));
    let message = failed.message.unwrap();
    assert!(message.contains("健康检查"));
    assert!(!message.contains("private"));
    assert_eq!(failed.transaction_id, r.transaction_id);
}

#[test]
fn switch_request_binds_resolved_target_and_rejects_wrong_transactions() {
    let f = Fixture::new();
    let queued = queued_switch(&f, "latest");
    let mut record = claim().unwrap().unwrap();
    resolve_switch_version(&record.id, "2.0.0").unwrap();
    assert!(resolve_switch_version(&record.id, "3.0.0").is_err());
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx = transaction::TransactionFile::new_switch(
        &root,
        &semver::Version::new(1, 0, 0),
        &semver::Version::new(2, 0, 0),
    )
    .unwrap();
    assert!(associate(&mut record, &tx).is_err());
    tx.schema_version = 8;
    tx.target_version = Some("3.0.0".into());
    assert!(associate(&mut record, &tx).is_err());
    tx.target_version = Some("2.0.0".into());
    associate(&mut record, &tx).unwrap();
    assert_eq!(read(&queued.id).unwrap().schema_version, 3);
    assert_eq!(
        read(&queued.id).unwrap().transaction_id,
        Some(tx.transaction_id)
    );
}
#[test]
fn switch_download_cancel_cleans_staging_without_removing_cached_release() {
    let f = Fixture::new();
    let queued = queued_switch(&f, "2.0.0");
    let mut record = claim().unwrap().unwrap();
    resolve_switch_version(&record.id, "2.0.0").unwrap();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx = transaction::TransactionFile::new_switch(
        &root,
        &semver::Version::new(1, 0, 0),
        &semver::Version::new(2, 0, 0),
    )
    .unwrap();
    tx.schema_version = 8;
    associate(&mut record, &tx).unwrap();
    transaction::begin(&root, &tx).unwrap();
    let staging = layout::territory_transactions_dir().join(&tx.transaction_id);
    std::fs::create_dir_all(&staging).unwrap();
    let cached = root.canonical.join("releases/2.0.0");
    std::fs::create_dir_all(&cached).unwrap();
    std::fs::write(cached.join("keep"), b"cache").unwrap();
    set_stage(&queued.id, Stage::Downloading).unwrap();
    cancel(&queued.id).unwrap();
    assert!(set_stage(&queued.id, Stage::Preparing).is_err());
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Cancelled);
    assert_eq!(record.exit_code, Some(130));
    assert!(!staging.exists());
    assert_eq!(std::fs::read(cached.join("keep")).unwrap(), b"cache");
}
#[test]
fn switch_committed_evidence_recovers_success_without_reexecution() {
    let f = Fixture::new();
    let queued = queued_switch(&f, "2.0.0");
    let mut record = claim().unwrap().unwrap();
    resolve_switch_version(&record.id, "2.0.0").unwrap();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx = transaction::TransactionFile::new_switch(
        &root,
        &semver::Version::new(1, 0, 0),
        &semver::Version::new(2, 0, 0),
    )
    .unwrap();
    tx.schema_version = 8;
    tx.no_backup = true;
    tx.phase = transaction::Phase::Committed;
    associate(&mut record, &tx).unwrap();
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(read(&queued.id).unwrap().status, Status::Succeeded);
    assert_eq!(record.exit_code, Some(0));
    assert!(!execute_next(|_| panic!("committed switch replayed")).unwrap());
}

#[test]
fn restore_payload_rejects_unbound_inputs_and_queued_cancel_needs_no_backup_io() {
    let temp = std::env::temp_dir().join(format!("lkit-restore-request-{}", uuid::Uuid::now_v7()));
    let _guard = layout::test_territory(&temp);
    let _reader = crate::daemon::test_queue_reader();
    let request = RestoreRequest {
        from_version: "1.3.0".into(),
        state_identity: "a".repeat(64),
        source: temp.join("selected.lkb"),
        backup_id: "20260807-131500-ab12cd34".into(),
        backup_sha256: "b".repeat(64),
        target_version: "1.2.3".into(),
        allow_no_backup: false,
    };
    let mut invalid = request.clone();
    invalid.source = "relative.lkb".into();
    assert!(validate_restore(&invalid).is_err());
    invalid = request.clone();
    invalid.backup_sha256.clear();
    assert!(validate_restore(&invalid).is_err());
    let record = submit_restore(temp.join("install").display().to_string(), request).unwrap();
    assert_eq!(read(&record.id).unwrap().schema_version, 4);
    assert_eq!(cancel(&record.id).unwrap().status, Status::Cancelled);
    assert!(!temp.join("selected.lkb").exists());
    let _ = std::fs::remove_dir_all(temp);
}

const RESTORE_BOOT_ID: &str = "11111111-1111-4111-8111-111111111111";

#[cfg(target_os = "linux")]
pub(super) fn fixture_boot_id() -> Result<String, InstallError> {
    Ok(RESTORE_BOOT_ID.into())
}

fn claimed_restore(f: &Fixture, schema: u64) -> (Record, transaction::TransactionFile) {
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let request = RestoreRequest {
        from_version: "1.3.0".into(),
        state_identity: "a".repeat(64),
        source: f.dir.join("selected.lkb"),
        backup_id: "20261117-120000-12345678".into(),
        backup_sha256: "b".repeat(64),
        target_version: "1.2.3".into(),
        allow_no_backup: true,
    };
    submit_restore(root.canonical.display().to_string(), request.clone()).unwrap();
    let mut record = claim().unwrap().unwrap();
    record.language = Some(crate::i18n::Language::En);
    save(&record).unwrap();
    let mut tx = transaction::TransactionFile::new_restore(
        &root,
        &semver::Version::new(1, 3, 0),
        &semver::Version::new(1, 2, 3),
    )
    .unwrap();
    tx.schema_version = schema;
    tx.no_backup = true;
    tx.restore_backup = Some(transaction::BackupRef {
        backup_id: request.backup_id,
        path: "backups/20261117-120000-12345678.lkb".into(),
        sha256: request.backup_sha256,
    });
    if schema == 14 {
        tx.restore_confirmation = Some(transaction::RestoreConfirmation {
            boot_id: RESTORE_BOOT_ID.into(),
            confirmation_deadline: chrono::Utc::now() + chrono::Duration::minutes(10),
            pending_state: format!(
                "transactions/{}/pending-restore-state.json",
                tx.transaction_id
            ),
        });
    }
    transaction::validate_transaction(&tx).unwrap();
    (record, tx)
}

#[cfg(target_os = "linux")]
#[test]
fn closing_a_stale_confirmation_uses_the_saved_rollback_result() {
    use crate::interaction::presentation::PresentationAction::{Close, ConfirmTakeover};
    use tokio::sync::watch;

    let f = Fixture::new();
    let (mut restore, mut tx) = claimed_restore(&f, 14);
    associate(&mut restore, &tx).unwrap();
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    f.write_tx(&tx);
    reconcile(&mut restore, Some(Ok(()))).unwrap();
    let pending = restore.clone();
    let (sender, updates) = watch::channel(None);
    let mut current = pending.clone();
    let confirm = recheck_action(&updates, &mut current, ConfirmTakeover).unwrap();
    assert_eq!(confirm, Some(ConfirmTakeover));

    // A second terminal rolls back while the observer is reconnecting.
    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    reconcile(&mut restore, None).unwrap();
    let confirm = recheck_action(&updates, &mut current, ConfirmTakeover).unwrap();
    assert_eq!(confirm, None);
    let close = |mut current: Record| {
        let action = recheck_action(&updates, &mut current, Close).unwrap();
        assert_eq!(action, Some(Close));
        assert_eq!(observed_outcome(&current), Some((5, false)));
    };
    close(pending.clone());

    // The terminal event was sent but the user closed before it was read.
    let event = serde_json::json!({
        "operation_id": restore.id, "kind": "restore", "revision": restore.revision,
        "status": "failed"
    });
    sender.send_replace(Some(serde_json::from_value(event).unwrap()));
    drop(sender);
    close(pending);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnected_observer_uses_the_latest_displayable_restore_receipt() {
    use crate::interaction::presentation::{OperationPresentation, operation_screen};
    use tokio::sync::watch;

    // Exercise the full-screen observer without opening a real terminal.
    let screen = || OperationPresentation::new(false, operation_screen("restore"));
    let mut presentation = Some(screen());
    let f = Fixture::new();
    let (mut restore, mut tx) = claimed_restore(&f, 14);
    let mut current = restore.clone();
    associate(&mut restore, &tx).unwrap();
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    f.write_tx(&tx);
    reconcile(&mut restore, Some(Ok(()))).unwrap();

    let pending = serde_json::json!({
        "operation_id": restore.id, "kind": "restore", "revision": restore.revision,
        "status": "awaiting_confirmation"
    });
    let (sender, mut updates) = watch::channel(None);
    sender.send_replace(Some(serde_json::from_value(pending.clone()).unwrap()));
    refresh_observation(&mut updates, &mut current, &mut presentation)
        .await
        .unwrap();
    assert!(presentation.is_some());
    assert_eq!(observed_outcome(&current), Some((0, true)));
    drop(sender);
    refresh_observation(&mut updates, &mut current, &mut presentation)
        .await
        .unwrap();
    assert!(presentation.is_none());
    assert_eq!(observed_outcome(&current), Some((0, true)));
    assert!(confirmation_notice(&current).is_some());

    // An unread pending snapshot must not keep the confirmation dialog alive
    // when the daemon saved a rollback failure just before disconnecting.
    tx.phase = transaction::Phase::RollingBack;
    f.write_tx(&tx);
    reconcile(&mut restore, Some(Err("rollback failed".into()))).unwrap();
    let (sender, mut updates) = watch::channel(None);
    sender.send_replace(Some(serde_json::from_value(pending).unwrap()));
    drop(sender);
    let mut presentation = Some(screen());
    refresh_observation(&mut updates, &mut current, &mut presentation)
        .await
        .unwrap();
    assert!(presentation.is_none());
    assert_eq!(observed_outcome(&current), Some((6, false)));
    assert_eq!(current.message.as_deref(), Some("rollback failed"));
    assert!(confirmation_notice(&current).is_none());

    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    reconcile(&mut restore, None).unwrap();
    let mut updates = watch::channel(None).1;
    let mut presentation = Some(screen());
    refresh_observation(&mut updates, &mut current, &mut presentation)
        .await
        .unwrap();
    assert!(presentation.is_some());
    assert_eq!(observed_outcome(&current), Some((5, false)));
    assert_eq!(list().unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnected_observer_requires_a_matching_displayable_receipt() {
    use crate::daemon_client::operations::{Refresh, refresh};
    use tokio::sync::watch;

    let f = Fixture::new();
    let mut record = f.submit();
    let mut current = record.clone();
    for (status, code) in [
        (Status::Queued, None),
        (Status::Running, Some(6)),
        (Status::Recovering, None),
        (Status::Recovering, Some(0)),
        (Status::Recovering, Some(1)),
    ] {
        record.status = status;
        record.exit_code = code;
        save(&record).unwrap();
        let mut updates = watch::channel(None).1;
        let error = refresh(&mut updates, &mut current).await.unwrap_err();
        assert!(error.to_string().contains(&record.id));
    }
    record.status = Status::Recovering;
    record.exit_code = Some(6);
    save(&record).unwrap();
    let mut updates = watch::channel(None).1;
    let result = refresh(&mut updates, &mut current).await.unwrap();
    assert_eq!(result, Refresh::Detached);
    assert_eq!(observed_outcome(&current), Some((6, false)));

    let mut mismatched = current.clone();
    mismatched.kind = Kind::Install;
    let mut updates = watch::channel(None).1;
    assert!(refresh(&mut updates, &mut mismatched).await.is_err());

    std::fs::remove_file(path(&record.id).unwrap()).unwrap();
    let mut updates = watch::channel(None).1;
    let error = refresh(&mut updates, &mut current).await.unwrap_err();
    assert!(error.to_string().contains(&record.id));
}

#[test]
fn guarded_restore_waits_for_network_resolution_and_updates_both_receipts() {
    for (kind, outcome, restore_status, network_status) in [
        (
            Kind::NetworkConfirm,
            transaction::Phase::Committed,
            Status::Succeeded,
            Status::Succeeded,
        ),
        (
            Kind::NetworkRollback,
            transaction::Phase::RolledBack,
            Status::Failed,
            Status::Succeeded,
        ),
        (
            Kind::NetworkConfirm,
            transaction::Phase::RolledBack,
            Status::Failed,
            Status::Failed,
        ),
    ] {
        let f = Fixture::new();
        let (mut restore, mut tx) = claimed_restore(&f, 14);
        let mut wrong = tx.clone();
        wrong.target_version = Some("2.0.0".into());
        assert!(associate(&mut restore, &wrong).is_err());
        associate(&mut restore, &tx).unwrap();
        tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
        f.write_tx(&tx);
        set_message(
            &restore.id,
            "Run lkit network confirm to commit this restore",
        )
        .unwrap();
        reconcile(&mut restore, Some(Ok(()))).unwrap();
        assert_eq!(restore.status, Status::AwaitingConfirmation);
        assert_eq!(observed_outcome(&restore), Some((0, true)));
        assert!(cancel(&restore.id).is_err());
        reconcile(&mut restore, None).unwrap();
        assert_eq!(restore.status, Status::AwaitingConfirmation);
        let queued = f.submit();
        assert!(claim().unwrap().is_none());

        let request = submit_network(
            restore.install_root.clone(),
            kind,
            tx.transaction_id.clone(),
        )
        .unwrap();
        let mut network = claim_kind(true).unwrap().unwrap();
        assert_eq!(network.id, request.id);
        wrong = tx.clone();
        wrong.transaction_id = uuid::Uuid::now_v7().to_string();
        assert!(associate(&mut network, &wrong).is_err());
        associate(&mut network, &tx).unwrap();
        assert_eq!(network.transaction_id, restore.transaction_id);

        tx.phase = outcome;
        f.write_tx(&tx);
        reconcile(&mut network, None).unwrap();
        reconcile(&mut restore, None).unwrap();
        assert_eq!(read(&network.id).unwrap().status, network_status);
        assert_eq!(read(&restore.id).unwrap().status, restore_status);
        assert_eq!(
            observed_outcome(&restore),
            Some((
                if restore_status == Status::Succeeded {
                    0
                } else {
                    5
                },
                false
            ))
        );
        assert_eq!(
            restore.message.as_deref(),
            Some(if restore_status == Status::Succeeded {
                "Operation completed successfully"
            } else {
                "Operation rolled back; recovery completed"
            })
        );
        assert!(claim_kind(true).unwrap().is_none());
        assert_eq!(claim().unwrap().unwrap().id, queued.id);
    }
}

#[test]
fn guarded_restore_rollback_failure_blocks_work_until_durable_recovery_finishes() {
    let f = Fixture::new();
    let (mut restore, mut tx) = claimed_restore(&f, 14);
    associate(&mut restore, &tx).unwrap();
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    f.write_tx(&tx);
    reconcile(&mut restore, Some(Ok(()))).unwrap();
    submit_network(
        restore.install_root.clone(),
        Kind::NetworkRollback,
        tx.transaction_id.clone(),
    )
    .unwrap();
    let mut rollback = claim_kind(true).unwrap().unwrap();
    associate(&mut rollback, &tx).unwrap();
    tx.phase = transaction::Phase::RollingBack;
    f.write_tx(&tx);
    reconcile(
        &mut rollback,
        Some(Err("restoring original service failed".into())),
    )
    .unwrap();
    reconcile(&mut restore, None).unwrap();
    assert_eq!(rollback.status, Status::Recovering);
    assert_eq!(rollback.exit_code, Some(6));
    assert_eq!(restore.status, Status::Recovering);
    assert_eq!(observed_outcome(&rollback), Some((6, false)));
    f.submit();
    assert!(claim().unwrap().is_none());
    assert!(claim_kind(true).unwrap().is_none());
    reconcile(&mut rollback, None).unwrap();
    assert_eq!(
        rollback.message.as_deref(),
        Some("restoring original service failed")
    );

    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    reconcile(&mut rollback, None).unwrap();
    reconcile(&mut restore, None).unwrap();
    assert_eq!(read(&rollback.id).unwrap().status, Status::Succeeded);
    assert_eq!(observed_outcome(&rollback), Some((0, false)));
    assert_eq!(read(&restore.id).unwrap().status, Status::Failed);
    assert_eq!(observed_outcome(&restore), Some((5, false)));
    assert!(!rollback.message.as_deref().unwrap().contains("failed"));
}

#[test]
fn legacy_restore_receipts_recover_without_a_network_confirmation_window() {
    for (outcome, expected, code) in [
        (transaction::Phase::Committed, Status::Succeeded, 0),
        (transaction::Phase::RolledBack, Status::Failed, 5),
    ] {
        let f = Fixture::new();
        let (mut restore, mut tx) = claimed_restore(&f, 9);
        associate(&mut restore, &tx).unwrap();
        tx.phase = transaction::Phase::Verifying;
        f.write_tx(&tx);
        reconcile(&mut restore, None).unwrap();
        assert_eq!(restore.status, Status::Recovering);
        assert_eq!(tx.confirmation_window(), None);
        for kind in [Kind::NetworkConfirm, Kind::NetworkRollback] {
            let request = submit_network(
                restore.install_root.clone(),
                kind,
                tx.transaction_id.clone(),
            )
            .unwrap();
            let mut network = claim_kind(true).unwrap().unwrap();
            assert_eq!(network.id, request.id);
            assert!(associate(&mut network, &tx).is_err());
            reconcile(&mut network, Some(Err("no confirmation window".into()))).unwrap();
        }
        tx.phase = outcome;
        f.write_tx(&tx);
        reconcile(&mut restore, None).unwrap();
        assert_eq!(read(&restore.id).unwrap().status, expected);
        assert_eq!(observed_outcome(&restore), Some((code, false)));
        assert!(!execute_next(|_| panic!("legacy restore must not replay")).unwrap());
    }
}

#[test]
fn uninstall_receipt_binds_keep_data_and_survives_installation_state_removal() {
    let temp =
        std::env::temp_dir().join(format!("lkit-uninstall-request-{}", uuid::Uuid::now_v7()));
    let _guard = layout::test_territory(&temp);
    let _reader = crate::daemon::test_queue_reader();
    let root = crate::deployment::root::normalize_install_root(&temp.join("install")).unwrap();
    let request = UninstallRequest {
        from_version: "1.2.3".into(),
        state_identity: "a".repeat(64),
        allow_no_backup: true,
        keep_data: true,
    };
    let record = submit_uninstall(root.canonical.display().to_string(), request).unwrap();
    let mut claimed = claim().unwrap().unwrap();
    assert_eq!(record.id, claimed.id);
    let mut tx =
        transaction::TransactionFile::new_uninstall(&root, &semver::Version::new(1, 2, 3)).unwrap();
    tx.schema_version = 10;
    tx.no_backup = true;
    assert!(
        associate_id(&record.id, &tx).is_err(),
        "keep-data mismatch must fail before mutation"
    );
    tx.uninstall_keep_data = true;
    associate_id(&record.id, &tx).unwrap();
    transaction::begin(&root, &tx).unwrap();
    transaction::mark_phase(&root, &tx, transaction::Phase::Committed).unwrap();
    transaction::purge_root_except(&root, Some(&tx.transaction_id)).unwrap();
    reconcile(&mut claimed, None).unwrap();
    assert_eq!(read(&record.id).unwrap().status, Status::Succeeded);
    assert!(!layout::territory_state_path().exists());
    let _ = std::fs::remove_dir_all(temp);
}

fn network_tx(f: &Fixture) -> transaction::TransactionFile {
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx =
        transaction::TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
    tx.network_takeover = Some(transaction::NetworkTakeoverTransaction {
        boot_id: None,
        plan: crate::network::config::NetworkPlan {
            mode: crate::network::config::NetworkMode::WanDhcp { wan: "ens3".into() },
            selected_macs: vec![crate::network::config::SelectedInterface {
                name: "ens3".into(),
                mac: "02:00:00:00:00:03".into(),
            }],
        },
        host_services: vec![],
        network_manager: None,
        management_bridge_was_absent: false,
        backup_bridge: None,
        preserve_startup_links: false,
        confirmation_deadline: chrono::Utc::now() + chrono::Duration::minutes(5),
        rollback_service: "lkit-network-test-rollback.service".into(),
        rollback_timer: "lkit-network-test-rollback.timer".into(),
        boot_rollback_service: "lkit-network-test-boot.service".into(),
        recovery_binary: "service/lkit-network-recovery".into(),
        pending_state: format!(
            "transactions/{}/pending-install-state.json",
            tx.transaction_id
        ),
    });
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    tx
}

#[test]
fn network_queue_can_resolve_pending_business_operation_without_claiming_other_changes() {
    let f = Fixture::new();
    let ordinary = f.submit();
    claim().unwrap().unwrap();
    f.submit();
    let tx = network_tx(&f);
    let request = submit_network(
        tx.canonical_install_root.clone(),
        Kind::NetworkConfirm,
        tx.transaction_id.clone(),
    )
    .unwrap();
    assert!(claim().unwrap().is_none());
    let network = claim_kind(true).unwrap().unwrap();
    assert_eq!(network.id, request.id);
    assert!(claim_kind(true).unwrap().is_none());
    assert!(cancel(&network.id).is_err());
    assert_eq!(read(&ordinary.id).unwrap().status, Status::Running);
    assert!(claim().unwrap().is_none());
}

#[test]
fn network_receipts_use_the_requested_outcome_and_never_replay_unaccepted_confirmation() {
    for (kind, phase, expected) in [
        (
            Kind::NetworkConfirm,
            transaction::Phase::Committed,
            Status::Succeeded,
        ),
        (
            Kind::NetworkRollback,
            transaction::Phase::RolledBack,
            Status::Succeeded,
        ),
        (
            Kind::NetworkConfirm,
            transaction::Phase::RolledBack,
            Status::Failed,
        ),
        (
            Kind::NetworkRollback,
            transaction::Phase::Committed,
            Status::Failed,
        ),
        (
            Kind::NetworkConfirm,
            transaction::Phase::AwaitingNetworkConfirmation,
            Status::Interrupted,
        ),
        (
            Kind::NetworkConfirm,
            transaction::Phase::Finalizing,
            Status::Recovering,
        ),
        (
            Kind::NetworkRollback,
            transaction::Phase::RollingBack,
            Status::Recovering,
        ),
    ] {
        let f = Fixture::new();
        let mut tx = network_tx(&f);
        submit_network(
            tx.canonical_install_root.clone(),
            kind,
            tx.transaction_id.clone(),
        )
        .unwrap();
        let mut record = claim_kind(true).unwrap().unwrap();
        let mut wrong = tx.clone();
        wrong.transaction_id = uuid::Uuid::now_v7().to_string();
        assert!(associate(&mut record, &wrong).is_err());
        associate(&mut record, &tx).unwrap();
        tx.phase = phase;
        f.write_tx(&tx);
        reconcile(&mut record, None).unwrap();
        assert_eq!(
            record.status, expected,
            "{kind:?} / {phase:?}: {:?}",
            record.message
        );
        if expected == Status::Succeeded {
            assert_eq!(record.exit_code, Some(0));
        }
        assert!(claim_kind(true).unwrap().is_none());
    }
}

#[test]
fn network_payload_validation_and_queued_cancel_do_not_change_transaction() {
    let f = Fixture::new();
    let tx = network_tx(&f);
    f.write_tx(&tx);
    let before = std::fs::read(
        layout::territory_transactions_dir().join(format!("{}.json", tx.transaction_id)),
    )
    .unwrap();
    assert!(
        submit_network(
            tx.canonical_install_root.clone(),
            Kind::NetworkConfirm,
            "../bad".into()
        )
        .is_err()
    );
    let mut record = submit_network(
        tx.canonical_install_root.clone(),
        Kind::NetworkRollback,
        tx.transaction_id.clone(),
    )
    .unwrap();
    assert_eq!(cancel(&record.id).unwrap().status, Status::Cancelled);
    assert!(claim_kind(true).unwrap().is_none());
    record.schema_version = 5;
    save(&record).unwrap();
    assert!(read(&record.id).is_err());
    assert_eq!(
        std::fs::read(
            layout::territory_transactions_dir().join(format!("{}.json", tx.transaction_id))
        )
        .unwrap(),
        before
    );
}

fn reinit_request(f: &Fixture) -> ReinitRequest {
    ReinitRequest {
        from_version: "1.0.0".into(),
        state_identity: "a".repeat(64),
        admin_user: "admin".into(),
        network: network_tx(f).network_takeover.unwrap().plan,
        allow_no_backup: false,
    }
}

#[test]
fn reinit_password_is_private_consumed_once_and_removed_on_cancel_or_interruption() {
    let f = Fixture::new();
    let record = reinit::submit(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        reinit_request(&f),
        "Secret123",
    )
    .unwrap();
    let orphan = reinit::input_path(&uuid::Uuid::now_v7().to_string()).unwrap();
    std::fs::write(&orphan, "orphan").unwrap();
    reinit::cleanup_orphan_inputs().unwrap();
    assert!(!orphan.exists());
    let secret = reinit::input_path(&record.id).unwrap();
    assert_eq!(
        std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !std::fs::read_to_string(path(&record.id).unwrap())
            .unwrap()
            .contains("Secret123")
    );
    let mut record = claim().unwrap().unwrap();
    assert_eq!(
        reinit::take_password(&record, unsafe { libc::geteuid() }).unwrap(),
        "Secret123"
    );
    assert!(!secret.exists());
    assert!(reinit::take_password(&record, unsafe { libc::geteuid() }).is_err());
    reconcile(&mut record, None).unwrap();
    for cancel_it in [true, false] {
        let mut record = reinit::submit(
            f.dir.join("landscape").to_string_lossy().into_owned(),
            reinit_request(&f),
            "Secret123",
        )
        .unwrap();
        let secret = reinit::input_path(&record.id).unwrap();
        if cancel_it {
            cancel(&record.id).unwrap();
        } else {
            record = claim().unwrap().unwrap();
            reconcile(&mut record, None).unwrap();
        }
        assert!(!secret.exists());
    }
}

#[test]
fn reinit_waits_for_network_confirmation_and_updates_the_original_receipt_after_resolution() {
    for outcome in [
        transaction::Phase::Committed,
        transaction::Phase::RolledBack,
    ] {
        let f = Fixture::new();
        let request = reinit_request(&f);
        let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
        reinit::submit(
            root.canonical.to_string_lossy().into_owned(),
            request,
            "Secret123",
        )
        .unwrap();
        let mut record = claim().unwrap().unwrap();
        let mut tx =
            transaction::TransactionFile::new_reinit(&root, &semver::Version::new(1, 0, 0))
                .unwrap();
        tx.schema_version = 11;
        tx.no_backup = true;
        tx.network_takeover = network_tx(&f).network_takeover;
        associate(&mut record, &tx).unwrap();
        tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
        f.write_tx(&tx);
        record.language = Some(crate::i18n::Language::Zh);
        save(&record).unwrap();
        set_message(&record.id, "等待网络确认；请运行 lkit network confirm").unwrap();
        reconcile(&mut record, Some(Ok(()))).unwrap();
        assert_eq!(
            record.status,
            Status::AwaitingConfirmation,
            "{:?}",
            record.message
        );
        assert!(cancel(&record.id).is_err());
        f.submit();
        assert!(claim().unwrap().is_none());
        let confirm = submit_network(
            record.install_root.clone(),
            Kind::NetworkConfirm,
            tx.transaction_id.clone(),
        )
        .unwrap();
        assert_eq!(claim_kind(true).unwrap().unwrap().id, confirm.id);
        tx.phase = outcome;
        f.write_tx(&tx);
        reconcile(&mut record, None).unwrap();
        assert_eq!(
            record.exit_code,
            Some(if outcome == transaction::Phase::Committed {
                0
            } else {
                5
            })
        );
        assert!(record.status.terminal());
        assert!(
            !record
                .message
                .as_deref()
                .unwrap()
                .contains("network confirm")
        );
        assert_eq!(
            record.message.as_deref(),
            Some(if outcome == transaction::Phase::Committed {
                "操作已成功完成"
            } else {
                "操作已回滚，恢复已完成"
            })
        );
    }
}

fn first_install_request() -> InstallRequest {
    InstallRequest {
        target: "latest".into(),
        repository: crate::deployment::plan::RepositoryChoice::Http(
            "https://example.invalid/".into(),
        ),
        admin_user: "admin".into(),
        network: None,
    }
}
#[test]
fn install_download_cancellation_removes_only_staging_and_private_inputs() {
    let f = Fixture::new();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let cache = root.canonical.join("releases/1.0.0/static.zip");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"cached").unwrap();
    let request = install::submit(
        root.canonical.to_string_lossy().into_owned(),
        first_install_request(),
        "Secret123",
    )
    .unwrap();
    let mut record = claim().unwrap().unwrap();
    resolve_switch_version(&record.id, "1.0.0").unwrap();
    let mut tx =
        transaction::TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
    tx.schema_version = 12;
    associate(&mut record, &tx).unwrap();
    transaction::begin(&root, &tx).unwrap();
    let staged = layout::territory_transactions_dir()
        .join(&tx.transaction_id)
        .join("target/releases");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("partial"), b"download").unwrap();
    set_stage(&record.id, Stage::Downloading).unwrap();
    cancel(&record.id).unwrap();
    reconcile(&mut record, Some(Err("cancelled".into()))).unwrap();
    assert_eq!(record.status, Status::Cancelled, "{:?}", record.message);
    assert!(!staged.exists());
    assert_eq!(std::fs::read(cache).unwrap(), b"cached");
    assert!(!reinit::input_path(&request.id).unwrap().exists());
}
#[test]
fn install_committed_receipt_does_not_replay_and_resolved_version_is_immutable() {
    let f = Fixture::new();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    install::submit(
        root.canonical.to_string_lossy().into_owned(),
        first_install_request(),
        "Secret123",
    )
    .unwrap();
    let mut record = claim().unwrap().unwrap();
    resolve_switch_version(&record.id, "1.0.0").unwrap();
    assert!(resolve_switch_version(&record.id, "2.0.0").is_err());
    let mut tx =
        transaction::TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
    tx.schema_version = 12;
    associate(&mut record, &tx).unwrap();
    tx.phase = transaction::Phase::Committed;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Succeeded);
    assert!(!execute_next(|_| panic!("must not replay")).unwrap());
}

fn migration_request() -> MigrateRequest {
    MigrateRequest {
        source: SourceIdentity {
            source: "/legacy".into(),
            device: 1,
            inode: 2,
            pid: 123,
            started: 456,
            executable_sha256: "a".repeat(64),
            arguments_sha256: "b".repeat(64),
            unit: None,
            unit_sha256: None,
        },
        version: "1.0.0".into(),
        repository: crate::deployment::plan::RepositoryChoice::Http(
            "https://example.invalid/".into(),
        ),
        no_probe: false,
    }
}
#[test]
fn default_switch_and_migrate_requests_round_trip_without_new_boolean_keys() {
    let f = Fixture::new();
    let switch = queued_switch(&f, "latest").switch.unwrap();
    let json = serde_json::to_value(switch).unwrap();
    for key in [
        "accept_custom_backend",
        "no_probe",
        "official_frontend",
        "approval",
    ] {
        assert!(json.get(key).is_none());
    }
    let decoded: SwitchRequest = serde_json::from_value(json).unwrap();
    assert!(!decoded.accept_custom_backend && !decoded.no_probe && !decoded.official_frontend);
    assert_eq!(switch_capability(&decoded), SWITCH_CAPABILITY);

    let json = serde_json::to_value(migration_request()).unwrap();
    assert!(json.get("no_probe").is_none());
    assert!(
        !serde_json::from_value::<MigrateRequest>(json)
            .unwrap()
            .no_probe
    );
}

#[test]
fn planned_switch_uses_a_new_capability_and_requires_an_exact_upgrade() {
    let f = Fixture::new();
    let mut request = queued_switch(&f, "latest").switch.unwrap();
    request.repository = Some(crate::deployment::plan::RepositoryChoice::Http(
        "https://example.invalid/".into(),
    ));
    request.approval = Some(crate::workflows::switch::approval::test_approval());
    assert_eq!(switch_capability(&request), SWITCH_APPROVAL_CAPABILITY);
    assert!(validate_switch(&request).is_err());
    request.target = request.from_version.clone();
    assert!(validate_switch(&request).is_err());
    request.target = "100.0.0".into();
    validate_switch(&request).unwrap();
    request.official_frontend = true;
    assert!(validate_switch(&request).is_err());
    request.approval.as_mut().unwrap().frontend_sha256 = None;
    assert!(validate_switch(&request).is_err());
    request.official_frontend = false;
    validate_switch(&request).unwrap();
}

#[test]
fn migration_is_cancellable_only_while_queued_and_receipts_bind_the_target() {
    let f = Fixture::new();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let queued = migrate::submit(
        root.canonical.to_string_lossy().into_owned(),
        migration_request(),
    )
    .unwrap();
    cancel(&queued.id).unwrap();
    assert_eq!(read(&queued.id).unwrap().status, Status::Cancelled);
    migrate::submit(
        root.canonical.to_string_lossy().into_owned(),
        migration_request(),
    )
    .unwrap();
    let mut active = claim().unwrap().unwrap();
    assert!(cancel(&active.id).is_err());
    let mut tx =
        transaction::TransactionFile::new_migrate(&root, &semver::Version::new(2, 0, 0)).unwrap();
    tx.schema_version = 13;
    assert!(associate(&mut active, &tx).is_err());
    tx.target_version = Some("1.0.0".into());
    tx.target_release = Some("releases/1.0.0".into());
    associate(&mut active, &tx).unwrap();
    tx.backup = Some(transaction::BackupRef {
        backup_id: "backup".into(),
        path: "backups/test.lkb".into(),
        sha256: "c".repeat(64),
    });
    tx.phase = transaction::Phase::Committed;
    f.write_tx(&tx);
    reconcile(&mut active, None).unwrap();
    assert_eq!(active.status, Status::Succeeded);
    assert!(!execute_next(|_| panic!("migration must not replay")).unwrap());
}
#[test]
fn migration_rejects_unbound_unit_and_foreign_payloads() {
    let f = Fixture::new();
    let mut request = migration_request();
    request.source.unit = Some("legacy.service".into());
    assert!(migrate::submit(f.dir.to_string_lossy().into_owned(), request).is_err());
    let mut record =
        migrate::submit(f.dir.to_string_lossy().into_owned(), migration_request()).unwrap();
    record.install = Some(first_install_request());
    save(&record).unwrap();
    assert!(read(&record.id).is_err());
}

#[test]
fn submission_rechecks_the_reader_after_staging_and_leaves_no_private_input() {
    let f = Fixture::new();
    let root = f.dir.display().to_string();
    let source = f.dir.join("pages.zip");
    std::fs::write(&source, b"archive").unwrap();
    let enqueue = || {
        frontend::submit_local_archive(
            root.clone(),
            "1.2.3".into(),
            "a".repeat(64),
            &source,
            &crate::release::artifacts::hash_file(&source).unwrap().0,
            7,
        )
    };
    crate::daemon::require_capability(frontend::FRONTEND_CAPABILITY).unwrap();
    let run = layout::territory_run_dir();
    // The outgoing daemon still advertises its PID after the binary swap.
    let installed = run.join("fixture-installed-lkit");
    let staged = run.join("replacement");
    std::fs::write(&staged, b"older lkit").unwrap();
    std::fs::rename(&staged, &installed).unwrap();
    assert!(
        enqueue()
            .unwrap_err()
            .to_string()
            .contains("daemon restart")
    );
    // A restarted old daemon lacks the new request's capability.
    std::fs::remove_file(installed).unwrap();
    std::fs::remove_file(run.join(frontend::FRONTEND_CAPABILITY)).unwrap();
    assert!(enqueue().unwrap_err().to_string().contains("capability"));
    assert!(list().unwrap().is_empty());
    assert!(
        std::fs::read_dir(directory())
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == "queue.lock")
    );
}

#[test]
fn operation_language_is_capability_gated_and_scoped_to_execution() {
    let f = Fixture::new();
    std::fs::remove_file(layout::territory_run_dir().join("operations-v3.pid")).unwrap();
    let old = crate::i18n::with_language(crate::i18n::Language::Zh, || f.submit());
    assert!(old.language.is_none());
    assert!(
        !std::fs::read_to_string(path(&old.id).unwrap())
            .unwrap()
            .contains("language")
    );
    cancel(&old.id).unwrap();
    let pid = std::process::id().to_string();
    std::fs::write(layout::territory_run_dir().join("operations-v3.pid"), &pid).unwrap();
    let queued = crate::i18n::with_language(crate::i18n::Language::Zh, || f.submit());
    assert_eq!(queued.language, Some(crate::i18n::Language::Zh));
    crate::i18n::with_language(crate::i18n::Language::En, || {
        execute_next(|record| {
            assert_eq!(crate::i18n::current(), crate::i18n::Language::Zh);
            set_message(
                &record.id,
                &crate::tr!(crate::keys::INSTALL_NATIVE_COMPLETE, version = "1.0.0"),
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(crate::i18n::current(), crate::i18n::Language::En);
    });
    assert_eq!(read(&queued.id).unwrap().status, Status::Succeeded);
    assert!(
        read(&queued.id)
            .unwrap()
            .message
            .unwrap()
            .contains("已安装")
    );
    let mut value = serde_json::to_value(&queued).unwrap();
    value["language"] = "invalid".into();
    assert!(serde_json::from_value::<Record>(value).is_err());
}

#[test]
fn recovery_retry_replaces_obsolete_errors_only_when_recovery_finishes() {
    let f = Fixture::new();
    f.submit();
    let mut record = claim().unwrap().unwrap();
    record.language = Some(crate::i18n::Language::En);
    save(&record).unwrap();
    let mut tx = f.transaction(&mut record);
    tx.phase = transaction::Phase::RollingBack;
    f.write_tx(&tx);
    reconcile(&mut record, Some(Err("restore service failed".into()))).unwrap();
    assert_eq!(record.status, Status::Recovering);
    assert_eq!(record.message.as_deref(), Some("restore service failed"));
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.message.as_deref(), Some("restore service failed"));
    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    reconcile(&mut record, None).unwrap();
    assert_eq!(
        record.message.as_deref(),
        Some("Operation rolled back; recovery completed")
    );
    assert_eq!(record.status, Status::Failed);
}

#[test]
fn persisted_legacy_network_operations_do_not_wedge_queue_while_new_submissions_are_rejected() {
    use std::net::Ipv4Addr;

    use crate::network::config::{
        Ipv4Cidr, MANAGEMENT_BRIDGE, NetworkMode, NetworkPlan, SelectedInterface, WanIpv4Config,
    };

    let f = Fixture::new();
    let root = normalize_install_root(&f.dir.join("landscape"))
        .unwrap()
        .canonical
        .to_string_lossy()
        .into_owned();

    let overlapping_plan = NetworkPlan {
        mode: NetworkMode::RoutedLan {
            wan: "ens3".into(),
            wan_ipv4: Some(WanIpv4Config::Static {
                address: "192.168.10.2/24".parse().unwrap(),
                gateway: Ipv4Addr::new(192, 168, 10, 254),
            }),
            lan: vec!["ens4".into()],
            management: "192.168.10.1/24".parse().unwrap(),
            dhcp_start: Ipv4Addr::new(192, 168, 10, 100),
            dhcp_end: Ipv4Addr::new(192, 168, 10, 250),
        },
        selected_macs: vec![
            SelectedInterface {
                name: "ens3".into(),
                mac: "02:00:00:00:00:03".into(),
            },
            SelectedInterface {
                name: "ens4".into(),
                mac: "02:00:00:00:00:04".into(),
            },
        ],
    };
    let reserved_plan = NetworkPlan {
        mode: NetworkMode::WanDhcp {
            wan: MANAGEMENT_BRIDGE.into(),
        },
        selected_macs: vec![SelectedInterface {
            name: MANAGEMENT_BRIDGE.into(),
            mac: "02:00:00:00:00:03".into(),
        }],
    };
    let zero_host_wan_plan = NetworkPlan {
        mode: NetworkMode::WanOnly {
            wan: "ens3".into(),
            address: Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 0),
                prefix: 24,
            },
            gateway: Ipv4Addr::new(192, 168, 10, 1),
        },
        selected_macs: vec![SelectedInterface {
            name: "ens3".into(),
            mac: "02:00:00:00:00:03".into(),
        }],
    };

    // New submissions with overlapping subnets, reserved names, or non-host WAN CIDRs
    // must be rejected.
    for plan in [&overlapping_plan, &reserved_plan, &zero_host_wan_plan] {
        let mut req = first_install_request();
        req.network = Some(plan.clone());
        assert!(install::submit(root.clone(), req, "Secret123").is_err());

        let mut req = reinit_request(&f);
        req.network = plan.clone();
        assert!(reinit::submit(root.clone(), req, "Secret123").is_err());
    }
    assert!(list().unwrap().is_empty());

    // Persist pre-upgrade cancelled install and reinit records with overlapping subnets
    // and legacy zero-host static WAN CIDRs.
    let mut legacy_install =
        install::submit(root.clone(), first_install_request(), "Secret123").unwrap();
    cancel(&legacy_install.id).unwrap();
    legacy_install.status = Status::Cancelled;
    legacy_install.cancellable = false;
    legacy_install.stage = Stage::Finished;
    legacy_install.install.as_mut().unwrap().network = Some(overlapping_plan.clone());
    save(&legacy_install).unwrap();

    let mut legacy_zero_host_install =
        install::submit(root.clone(), first_install_request(), "Secret123").unwrap();
    cancel(&legacy_zero_host_install.id).unwrap();
    legacy_zero_host_install.status = Status::Cancelled;
    legacy_zero_host_install.cancellable = false;
    legacy_zero_host_install.stage = Stage::Finished;
    legacy_zero_host_install.install.as_mut().unwrap().network = Some(zero_host_wan_plan.clone());
    save(&legacy_zero_host_install).unwrap();

    let mut legacy_reinit = reinit::submit(root.clone(), reinit_request(&f), "Secret123").unwrap();
    cancel(&legacy_reinit.id).unwrap();
    legacy_reinit.status = Status::Cancelled;
    legacy_reinit.cancellable = false;
    legacy_reinit.stage = Stage::Finished;
    legacy_reinit.reinit.as_mut().unwrap().network = overlapping_plan.clone();
    save(&legacy_reinit).unwrap();

    // Queue scanning/listing and unrelated operations must remain unblocked.
    let (scanned, _) = scan_queue().unwrap();
    assert_eq!(scanned.len(), 3);
    assert_eq!(list().unwrap().len(), 3);

    let unrelated = f.submit();
    let mut executed = Vec::new();
    assert!(
        execute_next(|record| {
            executed.push(record.id.clone());
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(executed, vec![unrelated.id.clone()]);
    assert_eq!(read(&unrelated.id).unwrap().status, Status::Succeeded);

    // Pre-upgrade queued records with overlapping subnets or zero-host static WAN
    // stay readable in the queue, fail individually during execution (cleaning up
    // their password input), and never wedge subsequent operations.
    let mut queued_install =
        install::submit(root.clone(), first_install_request(), "Secret123").unwrap();
    queued_install.install.as_mut().unwrap().network = Some(overlapping_plan.clone());
    save(&queued_install).unwrap();
    let install_secret = reinit::input_path(&queued_install.id).unwrap();
    assert!(install_secret.exists());

    let mut queued_zero_host =
        install::submit(root.clone(), first_install_request(), "Secret123").unwrap();
    queued_zero_host.install.as_mut().unwrap().network = Some(zero_host_wan_plan);
    save(&queued_zero_host).unwrap();
    let zero_host_secret = reinit::input_path(&queued_zero_host.id).unwrap();
    assert!(zero_host_secret.exists());

    let mut queued_reinit = reinit::submit(root.clone(), reinit_request(&f), "Secret123").unwrap();
    queued_reinit.reinit.as_mut().unwrap().network = overlapping_plan;
    save(&queued_reinit).unwrap();
    let reinit_secret = reinit::input_path(&queued_reinit.id).unwrap();
    assert!(reinit_secret.exists());

    let after = f.submit();
    let euid = unsafe { libc::geteuid() };
    assert!(execute_next(|record| reinit::take_password(record, euid).map(|_| ())).unwrap());
    assert_eq!(read(&queued_install.id).unwrap().status, Status::Failed);
    assert!(!install_secret.exists());

    assert!(execute_next(|record| reinit::take_password(record, euid).map(|_| ())).unwrap());
    assert_eq!(read(&queued_zero_host.id).unwrap().status, Status::Failed);
    assert!(!zero_host_secret.exists());

    assert!(execute_next(|record| reinit::take_password(record, euid).map(|_| ())).unwrap());
    assert_eq!(read(&queued_reinit.id).unwrap().status, Status::Failed);
    assert!(!reinit_secret.exists());

    assert!(execute_next(|_| Ok(())).unwrap());
    assert_eq!(read(&after.id).unwrap().status, Status::Succeeded);

    // Structurally invalid persisted CIDRs are still rejected without panicking.
    let mut corrupt = legacy_install;
    corrupt.install.as_mut().unwrap().network = Some(NetworkPlan {
        mode: NetworkMode::WanOnly {
            wan: "ens3".into(),
            address: Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 1),
                prefix: 0,
            },
            gateway: Ipv4Addr::new(192, 168, 10, 2),
        },
        selected_macs: vec![SelectedInterface {
            name: "ens3".into(),
            mac: "02:00:00:00:00:03".into(),
        }],
    });
    save(&corrupt).unwrap();
    assert!(read(&corrupt.id).is_err());
}

#[test]
fn frontend_local_archive_stages_cancels_cleans_orphans_and_verifies_sha256() {
    let f = Fixture::new();
    let sample_zip = f.dir.join("ui.zip");
    std::fs::write(&sample_zip, b"fake-zip-payload").unwrap();

    let (sha, size) = crate::release::artifacts::hash_file(&sample_zip).unwrap();
    // 1. 提交并取消：暂存 .pkg 随取消删除
    let record = frontend::submit_local_archive(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        "0.30.0-dev.1".into(),
        "a".repeat(64),
        &sample_zip,
        &sha,
        size,
    )
    .unwrap();
    let staged = frontend::pkg_path(&record.id).unwrap();
    assert!(staged.is_file());
    assert_eq!(cancel(&record.id).unwrap().status, Status::Cancelled);
    assert!(!staged.exists());

    // 2. 孤儿 .pkg 被 cleanup_orphan_inputs 回收
    let orphan_id = uuid::Uuid::now_v7().to_string();
    let orphan_pkg = frontend::pkg_path(&orphan_id).unwrap();
    std::fs::write(&orphan_pkg, b"orphan").unwrap();
    reinit::cleanup_orphan_inputs().unwrap();
    assert!(!orphan_pkg.exists());

    // 3. 提交后如果暂存文件被篡改，take_staged_archive 复核 SHA-256 拒绝
    let record2 = frontend::submit_local_archive(
        f.dir.join("landscape").to_string_lossy().into_owned(),
        "0.30.0-dev.1".into(),
        "a".repeat(64),
        &sample_zip,
        &sha,
        size,
    )
    .unwrap();
    let staged2 = frontend::pkg_path(&record2.id).unwrap();
    let FrontendOperationMode::LocalArchive {
        archive_sha256,
        archive_size,
    } = record2.frontend.as_ref().unwrap().mode.clone()
    else {
        panic!("expected LocalArchive mode");
    };
    std::fs::write(&staged2, b"tampered-payload").unwrap();
    let dest = f.dir.join("out.zip");
    assert!(frontend::take_staged_archive(&record2, &archive_sha256, archive_size, &dest).is_err());
    assert!(!dest.exists());
}

#[test]
fn metadata_promotion_and_already_verified_noop_report_success() {
    let f = Fixture::new();
    queued_asset(&f, Kind::Binary);
    let mut record = claim().unwrap().unwrap();
    reconcile(&mut record, Some(Ok(()))).unwrap();
    assert_eq!(record.status, Status::Succeeded);
    queued_asset(&f, Kind::Binary);
    let mut record = claim().unwrap().unwrap();
    let root = normalize_install_root(&f.dir.join("landscape")).unwrap();
    let mut tx =
        transaction::TransactionFile::new_repair_binary(&root, &semver::Version::new(1, 2, 3))
            .unwrap();
    tx.schema_version = 16;
    associate(&mut record, &tx).unwrap();
    transaction::begin(&root, &tx).unwrap();
    transaction::mark_phase(&root, &tx, transaction::Phase::Committed).unwrap();
    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::Succeeded);
    let mut bad = asset_request();
    bad.replace_sha256 = Some("bad".into());
    assert!(validate_request(Kind::Binary, Some(&bad)).is_err());
    bad.replace_sha256 = Some("a".repeat(64));
    assert!(validate_request(Kind::Static, Some(&bad)).is_err());
    assert!(validate_request(Kind::Binary, Some(&bad)).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn socket_rollback_is_bound_to_the_pending_restore_and_expired_confirmation_is_refused() {
    let fixture = Fixture::new();
    let (mut restore, mut tx) = claimed_restore(&fixture, 14);
    associate(&mut restore, &tx).unwrap();
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    let deadline = chrono::Utc::now() - chrono::Duration::seconds(1);
    tx.restore_confirmation
        .as_mut()
        .unwrap()
        .confirmation_deadline = deadline;
    fixture.write_tx(&tx);
    reconcile(&mut restore, Some(Ok(()))).unwrap();
    assert_eq!(
        socket::test_status(&restore)["confirmation_deadline"],
        serde_json::json!(deadline)
    );
    assert_eq!(
        socket::restore_decision(restore.clone(), true, fixture_boot_id),
        Err("not_awaiting_confirmation")
    );
    assert!(claim_kind(true).unwrap().is_none());
    let reply = socket::restore_decision(restore, false, fixture_boot_id).unwrap();
    let queued = claim_kind(true).unwrap().unwrap();
    assert_eq!(reply["operation_id"], queued.id);
    assert_eq!(queued.kind, Kind::NetworkRollback);
    assert_eq!(queued.network_transaction, Some(tx.transaction_id));
}

#[cfg(target_os = "linux")]
#[test]
fn network_rollback_observes_recovery_before_claim_or_association() {
    use crate::service::{host_network::TestInitManager, manager::ServiceManagerKind};
    for claimed in [false, true] {
        let (fixture, original) = pending_socket_restore();
        let mut tx = read_transaction(&original).unwrap().unwrap();
        let reply = socket::restore_decision(original, false, fixture_boot_id).unwrap();
        if claimed {
            claim_kind(true).unwrap().unwrap();
        }
        tx.phase = transaction::Phase::RolledBack;
        fixture.write_tx(&tx);
        let manager = TestInitManager::new(ServiceManagerKind::Openrc, &fixture.dir.join("etc"));
        process_one(&InstallRuntime::with_test_manager(Box::new(manager))).unwrap();
        let done = read(reply["operation_id"].as_str().unwrap()).unwrap();
        assert_eq!(done.transaction_id, Some(tx.transaction_id));
        assert_eq!((done.status, done.exit_code), (Status::Succeeded, Some(0)));
    }
}

#[cfg(target_os = "linux")]
pub(super) fn pending_socket_restore() -> (Fixture, Record) {
    let fixture = Fixture::new();
    let (mut restore, mut tx) = claimed_restore(&fixture, 14);
    associate(&mut restore, &tx).unwrap();
    tx.phase = transaction::Phase::AwaitingNetworkConfirmation;
    fixture.write_tx(&tx);
    reconcile(&mut restore, Some(Ok(()))).unwrap();
    (fixture, restore)
}

#[cfg(target_os = "linux")]
#[test]
fn socket_confirm_only_accepts_the_current_boot_and_restore_transaction() {
    let (_fixture, restore) = pending_socket_restore();
    let tx_id = restore.transaction_id.clone();
    let mut other = restore.clone();
    other.kind = Kind::Reinit;
    assert_eq!(
        socket::restore_decision(other, true, fixture_boot_id),
        Err("not_awaiting_confirmation")
    );
    assert_eq!(
        socket::restore_decision(restore.clone(), true, || Ok(
            uuid::Uuid::now_v7().to_string()
        )),
        Err("not_awaiting_confirmation")
    );
    assert!(claim_kind(true).unwrap().is_none());
    let reply = socket::restore_decision(restore, true, fixture_boot_id).unwrap();
    let queued = claim_kind(true).unwrap().unwrap();
    assert_eq!(reply["operation_id"], queued.id);
    assert_eq!(queued.kind, Kind::NetworkConfirm);
    assert_eq!(queued.network_transaction, tx_id);
}

#[test]
fn trial_decisions_share_receipts_reject_conflicts_and_recover_rollback() {
    let f = Fixture::new();
    let (r, mut tx) = trial_record(&f);
    tx.backup = Some(transaction::BackupRef {
        backup_id: "saved".into(),
        path: "backups/saved.lkb".into(),
        sha256: "d".repeat(64),
    });
    let submit = |kind| {
        enqueue_decision(kind, tx.transaction_id.clone(), || {
            Ok(r.install_root.clone())
        })
    };
    let first = submit(Kind::TrialRollback).ok().unwrap();
    assert_eq!(submit(Kind::TrialRollback).ok().unwrap().id, first.id);
    assert!(matches!(submit(Kind::TrialConfirm),Err(DecisionError::Conflict(id)) if id==first.id));
    assert!(claim().unwrap().is_none());
    let mut decision = claim_kind(true).unwrap().unwrap();
    associate(&mut decision, &tx).unwrap();
    f.write_tx(&tx);
    reconcile(&mut decision, None).unwrap();
    assert_eq!(decision.status, Status::Recovering);
    record_trial_rollback_failure(&tx, &InstallError::HealthCheck("private".into())).unwrap();
    assert_eq!(
        observed_outcome(&read(&first.id).unwrap()),
        Some((6, false))
    );
    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    reconcile(&mut decision, None).unwrap();
    assert_eq!(decision.status, Status::Succeeded);
    assert_eq!(submit(Kind::TrialRollback).ok().unwrap().id, first.id);
}

#[test]
fn accepted_trial_rollback_observes_recovery_before_claim() {
    use crate::service::{host_network::TestInitManager, manager::ServiceManagerKind};
    use crate::workflows::trial::validate_decision;
    let f = Fixture::new();
    let (r, mut tx) = trial_record(&f);
    let manager = TestInitManager::new(ServiceManagerKind::Openrc, &f.dir.join("etc"));
    let runtime = InstallRuntime::with_test_manager(Box::new(manager));
    tx.backup = Some(transaction::BackupRef {
        backup_id: "saved".into(),
        path: "backups/saved.lkb".into(),
        sha256: "d".repeat(64),
    });
    assert!(validate_decision(&tx, false).is_err());
    tx.phase = transaction::Phase::AwaitingTrialConfirmation;
    // A missing trial window prevents confirmation, never recovery.
    validate_decision(&tx, false).unwrap();
    let receipt = enqueue_decision(Kind::TrialRollback, tx.transaction_id.clone(), || {
        Ok(r.install_root)
    })
    .ok()
    .unwrap();
    tx.phase = transaction::Phase::RolledBack;
    f.write_tx(&tx);
    process_one(&runtime).unwrap();
    let done = read(&receipt.id).unwrap();
    assert_eq!(done.transaction_id.as_ref(), Some(&tx.transaction_id));
    assert_eq!(done.status, Status::Succeeded);
    assert_eq!(done.exit_code, Some(0));
}

#[test]
fn reconcile_noop_awaiting_confirmation_does_not_bump_revision() {
    let (_fixture, mut record) = pending_socket_restore();
    assert_eq!(record.status, Status::AwaitingConfirmation);
    assert!(!record.cancellable);
    let initial_revision = record.revision;

    reconcile(&mut record, None).unwrap();
    assert_eq!(record.status, Status::AwaitingConfirmation);
    assert_eq!(record.revision, initial_revision);
    assert_eq!(read(&record.id).unwrap().revision, initial_revision);
}

#[test]
fn frontend_submit_local_archive_validates_fields_before_staging() {
    let f = Fixture::new();
    // Point at a missing file so any attempt to stage before validation would
    // fail with Io/ArchiveChanged instead of Preflight validation error.
    let missing = f.dir.join("missing.zip");
    let bad_cases = [
        ("not-a-version", "a".repeat(64), "b".repeat(64), 13u64),
        ("1.0.0", "short".into(), "b".repeat(64), 13u64),
        ("1.0.0", "a".repeat(64), "bad-sha".into(), 13u64),
        ("1.0.0", "a".repeat(64), "b".repeat(64), 0u64),
    ];
    for (version, state_id, sha, size) in bad_cases {
        let err = frontend::submit_local_archive(
            f.dir.join("landscape").to_string_lossy().into_owned(),
            version.into(),
            state_id,
            &missing,
            &sha,
            size,
        )
        .unwrap_err();
        assert!(
            matches!(err, InstallError::Preflight(_)),
            "expected Preflight validation error before staging, got {err:?}"
        );
    }
    assert!(list().unwrap().is_empty());
    let has_tmp = std::fs::read_dir(directory())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains(".pkg"))
        })
        .unwrap_or(false);
    assert!(!has_tmp, "invalid requests must not stage temp files");
}
