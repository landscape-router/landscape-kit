mod native;
use crate::deployment::transaction::Protocol;
use chrono::Utc;
pub(crate) use native::run_operation;

#[cfg(test)]
use super::artifacts::WEBSERVER_BINARY;
use super::artifacts::hash_str;
use super::health::{DocsProbe, HealthOptions, StartupOptions};
use super::manager::{ManagedService, ServiceManager};
use super::pipeline;
use super::plan::InstallError;
use super::restore::{restore_previous_data, write_file_atomic};
use super::rollback;
use super::root::InstallRoot;
use super::state::{self, InitStatus, InitializationState, InstallState, ServiceState};
use super::transaction::{Phase, TransactionFile};
use crate::backup::snapshot::{self, Purpose};
use crate::deployment::layout;
use crate::deployment::runtime::InstallRuntime;
use crate::interaction::credentials::Credentials;
use crate::network::config::NetworkPlan;

/// reinit 运行参数。
pub(crate) struct ReinitArgs {
    /// 允许在保护备份无法创建时继续,不产生可移植的当前配置快照。
    pub allow_no_backup: bool,
    /// 非交互模式必须显式 `--yes`,否则返回参数错误。
    pub yes: bool,
    /// 交互控制台已确认破坏性计划,跳过 `/dev/tty` 二次确认。
    pub console_confirmed: bool,
}

/// reinit 运行参数(测试可注入)。
pub(crate) struct ReinitOptions<'a, P: DocsProbe> {
    pub export_base_url: String,
    pub token: &'a dyn Fn() -> Result<String, InstallError>,
    pub confirm: &'a dyn Fn(&str) -> Result<bool, InstallError>,
    pub health: &'a HealthOptions<P>,
}

#[derive(Debug)]
pub(crate) enum ReinitOutcome {
    Committed {
        version: semver::Version,
        backup_id: Option<String>,
        pending_network_address: Option<std::net::Ipv4Addr>,
    },
    RolledBack {
        version: semver::Version,
    },
    RollbackFailed {
        version: semver::Version,
        reason: String,
    },
}

/// 重新初始化已安装的 Landscape:同版本配置重建,不改变版本关系与 release 资产。
///
/// 流程:确认破坏性计划 → 创建保护 `.lkb` → 停止服务 → 旧 `data/` 移入事务目录 →
/// 新建空 `data/` 并写入新 `landscape_init.toml`(版本固定为当前活动版本,凭据为新
/// 输入,网络为新计划)→ 协调 `br_lan` 与所选 LAN 地址 → 启动并通过健康检查 →
/// 一律进入网络确认窗口。失败回滚优先使用事务目录中的旧 data 现场。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reinit_installation<P: DocsProbe>(
    root: &InstallRoot,
    state: &InstallState,
    manager: &dyn ServiceManager,
    credentials: &Credentials,
    network: &NetworkPlan,
    args: &ReinitArgs,
    options: &ReinitOptions<'_, P>,
    runtime: &InstallRuntime,
) -> Result<ReinitOutcome, InstallError> {
    let version =
        lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
            InstallError::CorruptedState(format!("invalid active version: {error}"))
        })?;

    let definition =
        std::fs::read_to_string(root.canonical.join("service/landscape-router.service"))
            .map_err(InstallError::Io)?;
    if runtime.test_runtime_path.is_none()
        && (!crate::service::manager::has_startup_check(manager.kind(), &definition)
            || !manager.router_startup_protected(
                &root.canonical.join("service/landscape-router.service"),
            )?)
    {
        return Err(InstallError::Preflight("Landscape service definition lacks the recovery startup check; run `lkit repair service` before reinit".into()));
    }
    // 确认与建事务前先校验 data 布局，避免符号链接 data 把未触碰的安装卡死在 Preparing。
    validate_data_dir_preflight(root)?;
    let scoped = crate::network::interfaces::inherited(root, network)?;
    // 确认先于事务创建:拒绝或缺少 `--yes` 时不创建事务、不写任何文件。
    confirm_reinit(options.confirm, args, state, network)?;

    let mut transaction = super::transaction::TransactionFile::new_reinit(root, &version)?;
    crate::deployment::transaction::workspace::select(&mut transaction);
    if super::operation_control::active() {
        transaction.select_protocol(Protocol::Reinit);
        super::operation_control::associate(&transaction)?;
    }
    super::transaction::begin(root, &transaction)?;
    rollback::write_state_snapshot(root, &transaction.transaction_id, state)?;
    let tx_dir = layout::territory_transactions_dir().join(&transaction.transaction_id);

    match snapshot::create(
        root,
        state,
        &options.export_base_url,
        options.token,
        &crate::tr!(crate::keys::BACKUP_AUTO_REMARK_REINIT),
        Purpose::Protection {
            manager,
            expected_sha256: None,
        },
    )
    .await
    {
        Ok(reference) => transaction.backup = Some(reference),
        Err(error) if args.allow_no_backup => {
            transaction.no_backup = true;
            eprintln!(
                "install: {}",
                crate::tr!(
                    crate::keys::REINIT_WARNING_NO_PROTECTION_BACKUP,
                    error = error
                )
            );
        }
        Err(error) => {
            let _ = super::transaction::mark_phase(root, &transaction, Phase::Failed);
            return Err(error);
        }
    }
    super::transaction::persist(root, &transaction)?;

    let init_config = match build_reinit_config(root, &version, credentials, network).await {
        Ok(config) => config,
        Err(error) => {
            super::transaction::mark_phase(root, &transaction, Phase::Failed)?;
            return Err(error);
        }
    };
    let unit_sha = {
        transaction.systemd_before = Some(pipeline::capture_before(
            manager,
            ManagedService::LandscapeRouter,
        )?);
        let backup_dir = layout::territory_backups_dir()
            .join(&transaction.transaction_id)
            .join("host/resolv.conf");
        let _ = super::resolv::backup(manager.resolv_conf(), &backup_dir)?;
        transaction.resolv_conf_backup = Some(format!(
            "backups/{}/host/resolv.conf",
            transaction.transaction_id
        ));
        super::transaction::persist(root, &transaction)?;
        hash_str(&definition)
    };

    prepare_data_recovery(root, &transaction)?;
    let takeover = crate::network::takeover::prepare_scoped(
        &transaction.transaction_id,
        network,
        runtime,
        scoped,
    )?;
    if takeover.interface_lease.is_some() {
        transaction.select_protocol(Protocol::InterfaceReinit);
    }
    transaction.network_takeover = Some(takeover);
    super::transaction::persist(root, &transaction)?;
    super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;
    crate::network::takeover::arm_recovery(
        root,
        transaction.network_takeover.as_ref().unwrap(),
        runtime,
    )?;

    let mut activated = false;
    let result: Result<(), InstallError> = async {
        let workspace = super::transaction::workspace::prepare(root, &transaction)?;
        super::transaction::mark_phase(root, &transaction, Phase::Stopping)?;
        super::operation_control::phase(crate::daemon_operations::Stage::Stopping)?;

        stop_service_idempotent(manager)?;
        super::transaction::mark_phase(root, &transaction, Phase::Activating)?;
        super::operation_control::phase(crate::daemon_operations::Stage::Activating)?;

        activated = true;
        let _ = &tx_dir;
        rollback::ensure_transaction_dir(&transaction.transaction_id)?;
        rollback::move_data_aside(
            &root.canonical.join("data"),
            &workspace.join("previous-data"),
        )?;
        record_data_saved(root, &transaction)?;
        let data = root.canonical.join("data");
        std::fs::create_dir_all(&data).map_err(InstallError::Io)?;
        write_file_atomic(
            &data.join("landscape_init.toml"),
            init_config.as_bytes(),
            0o600,
        )?;
        #[cfg(feature = "test-support")]
        super::operation_control::checkpoint("reinit-activated")?;
        crate::network::takeover::clear_selected_lan_addresses(network, &runtime.ip_command)?;
        manager.start(ManagedService::LandscapeRouter)?;
        super::transaction::mark_phase(root, &transaction, Phase::Verifying)?;
        super::operation_control::phase(crate::daemon_operations::Stage::Verifying)?;

        let pid = manager.main_pid(ManagedService::LandscapeRouter)?;
        if pid == 0 {
            return Err(InstallError::Systemd(
                "reinit did not produce a main pid after start".into(),
            ));
        }
        let startup = StartupOptions {
            ports: &options.health.ports,
            expected_pid: pid,
            docs: &options.health.docs,
            unit_state: Some(&(|| manager.active_state(ManagedService::LandscapeRouter).ok())),
            init_required: true,
            data_dir: &data,
            startup_timeout: options.health.startup_timeout,
            stable_duration: options.health.stable_duration,
        };
        super::health::wait_for_startup(&startup).await?;
        super::health::observe_stable(&startup).await?;

        let new_state = build_reinit_state(root, state, &transaction, &version, Some(&unit_sha))?;
        let takeover = transaction.network_takeover.as_mut().ok_or_else(|| {
            InstallError::CorruptedTransaction("reinit network takeover state disappeared".into())
        })?;
        crate::network::takeover::write_pending_state(root, takeover, &new_state)?;
        crate::network::takeover::arm_recovery(root, takeover, runtime)?;
        crate::network::takeover::refresh_confirmation_deadline(takeover, runtime)?;
        super::transaction::mark_phase(root, &transaction, Phase::AwaitingNetworkConfirmation)?;
        #[cfg(feature = "test-support")]
        super::operation_control::checkpoint("reinit-awaiting")?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => Ok(ReinitOutcome::Committed {
            version,
            backup_id: transaction
                .backup
                .as_ref()
                .map(|backup| backup.backup_id.clone()),
            pending_network_address: network.management_address().map(|address| address.address),
        }),
        Err(error) if activated || transaction.network_takeover.is_some() => {
            match rollback_reinit(root, &transaction, manager, options.health).await {
                Ok(()) => Ok(ReinitOutcome::RolledBack { version }),
                Err(rollback_error) => {
                    eprintln!(
                        "install: {}",
                        crate::tr!(
                            crate::keys::REINIT_ROLLBACK_FAILED,
                            rollback_error = rollback_error
                        )
                    );
                    Ok(ReinitOutcome::RollbackFailed {
                        version,
                        reason: error.to_string(),
                    })
                }
            }
        }
        Err(error) => {
            if !activated {
                let mut systemd_restored = true;
                if let Some(before) = &transaction.systemd_before {
                    let unit_origin = root.canonical.join("service/landscape-router.service");
                    let restore_error = manager
                        .restore_before(ManagedService::LandscapeRouter, before, &unit_origin)
                        .and_then(|()| {
                            if let Some(backup_path) = &transaction.resolv_conf_backup {
                                let backup_dir = layout::territory_relative(backup_path);
                                super::resolv::restore(manager.resolv_conf(), &backup_dir)
                            } else {
                                Ok(())
                            }
                        });
                    if let Err(restore_error) = restore_error {
                        systemd_restored = false;
                        eprintln!(
                            "install: {}",
                            crate::tr!(
                                crate::keys::REINIT_ROLLBACK_FAILED,
                                rollback_error = restore_error
                            )
                        );
                    }
                }
                if !systemd_restored {
                    return Ok(ReinitOutcome::RollbackFailed {
                        version,
                        reason: error.to_string(),
                    });
                }
                super::transaction::mark_phase(root, &transaction, Phase::Failed)?;
            }
            Err(error)
        }
    }
}

