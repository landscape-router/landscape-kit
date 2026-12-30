use crate::deployment::transaction::Protocol;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use super::artifacts::{hash_file, hash_str, hex};
use super::backup::{self, BackupMetadata};
use super::health::{self, DocsProbe, HealthOptions, StartupOptions};
use super::plan::InstallError;
use super::root::InstallRoot;
use super::state::{self, InstallState, StateServiceManager};
use super::transaction::{BackupRef, Phase, TransactionFile};
use crate::deployment::layout;
use crate::service::manager::{ManagedService, ServiceManager};
use crate::service::resolv;

/// 切换前写入事务备份目录的旧状态快照文件名。
pub(crate) const STATE_SNAPSHOT_NAME: &str = "previous-state.json";

pub(crate) fn write_state_snapshot(
    _root: &InstallRoot,
    transaction_id: &str,
    state: &InstallState,
) -> Result<(), InstallError> {
    let dir = layout::territory_backups_dir().join(transaction_id);
    std::fs::create_dir_all(&dir).map_err(InstallError::Io)?;
    let bytes = serde_json::to_vec_pretty(state).map_err(InstallError::StateWrite)?;
    write_atomic(&dir.join(STATE_SNAPSHOT_NAME), &bytes, 0o600)
}

pub(crate) fn read_state_snapshot(
    root: &InstallRoot,
    transaction_id: &str,
) -> Result<InstallState, InstallError> {
    let path = layout::territory_backups_dir()
        .join(transaction_id)
        .join(STATE_SNAPSHOT_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transaction backup snapshot {} is not a regular file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transaction backup snapshot {} is missing",
                path.display()
            )));
        }
        Err(error) => return Err(InstallError::Io(error)),
    }
    let bytes = std::fs::read(&path).map_err(|_| {
        InstallError::CorruptedTransaction(format!(
            "transaction backup snapshot {} is missing",
            path.display()
        ))
    })?;
    let state: InstallState = serde_json::from_slice(&bytes).map_err(|error| {
        InstallError::CorruptedTransaction(format!(
            "{} is not a valid state snapshot: {error}",
            path.display()
        ))
    })?;
    state::validate_state(&state)?;
    if Path::new(&state.canonical_install_root) != root.canonical {
        return Err(InstallError::CorruptedTransaction(format!(
            "state snapshot canonical_install_root {} does not match install root {}",
            state.canonical_install_root,
            root.canonical.display()
        )));
    }
    Ok(state)
}

/// 候选尚未获准启动时，仅撤销程序发布并恢复服务，保留 data。
/// 已获准启动或旧事务无法确定时，执行 `.lkb` 配置级回滚:
/// 1. 标记 `rolling_back`(校验事务目录与回滚前状态归属,必要时撤销旧启动放行凭据);
/// 2. 停止失败版本;
/// 3. 校验 `.lkb` 引用(普通文件、SHA-256、`backup_id`、版本、架构)并解包;
/// 4. `data` 移入事务工作目录 `failed-data` 并创建新空 `data`;
/// 5. 恢复或用备份重建 `releases/<from_version>`(暂存并同步后原子替换,首次替换将原有内容
///    保留到 `replaced-release`);
/// 6. 恢复 `geo_tmp` 与导出的初始化配置;7. 原子恢复 `current`;
/// 8. 恢复服务注册与启用状态,事务前服务活跃时启动并做完整健康检查;
/// 9. 以落盘实际资产摘要重新提交旧版本状态并标记 `rolled_back`。
///
/// 兼容事务任一步失败时标记 `failed`,daemon 托管事务保留 `rolling_back`。
pub(crate) async fn rollback_switch<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    systemd: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    rollback_switch_with_boot_id(
        root,
        transaction,
        snapshot,
        systemd,
        health,
        crate::network::takeover::current_boot_id,
    )
    .await
}

pub(crate) async fn rollback_switch_with_boot_id<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    systemd: &dyn ServiceManager,
    health: &HealthOptions<P>,
    boot_id: impl Fn() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    // A legacy unit without a startup check can start independently at boot.
    // Persist a conservative decision before doing any recovery work.
    let mut recovery = transaction.clone();
    if let Some(saved_boot) = &recovery.pending_start_boot_id
        && saved_boot != &boot_id()?
        && !systemd
            .router_startup_protected(&root.canonical.join("service/landscape-router.service"))
            .unwrap_or(false)
    {
        recovery.pending_start_boot_id = None;
    }
    let transaction = &recovery;
    super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let asset_repair = transaction.uses(Protocol::AssetRepair);
    let native_switch = transaction.is_native_switch();
    let managed = asset_repair || native_switch || transaction.is_native_restore();
    let result = rollback_switch_inner(
        root,
        transaction,
        snapshot,
        systemd,
        health,
        managed,
        boot_id,
    )
    .await;
    if result.is_err() && !managed {
        let _ = super::transaction::mark_phase(root, transaction, Phase::Failed);
    }
    result
}

async fn rollback_switch_inner<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    systemd: &dyn ServiceManager,
    health: &HealthOptions<P>,
    managed: bool,
    boot_id: impl Fn() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    let tx_dir = validate_transaction_dir(&transaction.transaction_id)?;
    if transaction.needs_startup_guard() {
        revoke_restored_start(&tx_dir)?;
    }
    let from_version =
        validate_snapshot_for_transaction(root, transaction, snapshot, systemd, managed)?;
    let releases_dir = resolve_in_root_releases_dir(root, false)?;
    validate_release_target_dir_in_releases(&releases_dir, from_version)?;
    let is_systemd = managed || snapshot.service.manager == StateServiceManager::Systemd;
    let workspace = super::transaction::workspace::prepare(root, transaction)?;
    if is_systemd {
        systemd.stop_and_wait(
            ManagedService::LandscapeRouter,
            &(|| {
                systemd
                    .active_state(ManagedService::LandscapeRouter)
                    .map(|state| state != "active")
                    .unwrap_or(true)
            }),
        )?;
    }

    let before = if is_systemd && managed {
        Some(transaction.systemd_before.as_ref().ok_or_else(|| {
            InstallError::CorruptedTransaction("missing repair service snapshot".into())
        })?)
    } else {
        None
    };

    let data = root.canonical.join("data");
    let mut state = if transaction.pending_start_boot_id.is_some() {
        if transaction.uses(Protocol::AssetRepair) {
            let target = releases_dir
                .join(from_version)
                .join(super::pipeline::WEBSERVER_BINARY);
            restore_binary_before_start(&tx_dir, &workspace, &target)?;
        } else if transaction.from_version == transaction.target_version {
            crate::workflows::trial::restore_original(root, transaction, from_version)?;
        }
        snapshot.clone()
    } else {
        restore_protection_backup(
            root,
            transaction,
            snapshot,
            from_version,
            managed,
            &workspace,
            &releases_dir,
        )?
    };

    if managed
        && transaction.operation == super::transaction::Operation::Switch
        && transaction.target_version != transaction.from_version
    {
        crate::workflows::switch::rollback_staged(root, transaction)?;
    } else {
        restore_current(root, &format!("releases/{from_version}"))?;
    }

    if transaction.pending_start_boot_id.is_some()
        && transaction.from_version == transaction.target_version
    {
        // A failed first rename leaves the candidate on the installation disk.
        // Preserve all journals and any other evidence for another recovery.
        let removal = if transaction.uses(Protocol::AssetRepair) {
            std::fs::remove_file(workspace.join(super::pipeline::WEBSERVER_BINARY))
        } else {
            std::fs::remove_dir_all(workspace.join("switch-candidate"))
        };
        match removal {
            Ok(()) => sync_directory(&workspace)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

    if is_systemd {
        let unit_origin = root.canonical.join("service/landscape-router.service");
        let was_active = if let Some(before) = before {
            if let Some(backup) = &transaction.resolv_conf_backup {
                resolv::restore(systemd.resolv_conf(), &layout::territory_relative(backup))?;
            }
            systemd.restore_registration(ManagedService::LandscapeRouter, before, &unit_origin)?;
            if before.active {
                permit_restored_start_with_boot_id(transaction, &boot_id)?;
                systemd.start(ManagedService::LandscapeRouter)?;
            }
            before.active
        } else {
            systemd.register(ManagedService::LandscapeRouter, &unit_origin)?;
            systemd.enable(ManagedService::LandscapeRouter)?;
            permit_restored_start_with_boot_id(transaction, &boot_id)?;
            systemd.start(ManagedService::LandscapeRouter)?;
            true
        };
        if was_active {
            let pid = systemd.main_pid(ManagedService::LandscapeRouter)?;
            if pid == 0 {
                return Err(InstallError::Systemd(
                    "restored service did not produce a main pid".into(),
                ));
            }
            let options = StartupOptions {
                ports: &health.ports,
                expected_pid: pid,
                docs: &health.docs,
                unit_state: Some(&(|| systemd.active_state(ManagedService::LandscapeRouter).ok())),
                init_required: true,
                data_dir: &data,
                startup_timeout: health.startup_timeout,
                stable_duration: health.stable_duration,
            };
            health::wait_for_startup(&options).await?;
            health::observe_stable(&options).await?;
        } else {
            if systemd.is_active(ManagedService::LandscapeRouter)? {
                return Err(InstallError::HealthCheck(
                    "restored service must remain stopped".into(),
                ));
            }
            state.initialization = state::InitializationState {
                status: state::InitStatus::Pending,
                lock_present: false,
                initialized_at: None,
            };
            state.service.verified = false;
        }
    }
    if managed && let Some(before) = &transaction.systemd_before {
        state.service.enabled = if before.systemd_links.is_some() {
            before.validate()?;
            before.enablement().enabled_for_boot(&boot_id()?)
        } else {
            before.validate()?;
            before.enabled
        };
    }
    state::validate_state(&state)?;
    super::state::write_state(root, &state)?;
    super::transaction::mark_phase(root, transaction, Phase::RolledBack)?;
    Ok(())
}

/// The pre-repair executable may legitimately differ from the installation anchor.
fn restore_binary_before_start(
    tx_dir: &Path,
    workspace: &Path,
    target: &Path,
) -> Result<(), InstallError> {
    let expected = std::fs::read_to_string(tx_dir.join("repaired-binary.sha256"))?;
    let saved = tx_dir.join("repaired-binary");
    let metadata = std::fs::symlink_metadata(&saved)?;
    if !metadata.is_file() {
        return Err(InstallError::CorruptedTransaction(
            "invalid saved backend".into(),
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if std::fs::symlink_metadata(target)
        .is_ok_and(|current| current.is_file() && current.permissions().mode() & 0o777 == mode)
        && hash_file(target)?.0 == expected
    {
        return Ok(());
    }
    // The executable can be large compared with a router's available RAM.
    // Stage it on the installation disk and verify the exact file we publish.
    let staged = workspace.join("restore-binary");
    match std::fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    copy_file_synced(&saved, &staged, mode)?;
    let mut cleanup = TempFileCleanup::new(staged.clone());
    if hash_file(&staged)?.0 != expected {
        return Err(InstallError::CorruptedTransaction(
            "saved backend does not match the pre-repair digest".into(),
        ));
    }
    std::fs::rename(&staged, target)?;
    cleanup.disarm();
    crate::frontend::sync_parents(&staged, target)
}

fn restore_protection_backup(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    from_version: &str,
    managed: bool,
    workspace: &Path,
    releases_dir: &Path,
) -> Result<InstallState, InstallError> {
    let backup_ref = transaction.backup.as_ref().ok_or_else(|| {
        InstallError::CorruptedTransaction(
            "switch transaction is missing its .lkb backup reference".into(),
        )
    })?;
    let tx_dir = ensure_transaction_dir(&transaction.transaction_id)?;
    let restore_dir = tx_dir.join("restore");
    let metadata = verify_and_extract_rollback_lkb(
        backup_ref,
        from_version,
        snapshot.assets.webserver.architecture,
        &restore_dir,
    )?;

    move_data_aside(&root.canonical.join("data"), &workspace.join("failed-data"))?;
    let data = root.canonical.join("data");

    let state = if transaction.uses(Protocol::ProtectedSwitch)
        && transaction.target_version == transaction.from_version
    {
        // The tree digest covers modes as well as bytes. Never rewrite the restored release.
        crate::workflows::trial::restore_original(root, transaction, from_version)?;
        snapshot.clone()
    } else {
        let rebuild_scope = if transaction.operation == super::transaction::Operation::Restore {
            RebuildScope::RestoreProtectionRollback
        } else {
            RebuildScope::Primary
        };
        reconcile_pending_release_rebuild_in_scope(root, workspace, from_version, rebuild_scope)?;
        let from_release = releases_dir.join(from_version);
        if managed && has_intact_static_release(&from_release) {
            // Durable operations preserve an intact previous static directory and its archive
            // bytes, atomically replacing only the webserver binary; when the release or its
            // static assets are missing, empty, or non-regular, rebuild the full release from the .lkb.
            let binary =
                std::fs::read(restore_dir.join("landscape-webserver")).map_err(InstallError::Io)?;
            write_file_atomic(&from_release.join("landscape-webserver"), &binary, 0o755)?;
        } else {
            rebuild_release_from_backup_in_scope(
                root,
                workspace,
                from_version,
                &restore_dir,
                rebuild_scope,
            )?;
        }
        let from_release = resolve_in_root_releases_dir(root, false)?.join(from_version);
        let (installed_static_sha256, installed_static_size) =
            hash_file(&from_release.join("static.zip"))?;
        if managed {
            let mut restored = snapshot.clone();
            restored.assets.static_archive = state::ArchiveAsset {
                sha256: installed_static_sha256,
                size: installed_static_size,
            };
            restored
        } else {
            let (installed_webserver_sha256, installed_webserver_size) =
                hash_file(&from_release.join(super::pipeline::WEBSERVER_BINARY))?;
            build_restored_state(
                root,
                transaction,
                snapshot,
                &metadata,
                installed_webserver_sha256,
                installed_webserver_size,
                installed_static_sha256,
                installed_static_size,
            )?
        }
    };

    let geo_tmp_source = restore_dir.join("geo_tmp");
    if geo_tmp_source.is_dir() {
        copy_tree(&geo_tmp_source, &data.join("geo_tmp"))?;
    }
    let init_config =
        std::fs::read(restore_dir.join("landscape_init.toml")).map_err(InstallError::Io)?;
    write_file_atomic(&data.join("landscape_init.toml"), &init_config, 0o600)?;

    Ok(state)
}

pub(crate) fn sync_directory(path: &Path) -> Result<(), InstallError> {
    std::fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(InstallError::Io)
}

fn validate_single_component(value: &str, label: &str) -> Result<(), InstallError> {
    let mut components = Path::new(value).components();
    if matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !value.contains('/')
        && !value.contains('\0')
    {
        Ok(())
    } else {
        Err(InstallError::CorruptedTransaction(format!(
            "invalid {label} {value}"
        )))
    }
}

fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// 校验事务目录（如果已存在）不是符号链接、位于 lkit 地盘 `transactions/` 内且归属当前用户。
pub(crate) fn validate_transaction_dir(transaction_id: &str) -> Result<PathBuf, InstallError> {
    validate_single_component(transaction_id, "transaction_id")?;
    let txs_dir = layout::territory_transactions_dir();
    let tx_dir = txs_dir.join(transaction_id);
    let euid = current_euid();

    match std::fs::symlink_metadata(&txs_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if meta.uid() != euid {
                return Err(InstallError::CorruptedTransaction(format!(
                    "transactions directory {} is not owned by uid {euid}",
                    txs_dir.display()
                )));
            }
        }
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transactions directory {} is not a real directory",
                txs_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(tx_dir),
        Err(error) => return Err(InstallError::Io(error)),
    }

    let canonical_territory =
        std::fs::canonicalize(layout::lkit_territory()).map_err(InstallError::Io)?;
    let canonical_txs = std::fs::canonicalize(&txs_dir).map_err(InstallError::Io)?;
    if canonical_txs != canonical_territory.join("transactions") {
        return Err(InstallError::CorruptedTransaction(format!(
            "transactions directory {} escapes the lkit territory",
            txs_dir.display()
        )));
    }

    match std::fs::symlink_metadata(&tx_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if meta.uid() != euid {
                return Err(InstallError::CorruptedTransaction(format!(
                    "transaction directory {} is not owned by uid {euid}",
                    tx_dir.display()
                )));
            }
            let canonical_tx = std::fs::canonicalize(&tx_dir).map_err(InstallError::Io)?;
            if canonical_tx != canonical_txs.join(transaction_id) {
                return Err(InstallError::CorruptedTransaction(format!(
                    "transaction directory {} escapes {}",
                    tx_dir.display(),
                    txs_dir.display()
                )));
            }
            Ok(tx_dir)
        }
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "transaction directory {} is not a real directory",
            tx_dir.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(tx_dir),
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// 确保 `<territory>/transactions/<id>` 存在、归属当前用户、非符号链接且权限为 `0700`，
/// 新建时同步父目录并传播目录同步错误。
pub(crate) fn ensure_transaction_dir(transaction_id: &str) -> Result<PathBuf, InstallError> {
    let tx_dir = validate_transaction_dir(transaction_id)?;
    match std::fs::symlink_metadata(&tx_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if (meta.permissions().mode() & 0o7777) != 0o700 {
                std::fs::set_permissions(&tx_dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(InstallError::Io)?;
            }
            return Ok(tx_dir);
        }
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transaction directory {} is not a real directory",
                tx_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(InstallError::Io(error)),
    }
    let parent = tx_dir.parent().ok_or_else(|| {
        InstallError::CorruptedTransaction(format!(
            "transaction directory {} has no parent",
            tx_dir.display()
        ))
    })?;
    if std::fs::symlink_metadata(parent).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(InstallError::Io)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .map_err(InstallError::Io)?;
        if let Some(grandparent) = parent.parent() {
            sync_directory(grandparent)?;
        }
    }
    validate_transaction_dir(transaction_id)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&tx_dir)
        .map_err(InstallError::Io)?;
    std::fs::set_permissions(&tx_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(InstallError::Io)?;
    sync_directory(parent)?;
    validate_transaction_dir(transaction_id)
}

fn validate_snapshot_for_transaction<'a>(
    root: &InstallRoot,
    transaction: &'a TransactionFile,
    snapshot: &InstallState,
    manager: &dyn ServiceManager,
    managed: bool,
) -> Result<&'a str, InstallError> {
    if Path::new(&transaction.canonical_install_root) != root.canonical {
        return Err(InstallError::CorruptedTransaction(format!(
            "transaction canonical_install_root {} does not match install root {}",
            transaction.canonical_install_root,
            root.canonical.display()
        )));
    }
    if Path::new(&snapshot.canonical_install_root) != root.canonical
        || snapshot.canonical_install_root != transaction.canonical_install_root
    {
        return Err(InstallError::CorruptedTransaction(format!(
            "state snapshot canonical_install_root {} does not match transaction root {}",
            snapshot.canonical_install_root, transaction.canonical_install_root
        )));
    }
    let from_version = transaction.from_version.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction("rollback transaction is missing from_version".into())
    })?;
    if snapshot.active_version != from_version {
        return Err(InstallError::CorruptedTransaction(format!(
            "state snapshot active_version {} does not match transaction from_version {from_version}",
            snapshot.active_version
        )));
    }
    if managed {
        state::validate_state(snapshot)?;
    }
    if snapshot.service.manager != manager.kind() {
        return Err(InstallError::Preflight(format!(
            "rollback service backend mismatch: snapshot recorded {:?}, active backend is {:?}",
            snapshot.service.manager,
            manager.kind()
        )));
    }
    if let Some(before) = &transaction.systemd_before {
        before.validate_for_backend(snapshot.service.manager)?;
    }
    Ok(from_version)
}

