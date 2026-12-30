//! Recovery policy for custom releases. The decision and complete pending state are
//! durable before either committing or restoring the previous release.
use crate::backup::rollback;
use crate::deployment::transaction::Protocol;
use crate::deployment::{
    layout,
    plan::InstallError,
    root::InstallRoot,
    state::{self, InstallState},
    transaction::{self, Phase, TransactionFile},
};
use crate::network::takeover::current_boot_id;
use crate::service::manager::ManagedService;
use crate::strict_tar::invalid;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
pub(super) struct Trial {
    pub(super) boot: String,
    pub(super) deadline: DateTime<Utc>,
    pub(super) pending: InstallState,
}
fn dir(tx: &TransactionFile) -> PathBuf {
    layout::territory_transactions_dir().join(&tx.transaction_id)
}
pub fn duration(s: &str) -> Result<u64, String> {
    let (number, factor) = if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600)
    } else {
        (s.strip_suffix('s').unwrap_or(s), 1)
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|s| (1..=86400).contains(s))
        .ok_or_else(|| "trial duration must be 1s to 24h".into())
}
pub fn protect_activation(tx: &TransactionFile, boot: &str) -> Result<(), InstallError> {
    rollback::write_file_atomic(&dir(tx).join("activation-boot-id"), boot.as_bytes(), 0o600)
}

pub fn startup_allowed(tx: &TransactionFile, boot: &str, now: DateTime<Utc>) -> bool {
    match tx.phase {
        Phase::Activating if tx.pending_start_boot_id.is_some() => false,
        Phase::Activating | Phase::Verifying => {
            std::fs::read_to_string(dir(tx).join("activation-boot-id"))
                .as_deref()
                .is_ok_and(|id| id == boot)
        }
        Phase::AwaitingTrialConfirmation => active(tx, boot, now),
        Phase::RollingBack => std::fs::read_to_string(dir(tx).join("restored-boot-id"))
            .as_deref()
            .is_ok_and(|id| id == boot),
        _ => true,
    }
}

pub fn begin(
    root: &InstallRoot,
    tx: &TransactionFile,
    pending: InstallState,
    seconds: u64,
) -> Result<(), InstallError> {
    let trial = Trial {
        boot: std::fs::read_to_string(dir(tx).join("activation-boot-id"))?,
        deadline: Utc::now() + chrono::Duration::seconds(seconds as i64),
        pending,
    };
    rollback::write_file_atomic(
        &dir(tx).join("trial.json"),
        &serde_json::to_vec(&trial)?,
        0o600,
    )?;
    super::operation_control::message(&format!(
        "Run lkit custom confirm by {} or lkit custom rollback to revert.",
        trial.deadline.to_rfc3339()
    ))?;
    transaction::mark_phase(root, tx, Phase::AwaitingTrialConfirmation)
}
#[cfg(all(target_os = "linux", feature = "experimental-sse"))]
pub(crate) fn deadline(tx: &TransactionFile) -> Result<DateTime<Utc>, InstallError> {
    Ok(read(tx)?.deadline)
}

fn read(tx: &TransactionFile) -> Result<Trial, InstallError> {
    let trial: Trial = serde_json::from_slice(&std::fs::read(dir(tx).join("trial.json"))?)?;
    state::validate_state(&trial.pending)?;
    if !tx.uses(Protocol::ProtectedSwitch)
        || Some(&trial.pending.active_version) != tx.target_version.as_ref()
        || trial.pending.canonical_install_root != tx.canonical_install_root
        || trial.pending.last_transaction_id.as_ref() != Some(&tx.transaction_id)
    {
        return Err(invalid("invalid trial identity"));
    }
    Ok(trial)
}
/// Validate both sides of a trial, even when the release paths are identical.
pub(super) fn inspect(
    root: &InstallRoot,
    tx: &TransactionFile,
    committed: &InstallState,
) -> Result<Trial, InstallError> {
    let trial = read(tx)?;
    if committed.canonical_install_root != tx.canonical_install_root
        || tx.from_version.as_ref() != Some(&committed.active_version)
        || trial.pending.service.manager != committed.service.manager
        || committed.last_transaction_id.as_ref() == Some(&tx.transaction_id)
        || committed != &rollback::read_state_snapshot(root, &tx.transaction_id)?
    {
        return Err(InstallError::CorruptedTransaction(
            "trial baseline does not match the committed installation".into(),
        ));
    }
    state::validate_activation(root, &trial.pending)?;
    if crate::deployment::legality::inspect_backend(root, &trial.pending)?.status
        == crate::deployment::legality::BackendStatus::Drifted
        || std::fs::read_link(root.canonical.join("current"))?
            != std::path::Path::new(tx.target_release.as_deref().unwrap_or_default())
    {
        return Err(InstallError::ActivationDrift(
            "trial deployment changed, run lkit custom rollback".into(),
        ));
    }
    Ok(trial)
}

