//! Transactional service definition migration, without restarting Landscape.
use crate::deployment::plan::InstallError;
use crate::deployment::transaction::Protocol;
use crate::deployment::{layout, root::InstallRoot, runtime::InstallRuntime, state, transaction};
use crate::release::artifacts::hash_str;
use crate::service::manager::{
    self, ManagedService, ServiceBefore, ServiceManager, ServiceManagerKind, SystemRegistration,
};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use transaction::{Operation, Phase, TransactionFile};

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    backend: ServiceManagerKind,
    original: String,
    replacement: String,
    permissions: u32,
    before: ServiceBefore,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    startup_links: Option<String>,
    state: state::InstallState,
}

fn failure(message: &str) -> InstallError {
    InstallError::Preflight(message.into())
}
fn definition(root: &InstallRoot) -> PathBuf {
    root.canonical.join("service/landscape-router.service")
}
fn snapshot_path(tx: &TransactionFile) -> PathBuf {
    layout::territory_transactions_dir()
        .join(&tx.transaction_id)
        .join("service-repair.json")
}

#[cfg(feature = "test-support")]
pub(crate) fn run(runtime: &InstallRuntime) -> Result<(), InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(failure("service repair requires root"));
    }
    let _lock = crate::deployment::lock::acquire_install_lock()?;
    run_locked(runtime, &mut |_| Ok(()))
}

/// The caller owns the installation lock for the entire operation.
pub(crate) fn run_locked(
    runtime: &InstallRuntime,
    associate: &mut dyn FnMut(&TransactionFile) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let root =
        state::discover_landscape_root()?.ok_or_else(|| failure("no Landscape installation"))?;
    if transaction::find_unfinished(&root)?.is_some() {
        return Err(failure(
            "finish the pending transaction before repairing the service",
        ));
    }
    if runtime.test_runtime_path.is_none() {
        crate::daemon::require_capability("service-repair-v1.pid")?;
    }
    let manager = runtime.service_manager.as_ref();
    if !matches!(manager.probe(), manager::Availability::Available { .. }) {
        return Err(failure("service manager is unavailable"));
    }
    repair_associated(&root, manager, associate)
}

#[cfg(test)]
fn repair(root: &InstallRoot, manager: &dyn ServiceManager) -> Result<(), InstallError> {
    repair_associated_in_boot(root, manager, &mut |_| Ok(()), tests::BOOT_A)
}

fn repair_associated(
    root: &InstallRoot,
    manager: &dyn ServiceManager,
    associate: &mut dyn FnMut(&TransactionFile) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let boot_id = crate::network::takeover::current_boot_id()?;
    repair_associated_in_boot(root, manager, associate, &boot_id)
}

fn repair_associated_in_boot(
    root: &InstallRoot,
    manager: &dyn ServiceManager,
    associate: &mut dyn FnMut(&TransactionFile) -> Result<(), InstallError>,
    boot_id: &str,
) -> Result<(), InstallError> {
    let current_boot =
        uuid::Uuid::parse_str(boot_id).map_err(|_| failure("invalid host boot id"))?;
    let installed =
        state::load_state(root)?.ok_or_else(|| failure("missing committed installation state"))?;
    if installed.service.manager != manager.kind() {
        return Err(failure("service backend does not match installation"));
    }
    let path = definition(root);
    let original = std::fs::read_to_string(&path).map_err(InstallError::Io)?;
    let before = manager::capture_before(manager, ManagedService::LandscapeRouter)?;
    before.validate_for_backend(manager.kind())?;
    if let Some(links) = &before.systemd_links
        && uuid::Uuid::parse_str(&links.boot_id).ok() != Some(current_boot)
    {
        return Err(failure(
            "service enablement boot id does not match current boot",
        ));
    }
    check_registration(manager, &path)?;
    if installed.service.definition_sha256.as_deref() != Some(&hash_str(&original)) {
        return Err(failure(
            "service definition differs from its recorded identity; refusing to overwrite",
        ));
    }
    let replacement =
        manager.render_definition(ManagedService::LandscapeRouter, &root.canonical)?;
    manager.validate_definition(
        ManagedService::LandscapeRouter,
        &replacement,
        &root.canonical,
    )?;
    let permissions = std::fs::symlink_metadata(&path).map_err(InstallError::Io)?;
    if !permissions.file_type().is_file() {
        return Err(failure("service definition must be a regular file"));
    }
    let needs_refresh = manager.definition_needs_refresh(ManagedService::LandscapeRouter, &path)?;
    if original == replacement && !needs_refresh {
        return Ok(());
    }
    let mut tx = TransactionFile::new_install(
        root,
        &semver::Version::parse(&installed.active_version)
            .map_err(|_| failure("invalid active version"))?,
    )?;
    tx.operation = Operation::RepairService;
    tx.select_protocol(Protocol::ServiceRepair);
    tx.target_release = None;
    tx.systemd_before = Some(before.clone());
    associate(&tx)?;
    transaction::begin(root, &tx)?;
    let snapshot = Snapshot {
        version: 1,
        backend: manager.kind(),
        original,
        replacement,
        permissions: permissions.permissions().mode() & 0o7777,
        before,
        boot_id: Some(boot_id.to_owned()),
        startup_links: manager.startup_links(ManagedService::LandscapeRouter)?,
        state: installed,
    };
    let result = (|| {
        write_snapshot(&tx, &snapshot)?;
        transaction::mark_phase(root, &tx, Phase::Prepared)?;
        transaction::mark_phase(root, &tx, Phase::Activating)?;
        atomic_write(&path, snapshot.replacement.as_bytes(), snapshot.permissions)?;
        manager.refresh_definition(ManagedService::LandscapeRouter, &path)?;
        verify_in_boot(root, &snapshot, manager, true, Some(boot_id))?;
        transaction::mark_phase(root, &tx, Phase::Finalizing)?;
        tx.phase = Phase::Finalizing;
        commit(root, &tx, &snapshot, Some(boot_id))
    })();
    if let Err(error) = result {
        // Reload the durable phase: a failed phase write must not choose the
        // opposite recovery direction from a successfully persisted commit.
        if let Some(pending) = transaction::find_unfinished(root)? {
            recover_with_boot_id(root, &pending, manager, || Ok(boot_id.to_owned()))?;
        }
        return Err(error);
    }
    Ok(())
}