/// 交互模式确认破坏性计划:清空范围、保护备份、网络确认窗口与断线风险;
/// 非交互模式必须显式 `--yes`。
pub(crate) fn confirm_reinit(
    confirm: &dyn Fn(&str) -> Result<bool, InstallError>,
    args: &ReinitArgs,
    state: &InstallState,
    network: &NetworkPlan,
) -> Result<(), InstallError> {
    if args.console_confirmed {
        return Ok(());
    }
    if crate::interaction::interactive::is_non_interactive() {
        if !args.yes {
            return Err(InstallError::ParameterUsage(
                "--yes is required in non-interactive mode to confirm the reinit".into(),
            ));
        }
        return Ok(());
    }
    let lan = network.lan();
    let lan = if lan.is_empty() {
        crate::tr!(crate::keys::REINIT_LAN_NONE)
    } else {
        lan.join(", ")
    };
    let accepted = (confirm)(&crate::tr!(
        crate::keys::REINIT_CONFIRM_PLAN,
        version = state.active_version,
        wan = network.wan(),
        lan = lan
    ))?;
    if !accepted {
        return Err(InstallError::UserRefused(
            "user refused the reinit plan".into(),
        ));
    }
    if !args.allow_no_backup {
        let accepted = (confirm)(&crate::tr!(crate::keys::REINIT_CONFIRM_PROTECTION_BACKUP))?;
        if !accepted {
            return Err(InstallError::UserRefused(
                "user refused the reinit protection backup".into(),
            ));
        }
    }
    let accepted = (confirm)(&crate::tr!(crate::keys::REINIT_CONFIRM_NETWORK_WINDOW))?;
    if !accepted {
        return Err(InstallError::UserRefused(
            "user refused the reinit network confirmation window".into(),
        ));
    }
    Ok(())
}