pub(super) fn verify_frontend(
    root: &InstallRoot,
    pending: &InstallState,
) -> Result<(), InstallError> {
    let release = root
        .canonical
        .join("releases")
        .join(&pending.active_version);
    let pages = release.join("static");
    let archive = release.join("static.zip");
    let expected = &pending.assets.static_archive;
    let tree = pending
        .frontend
        .as_ref()
        .and_then(|f| f.tree_sha256.as_ref());
    if std::fs::symlink_metadata(&archive).is_ok_and(|m| m.is_file() && m.len() == expected.size)
        && crate::release::artifacts::hash_file(&archive)
            .is_ok_and(|(sha, size)| sha == expected.sha256 && size == expected.size)
        && std::fs::symlink_metadata(&pages).is_ok_and(|m| m.is_dir())
        && tree.is_some_and(|digest| {
            super::repair_snapshot::tree_digest(&pages).is_ok_and(|actual| &actual == digest)
        })
    {
        return Ok(());
    }
    Err(InstallError::ActivationDrift(
        "cannot verify trial pages or static.zip, run lkit custom rollback".into(),
    ))
}

fn expired(saved: &str, deadline: DateTime<Utc>, boot: &str, now: DateTime<Utc>) -> bool {
    boot != saved || now >= deadline
}
pub fn active(tx: &TransactionFile, boot: &str, now: DateTime<Utc>) -> bool {
    read(tx).is_ok_and(|t| !expired(&t.boot, t.deadline, boot, now))
}
pub fn finalize(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    let trial = read(tx)?;
    state::write_state(root, &trial.pending)?;
    super::switch::cleanup_publication(root, tx)?;
    transaction::mark_phase(root, tx, Phase::Committed)?;
    Ok(())
}
pub(super) fn cleanup_original(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    let workspace = transaction::workspace::directory(root, tx)?;
    let replaced = workspace.join("replaced-release");
    match std::fs::symlink_metadata(&replaced) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(replaced)?,
        Ok(_) => return Err(invalid("saved original release is not a real directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match rollback::sync_directory(&workspace) {
        Err(InstallError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
const ROLLBACK_FAILURE: &str = "rollback-failed.txt";

pub(crate) fn set_rollback_failure(
    tx: &TransactionFile,
    failure: Option<&InstallError>,
) -> Result<(), InstallError> {
    if let Some(error) = failure {
        // Never copy raw service output or configuration into observer diagnostics.
        let reason = match error {
            InstallError::HealthCheck(_) => "Restored service failed its health check.",
            InstallError::Systemd(_) => "Service management failed during rollback.",
            InstallError::InvalidBackup(_) => "Protection backup validation failed.",
            InstallError::Io(_) => "Filesystem operation failed during rollback.",
            _ => "Trial rollback failed. The daemon will retry recovery.",
        };
        let dir = rollback::ensure_transaction_dir(&tx.transaction_id)?;
        return rollback::write_file_atomic(&dir.join(ROLLBACK_FAILURE), reason.as_bytes(), 0o600);
    }
    let dir = rollback::validate_transaction_dir(&tx.transaction_id)?;
    match std::fs::remove_file(dir.join(ROLLBACK_FAILURE)) {
        Ok(()) => rollback::sync_directory(&dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn rollback_outcome(tx: &TransactionFile) -> Result<Option<u8>, InstallError> {
    if tx.phase == Phase::RolledBack {
        return Ok(Some(0));
    }
    if tx.phase.is_terminal() {
        return Ok(Some(6));
    }
    match std::fs::read_to_string(dir(tx).join(ROLLBACK_FAILURE)) {
        Ok(reason) => {
            eprintln!("lkit custom rollback: {reason}");
            Ok(Some(6))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn verify_service(pending: &InstallState) -> Result<(), InstallError> {
    let manager = crate::deployment::runtime::InstallRuntime::production().service_manager;
    if manager.kind() != pending.service.manager
        || !manager.is_active(ManagedService::LandscapeRouter)?
    {
        return Err(invalid("trial deployment changed or stopped"));
    }
    crate::deployment::legality::verify_running_backend(
        manager.as_ref(),
        &pending.assets.webserver.sha256,
    )?;
    Ok(())
}

pub async fn decide(confirm: bool, expected_id: Option<&str>) -> Result<u8, InstallError> {
    crate::daemon::require_capability(crate::daemon_operations::custom::CAPABILITY)?;
    let id = {
        let _guard = crate::deployment::lock::acquire_install_lock()?;
        let root = state::discover_landscape_root()?.ok_or_else(|| invalid("no installation"))?;
        let tx = transaction::find_unfinished(&root)?
            .filter(|t| t.phase == Phase::AwaitingTrialConfirmation)
            .ok_or_else(|| invalid("no pending custom trial"))?;
        if expected_id.is_some_and(|expected| expected != tx.transaction_id) {
            return Err(invalid("pending trial changed, review it again"));
        }
        if confirm {
            let committed = state::read_state()?.ok_or_else(|| invalid("no installation"))?;
            let trial = inspect(&root, &tx, &committed)?;
            verify_frontend(&root, &trial.pending)?;
            verify_service(&trial.pending)?;
            if expired(&trial.boot, trial.deadline, &current_boot_id()?, Utc::now()) {
                return Err(invalid("trial has expired"));
            }
            transaction::mark_phase(&root, &tx, Phase::Finalizing)?;
            finalize(&root, &tx)?;
            return Ok(0);
        }
        transaction::mark_phase(&root, &tx, Phase::RollingBack)?;
        tx.transaction_id
    };
    // The daemon owns service stop/start and the rollback health check.
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let tx: TransactionFile = serde_json::from_slice(&std::fs::read(
            layout::territory_transactions_dir().join(format!("{id}.json")),
        )?)?;
        if let Some(code) = rollback_outcome(&tx)? {
            return Ok(code);
        }
        crate::daemon::require_capability(crate::daemon_operations::custom::CAPABILITY)?;
        if crate::daemon_operations::list()?
            .iter()
            .any(|r| r.transaction_id.as_ref() == Some(&id) && r.exit_code == Some(6))
        {
            return Ok(6);
        }
    }
}

pub fn save_original(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    let old = root.canonical.join(tx.previous_current.as_ref().unwrap());
    let digest = super::repair_snapshot::tree_digest(&old)?;
    rollback::write_file_atomic(
        &dir(tx).join("original-release.sha256"),
        digest.as_bytes(),
        0o600,
    )
}
pub fn restore_original(
    root: &InstallRoot,
    tx: &TransactionFile,
    version: &str,
) -> Result<(), InstallError> {
    let workspace = transaction::workspace::directory(root, tx)?;
    rollback::reconcile_pending_release_rebuild(root, &workspace, version)?;
    let saved = workspace.join("replaced-release");
    let source = if saved.try_exists()? {
        saved
    } else {
        root.canonical.join("releases").join(version)
    };
    if super::repair_snapshot::tree_digest(&source)?
        != std::fs::read_to_string(dir(tx).join("original-release.sha256"))?
    {
        return Err(InstallError::CorruptedTransaction(
            "original release digest mismatch".into(),
        ));
    }
    rollback::restore_replaced_release_dir(root, &workspace, version)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_failure_is_observable_without_an_operation_and_cleared_on_retry() {
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let root = InstallRoot {
            canonical: work.0.clone(),
            install_root: work.0.clone(),
        };
        let v = semver::Version::new(1, 0, 0);
        let mut tx = TransactionFile::new_switch(&root, &v, &v).unwrap();
        tx.schema_version = 15;
        tx.phase = Phase::RollingBack;
        assert_eq!(rollback_outcome(&tx).unwrap(), None);
        set_rollback_failure(&tx, Some(&InstallError::HealthCheck("secret".into()))).unwrap();
        assert!(crate::daemon_operations::list().unwrap().is_empty());
        assert_eq!(rollback_outcome(&tx).unwrap(), Some(6));
        let path = dir(&tx).join(ROLLBACK_FAILURE);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret"));
        tx.phase = Phase::RolledBack;
        assert_eq!(rollback_outcome(&tx).unwrap(), Some(0));
        set_rollback_failure(&tx, None).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn trial_deadline_is_exclusive_and_boot_bound() {
        let now = Utc::now();
        assert!(expired("a", now, "a", now));
        assert!(expired("a", now + chrono::Duration::seconds(1), "b", now));
        assert!(!expired("a", now + chrono::Duration::seconds(1), "a", now));
        assert_eq!(duration("5m").unwrap(), 300);
        for s in ["", "0s", "25h", "1d", "-1m", "99999999999999999999h"] {
            assert!(duration(s).is_err());
        }
    }
    #[test]
    fn same_version_commit_removes_only_owned_staging_and_can_retry() {
        let w = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&w.0.join("territory"));
        let root = crate::deployment::root::normalize_install_root(&w.0.join("install")).unwrap();
        let version = semver::Version::new(1, 0, 0);
        let live = root.canonical.join("releases/1.0.0");
        std::fs::create_dir_all(&live).unwrap();
        for build in ["first", "second"] {
            let mut tx = TransactionFile::new_switch(&root, &version, &version).unwrap();
            tx.select_protocol(Protocol::ProtectedSwitch);
            transaction::workspace::select(&mut tx);
            let workspace = transaction::workspace::prepare(&root, &tx).unwrap();
            let saved = workspace.join("replaced-release");
            std::fs::create_dir(&saved).unwrap();
            let directory = rollback::ensure_transaction_dir(&tx.transaction_id).unwrap();
            let target = directory.join("target");
            let evidence = directory.join("trial.json");
            std::fs::write(&evidence, build).unwrap();
            std::fs::write(live.join("landscape-webserver"), build).unwrap();
            std::os::unix::fs::symlink(&live, &target).unwrap();
            assert!(super::super::switch::cleanup_publication(&root, &tx).is_err());
            std::fs::remove_file(&target).unwrap();
            let source = super::super::input::staged_release(&tx).unwrap();
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("landscape-webserver"), build).unwrap();
            for _ in 0..2 {
                super::super::switch::cleanup_publication(&root, &tx).unwrap();
                assert!(!target.exists() && !saved.exists());
                assert_eq!(std::fs::read_to_string(&evidence).unwrap(), build);
                assert_eq!(
                    std::fs::read_to_string(live.join("landscape-webserver")).unwrap(),
                    build
                );
            }
        }
    }

    #[test]
    fn full_release_swap_restores_distinct_baseline_tree_and_binary() {
        let w = crate::package::Work::new().unwrap();
        let _g = layout::test_territory(&w.0.join("territory"));
        let root = InstallRoot {
            canonical: w.0.clone(),
            install_root: w.0.clone(),
        };
        let v = semver::Version::new(1, 0, 0);
        let mut tx = TransactionFile::new_switch(&root, &v, &v).unwrap();
        tx.schema_version = 15;
        transaction::workspace::select(&mut tx);
        let live = w.0.join("releases/1.0.0");
        let new = w.0.join("staged");
        for (path, label) in [(&live, "old"), (&new, "new")] {
            std::fs::create_dir_all(path.join("static")).unwrap();
            for name in ["landscape-webserver", "static.zip", "static/index.html"] {
                std::fs::write(path.join(name), format!("{label}-{name}")).unwrap();
            }
        }
        std::fs::create_dir_all(dir(&tx)).unwrap();
        let workspace = transaction::workspace::prepare(&root, &tx).unwrap();
        save_original(&root, &tx).unwrap();
        rollback::rebuild_release_from_backup(&root, &workspace, "1.0.0", &new).unwrap();
        assert_eq!(
            std::fs::read_to_string(live.join("static/index.html")).unwrap(),
            "new-static/index.html"
        );
        restore_original(&root, &tx, "1.0.0").unwrap();
        restore_original(&root, &tx, "1.0.0").unwrap();
        for name in ["landscape-webserver", "static.zip", "static/index.html"] {
            assert_eq!(
                std::fs::read_to_string(live.join(name)).unwrap(),
                format!("old-{name}")
            );
        }
    }
}