fn check_registration(manager: &dyn ServiceManager, path: &Path) -> Result<(), InstallError> {
    if !matches!(manager.query_registration(ManagedService::LandscapeRouter)?, SystemRegistration::Symlink {target} if target == path)
    {
        return Err(failure(
            "service registration is missing or points to a foreign definition",
        ));
    }
    Ok(())
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path must include a parent directory",
            ))
        })?;
    let file_name = path.file_name().ok_or_else(|| {
        InstallError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path must include a file name",
        ))
    })?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(format!(".{}.tmp", uuid::Uuid::now_v7()));
    let temporary = parent.join(temp_name);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&temporary)
        .map_err(InstallError::Io)?;
    let write_and_rename = (|| {
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if let Err(error) = write_and_rename {
        let _ = std::fs::remove_file(&temporary);
        return Err(InstallError::Io(error));
    }
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(InstallError::Io)
}
fn write_snapshot(tx: &TransactionFile, snapshot: &Snapshot) -> Result<(), InstallError> {
    let path = snapshot_path(tx);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(InstallError::Io)?;
    }
    atomic_write(
        &path,
        &serde_json::to_vec(snapshot).map_err(InstallError::StateWrite)?,
        0o600,
    )
}
fn verify_in_boot(
    root: &InstallRoot,
    snapshot: &Snapshot,
    manager: &dyn ServiceManager,
    target: bool,
    current_boot_id: Option<&str>,
) -> Result<(), InstallError> {
    check_registration(manager, &definition(root))?;
    let expected = if target {
        &snapshot.replacement
    } else {
        &snapshot.original
    };
    if std::fs::read_to_string(definition(root)).map_err(InstallError::Io)? != *expected {
        return Err(failure("service definition verification failed"));
    }
    if manager.definition_needs_refresh(ManagedService::LandscapeRouter, &definition(root))? {
        return Err(failure("published service definition verification failed"));
    }
    if !crate::service::host_network::startup_links_snapshots_match(
        manager
            .startup_links(ManagedService::LandscapeRouter)?
            .as_deref(),
        snapshot.startup_links.as_deref(),
    )? {
        return Err(failure("service startup links changed during repair"));
    }
    if !snapshot.before.matches_current_state_in_boot(
        &manager.capture_enablement(ManagedService::LandscapeRouter)?,
        manager.is_active(ManagedService::LandscapeRouter)?,
        snapshot.boot_id.as_deref(),
        current_boot_id,
    )? {
        return Err(failure("service state changed during definition repair"));
    }
    Ok(())
}
fn effective_enabled(
    before: &ServiceBefore,
    current_boot_id: Option<&str>,
) -> Result<bool, InstallError> {
    before.validate()?;
    let enablement = before.enablement();
    if enablement.systemd_links.is_none() {
        return Ok(enablement.enabled);
    }
    let boot_id = current_boot_id.ok_or_else(|| failure("invalid host boot id"))?;
    Ok(enablement.enabled_for_boot(boot_id))
}
fn commit(
    root: &InstallRoot,
    tx: &TransactionFile,
    snapshot: &Snapshot,
    current_boot_id: Option<&str>,
) -> Result<(), InstallError> {
    let mut installed = snapshot.state.clone();
    installed.service.enabled = effective_enabled(&snapshot.before, current_boot_id)?;
    installed.service.definition_sha256 = Some(hash_str(&snapshot.replacement));
    installed.last_transaction_id = Some(tx.transaction_id.clone());
    installed.committed_at = Some(chrono::Utc::now());
    state::write_state(root, &installed)?;
    transaction::mark_phase(root, tx, Phase::Committed)
}

pub(crate) fn recover(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    recover_with_boot_id(root, tx, manager, crate::network::takeover::current_boot_id)
}

#[cfg(test)]
fn recover_in_boot(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
    current_boot_id: &str,
) -> Result<(), InstallError> {
    recover_with_boot_id(root, tx, manager, || Ok(current_boot_id.to_owned()))
}

