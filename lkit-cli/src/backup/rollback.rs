use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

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
    _root: &InstallRoot,
    transaction_id: &str,
) -> Result<InstallState, InstallError> {
    let path = layout::territory_backups_dir()
        .join(transaction_id)
        .join(STATE_SNAPSHOT_NAME);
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
    Ok(state)
}

/// `.lkb` 配置级回滚(规格 `.lkb` 回滚流程):
/// 1. 标记 `rolling_back`(必要时撤销旧启动放行凭据);2. 停止失败版本;
///    3. 校验 `.lkb` 引用(普通文件、SHA-256、`backup_id`、版本、架构)并解包;
///    4. `data` 移入事务工作目录 `failed-data` 并创建新空 `data`;
///    5. 恢复或用备份重建 `releases/<from_version>`(已存在残缺目录先移入 `replaced-release`);
///    6. 恢复 `geo_tmp` 与导出的初始化配置;7. 原子恢复 `current`;
///    8. 恢复服务注册与启用状态,事务前服务活跃时启动并做完整健康检查;
///    9. 重新提交旧版本状态并标记 `rolled_back`。
///
/// 兼容事务任一步失败时标记 `failed`,daemon 托管事务保留 `rolling_back`。
pub(crate) async fn rollback_switch<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    systemd: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let asset_repair = transaction.schema_version == 7
        && transaction.operation == super::transaction::Operation::Repair;
    let native_switch = transaction.schema_version == 8
        && transaction.operation == super::transaction::Operation::Switch;
    let managed = asset_repair || native_switch || transaction.is_native_restore();
    let result = rollback_switch_inner(root, transaction, snapshot, systemd, health, managed).await;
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
) -> Result<(), InstallError> {
    let tx_dir = layout::territory_transactions_dir().join(&transaction.transaction_id);
    validate_existing_tx_dir(&tx_dir)?;
    if transaction.restore_confirmation.is_some() {
        revoke_restored_start(&tx_dir)?;
    }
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

    let from_version = transaction.from_version.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction("switch transaction is missing from_version".into())
    })?;
    let backup_ref = transaction.backup.as_ref().ok_or_else(|| {
        InstallError::CorruptedTransaction(
            "switch transaction is missing its .lkb backup reference".into(),
        )
    })?;
    let before = if is_systemd && managed {
        Some(transaction.systemd_before.as_ref().ok_or_else(|| {
            InstallError::CorruptedTransaction("missing repair service snapshot".into())
        })?)
    } else {
        None
    };

    ensure_tx_dir(&tx_dir)?;
    let restore_dir = tx_dir.join("restore");
    let metadata = verify_and_extract_rollback_lkb(
        backup_ref,
        from_version,
        snapshot.assets.webserver.architecture,
        &restore_dir,
    )?;

    move_data_aside(&root.canonical.join("data"), &workspace.join("failed-data"))?;
    let data = root.canonical.join("data");

    let from_release = root.canonical.join("releases").join(from_version);
    if managed && has_intact_static_release(&from_release) {
        // Durable operations preserve an intact previous static directory and its archive
        // bytes, atomically replacing only the webserver binary; when the release or its
        // static assets are missing or non-regular, rebuild the full release from the .lkb.
        let binary =
            std::fs::read(restore_dir.join("landscape-webserver")).map_err(InstallError::Io)?;
        write_file_atomic(&from_release.join("landscape-webserver"), &binary, 0o755)?;
    } else {
        rebuild_release_from_backup(root, &workspace, from_version, &restore_dir)?;
    }
    let geo_tmp_source = restore_dir.join("geo_tmp");
    if geo_tmp_source.is_dir() {
        copy_tree(&geo_tmp_source, &data.join("geo_tmp"))?;
    }
    let init_config =
        std::fs::read(restore_dir.join("landscape_init.toml")).map_err(InstallError::Io)?;
    write_file_atomic(&data.join("landscape_init.toml"), &init_config, 0o600)?;

    restore_current(root, &format!("releases/{from_version}"))?;

    let mut state = if managed {
        snapshot.clone()
    } else {
        build_restored_state(root, transaction, snapshot, &metadata, &restore_dir)?
    };
    if is_systemd {
        let unit_origin = root
            .canonical
            .join("service")
            .join(systemd.service_name(ManagedService::LandscapeRouter));
        let was_active = if let Some(before) = before {
            if let Some(backup) = &transaction.resolv_conf_backup {
                resolv::restore(systemd.resolv_conf(), &layout::territory_relative(backup))?;
            }
            systemd.restore_registration(ManagedService::LandscapeRouter, before, &unit_origin)?;
            if before.active {
                crate::workflows::restore::confirmation::permit_restored_start(transaction)?;
                systemd.start(ManagedService::LandscapeRouter)?;
            }
            before.active
        } else {
            systemd.register(ManagedService::LandscapeRouter, &unit_origin)?;
            systemd.enable(ManagedService::LandscapeRouter)?;
            crate::workflows::restore::confirmation::permit_restored_start(transaction)?;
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
        state.service.enabled = before.enabled_now()?;
    }
    super::state::write_state(root, &state)?;
    super::transaction::mark_phase(root, transaction, Phase::RolledBack)?;
    Ok(())
}