async fn build_reinit_config(
    root: &InstallRoot,
    version: &semver::Version,
    credentials: &Credentials,
    network: &NetworkPlan,
) -> Result<String, InstallError> {
    if crate::network::config_cli::config_cli_available(version) {
        return pipeline::build_init_config(root, version, credentials, Some(network)).await;
    }
    // TODO(1.0): Remove this pre-0.25.1 fallback and reject `reinit` below 0.25.1
    // (directing users to upgrade first, with a warning when restoring older `.lkb` backups).
    // Only existing installations before 0.25.1 need the legacy format.
    let config = crate::network::config::LandscapeInit::new(
        version,
        &credentials.admin_user,
        &credentials.password,
        network,
    )?;
    toml::to_string(&config).map_err(|error| {
        InstallError::ParameterUsage(format!(
            "failed to serialize Landscape network init config: {error}"
        ))
    })
}

/// reinit 提交的 state:版本与资产身份保持不变,初始化与服务按 systemd 运行态重建。
fn build_reinit_state(
    root: &InstallRoot,
    previous: &InstallState,
    transaction: &TransactionFile,
    version: &semver::Version,
    unit_sha: Option<&str>,
) -> Result<InstallState, InstallError> {
    let lock_present = root.canonical.join("data/landscape_init.lock").is_file();
    Ok(InstallState {
        schema_version: state::STATE_SCHEMA_VERSION,
        layout_version: state::STATE_LAYOUT_VERSION,
        install_root: root.install_root.display().to_string(),
        canonical_install_root: root.canonical.display().to_string(),
        active_version: version.to_string(),
        assets: previous.assets.clone(),
        frontend: previous.frontend.clone(),
        initialization: InitializationState {
            status: InitStatus::Complete,
            lock_present,
            initialized_at: Some(Utc::now()),
        },
        service: ServiceState {
            manager: previous.service.manager,
            registered: true,
            enabled: transaction
                .systemd_before
                .as_ref()
                .ok_or_else(|| {
                    InstallError::CorruptedTransaction("missing original service state".into())
                })?
                .enabled_now()?,
            verified: true,
            definition_path: Some("service/landscape-router.service".into()),
            definition_sha256: unit_sha.map(str::to_string),
        },
        last_transaction_id: Some(transaction.transaction_id.clone()),
        committed_at: Some(Utc::now()),
    })
}

/// reinit 失败回滚:校验事务目录与原数据恢复进度 → 停止服务 → 恢复 `/etc/resolv.conf` →
/// 把事务目录中的旧 `data/` 移回 → 恢复服务注册与启用状态 → 仅在原服务活跃时写入启动放行凭据、
/// 启动旧配置并通过完整健康检查 → 提交恢复前 state。
pub(crate) async fn rollback_reinit<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    rollback_reinit_with_boot_id(
        root,
        transaction,
        manager,
        health,
        crate::network::takeover::current_boot_id,
    )
    .await
}

async fn rollback_reinit_with_boot_id<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
    health: &HealthOptions<P>,
    boot_id: impl Fn() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    rollback::validate_transaction_dir(&transaction.transaction_id)?;
    prepare_legacy_data_recovery(root, transaction)?;
    super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let result =
        rollback_reinit_inner_with_boot_id(root, transaction, manager, health, boot_id).await;
    result?;
    super::transaction::mark_phase(root, transaction, Phase::RolledBack)
}

/// reinit 回滚的实际工作,不标记阶段(供 `lkit network rollback` 在移除恢复 unit
/// 前调用;`rollback_reinit` 是带阶段标记的完整入口)。
pub(crate) async fn rollback_reinit_inner<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    rollback_reinit_inner_with_boot_id(
        root,
        transaction,
        manager,
        health,
        crate::network::takeover::current_boot_id,
    )
    .await
}

async fn rollback_reinit_inner_with_boot_id<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
    health: &HealthOptions<P>,
    boot_id: impl Fn() -> Result<String, InstallError>,
) -> Result<(), InstallError> {
    let snapshot = rollback::read_state_snapshot(root, &transaction.transaction_id)?;
    let from_version = transaction.from_version.as_deref().ok_or_else(|| {
        InstallError::CorruptedTransaction("reinit transaction is missing from_version".into())
    })?;
    if snapshot.active_version != from_version {
        return Err(InstallError::CorruptedTransaction(format!(
            "reinit state snapshot active_version {} does not match from_version {from_version}",
            snapshot.active_version
        )));
    }
    if transaction.is_native_reinit() && snapshot.service.manager != manager.kind() {
        return Err(InstallError::Preflight(
            "reinit recovery backend mismatch".into(),
        ));
    }
    let before = transaction.systemd_before.as_ref().ok_or_else(|| {
        InstallError::CorruptedTransaction("reinit is missing original service state".into())
    })?;
    let tx_dir = rollback::validate_transaction_dir(&transaction.transaction_id)?;
    rollback::revoke_restored_start(&tx_dir)?;
    stop_service_idempotent(manager)?;
    if let Some(backup_path) = &transaction.resolv_conf_backup {
        let backup_dir = layout::territory_relative(backup_path);
        super::resolv::restore(manager.resolv_conf(), &backup_dir)?;
    }
    let data = root.canonical.join("data");
    let previous_data =
        super::transaction::workspace::directory(root, transaction)?.join("previous-data");
    let has_previous = directory_exists(&previous_data)?;
    let has_data = directory_exists(&data)?;
    if has_previous {
        begin_data_restore(transaction)?;
        restore_previous_data(&data, &previous_data)?;
        sync_data_directories(root, transaction)?;
    } else if has_data && data_was_original(root, transaction)? {
        sync_data_directories(root, transaction)?;
    } else {
        return Err(InstallError::CorruptedTransaction(
            "original reinit data is missing or cannot be proven restored; refusing to treat provisional data as recovered"
                .into(),
        ));
    }
    manager.restore_registration(
        ManagedService::LandscapeRouter,
        before,
        &root.canonical.join("service/landscape-router.service"),
    )?;
    if before.systemd_links.is_none()
        && manager.is_enabled(ManagedService::LandscapeRouter)? != before.enabled
    {
        manager.restore_enablement(
            ManagedService::LandscapeRouter,
            &root.canonical.join("service/landscape-router.service"),
            &before.enablement(),
        )?;
    }
    if !before
        .enablement()
        .matches_current(&manager.capture_enablement(ManagedService::LandscapeRouter)?)?
    {
        return Err(InstallError::Systemd(
            "restored service enablement does not match its snapshot".into(),
        ));
    }
    let mut cached_boot_id: Option<String> = None;
    let mut resolve_boot_id = || -> Result<String, InstallError> {
        if let Some(existing) = &cached_boot_id {
            return Ok(existing.clone());
        }
        let resolved = boot_id()?;
        cached_boot_id = Some(resolved.clone());
        Ok(resolved)
    };
    if before.active {
        if transaction.network_takeover.is_some() {
            let current_boot = resolve_boot_id()?;
            rollback::permit_restored_start(&transaction.transaction_id, &current_boot)?;
        }
        manager.start(ManagedService::LandscapeRouter)?;
        let pid = manager.main_pid(ManagedService::LandscapeRouter)?;
        if pid == 0 {
            return Err(InstallError::Systemd(
                "restored service did not produce a main pid".into(),
            ));
        }
        let startup = StartupOptions {
            ports: &health.ports,
            expected_pid: pid,
            docs: &health.docs,
            unit_state: Some(&(|| manager.active_state(ManagedService::LandscapeRouter).ok())),
            init_required: true,
            data_dir: &data,
            startup_timeout: health.startup_timeout,
            stable_duration: health.stable_duration,
        };
        super::health::wait_for_startup(&startup).await?;
        super::health::observe_stable(&startup).await?;
    } else if manager.is_active(ManagedService::LandscapeRouter)? {
        return Err(InstallError::HealthCheck(
            "restored service must remain stopped".into(),
        ));
    }
    let mut restored = snapshot.clone();
    restored.service.enabled = if before.systemd_links.is_some() {
        before.validate()?;
        let current_boot = resolve_boot_id()?;
        before.enablement().enabled_for_boot(&current_boot)
    } else {
        before.validate()?;
        before.enabled
    };
    restored.last_transaction_id = Some(transaction.transaction_id.clone());
    restored.committed_at = Some(Utc::now());
    super::state::write_state(root, &restored)?;
    Ok(())
}