fn recover_with_boot_id(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
    current_boot_id: impl FnOnce() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    if tx.phase == Phase::Preparing {
        // The definition cannot have changed before Prepared is persisted.
        return transaction::mark_phase(root, tx, Phase::Failed);
    }
    let snapshot: Snapshot =
        serde_json::from_slice(&std::fs::read(snapshot_path(tx)).map_err(InstallError::Io)?)
            .map_err(|e| InstallError::CorruptedTransaction(e.to_string()))?;
    if snapshot.version != 1
        || snapshot.backend != manager.kind()
        || snapshot.state.canonical_install_root != root.canonical.to_string_lossy()
        || snapshot.state.service.definition_sha256.as_deref()
            != Some(&hash_str(&snapshot.original))
    {
        return Err(failure("invalid service repair snapshot"));
    }
    snapshot.before.validate_for_backend(snapshot.backend)?;
    if let Some(ref boot_id) = snapshot.boot_id {
        let snapshot_boot = uuid::Uuid::parse_str(boot_id).map_err(|_| {
            InstallError::CorruptedTransaction("invalid service repair snapshot boot id".into())
        })?;
        if let Some(links) = &snapshot.before.systemd_links
            && uuid::Uuid::parse_str(&links.boot_id).ok() != Some(snapshot_boot)
        {
            return Err(InstallError::CorruptedTransaction(
                "service repair snapshot boot id does not match systemd links".into(),
            ));
        }
    }
    state::validate_state(&snapshot.state)?;
    check_registration(manager, &definition(root))?;
    if !std::fs::symlink_metadata(definition(root))
        .map_err(InstallError::Io)?
        .file_type()
        .is_file()
    {
        return Err(failure("service definition is no longer a regular file"));
    }
    if tx.systemd_before.as_ref() != Some(&snapshot.before) {
        return Err(failure(
            "service repair snapshot does not match transaction",
        ));
    }
    let current = std::fs::read_to_string(definition(root)).map_err(InstallError::Io)?;
    if current != snapshot.original && current != snapshot.replacement {
        return Err(failure(
            "service definition changed externally; refusing recovery overwrite",
        ));
    }
    let current_boot = if snapshot.boot_id.is_some() || snapshot.before.systemd_links.is_some() {
        let boot = current_boot_id()?;
        if uuid::Uuid::parse_str(&boot).is_err() {
            return Err(failure("invalid host boot id"));
        }
        Some(boot)
    } else {
        None
    };
    if tx.phase == Phase::Finalizing {
        manager.validate_definition(
            ManagedService::LandscapeRouter,
            &snapshot.replacement,
            &root.canonical,
        )?;
        manager.refresh_definition(ManagedService::LandscapeRouter, &definition(root))?;
        verify_in_boot(root, &snapshot, manager, true, current_boot.as_deref())?;
        return commit(root, tx, &snapshot, current_boot.as_deref());
    }
    transaction::mark_phase(root, tx, Phase::RollingBack)?;
    atomic_write(
        &definition(root),
        snapshot.original.as_bytes(),
        snapshot.permissions,
    )?;
    manager.refresh_definition(ManagedService::LandscapeRouter, &definition(root))?;
    verify_in_boot(root, &snapshot, manager, false, current_boot.as_deref())?;
    let mut restored = snapshot.state.clone();
    restored.service.enabled = effective_enabled(&snapshot.before, current_boot.as_deref())?;
    state::write_state(root, &restored)?;
    transaction::mark_phase(root, tx, Phase::RolledBack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Fake {
        path: PathBuf,
        backend: ServiceManagerKind,
        running: std::sync::atomic::AtomicBool,
        enabled: bool,
        failures: AtomicUsize,
        stops: AtomicUsize,
        starts: AtomicUsize,
        registrations: AtomicUsize,
        needs_publication: std::sync::atomic::AtomicBool,
        published: std::sync::Mutex<String>,
        sysvinit_links: Option<crate::service::sysvinit::Sysvinit>,
    }
    impl ServiceManager for Fake {
        fn kind(&self) -> ServiceManagerKind {
            self.backend
        }
        fn probe(&self) -> manager::Availability {
            manager::Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "landscape-router.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
            Ok("new startup-check".into())
        }
        fn validate_definition(
            &self,
            _: ManagedService,
            text: &str,
            _: &Path,
        ) -> Result<(), InstallError> {
            if text == "new startup-check" {
                Ok(())
            } else {
                Err(failure("invalid definition"))
            }
        }
        fn query_registration(
            &self,
            _: ManagedService,
        ) -> Result<SystemRegistration, InstallError> {
            Ok(SystemRegistration::Symlink {
                target: self.path.clone(),
            })
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            panic!("must not change registration")
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            panic!("must not unregister")
        }
        fn startup_links(&self, service: ManagedService) -> Result<Option<String>, InstallError> {
            match &self.sysvinit_links {
                Some(sysv) => crate::service::host_network::startup_links_snapshot(sysv, service),
                None => Ok(None),
            }
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.enabled)
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("must not enable")
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("must not disable")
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
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.running.store(false, Ordering::SeqCst);
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            panic!("must not restart")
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
            self.registrations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.path
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn refresh(&self) -> Result<(), InstallError> {
            if self
                .failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                Err(failure("injected reload failure"))
            } else {
                Ok(())
            }
        }
        fn definition_needs_refresh(
            &self,
            _: ManagedService,
            _: &Path,
        ) -> Result<bool, InstallError> {
            Ok(self.needs_publication.load(Ordering::SeqCst))
        }
        fn refresh_definition(&self, _: ManagedService, origin: &Path) -> Result<(), InstallError> {
            assert_eq!(origin, self.path);
            self.refresh()?;
            *self.published.lock().unwrap() =
                std::fs::read_to_string(origin).map_err(InstallError::Io)?;
            self.needs_publication.store(false, Ordering::SeqCst);
            Ok(())
        }
    }
    fn setup(
        path: &Path,
        backend: ServiceManagerKind,
        active: bool,
        enabled: bool,
    ) -> (InstallRoot, Fake) {
        std::fs::create_dir_all(path.join("service")).unwrap();
        std::fs::create_dir_all(path.join("releases/1.0.0")).unwrap();
        std::os::unix::fs::symlink("releases/1.0.0", path.join("current")).unwrap();
        let root = crate::deployment::root::normalize_install_root(path).unwrap();
        atomic_write(&definition(&root), b"old definition", 0o750).unwrap();
        let installed: state::InstallState = serde_json::from_value(serde_json::json!({
            "schema_version":1, "layout_version":2, "install_root":path, "canonical_install_root":path,
            "active_version":"1.0.0", "assets":{"webserver":{"architecture":"x86_64","sha256":"a".repeat(64),"size":1},"static_archive":{"sha256":"b".repeat(64),"size":1}},
            "initialization":{"status":"complete","lock_present":true,"initialized_at":chrono::Utc::now()},
            "service":{"manager":backend,"registered":true,"enabled":enabled,"verified":true,"definition_path":"service/landscape-router.service","definition_sha256":hash_str("old definition")},
            "last_transaction_id":null,"committed_at":chrono::Utc::now()
        })).unwrap();
        state::write_state(&root, &installed).unwrap();
        let manager = Fake {
            path: definition(&root),
            backend,
            running: std::sync::atomic::AtomicBool::new(active),
            enabled,
            failures: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            starts: AtomicUsize::new(0),
            registrations: AtomicUsize::new(0),
            needs_publication: std::sync::atomic::AtomicBool::new(false),
            published: std::sync::Mutex::new("old definition".into()),
            sysvinit_links: None,
        };
        (root, manager)
    }
    #[test]
    fn association_must_succeed_before_transaction_or_service_mutation() {
        let dir =
            std::env::temp_dir().join(format!("lkit-service-associate-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&dir.join("territory"));
        let (root, manager) = setup(
            &dir.join("landscape"),
            ServiceManagerKind::Systemd,
            false,
            false,
        );
        let mut calls = 0;
        let result = repair_associated_in_boot(
            &root,
            &manager,
            &mut |tx| {
                calls += 1;
                assert!(
                    !layout::territory_transactions_dir()
                        .join(format!("{}.json", tx.transaction_id))
                        .exists()
                );
                assert_eq!(
                    std::fs::read_to_string(&manager.path).unwrap(),
                    "old definition"
                );
                Err(failure("operation association could not be persisted"))
            },
            BOOT_A,
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert!(transaction::find_unfinished(&root).unwrap().is_none());
        assert_eq!(
            std::fs::read_to_string(&manager.path).unwrap(),
            "old definition"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unchanged_original_still_publishes_the_boot_definition_transactionally() {
        let dir =
            std::env::temp_dir().join(format!("lkit-service-publication-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&dir.join("territory"));
        let (root, manager) = setup(
            &dir.join("landscape"),
            ServiceManagerKind::Systemd,
            false,
            false,
        );
        atomic_write(&manager.path, b"new startup-check", 0o750).unwrap();
        let mut installed = state::load_state(&root).unwrap().unwrap();
        installed.service.definition_sha256 = Some(hash_str("new startup-check"));
        state::write_state(&root, &installed).unwrap();
        manager.needs_publication.store(true, Ordering::SeqCst);
        repair(&root, &manager).unwrap();
        assert_eq!(*manager.published.lock().unwrap(), "new startup-check");
        let committed = state::load_state(&root).unwrap().unwrap();
        assert!(committed.last_transaction_id.is_some());
        assert_eq!(manager.starts.load(Ordering::SeqCst), 0);
        assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
        repair(&root, &manager).unwrap();
        assert_eq!(state::load_state(&root).unwrap().unwrap(), committed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrates_all_backends_without_changing_runtime_and_is_idempotent() {
        for backend in ServiceManagerKind::supported() {
            for (active, enabled) in [(true, true), (true, false), (false, true), (false, false)] {
                let dir = std::env::temp_dir()
                    .join(format!("lkit-service-repair-{}", uuid::Uuid::now_v7()));
                let _guard = layout::test_territory(&dir.join("territory"));
                let (root, manager) = setup(&dir.join("landscape"), backend, active, enabled);
                repair(&root, &manager).unwrap();
                assert_eq!(
                    std::fs::read_to_string(&manager.path).unwrap(),
                    "new startup-check"
                );
                assert_eq!(
                    std::fs::metadata(&manager.path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o750
                );
                let installed = state::load_state(&root).unwrap().unwrap();
                repair(&root, &manager).unwrap();
                assert_eq!(state::load_state(&root).unwrap().unwrap(), installed);
                assert!(transaction::find_unfinished(&root).unwrap().is_none());
                assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
                assert_eq!(manager.starts.load(Ordering::SeqCst), 0);
                assert_eq!(manager.registrations.load(Ordering::SeqCst), 0);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }
    #[test]
    fn reload_failure_rolls_back_and_failed_rollback_remains_retryable() {
        let dir = std::env::temp_dir().join(format!("lkit-service-retry-{}", uuid::Uuid::now_v7()));
        let _guard = layout::test_territory(&dir.join("territory"));
        let (root, manager) = setup(
            &dir.join("landscape"),
            ServiceManagerKind::Systemd,
            false,
            false,
        );
        manager.failures.store(2, Ordering::SeqCst);
        assert!(repair(&root, &manager).is_err());
        let pending = transaction::find_unfinished(&root).unwrap().unwrap();
        assert_eq!(pending.phase, Phase::RollingBack);
        recover_in_boot(&root, &pending, &manager, BOOT_A).unwrap();
        assert_eq!(
            std::fs::read_to_string(&manager.path).unwrap(),
            "old definition"
        );
        assert!(transaction::find_unfinished(&root).unwrap().is_none());
        std::fs::write(&manager.path, "user modified").unwrap();
        assert!(repair(&root, &manager).is_err());
        assert_eq!(
            std::fs::read_to_string(&manager.path).unwrap(),
            "user modified"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn interrupted_repair_rolls_back_before_finalizing_and_commits_afterwards() {
        for phase in [
            Phase::Prepared,
            Phase::Activating,
            Phase::Verifying,
            Phase::Finalizing,
        ] {
            let dir = std::env::temp_dir().join(format!(
                "lkit-service-interruption-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&dir.join("territory"));
            let (root, manager) = setup(
                &dir.join("landscape"),
                ServiceManagerKind::Openrc,
                true,
                false,
            );
            let installed = state::load_state(&root).unwrap().unwrap();
            let mut tx =
                TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
            tx.schema_version = 6;
            tx.operation = Operation::RepairService;
            tx.target_release = None;
            tx.systemd_before =
                Some(manager::capture_before(&manager, ManagedService::LandscapeRouter).unwrap());
            transaction::begin(&root, &tx).unwrap();
            let snapshot = Snapshot {
                version: 1,
                backend: manager.backend,
                original: "old definition".into(),
                replacement: "new startup-check".into(),
                permissions: 0o750,
                before: tx.systemd_before.clone().unwrap(),
                boot_id: None,
                startup_links: None,
                state: installed.clone(),
            };
            write_snapshot(&tx, &snapshot).unwrap();
            tx.phase = phase;
            transaction::persist(&root, &tx).unwrap();
            atomic_write(&manager.path, b"new startup-check", 0o750).unwrap();
            recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            let expected = if phase == Phase::Finalizing {
                "new startup-check"
            } else {
                "old definition"
            };
            assert_eq!(std::fs::read_to_string(&manager.path).unwrap(), expected);
            assert_eq!(*manager.published.lock().unwrap(), expected);
            assert_eq!(
                state::load_state(&root)
                    .unwrap()
                    .unwrap()
                    .service
                    .definition_sha256,
                Some(hash_str(expected))
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    #[tokio::test]
    async fn reinit_rollback_restores_running_state_and_skips_online_checks_when_stopped() {
        struct Probe(bool);
        impl crate::service::health::DocsProbe for Probe {
            async fn docs_ok(&self) -> bool {
                assert!(self.0, "stopped service must not receive health probes");
                true
            }
        }
        for backend in ServiceManagerKind::supported() {
            for (active, enabled) in [(false, false), (false, true), (true, false), (true, true)] {
                let dir = std::env::temp_dir()
                    .join(format!("lkit-stopped-reinit-{}", uuid::Uuid::now_v7()));
                let _guard = layout::test_territory(&dir.join("territory"));
                let (root, manager) = setup(&dir.join("landscape"), backend, active, enabled);
                let installed = state::load_state(&root).unwrap().unwrap();
                let mut tx =
                    TransactionFile::new_reinit(&root, &semver::Version::new(1, 0, 0)).unwrap();
                tx.no_backup = !active;
                tx.systemd_before = Some(
                    manager::capture_before(&manager, ManagedService::LandscapeRouter).unwrap(),
                );
                transaction::begin(&root, &tx).unwrap();
                crate::backup::rollback::write_state_snapshot(
                    &root,
                    &tx.transaction_id,
                    &installed,
                )
                .unwrap();
                let previous = layout::territory_transactions_dir()
                    .join(&tx.transaction_id)
                    .join("previous-data");
                std::fs::create_dir_all(&previous).unwrap();
                std::fs::write(previous.join("original"), "retained").unwrap();
                std::fs::write(previous.join("landscape_init.lock"), "").unwrap();
                std::fs::write(previous.join("landscape.toml"), "").unwrap();
                std::fs::create_dir_all(root.canonical.join("data")).unwrap();
                std::fs::write(root.canonical.join("data/target"), "discarded").unwrap();
                let health = crate::service::health::HealthOptions {
                    docs: Probe(active),
                    ports: vec![],
                    startup_timeout: std::time::Duration::from_secs(1),
                    stable_duration: std::time::Duration::ZERO,
                };
                for _ in 0..2 {
                    crate::workflows::reinit::rollback_reinit_inner(&root, &tx, &manager, &health)
                        .await
                        .unwrap();
                    assert_eq!(manager.running.load(Ordering::SeqCst), active);
                    assert!(root.canonical.join("data/original").exists());
                    assert!(!root.canonical.join("data/target").exists());
                    assert_eq!(
                        state::load_state(&root).unwrap().unwrap().service.enabled,
                        enabled
                    );
                }
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    pub(super) const BOOT_A: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const BOOT_B: &str = "22222222-2222-4222-8222-222222222222";

    fn prepare_interrupted_repair(
        root: &InstallRoot,
        manager: &Fake,
        phase: Phase,
        boot_id: Option<&str>,
    ) -> TransactionFile {
        let installed = state::load_state(root).unwrap().unwrap();
        let mut tx = TransactionFile::new_install(root, &semver::Version::new(1, 0, 0)).unwrap();
        tx.schema_version = 6;
        tx.operation = Operation::RepairService;
        tx.target_release = None;
        tx.systemd_before =
            Some(manager::capture_before(manager, ManagedService::LandscapeRouter).unwrap());
        transaction::begin(root, &tx).unwrap();
        let snapshot = Snapshot {
            version: 1,
            backend: manager.backend,
            original: "old definition".into(),
            replacement: "new startup-check".into(),
            permissions: 0o750,
            before: tx.systemd_before.clone().unwrap(),
            boot_id: boot_id.map(str::to_owned),
            startup_links: manager
                .startup_links(ManagedService::LandscapeRouter)
                .unwrap(),
            state: installed,
        };
        write_snapshot(&tx, &snapshot).unwrap();
        tx.phase = phase;
        transaction::persist(root, &tx).unwrap();
        atomic_write(&manager.path, b"new startup-check", 0o750).unwrap();
        tx
    }

    #[test]
    fn openrc_and_sysvinit_interrupted_repair_recovers_across_reboot() {
        for backend in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            for phase in [Phase::Activating, Phase::Finalizing] {
                let dir = std::env::temp_dir()
                    .join(format!("lkit-service-reboot-{}", uuid::Uuid::now_v7()));
                let _guard = layout::test_territory(&dir.join("territory"));
                let (root, manager) = setup(&dir.join("landscape"), backend, true, false);
                let tx = prepare_interrupted_repair(&root, &manager, phase, Some(BOOT_A));

                // After reboot, the disabled service is no longer active.
                manager.running.store(false, Ordering::SeqCst);
                recover_in_boot(&root, &tx, &manager, BOOT_B).unwrap();

                assert!(transaction::find_unfinished(&root).unwrap().is_none());
                let expected = if phase == Phase::Finalizing {
                    "new startup-check"
                } else {
                    "old definition"
                };
                assert_eq!(std::fs::read_to_string(&manager.path).unwrap(), expected);
                assert_eq!(*manager.published.lock().unwrap(), expected);
                let saved = state::load_state(&root).unwrap().unwrap();
                assert_eq!(saved.service.definition_sha256, Some(hash_str(expected)));
                assert!(!saved.service.enabled);
                assert_eq!(manager.starts.load(Ordering::SeqCst), 0);
                assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn openrc_and_sysvinit_repair_records_boot_id_and_rejects_same_boot_or_enablement_drift() {
        for backend in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            let dir = std::env::temp_dir()
                .join(format!("lkit-service-same-boot-{}", uuid::Uuid::now_v7()));
            let _guard = layout::test_territory(&dir.join("territory"));
            let (root, mut manager) = setup(&dir.join("landscape"), backend, true, false);
            // Force reload + rollback reload failure so the snapshot written by
            // repair_associated_in_boot remains on disk for inspection and recovery.
            manager.failures.store(2, Ordering::SeqCst);
            assert!(repair_associated_in_boot(&root, &manager, &mut |_| Ok(()), BOOT_A).is_err());
            let pending = transaction::find_unfinished(&root).unwrap().unwrap();
            assert_eq!(pending.phase, Phase::RollingBack);
            let snapshot: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&pending)).unwrap()).unwrap();
            assert_eq!(snapshot.boot_id.as_deref(), Some(BOOT_A));

            // Within the same boot, losing active state must still fail recovery.
            manager.running.store(false, Ordering::SeqCst);
            let err = recover_in_boot(&root, &pending, &manager, BOOT_A).unwrap_err();
            assert!(
                err.to_string()
                    .contains("service state changed during definition repair"),
                "unexpected error: {err}"
            );

            // Across a reboot, changed enablement must still fail recovery.
            manager.enabled = true;
            let err = recover_in_boot(&root, &pending, &manager, BOOT_B).unwrap_err();
            assert!(
                err.to_string()
                    .contains("service state changed during definition repair"),
                "unexpected error: {err}"
            );

            // Once enablement matches again across the reboot, recovery succeeds.
            manager.enabled = false;
            recover_in_boot(&root, &pending, &manager, BOOT_B).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "old definition"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn recover_rejects_malformed_or_mismatched_snapshot_boot_id() {
        // Malformed non-UUID boot_id fails closed before mutating transaction or definition.
        for bad_boot_id in ["not-a-uuid", ""] {
            let dir = std::env::temp_dir()
                .join(format!("lkit-service-bad-boot-{}", uuid::Uuid::now_v7()));
            let _guard = layout::test_territory(&dir.join("territory"));
            let (root, manager) = setup(
                &dir.join("landscape"),
                ServiceManagerKind::Openrc,
                true,
                false,
            );
            let tx =
                prepare_interrupted_repair(&root, &manager, Phase::Activating, Some(bad_boot_id));
            let err = recover_in_boot(&root, &tx, &manager, BOOT_B).unwrap_err();
            assert!(matches!(err, InstallError::CorruptedTransaction(_)));
            assert_eq!(
                transaction::find_unfinished(&root).unwrap().unwrap().phase,
                Phase::Activating
            );
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "new startup-check"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }

        // Mismatched snapshot.boot_id vs before.systemd_links.boot_id fails closed.
        let dir = std::env::temp_dir().join(format!(
            "lkit-service-mismatch-boot-{}",
            uuid::Uuid::now_v7()
        ));
        let _guard = layout::test_territory(&dir.join("territory"));
        let (root, manager) = setup(
            &dir.join("landscape"),
            ServiceManagerKind::Systemd,
            true,
            true,
        );
        let installed = state::load_state(&root).unwrap().unwrap();
        let before = ServiceBefore {
            registration: crate::service::manager::Registration {
                kind: crate::service::manager::RegistrationKind::Symlink,
                target: Some(manager.path.display().to_string()),
            },
            enabled: true,
            active: true,
            systemd_links: Some(crate::service::manager::SystemdStartupLinks {
                version: 1,
                boot_id: BOOT_A.into(),
                persistent: vec!["multi-user.target.wants".into()],
                runtime: vec![],
            }),
        };
        let mut tx = TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
        tx.schema_version = 6;
        tx.operation = Operation::RepairService;
        tx.target_release = None;
        tx.systemd_before = Some(before.clone());
        transaction::begin(&root, &tx).unwrap();
        let snapshot = Snapshot {
            version: 1,
            backend: ServiceManagerKind::Systemd,
            original: "old definition".into(),
            replacement: "new startup-check".into(),
            permissions: 0o750,
            before,
            boot_id: Some(BOOT_B.into()),
            startup_links: None,
            state: installed,
        };
        write_snapshot(&tx, &snapshot).unwrap();
        tx.phase = Phase::Activating;
        transaction::persist(&root, &tx).unwrap();
        atomic_write(&manager.path, b"new startup-check", 0o750).unwrap();

        let err = recover_in_boot(&root, &tx, &manager, BOOT_B).unwrap_err();
        assert!(matches!(err, InstallError::CorruptedTransaction(_)));
        assert_eq!(
            transaction::find_unfinished(&root).unwrap().unwrap().phase,
            Phase::Activating
        );
        assert_eq!(
            std::fs::read_to_string(&manager.path).unwrap(),
            "new startup-check"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_on_failure_and_rejects_parentless_paths() {
        let dir = std::env::temp_dir().join(format!(
            "lkit-atomic-write-cleanup-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target_dir = dir.join("existing-directory");
        std::fs::create_dir(&target_dir).unwrap();

        // Renaming a regular file over an existing directory fails; no .tmp file may remain.
        assert!(atomic_write(&target_dir, b"payload", 0o600).is_err());
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["existing-directory"]);

        // Root and bare paths fail cleanly without panicking.
        assert!(atomic_write(Path::new("/"), b"payload", 0o600).is_err());
        assert!(atomic_write(Path::new(""), b"payload", 0o600).is_err());
        assert!(atomic_write(Path::new("bare-name"), b"payload", 0o600).is_err());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preparing_and_legacy_non_systemd_snapshots_recover_without_boot_id_source() {
        let unavailable_boot_id = || -> Result<String, InstallError> {
            Err(InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "boot_id unavailable",
            )))
        };

        // Phase::Preparing must fail the transaction without reading boot_id.
        {
            let dir = std::env::temp_dir()
                .join(format!("lkit-service-preparing-{}", uuid::Uuid::now_v7()));
            let _guard = layout::test_territory(&dir.join("territory"));
            let (root, manager) = setup(
                &dir.join("landscape"),
                ServiceManagerKind::Openrc,
                true,
                false,
            );
            let mut tx =
                TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
            tx.schema_version = 6;
            tx.operation = Operation::RepairService;
            tx.target_release = None;
            tx.systemd_before =
                Some(manager::capture_before(&manager, ManagedService::LandscapeRouter).unwrap());
            tx.phase = Phase::Preparing;
            transaction::begin(&root, &tx).unwrap();
            recover_with_boot_id(&root, &tx, &manager, unavailable_boot_id).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            std::fs::remove_dir_all(dir).unwrap();
        }

        // Legacy non-systemd snapshots without boot_id must recover without reading boot_id,
        // while preserving conservative same-boot activity enforcement.
        for backend in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            for phase in [Phase::Activating, Phase::Finalizing] {
                let dir = std::env::temp_dir()
                    .join(format!("lkit-service-legacy-{}", uuid::Uuid::now_v7()));
                let _guard = layout::test_territory(&dir.join("territory"));
                let (root, manager) = setup(&dir.join("landscape"), backend, true, false);
                let tx = prepare_interrupted_repair(&root, &manager, phase, None);
                let raw = std::fs::read_to_string(snapshot_path(&tx)).unwrap();
                assert!(!raw.contains("boot_id"));

                // Active-state drift is still rejected conservatively without boot_id.
                manager.running.store(false, Ordering::SeqCst);
                let err =
                    recover_with_boot_id(&root, &tx, &manager, unavailable_boot_id).unwrap_err();
                assert!(
                    err.to_string()
                        .contains("service state changed during definition repair"),
                    "unexpected error: {err}"
                );

                // When active state still matches, recovery succeeds without a boot_id source.
                manager.running.store(true, Ordering::SeqCst);
                let pending = transaction::find_unfinished(&root).unwrap().unwrap();
                recover_with_boot_id(&root, &pending, &manager, unavailable_boot_id).unwrap();
                assert!(transaction::find_unfinished(&root).unwrap().is_none());
                let expected = if phase == Phase::Finalizing {
                    "new startup-check"
                } else {
                    "old definition"
                };
                assert_eq!(std::fs::read_to_string(&manager.path).unwrap(), expected);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn legacy_sysvinit_repair_snapshot_with_aliased_runlevel_dir_recovers_and_rejects_conflicts() {
        let setup_aliased_sysv = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "lkit-service-legacy-aliased-rc-{tag}-{}",
                uuid::Uuid::now_v7()
            ));
            let guard = layout::test_territory(&dir.join("territory"));
            let (root, mut manager) = setup(
                &dir.join("landscape"),
                ServiceManagerKind::Sysvinit,
                true,
                true,
            );

            let etc = dir.join("etc");
            let init = etc.join("init.d");
            let rc2 = etc.join("rc2.d");
            let rc3 = etc.join("rc3.d");
            std::fs::create_dir_all(&init).unwrap();
            std::fs::create_dir_all(&rc2).unwrap();
            std::os::unix::fs::symlink("rc2.d", &rc3).unwrap();
            let service_name = "landscape-router.service";
            let reg = init.join(service_name);
            std::os::unix::fs::symlink(&manager.path, &reg).unwrap();
            let real_link = rc2.join(format!("S20{service_name}"));
            let aliased_link = rc3.join(format!("S20{service_name}"));
            let target = PathBuf::from(format!("../init.d/{service_name}"));
            std::os::unix::fs::symlink(&target, &real_link).unwrap();

            manager.sysvinit_links = Some(crate::service::sysvinit::Sysvinit {
                init_d_dir: init,
                rc_d_glob: etc.join("rc?.d"),
                update_rc_d: dir.join("must-not-run"),
                resolv_conf: dir.join("resolv.conf"),
            });
            (dir, guard, root, manager, real_link, aliased_link, target)
        };

        // 1. Pre-upgrade snapshot listing BOTH logical paths (rc2.d and rc3.d -> rc2.d)
        // for the same physical startup link recovers cleanly in Activating and Finalizing.
        for phase in [Phase::Activating, Phase::Finalizing] {
            let (dir, _guard, root, manager, real_link, aliased_link, target) =
                setup_aliased_sysv(phase.key());
            let tx = prepare_interrupted_repair(&root, &manager, phase, Some(BOOT_A));
            let legacy_links =
                serde_json::to_string(&vec![(real_link, target.clone()), (aliased_link, target)])
                    .unwrap();
            let mut snap: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&tx)).unwrap()).unwrap();
            snap.startup_links = Some(legacy_links);
            write_snapshot(&tx, &snap).unwrap();

            recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            let expected = if phase == Phase::Finalizing {
                "new startup-check"
            } else {
                "old definition"
            };
            assert_eq!(std::fs::read_to_string(&manager.path).unwrap(), expected);
            std::fs::remove_dir_all(dir).unwrap();
        }

        // 2. Conflicting targets for the same physical link MUST still be rejected.
        {
            let (dir, _guard, root, manager, real_link, aliased_link, target) =
                setup_aliased_sysv("conflict");
            let tx = prepare_interrupted_repair(&root, &manager, Phase::Activating, Some(BOOT_A));
            let conflicting_links = serde_json::to_string(&vec![
                (real_link, target),
                (aliased_link, PathBuf::from("../init.d/other.service")),
            ])
            .unwrap();
            let mut snap: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&tx)).unwrap()).unwrap();
            snap.startup_links = Some(conflicting_links);
            write_snapshot(&tx, &snap).unwrap();

            let err = recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap_err();
            assert!(
                err.to_string()
                    .contains("conflicting duplicate startup link"),
                "unexpected error: {err}"
            );
            assert!(transaction::find_unfinished(&root).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }

        // 3. Actual startup-link drift on disk (e.g. link removed) MUST still be rejected.
        {
            let (dir, _guard, root, manager, real_link, aliased_link, target) =
                setup_aliased_sysv("drift");
            let tx = prepare_interrupted_repair(&root, &manager, Phase::Activating, Some(BOOT_A));
            let legacy_links = serde_json::to_string(&vec![
                (real_link.clone(), target.clone()),
                (aliased_link, target),
            ])
            .unwrap();
            let mut snap: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&tx)).unwrap()).unwrap();
            snap.startup_links = Some(legacy_links);
            write_snapshot(&tx, &snap).unwrap();
            std::fs::remove_file(&real_link).unwrap();

            let err = recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap_err();
            assert!(
                err.to_string()
                    .contains("service startup links changed during repair"),
                "unexpected error: {err}"
            );
            assert!(transaction::find_unfinished(&root).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }

        // 4. Trailing-slash corruption on a live startup link (even with an intact rc4.d link
        // keeping enablement true) MUST NOT pass verification due to PathBuf normalization.
        {
            let (dir, _guard, root, manager, real_link, _aliased_link, target) =
                setup_aliased_sysv("trailing-slash-drift");
            let rc4 = dir.join("etc").join("rc4.d");
            std::fs::create_dir_all(&rc4).unwrap();
            std::os::unix::fs::symlink(&target, rc4.join("S20landscape-router.service")).unwrap();

            let tx = prepare_interrupted_repair(&root, &manager, Phase::Activating, Some(BOOT_A));
            let snap: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&tx)).unwrap()).unwrap();
            assert!(snap.startup_links.is_some());

            let broken_target = PathBuf::from(format!("{}/", target.display()));
            std::fs::remove_file(&real_link).unwrap();
            std::os::unix::fs::symlink(&broken_target, &real_link).unwrap();

            let err = recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap_err();
            assert!(
                err.to_string()
                    .contains("service startup links changed during repair"),
                "unexpected error: {err}"
            );
            assert!(transaction::find_unfinished(&root).unwrap().is_some());

            // Restoring the exact target (without trailing slash) allows recovery to succeed.
            std::fs::remove_file(&real_link).unwrap();
            std::os::unix::fs::symlink(&target, &real_link).unwrap();
            recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            std::fs::remove_dir_all(dir).unwrap();
        }

        // 5. Conflicting legacy targets differing only by a trailing slash MUST be rejected.
        {
            let (dir, _guard, root, manager, real_link, aliased_link, target) =
                setup_aliased_sysv("trailing-slash-conflict");
            let tx = prepare_interrupted_repair(&root, &manager, Phase::Activating, Some(BOOT_A));
            let broken_target = PathBuf::from(format!("{}/", target.display()));
            let conflicting_links =
                serde_json::to_string(&vec![(real_link, target), (aliased_link, broken_target)])
                    .unwrap();
            let mut snap: Snapshot =
                serde_json::from_slice(&std::fs::read(snapshot_path(&tx)).unwrap()).unwrap();
            snap.startup_links = Some(conflicting_links);
            write_snapshot(&tx, &snap).unwrap();

            let err = recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap_err();
            assert!(
                err.to_string()
                    .contains("conflicting duplicate startup link"),
                "unexpected error: {err}"
            );
            assert!(transaction::find_unfinished(&root).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn legacy_finalizing_repair_with_comma_in_install_root_recovers_and_migrates_to_single_quoted()
    {
        use crate::service::host_network::TestInitManager;

        let legacy_openrc_router = |canonical_root: &Path, with_startup_check: bool| -> String {
            let root = canonical_root.display();
            let startup = if with_startup_check {
                "    /usr/local/bin/lkit network startup-check || return 1\n"
            } else {
                ""
            };
            format!(
                "#!/sbin/openrc-run\n\nname=\"Landscape Router\"\ndescription=\"Landscape webserver reverse proxy\"\n\ndepend() {{\n    need cgroups\n    use lkit.service\n    after lkit.service\n}}\n\ncommand=\"{root}/current/landscape-webserver\"\ncommand_args=\"--config-dir {root}/data --web {root}/current/static\"\ncommand_user=\"root\"\npidfile=\"/run/landscape-router.pid\"\n\nstart() {{\n{startup}    ebegin \"Starting Landscape\"\n    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background --exec ${{command}} -- ${{command_args}}\n    eend $?\n}}\n\nstop() {{\n    ebegin \"Stopping Landscape\"\n    start-stop-daemon --stop --pidfile /run/landscape-router.pid\n    eend $?\n}}\n"
            )
        };

        let legacy_sysvinit_router = |canonical_root: &Path, with_startup_check: bool| -> String {
            let root = canonical_root.display();
            let startup = if with_startup_check {
                "    /usr/local/bin/lkit network startup-check || exit 1\n"
            } else {
                ""
            };
            format!(
                "#!/bin/sh\n### BEGIN INIT INFO\n# Provides:          landscape-router\n# Required-Start:    $network\n# Required-Stop:     $network\n# Should-Start:      lkit\n# Should-Stop:       lkit\n# Default-Start:     2 3 4 5\n# Default-Stop:      0 1 6\n# Description:       Landscape webserver reverse proxy\n### END INIT INFO\n\ncase \"$1\" in\n  start)\n{startup}    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background \\\n      --exec {root}/current/landscape-webserver -- --config-dir {root}/data --web {root}/current/static\n    ;;\n  stop)\n    start-stop-daemon --stop --pidfile /run/landscape-router.pid\n    ;;\n  restart)\n    sh \"$0\" stop\n    sh \"$0\" start\n    ;;\n  *)\n    echo \"Usage: $0 {{start|stop|restart}}\" >&2\n    exit 1\n    ;;\nesac\n"
            )
        };

        // Direct validation check on literal `/srv/router,blue` (OpenRC & SysVinit)
        // and `/srv/R&D` (OpenRC historical double-quoted + modern single-quoted).
        let literal_comma_root = Path::new("/srv/router,blue");
        for kind in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            let dir = std::env::temp_dir()
                .join(format!("lkit-repair-comma-direct-{}", uuid::Uuid::now_v7()));
            let manager = TestInitManager::new(kind, &dir.join("etc"));
            let old_fmt = if kind == ServiceManagerKind::Openrc {
                legacy_openrc_router(literal_comma_root, true)
            } else {
                legacy_sysvinit_router(literal_comma_root, true)
            };
            let new_fmt = manager
                .render_definition(ManagedService::LandscapeRouter, literal_comma_root)
                .unwrap();
            assert!(new_fmt.contains("'/srv/router,blue/current/landscape-webserver'"));
            manager
                .validate_definition(
                    ManagedService::LandscapeRouter,
                    &old_fmt,
                    literal_comma_root,
                )
                .unwrap();
            manager
                .validate_definition(
                    ManagedService::LandscapeRouter,
                    &new_fmt,
                    literal_comma_root,
                )
                .unwrap();
            let _ = std::fs::remove_dir_all(dir);
        }
        {
            let dir = std::env::temp_dir()
                .join(format!("lkit-repair-amp-direct-{}", uuid::Uuid::now_v7()));
            let amp_root = Path::new("/srv/R&D");
            let manager = TestInitManager::new(ServiceManagerKind::Openrc, &dir.join("etc"));
            let old_fmt = legacy_openrc_router(amp_root, true);
            let new_fmt = manager
                .render_definition(ManagedService::LandscapeRouter, amp_root)
                .unwrap();
            assert!(new_fmt.contains("'/srv/R&D/current/landscape-webserver'"));
            manager
                .validate_definition(ManagedService::LandscapeRouter, &old_fmt, amp_root)
                .unwrap();
            manager
                .validate_definition(ManagedService::LandscapeRouter, &new_fmt, amp_root)
                .unwrap();
            let _ = std::fs::remove_dir_all(dir);
        }

        // End-to-end interrupted pre-upgrade `Finalizing` recovery fixtures on
        // `<temp>/srv/router,blue` (OpenRC & SysVinit) and `<temp>/srv/R&D` (OpenRC).
        for (kind, sub_path) in [
            (ServiceManagerKind::Openrc, "srv/router,blue"),
            (ServiceManagerKind::Sysvinit, "srv/router,blue"),
            (ServiceManagerKind::Openrc, "srv/R&D"),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "lkit-repair-special-finalizing-{}",
                uuid::Uuid::now_v7()
            ));
            let _guard = layout::test_territory(&dir.join("territory"));
            let install_path = dir.join(sub_path);
            std::fs::create_dir_all(install_path.join("service")).unwrap();
            std::fs::create_dir_all(install_path.join("releases/1.0.0")).unwrap();
            std::os::unix::fs::symlink("releases/1.0.0", install_path.join("current")).unwrap();
            let root = crate::deployment::root::normalize_install_root(&install_path).unwrap();
            assert!(root.canonical.ends_with(sub_path));

            let etc = dir.join("etc");
            std::fs::create_dir_all(etc.join("init.d")).unwrap();
            let manager = TestInitManager::new(kind, &etc);
            manager.set_managed_active(ManagedService::LandscapeRouter, true);

            let legacy_orig = if kind == ServiceManagerKind::Openrc {
                legacy_openrc_router(&root.canonical, false)
            } else {
                legacy_sysvinit_router(&root.canonical, false)
            };
            let legacy_replacement = if kind == ServiceManagerKind::Openrc {
                legacy_openrc_router(&root.canonical, true)
            } else {
                legacy_sysvinit_router(&root.canonical, true)
            };

            let def_path = definition(&root);
            atomic_write(&def_path, legacy_replacement.as_bytes(), 0o750).unwrap();
            manager
                .register(ManagedService::LandscapeRouter, &def_path)
                .unwrap();
            manager.enable(ManagedService::LandscapeRouter).unwrap();

            let installed: state::InstallState = serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "layout_version": 2,
                "install_root": root.canonical,
                "canonical_install_root": root.canonical,
                "active_version": "1.0.0",
                "assets": {
                    "webserver": { "architecture": "x86_64", "sha256": "a".repeat(64), "size": 1 },
                    "static_archive": { "sha256": "b".repeat(64), "size": 1 }
                },
                "initialization": {
                    "status": "complete",
                    "lock_present": true,
                    "initialized_at": chrono::Utc::now()
                },
                "service": {
                    "manager": kind,
                    "registered": true,
                    "enabled": true,
                    "verified": true,
                    "definition_path": "service/landscape-router.service",
                    "definition_sha256": hash_str(&legacy_orig)
                },
                "last_transaction_id": null,
                "committed_at": chrono::Utc::now()
            }))
            .unwrap();
            state::write_state(&root, &installed).unwrap();

            let mut tx =
                TransactionFile::new_install(&root, &semver::Version::new(1, 0, 0)).unwrap();
            tx.schema_version = 6;
            tx.operation = Operation::RepairService;
            tx.target_release = None;
            tx.systemd_before =
                Some(manager::capture_before(&manager, ManagedService::LandscapeRouter).unwrap());
            transaction::begin(&root, &tx).unwrap();
            let snapshot = Snapshot {
                version: 1,
                backend: kind,
                original: legacy_orig,
                replacement: legacy_replacement.clone(),
                permissions: 0o750,
                before: tx.systemd_before.clone().unwrap(),
                boot_id: Some(BOOT_A.into()),
                startup_links: manager
                    .startup_links(ManagedService::LandscapeRouter)
                    .unwrap(),
                state: installed,
            };
            write_snapshot(&tx, &snapshot).unwrap();
            tx.phase = Phase::Finalizing;
            transaction::persist(&root, &tx).unwrap();

            // Pre-upgrade Finalizing transaction recovers and commits cleanly after upgrade.
            recover_in_boot(&root, &tx, &manager, BOOT_A).unwrap();
            assert!(transaction::find_unfinished(&root).unwrap().is_none());
            assert_eq!(
                std::fs::read_to_string(&def_path).unwrap(),
                legacy_replacement
            );
            assert_eq!(
                state::load_state(&root)
                    .unwrap()
                    .unwrap()
                    .service
                    .definition_sha256,
                Some(hash_str(&legacy_replacement))
            );

            // Subsequent repair upgrades the definition to the new POSIX single-quoted format.
            repair_associated_in_boot(&root, &manager, &mut |_| Ok(()), BOOT_A).unwrap();
            let upgraded = std::fs::read_to_string(&def_path).unwrap();
            let expected_modern = manager
                .render_definition(ManagedService::LandscapeRouter, &root.canonical)
                .unwrap();
            assert_eq!(upgraded, expected_modern);
            assert!(upgraded.contains(&format!(
                "'{}/current/landscape-webserver'",
                root.canonical.display()
            )));
            assert!(manager.lifecycle_calls().is_empty());

            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