fn validate_existing_tx_dir(tx_dir: &Path) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(tx_dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "transaction directory {} is not a real directory",
            tx_dir.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn ensure_tx_dir(tx_dir: &Path) -> Result<(), InstallError> {
    use std::os::unix::fs::DirBuilderExt;

    match std::fs::symlink_metadata(tx_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if (meta.permissions().mode() & 0o777) != 0o700 {
                std::fs::set_permissions(tx_dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(InstallError::Io)?;
            }
            return Ok(());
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
    if let Some(parent) = tx_dir.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(InstallError::Io)?;
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(tx_dir)
        .map_err(InstallError::Io)?;
    std::fs::set_permissions(tx_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(InstallError::Io)?;
    if let Some(parent) = tx_dir.parent() {
        let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

fn revoke_restored_start(tx_dir: &Path) -> Result<(), InstallError> {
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
        Ok(()) => std::fs::File::open(tx_dir)
            .and_then(|directory| directory.sync_all())
            .map_err(InstallError::Io),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn has_intact_static_release(release_dir: &Path) -> bool {
    let static_dir = release_dir.join(super::pipeline::STATIC_DIR);
    is_real_dir(release_dir)
        && is_real_dir(&static_dir)
        && is_real_file(&static_dir.join("index.html"))
        && is_real_file(&release_dir.join("static.zip"))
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
    super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let native_switch = matches!(transaction.schema_version, 8 | 9 | 14);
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
    restore_current(root, previous_current)?;

    if is_systemd && was_active {
        crate::workflows::restore::confirmation::permit_restored_start(transaction)?;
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

pub(crate) fn rebuild_release_from_backup(
    root: &InstallRoot,
    tx_dir: &Path,
    from_version: &str,
    restore_dir: &Path,
) -> Result<(), InstallError> {
    let releases = root.canonical.join("releases");
    std::fs::create_dir_all(&releases).map_err(InstallError::Io)?;
    let from_rel = releases.join(from_version);
    let replaced = tx_dir.join("replaced-release");
    let staged = releases.join(format!(
        ".rebuild-{from_version}-{}.tmp",
        uuid::Uuid::now_v7()
    ));

    let stage_result = (|| -> Result<(), InstallError> {
        std::fs::create_dir_all(&staged).map_err(InstallError::Io)?;
        let binary = restore_dir.join("landscape-webserver");
        if !binary.is_file() {
            return Err(InstallError::InvalidBackup(
                "backup is missing landscape-webserver".into(),
            ));
        }
        std::fs::copy(&binary, staged.join(super::pipeline::WEBSERVER_BINARY))
            .map_err(InstallError::Io)?;
        std::fs::set_permissions(
            staged.join(super::pipeline::WEBSERVER_BINARY),
            std::fs::Permissions::from_mode(0o755),
        )
        .map_err(InstallError::Io)?;
        let static_source = restore_dir.join(super::pipeline::STATIC_DIR);
        if !static_source.is_dir() {
            return Err(InstallError::InvalidBackup(
                "backup is missing the static directory".into(),
            ));
        }
        copy_tree(&static_source, &staged.join(super::pipeline::STATIC_DIR))?;
        let static_archive = restore_dir.join("static.zip");
        if !static_archive.is_file() {
            return Err(InstallError::InvalidBackup(
                "backup is missing static.zip".into(),
            ));
        }
        std::fs::copy(&static_archive, staged.join("static.zip")).map_err(InstallError::Io)?;
        Ok(())
    })();
    if let Err(error) = stage_result {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(error);
    }

    if let Ok(meta) = std::fs::symlink_metadata(&from_rel) {
        if std::fs::symlink_metadata(&replaced).is_err() {
            if let Some(parent) = replaced.parent() {
                std::fs::create_dir_all(parent).map_err(InstallError::Io)?;
            }
            if let Err(error) = std::fs::rename(&from_rel, &replaced) {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(InstallError::Io(error));
            }
        } else {
            let remove_result = if meta.file_type().is_dir() {
                std::fs::remove_dir_all(&from_rel)
            } else {
                std::fs::remove_file(&from_rel)
            };
            if let Err(error) = remove_result {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(InstallError::Io(error));
            }
        }
    }
    if let Err(error) = std::fs::rename(&staged, &from_rel) {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(InstallError::Io(error));
    }
    let _ = std::fs::File::open(&releases).and_then(|dir| dir.sync_all());
    Ok(())
}

fn build_restored_state(
    root: &InstallRoot,
    transaction: &TransactionFile,
    snapshot: &InstallState,
    metadata: &BackupMetadata,
    restore_dir: &Path,
) -> Result<InstallState, InstallError> {
    let from_version = transaction.from_version.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction("switch transaction is missing from_version".into())
    })?;
    let binary = restore_dir.join("landscape-webserver");
    let (webserver_sha256, webserver_size) = hash_file(&binary)?;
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
            },
            static_archive: snapshot.assets.static_archive.clone(),
        },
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
    std::fs::File::open(&root.canonical)
        .and_then(|directory| directory.sync_all())
        .map_err(InstallError::Io)?;
    Ok(())
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), InstallError> {
    copy_tree_into(source, target)
}

/// 将 `source` 目录内容完整复制到 `target`。只允许普通文件与目录,
/// 遇到符号链接、设备、FIFO 或 socket 时失败。失败时 `target` 可能不完整。
pub(crate) fn copy_tree_into(source: &Path, target: &Path) -> Result<(), InstallError> {
    std::fs::create_dir_all(target).map_err(InstallError::Io)?;
    for entry in std::fs::read_dir(source).map_err(InstallError::Io)? {
        let entry = entry.map_err(InstallError::Io)?;
        let file_type = entry.file_type().map_err(InstallError::Io)?;
        let target_path = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target_path)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target_path).map_err(InstallError::Io)?;
        } else {
            return Err(InstallError::InvalidBackup(format!(
                "backup contains an unsupported entry {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    file.write_all(bytes).map_err(InstallError::Io)?;
    file.sync_all().map_err(InstallError::Io)?;
    std::fs::rename(&tmp, path).map_err(InstallError::Io)?;
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    write_file_atomic(path, bytes, mode)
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
        let root =
            std::env::temp_dir().join(format!("lkit-rollback-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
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
                },
                static_archive: state::ArchiveAsset {
                    sha256: "a".repeat(64),
                    size: 1,
                },
            },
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
                    },
                    static_archive: state::ArchiveAsset {
                        sha256: "a".repeat(64),
                        size: 25,
                    },
                },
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
                "live data must not be moved aside or wiped when .lkb verification fails"
            );
            assert!(
                !workspace.join("failed-data").exists(),
                "failed-data must not be created when .lkb verification fails"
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
}