fn validate_data_dir_preflight(root: &InstallRoot) -> Result<(), InstallError> {
    let data = root.canonical.join("data");
    match std::fs::symlink_metadata(&data) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(InstallError::Preflight(format!(
            "reinit data path {} must be a real directory",
            data.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn is_confirmed_inactive(manager: &dyn ServiceManager) -> Result<bool, InstallError> {
    let state = manager.active_state(ManagedService::LandscapeRouter)?;
    Ok(matches!(state.as_str(), "inactive" | "failed")
        && !manager.is_active(ManagedService::LandscapeRouter)?)
}

fn stop_service_idempotent(manager: &dyn ServiceManager) -> Result<(), InstallError> {
    if is_confirmed_inactive(manager)? {
        return Ok(());
    }
    let stop_result = manager.stop_and_wait(
        ManagedService::LandscapeRouter,
        &(|| {
            manager
                .active_state(ManagedService::LandscapeRouter)
                .map(|value| matches!(value.as_str(), "inactive" | "failed"))
                .unwrap_or(false)
        }),
    );
    match stop_result {
        Ok(()) => Ok(()),
        Err(error) => {
            // Previously installed SysVinit scripts may invoke start-stop-daemon --stop
            // without --oknodo and exit non-zero when no process is running. Treat stop as
            // idempotent only when the service is confirmed inactive; preserve genuine stop
            // failures whenever the service remains active or status lookup fails.
            if is_confirmed_inactive(manager).unwrap_or(false) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

/// Progress describes lkit's directory moves for reinit, never filesystem object identity.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum DataRecovery {
    OriginalPresent,
    OriginalAbsent,
    Saved,
    Restoring,
}

fn directory_exists(path: &std::path::Path) -> Result<bool, InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "reinit data path {} must be a real directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn read_data_recovery(tx: &TransactionFile) -> Result<Option<DataRecovery>, InstallError> {
    let tx_dir = rollback::validate_transaction_dir(&tx.transaction_id)?;
    let path = tx_dir.join("data-recovery.json");
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(
                "reinit data progress must be a regular file".into(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    }
    serde_json::from_slice(&std::fs::read(path).map_err(InstallError::Io)?)
        .map(Some)
        .map_err(|error| {
            InstallError::CorruptedTransaction(format!("invalid reinit data progress: {error}"))
        })
}

fn write_data_recovery(tx: &TransactionFile, progress: DataRecovery) -> Result<(), InstallError> {
    let tx_dir = rollback::ensure_transaction_dir(&tx.transaction_id)?;
    let path = tx_dir.join("data-recovery.json");
    rollback::write_file_atomic(
        &path,
        &serde_json::to_vec(&progress).map_err(InstallError::StateWrite)?,
        0o600,
    )
}

fn prepare_data_recovery(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    let progress = if directory_exists(&root.canonical.join("data"))? {
        DataRecovery::OriginalPresent
    } else {
        DataRecovery::OriginalAbsent
    };
    write_data_recovery(tx, progress)
}

fn persisted_phase(tx: &TransactionFile) -> Result<Phase, InstallError> {
    let path = layout::territory_transactions_dir().join(format!("{}.json", tx.transaction_id));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(InstallError::CorruptedTransaction(format!(
                "transaction file {} is not a regular file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(tx.phase),
        Err(error) => return Err(InstallError::Io(error)),
    }
    let persisted: TransactionFile = serde_json::from_slice(
        &std::fs::read(&path).map_err(InstallError::Io)?,
    )
    .map_err(|error| {
        InstallError::CorruptedTransaction(format!(
            "{} is not a valid transaction: {error}",
            path.display()
        ))
    })?;
    super::transaction::validate_transaction(&persisted)?;
    if persisted.transaction_id != tx.transaction_id {
        return Err(InstallError::CorruptedTransaction(format!(
            "{} records mismatched transaction_id {}",
            path.display(),
            persisted.transaction_id
        )));
    }
    Ok(persisted.phase)
}

/// Preserve the pre-activation fact before changing an older journal (without data-recovery.json)
/// to RollingBack. Never fabricates OriginalPresent once on-disk or in-memory phase has advanced
/// past Stopping.
pub(crate) fn prepare_legacy_data_recovery(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    rollback::validate_transaction_dir(&tx.transaction_id)?;
    if read_data_recovery(tx)?.is_some() {
        return Ok(());
    }
    let disk_phase = persisted_phase(tx)?;
    if matches!(
        tx.phase,
        Phase::Preparing | Phase::Prepared | Phase::Stopping
    ) && matches!(
        disk_phase,
        Phase::Preparing | Phase::Prepared | Phase::Stopping
    ) {
        prepare_data_recovery(root, tx)?;
    }
    Ok(())
}

fn sync_data_directories(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    let workspace = super::transaction::workspace::directory(root, tx)?;
    for path in [&root.canonical, &workspace] {
        if path == &workspace && !directory_exists(path)? {
            continue;
        }
        rollback::sync_directory(path)?;
    }
    Ok(())
}

fn record_data_saved(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    sync_data_directories(root, tx)?;
    write_data_recovery(tx, DataRecovery::Saved)
}

fn begin_data_restore(tx: &TransactionFile) -> Result<(), InstallError> {
    read_data_recovery(tx)?;
    write_data_recovery(tx, DataRecovery::Restoring)
}

fn data_was_original(root: &InstallRoot, tx: &TransactionFile) -> Result<bool, InstallError> {
    if !directory_exists(&root.canonical.join("data"))? {
        return Ok(false);
    }
    Ok(matches!(
        read_data_recovery(tx)?,
        Some(DataRecovery::OriginalPresent | DataRecovery::Restoring)
    ))
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::network::config::{NetworkMode, NetworkPlan, SelectedInterface};
    use crate::service::manager::{
        self, Availability, ServiceBefore, ServiceManagerKind, SystemRegistration,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn existing_pre_cli_installations_can_regenerate_network_config() {
        let temp = TempDir::new("legacy-config");
        let root = InstallRoot {
            install_root: temp.0.clone(),
            canonical: temp.0.clone(),
        };
        let plan = NetworkPlan {
            mode: NetworkMode::WanDhcp { wan: "ens3".into() },
            selected_macs: vec![SelectedInterface {
                name: "ens3".into(),
                mac: "52:54:00:00:00:01".into(),
            }],
        };
        let credentials = Credentials {
            admin_user: "admin".into(),
            password: "Secret123".into(),
        };
        let config =
            build_reinit_config(&root, &semver::Version::new(0, 25, 0), &credentials, &plan)
                .await
                .unwrap();
        let value: toml::Value = toml::from_str(&config).unwrap();
        assert_eq!(value["version"].as_str(), Some("0.25.0"));
        assert_eq!(
            value["config"]["auth"]["admin_user"].as_str(),
            Some("admin")
        );
        assert!(value.get("firewalls").is_some());
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("lkit-reinit-{prefix}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct AlwaysHealthyDocs;

    impl DocsProbe for AlwaysHealthyDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    fn fast_health() -> HealthOptions<AlwaysHealthyDocs> {
        HealthOptions {
            docs: AlwaysHealthyDocs,
            ports: Vec::new(),
            startup_timeout: Duration::from_secs(1),
            stable_duration: Duration::ZERO,
        }
    }

    const TEST_BOOT_ID: &str = "11111111-1111-4111-8111-111111111111";

    async fn rollback_reinit_in_boot<P: DocsProbe>(
        root: &InstallRoot,
        transaction: &TransactionFile,
        manager: &dyn ServiceManager,
        health: &HealthOptions<P>,
        boot_id: &str,
    ) -> Result<(), InstallError> {
        let boot = boot_id.to_string();
        rollback_reinit_with_boot_id(root, transaction, manager, health, move || Ok(boot.clone()))
            .await
    }

    struct FakeServiceManager {
        unit_origin: PathBuf,
        resolv_conf_path: PathBuf,
        backend: ServiceManagerKind,
        boot_id: String,
        running: AtomicBool,
        enabled: AtomicBool,
        fail_stop: AtomicBool,
        fail_stop_after_exit: AtomicBool,
        fail_status: AtomicBool,
        stop_calls: AtomicUsize,
        start_calls: AtomicUsize,
    }

    impl ServiceManager for FakeServiceManager {
        fn kind(&self) -> ServiceManagerKind {
            self.backend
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
            Ok("ExecStartPre=/usr/local/bin/lkit network startup-check\n".into())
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
                target: self.unit_origin.clone(),
            })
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
            if self.fail_status.load(Ordering::SeqCst) {
                return Err(InstallError::Systemd(
                    "simulated status lookup error".into(),
                ));
            }
            Ok(self.running.load(Ordering::SeqCst))
        }

        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            if self.fail_status.load(Ordering::SeqCst) {
                return Err(InstallError::Systemd(
                    "simulated status lookup error".into(),
                ));
            }
            Ok(if self.running.load(Ordering::SeqCst) {
                "active"
            } else {
                "inactive"
            }
            .into())
        }

        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            crate::network::recovery::startup_check_at(&self.boot_id, Utc::now())?;
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_stop_after_exit.load(Ordering::SeqCst) {
                self.running.store(false, Ordering::SeqCst);
                return Err(InstallError::Systemd(
                    "start-stop-daemon --stop exited 1 (no process)".into(),
                ));
            }
            if self.fail_stop.load(Ordering::SeqCst) {
                return Err(InstallError::Systemd("simulated stop failure".into()));
            }
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }

        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            self.stop(ManagedService::LandscapeRouter)?;
            self.start(ManagedService::LandscapeRouter)
        }

        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(if self.running.load(Ordering::SeqCst) {
                std::process::id()
            } else {
                0
            })
        }

        fn executable_sha256(&self, _: u32) -> Result<String, InstallError> {
            Ok(hash_str("running backend"))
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
            &self.resolv_conf_path
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn setup_installation(dir: &Path) -> (InstallRoot, FakeServiceManager, InstallState) {
        let landscape = dir.join("landscape");
        std::fs::create_dir_all(landscape.join("service")).unwrap();
        std::fs::create_dir_all(landscape.join("releases/1.0.0")).unwrap();
        std::os::unix::fs::symlink("releases/1.0.0", landscape.join("current")).unwrap();
        std::fs::create_dir_all(landscape.join("data")).unwrap();
        std::fs::write(landscape.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(landscape.join("data/landscape.toml"), b"").unwrap();
        std::fs::write(
            landscape.join("data/landscape_init.toml"),
            b"original-init-config",
        )
        .unwrap();
        std::fs::write(
            landscape.join("data/landscape_db.sqlite"),
            b"original-sqlite-db",
        )
        .unwrap();

        let root = crate::deployment::root::normalize_install_root(&landscape).unwrap();
        let unit_origin = root.canonical.join("service/landscape-router.service");
        let definition = "ExecStartPre=/usr/local/bin/lkit network startup-check\n";
        std::fs::write(&unit_origin, definition).unwrap();

        let resolv_conf_path = dir.join("resolv.conf");
        std::fs::write(&resolv_conf_path, "nameserver 1.1.1.1\n").unwrap();

        let installed: InstallState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "layout_version": 2,
            "install_root": root.install_root,
            "canonical_install_root": root.canonical,
            "active_version": "1.0.0",
            "assets": {
                "webserver": {
                    "architecture": "x86_64",
                    "sha256": "a".repeat(64),
                    "size": 1
                },
                "static_archive": {
                    "sha256": "b".repeat(64),
                    "size": 1
                }
            },
            "initialization": {
                "status": "complete",
                "lock_present": true,
                "initialized_at": Utc::now()
            },
            "service": {
                "manager": ServiceManagerKind::Systemd,
                "registered": true,
                "enabled": true,
                "verified": true,
                "definition_path": "service/landscape-router.service",
                "definition_sha256": hash_str(definition)
            },
            "last_transaction_id": null,
            "committed_at": Utc::now()
        }))
        .unwrap();
        state::write_state(&root, &installed).unwrap();

        let manager = FakeServiceManager {
            unit_origin,
            resolv_conf_path,
            backend: ServiceManagerKind::Systemd,
            boot_id: TEST_BOOT_ID.into(),
            running: AtomicBool::new(true),
            enabled: AtomicBool::new(true),
            fail_stop: AtomicBool::new(false),
            fail_stop_after_exit: AtomicBool::new(false),
            fail_status: AtomicBool::new(false),
            stop_calls: AtomicUsize::new(0),
            start_calls: AtomicUsize::new(0),
        };
        (root, manager, installed)
    }

    fn build_network_reinit_tx(
        root: &InstallRoot,
        manager: &FakeServiceManager,
        installed: &InstallState,
        boot_id: &str,
    ) -> TransactionFile {
        let mut tx = TransactionFile::new_reinit(root, &semver::Version::new(1, 0, 0)).unwrap();
        tx.schema_version = 11;
        tx.no_backup = true;
        crate::deployment::transaction::workspace::select(&mut tx);
        tx.systemd_before =
            Some(manager::capture_before(manager, ManagedService::LandscapeRouter).unwrap());
        super::super::transaction::begin(root, &tx).unwrap();
        rollback::write_state_snapshot(root, &tx.transaction_id, installed).unwrap();

        let resolv_backup_dir = layout::territory_backups_dir()
            .join(&tx.transaction_id)
            .join("host/resolv.conf");
        super::super::resolv::backup(manager.resolv_conf(), &resolv_backup_dir).unwrap();
        tx.resolv_conf_backup = Some(format!("backups/{}/host/resolv.conf", tx.transaction_id));
        tx.network_takeover = Some(super::super::transaction::NetworkTakeoverTransaction {
            boot_id: Some(boot_id.to_string()),
            plan: NetworkPlan {
                mode: NetworkMode::WanDhcp { wan: "eth0".into() },
                selected_macs: vec![SelectedInterface {
                    name: "eth0".into(),
                    mac: "02:00:00:00:00:01".into(),
                }],
            },
            host_services: Vec::new(),
            network_manager: Some(Vec::new()),
            management_bridge_was_absent: false,
            interface_lease: None,
            preserve_startup_links: true,
            confirmation_deadline: Utc::now() + chrono::Duration::minutes(10),
            rollback_service: format!("lkit-network-{}-rollback.service", tx.transaction_id),
            rollback_timer: format!("lkit-network-{}-rollback.timer", tx.transaction_id),
            boot_rollback_service: format!(
                "lkit-network-{}-boot-rollback.service",
                tx.transaction_id
            ),
            recovery_binary: "service/lkit-network-recovery".into(),
            pending_state: format!(
                "transactions/{}/pending-install-state.json",
                tx.transaction_id
            ),
        });
        super::super::transaction::persist(root, &tx).unwrap();
        tx
    }

    #[tokio::test]
    async fn rollback_reinit_succeeds_when_tx_dir_is_missing_before_activating() {
        let boot_id = TEST_BOOT_ID;
        for interrupted_phase in [Phase::Prepared, Phase::Stopping] {
            let temp = TempDir::new("missing-tx-dir");
            let _territory = layout::test_territory(&temp.0.join("territory"));
            let (root, manager, installed) = setup_installation(&temp.0);
            let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
            super::super::transaction::mark_phase(&root, &tx, interrupted_phase).unwrap();
            if interrupted_phase == Phase::Stopping {
                manager.running.store(false, Ordering::SeqCst);
            }
            std::fs::write(manager.resolv_conf(), "nameserver 9.9.9.9\n").unwrap();

            let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
            assert!(
                !tx_dir.exists(),
                "pre-activating reinit has not created tx_dir yet"
            );

            rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
                .await
                .unwrap();

            let tx_dir_meta = std::fs::symlink_metadata(&tx_dir).unwrap();
            assert!(tx_dir_meta.file_type().is_dir());
            assert_eq!(tx_dir_meta.permissions().mode() & 0o777, 0o700);

            let permit_path = tx_dir.join("restored-boot-id");
            let permit_meta = std::fs::symlink_metadata(&permit_path).unwrap();
            assert!(permit_meta.file_type().is_file());
            assert_eq!(permit_meta.permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::read_to_string(&permit_path).unwrap(), boot_id);
            let mut entries: Vec<_> = std::fs::read_dir(&tx_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            entries.sort();
            assert_eq!(entries, vec!["data-recovery.json", "restored-boot-id"]);

            assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            assert!(manager.is_enabled(ManagedService::LandscapeRouter).unwrap());
            assert_eq!(
                std::fs::read_to_string(manager.resolv_conf()).unwrap(),
                "nameserver 1.1.1.1\n"
            );
            assert_eq!(
                std::fs::read(root.canonical.join("data/landscape_db.sqlite")).unwrap(),
                b"original-sqlite-db"
            );

            let restored_state = state::load_state(&root).unwrap().unwrap();
            assert_eq!(
                restored_state.last_transaction_id.as_deref(),
                Some(tx.transaction_id.as_str())
            );
            let persisted: TransactionFile = serde_json::from_slice(
                &std::fs::read(
                    layout::territory_transactions_dir()
                        .join(format!("{}.json", tx.transaction_id)),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(persisted.phase, Phase::RolledBack);
            assert!(
                super::super::transaction::find_unfinished(&root)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn rollback_reinit_revokes_stale_permit_when_retry_fails_before_data_restore() {
        let boot_id = TEST_BOOT_ID;
        let temp = TempDir::new("revoke-stale-permit");
        let _territory = layout::test_territory(&temp.0.join("territory"));
        let (root, manager, installed) = setup_installation(&temp.0);
        let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
        super::super::transaction::mark_phase(&root, &tx, Phase::RollingBack).unwrap();

        let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
        std::fs::create_dir_all(&tx_dir).unwrap();
        std::fs::set_permissions(&tx_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let permit_path = tx_dir.join("restored-boot-id");
        std::fs::write(&permit_path, boot_id).unwrap();
        // With the stale permit present, startup_check_at would let the service start.
        crate::network::recovery::startup_check_at(boot_id, Utc::now()).unwrap();

        // Failing stop_and_wait while service is active must still leave the stale permit revoked.
        manager.fail_stop.store(true, Ordering::SeqCst);
        let stop_err = rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap_err();
        assert!(matches!(stop_err, InstallError::Systemd(_)));
        assert!(
            !permit_path.exists(),
            "stale restored-boot-id must be revoked before stop_and_wait runs"
        );
        assert!(
            crate::network::recovery::startup_check_at(boot_id, Utc::now()).is_err(),
            "startup_check must block startup once the stale permit is revoked"
        );
        manager.fail_stop.store(false, Ordering::SeqCst);

        // Re-plant a stale permit and remove both data and previous-data so recovery fails.
        std::fs::write(&permit_path, boot_id).unwrap();
        std::fs::remove_dir_all(root.canonical.join("data")).unwrap();

        let err = rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, InstallError::CorruptedTransaction(_)),
            "expected CorruptedTransaction from missing data, got {err:?}"
        );
        assert!(
            !permit_path.exists(),
            "stale restored-boot-id must be revoked before data restore runs"
        );
        assert!(
            crate::network::recovery::startup_check_at(boot_id, Utc::now()).is_err(),
            "startup_check must block startup once the stale permit is revoked"
        );

        // Once previous-data is available again, a subsequent retry restores data, tightens tx_dir
        // permissions to 0700, and re-permits startup.
        let workspace = crate::deployment::transaction::workspace::prepare(&root, &tx).unwrap();
        let previous = workspace.join("previous-data");
        std::fs::create_dir_all(&previous).unwrap();
        std::fs::write(previous.join("landscape_init.lock"), b"").unwrap();
        std::fs::write(previous.join("landscape.toml"), b"").unwrap();
        std::fs::write(previous.join("landscape_db.sqlite"), b"restored-sqlite-db").unwrap();

        rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&tx_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&permit_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&permit_path).unwrap(), boot_id);
        assert_eq!(
            std::fs::read(root.canonical.join("data/landscape_db.sqlite")).unwrap(),
            b"restored-sqlite-db"
        );
    }

    #[tokio::test]
    async fn rollback_reinit_rejects_symlink_tx_dir_without_unlinking_target_and_skips_permit_when_stopped()
     {
        let boot_id = TEST_BOOT_ID;
        let temp = TempDir::new("symlink-tx-dir-and-stopped");
        let _territory = layout::test_territory(&temp.0.join("territory"));
        let (root, manager, installed) = setup_installation(&temp.0);
        manager.running.store(false, Ordering::SeqCst);
        let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
        super::super::transaction::mark_phase(&root, &tx, Phase::Prepared).unwrap();

        // A symlink at tx_dir must be rejected without unlinking files inside its target.
        let outside = temp.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("restored-boot-id");
        std::fs::write(&victim, "keep-me").unwrap();
        let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
        std::os::unix::fs::symlink(&outside, &tx_dir).unwrap();

        let err = rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap_err();
        assert!(matches!(err, InstallError::CorruptedTransaction(_)));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
        assert!(!outside.join("data-recovery.json").exists());

        // Remove the symlink: when before.active == false, rollback completes without writing
        // a startup permit.
        std::fs::remove_file(&tx_dir).unwrap();
        rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap();
        assert!(!tx_dir.join("restored-boot-id").exists());
        assert!(!manager.is_active(ManagedService::LandscapeRouter).unwrap());
    }

    #[tokio::test]
    async fn reinit_stop_is_idempotent_when_inactive_and_preserves_genuine_errors() {
        let boot_id = TEST_BOOT_ID;
        let temp = TempDir::new("idempotent-stop");
        let _territory = layout::test_territory(&temp.0.join("territory"));
        let (root, manager, installed) = setup_installation(&temp.0);
        let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
        // Service was active before reinit, stopped during Stopping, then crashed before Activating.
        super::super::transaction::mark_phase(&root, &tx, Phase::Stopping).unwrap();
        manager.running.store(false, Ordering::SeqCst);
        // Simulate a legacy SysVinit script whose `stop` returns exit 1 when no process is running.
        manager.fail_stop.store(true, Ordering::SeqCst);

        // Both forward stop helper and rollback recovery must treat the confirmed-inactive
        // service as already stopped instead of failing on `stop()`.
        stop_service_idempotent(&manager).unwrap();
        assert_eq!(manager.stop_calls.load(Ordering::SeqCst), 0);

        rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
            .await
            .unwrap();
        assert_eq!(manager.stop_calls.load(Ordering::SeqCst), 0);
        assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
        let permit = layout::territory_transactions_dir()
            .join(&tx.transaction_id)
            .join("restored-boot-id");
        assert_eq!(std::fs::read_to_string(&permit).unwrap(), boot_id);

        // If the service exits concurrently while stop() fails (start-stop-daemon race),
        // confirmed-inactive post-check allows stop_service_idempotent to succeed.
        manager.running.store(true, Ordering::SeqCst);
        manager.fail_stop.store(false, Ordering::SeqCst);
        manager.fail_stop_after_exit.store(true, Ordering::SeqCst);
        stop_service_idempotent(&manager).unwrap();
        assert!(!manager.is_active(ManagedService::LandscapeRouter).unwrap());
        manager.fail_stop_after_exit.store(false, Ordering::SeqCst);

        // Genuine stop failure while active must still return an error.
        manager.running.store(true, Ordering::SeqCst);
        manager.fail_stop.store(true, Ordering::SeqCst);
        assert!(matches!(
            stop_service_idempotent(&manager),
            Err(InstallError::Systemd(_))
        ));

        // Status lookup failure must also propagate an error rather than assuming inactive.
        manager.fail_stop.store(false, Ordering::SeqCst);
        manager.fail_status.store(true, Ordering::SeqCst);
        assert!(matches!(
            stop_service_idempotent(&manager),
            Err(InstallError::Systemd(_))
        ));
    }

    #[tokio::test]
    async fn rollback_reinit_rejects_ambiguous_provisional_data_and_accepts_restoring_marker() {
        let boot_id = TEST_BOOT_ID;

        // 1. Post-activation with `Saved` marker, missing `previous-data`, and provisional `data`
        //    must be rejected BEFORE writing restored-boot-id or starting the service.
        {
            let temp = TempDir::new("reject-provisional-saved");
            let _territory = layout::test_territory(&temp.0.join("territory"));
            let (root, manager, installed) = setup_installation(&temp.0);
            let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
            prepare_data_recovery(&root, &tx).unwrap();
            super::super::transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            let workspace = crate::deployment::transaction::workspace::prepare(&root, &tx).unwrap();
            rollback::move_data_aside(
                &root.canonical.join("data"),
                &workspace.join("previous-data"),
            )
            .unwrap();
            record_data_saved(&root, &tx).unwrap();
            std::fs::write(
                root.canonical.join("data/landscape_init.toml"),
                b"provisional-config",
            )
            .unwrap();
            // Simulate missing previous-data while provisional data exists.
            std::fs::remove_dir_all(workspace.join("previous-data")).unwrap();
            manager.running.store(false, Ordering::SeqCst);

            let err = rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
                .await
                .unwrap_err();
            assert!(
                matches!(err, InstallError::CorruptedTransaction(_)),
                "expected CorruptedTransaction for missing previous-data with Saved marker, got {err:?}"
            );
            let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
            assert!(
                !tx_dir.join("restored-boot-id").exists(),
                "must NOT issue startup permit for ambiguous provisional data"
            );
            assert_eq!(manager.start_calls.load(Ordering::SeqCst), 0);
        }

        // 2. Legacy post-activation transaction (no data-recovery.json marker) with missing
        //    previous-data and present provisional data must ALSO be rejected before permit/start.
        {
            let temp = TempDir::new("reject-provisional-legacy");
            let _territory = layout::test_territory(&temp.0.join("territory"));
            let (root, manager, installed) = setup_installation(&temp.0);
            let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
            super::super::transaction::mark_phase(&root, &tx, Phase::Verifying).unwrap();
            std::fs::write(
                root.canonical.join("data/landscape_init.toml"),
                b"provisional-config",
            )
            .unwrap();
            manager.running.store(false, Ordering::SeqCst);

            let err = rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
                .await
                .unwrap_err();
            assert!(
                matches!(err, InstallError::CorruptedTransaction(_)),
                "expected CorruptedTransaction for unmarked post-activation missing previous-data, got {err:?}"
            );
            let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
            assert!(!tx_dir.join("restored-boot-id").exists());
            assert_eq!(manager.start_calls.load(Ordering::SeqCst), 0);
        }

        // 3. Legitimate recovery after durable `Restoring` marker (previous-data already moved back
        //    to `data`, crash occurred before issuing permit or committing state) must succeed.
        {
            let temp = TempDir::new("accept-restoring-marker");
            let _territory = layout::test_territory(&temp.0.join("territory"));
            let (root, manager, installed) = setup_installation(&temp.0);
            let tx = build_network_reinit_tx(&root, &manager, &installed, boot_id);
            prepare_data_recovery(&root, &tx).unwrap();
            super::super::transaction::mark_phase(&root, &tx, Phase::Activating).unwrap();
            let workspace = crate::deployment::transaction::workspace::prepare(&root, &tx).unwrap();
            let previous = workspace.join("previous-data");
            rollback::move_data_aside(&root.canonical.join("data"), &previous).unwrap();
            record_data_saved(&root, &tx).unwrap();
            std::fs::write(
                root.canonical.join("data/landscape_init.toml"),
                b"provisional-config",
            )
            .unwrap();

            // Simulate prior rollback attempt moving previous-data back to data after recording
            // the durable `Restoring` marker, then crashing before permit/start/state commit.
            super::super::transaction::mark_phase(&root, &tx, Phase::RollingBack).unwrap();
            begin_data_restore(&tx).unwrap();
            restore_previous_data(&root.canonical.join("data"), &previous).unwrap();
            sync_data_directories(&root, &tx).unwrap();
            assert!(!previous.exists());
            manager.running.store(false, Ordering::SeqCst);

            rollback_reinit_in_boot(&root, &tx, &manager, &fast_health(), boot_id)
                .await
                .unwrap();

            let tx_dir = layout::territory_transactions_dir().join(&tx.transaction_id);
            assert_eq!(
                std::fs::read_to_string(tx_dir.join("restored-boot-id")).unwrap(),
                boot_id
            );
            assert_eq!(
                std::fs::read(root.canonical.join("data/landscape_db.sqlite")).unwrap(),
                b"original-sqlite-db"
            );
            assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
            assert!(
                super::super::transaction::find_unfinished(&root)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn protection_snapshot_records_the_committed_takeover_interfaces() {
        use crate::release::repository::test_server::{TestResponse, TestServer};

        let temp = TempDir::new("protection-evidence");
        let _territory = layout::test_territory(&temp.0.join("territory"));
        let (root, manager, mut installed) = setup_installation(&temp.0);
        let release = root.canonical.join("releases/1.0.0");
        let binary = release.join(WEBSERVER_BINARY);
        std::fs::write(&binary, b"running backend").unwrap();
        let (digest, size) = crate::release::artifacts::hash_file(&binary).unwrap();
        installed.assets.webserver.sha256 = digest.clone();
        installed.assets.webserver.size = size;
        let static_dir = release.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"pages").unwrap();
        let takeover = build_network_reinit_tx(&root, &manager, &installed, TEST_BOOT_ID);
        super::super::transaction::mark_phase(&root, &takeover, Phase::Committed).unwrap();
        let plan = takeover.network_takeover.unwrap().plan;
        let server = TestServer::start(move |_| {
            TestResponse::ok(
                br#"{"data":{"filename":"landscape_init_v1.0.0.toml","version":"1.0.0","content":"version = '1.0.0'\n"}}"#
                    .to_vec(),
            )
        });
        let reference = snapshot::create(
            &root,
            &installed,
            &server.base,
            &|| Ok("tok".into()),
            "reinit protection",
            Purpose::Protection {
                manager: &manager,
                expected_sha256: None,
            },
        )
        .await
        .unwrap();
        let bytes = std::fs::read(layout::territory_relative(&reference.path)).unwrap();
        let check = temp.0.join("extracted");
        let metadata = crate::backup::lkb::extract_lkb(&bytes, &check).unwrap();
        assert!(metadata.auto);
        assert_eq!(metadata.backend.unwrap().binary_sha256, digest);
        let interfaces = std::fs::read(check.join("lkit-interfaces.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Vec<SelectedInterface>>(&interfaces).unwrap(),
            plan.selected_macs
        );
    }

    #[tokio::test]
    async fn reinit_rejects_in_root_data_symlink_before_creating_transaction() {
        let temp = TempDir::new("reject-in-root-data-symlink");
        let _territory = layout::test_territory(&temp.0.join("territory"));
        let (root, manager, installed) = setup_installation(&temp.0);

        // Replace `data` with an in-root symlink `data -> real-data`.
        std::fs::rename(
            root.canonical.join("data"),
            root.canonical.join("real-data"),
        )
        .unwrap();
        std::os::unix::fs::symlink("real-data", root.canonical.join("data")).unwrap();

        let network = NetworkPlan {
            mode: NetworkMode::WanDhcp { wan: "eth0".into() },
            selected_macs: vec![SelectedInterface {
                name: "eth0".into(),
                mac: "02:00:00:00:00:01".into(),
            }],
        };
        let credentials = Credentials {
            admin_user: "admin".into(),
            password: "strong-password-123".into(),
        };
        let args = ReinitArgs {
            allow_no_backup: true,
            yes: true,
            console_confirmed: true,
        };
        let health = fast_health();
        let options = ReinitOptions {
            export_base_url: "https://127.0.0.1:1".into(),
            token: &|| Ok("tok".into()),
            confirm: &|_| panic!("confirm must not run when data layout preflight fails"),
            health: &health,
        };
        let mut runtime = InstallRuntime::production();
        runtime.test_runtime_path = Some(temp.0.join("unused-runtime.json"));

        let err = reinit_installation(
            &root,
            &installed,
            &manager,
            &credentials,
            &network,
            &args,
            &options,
            &runtime,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, InstallError::Preflight(_)),
            "in-root data symlink must fail preflight before creating a transaction, got {err:?}"
        );
        assert!(
            super::super::transaction::find_unfinished(&root)
                .unwrap()
                .is_none(),
            "no unfinished transaction may be left behind on disk"
        );
        assert!(
            !layout::territory_transactions_dir().exists(),
            "transactions directory must not even be created when preflight rejects symlinked data"
        );
        assert_eq!(
            std::fs::read(root.canonical.join("real-data/landscape_db.sqlite")).unwrap(),
            b"original-sqlite-db"
        );
    }
}