pub(crate) fn revoke_restored_start(tx_dir: &Path) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(tx_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transaction directory {} is not a real directory",
                tx_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(InstallError::Io(error)),
    }
    match std::fs::remove_file(tx_dir.join("restored-boot-id")) {
        Ok(()) => sync_directory(tx_dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

pub(crate) fn permit_restored_start(
    transaction_id: &str,
    boot_id: &str,
) -> Result<(), InstallError> {
    let tx_dir = ensure_transaction_dir(transaction_id)?;
    let permit = tx_dir.join("restored-boot-id");
    write_file_atomic(&permit, boot_id.as_bytes(), 0o600)
}

pub(crate) fn permit_restored_start_with_boot_id(
    transaction: &TransactionFile,
    boot_id: impl FnOnce() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    if transaction.needs_startup_guard() {
        permit_restored_start(&transaction.transaction_id, &boot_id()?)?;
    }
    Ok(())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn is_nonempty_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file() && meta.len() > 0)
}

fn has_intact_static_release(release_dir: &Path) -> bool {
    let static_dir = release_dir.join(super::pipeline::STATIC_DIR);
    is_real_dir(release_dir)
        && is_real_dir(&static_dir)
        && is_real_file(&static_dir.join("index.html"))
        && is_nonempty_real_file(&release_dir.join("static.zip"))
}

fn state_architecture(architecture: backup::BackupArchitecture) -> state::StateArchitecture {
    match architecture {
        backup::BackupArchitecture::X86_64 => state::StateArchitecture::X86_64,
        backup::BackupArchitecture::Aarch64 => state::StateArchitecture::Aarch64,
        backup::BackupArchitecture::Riscv64 => state::StateArchitecture::Riscv64,
        backup::BackupArchitecture::Loongarch64 => state::StateArchitecture::Loongarch64,
    }
}

fn verify_and_extract_rollback_lkb(
    backup_ref: &BackupRef,
    from_version: &str,
    expected_arch: state::StateArchitecture,
    restore_dir: &Path,
) -> Result<BackupMetadata, InstallError> {
    let lkb_path = layout::territory_relative(&backup_ref.path);
    let file_meta = std::fs::symlink_metadata(&lkb_path).map_err(InstallError::Io)?;
    if !file_meta.file_type().is_file() {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup {} is not a regular file",
            lkb_path.display()
        )));
    }
    let canonical_territory =
        std::fs::canonicalize(layout::lkit_territory()).map_err(InstallError::Io)?;
    let canonical_lkb = std::fs::canonicalize(&lkb_path).map_err(InstallError::Io)?;
    if !canonical_lkb.starts_with(&canonical_territory) {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup {} escapes the lkit territory",
            backup_ref.path
        )));
    }
    let lkb_bytes = std::fs::read(&lkb_path).map_err(InstallError::Io)?;
    let actual_sha256 = hex(&Sha256::digest(&lkb_bytes));
    if actual_sha256 != backup_ref.sha256 {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup {} sha256 mismatch: expected {}, got {actual_sha256}",
            backup_ref.path, backup_ref.sha256
        )));
    }
    let metadata = backup::verify_lkb(&lkb_bytes)?;
    if metadata.backup_id != backup_ref.backup_id {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup_id mismatch: expected {}, got {}",
            backup_ref.backup_id, metadata.backup_id
        )));
    }
    if metadata.landscape_version != from_version {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup version {} does not match from_version {from_version}",
            metadata.landscape_version
        )));
    }
    let backup_arch = state_architecture(metadata.architecture);
    if backup_arch != expected_arch {
        return Err(InstallError::InvalidBackup(format!(
            "rollback backup architecture {:?} does not match installation {:?}",
            backup_arch, expected_arch
        )));
    }
    match std::fs::symlink_metadata(restore_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            std::fs::remove_dir_all(restore_dir).map_err(InstallError::Io)?;
        }
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "rollback restore directory {} is not a real directory",
                restore_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(InstallError::Io(error)),
    }
    match backup::extract_lkb(&lkb_bytes, restore_dir) {
        Ok(metadata) => Ok(metadata),
        Err(error) => {
            let _ = std::fs::remove_dir_all(restore_dir);
            Err(error)
        }
    }
}

/// 无 `.lkb` 切换失败回滚(`--allow-no-backup`):目标版本启动失败时,
/// 停止目标进程,按 `systemd_before` 恢复 unit 注册与 enabled 状态(不启动),
/// 恢复 `/etc/resolv.conf`,原子恢复 `current` 链接,之后才在切换前服务
/// 运行时重新启动原版本并做健康检查。启动必须发生在 `current` 恢复之后,
/// 避免旧服务在目标版本上启动。原版本 release 与 data 均未被修改,
/// 因此不需要从备份重建;但无法恢复被目标版本重新初始化过的数据,
/// 失败后 `rolled_back` 仍按普通回滚提交。
pub(crate) async fn rollback_no_backup<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    previous: &InstallState,
    systemd: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    let tx_dir = validate_transaction_dir(&transaction.transaction_id)?;
    if transaction.needs_startup_guard() {
        revoke_restored_start(&tx_dir)?;
    }
    let native_switch = transaction.uses(Protocol::Switch) || transaction.is_native_restore();
    validate_snapshot_for_transaction(root, transaction, previous, systemd, native_switch)?;
    super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let is_systemd = native_switch || previous.service.manager == StateServiceManager::Systemd;
    let mut was_active = false;
    if is_systemd {
        systemd.stop_and_wait(
            ManagedService::LandscapeRouter,
            &(|| {
                systemd
                    .active_state(ManagedService::LandscapeRouter)
                    .map(|state| state != "active")
                    .unwrap_or(true)
            }),
        )?;
        let before = transaction.systemd_before.as_ref().ok_or_else(|| {
            InstallError::CorruptedTransaction(
                "no-backup switch transaction is missing systemd_before".into(),
            )
        })?;
        was_active = before.active;
        let unit_origin = root
            .canonical
            .join("service")
            .join(systemd.service_name(ManagedService::LandscapeRouter));
        systemd.restore_registration(ManagedService::LandscapeRouter, before, &unit_origin)?;
        if let Some(backup_path) = &transaction.resolv_conf_backup {
            let backup_dir = layout::territory_relative(backup_path);
            resolv::restore(systemd.resolv_conf(), &backup_dir)?;
        }
    }
    let previous_current = transaction.previous_current.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction(
            "no-backup switch transaction is missing previous_current".into(),
        )
    })?;
    if native_switch && transaction.operation == super::transaction::Operation::Switch {
        crate::workflows::switch::rollback_staged(root, transaction)?;
    } else {
        restore_current(root, previous_current)?;
    }

    if is_systemd && was_active {
        permit_restored_start_with_boot_id(transaction, crate::network::takeover::current_boot_id)?;
        systemd.start(ManagedService::LandscapeRouter)?;
        let pid = systemd.main_pid(ManagedService::LandscapeRouter)?;
        if pid == 0 {
            return Err(InstallError::Systemd(
                "restored service did not produce a main pid".into(),
            ));
        }
        let data = root.canonical.join("data");
        let options = StartupOptions {
            ports: &health.ports,
            expected_pid: pid,
            docs: &health.docs,
            unit_state: Some(&(|| systemd.active_state(ManagedService::LandscapeRouter).ok())),
            init_required: true,
            data_dir: &data,
            startup_timeout: health.startup_timeout,
            stable_duration: health.stable_duration,
        };
        health::wait_for_startup(&options).await?;
        health::observe_stable(&options).await?;
    }

    let mut restored = previous.clone();
    if let Some(before) = &transaction.systemd_before {
        restored.service.enabled = before.enabled_now()?;
    }
    if !native_switch {
        restored.last_transaction_id = Some(transaction.transaction_id.clone());
        restored.committed_at = Some(chrono::Utc::now());
    }
    super::state::write_state(root, &restored)?;
    super::transaction::mark_phase(root, transaction, Phase::RolledBack)?;
    Ok(())
}

/// 将当前 `data` 移入事务目录 `failed-data`。幂等:
/// 上次回滚中断时 `failed-data` 已存在,则丢弃上次尝试创建的新 `data`,
/// 重新从备份恢复;`data` 不存在时直接进入创建新目录的步骤。
pub(crate) fn move_data_aside(data: &Path, failed_data: &Path) -> Result<(), InstallError> {
    std::fs::create_dir_all(failed_data.parent().expect("failed-data has a parent"))
        .map_err(InstallError::Io)?;
    if failed_data.exists() {
        if data.exists() {
            std::fs::remove_dir_all(data).map_err(InstallError::Io)?;
        }
    } else if data.exists() {
        std::fs::rename(data, failed_data).map_err(InstallError::Io)?;
    }
    std::fs::create_dir_all(data).map_err(InstallError::Io)?;
    Ok(())
}

struct DirCleanup(Option<PathBuf>);

impl DirCleanup {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for DirCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

struct TempFileCleanup(Option<PathBuf>);

impl TempFileCleanup {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn copy_file_synced(source: &Path, target: &Path, mode: u32) -> Result<(), InstallError> {
    let mut src = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)
        .map_err(InstallError::Io)?;
    if !src
        .metadata()
        .map_err(InstallError::Io)?
        .file_type()
        .is_file()
    {
        return Err(InstallError::InvalidBackup(format!(
            "backup entry {} is not a regular file",
            source.display()
        )));
    }
    let mut dst = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(target)
        .map_err(InstallError::Io)?;
    let mut cleanup = TempFileCleanup::new(target.to_path_buf());
    dst.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(InstallError::Io)?;
    std::io::copy(&mut src, &mut dst).map_err(InstallError::Io)?;
    dst.sync_all().map_err(InstallError::Io)?;
    cleanup.disarm();
    Ok(())
}

#[cfg(target_os = "linux")]
fn rename_exchange_in_dir(
    dir: &Path,
    left_name: &OsStr,
    right_name: &OsStr,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let dir_file = std::fs::File::open(dir)?;
    let left = CString::new(left_name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path component contains interior NUL",
        )
    })?;
    let right = CString::new(right_name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path component contains interior NUL",
        )
    })?;
    // SAFETY: `dir_file` is an open directory fd and `left`/`right` are NUL-terminated C strings.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dir_file.as_raw_fd(),
            left.as_ptr(),
            dir_file.as_raw_fd(),
            right.as_ptr(),
            libc::RENAME_EXCHANGE as libc::c_uint,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_exchange_in_dir(
    _dir: &Path,
    _left_name: &OsStr,
    _right_name: &OsStr,
) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
}

fn is_rename_exchange_unsupported(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    )
}

fn remove_path_no_follow(path: &Path) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            std::fs::remove_dir_all(path).map_err(InstallError::Io)
        }
        Ok(_) => std::fs::remove_file(path).map_err(InstallError::Io),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// 将替换下来的旧 release（当前位于 `displaced`）在父目录 `releases` 同步后归档到
/// `replaced`（首次替换时）或安全清理（`replaced` 已存在时保留既有现场）。
fn reconcile_displaced_release(
    releases: &Path,
    displaced: &Path,
    replaced: &Path,
) -> Result<(), InstallError> {
    if std::fs::symlink_metadata(displaced)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    match std::fs::symlink_metadata(replaced) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let replaced_parent = replaced.parent().ok_or_else(|| {
                InstallError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("replaced-release path {} has no parent", replaced.display()),
                ))
            })?;
            if std::fs::symlink_metadata(replaced_parent)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                std::fs::create_dir_all(replaced_parent).map_err(InstallError::Io)?;
                if let Some(grandparent) = replaced_parent.parent() {
                    sync_directory(grandparent)?;
                }
            }
            match std::fs::rename(displaced, replaced) {
                Ok(()) => {
                    sync_directory(replaced_parent)?;
                    sync_directory(releases)
                }
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                    let meta = std::fs::symlink_metadata(displaced).map_err(InstallError::Io)?;
                    if meta.file_type().is_dir() {
                        let cross_tmp = replaced_parent
                            .join(format!(".replaced-release-{}.tmp", uuid::Uuid::now_v7()));
                        let mut guard = DirCleanup::new(cross_tmp.clone());
                        copy_tree_synced(displaced, &cross_tmp)?;
                        std::fs::rename(&cross_tmp, replaced).map_err(InstallError::Io)?;
                        guard.disarm();
                        sync_directory(replaced_parent)?;
                    }
                    remove_path_no_follow(displaced)?;
                    sync_directory(releases)
                }
                Err(error) => Err(InstallError::Io(error)),
            }
        }
        Ok(_) => {
            remove_path_no_follow(displaced)?;
            sync_directory(releases)
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

const REBUILD_MARKER_NAME: &str = "release-rebuild.json";
const ROLLBACK_REBUILD_MARKER_NAME: &str = "release-rebuild-rollback.json";
const REPLACED_RELEASE_DIR_NAME: &str = "replaced-release";
const ROLLBACK_REPLACED_RELEASE_DIR_NAME: &str = "replaced-release-rollback";
const PROTECTION_ROLLBACK_INTENT_NAME: &str = "protection-rollback.intent";
const REBUILD_STAGE_SENTINEL: &str = ".lkit-rebuild-stage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebuildScope {
    /// 正向 restore/migrate 替换目标版本，以及 switch/repair 回滚重建。
    Primary,
    /// restore 保护备份回滚重建 `from_version`：与正向 restore 的 `target_version`
    /// 恢复槽隔离，防止跨版本重试时误把被替换的 `from_version` 覆盖到 `target_version`。
    RestoreProtectionRollback,
}

impl RebuildScope {
    const fn marker_name(self) -> &'static str {
        match self {
            Self::Primary => REBUILD_MARKER_NAME,
            Self::RestoreProtectionRollback => ROLLBACK_REBUILD_MARKER_NAME,
        }
    }

    const fn replaced_dir_name(self) -> &'static str {
        match self {
            Self::Primary => REPLACED_RELEASE_DIR_NAME,
            Self::RestoreProtectionRollback => ROLLBACK_REPLACED_RELEASE_DIR_NAME,
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RebuildSwapProtocol {
    Exchange,
    Fallback,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseRebuildMarker {
    version: String,
    protocol: RebuildSwapProtocol,
    staged_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    displaced_name: Option<String>,
    staging_nonce: String,
}

/// 解析并校验 `releases` 目录：允许真实目录以及目标严格位于规范安装根内的符号链接
/// （与 `deployment::state` 的校验规则一致），拒绝逃逸安装根、悬空或非目录目标。
pub(crate) fn resolve_in_root_releases_dir(
    root: &InstallRoot,
    create_if_missing: bool,
) -> Result<PathBuf, InstallError> {
    let canonical_root = match std::fs::canonicalize(&root.canonical) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_if_missing => {
            match std::fs::symlink_metadata(&root.canonical) {
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir_all(&root.canonical).map_err(InstallError::Io)?;
                    if let Some(parent) = root
                        .canonical
                        .parent()
                        .filter(|dir| !dir.as_os_str().is_empty())
                    {
                        sync_directory(parent)?;
                    }
                    std::fs::canonicalize(&root.canonical).map_err(InstallError::Io)?
                }
                Ok(_) => {
                    return Err(InstallError::CorruptedTransaction(format!(
                        "install root {} is a broken symbolic link",
                        root.canonical.display()
                    )));
                }
                Err(meta_err) => return Err(InstallError::Io(meta_err)),
            }
        }
        Err(error) => return Err(InstallError::Io(error)),
    };
    let releases = canonical_root.join("releases");
    match std::fs::symlink_metadata(&releases) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create_if_missing {
                return Ok(releases);
            }
            std::fs::create_dir_all(&releases).map_err(InstallError::Io)?;
            sync_directory(&canonical_root)?;
            let canonical_releases = std::fs::canonicalize(&releases).map_err(InstallError::Io)?;
            if !canonical_releases.starts_with(&canonical_root)
                || canonical_releases == canonical_root
            {
                return Err(InstallError::CorruptedTransaction(format!(
                    "releases directory {} escapes install root {}",
                    releases.display(),
                    canonical_root.display()
                )));
            }
            Ok(canonical_releases)
        }
        Err(error) => Err(InstallError::Io(error)),
        Ok(meta) if meta.file_type().is_dir() || meta.file_type().is_symlink() => {
            let canonical_releases = std::fs::canonicalize(&releases).map_err(|error| {
                InstallError::CorruptedTransaction(format!(
                    "releases directory {} cannot be resolved: {error}",
                    releases.display()
                ))
            })?;
            if !canonical_releases.is_dir() {
                return Err(InstallError::CorruptedTransaction(format!(
                    "releases target {} is not a directory",
                    canonical_releases.display()
                )));
            }
            if !canonical_releases.starts_with(&canonical_root)
                || canonical_releases == canonical_root
            {
                return Err(InstallError::CorruptedTransaction(format!(
                    "releases directory {} escapes install root {}",
                    releases.display(),
                    canonical_root.display()
                )));
            }
            Ok(canonical_releases)
        }
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "releases path {} is not a directory",
            releases.display()
        ))),
    }
}

fn validate_release_target_dir_in_releases(
    releases: &Path,
    version: &str,
) -> Result<(), InstallError> {
    validate_single_component(version, "version")?;
    let target = releases.join(version);
    match std::fs::symlink_metadata(&target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(InstallError::Preflight(format!(
            "release target path {} is not a real directory",
            target.display()
        ))),
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// 校验 `releases/<version>` 若已存在，必须是真实目录（拒绝普通文件、符号链接、FIFO 等
/// 非目录条目），防止置换后在回滚阶段被永久阻塞。
pub(crate) fn validate_release_target_dir(
    root: &InstallRoot,
    version: &str,
) -> Result<(), InstallError> {
    validate_single_component(version, "version")?;
    let releases = match resolve_in_root_releases_dir(root, false) {
        Ok(dir) => dir,
        Err(InstallError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::symlink_metadata(&root.canonical) {
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(InstallError::CorruptedTransaction(format!(
                    "install root {} is a broken symbolic link",
                    root.canonical.display()
                ))),
                Err(meta_err) => Err(InstallError::Io(meta_err)),
            };
        }
        Err(error) => return Err(error),
    };
    validate_release_target_dir_in_releases(&releases, version)
}

fn has_staging_sentinel(dir: &Path, expected_nonce: &str) -> Result<bool, InstallError> {
    let sentinel = dir.join(REBUILD_STAGE_SENTINEL);
    match std::fs::symlink_metadata(&sentinel) {
        Ok(meta) if meta.file_type().is_file() => {
            let content = std::fs::read_to_string(&sentinel).map_err(InstallError::Io)?;
            Ok(content == expected_nonce)
        }
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "release staging sentinel {} is not a regular file",
            sentinel.display()
        ))),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.kind() == std::io::ErrorKind::NotADirectory
                || error.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Ok(false)
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn remove_staging_sentinel(dir: &Path) -> Result<(), InstallError> {
    let sentinel = dir.join(REBUILD_STAGE_SENTINEL);
    match std::fs::remove_file(&sentinel) {
        Ok(()) => sync_directory(dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn write_rebuild_marker(
    tx_dir: &Path,
    marker: &ReleaseRebuildMarker,
    scope: RebuildScope,
) -> Result<PathBuf, InstallError> {
    if std::fs::symlink_metadata(tx_dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        std::fs::create_dir_all(tx_dir).map_err(InstallError::Io)?;
        if let Some(parent) = tx_dir.parent() {
            sync_directory(parent)?;
        }
    }
    let path = tx_dir.join(scope.marker_name());
    let bytes = serde_json::to_vec(marker).map_err(InstallError::StateWrite)?;
    write_file_atomic(&path, &bytes, 0o600)?;
    Ok(path)
}

fn remove_rebuild_marker(tx_dir: &Path, scope: RebuildScope) -> Result<(), InstallError> {
    let path = tx_dir.join(scope.marker_name());
    match std::fs::remove_file(&path) {
        Ok(()) => sync_directory(tx_dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn read_rebuild_marker(
    tx_dir: &Path,
    expected_version: &str,
    scope: RebuildScope,
) -> Result<Option<ReleaseRebuildMarker>, InstallError> {
    let path = tx_dir.join(scope.marker_name());
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "release rebuild marker {} is not a regular file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    }
    let marker: ReleaseRebuildMarker = serde_json::from_slice(
        &std::fs::read(&path).map_err(InstallError::Io)?,
    )
    .map_err(|error| {
        InstallError::CorruptedTransaction(format!(
            "invalid release rebuild marker {}: {error}",
            path.display()
        ))
    })?;
    if marker.version != expected_version {
        return Err(InstallError::CorruptedTransaction(format!(
            "release rebuild marker version {} does not match expected {expected_version}",
            marker.version
        )));
    }
    validate_single_component(&marker.staged_name, "staged_name")?;
    let expected_prefix = format!(".rebuild-{expected_version}-");
    if !marker.staged_name.starts_with(&expected_prefix) {
        return Err(InstallError::CorruptedTransaction(format!(
            "release rebuild marker staged_name {} is invalid",
            marker.staged_name
        )));
    }
    if uuid::Uuid::parse_str(&marker.staging_nonce).is_err() {
        return Err(InstallError::CorruptedTransaction(
            "release rebuild marker has an invalid staging_nonce".into(),
        ));
    }
    match marker.protocol {
        RebuildSwapProtocol::Exchange => {
            if marker.displaced_name.is_some() {
                return Err(InstallError::CorruptedTransaction(
                    "exchange release rebuild marker must not record displaced_name".into(),
                ));
            }
        }
        RebuildSwapProtocol::Fallback => {
            let displaced = marker.displaced_name.as_deref().ok_or_else(|| {
                InstallError::CorruptedTransaction(
                    "fallback release rebuild marker is missing displaced_name".into(),
                )
            })?;
            validate_single_component(displaced, "displaced_name")?;
            if !displaced.starts_with(&expected_prefix)
                && displaced != format!(".rebuild-{expected_version}.displaced")
            {
                return Err(InstallError::CorruptedTransaction(format!(
                    "release rebuild marker displaced_name {displaced} is invalid"
                )));
            }
        }
    }
    Ok(Some(marker))
}

/// 在进入保护备份回滚前持久化意图标记，确保即使回滚创建了新 `data` 目录后崩溃，
/// 旧版 v9 重试也会继续执行保护备份回滚而不是把空 `data` 误判为已恢复的原数据。
pub(crate) fn record_protection_rollback_intent(tx_dir: &Path) -> Result<(), InstallError> {
    if std::fs::symlink_metadata(tx_dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        std::fs::create_dir_all(tx_dir).map_err(InstallError::Io)?;
        if let Some(parent) = tx_dir.parent() {
            sync_directory(parent)?;
        }
    }
    write_file_atomic(&tx_dir.join(PROTECTION_ROLLBACK_INTENT_NAME), b"1", 0o600)
}

/// 保护备份回滚完成后清除意图标记并同步事务目录。
pub(crate) fn clear_protection_rollback_intent(tx_dir: &Path) -> Result<(), InstallError> {
    let path = tx_dir.join(PROTECTION_ROLLBACK_INTENT_NAME);
    match std::fs::remove_file(&path) {
        Ok(()) => sync_directory(tx_dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// 检查事务工作目录中是否已有进行中的保护备份回滚（意图标记、保护回滚替换标记或
/// `replaced-release-rollback` 现场任一存在）。
pub(crate) fn has_pending_protection_rollback(tx_dir: &Path) -> Result<bool, InstallError> {
    for file_name in [
        PROTECTION_ROLLBACK_INTENT_NAME,
        ROLLBACK_REBUILD_MARKER_NAME,
    ] {
        let path = tx_dir.join(file_name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => return Ok(true),
            Ok(_) => {
                return Err(InstallError::CorruptedTransaction(format!(
                    "protection rollback marker {} is not a regular file",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(InstallError::Io(error)),
        }
    }
    let replaced_rollback = tx_dir.join(ROLLBACK_REPLACED_RELEASE_DIR_NAME);
    match std::fs::symlink_metadata(&replaced_rollback) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "protection rollback archive {} is not a real directory",
            replaced_rollback.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn collect_referenced_rebuild_entries(tx_dir: &Path) -> Result<HashSet<String>, InstallError> {
    let mut referenced = HashSet::new();
    for scope in [
        RebuildScope::Primary,
        RebuildScope::RestoreProtectionRollback,
    ] {
        let path = tx_dir.join(scope.marker_name());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(InstallError::CorruptedTransaction(format!(
                    "release rebuild marker {} is not a regular file",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(InstallError::Io(error)),
        }
        let marker: ReleaseRebuildMarker = serde_json::from_slice(
            &std::fs::read(&path).map_err(InstallError::Io)?,
        )
        .map_err(|error| {
            InstallError::CorruptedTransaction(format!(
                "invalid release rebuild marker {}: {error}",
                path.display()
            ))
        })?;
        validate_single_component(&marker.staged_name, "staged_name")?;
        referenced.insert(marker.staged_name);
        if let Some(displaced) = marker.displaced_name {
            validate_single_component(&displaced, "displaced_name")?;
            referenced.insert(displaced);
        }
    }
    Ok(referenced)
}

fn is_canonical_hyphenated_uuid(value: &str) -> bool {
    value.len() == 36
        && uuid::Uuid::parse_str(value).is_ok_and(|parsed| parsed.hyphenated().to_string() == value)
}

fn is_generated_rebuild_staging_dir_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(".rebuild-")
        .and_then(|value| value.strip_suffix(".tmp"))
    else {
        return false;
    };
    if let Some(uuid_part) = rest.strip_prefix("aborted-") {
        return is_canonical_hyphenated_uuid(uuid_part);
    }
    let Some(split) = rest.len().checked_sub(37) else {
        return false;
    };
    if !rest.is_char_boundary(split) || rest.as_bytes()[split] != b'-' {
        return false;
    }
    let version_part = &rest[..split];
    let uuid_part = &rest[split + 1..];
    !version_part.is_empty()
        && is_canonical_hyphenated_uuid(uuid_part)
        && semver::Version::parse(version_part).is_ok()
}

fn is_generated_provisional_restore_dir_name(name: &str, version: &str) -> bool {
    let provisional_prefix = format!(".provisional-{version}-");
    let restore_prefix = format!(".restore-{version}-");
    let Some(rest) = name
        .strip_prefix(&provisional_prefix)
        .or_else(|| name.strip_prefix(&restore_prefix))
    else {
        return false;
    };
    let Some(uuid_part) = rest.strip_suffix(".tmp") else {
        return false;
    };
    is_canonical_hyphenated_uuid(uuid_part)
}

/// 回收 `releases/` 下未被任一作用域活动标记（`release-rebuild.json` 与
/// `release-rebuild-rollback.json`）引用的 `.rebuild-<semver>-<uuid>.tmp` 与
/// `.rebuild-aborted-<uuid>.tmp` 真实暂存目录，避免标记写入前中断导致孤立暂存占用空间、
/// 触发重试 `ENOSPC`，同时严格保留普通文件、符号链接、无关目录与活动标记引用的路径。
fn cleanup_unreferenced_rebuild_staging_dirs(
    releases: &Path,
    tx_dir: &Path,
) -> Result<(), InstallError> {
    let referenced = collect_referenced_rebuild_entries(tx_dir)?;
    let mut removed = false;
    let entries = match std::fs::read_dir(releases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(InstallError::Io(error)),
    };
    for entry in entries {
        let entry = entry.map_err(InstallError::Io)?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_generated_rebuild_staging_dir_name(name_str) || referenced.contains(name_str) {
            continue;
        }
        let path = entry.path();
        let is_real_dir = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type().is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(InstallError::Io(error)),
        };
        if !is_real_dir {
            continue;
        }
        std::fs::remove_dir_all(&path).map_err(InstallError::Io)?;
        removed = true;
    }
    if removed {
        sync_directory(releases)?;
    }
    Ok(())
}

/// 崩溃安全地丢弃尚未发布的暂存目录：
/// 先把 `staged` 原子改名为 `.rebuild-aborted-<uuid>.tmp` 并同步 `releases/`，再删除
/// 对应的替换标记并同步 `tx_dir`，最后才递归删除改名后的目录。这样任何一步中断
/// 都不会留下“缺哨兵但同名 `staged_name` 仍在”的歧义现场。
fn abort_unpublished_staged_dir(
    releases: &Path,
    tx_dir: &Path,
    staged: &Path,
    scope: RebuildScope,
) -> Result<(), InstallError> {
    let aborted = releases.join(format!(".rebuild-aborted-{}.tmp", uuid::Uuid::now_v7()));
    std::fs::rename(staged, &aborted).map_err(InstallError::Io)?;
    sync_directory(releases)?;
    remove_rebuild_marker(tx_dir, scope)?;
    remove_path_no_follow(&aborted)?;
    sync_directory(releases)?;
    cleanup_unreferenced_rebuild_staging_dirs(releases, tx_dir)
}

/// 协调上次中断遗留的 release 原子替换现场（兼容 `RENAME_EXCHANGE` 与降级移动协议）：
/// - 入口处先回收未被任一作用域活动标记引用的 `.rebuild-*.tmp` 目录（含 `.rebuild-aborted-*`）；
/// - 若已发生交换或移位，先把留在暂存/移位路径的原 release 归档到对应作用域的
///   `replaced-release*`（保留既有现场），再清理临时哨兵和标记；
/// - 若交换/移位尚未发生，先原子改名暂存目录、同步并清除标记，再删除未发布暂存内容，
///   保持原 `releases/<version>` 不变。
pub(crate) fn reconcile_pending_release_rebuild(
    root: &InstallRoot,
    tx_dir: &Path,
    expected_version: &str,
) -> Result<(), InstallError> {
    reconcile_pending_release_rebuild_in_scope(
        root,
        tx_dir,
        expected_version,
        RebuildScope::Primary,
    )
}

fn reconcile_pending_release_rebuild_in_scope(
    root: &InstallRoot,
    tx_dir: &Path,
    expected_version: &str,
    scope: RebuildScope,
) -> Result<(), InstallError> {
    validate_single_component(expected_version, "version")?;
    let releases = match resolve_in_root_releases_dir(root, false) {
        Ok(dir) => {
            cleanup_unreferenced_rebuild_staging_dirs(&dir, tx_dir)?;
            Some(dir)
        }
        Err(InstallError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let Some(marker) = read_rebuild_marker(tx_dir, expected_version, scope)? else {
        return Ok(());
    };
    let releases = match releases {
        Some(dir) => dir,
        None => resolve_in_root_releases_dir(root, false)?,
    };
    let from_rel = releases.join(expected_version);
    let staged = releases.join(&marker.staged_name);
    let replaced = tx_dir.join(scope.replaced_dir_name());

    match marker.protocol {
        RebuildSwapProtocol::Exchange => {
            let staged_exists = match std::fs::symlink_metadata(&staged) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(InstallError::Io(error)),
            };
            if !staged_exists {
                if has_staging_sentinel(&from_rel, &marker.staging_nonce)? {
                    remove_staging_sentinel(&from_rel)?;
                }
                remove_rebuild_marker(tx_dir, scope)?;
                return cleanup_unreferenced_rebuild_staging_dirs(&releases, tx_dir);
            }
            if has_staging_sentinel(&from_rel, &marker.staging_nonce)? {
                // RENAME_EXCHANGE already completed: `from_rel` is the new release and `staged`
                // holds the displaced original release.
                sync_directory(&releases)?;
                reconcile_displaced_release(&releases, &staged, &replaced)?;
                remove_staging_sentinel(&from_rel)?;
                remove_rebuild_marker(tx_dir, scope)?;
                cleanup_unreferenced_rebuild_staging_dirs(&releases, tx_dir)
            } else if has_staging_sentinel(&staged, &marker.staging_nonce)? {
                // RENAME_EXCHANGE never happened: `from_rel` is still original and `staged` is
                // unpublished staging data. Rename `staged` aside and clear the marker BEFORE
                // removing any files inside `staged` so an interrupted cleanup never removes
                // `.lkit-rebuild-stage` while `staged_name` and the marker still exist.
                abort_unpublished_staged_dir(&releases, tx_dir, &staged, scope)
            } else {
                Err(InstallError::CorruptedTransaction(format!(
                    "ambiguous interrupted release exchange for {expected_version}: neither {} nor {} carries the expected staging sentinel",
                    from_rel.display(),
                    staged.display()
                )))
            }
        }
        RebuildSwapProtocol::Fallback => {
            let displaced = releases.join(marker.displaced_name.as_deref().unwrap());
            let displaced_exists = match std::fs::symlink_metadata(&displaced) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(InstallError::Io(error)),
            };
            if displaced_exists {
                sync_directory(&releases)?;
                reconcile_displaced_release(&releases, &displaced, &replaced)?;
            }
            if has_staging_sentinel(&from_rel, &marker.staging_nonce)? {
                remove_staging_sentinel(&from_rel)?;
            }
            if std::fs::symlink_metadata(&staged).is_ok() {
                abort_unpublished_staged_dir(&releases, tx_dir, &staged, scope)
            } else {
                remove_rebuild_marker(tx_dir, scope)?;
                cleanup_unreferenced_rebuild_staging_dirs(&releases, tx_dir)
            }
        }
    }
}

fn cleanup_provisional_restore_dirs(releases: &Path, version: &str) -> Result<(), InstallError> {
    let mut removed = false;
    let entries = match std::fs::read_dir(releases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(InstallError::Io(error)),
    };
    for entry in entries {
        let entry = entry.map_err(InstallError::Io)?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_generated_provisional_restore_dir_name(name_str, version) {
            continue;
        }
        let path = entry.path();
        let is_real_dir = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type().is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(InstallError::Io(error)),
        };
        if !is_real_dir {
            continue;
        }
        std::fs::remove_dir_all(&path).map_err(InstallError::Io)?;
        removed = true;
    }
    if removed {
        sync_directory(releases)?;
    }
    Ok(())
}

/// 同版本或跨版本 restore 回滚恢复原 release：先协调未完成的替换标记（`RENAME_EXCHANGE` 或
/// 降级移位），再将 `tx_dir/replaced-release` 移回规范 `releases/<version>` 并同步父目录，
/// 绝不在替换前丢失原目录；即使上次恢复在移除 `.provisional-*` 前中断也会在早退前清扫。
pub(crate) fn restore_replaced_release_dir(
    root: &InstallRoot,
    tx_dir: &Path,
    version: &str,
) -> Result<(), InstallError> {
    validate_single_component(version, "version")?;
    reconcile_pending_release_rebuild(root, tx_dir, version)?;
    let replaced = tx_dir.join("replaced-release");
    match std::fs::symlink_metadata(&replaced) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "replaced-release {} is not a real directory",
                replaced.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match resolve_in_root_releases_dir(root, false) {
                Ok(releases) => cleanup_provisional_restore_dirs(&releases, version)?,
                Err(InstallError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        Err(error) => return Err(InstallError::Io(error)),
    }
    let releases = resolve_in_root_releases_dir(root, true)?;
    let release_dir = releases.join(version);
    let provisional = match std::fs::symlink_metadata(&release_dir) {
        Ok(_) => {
            let aside = releases.join(format!(
                ".provisional-{version}-{}.tmp",
                uuid::Uuid::now_v7()
            ));
            std::fs::rename(&release_dir, &aside).map_err(InstallError::Io)?;
            sync_directory(&releases)?;
            Some(aside)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(InstallError::Io(error)),
    };

    let move_result = match std::fs::rename(&replaced, &release_dir) {
        Ok(()) => {
            sync_directory(&releases)?;
            sync_directory(tx_dir)
        }
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            let cross_tmp =
                releases.join(format!(".restore-{version}-{}.tmp", uuid::Uuid::now_v7()));
            let mut guard = DirCleanup::new(cross_tmp.clone());
            copy_tree_synced(&replaced, &cross_tmp)?;
            std::fs::rename(&cross_tmp, &release_dir).map_err(InstallError::Io)?;
            guard.disarm();
            sync_directory(&releases)?;
            remove_path_no_follow(&replaced)?;
            sync_directory(tx_dir)
        }
        Err(error) => Err(InstallError::Io(error)),
    };
    if let Err(error) = move_result {
        if let Some(aside) = provisional {
            let _ = std::fs::rename(&aside, &release_dir);
            let _ = sync_directory(&releases);
        }
        return Err(error);
    }
    if let Some(aside) = provisional {
        remove_path_no_follow(&aside)?;
        sync_directory(&releases)?;
    }
    cleanup_provisional_restore_dirs(&releases, version)
}

#[allow(clippy::too_many_arguments)]
fn publish_staged_release(
    releases: &Path,
    tx_dir: &Path,
    from_version: &str,
    staged: PathBuf,
    staging_nonce: &str,
    replaced: &Path,
    scope: RebuildScope,
    allow_rename_exchange: bool,
) -> Result<(), InstallError> {
    let mut staged_cleanup = DirCleanup::new(staged.clone());
    let from_rel = releases.join(from_version);
    let legacy_displaced = releases.join(format!(".rebuild-{from_version}.displaced"));
    let staged_name = staged
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "staged release path has no valid UTF-8 file name",
            ))
        })?
        .to_string();

    match std::fs::symlink_metadata(&from_rel) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(&staged, &from_rel).map_err(InstallError::Io)?;
            staged_cleanup.disarm();
            sync_directory(releases)?;
            remove_staging_sentinel(&from_rel)?;
            reconcile_displaced_release(releases, &legacy_displaced, replaced)?;
            cleanup_unreferenced_rebuild_staging_dirs(releases, tx_dir)?;
            Ok(())
        }
        Err(error) => Err(InstallError::Io(error)),
        Ok(meta) if !meta.file_type().is_dir() => Err(InstallError::Preflight(format!(
            "release target path {} is not a real directory",
            from_rel.display()
        ))),
        Ok(_) => {
            if allow_rename_exchange {
                let exchange_marker = ReleaseRebuildMarker {
                    version: from_version.to_string(),
                    protocol: RebuildSwapProtocol::Exchange,
                    staged_name: staged_name.clone(),
                    displaced_name: None,
                    staging_nonce: staging_nonce.to_string(),
                };
                write_rebuild_marker(tx_dir, &exchange_marker, scope)?;
                match rename_exchange_in_dir(
                    releases,
                    OsStr::new(&staged_name),
                    OsStr::new(from_version),
                ) {
                    Ok(()) => {
                        // `from_rel` now points to the newly staged release and `staged` holds
                        // the displaced old release. Sync `releases` first so the publication is
                        // durable before moving or removing the displaced release.
                        staged_cleanup.disarm();
                        sync_directory(releases)?;
                        reconcile_displaced_release(releases, &staged, replaced)?;
                        remove_staging_sentinel(&from_rel)?;
                        remove_rebuild_marker(tx_dir, scope)?;
                        reconcile_displaced_release(releases, &legacy_displaced, replaced)?;
                        cleanup_unreferenced_rebuild_staging_dirs(releases, tx_dir)?;
                        return Ok(());
                    }
                    Err(error) if is_rename_exchange_unsupported(&error) => {}
                    Err(error) => {
                        let _ = abort_unpublished_staged_dir(releases, tx_dir, &staged, scope);
                        staged_cleanup.disarm();
                        return Err(InstallError::Io(error));
                    }
                }
            }

            // Durable recoverable fallback when RENAME_EXCHANGE is unavailable:
            // record the transaction-bound displaced path before touching `from_rel`,
            // move `from_rel` to `displaced`, sync, publish `staged`, sync, then reconcile.
            reconcile_displaced_release(releases, &legacy_displaced, replaced)?;
            let displaced_name =
                format!(".rebuild-{from_version}-{}.displaced", uuid::Uuid::now_v7());
            let displaced = releases.join(&displaced_name);
            let fallback_marker = ReleaseRebuildMarker {
                version: from_version.to_string(),
                protocol: RebuildSwapProtocol::Fallback,
                staged_name,
                displaced_name: Some(displaced_name),
                staging_nonce: staging_nonce.to_string(),
            };
            write_rebuild_marker(tx_dir, &fallback_marker, scope)?;
            if let Err(error) = std::fs::rename(&from_rel, &displaced) {
                let _ = abort_unpublished_staged_dir(releases, tx_dir, &staged, scope);
                staged_cleanup.disarm();
                return Err(InstallError::Io(error));
            }
            sync_directory(releases)?;
            if let Err(error) = std::fs::rename(&staged, &from_rel) {
                if std::fs::rename(&displaced, &from_rel).is_ok() {
                    let _ = sync_directory(releases);
                    let _ = abort_unpublished_staged_dir(releases, tx_dir, &staged, scope);
                }
                staged_cleanup.disarm();
                return Err(InstallError::Io(error));
            }
            staged_cleanup.disarm();
            sync_directory(releases)?;
            reconcile_displaced_release(releases, &displaced, replaced)?;
            remove_staging_sentinel(&from_rel)?;
            remove_rebuild_marker(tx_dir, scope)?;
            cleanup_unreferenced_rebuild_staging_dirs(releases, tx_dir)?;
            Ok(())
        }
    }
}

pub(crate) fn rebuild_release_from_backup(
    root: &InstallRoot,
    tx_dir: &Path,
    from_version: &str,
    restore_dir: &Path,
) -> Result<(), InstallError> {
    rebuild_release_from_backup_in_scope(
        root,
        tx_dir,
        from_version,
        restore_dir,
        RebuildScope::Primary,
    )
}

fn rebuild_release_from_backup_in_scope(
    root: &InstallRoot,
    tx_dir: &Path,
    from_version: &str,
    restore_dir: &Path,
    scope: RebuildScope,
) -> Result<(), InstallError> {
    rebuild_release_from_backup_with_mode(root, tx_dir, from_version, restore_dir, scope, true)
}

fn rebuild_release_from_backup_with_mode(
    root: &InstallRoot,
    tx_dir: &Path,
    from_version: &str,
    restore_dir: &Path,
    scope: RebuildScope,
    allow_rename_exchange: bool,
) -> Result<(), InstallError> {
    validate_single_component(from_version, "from_version")?;
    let releases = resolve_in_root_releases_dir(root, true)?;
    reconcile_pending_release_rebuild_in_scope(root, tx_dir, from_version, scope)?;
    cleanup_unreferenced_rebuild_staging_dirs(&releases, tx_dir)?;
    validate_release_target_dir_in_releases(&releases, from_version)?;

    let replaced = tx_dir.join(scope.replaced_dir_name());
    let staging_nonce = uuid::Uuid::now_v7().to_string();
    let staged = releases.join(format!(
        ".rebuild-{from_version}-{}.tmp",
        uuid::Uuid::now_v7()
    ));

    prepare_release_files(restore_dir, &staged, &staging_nonce)?;

    publish_staged_release(
        &releases,
        tx_dir,
        from_version,
        staged,
        &staging_nonce,
        &replaced,
        scope,
        allow_rename_exchange,
    )
}

/// Prepare a complete same-version candidate without changing the live release.
pub(crate) fn prepare_release_files(
    restore_dir: &Path,
    staged: &Path,
    staging_nonce: &str,
) -> Result<(), InstallError> {
    std::fs::create_dir(staged).map_err(InstallError::Io)?;
    let mut stage_guard = DirCleanup::new(staged.to_owned());
    let binary = restore_dir.join("landscape-webserver");
    if !is_real_file(&binary) {
        return Err(InstallError::InvalidBackup(
            "backup is missing landscape-webserver".into(),
        ));
    }
    copy_file_synced(
        &binary,
        &staged.join(super::pipeline::WEBSERVER_BINARY),
        0o755,
    )?;

    let static_source = restore_dir.join(super::pipeline::STATIC_DIR);
    if !is_real_dir(&static_source) {
        return Err(InstallError::InvalidBackup(
            "backup is missing the static directory".into(),
        ));
    }
    copy_tree_synced(&static_source, &staged.join(super::pipeline::STATIC_DIR))?;

    let static_archive = restore_dir.join("static.zip");
    if !is_nonempty_real_file(&static_archive) {
        return Err(InstallError::InvalidBackup(
            "backup is missing a non-empty static.zip".into(),
        ));
    }
    copy_file_synced(&static_archive, &staged.join("static.zip"), 0o644)?;
    write_file_atomic(
        &staged.join(REBUILD_STAGE_SENTINEL),
        staging_nonce.as_bytes(),
        0o600,
    )?;
    sync_directory(staged)?;
    sync_directory(staged.parent().unwrap())?;
    stage_guard.disarm();
    Ok(())
}

/// The durable exchange protocol requires a sibling of the live version. Only
/// rename the prepared tree here, so the old service can run during all copies.
pub(crate) fn publish_prepared_replacement(
    root: &InstallRoot,
    tx: &TransactionFile,
    candidate: &Path,
) -> Result<(), InstallError> {
    let version = tx
        .from_version
        .as_deref()
        .ok_or_else(|| InstallError::CorruptedTransaction("missing original version".into()))?;
    let workspace = super::transaction::workspace::directory(root, tx)?;
    let releases = resolve_in_root_releases_dir(root, false)?;
    validate_release_target_dir_in_releases(&releases, version)?;
    if !is_real_dir(candidate) || !has_staging_sentinel(candidate, &tx.transaction_id)? {
        return Err(InstallError::CorruptedTransaction(
            "invalid prepared release".into(),
        ));
    }
    let staged = releases.join(format!(".rebuild-{version}-{}.tmp", uuid::Uuid::now_v7()));
    std::fs::rename(candidate, &staged)?;
    crate::frontend::sync_parents(candidate, &staged)?;
    publish_staged_release(
        &releases,
        &workspace,
        version,
        staged,
        &tx.transaction_id,
        &workspace.join("replaced-release"),
        RebuildScope::Primary,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_restored_state(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    metadata: &BackupMetadata,
    webserver_sha256: String,
    webserver_size: u64,
    static_sha256: String,
    static_size: u64,
) -> Result<InstallState, InstallError> {
    let from_version = transaction.from_version.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction("switch transaction is missing from_version".into())
    })?;
    let architecture = metadata.architecture;
    let (initialization, service) = {
        let unit_sha = hash_str(
            &std::fs::read_to_string(root.canonical.join("service/landscape-router.service"))
                .map_err(InstallError::Io)?,
        );
        (
            state::InitializationState {
                status: state::InitStatus::Complete,
                lock_present: true,
                initialized_at: snapshot.initialization.initialized_at,
            },
            state::ServiceState {
                manager: StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: Some(unit_sha),
            },
        )
    };
    Ok(InstallState {
        schema_version: state::STATE_SCHEMA_VERSION,
        layout_version: state::STATE_LAYOUT_VERSION,
        install_root: root.install_root.display().to_string(),
        canonical_install_root: root.canonical.display().to_string(),
        active_version: from_version.to_string(),
        assets: state::Assets {
            webserver: state::WebserverAsset {
                architecture: state_architecture(architecture),
                sha256: webserver_sha256,
                size: webserver_size,
                official_verification: snapshot.assets.webserver.official_verification.clone(),
                build_id: snapshot.assets.webserver.build_id.clone(),
                commit: snapshot.assets.webserver.commit.clone(),
            },
            static_archive: state::ArchiveAsset {
                sha256: static_sha256,
                size: static_size,
            },
        },
        frontend: snapshot.frontend.clone(),
        initialization,
        service,
        last_transaction_id: Some(transaction.transaction_id.clone()),
        committed_at: Some(chrono::Utc::now()),
    })
}

pub(crate) fn restore_current(root: &InstallRoot, target: &str) -> Result<(), InstallError> {
    let current = root.canonical.join("current");
    // This rename must stay on the installation filesystem. Creating a unique
    // sibling leaves unrelated stale temporary links untouched.
    let tmp = root
        .canonical
        .join(format!(".current-{}.tmp", uuid::Uuid::now_v7()));
    std::os::unix::fs::symlink(target, &tmp).map_err(InstallError::Io)?;
    if let Err(error) = std::fs::rename(&tmp, &current) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    sync_directory(&root.canonical)
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), InstallError> {
    copy_tree_into(source, target)
}

fn copy_tree_synced(source: &Path, target: &Path) -> Result<(), InstallError> {
    std::fs::create_dir_all(target).map_err(InstallError::Io)?;
    for entry in std::fs::read_dir(source).map_err(InstallError::Io)? {
        let entry = entry.map_err(InstallError::Io)?;
        let file_type = entry.file_type().map_err(InstallError::Io)?;
        let target_path = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree_synced(&entry.path(), &target_path)?;
        } else if file_type.is_file() {
            let mode = entry
                .metadata()
                .map_err(InstallError::Io)?
                .permissions()
                .mode()
                & 0o777;
            copy_file_synced(&entry.path(), &target_path, mode)?;
        } else {
            return Err(InstallError::InvalidBackup(format!(
                "backup contains an unsupported entry {}",
                entry.path().display()
            )));
        }
    }
    sync_directory(target)
}

/// 将 `source` 目录内容完整复制到 `target`。只允许普通文件与目录,
/// 遇到符号链接、设备、FIFO 或 socket 时失败。失败时 `target` 可能不完整。
pub(crate) fn copy_tree_into(source: &Path, target: &Path) -> Result<(), InstallError> {
    copy_tree_synced(source, target)
}

pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    write_stream_atomic(path, bytes, mode)
}

pub(crate) fn write_stream_atomic(
    path: &Path,
    mut source: impl std::io::Read,
    mode: u32,
) -> Result<(), InstallError> {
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
    let parent_dir = std::fs::File::open(parent).map_err(InstallError::Io)?;
    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".{}.tmp", uuid::Uuid::now_v7()));
    let temporary = parent.join(temp_name);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&temporary)
        .map_err(InstallError::Io)?;
    let mut cleanup = TempFileCleanup::new(temporary.clone());
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(InstallError::Io)?;
    std::io::copy(&mut source, &mut file)?;
    file.sync_all().map_err(InstallError::Io)?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(InstallError::Io)?;
    cleanup.disarm();
    parent_dir.sync_all().map_err(InstallError::Io)
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    write_file_atomic(path, bytes, mode)
}

#[cfg(test)]
pub(crate) fn plant_interrupted_release_rebuild_for_test(
    root: &InstallRoot,
    tx_dir: &Path,
    version: &str,
    provisional_binary: &[u8],
    use_exchange: bool,
) -> Result<(), InstallError> {
    plant_interrupted_release_rebuild_in_scope_for_test(
        root,
        tx_dir,
        version,
        provisional_binary,
        use_exchange,
        RebuildScope::Primary,
    )
}

#[cfg(test)]
pub(crate) fn plant_interrupted_release_rebuild_in_scope_for_test(
    root: &InstallRoot,
    tx_dir: &Path,
    version: &str,
    provisional_binary: &[u8],
    use_exchange: bool,
    scope: RebuildScope,
) -> Result<(), InstallError> {
    let releases = resolve_in_root_releases_dir(root, false)?;
    let live = releases.join(version);
    let staged_name = format!(".rebuild-{version}-{}.tmp", uuid::Uuid::now_v7());
    let staged = releases.join(&staged_name);
    let nonce = uuid::Uuid::now_v7().to_string();
    std::fs::create_dir_all(staged.join("static")).map_err(InstallError::Io)?;
    std::fs::write(staged.join("landscape-webserver"), provisional_binary)
        .map_err(InstallError::Io)?;
    std::fs::write(staged.join("static/index.html"), b"provisional").map_err(InstallError::Io)?;
    std::fs::write(staged.join("static.zip"), b"provisional-zip").map_err(InstallError::Io)?;
    write_file_atomic(
        &staged.join(REBUILD_STAGE_SENTINEL),
        nonce.as_bytes(),
        0o600,
    )?;

    if use_exchange {
        write_rebuild_marker(
            tx_dir,
            &ReleaseRebuildMarker {
                version: version.to_string(),
                protocol: RebuildSwapProtocol::Exchange,
                staged_name: staged_name.clone(),
                displaced_name: None,
                staging_nonce: nonce,
            },
            scope,
        )?;
        rename_exchange_in_dir(&releases, OsStr::new(&staged_name), OsStr::new(version))
            .map_err(InstallError::Io)?;
    } else {
        let displaced_name = format!(".rebuild-{version}-{}.displaced", uuid::Uuid::now_v7());
        let displaced = releases.join(&displaced_name);
        write_rebuild_marker(
            tx_dir,
            &ReleaseRebuildMarker {
                version: version.to_string(),
                protocol: RebuildSwapProtocol::Fallback,
                staged_name,
                displaced_name: Some(displaced_name),
                staging_nonce: nonce,
            },
            scope,
        )?;
        std::fs::rename(&live, &displaced).map_err(InstallError::Io)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::transaction::{BackupRef, RestoreConfirmation};
    use super::*;
    use crate::service::manager::{
        Availability, Registration, RegistrationKind, ServiceBefore, ServiceManagerKind,
        SystemRegistration,
    };
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MemoryService {
        root: PathBuf,
        resolv: PathBuf,
        registration: Mutex<Option<PathBuf>>,
        enabled: AtomicBool,
        active: AtomicBool,
        fail_start: AtomicBool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl MemoryService {
        fn new(dir: &Path, enabled: bool, active: bool) -> Self {
            Self {
                root: dir.to_path_buf(),
                resolv: dir.join("etc/resolv.conf"),
                registration: Mutex::new(Some(dir.join("service/landscape-router.service"))),
                enabled: AtomicBool::new(enabled),
                active: AtomicBool::new(active),
                fail_start: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    macro_rules! unexpected_manager_call {
        ($name:ident($($argument:ident: $kind:ty),*) -> $result:ty) => {
            fn $name(&self, $(_: $kind),*) -> $result {
                panic!("asset rollback must not call {}", stringify!($name))
            }
        };
    }

    impl ServiceManager for MemoryService {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        unexpected_manager_call!(probe() -> Availability);
        fn service_name(&self, service: ManagedService) -> &str {
            assert_eq!(service, ManagedService::LandscapeRouter);
            "landscape-router.service"
        }
        unexpected_manager_call!(render_definition(service: ManagedService, root: &Path) -> Result<String, InstallError>);
        unexpected_manager_call!(validate_definition(service: ManagedService, content: &str, root: &Path) -> Result<(), InstallError>);
        fn query_registration(
            &self,
            service: ManagedService,
        ) -> Result<SystemRegistration, InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            Ok(match self.registration.lock().unwrap().as_ref() {
                Some(target) => SystemRegistration::Symlink {
                    target: target.clone(),
                },
                None => SystemRegistration::Missing,
            })
        }
        fn register(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            assert_eq!(origin, self.root.join("service/landscape-router.service"));
            assert!(origin.is_file());
            *self.registration.lock().unwrap() = Some(origin.to_path_buf());
            self.calls.lock().unwrap().push("register");
            Ok(())
        }
        fn unregister(&self, service: ManagedService, _origin: &Path) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            *self.registration.lock().unwrap() = None;
            self.calls.lock().unwrap().push("unregister");
            Ok(())
        }
        fn is_enabled(&self, service: ManagedService) -> Result<bool, InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            Ok(self.enabled.load(Ordering::SeqCst))
        }
        fn enable(&self, service: ManagedService) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            self.enabled.store(true, Ordering::SeqCst);
            self.calls.lock().unwrap().push("enable");
            Ok(())
        }
        fn disable(&self, service: ManagedService) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            self.enabled.store(false, Ordering::SeqCst);
            self.calls.lock().unwrap().push("disable");
            Ok(())
        }
        fn is_active(&self, service: ManagedService) -> Result<bool, InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            Ok(self.active.load(Ordering::SeqCst))
        }
        fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
            Ok(if self.is_active(service)? {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, service: ManagedService) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            assert!(self.registration.lock().unwrap().is_some());
            if self.fail_start.load(Ordering::SeqCst) {
                self.calls.lock().unwrap().push("start_failed");
                return Err(InstallError::Systemd("simulated start failure".into()));
            }
            let data = self.root.join("data");
            assert!(data.join("landscape_init.toml").is_file());
            // Simulate initialization only inside the isolated installation.
            std::fs::write(data.join("landscape_init.lock"), b"").map_err(InstallError::Io)?;
            std::fs::write(data.join("landscape.toml"), b"").map_err(InstallError::Io)?;
            self.active.store(true, Ordering::SeqCst);
            self.calls.lock().unwrap().push("start");
            Ok(())
        }
        fn stop(&self, service: ManagedService) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            self.active.store(false, Ordering::SeqCst);
            self.calls.lock().unwrap().push("stop");
            Ok(())
        }
        unexpected_manager_call!(restart(service: ManagedService) -> Result<(), InstallError>);
        fn main_pid(&self, service: ManagedService) -> Result<u32, InstallError> {
            if self.is_active(service)? {
                Ok(std::process::id())
            } else {
                Ok(0)
            }
        }
        fn restore_registration(
            &self,
            service: ManagedService,
            before: &ServiceBefore,
            origin: &Path,
        ) -> Result<(), InstallError> {
            assert_eq!(service, ManagedService::LandscapeRouter);
            assert_eq!(origin, self.root.join("service/landscape-router.service"));
            *self.registration.lock().unwrap() = match before.registration.kind {
                RegistrationKind::Missing => None,
                RegistrationKind::Symlink => {
                    Some(PathBuf::from(before.registration.target.as_ref().unwrap()))
                }
            };
            self.enabled.store(before.enabled, Ordering::SeqCst);
            self.calls.lock().unwrap().push("restore_registration");
            Ok(())
        }
        fn resolv_conf(&self) -> &Path {
            &self.resolv
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct AlwaysHealthy;

    impl DocsProbe for AlwaysHealthy {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct NeverHealthy;

    impl DocsProbe for NeverHealthy {
        async fn docs_ok(&self) -> bool {
            false
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lkit-rollback-test-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn moves_data_aside_on_first_attempt() {
        let dir = temp_dir("first");
        let data = dir.join("data");
        let failed = dir.join("tx/failed-data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("landscape_db.sqlite"), b"db").unwrap();
        move_data_aside(&data, &failed).unwrap();
        assert!(failed.join("landscape_db.sqlite").is_file());
        assert!(data.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reuses_failed_data_when_previous_attempt_interrupted() {
        let dir = temp_dir("retry");
        let data = dir.join("data");
        let failed = dir.join("tx/failed-data");
        std::fs::create_dir_all(&failed).unwrap();
        std::fs::write(failed.join("landscape_db.sqlite"), b"db").unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("partial"), b"partial").unwrap();
        move_data_aside(&data, &failed).unwrap();
        assert!(failed.join("landscape_db.sqlite").is_file());
        assert!(!data.join("partial").exists());
        assert!(data.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_missing_data() {
        let dir = temp_dir("missing");
        let data = dir.join("data");
        let failed = dir.join("tx/failed-data");
        move_data_aside(&data, &failed).unwrap();
        assert!(data.is_dir());
        assert!(!failed.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restores_current_without_territory_or_reusing_stale_temporary_links() {
        let dir = temp_dir("current-link");
        let territory = dir.join("unavailable-territory");
        std::fs::write(&territory, b"not a directory").unwrap();
        let _guard = layout::test_territory(&territory);
        let installation = dir.join("installation");
        std::fs::create_dir(&installation).unwrap();
        let root = InstallRoot {
            install_root: installation.clone(),
            canonical: installation,
        };
        let stale = root.canonical.join(".current-stale.tmp");
        std::os::unix::fs::symlink("keep-me", &stale).unwrap();
        std::os::unix::fs::symlink("releases/2.0.0", root.canonical.join("current")).unwrap();
        restore_current(&root, "releases/1.0.0").unwrap();
        assert_eq!(
            std::fs::read_link(root.canonical.join("current")).unwrap(),
            Path::new("releases/1.0.0")
        );
        assert_eq!(std::fs::read_link(stale).unwrap(), Path::new("keep-me"));
        assert_eq!(std::fs::read_dir(&root.canonical).unwrap().count(), 2);
        assert_eq!(std::fs::read(&territory).unwrap(), b"not a directory");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restores_release_config_and_geo_from_lkb_instead_of_live_files() {
        let dir = temp_dir("lkb-source");
        let territory = dir.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = crate::deployment::layout::test_territory(&territory);
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let from_version = semver::Version::new(1, 2, 3);
        let target_version = semver::Version::new(2, 0, 0);

        let manager = MemoryService::new(&dir, true, true);

        let backup_source = dir.join("backup-source");
        let backup_binary = backup_source.join("landscape-webserver");
        let backup_static = backup_source.join("static");
        let backup_geo = backup_source.join("geo_tmp");
        std::fs::create_dir_all(backup_static.join("assets")).unwrap();
        std::fs::create_dir_all(backup_geo.join("ip")).unwrap();
        std::fs::write(&backup_binary, b"binary-from-lkb").unwrap();
        std::fs::write(backup_static.join("index.html"), b"static-from-lkb").unwrap();
        std::fs::write(backup_static.join("assets/app.js"), b"asset-from-lkb").unwrap();
        std::fs::write(backup_geo.join("ip/geo.dat"), b"geo-from-lkb").unwrap();
        let backup_ref = backup::create_backup(
            &territory.join("backups"),
            &from_version,
            "x86_64",
            &backup_binary,
            "init_config_from_lkb = true\n",
            &backup_static,
            &backup_geo,
            "",
            true,
            None,
        )
        .unwrap();

        let old_release = dir.join("releases/1.2.3");
        std::fs::create_dir_all(old_release.join("static/assets")).unwrap();
        std::fs::write(old_release.join("landscape-webserver"), b"polluted-binary").unwrap();
        std::fs::write(old_release.join("static/index.html"), b"polluted-static").unwrap();
        std::fs::write(old_release.join("static/assets/app.js"), b"polluted-asset").unwrap();
        std::fs::create_dir_all(dir.join("releases/2.0.0")).unwrap();
        std::os::unix::fs::symlink("releases/2.0.0", dir.join("current")).unwrap();
        std::fs::create_dir_all(dir.join("service")).unwrap();
        std::fs::write(dir.join("service/landscape-router.service"), b"[Unit]\n").unwrap();

        let live_geo = dir.join("data/geo_tmp/ip");
        std::fs::create_dir_all(&live_geo).unwrap();
        std::fs::write(live_geo.join("geo.dat"), b"polluted-geo").unwrap();
        std::fs::write(dir.join("data/landscape_init.toml"), b"polluted-init\n").unwrap();

        let (webserver_sha256, webserver_size) = hash_file(&backup_binary).unwrap();
        let snapshot = state::InstallState {
            schema_version: state::STATE_SCHEMA_VERSION,
            layout_version: state::STATE_LAYOUT_VERSION,
            install_root: dir.display().to_string(),
            canonical_install_root: dir.display().to_string(),
            active_version: from_version.to_string(),
            assets: state::Assets {
                webserver: state::WebserverAsset {
                    architecture: state::StateArchitecture::X86_64,
                    sha256: webserver_sha256,
                    size: webserver_size,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: state::ArchiveAsset {
                    sha256: "a".repeat(64),
                    size: 1,
                },
            },
            frontend: None,
            initialization: state::InitializationState {
                status: state::InitStatus::Complete,
                lock_present: true,
                initialized_at: Some(chrono::Utc::now()),
            },
            service: state::ServiceState {
                manager: StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: None,
                definition_sha256: None,
            },
            last_transaction_id: None,
            committed_at: Some(chrono::Utc::now()),
        };

        let mut transaction =
            TransactionFile::new_switch(&root, &from_version, &target_version).unwrap();
        transaction.backup = Some(backup_ref);
        super::super::transaction::begin(&root, &transaction).unwrap();
        let health = HealthOptions {
            docs: AlwaysHealthy,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(5),
            stable_duration: std::time::Duration::from_millis(1),
        };

        rollback_switch(&root, &transaction, &snapshot, &manager, &health)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(old_release.join("landscape-webserver")).unwrap(),
            b"binary-from-lkb"
        );
        assert_eq!(
            std::fs::read(old_release.join("static/index.html")).unwrap(),
            b"static-from-lkb"
        );
        assert_eq!(
            std::fs::read(old_release.join("static/assets/app.js")).unwrap(),
            b"asset-from-lkb"
        );
        // 备份内的 static.zip 是备份时现场打包的,可解包出与 static/ 同源内容。
        let packed = std::fs::File::open(old_release.join("static.zip")).unwrap();
        let mut archive = zip::ZipArchive::new(packed).unwrap();
        let mut index = archive.by_name("static/index.html").unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut index, &mut content).unwrap();
        assert_eq!(content, "static-from-lkb");
        assert_eq!(
            std::fs::read(dir.join("data/geo_tmp/ip/geo.dat")).unwrap(),
            b"geo-from-lkb"
        );
        assert_eq!(
            std::fs::read(dir.join("data/landscape_init.toml")).unwrap(),
            b"init_config_from_lkb = true\n"
        );
        assert_eq!(
            std::fs::read_link(dir.join("current")).unwrap(),
            std::path::PathBuf::from("releases/1.2.3")
        );

        let tx_dir = territory
            .join("transactions")
            .join(&transaction.transaction_id);
        assert_eq!(
            std::fs::read(tx_dir.join("replaced-release/landscape-webserver")).unwrap(),
            b"polluted-binary"
        );
        assert_eq!(
            std::fs::read(tx_dir.join("failed-data/geo_tmp/ip/geo.dat")).unwrap(),
            b"polluted-geo"
        );
        let recorded: TransactionFile = serde_json::from_slice(
            &std::fs::read(
                territory
                    .join("transactions")
                    .join(format!("{}.json", transaction.transaction_id)),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(recorded.phase, Phase::RolledBack);
        assert!(
            super::super::transaction::find_unfinished(&root)
                .unwrap()
                .is_none()
        );
        let restored = state::load_state(&root).unwrap().unwrap();
        assert_eq!(restored.active_version, "1.2.3");
        assert_eq!(
            restored.last_transaction_id,
            Some(transaction.transaction_id)
        );
        assert_eq!(
            *manager.calls.lock().unwrap(),
            ["stop", "register", "enable", "start"]
        );
        assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
        assert!(manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
        assert_eq!(
            manager
                .query_registration(ManagedService::LandscapeRouter)
                .unwrap(),
            SystemRegistration::Symlink {
                target: dir.join("service/landscape-router.service"),
            }
        );
        let (disk_static_sha, disk_static_size) =
            hash_file(&old_release.join("static.zip")).unwrap();
        assert_eq!(restored.assets.static_archive.sha256, disk_static_sha);
        assert_eq!(restored.assets.static_archive.size, disk_static_size);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct RollbackFixture {
        dir: PathBuf,
        territory: PathBuf,
        _guard: layout::TerritoryOverride,
        root: InstallRoot,
        snapshot: state::InstallState,
    }

    impl RollbackFixture {
        fn new(name: &str) -> Self {
            let dir = temp_dir(name);
            let territory = dir.join("territory");
            std::fs::create_dir_all(&territory).unwrap();
            let guard = layout::test_territory(&territory);
            let root = InstallRoot {
                install_root: dir.clone(),
                canonical: dir.clone(),
            };
            std::fs::create_dir_all(dir.join("releases/1.2.3/static")).unwrap();
            std::fs::write(
                dir.join("releases/1.2.3/landscape-webserver"),
                b"live-1.2.3-binary",
            )
            .unwrap();
            std::fs::write(
                dir.join("releases/1.2.3/static/index.html"),
                b"live-1.2.3-static",
            )
            .unwrap();
            std::fs::write(
                dir.join("releases/1.2.3/static.zip"),
                b"original-static-zip-bytes",
            )
            .unwrap();
            std::fs::create_dir_all(dir.join("releases/2.0.0")).unwrap();
            std::os::unix::fs::symlink("releases/2.0.0", dir.join("current")).unwrap();
            std::fs::create_dir_all(dir.join("service")).unwrap();
            std::fs::write(dir.join("service/landscape-router.service"), b"[Unit]\n").unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            std::fs::write(dir.join("data/live-marker"), b"keep-live-data").unwrap();

            let snapshot = state::InstallState {
                schema_version: state::STATE_SCHEMA_VERSION,
                layout_version: state::STATE_LAYOUT_VERSION,
                install_root: dir.display().to_string(),
                canonical_install_root: dir.display().to_string(),
                active_version: "1.2.3".into(),
                assets: state::Assets {
                    webserver: state::WebserverAsset {
                        architecture: state::StateArchitecture::X86_64,
                        sha256: "b".repeat(64),
                        size: 16,
                        official_verification: None,
                        build_id: None,
                        commit: None,
                    },
                    static_archive: state::ArchiveAsset {
                        sha256: "a".repeat(64),
                        size: 25,
                    },
                },
                frontend: None,
                initialization: state::InitializationState {
                    status: state::InitStatus::Complete,
                    lock_present: true,
                    initialized_at: Some(chrono::Utc::now()),
                },
                service: state::ServiceState {
                    manager: StateServiceManager::Systemd,
                    registered: true,
                    enabled: true,
                    verified: true,
                    definition_path: Some("service/landscape-router.service".into()),
                    definition_sha256: Some("c".repeat(64)),
                },
                last_transaction_id: None,
                committed_at: Some(chrono::Utc::now()),
            };
            Self {
                dir,
                territory,
                _guard: guard,
                root,
                snapshot,
            }
        }

        fn create_lkb(
            &self,
            label: &str,
            version: &semver::Version,
            binary_bytes: &[u8],
            init_toml: &str,
        ) -> BackupRef {
            let source = self.dir.join(format!("backup-source-{label}"));
            let binary = source.join("landscape-webserver");
            let static_dir = source.join("static");
            let geo_dir = source.join("geo_tmp");
            std::fs::create_dir_all(static_dir.join("assets")).unwrap();
            std::fs::create_dir_all(geo_dir.join("ip")).unwrap();
            std::fs::write(&binary, binary_bytes).unwrap();
            std::fs::write(static_dir.join("index.html"), b"lkb-static-index").unwrap();
            std::fs::write(static_dir.join("assets/app.js"), b"lkb-static-app").unwrap();
            std::fs::write(geo_dir.join("ip/geo.dat"), b"lkb-geo-data").unwrap();
            backup::create_backup(
                &self.territory.join("backups"),
                version,
                "x86_64",
                &binary,
                init_toml,
                &static_dir,
                &geo_dir,
                "",
                true,
                None,
            )
            .unwrap()
        }

        fn service_before(&self, enabled: bool, active: bool) -> ServiceBefore {
            ServiceBefore {
                registration: Registration {
                    kind: RegistrationKind::Symlink,
                    target: Some(
                        self.dir
                            .join("service/landscape-router.service")
                            .display()
                            .to_string(),
                    ),
                },
                enabled,
                active,
                systemd_links: None,
            }
        }

        fn assert_live_state_untouched(&self, workspace: &Path) {
            assert_eq!(
                std::fs::read(self.dir.join("data/live-marker")).unwrap(),
                b"keep-live-data",
                "live data must not be moved aside or wiped when verification fails"
            );
            assert!(
                !workspace.join("failed-data").exists(),
                "failed-data must not be created when verification fails"
            );
            assert_eq!(
                std::fs::read(self.dir.join("releases/1.2.3/landscape-webserver")).unwrap(),
                b"live-1.2.3-binary"
            );
            assert_eq!(
                std::fs::read(self.dir.join("releases/1.2.3/static/index.html")).unwrap(),
                b"live-1.2.3-static"
            );
            assert_eq!(
                std::fs::read_link(self.dir.join("current")).unwrap(),
                PathBuf::from("releases/2.0.0")
            );
        }
    }

    impl Drop for RollbackFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fast_health() -> HealthOptions<AlwaysHealthy> {
        HealthOptions {
            docs: AlwaysHealthy,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(5),
            stable_duration: std::time::Duration::from_millis(1),
        }
    }

    #[tokio::test]
    async fn rejects_tampered_lkb_sha256_before_mutating_live_state() {
        let fixture = RollbackFixture::new("tampered-sha256");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let expected = fixture.create_lkb(
            "expected",
            &semver::Version::new(1, 2, 3),
            b"expected-binary",
            "version = \"1.2.3\"\n",
        );
        let substituted = fixture.create_lkb(
            "substituted",
            &semver::Version::new(1, 2, 3),
            b"substituted-binary",
            "version = \"1.2.3\"\ntampered = true\n",
        );
        std::fs::copy(
            fixture.territory.join(&substituted.path),
            fixture.territory.join(&expected.path),
        )
        .unwrap();

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(expected);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::InvalidBackup(_)),
            "expected InvalidBackup, got {err:?}"
        );
        fixture.assert_live_state_untouched(&workspace);
    }

    #[tokio::test]
    async fn rejects_mismatched_lkb_backup_id_before_mutating_live_state() {
        let fixture = RollbackFixture::new("mismatched-id");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let mut backup_ref = fixture.create_lkb(
            "valid",
            &semver::Version::new(1, 2, 3),
            b"expected-binary",
            "version = \"1.2.3\"\n",
        );
        backup_ref.backup_id = "20260101-000000-deadbeef".into();

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::InvalidBackup(_)),
            "expected InvalidBackup, got {err:?}"
        );
        fixture.assert_live_state_untouched(&workspace);
    }

    #[tokio::test]
    async fn rejects_mismatched_lkb_version_before_mutating_live_state() {
        let fixture = RollbackFixture::new("mismatched-version");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let wrong_version_backup = fixture.create_lkb(
            "wrong-ver",
            &semver::Version::new(1, 1, 0),
            b"binary-1.1.0",
            "version = \"1.1.0\"\n",
        );

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(wrong_version_backup);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::InvalidBackup(_)),
            "expected InvalidBackup, got {err:?}"
        );
        fixture.assert_live_state_untouched(&workspace);
    }

    #[tokio::test]
    async fn rejects_symlinked_lkb_backup_path_before_mutating_live_state() {
        let fixture = RollbackFixture::new("symlinked-lkb");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let real_backup = fixture.create_lkb(
            "real",
            &semver::Version::new(1, 2, 3),
            b"expected-binary",
            "version = \"1.2.3\"\n",
        );
        let real_path = fixture.territory.join(&real_backup.path);
        let relocated = fixture.dir.join("outside.lkb");
        std::fs::rename(&real_path, &relocated).unwrap();
        std::os::unix::fs::symlink(&relocated, &real_path).unwrap();

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(real_backup);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::InvalidBackup(_)),
            "expected InvalidBackup, got {err:?}"
        );
        fixture.assert_live_state_untouched(&workspace);
    }

    #[tokio::test]
    async fn rejects_mismatched_snapshot_root_active_version_and_backend_before_mutating_live_state()
     {
        let fixture = RollbackFixture::new("snapshot-binding");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "valid",
            &semver::Version::new(1, 2, 3),
            b"expected-binary",
            "version = \"1.2.3\"\n",
        );
        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        // 1. Mismatched canonical_install_root in previous-state snapshot.
        let mut wrong_root_snapshot = fixture.snapshot.clone();
        wrong_root_snapshot.canonical_install_root =
            fixture.dir.join("other-root").display().to_string();
        write_state_snapshot(&fixture.root, &tx.transaction_id, &wrong_root_snapshot).unwrap();
        let read_err = read_state_snapshot(&fixture.root, &tx.transaction_id).unwrap_err();
        assert!(
            matches!(read_err, InstallError::CorruptedTransaction(_)),
            "read_state_snapshot must reject mismatched canonical_install_root, got {read_err:?}"
        );
        let err = rollback_switch(
            &fixture.root,
            &tx,
            &wrong_root_snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::CorruptedTransaction(_)),
            "rollback_switch must reject mismatched canonical_install_root, got {err:?}"
        );
        assert!(manager.calls.lock().unwrap().is_empty());
        fixture.assert_live_state_untouched(&workspace);

        // 2. Mismatched active_version in previous-state snapshot.
        let mut wrong_version_snapshot = fixture.snapshot.clone();
        wrong_version_snapshot.active_version = "1.1.0".into();
        let err = rollback_switch(
            &fixture.root,
            &tx,
            &wrong_version_snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::CorruptedTransaction(_)),
            "rollback_switch must reject mismatched active_version, got {err:?}"
        );
        assert!(manager.calls.lock().unwrap().is_empty());
        fixture.assert_live_state_untouched(&workspace);

        // 3. Mismatched service backend in previous-state snapshot.
        let mut wrong_backend_snapshot = fixture.snapshot.clone();
        wrong_backend_snapshot.service.manager = StateServiceManager::Openrc;
        let err = rollback_switch(
            &fixture.root,
            &tx,
            &wrong_backend_snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::Preflight(_)),
            "rollback_switch must reject mismatched service backend, got {err:?}"
        );
        assert!(manager.calls.lock().unwrap().is_empty());
        fixture.assert_live_state_untouched(&workspace);
    }

    #[tokio::test]
    async fn finalizing_switch_retries_cleanup_without_rolling_back_or_restarting() {
        use crate::deployment::transaction;
        use crate::workflows::switch;
        let f = RollbackFixture::new("switch-finalize");
        let manager = MemoryService::new(&f.dir, true, true);
        let mut tx = TransactionFile::new_switch(
            &f.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.select_protocol(Protocol::Switch);
        tx.no_backup = true;
        tx.systemd_before = Some(f.service_before(false, false));
        transaction::workspace::select(&mut tx);
        transaction::begin(&f.root, &tx).unwrap();
        let workspace = transaction::workspace::prepare(&f.root, &tx).unwrap();
        let staged = ensure_transaction_dir(&tx.transaction_id)
            .unwrap()
            .join("target/releases/2.0.0");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("landscape-webserver"), b"candidate").unwrap();
        switch::publish_staged(&f.root, &tx).unwrap();
        let mut target = f.snapshot.clone();
        target.active_version = "2.0.0".into();
        target.assets.webserver.sha256 = hash_str("candidate");
        target.assets.webserver.size = 9;
        target.last_transaction_id = Some(tx.transaction_id.clone());
        state::write_state(&f.root, &target).unwrap();
        transaction::mark_phase(&f.root, &tx, Phase::Finalizing).unwrap();
        let pending = transaction::find_unfinished(&f.root).unwrap().unwrap();
        let marker = f.dir.join("current/.lkit-switch-candidate");
        std::fs::write(&marker, "foreign").unwrap();
        assert!(
            transaction::recover_interrupted(&f.root, &pending, &manager, &fast_health())
                .await
                .is_err()
        );
        assert!(workspace.join("switch-previous").is_dir());
        assert_eq!(
            transaction::find_unfinished(&f.root)
                .unwrap()
                .unwrap()
                .phase,
            Phase::Finalizing
        );
        std::fs::write(&marker, &tx.transaction_id).unwrap();
        transaction::recover_interrupted(&f.root, &pending, &manager, &fast_health())
            .await
            .unwrap();
        assert!(transaction::find_unfinished(&f.root).unwrap().is_none());
        assert!(!marker.exists());
        assert!(!workspace.join("switch-previous").exists());
        assert_eq!(state::load_state(&f.root).unwrap(), Some(target));
        assert!(manager.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn binary_recovery_retries_an_interrupted_copy_and_never_installs_bad_bytes() {
        let work = crate::package::Work::new().unwrap();
        let workspace = work.0.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let target = work.0.join("landscape-webserver");
        let saved = work.0.join("repaired-binary");
        let staged = workspace.join("restore-binary");
        std::fs::write(&target, "replacement").unwrap();
        std::fs::write(&saved, "corrupt").unwrap();
        std::fs::write(work.0.join("repaired-binary.sha256"), hash_str("old")).unwrap();
        assert!(restore_binary_before_start(&work.0, &workspace, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"replacement");
        assert!(!staged.exists());
        std::fs::write(&staged, "incomplete").unwrap();
        std::fs::write(&saved, "old").unwrap();
        restore_binary_before_start(&work.0, &workspace, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!staged.exists());
    }

    #[tokio::test]
    async fn pending_start_recovery_preserves_data_and_survives_a_second_crash() {
        use crate::deployment::transaction;
        use crate::network::recovery::startup_check_at;
        use crate::workflows::{repair_snapshot::tree_digest, switch};
        use std::fs;

        for protocol in [
            Protocol::Switch,
            Protocol::ProtectedSwitch,
            Protocol::AssetRepair,
        ] {
            let f = RollbackFixture::new("before-candidate-start");
            fs::write(
                f.dir.join("service/landscape-router.service"),
                "[Service]\nExecStartPre=/usr/local/bin/lkit network startup-check\n",
            )
            .unwrap();
            let manager = MemoryService::new(&f.dir, false, true);
            let from = semver::Version::new(1, 2, 3);
            let target = if protocol == Protocol::Switch {
                semver::Version::new(2, 0, 0)
            } else {
                from.clone()
            };
            let mut tx = if protocol == Protocol::AssetRepair {
                TransactionFile::new_repair_binary(&f.root, &from).unwrap()
            } else {
                TransactionFile::new_switch(&f.root, &from, &target).unwrap()
            };
            tx.select_protocol(protocol);
            transaction::workspace::select(&mut tx);
            let backup = f.create_lkb("original", &from, b"live-1.2.3-binary", "version = '1.2.3'");
            // Recovery before launch must work even if the portable archive is unavailable.
            fs::remove_file(layout::territory_relative(&backup.path)).unwrap();
            tx.backup = Some(backup);
            tx.systemd_before = Some(f.service_before(true, true));
            transaction::begin(&f.root, &tx).unwrap();
            let workspace = transaction::workspace::prepare(&f.root, &tx).unwrap();
            let dir = ensure_transaction_dir(&tx.transaction_id).unwrap();
            write_state_snapshot(&f.root, &tx.transaction_id, &f.snapshot).unwrap();
            restore_current(&f.root, "releases/1.2.3").unwrap();
            let release = f.dir.join("releases/1.2.3");
            let original = tree_digest(&release).unwrap();
            fs::write(f.dir.join("data/landscape_init.toml"), "live = true").unwrap();
            let data_inode = fs::metadata(f.dir.join("data")).unwrap().ino();
            if protocol == Protocol::ProtectedSwitch {
                crate::workflows::trial::protect_activation(&tx, "boot").unwrap();
            }
            tx.begin_activation(&f.root).unwrap();
            assert!(startup_check_at("boot", chrono::Utc::now()).is_err());
            assert!(startup_check_at("reboot", chrono::Utc::now()).is_err());
            if protocol == Protocol::AssetRepair {
                let binary = release.join("landscape-webserver");
                fs::copy(&binary, dir.join("repaired-binary")).unwrap();
                fs::write(
                    dir.join("repaired-binary.sha256"),
                    hash_file(&binary).unwrap().0,
                )
                .unwrap();
                fs::write(binary, b"replacement").unwrap();
            } else {
                let source = dir.join(format!("target/releases/{target}"));
                fs::create_dir_all(source.join("static")).unwrap();
                for name in ["landscape-webserver", "static.zip", "static/index.html"] {
                    fs::write(source.join(name), b"replacement").unwrap();
                }
                switch::publish_staged(&f.root, &tx).unwrap();
                restore_current(&f.root, &format!("releases/{target}")).unwrap();
            }
            for fail in [true, false] {
                let durable = transaction::find_unfinished(&f.root).unwrap().unwrap();
                assert!(durable.pending_start_boot_id.is_some());
                assert_eq!(
                    durable.phase,
                    if fail {
                        Phase::Activating
                    } else {
                        Phase::RollingBack
                    }
                );
                manager.fail_start.store(fail, Ordering::SeqCst);
                let result = rollback_switch_with_boot_id(
                    &f.root,
                    &durable,
                    &f.snapshot,
                    &manager,
                    &fast_health(),
                    || Ok("reboot".into()),
                )
                .await;
                if fail {
                    assert!(
                        matches!(result, Err(InstallError::Systemd(_))),
                        "{result:?}"
                    );
                    assert!(startup_check_at("reboot", chrono::Utc::now()).is_ok());
                    assert!(startup_check_at("other", chrono::Utc::now()).is_err());
                } else {
                    result.unwrap();
                }
                assert_eq!(fs::metadata(f.dir.join("data")).unwrap().ino(), data_inode);
                assert_eq!(
                    fs::read(f.dir.join("data/live-marker")).unwrap(),
                    b"keep-live-data"
                );
                assert_eq!(tree_digest(&release).unwrap(), original);
                assert!(!workspace.join("failed-data").exists());
                assert!(!dir.join("restore").exists());
            }
            assert!(transaction::find_unfinished(&f.root).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn rollback_after_launch_blocks_every_restart_until_the_old_service_is_ready() {
        use crate::deployment::transaction;
        use crate::network::recovery::startup_check_at;
        let version = semver::Version::new(1, 2, 3);
        for protocol in [Protocol::Switch, Protocol::AssetRepair] {
            let f = RollbackFixture::new("rolling-guard");
            let mut tx = if protocol == Protocol::Switch {
                TransactionFile::new_switch(&f.root, &version, &semver::Version::new(2, 0, 0))
                    .unwrap()
            } else {
                TransactionFile::new_repair_binary(&f.root, &version).unwrap()
            };
            tx.select_protocol(protocol);
            transaction::workspace::select(&mut tx);
            tx.backup = Some(f.create_lkb(
                "original",
                &version,
                b"live-1.2.3-binary",
                "version = '1.2.3'",
            ));
            tx.systemd_before = Some(f.service_before(true, true));
            transaction::begin(&f.root, &tx).unwrap();
            tx.begin_activation(&f.root).unwrap();
            tx.permit_candidate_start(&f.root).unwrap();
            assert!(startup_check_at("boot", chrono::Utc::now()).is_ok());
            transaction::mark_phase(&f.root, &tx, Phase::RollingBack).unwrap();
            assert!(startup_check_at("boot", chrono::Utc::now()).is_err());
            let dir = ensure_transaction_dir(&tx.transaction_id).unwrap();
            permit_restored_start_with_boot_id(&tx, || Ok("boot".into())).unwrap();
            assert!(startup_check_at("boot", chrono::Utc::now()).is_ok());
            assert!(startup_check_at("reboot", chrono::Utc::now()).is_err());
            std::fs::remove_file(layout::territory_relative(
                &tx.backup.as_ref().unwrap().path,
            ))
            .unwrap();
            let manager = MemoryService::new(&f.dir, false, true);
            assert!(
                rollback_switch(&f.root, &tx, &f.snapshot, &manager, &fast_health())
                    .await
                    .is_err()
            );
            assert!(!dir.join("restored-boot-id").exists());
            assert!(startup_check_at("boot", chrono::Utc::now()).is_err());
        }
    }

    #[tokio::test]
    async fn possible_launch_always_rebuilds_from_the_protection_backup() {
        use crate::deployment::transaction;
        use crate::workflows::switch;

        for reason in ["permitted", "legacy", "unguarded-reboot"] {
            let f = RollbackFixture::new(reason);
            let manager = MemoryService::new(&f.dir, false, true);
            let from = semver::Version::new(1, 2, 3);
            let mut tx =
                TransactionFile::new_switch(&f.root, &from, &semver::Version::new(2, 0, 0))
                    .unwrap();
            tx.select_protocol(Protocol::Switch);
            transaction::workspace::select(&mut tx);
            tx.backup =
                Some(f.create_lkb("original", &from, b"live-1.2.3-binary", "version = '1.2.3'"));
            tx.systemd_before = Some(f.service_before(true, true));
            transaction::begin(&f.root, &tx).unwrap();
            let workspace = transaction::workspace::prepare(&f.root, &tx).unwrap();
            let source = ensure_transaction_dir(&tx.transaction_id)
                .unwrap()
                .join("target/releases/2.0.0");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("landscape-webserver"), b"candidate").unwrap();
            restore_current(&f.root, "releases/1.2.3").unwrap();
            if reason == "legacy" {
                transaction::mark_phase(&f.root, &tx, Phase::Activating).unwrap();
            } else {
                tx.begin_activation(&f.root).unwrap();
            }
            switch::publish_staged(&f.root, &tx).unwrap();
            restore_current(&f.root, "releases/2.0.0").unwrap();
            if reason == "permitted" {
                tx.permit_candidate_start(&f.root).unwrap();
            }
            let durable = transaction::find_unfinished(&f.root).unwrap().unwrap();
            rollback_switch_with_boot_id(
                &f.root,
                &durable,
                &f.snapshot,
                &manager,
                &fast_health(),
                || Ok("another-boot".into()),
            )
            .await
            .unwrap();
            assert!(!f.dir.join("data/live-marker").exists(), "{reason}");
            assert!(
                workspace.join("failed-data/live-marker").is_file(),
                "{reason}"
            );
            assert_eq!(
                std::fs::read_to_string(f.dir.join("data/landscape_init.toml")).unwrap(),
                "version = '1.2.3'"
            );
        }
    }

    #[tokio::test]
    async fn cross_version_trial_restores_the_target_cache_on_rollback_retry() {
        use crate::deployment::transaction;
        use crate::workflows::{repair_snapshot::tree_digest, switch};

        let fixture = RollbackFixture::new("cross-version-trial-retry");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let from = semver::Version::new(1, 2, 3);
        let target = semver::Version::new(2, 0, 0);
        let mut tx = TransactionFile::new_switch(&fixture.root, &from, &target).unwrap();
        tx.schema_version = 15;
        tx.backup = Some(fixture.create_lkb(
            "original",
            &from,
            b"live-1.2.3-binary",
            "version = \"1.2.3\"\n",
        ));
        tx.systemd_before = Some(fixture.service_before(true, true));
        transaction::workspace::select(&mut tx);
        transaction::begin(&fixture.root, &tx).unwrap();
        let workspace = transaction::workspace::prepare(&fixture.root, &tx).unwrap();
        let candidate = ensure_transaction_dir(&tx.transaction_id)
            .unwrap()
            .join("target/releases/2.0.0");
        let cache = fixture.dir.join("releases/2.0.0");
        for (directory, content) in [(&candidate, b"rejected"), (&cache, b"original")] {
            std::fs::create_dir_all(directory.join("static")).unwrap();
            std::fs::write(directory.join("landscape-webserver"), content).unwrap();
            std::fs::write(directory.join("static.zip"), content).unwrap();
            std::fs::write(directory.join("static/index.html"), content).unwrap();
        }
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o750)).unwrap();
        let cache_digest = tree_digest(&cache).unwrap();
        restore_current(&fixture.root, "releases/1.2.3").unwrap();
        transaction::mark_phase(&fixture.root, &tx, Phase::Activating).unwrap();
        switch::publish_staged(&fixture.root, &tx).unwrap();
        restore_current(&fixture.root, "releases/2.0.0").unwrap();
        transaction::mark_phase(&fixture.root, &tx, Phase::AwaitingTrialConfirmation).unwrap();
        // A failed trial can modify files within its own release directory.
        std::fs::write(cache.join("static/index.html"), b"modified during trial").unwrap();

        for fail in [true, false] {
            manager.fail_start.store(fail, Ordering::SeqCst);
            let result = rollback_switch_with_boot_id(
                &fixture.root,
                &tx,
                &fixture.snapshot,
                &manager,
                &fast_health(),
                || Ok("restored".into()),
            )
            .await;
            if fail {
                assert!(matches!(result, Err(InstallError::Systemd(_))));
                assert_eq!(
                    transaction::find_unfinished(&fixture.root)
                        .unwrap()
                        .unwrap()
                        .phase,
                    Phase::RollingBack
                );
            } else {
                result.unwrap();
                assert!(
                    transaction::find_unfinished(&fixture.root)
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(tree_digest(&cache).unwrap(), cache_digest);
            assert!(!workspace.join("switch-candidate").exists());
            assert!(!workspace.join("switch-previous").exists());
            assert_eq!(
                std::fs::read_link(fixture.dir.join("current")).unwrap(),
                PathBuf::from("releases/1.2.3")
            );
        }
    }

    #[tokio::test]
    async fn cross_version_no_backup_rollback_restores_missing_target() {
        use crate::deployment::transaction;
        use crate::workflows::switch;

        let fixture = RollbackFixture::new("cross-version-without-backup");
        let manager = MemoryService::new(&fixture.dir, false, false);
        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        tx.no_backup = true;
        tx.systemd_before = Some(fixture.service_before(false, false));
        transaction::workspace::select(&mut tx);
        transaction::begin(&fixture.root, &tx).unwrap();
        transaction::workspace::prepare(&fixture.root, &tx).unwrap();
        let candidate = ensure_transaction_dir(&tx.transaction_id)
            .unwrap()
            .join("target/releases/2.0.0");
        std::fs::create_dir_all(&candidate).unwrap();
        std::fs::write(candidate.join("landscape-webserver"), b"rejected").unwrap();
        std::fs::remove_dir(fixture.dir.join("releases/2.0.0")).unwrap();
        restore_current(&fixture.root, "releases/1.2.3").unwrap();
        transaction::mark_phase(&fixture.root, &tx, Phase::Activating).unwrap();
        switch::publish_staged(&fixture.root, &tx).unwrap();
        restore_current(&fixture.root, "releases/2.0.0").unwrap();

        rollback_no_backup(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();
        assert!(!fixture.dir.join("releases/2.0.0").exists());
        assert_eq!(
            std::fs::read_link(fixture.dir.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("data/live-marker")).unwrap(),
            b"keep-live-data"
        );
        assert!(!manager.is_active(ManagedService::LandscapeRouter).unwrap());
    }

    #[tokio::test]
    async fn same_version_trial_rollback_preserves_original_mode_and_digest_on_retry() {
        use crate::deployment::transaction;
        use crate::workflows::{repair_snapshot::tree_digest, trial};
        let f = RollbackFixture::new("same-version-retry");
        let manager = MemoryService::new(&f.dir, true, true);
        let v = semver::Version::new(1, 2, 3);
        let mut tx = TransactionFile::new_switch(&f.root, &v, &v).unwrap();
        tx.schema_version = 15;
        transaction::workspace::select(&mut tx);
        tx.backup = Some(f.create_lkb(
            "original",
            &v,
            b"live-1.2.3-binary",
            "version = \"1.2.3\"\n",
        ));
        tx.systemd_before = Some(f.service_before(true, true));
        transaction::begin(&f.root, &tx).unwrap();
        let workspace = transaction::workspace::prepare(&f.root, &tx).unwrap();
        ensure_transaction_dir(&tx.transaction_id).unwrap();
        let release = f.dir.join("releases/1.2.3");
        let binary = release.join("landscape-webserver");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let digest = tree_digest(&release).unwrap();
        trial::save_original(&f.root, &tx).unwrap();
        std::fs::rename(&release, workspace.join("replaced-release")).unwrap();
        std::fs::create_dir(&release).unwrap();
        std::fs::write(&binary, b"replacement").unwrap();
        for fail in [true, false] {
            manager.fail_start.store(fail, Ordering::SeqCst);
            let result = rollback_switch_with_boot_id(
                &f.root,
                &tx,
                &f.snapshot,
                &manager,
                &fast_health(),
                || Ok("restored".into()),
            )
            .await;
            if fail {
                assert!(matches!(result, Err(InstallError::Systemd(_))));
            } else {
                result.unwrap();
            }
            assert_eq!(std::fs::metadata(&binary).unwrap().mode() & 0o777, 0o700);
            assert_eq!(tree_digest(&release).unwrap(), digest);
            assert_eq!(
                std::fs::read_to_string(f.dir.join("data/landscape_init.toml")).unwrap(),
                "version = \"1.2.3\"\n"
            );
            assert_eq!(
                std::fs::read_to_string(
                    ensure_transaction_dir(&tx.transaction_id)
                        .unwrap()
                        .join("restored-boot-id")
                )
                .unwrap(),
                "restored"
            );
        }
    }

    #[test]
    fn trial_startup_guard_checks_boot_expiry_and_rollback_permit() {
        use crate::deployment::transaction;
        use crate::network::recovery::startup_check_at;
        let f = RollbackFixture::new("trial-startup");
        let v = semver::Version::new(1, 2, 3);
        let mut tx = TransactionFile::new_switch(&f.root, &v, &v).unwrap();
        tx.schema_version = 15;
        transaction::workspace::select(&mut tx);
        tx.backup = Some(f.create_lkb(
            "original",
            &v,
            b"live-1.2.3-binary",
            "version = \"1.2.3\"\n",
        ));
        tx.systemd_before = Some(f.service_before(true, true));
        transaction::begin(&f.root, &tx).unwrap();
        let dir = ensure_transaction_dir(&tx.transaction_id).unwrap();
        let now = chrono::Utc::now();
        crate::workflows::trial::protect_activation(&tx, "boot").unwrap();
        tx.begin_activation(&f.root).unwrap();
        assert!(startup_check_at("boot", now).is_err());
        tx.permit_candidate_start(&f.root).unwrap();
        let permitted = transaction::find_unfinished(&f.root).unwrap().unwrap();
        assert_eq!(permitted.phase, Phase::Verifying);
        assert!(permitted.pending_start_boot_id.is_none());
        // An older activating record may already have launched the backend.
        for phase in [Phase::Activating, Phase::Verifying] {
            transaction::mark_phase(&f.root, &tx, phase).unwrap();
            assert!(startup_check_at("boot", now).is_ok());
            assert!(startup_check_at("reboot", now).is_err());
        }
        let mut pending = f.snapshot.clone();
        pending.last_transaction_id = Some(tx.transaction_id.clone());
        crate::workflows::trial::begin(&f.root, &tx, pending, 60).unwrap();
        assert!(startup_check_at("boot", now).is_ok());
        assert!(startup_check_at("boot", now + chrono::Duration::minutes(2)).is_err());
        assert!(startup_check_at("reboot", now).is_err());
        transaction::mark_phase(&f.root, &tx, Phase::RollingBack).unwrap();
        assert!(startup_check_at("boot", now).is_err());
        std::fs::write(dir.join("restored-boot-id"), "boot").unwrap();
        assert!(startup_check_at("reboot", now).is_err());
        assert!(startup_check_at("boot", now).is_ok());
    }

    #[tokio::test]
    async fn managed_rollback_keeps_inactive_service_stopped_without_probe_or_permit() {
        let fixture = RollbackFixture::new("managed-inactive");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let protection_backup = fixture.create_lkb(
            "protection",
            &semver::Version::new(1, 2, 3),
            b"restored-1.2.3-binary",
            "version = \"1.2.3\"\nrestored = true\n",
        );
        let target_backup = fixture.create_lkb(
            "target",
            &semver::Version::new(2, 0, 0),
            b"target-2.0.0-binary",
            "version = \"2.0.0\"\n",
        );

        let mut tx = TransactionFile::new_restore(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 14;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(protection_backup);
        tx.restore_backup = Some(target_backup);
        tx.systemd_before = Some(fixture.service_before(false, false));
        tx.restore_confirmation = Some(RestoreConfirmation {
            boot_id: "11111111-1111-4111-8111-111111111111".into(),
            confirmation_deadline: chrono::Utc::now() + chrono::Duration::minutes(10),
            pending_state: format!(
                "transactions/{}/pending-restore-state.json",
                tx.transaction_id
            ),
        });
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let tx_dir = fixture
            .territory
            .join("transactions")
            .join(&tx.transaction_id);
        std::fs::create_dir_all(&tx_dir).unwrap();
        // Pre-seed a stale startup permit from an interrupted attempt; inactive rollback
        // must revoke it and must not write a new permit.
        std::fs::write(
            tx_dir.join("restored-boot-id"),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();

        let failing_health = HealthOptions {
            docs: NeverHealthy,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_millis(20),
            stable_duration: std::time::Duration::from_millis(1),
        };

        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &failing_health,
        )
        .await
        .unwrap();

        assert!(!manager.is_active(ManagedService::LandscapeRouter).unwrap());
        assert!(!manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
        assert_eq!(
            *manager.calls.lock().unwrap(),
            ["stop", "restore_registration"]
        );
        assert!(
            !tx_dir.join("restored-boot-id").exists(),
            "inactive rollback must not leave or issue restored-boot-id"
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("releases/1.2.3/landscape-webserver")).unwrap(),
            b"restored-1.2.3-binary"
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("releases/1.2.3/static.zip")).unwrap(),
            b"original-static-zip-bytes",
            "intact release static assets must be preserved during managed rollback"
        );
        assert_eq!(
            std::fs::read(fixture.dir.join("data/landscape_init.toml")).unwrap(),
            b"version = \"1.2.3\"\nrestored = true\n"
        );
        assert_eq!(
            std::fs::read_link(fixture.dir.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        let restored_state = state::load_state(&fixture.root).unwrap().unwrap();
        assert!(!restored_state.service.enabled);
        assert!(!restored_state.service.verified);
        assert_eq!(
            restored_state.initialization.status,
            state::InitStatus::Pending
        );
        assert!(!restored_state.initialization.lock_present);
        assert!(restored_state.initialization.initialized_at.is_none());
        let (expected_static_sha, expected_static_size) =
            hash_file(&fixture.dir.join("releases/1.2.3/static.zip")).unwrap();
        assert_eq!(
            restored_state.assets.static_archive.sha256,
            expected_static_sha
        );
        assert_eq!(
            restored_state.assets.static_archive.size,
            expected_static_size
        );
        crate::workflows::install::check_initialization(&fixture.root, &restored_state)
            .expect("inactive rollback state must pass check_initialization");
        assert!(
            super::super::transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn managed_rollback_rebuilds_missing_previous_release_from_lkb() {
        let fixture = RollbackFixture::new("managed-missing-release");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "full",
            &semver::Version::new(1, 2, 3),
            b"rebuilt-1.2.3-binary",
            "version = \"1.2.3\"\n",
        );
        std::fs::remove_dir_all(fixture.dir.join("releases/1.2.3")).unwrap();

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();

        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();

        let rebuilt = fixture.dir.join("releases/1.2.3");
        assert_eq!(
            std::fs::read(rebuilt.join("landscape-webserver")).unwrap(),
            b"rebuilt-1.2.3-binary"
        );
        assert_eq!(
            std::fs::metadata(rebuilt.join("landscape-webserver"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(rebuilt.join("static/index.html")).unwrap(),
            b"lkb-static-index"
        );
        assert!(rebuilt.join("static.zip").is_file());
        assert_eq!(
            std::fs::read_link(fixture.dir.join("current")).unwrap(),
            PathBuf::from("releases/1.2.3")
        );
        assert!(
            super::super::transaction::find_unfinished(&fixture.root)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rollback_recomputes_rebuilt_static_zip_digest_for_reuse_check_and_across_retry() {
        use crate::release::artifacts::reuse_existing_release;
        use crate::release::repository::{Asset, AssetEncoding, Release, ReleaseAssets};
        use url::Url;

        let mut fixture = RollbackFixture::new("recomputed-static-retry");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let binary_bytes = &crate::package::tests::host_elf();
        let backup_ref = fixture.create_lkb(
            "full-retry",
            &semver::Version::new(1, 2, 3),
            binary_bytes,
            "version = \"1.2.3\"\n",
        );
        fixture.snapshot.assets.webserver.sha256 = hex(&Sha256::digest(binary_bytes));
        fixture.snapshot.assets.webserver.size = binary_bytes.len() as u64;
        std::fs::remove_dir_all(fixture.dir.join("releases/1.2.3")).unwrap();

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();

        // Attempt 1: fails at start() AFTER rebuild_release_from_backup wrote repacked static.zip.
        manager.fail_start.store(true, Ordering::SeqCst);
        let first_err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(matches!(first_err, InstallError::Systemd(_)));
        let rebuilt = fixture.dir.join("releases/1.2.3");
        assert!(
            has_intact_static_release(&rebuilt),
            "attempt 1 rebuilt the release so retry will observe intact static assets"
        );

        // Attempt 2 (retry): must STILL commit the repacked static.zip digest/size from disk,
        // NOT the stale pre-rebuild snapshot digest/size.
        manager.fail_start.store(false, Ordering::SeqCst);
        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();

        let restored = state::load_state(&fixture.root).unwrap().unwrap();
        let (disk_static_sha, disk_static_size) = hash_file(&rebuilt.join("static.zip")).unwrap();
        let (disk_bin_sha, disk_bin_size) =
            hash_file(&rebuilt.join("landscape-webserver")).unwrap();
        assert_ne!(
            disk_static_sha, fixture.snapshot.assets.static_archive.sha256,
            "repacked static.zip must differ from stale snapshot digest"
        );
        assert_eq!(restored.assets.static_archive.sha256, disk_static_sha);
        assert_eq!(restored.assets.static_archive.size, disk_static_size);
        assert_eq!(restored.assets.webserver.sha256, disk_bin_sha);
        assert_eq!(restored.assets.webserver.size, disk_bin_size);

        let release = Release {
            version: semver::Version::new(1, 2, 3),
            assets: ReleaseAssets {
                webserver: Asset::checked(
                    Url::parse("https://example.invalid/landscape-webserver").unwrap(),
                    restored.assets.webserver.sha256.clone(),
                    restored.assets.webserver.size,
                    AssetEncoding::Identity,
                )
                .unwrap(),
                static_archive: Asset::checked(
                    Url::parse("https://example.invalid/static.zip").unwrap(),
                    restored.assets.static_archive.sha256.clone(),
                    restored.assets.static_archive.size,
                    AssetEncoding::Identity,
                )
                .unwrap(),
            },
        };
        let reused = reuse_existing_release(&rebuilt, &release)
            .expect("reuse_existing_release must accept committed rollback release")
            .expect("existing rebuilt release must be reused");
        assert_eq!(reused.webserver_sha256, disk_bin_sha);
        assert_eq!(reused.webserver_size, disk_bin_size);
    }

    #[tokio::test]
    async fn managed_rollback_rebuilds_release_when_previous_static_dir_is_missing() {
        let fixture = RollbackFixture::new("managed-missing-static");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "repair",
            &semver::Version::new(1, 2, 3),
            b"rebuilt-1.2.3-binary",
            "version = \"1.2.3\"\n",
        );
        std::fs::remove_dir_all(fixture.dir.join("releases/1.2.3/static")).unwrap();

        let mut tx =
            TransactionFile::new_repair_binary(&fixture.root, &semver::Version::new(1, 2, 3))
                .unwrap();
        tx.schema_version = 7;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();

        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();

        let rebuilt = fixture.dir.join("releases/1.2.3");
        assert_eq!(
            std::fs::read(rebuilt.join("landscape-webserver")).unwrap(),
            b"rebuilt-1.2.3-binary"
        );
        assert_eq!(
            std::fs::read(rebuilt.join("static/index.html")).unwrap(),
            b"lkb-static-index"
        );
        assert!(rebuilt.join("static.zip").is_file());
        assert!(
            workspace.join("replaced-release").is_dir(),
            "incomplete previous release must be moved aside into replaced-release"
        );
    }

    #[tokio::test]
    async fn rejects_mismatched_lkb_architecture_and_sets_expected_phase_for_managed_and_legacy() {
        let fixture = RollbackFixture::new("mismatched-arch");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "x86",
            &semver::Version::new(1, 2, 3),
            b"binary",
            "version = \"1.2.3\"\n",
        );
        let mut wrong_arch_snapshot = fixture.snapshot.clone();
        wrong_arch_snapshot.assets.webserver.architecture = state::StateArchitecture::Aarch64;

        // Managed transaction remains in RollingBack on failure.
        let mut managed_tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        managed_tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut managed_tx);
        managed_tx.backup = Some(backup_ref.clone());
        managed_tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &managed_tx).unwrap();
        let err = rollback_switch(
            &fixture.root,
            &managed_tx,
            &wrong_arch_snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, InstallError::InvalidBackup(_)), "{err:?}");
        let on_disk = super::super::transaction::find_unfinished(&fixture.root)
            .unwrap()
            .unwrap();
        assert_eq!(on_disk.phase, Phase::RollingBack);
        drop(fixture);

        // Legacy non-managed transaction marks Failed on verification failure.
        let legacy_fixture = RollbackFixture::new("mismatched-arch-legacy");
        let legacy_manager = MemoryService::new(&legacy_fixture.dir, true, true);
        let legacy_backup_ref = legacy_fixture.create_lkb(
            "x86",
            &semver::Version::new(1, 2, 3),
            b"binary",
            "version = \"1.2.3\"\n",
        );
        let mut legacy_wrong_arch = legacy_fixture.snapshot.clone();
        legacy_wrong_arch.assets.webserver.architecture = state::StateArchitecture::Aarch64;
        let mut legacy_tx = TransactionFile::new_switch(
            &legacy_fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        legacy_tx.schema_version = 6;
        super::super::transaction::workspace::select(&mut legacy_tx);
        legacy_tx.backup = Some(legacy_backup_ref);
        super::super::transaction::begin(&legacy_fixture.root, &legacy_tx).unwrap();
        let err = rollback_switch(
            &legacy_fixture.root,
            &legacy_tx,
            &legacy_wrong_arch,
            &legacy_manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, InstallError::InvalidBackup(_)), "{err:?}");
        let legacy_path =
            layout::territory_transactions_dir().join(format!("{}.json", legacy_tx.transaction_id));
        let legacy_disk: TransactionFile =
            serde_json::from_slice(&std::fs::read(&legacy_path).unwrap()).unwrap();
        assert_eq!(legacy_disk.phase, Phase::Failed);
    }

    #[tokio::test]
    async fn rejects_symlinked_tx_dir_and_restore_dir_without_following() {
        // 1. Symlinked tx_dir must not unlink outside restored-boot-id.
        let fixture = RollbackFixture::new("symlink-tx-dir");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "ok",
            &semver::Version::new(1, 2, 3),
            b"binary",
            "version = \"1.2.3\"\n",
        );
        let mut tx = TransactionFile::new_restore(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 14;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref.clone());
        tx.restore_backup = Some(backup_ref.clone());
        tx.systemd_before = Some(fixture.service_before(true, true));
        tx.restore_confirmation = Some(RestoreConfirmation {
            boot_id: "11111111-1111-4111-8111-111111111111".into(),
            confirmation_deadline: chrono::Utc::now() + chrono::Duration::minutes(10),
            pending_state: format!(
                "transactions/{}/pending-restore-state.json",
                tx.transaction_id
            ),
        });
        super::super::transaction::begin(&fixture.root, &tx).unwrap();

        let outside = fixture.dir.join("outside-tx");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_permit = outside.join("restored-boot-id");
        std::fs::write(&outside_permit, "keep-me").unwrap();
        let tx_dir = fixture
            .territory
            .join("transactions")
            .join(&tx.transaction_id);
        std::os::unix::fs::symlink(&outside, &tx_dir).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::CorruptedTransaction(_)),
            "symlinked tx_dir must fail with CorruptedTransaction, got {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&outside_permit).unwrap(), "keep-me");

        // 2. Symlinked restore_dir inside real tx_dir must fail without extracting outside.
        std::fs::remove_file(&tx_dir).unwrap();
        std::fs::create_dir_all(&tx_dir).unwrap();
        let outside_restore = fixture.dir.join("outside-restore");
        std::fs::create_dir_all(&outside_restore).unwrap();
        std::os::unix::fs::symlink(&outside_restore, tx_dir.join("restore")).unwrap();

        let err = rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::CorruptedTransaction(_)),
            "symlinked restore_dir must fail with CorruptedTransaction, got {err:?}"
        );
        assert!(
            std::fs::read_dir(&outside_restore)
                .unwrap()
                .next()
                .is_none(),
            "symlinked restore_dir target must remain untouched"
        );
    }

    #[tokio::test]
    async fn managed_rollback_rebuilds_when_static_assets_incomplete_or_symlinked_and_preserves_replaced_release()
     {
        let fixture = RollbackFixture::new("incomplete-static-and-retry");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let backup_ref = fixture.create_lkb(
            "repair",
            &semver::Version::new(1, 2, 3),
            b"rebuilt-1.2.3-binary",
            "version = \"1.2.3\"\n",
        );

        // Missing static/index.html + existing replaced-release evidence from prior attempt.
        std::fs::remove_file(fixture.dir.join("releases/1.2.3/static/index.html")).unwrap();
        let mut tx =
            TransactionFile::new_repair_binary(&fixture.root, &semver::Version::new(1, 2, 3))
                .unwrap();
        tx.schema_version = 7;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref.clone());
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();
        let workspace =
            super::super::transaction::workspace::directory(&fixture.root, &tx).unwrap();
        let prior_replaced = workspace.join("replaced-release");
        std::fs::create_dir_all(&prior_replaced).unwrap();
        std::fs::write(prior_replaced.join("sentinel"), b"original-evidence").unwrap();

        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(fixture.dir.join("releases/1.2.3/static/index.html")).unwrap(),
            b"lkb-static-index"
        );
        assert_eq!(
            std::fs::read(prior_replaced.join("sentinel")).unwrap(),
            b"original-evidence",
            "retry rebuild must preserve existing replaced-release evidence"
        );

        // Symlinked static directory must also trigger full rebuild rather than preservation.
        let external_static = fixture.dir.join("external-static");
        std::fs::create_dir_all(&external_static).unwrap();
        std::fs::write(external_static.join("index.html"), b"external").unwrap();
        std::fs::remove_dir_all(fixture.dir.join("releases/1.2.3/static")).unwrap();
        std::os::unix::fs::symlink(&external_static, fixture.dir.join("releases/1.2.3/static"))
            .unwrap();
        assert!(!has_intact_static_release(
            &fixture.dir.join("releases/1.2.3")
        ));
    }

    #[test]
    fn rebuild_release_from_backup_publishes_fresh_existing_exchange_and_fallback_retry() {
        let dir = temp_dir("rebuild-publish-modes");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let restore_dir = dir.join("restore");
        std::fs::create_dir_all(restore_dir.join("static/assets")).unwrap();
        std::fs::write(restore_dir.join("landscape-webserver"), b"new-binary").unwrap();
        std::fs::write(restore_dir.join("static/index.html"), b"new-index").unwrap();
        std::fs::write(restore_dir.join("static/assets/app.js"), b"new-js").unwrap();
        std::fs::write(restore_dir.join("static.zip"), b"new-static-zip").unwrap();

        let has_rebuild_temp = |releases: &Path| {
            std::fs::read_dir(releases)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(".rebuild-"))
        };

        // 1. Fresh rebuild (target release does not exist yet).
        let tx_fresh = dir.join("tx-fresh");
        std::fs::create_dir_all(&tx_fresh).unwrap();
        rebuild_release_from_backup(&root, &tx_fresh, "1.0.0", &restore_dir).unwrap();
        let fresh_rel = dir.join("releases/1.0.0");
        assert_eq!(
            std::fs::read(fresh_rel.join("landscape-webserver")).unwrap(),
            b"new-binary"
        );
        assert_eq!(
            std::fs::metadata(fresh_rel.join("landscape-webserver"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(fresh_rel.join("static/index.html")).unwrap(),
            b"new-index"
        );
        assert_eq!(
            std::fs::read(fresh_rel.join("static.zip")).unwrap(),
            b"new-static-zip"
        );
        assert!(!tx_fresh.join("replaced-release").exists());
        assert!(!has_rebuild_temp(&dir.join("releases")));

        // 2. Replace existing release via Linux RENAME_EXCHANGE, preserving replaced-release on
        //    first replacement and keeping original evidence on retry.
        let tx_exchange = dir.join("tx-exchange");
        std::fs::create_dir_all(&tx_exchange).unwrap();
        std::fs::write(fresh_rel.join("landscape-webserver"), b"old-binary-v1").unwrap();
        rebuild_release_from_backup(&root, &tx_exchange, "1.0.0", &restore_dir).unwrap();
        assert_eq!(
            std::fs::read(fresh_rel.join("landscape-webserver")).unwrap(),
            b"new-binary"
        );
        assert_eq!(
            std::fs::read(tx_exchange.join("replaced-release/landscape-webserver")).unwrap(),
            b"old-binary-v1"
        );
        assert!(!has_rebuild_temp(&dir.join("releases")));

        std::fs::write(fresh_rel.join("landscape-webserver"), b"corrupted-v2").unwrap();
        rebuild_release_from_backup(&root, &tx_exchange, "1.0.0", &restore_dir).unwrap();
        assert_eq!(
            std::fs::read(fresh_rel.join("landscape-webserver")).unwrap(),
            b"new-binary"
        );
        assert_eq!(
            std::fs::read(tx_exchange.join("replaced-release/landscape-webserver")).unwrap(),
            b"old-binary-v1",
            "retry via RENAME_EXCHANGE must preserve original replaced-release evidence"
        );
        assert!(!has_rebuild_temp(&dir.join("releases")));

        // 3. Fallback protocol (simulating ENOSYS/EINVAL/EOPNOTSUPP): replaces existing release
        //    and recovers cleanly when interrupted after moving old release to .displaced.
        let tx_fallback = dir.join("tx-fallback");
        std::fs::create_dir_all(&tx_fallback).unwrap();
        std::fs::write(fresh_rel.join("landscape-webserver"), b"fallback-old").unwrap();
        rebuild_release_from_backup_with_mode(
            &root,
            &tx_fallback,
            "1.0.0",
            &restore_dir,
            RebuildScope::Primary,
            false,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(fresh_rel.join("landscape-webserver")).unwrap(),
            b"new-binary"
        );
        assert_eq!(
            std::fs::read(tx_fallback.join("replaced-release/landscape-webserver")).unwrap(),
            b"fallback-old"
        );
        assert!(!has_rebuild_temp(&dir.join("releases")));

        // Simulate crash mid-fallback with a persisted Fallback marker: releases/1.0.0 moved to
        // a transaction-bound `.displaced` directory and an interrupted `.tmp` staging directory
        // remains while target release is missing.
        let tx_interrupted = dir.join("tx-interrupted");
        std::fs::create_dir_all(&tx_interrupted).unwrap();
        let displaced_name = format!(".rebuild-1.0.0-{}.displaced", uuid::Uuid::now_v7());
        let displaced = dir.join("releases").join(&displaced_name);
        std::fs::rename(&fresh_rel, &displaced).unwrap();
        std::fs::write(displaced.join("landscape-webserver"), b"interrupted-old").unwrap();
        let stale_name = format!(".rebuild-1.0.0-{}.tmp", uuid::Uuid::now_v7());
        let stale_tmp = dir.join("releases").join(&stale_name);
        std::fs::create_dir_all(&stale_tmp).unwrap();
        std::fs::write(stale_tmp.join("partial"), b"partial").unwrap();
        let marker = ReleaseRebuildMarker {
            version: "1.0.0".into(),
            protocol: RebuildSwapProtocol::Fallback,
            staged_name: stale_name,
            displaced_name: Some(displaced_name),
            staging_nonce: uuid::Uuid::now_v7().to_string(),
        };
        write_rebuild_marker(&tx_interrupted, &marker, RebuildScope::Primary).unwrap();

        rebuild_release_from_backup_with_mode(
            &root,
            &tx_interrupted,
            "1.0.0",
            &restore_dir,
            RebuildScope::Primary,
            false,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(fresh_rel.join("landscape-webserver")).unwrap(),
            b"new-binary"
        );
        assert_eq!(
            std::fs::read(tx_interrupted.join("replaced-release/landscape-webserver")).unwrap(),
            b"interrupted-old",
            "retry after interrupted fallback must preserve displaced original release"
        );
        assert!(!tx_interrupted.join(REBUILD_MARKER_NAME).exists());
        assert!(!fresh_rel.join(REBUILD_STAGE_SENTINEL).exists());
        assert!(!has_rebuild_temp(&dir.join("releases")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_and_restore_recovers_original_release_after_interrupted_exchange_and_fallback() {
        let dir = temp_dir("interrupted-same-version-restore");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let releases = dir.join("releases");
        std::fs::create_dir_all(&releases).unwrap();

        let has_leftover_temps = |releases_dir: &Path| {
            std::fs::read_dir(releases_dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with(".rebuild-") || name.starts_with(".provisional-")
                })
        };

        let seed_release = |path: &Path, binary: &[u8]| {
            let _ = std::fs::remove_dir_all(path);
            std::fs::create_dir_all(path.join("static")).unwrap();
            std::fs::write(path.join("landscape-webserver"), binary).unwrap();
            std::fs::write(path.join("static/index.html"), b"idx").unwrap();
            std::fs::write(path.join("static.zip"), b"zip-bytes").unwrap();
        };

        // (A) Interrupted right after RENAME_EXCHANGE (before moving exchanged original to replaced-release).
        {
            let tx_dir = dir.join("tx-after-exchange");
            std::fs::create_dir_all(&tx_dir).unwrap();
            let live = releases.join("1.3.0");
            seed_release(&live, b"original-1.3.0-binary");

            let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
            let staged = releases.join(&staged_name);
            let nonce = uuid::Uuid::now_v7().to_string();
            seed_release(&staged, b"provisional-1.3.0-binary");
            write_file_atomic(
                &staged.join(REBUILD_STAGE_SENTINEL),
                nonce.as_bytes(),
                0o600,
            )
            .unwrap();
            write_rebuild_marker(
                &tx_dir,
                &ReleaseRebuildMarker {
                    version: "1.3.0".into(),
                    protocol: RebuildSwapProtocol::Exchange,
                    staged_name: staged_name.clone(),
                    displaced_name: None,
                    staging_nonce: nonce,
                },
                RebuildScope::Primary,
            )
            .unwrap();
            rename_exchange_in_dir(&releases, OsStr::new(&staged_name), OsStr::new("1.3.0"))
                .unwrap();
            // Simulate crash right here: live holds provisional, staged holds original, replaced-release absent.
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"provisional-1.3.0-binary"
            );
            assert!(!tx_dir.join("replaced-release").exists());

            restore_replaced_release_dir(&root, &tx_dir, "1.3.0").unwrap();
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"original-1.3.0-binary",
                "recovery after interrupted RENAME_EXCHANGE must restore original release"
            );
            assert!(!live.join(REBUILD_STAGE_SENTINEL).exists());
            assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
            assert!(!tx_dir.join("replaced-release").exists());
            assert!(!has_leftover_temps(&releases));
        }

        // (B) Interrupted right after fallback displacement (live release missing, original in .displaced).
        {
            let tx_dir = dir.join("tx-after-fallback-displace");
            std::fs::create_dir_all(&tx_dir).unwrap();
            let live = releases.join("1.3.0");
            seed_release(&live, b"original-1.3.0-fallback");

            let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
            let displaced_name = format!(".rebuild-1.3.0-{}.displaced", uuid::Uuid::now_v7());
            let staged = releases.join(&staged_name);
            let displaced = releases.join(&displaced_name);
            let nonce = uuid::Uuid::now_v7().to_string();
            seed_release(&staged, b"provisional-fallback");
            write_file_atomic(
                &staged.join(REBUILD_STAGE_SENTINEL),
                nonce.as_bytes(),
                0o600,
            )
            .unwrap();
            write_rebuild_marker(
                &tx_dir,
                &ReleaseRebuildMarker {
                    version: "1.3.0".into(),
                    protocol: RebuildSwapProtocol::Fallback,
                    staged_name,
                    displaced_name: Some(displaced_name),
                    staging_nonce: nonce,
                },
                RebuildScope::Primary,
            )
            .unwrap();
            std::fs::rename(&live, &displaced).unwrap();
            assert!(!live.exists());

            restore_replaced_release_dir(&root, &tx_dir, "1.3.0").unwrap();
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"original-1.3.0-fallback",
                "recovery after interrupted fallback displacement must restore missing live release"
            );
            assert!(!live.join(REBUILD_STAGE_SENTINEL).exists());
            assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
            assert!(!tx_dir.join("replaced-release").exists());
            assert!(!has_leftover_temps(&releases));
        }

        // (C) Interrupted right after fallback publish (live holds provisional, original in .displaced).
        {
            let tx_dir = dir.join("tx-after-fallback-publish");
            std::fs::create_dir_all(&tx_dir).unwrap();
            let live = releases.join("1.3.0");
            seed_release(&live, b"original-1.3.0-fallback-pub");

            let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
            let displaced_name = format!(".rebuild-1.3.0-{}.displaced", uuid::Uuid::now_v7());
            let staged = releases.join(&staged_name);
            let displaced = releases.join(&displaced_name);
            let nonce = uuid::Uuid::now_v7().to_string();
            seed_release(&staged, b"provisional-fallback-pub");
            write_file_atomic(
                &staged.join(REBUILD_STAGE_SENTINEL),
                nonce.as_bytes(),
                0o600,
            )
            .unwrap();
            write_rebuild_marker(
                &tx_dir,
                &ReleaseRebuildMarker {
                    version: "1.3.0".into(),
                    protocol: RebuildSwapProtocol::Fallback,
                    staged_name,
                    displaced_name: Some(displaced_name),
                    staging_nonce: nonce,
                },
                RebuildScope::Primary,
            )
            .unwrap();
            std::fs::rename(&live, &displaced).unwrap();
            std::fs::rename(&staged, &live).unwrap();

            restore_replaced_release_dir(&root, &tx_dir, "1.3.0").unwrap();
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"original-1.3.0-fallback-pub"
            );
            assert!(!live.join(REBUILD_STAGE_SENTINEL).exists());
            assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
            assert!(!has_leftover_temps(&releases));
        }

        // (D) Interrupted BEFORE RENAME_EXCHANGE (marker written, exchange never ran).
        {
            let tx_dir = dir.join("tx-before-exchange");
            std::fs::create_dir_all(&tx_dir).unwrap();
            let live = releases.join("1.3.0");
            seed_release(&live, b"original-untouched");

            let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
            let staged = releases.join(&staged_name);
            let nonce = uuid::Uuid::now_v7().to_string();
            seed_release(&staged, b"unpublished-provisional");
            write_file_atomic(
                &staged.join(REBUILD_STAGE_SENTINEL),
                nonce.as_bytes(),
                0o600,
            )
            .unwrap();
            write_rebuild_marker(
                &tx_dir,
                &ReleaseRebuildMarker {
                    version: "1.3.0".into(),
                    protocol: RebuildSwapProtocol::Exchange,
                    staged_name,
                    displaced_name: None,
                    staging_nonce: nonce,
                },
                RebuildScope::Primary,
            )
            .unwrap();

            restore_replaced_release_dir(&root, &tx_dir, "1.3.0").unwrap();
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"original-untouched"
            );
            assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
            assert!(!has_leftover_temps(&releases));
        }

        // (E) Forward rebuild retry after an interrupted RENAME_EXCHANGE must promote the
        //     exchanged original into replaced-release rather than deleting it as stale staging.
        {
            let tx_dir = dir.join("tx-retry-after-exchange");
            std::fs::create_dir_all(&tx_dir).unwrap();
            let live = releases.join("1.3.0");
            seed_release(&live, b"original-preserved-on-retry");

            let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
            let staged = releases.join(&staged_name);
            let nonce = uuid::Uuid::now_v7().to_string();
            seed_release(&staged, b"first-attempt-new");
            write_file_atomic(
                &staged.join(REBUILD_STAGE_SENTINEL),
                nonce.as_bytes(),
                0o600,
            )
            .unwrap();
            write_rebuild_marker(
                &tx_dir,
                &ReleaseRebuildMarker {
                    version: "1.3.0".into(),
                    protocol: RebuildSwapProtocol::Exchange,
                    staged_name: staged_name.clone(),
                    displaced_name: None,
                    staging_nonce: nonce,
                },
                RebuildScope::Primary,
            )
            .unwrap();
            rename_exchange_in_dir(&releases, OsStr::new(&staged_name), OsStr::new("1.3.0"))
                .unwrap();

            let retry_restore = dir.join("retry-restore-source");
            seed_release(&retry_restore, b"retry-attempt-new");
            rebuild_release_from_backup(&root, &tx_dir, "1.3.0", &retry_restore).unwrap();
            assert_eq!(
                std::fs::read(live.join("landscape-webserver")).unwrap(),
                b"retry-attempt-new"
            );
            assert_eq!(
                std::fs::read(tx_dir.join("replaced-release/landscape-webserver")).unwrap(),
                b"original-preserved-on-retry",
                "forward retry must archive the exchanged original release instead of deleting it as stale staging"
            );
            assert!(!live.join(REBUILD_STAGE_SENTINEL).exists());
            assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
            assert!(!has_leftover_temps(&releases));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebuild_release_from_backup_creates_nonexistent_install_root() {
        let dir = temp_dir("migrate-nonexistent-root");
        let missing_install_root = dir.join("fresh-migrate/new-install");
        assert!(!missing_install_root.exists());
        let root = InstallRoot {
            install_root: missing_install_root.clone(),
            canonical: missing_install_root.clone(),
        };
        let tx_dir = dir.join("tx-migrate");
        std::fs::create_dir_all(&tx_dir).unwrap();
        let restore_dir = dir.join("restore");
        std::fs::create_dir_all(restore_dir.join("static")).unwrap();
        std::fs::write(restore_dir.join("landscape-webserver"), b"migrated-binary").unwrap();
        std::fs::write(restore_dir.join("static/index.html"), b"migrated-index").unwrap();
        std::fs::write(restore_dir.join("static.zip"), b"migrated-zip").unwrap();

        rebuild_release_from_backup(&root, &tx_dir, "1.2.3", &restore_dir).unwrap();

        let rebuilt = missing_install_root.join("releases/1.2.3");
        assert_eq!(
            std::fs::read(rebuilt.join("landscape-webserver")).unwrap(),
            b"migrated-binary"
        );
        assert_eq!(
            std::fs::metadata(rebuilt.join("landscape-webserver"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(rebuilt.join("static/index.html")).unwrap(),
            b"migrated-index"
        );
        assert_eq!(
            std::fs::read(rebuilt.join("static.zip")).unwrap(),
            b"migrated-zip"
        );
        assert!(!rebuilt.join(REBUILD_STAGE_SENTINEL).exists());

        // A broken symlink at root.canonical must still be rejected fail-closed.
        let broken_root = dir.join("broken-root-link");
        std::os::unix::fs::symlink(dir.join("does-not-exist"), &broken_root).unwrap();
        let bad_root = InstallRoot {
            install_root: broken_root.clone(),
            canonical: broken_root,
        };
        assert!(matches!(
            rebuild_release_from_backup(&bad_root, &tx_dir, "1.2.3", &restore_dir),
            Err(InstallError::CorruptedTransaction(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_survives_interrupted_unpublished_staging_abort_cleanup() {
        let dir = temp_dir("interrupted-abort-cleanup");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let releases = dir.join("releases");
        let live = releases.join("1.3.0");
        std::fs::create_dir_all(live.join("static")).unwrap();
        std::fs::write(live.join("landscape-webserver"), b"original-untouched").unwrap();
        std::fs::write(live.join("static/index.html"), b"idx").unwrap();
        std::fs::write(live.join("static.zip"), b"zip-bytes").unwrap();

        let tx_dir = dir.join("tx-abort");
        std::fs::create_dir_all(&tx_dir).unwrap();
        let staged_name = format!(".rebuild-1.3.0-{}.tmp", uuid::Uuid::now_v7());
        let nonce = uuid::Uuid::now_v7().to_string();
        write_rebuild_marker(
            &tx_dir,
            &ReleaseRebuildMarker {
                version: "1.3.0".into(),
                protocol: RebuildSwapProtocol::Exchange,
                staged_name: staged_name.clone(),
                displaced_name: None,
                staging_nonce: nonce,
            },
            RebuildScope::Primary,
        )
        .unwrap();

        // Simulate crash right after `abort_unpublished_staged_dir` renamed `staged_name` to
        // `.rebuild-aborted-<uuid>.tmp` (and even began deleting files inside it, including the
        // sentinel) while `release-rebuild.json` is still on disk.
        let aborted = releases.join(format!(".rebuild-aborted-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&aborted).unwrap();
        std::fs::write(aborted.join("partial-file"), b"stale").unwrap();
        assert!(!releases.join(&staged_name).exists());
        assert!(tx_dir.join(REBUILD_MARKER_NAME).exists());

        reconcile_pending_release_rebuild(&root, &tx_dir, "1.3.0").unwrap();

        assert_eq!(
            std::fs::read(live.join("landscape-webserver")).unwrap(),
            b"original-untouched",
            "untouched original release must be preserved"
        );
        assert!(
            !tx_dir.join(REBUILD_MARKER_NAME).exists(),
            "release-rebuild.json must be cleared after abort reconciliation"
        );
        assert!(
            !aborted.exists(),
            "aborted staging directory must be swept cleanly"
        );
        assert!(!tx_dir.join("replaced-release").exists());

        // Also simulate crash AFTER deleting `release-rebuild.json` and BEFORE `remove_dir_all`
        // on `.rebuild-aborted-*`: reconciliation with no marker must sweep the orphan immediately.
        let markerless_aborted =
            releases.join(format!(".rebuild-aborted-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&markerless_aborted).unwrap();
        std::fs::write(markerless_aborted.join("orphan"), b"stale").unwrap();
        assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());

        reconcile_pending_release_rebuild(&root, &tx_dir, "1.3.0").unwrap();
        assert!(
            !markerless_aborted.exists(),
            "markerless orphan .rebuild-aborted-* must be swept immediately on reconciliation"
        );
        assert_eq!(
            std::fs::read(live.join("landscape-webserver")).unwrap(),
            b"original-untouched"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reclaims_unreferenced_staging_dirs_before_allocation_while_preserving_other_scope_marker() {
        let dir = temp_dir("reclaim-orphan-staging-preserve-other-scope");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let releases = dir.join("releases");
        let live = releases.join("1.2.3");
        std::fs::create_dir_all(live.join("static")).unwrap();
        std::fs::write(live.join("landscape-webserver"), b"original-1.2.3").unwrap();
        std::fs::write(live.join("static/index.html"), b"idx").unwrap();
        std::fs::write(live.join("static.zip"), b"zip").unwrap();

        let tx_dir = dir.join("tx-staging-reclaim");
        std::fs::create_dir_all(&tx_dir).unwrap();

        // Active Primary marker referencing a staging directory (must be strictly preserved).
        let primary_staged_name = format!(".rebuild-1.2.3-{}.tmp", uuid::Uuid::now_v7());
        let primary_staged = releases.join(&primary_staged_name);
        std::fs::create_dir_all(&primary_staged).unwrap();
        std::fs::write(primary_staged.join("keep"), b"primary-active").unwrap();
        write_rebuild_marker(
            &tx_dir,
            &ReleaseRebuildMarker {
                version: "1.2.3".into(),
                protocol: RebuildSwapProtocol::Exchange,
                staged_name: primary_staged_name,
                displaced_name: None,
                staging_nonce: uuid::Uuid::now_v7().to_string(),
            },
            RebuildScope::Primary,
        )
        .unwrap();

        // Markerless orphan `.rebuild-<version>-*.tmp` (simulating crash after staging before
        // `write_rebuild_marker`) plus an orphan `.rebuild-aborted-*.tmp`.
        let orphan_staged = releases.join(format!(".rebuild-1.2.3-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&orphan_staged).unwrap();
        std::fs::write(orphan_staged.join("big-staged-file"), b"orphan-staging").unwrap();
        let orphan_aborted =
            releases.join(format!(".rebuild-aborted-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&orphan_aborted).unwrap();
        std::fs::write(orphan_aborted.join("stale"), b"orphan-aborted").unwrap();

        // Unrelated files, symlinks, non-UUID directories, and multibyte filenames in `releases/`
        // (including a restore source like `releases/.rebuild-source.tmp` or a regular file with a
        // generated-looking name) must NEVER be deleted by the sweep.
        let unrelated_backup_file = releases.join(".rebuild-source.tmp");
        std::fs::write(&unrelated_backup_file, b"restore-source-lkb").unwrap();
        let uuid_named_regular_file =
            releases.join(format!(".rebuild-1.2.3-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::write(&uuid_named_regular_file, b"regular-file-not-dir").unwrap();
        let outside_symlink_target = dir.join("outside-symlink-target");
        std::fs::create_dir_all(&outside_symlink_target).unwrap();
        let symlink_matching_name =
            releases.join(format!(".rebuild-aborted-{}.tmp", uuid::Uuid::now_v7()));
        std::os::unix::fs::symlink(&outside_symlink_target, &symlink_matching_name).unwrap();
        let unrelated_dir = releases.join(".rebuild-custom.tmp");
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        std::fs::write(unrelated_dir.join("note"), b"keep-dir").unwrap();
        let non_ascii_file = releases.join(".rebuild-中文备份.tmp");
        std::fs::write(&non_ascii_file, b"utf8-keep").unwrap();

        // Early reconciliation in the OTHER scope (RestoreProtectionRollback, which has no marker)
        // must immediately reclaim the unreferenced orphans while preserving Primary's staged dir
        // and all unrelated entries.
        reconcile_pending_release_rebuild_in_scope(
            &root,
            &tx_dir,
            "1.2.3",
            RebuildScope::RestoreProtectionRollback,
        )
        .unwrap();
        assert!(
            !orphan_staged.exists(),
            "unreferenced .rebuild-<version>-*.tmp must be reclaimed before no-marker early return"
        );
        assert!(
            !orphan_aborted.exists(),
            "unreferenced .rebuild-aborted-*.tmp must be reclaimed before no-marker early return"
        );
        assert_eq!(
            std::fs::read(primary_staged.join("keep")).unwrap(),
            b"primary-active",
            "path referenced by the other scope's active marker must be strictly preserved"
        );
        assert_eq!(
            std::fs::read(&unrelated_backup_file).unwrap(),
            b"restore-source-lkb"
        );
        assert_eq!(
            std::fs::read(&uuid_named_regular_file).unwrap(),
            b"regular-file-not-dir"
        );
        assert!(
            std::fs::symlink_metadata(&symlink_matching_name)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(unrelated_dir.join("note")).unwrap(),
            b"keep-dir"
        );
        assert_eq!(std::fs::read(&non_ascii_file).unwrap(), b"utf8-keep");

        // Also verify pre-allocation reclamation inside `rebuild_release_from_backup_in_scope`
        // when a fresh unreferenced staging dir exists alongside an active Primary marker.
        let orphan_before_alloc =
            releases.join(format!(".rebuild-1.2.3-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&orphan_before_alloc).unwrap();
        std::fs::write(orphan_before_alloc.join("partial"), b"stale").unwrap();

        let restore_dir = dir.join("restore");
        std::fs::create_dir_all(restore_dir.join("static")).unwrap();
        std::fs::write(restore_dir.join("landscape-webserver"), b"rebuilt-1.2.3").unwrap();
        std::fs::write(restore_dir.join("static/index.html"), b"rebuilt-idx").unwrap();
        std::fs::write(restore_dir.join("static.zip"), b"rebuilt-zip").unwrap();

        rebuild_release_from_backup_in_scope(
            &root,
            &tx_dir,
            "1.2.3",
            &restore_dir,
            RebuildScope::RestoreProtectionRollback,
        )
        .unwrap();
        assert!(!orphan_before_alloc.exists());
        assert_eq!(
            std::fs::read(live.join("landscape-webserver")).unwrap(),
            b"rebuilt-1.2.3"
        );
        assert_eq!(
            std::fs::read(primary_staged.join("keep")).unwrap(),
            b"primary-active",
            "rebuild in rollback scope must preserve path referenced by Primary's active marker"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_replaced_release_dir_sweeps_orphan_provisional_dir_when_replaced_absent() {
        let dir = temp_dir("orphan-provisional-when-replaced-absent");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let releases = dir.join("releases");
        let live = releases.join("1.3.0");
        std::fs::create_dir_all(live.join("static")).unwrap();
        std::fs::write(live.join("landscape-webserver"), b"restored-original").unwrap();
        std::fs::write(live.join("static/index.html"), b"idx").unwrap();
        std::fs::write(live.join("static.zip"), b"zip").unwrap();

        let tx_dir = dir.join("tx-provisional-orphan");
        std::fs::create_dir_all(&tx_dir).unwrap();
        assert!(!tx_dir.join(REPLACED_RELEASE_DIR_NAME).exists());
        assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());

        // Simulate crash AFTER `replaced-release` was moved back to `releases/1.3.0` and BEFORE
        // deleting `.provisional-1.3.0-*.tmp` (plus a leftover cross-fs `.restore-1.3.0-*.tmp`).
        let orphan_provisional =
            releases.join(format!(".provisional-1.3.0-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&orphan_provisional).unwrap();
        std::fs::write(
            orphan_provisional.join("landscape-webserver"),
            b"provisional",
        )
        .unwrap();
        let orphan_restore = releases.join(format!(".restore-1.3.0-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&orphan_restore).unwrap();
        std::fs::write(orphan_restore.join("partial"), b"stale").unwrap();

        // Unrelated files, symlinks, and non-UUID directories must be preserved untouched.
        let unrelated_file = releases.join(".provisional-1.3.0-source.tmp");
        std::fs::write(&unrelated_file, b"keep-file").unwrap();
        let uuid_named_file =
            releases.join(format!(".provisional-1.3.0-{}.tmp", uuid::Uuid::now_v7()));
        std::fs::write(&uuid_named_file, b"regular-file").unwrap();
        let outside_dir = dir.join("outside-restore-target");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let restore_symlink = releases.join(format!(".restore-1.3.0-{}.tmp", uuid::Uuid::now_v7()));
        std::os::unix::fs::symlink(&outside_dir, &restore_symlink).unwrap();
        let unrelated_provisional_dir = releases.join(".provisional-1.3.0-manual.tmp");
        std::fs::create_dir_all(&unrelated_provisional_dir).unwrap();
        std::fs::write(unrelated_provisional_dir.join("note"), b"keep-manual").unwrap();
        let unrelated_restore_dir = releases.join(".restore-1.3.0-custom.tmp");
        std::fs::create_dir_all(&unrelated_restore_dir).unwrap();
        std::fs::write(unrelated_restore_dir.join("note"), b"keep-custom").unwrap();

        restore_replaced_release_dir(&root, &tx_dir, "1.3.0").unwrap();

        assert!(
            !orphan_provisional.exists(),
            "orphan .provisional-<version>-*.tmp must be removed even when replaced-release is already absent"
        );
        assert!(
            !orphan_restore.exists(),
            "orphan .restore-<version>-*.tmp must be removed even when replaced-release is already absent"
        );
        assert_eq!(std::fs::read(&unrelated_file).unwrap(), b"keep-file");
        assert_eq!(std::fs::read(&uuid_named_file).unwrap(), b"regular-file");
        assert!(
            std::fs::symlink_metadata(&restore_symlink)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(unrelated_provisional_dir.join("note")).unwrap(),
            b"keep-manual"
        );
        assert_eq!(
            std::fs::read(unrelated_restore_dir.join("note")).unwrap(),
            b"keep-custom"
        );
        assert_eq!(
            std::fs::read(live.join("landscape-webserver")).unwrap(),
            b"restored-original"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebuild_release_from_backup_rejects_non_directory_target_without_mutating() {
        let dir = temp_dir("reject-non-dir-release-target");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir.clone(),
        };
        let releases = dir.join("releases");
        std::fs::create_dir_all(&releases).unwrap();
        let tx_dir = dir.join("tx-non-dir");
        std::fs::create_dir_all(&tx_dir).unwrap();
        let restore_dir = dir.join("restore");
        std::fs::create_dir_all(restore_dir.join("static")).unwrap();
        std::fs::write(restore_dir.join("landscape-webserver"), b"new-binary").unwrap();
        std::fs::write(restore_dir.join("static/index.html"), b"new-index").unwrap();
        std::fs::write(restore_dir.join("static.zip"), b"new-zip").unwrap();

        let has_rebuild_temp = |releases_dir: &Path| {
            std::fs::read_dir(releases_dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(".rebuild-"))
        };

        // (a) Regular file at `releases/2.0.0`
        let target = releases.join("2.0.0");
        std::fs::write(&target, b"stray-regular-file").unwrap();
        assert!(matches!(
            validate_release_target_dir(&root, "2.0.0"),
            Err(InstallError::Preflight(_))
        ));
        assert!(matches!(
            rebuild_release_from_backup(&root, &tx_dir, "2.0.0", &restore_dir),
            Err(InstallError::Preflight(_))
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"stray-regular-file");
        assert!(!tx_dir.join(REPLACED_RELEASE_DIR_NAME).exists());
        assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
        assert!(!has_rebuild_temp(&releases));

        // (b) Symlink (even to an existing directory) at `releases/2.0.0`
        std::fs::remove_file(&target).unwrap();
        let external = dir.join("external-target");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(external.join("keep"), b"untouched").unwrap();
        std::os::unix::fs::symlink(&external, &target).unwrap();
        assert!(matches!(
            validate_release_target_dir(&root, "2.0.0"),
            Err(InstallError::Preflight(_))
        ));
        assert!(matches!(
            rebuild_release_from_backup(&root, &tx_dir, "2.0.0", &restore_dir),
            Err(InstallError::Preflight(_))
        ));
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(external.join("keep")).unwrap(), b"untouched");
        assert!(!tx_dir.join(REPLACED_RELEASE_DIR_NAME).exists());
        assert!(!tx_dir.join(REBUILD_MARKER_NAME).exists());
        assert!(!has_rebuild_temp(&releases));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn managed_rollback_rebuilds_when_static_zip_is_empty() {
        let mut fixture = RollbackFixture::new("empty-static-zip");
        let manager = MemoryService::new(&fixture.dir, true, true);
        let binary_bytes = b"rebuilt-1.2.3-binary";
        let backup_ref = fixture.create_lkb(
            "empty-zip",
            &semver::Version::new(1, 2, 3),
            binary_bytes,
            "version = \"1.2.3\"\n",
        );
        fixture.snapshot.assets.webserver.sha256 = hex(&Sha256::digest(binary_bytes));
        fixture.snapshot.assets.webserver.size = binary_bytes.len() as u64;

        // Truncate static.zip to 0 bytes; managed rollback must treat it as damaged and rebuild.
        let release_dir = fixture.dir.join("releases/1.2.3");
        std::fs::write(release_dir.join("static.zip"), b"").unwrap();
        assert!(
            !has_intact_static_release(&release_dir),
            "empty static.zip must not count as intact"
        );

        let mut tx = TransactionFile::new_switch(
            &fixture.root,
            &semver::Version::new(1, 2, 3),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::workspace::select(&mut tx);
        tx.backup = Some(backup_ref);
        tx.systemd_before = Some(fixture.service_before(true, true));
        super::super::transaction::begin(&fixture.root, &tx).unwrap();

        rollback_switch(
            &fixture.root,
            &tx,
            &fixture.snapshot,
            &manager,
            &fast_health(),
        )
        .await
        .unwrap();

        let (disk_static_sha, disk_static_size) =
            hash_file(&release_dir.join("static.zip")).unwrap();
        assert!(disk_static_size > 0, "rebuilt static.zip must be non-empty");
        let restored = state::load_state(&fixture.root).unwrap().unwrap();
        assert_eq!(restored.assets.static_archive.sha256, disk_static_sha);
        assert_eq!(restored.assets.static_archive.size, disk_static_size);
        assert_eq!(
            std::fs::read(release_dir.join("static/index.html")).unwrap(),
            b"lkb-static-index"
        );
    }

    #[tokio::test]
    async fn rollback_accepts_in_root_releases_symlink_and_rejects_out_of_root_before_moving_data()
    {
        // (a) Supported in-root `releases -> real-releases` symlink completes full rebuild cleanly.
        {
            let mut fixture = RollbackFixture::new("in-root-releases-symlink");
            let manager = MemoryService::new(&fixture.dir, true, true);
            let binary_bytes = b"rebuilt-in-root-symlink";
            let backup_ref = fixture.create_lkb(
                "in-root",
                &semver::Version::new(1, 2, 3),
                binary_bytes,
                "version = \"1.2.3\"\n",
            );
            fixture.snapshot.assets.webserver.sha256 = hex(&Sha256::digest(binary_bytes));
            fixture.snapshot.assets.webserver.size = binary_bytes.len() as u64;

            std::fs::rename(
                fixture.dir.join("releases"),
                fixture.dir.join("real-releases"),
            )
            .unwrap();
            std::os::unix::fs::symlink("real-releases", fixture.dir.join("releases")).unwrap();
            std::fs::remove_dir_all(fixture.dir.join("real-releases/1.2.3")).unwrap();

            let mut tx = TransactionFile::new_switch(
                &fixture.root,
                &semver::Version::new(1, 2, 3),
                &semver::Version::new(2, 0, 0),
            )
            .unwrap();
            tx.schema_version = 8;
            super::super::transaction::workspace::select(&mut tx);
            tx.backup = Some(backup_ref);
            tx.systemd_before = Some(fixture.service_before(true, true));
            super::super::transaction::begin(&fixture.root, &tx).unwrap();

            rollback_switch(
                &fixture.root,
                &tx,
                &fixture.snapshot,
                &manager,
                &fast_health(),
            )
            .await
            .unwrap();

            let rebuilt = fixture.dir.join("real-releases/1.2.3");
            assert_eq!(
                std::fs::read(rebuilt.join("landscape-webserver")).unwrap(),
                binary_bytes
            );
            assert_eq!(
                std::fs::read(rebuilt.join("static/index.html")).unwrap(),
                b"lkb-static-index"
            );
            assert!(rebuilt.join("static.zip").metadata().unwrap().len() > 0);
            let restored = state::load_state(&fixture.root).unwrap().unwrap();
            assert_eq!(restored.active_version, "1.2.3");
        }

        // (b) Out-of-root `releases` symlink fails BEFORE stopping service or moving live `data`
        //     for both managed and legacy (no install_workspace) transactions.
        for managed in [true, false] {
            let fixture = RollbackFixture::new(if managed {
                "out-of-root-releases-managed"
            } else {
                "out-of-root-releases-legacy"
            });
            let manager = MemoryService::new(&fixture.dir, true, true);
            let backup_ref = fixture.create_lkb(
                "out-of-root",
                &semver::Version::new(1, 2, 3),
                b"binary-1.2.3",
                "version = \"1.2.3\"\n",
            );

            let outside_root = temp_dir("outside-releases-target");
            std::fs::create_dir_all(outside_root.join("1.2.3")).unwrap();
            std::fs::remove_dir_all(fixture.dir.join("releases")).unwrap();
            std::os::unix::fs::symlink(&outside_root, fixture.dir.join("releases")).unwrap();

            let mut tx = TransactionFile::new_switch(
                &fixture.root,
                &semver::Version::new(1, 2, 3),
                &semver::Version::new(2, 0, 0),
            )
            .unwrap();
            if managed {
                tx.schema_version = 8;
                super::super::transaction::workspace::select(&mut tx);
            } else {
                tx.schema_version = 6;
            }
            tx.backup = Some(backup_ref);
            tx.systemd_before = Some(fixture.service_before(true, true));
            super::super::transaction::begin(&fixture.root, &tx).unwrap();

            let err = rollback_switch(
                &fixture.root,
                &tx,
                &fixture.snapshot,
                &manager,
                &fast_health(),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, InstallError::CorruptedTransaction(_)),
                "out-of-root releases symlink must fail with CorruptedTransaction (managed={managed}), got {err:?}"
            );
            assert!(
                manager.calls.lock().unwrap().is_empty(),
                "must fail before stopping the service (managed={managed})"
            );
            assert_eq!(
                std::fs::read(fixture.dir.join("data/live-marker")).unwrap(),
                b"keep-live-data",
                "live data must remain untouched when releases escapes install root (managed={managed})"
            );
            assert!(
                !fixture
                    .territory
                    .join("transactions")
                    .join(&tx.transaction_id)
                    .join("failed-data")
                    .exists()
            );
            let _ = std::fs::remove_dir_all(&outside_root);
        }
    }

    #[test]
    fn write_file_atomic_uses_exclusive_unique_temp_enforces_mode_and_cleans_up_on_error() {
        let dir = temp_dir("atomic-write");
        let target = dir.join("landscape-webserver");

        // Pre-plant a predictable `<target>.tmp.<pid>` symlink to verify it is never followed.
        let outside = dir.join("outside-secret");
        std::fs::write(&outside, b"untouched").unwrap();
        let predictable = target.with_extension(format!("tmp.{}", std::process::id()));
        std::os::unix::fs::symlink(&outside, &predictable).unwrap();

        write_file_atomic(&target, b"binary-bytes", 0o755).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"binary-bytes");
        assert_eq!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");

        let config = dir.join("landscape_init.toml");
        write_file_atomic(&config, b"secret = true\n", 0o600).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Parentless / nameless paths must be rejected cleanly.
        assert!(matches!(
            write_file_atomic(Path::new("/"), b"x", 0o600),
            Err(InstallError::Io(err)) if err.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert!(matches!(
            write_file_atomic(Path::new("bare"), b"x", 0o600),
            Err(InstallError::Io(err)) if err.kind() == std::io::ErrorKind::InvalidInput
        ));

        // Failing rename over a non-empty directory must clean up the temporary file.
        let occupied = dir.join("occupied-dir");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("child"), b"keep").unwrap();
        assert!(write_file_atomic(&occupied, b"overwrite", 0o600).is_err());
        let leftover_temps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "failed atomic write left temporary files behind: {leftover_temps:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
