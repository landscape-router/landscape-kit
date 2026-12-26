use super::artifacts::build_release;
use super::health::{self, DocsProbe, HealthOptions};
use super::input::ReleaseInput;
use super::manager::{ManagedService, ServiceManager};
use super::operation_control as control;
use super::pipeline::{
    activate_current, architecture_from_state, build_switched_state, capture_before,
    check_initialization, parse_stable_version, verify_current_backend, write_unit_origin,
};
use super::plan::InstallError;
use super::repository::Release;
use super::root::InstallRoot;
use super::state::{InstallState, StateServiceManager};
use super::transaction::Phase;
use crate::daemon_operations::Stage;
use crate::deployment::layout;
use crate::deployment::transaction::Protocol;

pub(crate) mod approval;
mod publication;
#[cfg(test)]
pub(crate) use publication::publish_staged;
pub(crate) use publication::rollback_staged;

/// 版本切换参数。
#[derive(Default)]
pub(crate) struct SwitchArgs {
    /// 允许在受管服务已停止时切换:不导出配置快照、不创建 `.lkb`。
    pub allow_no_backup: bool,
    /// 允许在升级期间替换非官方（`custom` / `drifted`）后端。
    pub accept_custom_backend: bool,
    /// 关闭本次升级前的按需官方对照探测。
    pub no_probe: bool,
    /// 目标发布来源（用于判定提交后的 `official_verification`；缺失时记为 `Unverified`）。
    pub provider_identity: Option<(super::repository::ProviderKind, String)>,
}

#[derive(Debug)]
pub(crate) enum SwitchOutcome {
    AwaitingTrialConfirmation,
    Committed {
        version: semver::Version,
        backup_id: Option<String>,
    },
    RolledBack {
        version: semver::Version,
        backup_id: Option<String>,
    },
    RollbackFailed {
        version: semver::Version,
        reason: String,
    },
}

/// 版本切换运行参数(测试可注入)。
pub(crate) struct SwitchOptions<'a, P: DocsProbe> {
    /// 配置导出 API 的 base URL。
    pub export_base_url: String,
    /// 读取 API token(生产从 `data/landscape_api_token` 读取)。
    pub token: &'a dyn Fn() -> Result<String, InstallError>,
    /// 交互确认(生产为 `/dev/tty`)。
    pub confirm: &'a dyn Fn(&str) -> Result<bool, InstallError>,
    pub health: &'a HealthOptions<P>,
}

fn require_still_stopped(
    manager: &dyn ServiceManager,
    active_before: bool,
) -> Result<(), InstallError> {
    if active_before || manager.is_active(ManagedService::LandscapeRouter)? {
        return Err(InstallError::Preflight(
            "Landscape started while preparing a switch without a backup. Retry to create a protection backup.".into(),
        ));
    }
    Ok(())
}

/// 版本切换流水线。目标资产在停止当前服务前全部下载完成;
/// systemd 环境由 `lkit` 停止/启动并做健康检查,失败时用 `.lkb` 回滚;
/// 无 systemd 环境要求用户在 `/dev/tty` 确认已自行停止实例。
pub(crate) async fn switch_version<P: DocsProbe>(
    root: &InstallRoot,
    state: &InstallState,
    release: Release,
    args: &SwitchArgs,
    manager: &dyn ServiceManager,
    options: &SwitchOptions<'_, P>,
) -> Result<SwitchOutcome, InstallError> {
    switch_input(
        root,
        state,
        ReleaseInput::Repository(Box::new(release), false),
        args,
        manager,
        options,
        None,
    )
    .await
}

async fn switch_input<P: DocsProbe>(
    root: &InstallRoot,
    state: &InstallState,
    input: ReleaseInput,
    args: &SwitchArgs,
    manager: &dyn ServiceManager,
    options: &SwitchOptions<'_, P>,
    approval: Option<&approval::RepositoryApproval>,
) -> Result<SwitchOutcome, InstallError> {
    let version = input.version()?;
    let from_version =
        lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
            InstallError::CorruptedState(format!("invalid active version: {error}"))
        })?;
    let trial = match &input {
        ReleaseInput::VerifiedPackage { trial, .. } => *trial,
        _ => None,
    };
    let same = version == from_version
        && matches!(&input, ReleaseInput::VerifiedPackage { same: true, .. });
    if (same || trial.is_some()) && args.allow_no_backup {
        return Err(InstallError::ParameterUsage(
            "release replacement and trial require a backup".into(),
        ));
    }
    match version.cmp(&from_version) {
        std::cmp::Ordering::Less => {
            return Err(InstallError::ParameterUsage(crate::tr!(
                crate::keys::SWITCH_DOWNGRADE_NOT_SUPPORTED,
                from_version = from_version,
                version = version
            )));
        }
        std::cmp::Ordering::Equal if same => {}
        std::cmp::Ordering::Equal => {
            return Err(InstallError::ParameterUsage(crate::tr!(
                crate::keys::SWITCH_TARGET_VERSION_ALREADY_ACTIVE
            )));
        }
        std::cmp::Ordering::Greater => {}
    }
    let architecture = architecture_from_state(state);
    check_initialization(root, state)?;
    let inspection = crate::deployment::legality::inspect_backend(root, state)?;
    if let Some(approval) = approval {
        approval.check_current(&inspection.disk_sha256)?;
    }
    let probe_allowed = crate::deployment::legality::probe_enabled(args.no_probe);
    let (backend_status, _) = crate::deployment::legality::evaluate_with_probe(
        &inspection,
        &from_version,
        architecture,
        probe_allowed,
    )
    .await;
    if !backend_status.is_official() && !args.accept_custom_backend {
        return Err(InstallError::UserRefused(format!(
            "current backend status is `{}` (not verified official mainline); pass `--accept-custom-backend` to replace it during upgrade, or run `lkit repair binary` first",
            backend_status.label()
        )));
    }

    let native = control::active();
    let is_systemd = native || state.service.manager == StateServiceManager::Systemd;
    let service_stopped = is_systemd && !manager.is_active(ManagedService::LandscapeRouter)?;
    if native
        && !service_stopped
        && inspection.status == crate::deployment::legality::BackendStatus::Drifted
    {
        crate::deployment::legality::verify_running_backend(manager, &inspection.disk_sha256)?;
    }
    if service_stopped && !args.allow_no_backup {
        return Err(InstallError::ServiceNotRunning(
            "the managed service is stopped; start it with `systemctl start landscape-router.service` and retry, or re-run with --allow-no-backup to switch without a configuration snapshot"
                .into(),
        ));
    }
    if service_stopped {
        eprintln!(
            "install: {}",
            crate::tr!(crate::keys::SWITCH_WARNING_SERVICE_STOPPED_NO_BACKUP)
        );
    } else if args.allow_no_backup {
        control::message(
            "--allow-no-backup ignored: running service receives a protection backup",
        )?;
        eprintln!(
            "install: {}",
            crate::tr!(crate::keys::SWITCH_WARNING_ALLOW_NO_BACKUP_IGNORED)
        );
    }

    let transaction =
        super::transaction::TransactionFile::new_switch(root, &from_version, &version)?;
    let mut transaction = transaction;
    transaction.no_backup = service_stopped;
    crate::deployment::transaction::workspace::select(&mut transaction);
    if native {
        transaction.select_protocol(if same || trial.is_some() {
            Protocol::ProtectedSwitch
        } else {
            Protocol::Switch
        });
        control::associate(&transaction)?;
    }
    super::transaction::begin(root, &transaction)?;
    let mut activated = false;
    let mut finalizing = false;

    let result: Result<(), InstallError> = async {
        super::transaction::workspace::prepare(root, &transaction)?;
        let provider = args
            .provider_identity
            .as_ref()
            .map(|(kind, location)| (*kind, location.as_str()));
        let prepared = input
            .stage_with_approval(root, &transaction, native, provider, approval)
            .await?;
        control::phase(Stage::Preparing)?;
        let candidate = native
            .then(|| publication::prepare_staged(root, &transaction))
            .transpose()?;
        if !service_stopped {
            use crate::backup::snapshot::{self, Purpose};
            transaction.backup = Some(
                snapshot::create(
                    root,
                    state,
                    &options.export_base_url,
                    options.token,
                    &crate::tr!(crate::keys::BACKUP_AUTO_REMARK_SWITCH),
                    Purpose::Protection {
                        manager,
                        expected_sha256: Some(&inspection.disk_sha256),
                    },
                )
                .await?,
            );
        }
        let unit_sha = if is_systemd {
            transaction.systemd_before =
                Some(capture_before(manager, ManagedService::LandscapeRouter)?);
            let backup_dir = layout::territory_backups_dir()
                .join(&transaction.transaction_id)
                .join("host/resolv.conf");
            let _ = super::resolv::backup(manager.resolv_conf(), &backup_dir)?;
            transaction.resolv_conf_backup = Some(format!(
                "backups/{}/host/resolv.conf",
                transaction.transaction_id
            ));
            if native {
                Some(
                    crate::release::artifacts::hash_file(
                        &root.canonical.join("service/landscape-router.service"),
                    )?
                    .0,
                )
            } else {
                Some(write_unit_origin(
                    root,
                    manager,
                    ManagedService::LandscapeRouter,
                    &manager.render_definition(ManagedService::LandscapeRouter, &root.canonical)?,
                )?)
            }
        } else {
            None
        };
        if native || !service_stopped {
            super::rollback::write_state_snapshot(root, &transaction.transaction_id, state)?;
        }
        if transaction.uses(Protocol::ProtectedSwitch) {
            super::trial::protect_activation(
                &transaction,
                &crate::network::takeover::current_boot_id()?,
            )?;
        }
        if native {
            super::repair_snapshot::sync_tree(
                &layout::territory_transactions_dir().join(&transaction.transaction_id),
            )?;
        }
        if let Some(approval) = approval {
            approval.check_staged(
                candidate.as_deref().ok_or_else(|| {
                    InstallError::Preflight("missing staged switch candidate".into())
                })?,
                &prepared,
            )?;
            let current = crate::deployment::legality::inspect_backend(root, state)?;
            approval.check_current(&current.disk_sha256)?;
            approval.pinned_frontend()?;
        }
        if service_stopped {
            require_still_stopped(
                manager,
                transaction
                    .systemd_before
                    .as_ref()
                    .is_some_and(|before| before.active),
            )?;
        }
        super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;

        if is_systemd {
            control::phase(Stage::Stopping)?;
            super::transaction::mark_phase(root, &transaction, Phase::Stopping)?;
            manager.stop_and_wait(
                ManagedService::LandscapeRouter,
                &(|| {
                    manager
                        .active_state(ManagedService::LandscapeRouter)
                        .map(|state| state != "active")
                        .unwrap_or(true)
                }),
            )?;
        } else {
            let accepted = (options.confirm)(&crate::tr!(
                crate::keys::SWITCH_CONFIRM_STOP_WITH_OWN_MANAGER
            ))?;
            if !accepted {
                return Err(InstallError::UserRefused(
                    "user refused to stop the running instance".into(),
                ));
            }
        }
        #[cfg(feature = "test-support")]
        control::checkpoint("switch-stopped")?;
        control::phase(Stage::Activating)?;
        transaction.begin_activation(root)?;
        activated = true;
        if native {
            #[cfg(feature = "test-support")]
            control::checkpoint("switch-before-publish")?;
            publication::activate_staged(root, &transaction)?;
        }
        activate_current(root, &version)?;
        #[cfg(feature = "test-support")]
        control::checkpoint("switch-activated")?;
        if is_systemd {
            manager.register(
                ManagedService::LandscapeRouter,
                &root.canonical.join("service/landscape-router.service"),
            )?;
            manager.enable(ManagedService::LandscapeRouter)?;
            #[cfg(feature = "test-support")]
            control::checkpoint("switch-before-start")?;
            transaction.permit_candidate_start(root)?;
            manager.start(ManagedService::LandscapeRouter)?;
            control::phase(Stage::Verifying)?;
            let pid = manager.main_pid(ManagedService::LandscapeRouter)?;
            if pid == 0 {
                return Err(InstallError::Systemd(
                    "service did not produce a main pid after start".into(),
                ));
            }
            let options = health::StartupOptions {
                ports: &options.health.ports,
                expected_pid: pid,
                docs: &options.health.docs,
                unit_state: Some(&(|| manager.active_state(ManagedService::LandscapeRouter).ok())),
                init_required: false,
                data_dir: &root.canonical.join("data"),
                startup_timeout: options.health.startup_timeout,
                stable_duration: options.health.stable_duration,
            };
            health::wait_for_startup(&options).await?;
            health::observe_stable(&options).await?;
        }
        let built = prepared.built;
        let mut new_state = build_switched_state(
            root,
            &version,
            prepared.archive,
            &built,
            state,
            &transaction.transaction_id,
            unit_sha,
        );
        new_state.assets.webserver.official_verification =
            Some(match args.provider_identity.as_ref() {
                Some((kind, location))
                    if built.decompressed_verified
                        && crate::deployment::legality::is_trusted_official_source(
                            *kind, location,
                        ) =>
                {
                    crate::deployment::state::OfficialVerification::Verified {
                        official_sha256: built.webserver_sha256.clone(),
                        source: Some(format!("{}:{location}", kind.key())),
                    }
                }
                _ => crate::deployment::state::OfficialVerification::Unverified,
            });
        input
            .verify_custom(&mut new_state, &options.export_base_url, options.token)
            .await?;
        if native {
            new_state.service.manager = state.service.manager;
        }
        #[cfg(feature = "test-support")]
        control::checkpoint("switch-before-state")?;
        if let Some(seconds) = trial {
            return super::trial::begin(root, &transaction, new_state, seconds);
        }
        super::state::write_state(root, &new_state)?;
        #[cfg(feature = "test-support")]
        control::checkpoint("switch-state-written")?;
        if native {
            // Once the decision is durable the saved directory can be discarded.
            // If persisting it fails, let recovery read the last durable phase.
            finalizing = true;
            super::transaction::mark_phase(root, &transaction, Phase::Finalizing)?;
            #[cfg(feature = "test-support")]
            control::checkpoint("switch-finalizing")?;
            cleanup_publication(root, &transaction)?;
        }
        super::transaction::mark_phase(root, &transaction, Phase::Committed)
    }
    .await;

    let backup_id = transaction
        .backup
        .as_ref()
        .map(|backup| backup.backup_id.clone());
    match result {
        Ok(()) if trial.is_some() => Ok(SwitchOutcome::AwaitingTrialConfirmation),
        Ok(()) => Ok(SwitchOutcome::Committed {
            version: version.clone(),
            backup_id,
        }),
        Err(error) => {
            if finalizing {
                return Err(error);
            }
            if is_systemd && activated {
                control::phase(Stage::RollingBack)?;
                let result = if transaction.backup.is_some() {
                    super::rollback::rollback_switch(
                        root,
                        &transaction,
                        state,
                        manager,
                        options.health,
                    )
                    .await
                } else {
                    super::rollback::rollback_no_backup(
                        root,
                        &transaction,
                        state,
                        manager,
                        options.health,
                    )
                    .await
                };
                match result {
                    Ok(()) => Ok(SwitchOutcome::RolledBack {
                        version: from_version,
                        backup_id,
                    }),
                    Err(rollback_error) => {
                        eprintln!(
                            "install: {}",
                            crate::tr!(
                                crate::keys::SWITCH_ROLLBACK_FAILED,
                                rollback_error = rollback_error
                            )
                        );
                        Ok(SwitchOutcome::RollbackFailed {
                            version: from_version,
                            reason: error.to_string(),
                        })
                    }
                }
            } else {
                if native && !activated {
                    // Preparing has no host changes; later stages restore captured state.
                    let persisted =
                        super::transaction::find_unfinished(root)?.ok_or_else(|| {
                            InstallError::CorruptedTransaction("missing switch transaction".into())
                        })?;
                    if recover_native(root, &persisted, manager, options.health)
                        .await
                        .is_err()
                    {
                        return Ok(SwitchOutcome::RollbackFailed {
                            version: from_version,
                            reason: error.to_string(),
                        });
                    }
                    return Err(error);
                }
                if !activated {
                    // 激活前失败:可能发生在停止服务阶段,服务状态可能已改变;
                    // 先按 systemd_before 恢复 unit 注册与 enabled/active 状态,再标记 failed。
                    let mut systemd_restored = true;
                    if let Some(before) = &transaction.systemd_before {
                        let unit_origin = root
                            .canonical
                            .join("service")
                            .join(manager.service_name(ManagedService::LandscapeRouter));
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
                                    crate::keys::SWITCH_ROLLBACK_FAILED,
                                    rollback_error = restore_error
                                )
                            );
                        }
                    }
                    let _ = super::transaction::mark_phase(root, &transaction, Phase::Failed);
                    if !systemd_restored {
                        // 服务状态恢复也失败:事务已终结且服务可能未恢复,
                        // 按自动恢复失败处理(退出码 6),不能按普通失败返回。
                        return Ok(SwitchOutcome::RollbackFailed {
                            version: from_version,
                            reason: error.to_string(),
                        });
                    }
                }
                Err(error)
            }
        }
    }
}

pub(crate) async fn build_staged(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
    release: &Release,
    official: bool,
) -> Result<super::artifacts::BuiltRelease, InstallError> {
    let scratch = layout::territory_transactions_dir()
        .join(&tx.transaction_id)
        .join("target");
    let staged = InstallRoot {
        install_root: scratch.clone(),
        canonical: scratch,
    };
    match super::rollback::resolve_in_root_releases_dir(root, false) {
        Ok(releases) => {
            let version = release.version.to_string();
            let existing = releases.join(&version);
            if super::artifacts::reuse_existing_release(&existing, release)?.is_some() {
                let copy = staged.canonical.join("releases").join(version);
                super::rollback::copy_tree_into(&existing, &copy)?;
                // A cache can predate daemon cleanup. Never carry another
                // transaction's marker into a new publication or edit the cache.
                match std::fs::remove_file(copy.join(publication::CANDIDATE_MARKER)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Err(InstallError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    super::artifacts::build_release_with_policy(&staged, release, official).await
}

pub(crate) fn cleanup_publication(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
) -> Result<(), InstallError> {
    if tx.from_version == tx.target_version {
        return super::trial::cleanup_original(root, tx);
    }
    publication::cleanup_publication(root, tx)
}
/// Strict cleanup: no live release is changed before activation, including caches.
pub(crate) fn cleanup_preparing(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
) -> Result<(), InstallError> {
    super::transaction::workspace::cleanup_preparing(root, tx)?;
    let dir = layout::territory_transactions_dir().join(&tx.transaction_id);
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(InstallError::Io(e)),
    }
    super::transaction::mark_phase(root, tx, Phase::Failed)
}
fn switch_state_matches(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
    manager: StateServiceManager,
) -> Result<bool, InstallError> {
    let Some(state) = super::state::read_state()? else {
        return Ok(false);
    };
    if state.last_transaction_id.as_ref() != Some(&tx.transaction_id) {
        return Ok(false);
    }
    if tx.target_version.as_ref() != Some(&state.active_version) || state.service.manager != manager
    {
        return Err(InstallError::CorruptedState(
            "switch commit identity mismatch".into(),
        ));
    }
    super::state::validate_activation(root, &state)?;
    Ok(true)
}

pub(crate) async fn recover_native<P: DocsProbe>(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
    manager: &dyn ServiceManager,
    health: &HealthOptions<P>,
) -> Result<(), InstallError> {
    match tx.phase {
        Phase::Preparing => cleanup_preparing(root, tx),
        Phase::Prepared | Phase::Stopping => {
            let snapshot = super::rollback::read_state_snapshot(root, &tx.transaction_id)?;
            if snapshot.service.manager != manager.kind() {
                return Err(InstallError::Preflight("recovery backend mismatch".into()));
            }
            if let Some(before) = &tx.systemd_before {
                manager.restore_before(
                    ManagedService::LandscapeRouter,
                    before,
                    &root.canonical.join("service/landscape-router.service"),
                )?;
            }
            if let Some(backup) = &tx.resolv_conf_backup {
                super::resolv::restore(manager.resolv_conf(), &layout::territory_relative(backup))?;
            }
            write_restored_enablement(root, tx)?;
            cleanup_preparing(root, tx)
        }
        Phase::Finalizing => {
            if switch_state_matches(root, tx, manager.kind())? {
                cleanup_publication(root, tx)?;
                super::transaction::mark_phase(root, tx, Phase::Committed)
            } else if tx.uses(Protocol::ProtectedSwitch) {
                // Trial confirmation persists the decision before the new state.
                super::trial::finalize(root, tx)
            } else {
                Err(InstallError::CorruptedState(
                    "missing switch state during finalization".into(),
                ))
            }
        }
        Phase::AwaitingTrialConfirmation
        | Phase::Activating
        | Phase::Verifying
        | Phase::RollingBack => {
            if tx.phase == Phase::AwaitingTrialConfirmation
                && super::trial::active(
                    tx,
                    &crate::network::takeover::current_boot_id()?,
                    chrono::Utc::now(),
                )
            {
                return Ok(());
            }
            let snapshot = super::rollback::read_state_snapshot(root, &tx.transaction_id)?;
            if snapshot.service.manager != manager.kind() {
                return Err(InstallError::Preflight("recovery backend mismatch".into()));
            }
            if tx.no_backup {
                super::rollback::rollback_no_backup(root, tx, &snapshot, manager, health).await
            } else {
                super::rollback::rollback_switch(root, tx, &snapshot, manager, health).await
            }
        }
        _ => Err(InstallError::CorruptedTransaction(
            "unexpected switch recovery phase".into(),
        )),
    }
}

/// Persist the effective service fact after all pre-activation recovery succeeds.
/// This does not create a new installation commit or replace its version identity.
pub(super) fn write_restored_enablement(
    root: &InstallRoot,
    tx: &super::transaction::TransactionFile,
) -> Result<(), InstallError> {
    let Some(before) = &tx.systemd_before else {
        return Ok(());
    };
    let previous = super::state::load_state(root)?.ok_or_else(|| {
        InstallError::CorruptedState(
            "installation state disappeared during service recovery".into(),
        )
    })?;
    let boot = if before.systemd_links.is_some() {
        crate::network::takeover::current_boot_id()?
    } else {
        String::new()
    };
    let restored = restored_enablement_state(&previous, before, &boot)?;
    super::state::write_state(root, &restored)
}

fn restored_enablement_state(
    previous: &InstallState,
    before: &super::manager::ServiceBefore,
    boot_id: &str,
) -> Result<InstallState, InstallError> {
    before.validate_for_backend(previous.service.manager)?;
    let mut restored = previous.clone();
    restored.service.enabled = before.enablement().enabled_for_boot(boot_id);
    Ok(restored)
}

pub(crate) fn authorize_repository_switch(
    status: crate::deployment::legality::BackendStatus,
    current: &semver::Version,
    target: &semver::Version,
    accept_custom_backend: bool,
) -> Result<(), InstallError> {
    if target < current {
        return Err(InstallError::ParameterUsage(crate::tr!(
            crate::keys::SWITCH_DOWNGRADE_NOT_SUPPORTED,
            from_version = current,
            version = target
        )));
    }
    if status.is_official() || (target > current && accept_custom_backend) {
        return Ok(());
    }
    if target == current {
        return Err(InstallError::UserRefused("same-version switch requires a verified official backend; run lkit repair binary first".into()));
    }
    Err(InstallError::UserRefused(format!(
        "current backend status is {}. Pass --accept-custom-backend to replace it during upgrade or run lkit repair binary first",
        status.label()
    )))
}

fn systemd_logical_lines(definition: &str) -> Vec<String> {
    let mut logical = Vec::new();
    let mut current = String::new();
    let mut continuing = false;
    for raw in definition.lines() {
        let trimmed_start = raw.trim_start();
        if trimmed_start.starts_with('#') || trimmed_start.starts_with(';') {
            continue;
        }
        let line = raw.trim_end_matches('\r');
        let has_continuation = line.ends_with('\\');
        let piece = if has_continuation {
            &line[..line.len() - 1]
        } else {
            line
        };
        if continuing {
            current.push(' ');
            current.push_str(piece.trim());
        } else {
            current.push_str(piece.trim());
        }
        if has_continuation {
            continuing = true;
        } else {
            let done = std::mem::take(&mut current);
            if !done.is_empty() {
                logical.push(done);
            }
            continuing = false;
        }
    }
    if !current.is_empty() {
        logical.push(current);
    }
    logical
}

pub(crate) fn has_startup_check(kind: StateServiceManager, definition: &str) -> bool {
    let invokes_check = |command: &str, override_argv0: bool| {
        let mut words = command.split_whitespace();
        let Some(exe) = words.next() else {
            return false;
        };
        if override_argv0 {
            words.next();
        }
        exe.rsplit('/').next() == Some("lkit") && words.eq(["network", "startup-check"])
    };
    let mut in_start_section = false;
    let mut required = false;
    if kind == StateServiceManager::Systemd {
        for line in systemd_logical_lines(definition) {
            let line = line.trim();
            if line.starts_with('[') {
                in_start_section = line == "[Service]";
            } else if in_start_section
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == "ExecStartPre"
            {
                let value = value.trim();
                if value.is_empty() {
                    required = false;
                    continue;
                }
                let command = value.trim_start_matches(['-', '+', '!', '@', ':']);
                let prefixes = &value[..value.len() - command.len()];
                required |=
                    !prefixes.contains('-') && invokes_check(command, prefixes.contains('@'));
            }
        }
        return required;
    }
    for line in definition.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Only the managed script's start path can gate the router process.
        match (kind, line) {
            (StateServiceManager::Openrc, "start() {" | "start_pre() {")
            | (StateServiceManager::Sysvinit, "start)") => in_start_section = true,
            (_, "}" | ";;") => in_start_section = false,
            _ => {}
        }
        if !in_start_section {
            continue;
        }
        if line.split_whitespace().next().is_some_and(|word| {
            matches!(
                word.rsplit('/').next(),
                Some("start-stop-daemon" | "landscape-webserver")
            )
        }) {
            return false;
        }
        let Some((command, on_failure)) = line.split_once("||") else {
            continue;
        };
        let mut words = on_failure.trim().trim_end_matches(';').split_whitespace();
        if invokes_check(command, false)
            && matches!(words.next(), Some("exit" | "return"))
            && words
                .next()
                .is_some_and(|code| code.parse::<u8>().is_ok_and(|n| n > 0))
            && words.next().is_none()
        {
            return true;
        }
    }
    required
}

/// Called with the installation lock held on the daemon's operation thread.
pub(crate) async fn run_operation(
    runtime: &crate::deployment::runtime::InstallRuntime,
    record: &crate::daemon_operations::Record,
) -> Result<u8, InstallError> {
    use crate::deployment::plan::TargetVersion;
    let args = record
        .switch
        .as_ref()
        .ok_or_else(|| InstallError::ParameterUsage("missing switch parameters".into()))?;
    let root = super::root::normalize_install_root(std::path::Path::new(&record.install_root))?;
    let installed = super::state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation".into()))?;
    if installed.active_version != args.from_version
        || crate::daemon_operations::installation_identity(&installed)? != args.state_identity
    {
        return Err(InstallError::Preflight(
            "installation state changed since submission".into(),
        ));
    }
    let ports: Vec<_> = runtime
        .health_ports
        .iter()
        .map(|p| (p.protocol, p.port))
        .collect();
    let manager = runtime.service_manager.as_ref();
    if manager.kind() != installed.service.manager
        || !matches!(
            manager.probe(),
            super::manager::Availability::Available { .. }
        )
    {
        return Err(InstallError::Preflight(
            "matching service backend is unavailable".into(),
        ));
    }
    let origin = root.canonical.join("service/landscape-router.service");
    if !matches!(manager.query_registration(ManagedService::LandscapeRouter)?, super::manager::SystemRegistration::Symlink { target } if target == origin)
    {
        return Err(InstallError::Preflight(
            "service registration is not owned by this installation".into(),
        ));
    }
    let definition = std::fs::read_to_string(&origin).map_err(InstallError::Io)?;
    manager.validate_definition(
        ManagedService::LandscapeRouter,
        &definition,
        &root.canonical,
    )?;
    if record.custom.as_ref().is_some_and(|a| a.trial.is_some()) {
        crate::network::takeover::require_recovery_daemon(runtime)?;
        if runtime.test_runtime_path.is_none() && !has_startup_check(manager.kind(), &definition) {
            return Err(InstallError::Preflight("Landscape service definition lacks the recovery startup check; run lkit repair service before --trial".into()));
        }
    }
    if installed.service.definition_sha256.as_deref()
        != Some(super::artifacts::hash_str(&definition).as_str())
        && !args.accept_service_change
    {
        return Err(InstallError::ParameterUsage(
            "service definition changed; use --accept-service-change".into(),
        ));
    }
    check_initialization(&root, &installed)?;
    let inspection = crate::deployment::legality::inspect_backend(&root, &installed)?;
    if let Some(approval) = &args.approval {
        approval.check_current(&inspection.disk_sha256)?;
    }
    let authorized_drift = inspection.status == crate::deployment::legality::BackendStatus::Drifted
        && record
            .custom
            .as_ref()
            .map_or(args.accept_custom_backend, |a| a.accept_drift);
    if authorized_drift {
        let pid = if manager.is_active(ManagedService::LandscapeRouter)? {
            manager.main_pid(ManagedService::LandscapeRouter)?
        } else {
            0
        };
        super::process::check_replacement_conflicts(
            &root.canonical,
            &installed,
            &ports,
            pid,
            &inspection.disk_sha256,
        )?;
    } else {
        super::process::check_conflicts(&root.canonical, &installed, &ports)?;
    }
    super::preflight::run_preflight(
        &root.canonical,
        Some(&installed),
        authorized_drift,
        runtime,
        false,
    )?;
    let (input, provider_identity) = if let Some(a) = &record.custom {
        if inspection.status == crate::deployment::legality::BackendStatus::Drifted
            && !a.accept_drift
        {
            return Err(InstallError::UserRefused(
                "backend drift requires --accept-drift".into(),
            ));
        }
        (ReleaseInput::custom(record)?, None)
    } else {
        let current_version = lkit_repository::parse_deploy_version(&installed.active_version)
            .map_err(|error| {
                InstallError::CorruptedState(format!("invalid active version: {error}"))
            })?;
        let architecture = architecture_from_state(&installed);
        let choice = match &args.repository {
            Some(choice) => choice.clone(),
            None => super::config::resolve_default_choice()?,
        };
        let spec = choice.resolve()?;
        let provider = super::repository::provider_for(spec.kind, &spec.location)?;
        let release = match TargetVersion::parse(&args.target)? {
            TargetVersion::Latest => provider
                .latest(architecture)
                .await?
                .ok_or(InstallError::NoStableVersion)?,
            TargetVersion::Version(version) => provider.release(&version, architecture).await?,
        };
        if let Some(approval) = &args.approval {
            if release.version.to_string() != args.target {
                return Err(InstallError::UserRefused(
                    "Repository returned a different version. Preview and confirm the upgrade again.".into(),
                ));
            }
            approval.check_release(installed.assets.webserver.architecture, &release)?;
        }
        control::resolved_version(&release.version.to_string())?;
        if release.version <= current_version {
            let (backend_status, _) = crate::deployment::legality::evaluate_with_probe(
                &inspection,
                &current_version,
                architecture,
                crate::deployment::legality::probe_enabled(args.no_probe),
            )
            .await;
            authorize_repository_switch(
                backend_status,
                &current_version,
                &release.version,
                args.accept_custom_backend,
            )?;
            crate::commands::existing::same_version_install(
                args.accept_service_change,
                false,
                &root,
                &installed,
                args.repository.as_ref().map(|_| spec),
                manager,
            )
            .await?;
            return Ok(0);
        }
        (
            ReleaseInput::Repository(Box::new(release), args.official_frontend),
            Some((provider.kind(), provider.location().to_owned())),
        )
    };
    let health = runtime.health_options()?;
    let data = root.canonical.join("data");
    let options = SwitchOptions {
        export_base_url: runtime.export_base_url.clone(),
        token: &|| {
            crate::backup::export::read_api_token(
                &data.join("landscape_api_token"),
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
    match switch_input(
        &root,
        &installed,
        input,
        &SwitchArgs {
            allow_no_backup: args.allow_no_backup,
            accept_custom_backend: args.accept_custom_backend,
            no_probe: record.custom.is_some() || args.no_probe,
            provider_identity,
        },
        manager,
        &options,
        args.approval.as_ref(),
    )
    .await?
    {
        SwitchOutcome::Committed { .. } | SwitchOutcome::AwaitingTrialConfirmation => Ok(0),
        SwitchOutcome::RolledBack { .. } => Ok(5),
        SwitchOutcome::RollbackFailed { .. } => Ok(6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switch_without_backup_rejects_service_started_during_preparation() {
        let work = crate::package::Work::new().unwrap();
        let manager = crate::workflows::repair::tests::FakeManager::new(
            &work.0,
            StateServiceManager::Systemd,
        );
        assert!(require_still_stopped(&manager, false).is_err());
        assert!(manager.is_active(ManagedService::LandscapeRouter).unwrap());
        manager.stop(ManagedService::LandscapeRouter).unwrap();
        assert!(require_still_stopped(&manager, true).is_err());
        require_still_stopped(&manager, false).unwrap();
    }

    #[test]
    fn trial_needs_a_running_daemon_enabled_at_boot() {
        use crate::network::takeover::require_recovery_service;
        let work = crate::package::Work::new().unwrap();
        for kind in [
            StateServiceManager::Systemd,
            StateServiceManager::Openrc,
            StateServiceManager::Sysvinit,
        ] {
            let manager = crate::workflows::repair::tests::FakeManager::new(&work.0, kind);
            require_recovery_service(&manager).unwrap();
            manager.disable(ManagedService::LkitDaemon).unwrap();
            assert!(require_recovery_service(&manager).is_err());
            manager.enable(ManagedService::LkitDaemon).unwrap();
            manager.stop(ManagedService::LkitDaemon).unwrap();
            assert!(require_recovery_service(&manager).is_err());
        }
    }

    #[test]
    fn trial_requires_an_effective_systemd_pre_start_check() {
        let check = "/usr/local/bin/lkit network startup-check";
        let valid = |unit: &str| has_startup_check(StateServiceManager::Systemd, unit);
        for prefix in [
            "# ExecStartPre=",
            "; ExecStartPre=",
            "ExecStartPre=-",
            "ExecStartPre=!-",
            "ExecStart=",
            "ExecStartPre=echo ",
        ] {
            assert!(!valid(&format!("[Service]\n{prefix}{check}")));
        }
        assert!(!valid(&format!("[Unit]\nExecStartPre={check}")));
        assert!(!valid(&format!(
            "[Service]\nExecStartPre={check}\nExecStartPre=  "
        )));
        assert!(!valid(&format!(
            "[Service]\nExecStart=/bin/true \\\nExecStartPre={check}"
        )));
        assert!(!valid(&format!(
            "[Service]\nExecStart=/bin/true \\\n# comment does not break continuation\nExecStartPre={check}"
        )));
        assert!(valid(
            "[Service]\nExecStartPre=/usr/local/bin/lkit \\\n  network startup-check"
        ));
        for prefix in ["", "+", "!", "@/usr/local/bin/lkit "] {
            assert!(valid(&format!(
                "[Service]\nExecStartPre=\nExecStartPre = {prefix}{check}\nExecStartPre=/bin/true\n[Install]\nExecStartPre="
            )));
        }
    }

    #[test]
    fn trial_requires_shell_startup_check_failure_to_abort() {
        for (kind, start, abort) in [
            (StateServiceManager::Openrc, "start() {", "return 1"),
            (StateServiceManager::Sysvinit, "start)", "exit 1"),
        ] {
            let check = "/usr/local/bin/lkit network startup-check";
            let valid = |line: &str| has_startup_check(kind, &format!("{start}\n  {line}"));
            assert!(valid(&format!("{check} || {abort}")));
            assert!(!valid(&format!("# {check} || {abort}")));
            assert!(!valid(&format!(";;\nstop)\n{check} || {abort}")));
            assert!(!valid(&format!(
                "start-stop-daemon --start\n{check} || {abort}"
            )));
            assert!(!valid(&format!(
                "/sbin/start-stop-daemon --start\n{check} || {abort}"
            )));
            assert!(!valid(&format!(
                "/opt/landscape/current/landscape-webserver\n{check} || {abort}"
            )));
            for suffix in ["", " || true", " || :", " || exit 0"] {
                assert!(!valid(&format!("{check}{suffix}")));
            }
        }
    }

    #[test]
    fn same_version_switch_requires_official_even_with_replacement_authorization() {
        use crate::deployment::legality::BackendStatus;
        let current = semver::Version::new(1, 0, 0);
        let higher = semver::Version::new(2, 0, 0);
        assert!(
            authorize_repository_switch(BackendStatus::Custom, &higher, &current, true).is_err()
        );
        for status in [
            BackendStatus::Custom,
            BackendStatus::CustomUnverified,
            BackendStatus::Drifted,
        ] {
            assert!(authorize_repository_switch(status, &current, &current, true).is_err());
            assert!(authorize_repository_switch(status, &current, &higher, false).is_err());
            assert!(authorize_repository_switch(status, &current, &higher, true).is_ok());
        }
        assert!(
            authorize_repository_switch(BackendStatus::Official, &current, &current, false).is_ok()
        );
    }

    #[test]
    fn early_recovery_updates_expired_runtime_enablement_without_replacing_commit() {
        use super::super::manager::{
            Registration, RegistrationKind, ServiceBefore, SystemdStartupLinks,
        };
        use super::super::state::{
            ArchiveAsset, Assets, InitStatus, InitializationState, ServiceState, StateArchitecture,
            WebserverAsset,
        };
        let previous = InstallState {
            schema_version: super::super::state::STATE_SCHEMA_VERSION,
            layout_version: super::super::state::STATE_LAYOUT_VERSION,
            install_root: "/fixture/installation".into(),
            canonical_install_root: "/fixture/installation".into(),
            active_version: "1.2.3".into(),
            assets: Assets {
                webserver: WebserverAsset {
                    architecture: StateArchitecture::X86_64,
                    sha256: "a".repeat(64),
                    size: 5,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: ArchiveAsset {
                    sha256: "b".repeat(64),
                    size: 7,
                },
            },
            frontend: None,
            initialization: InitializationState {
                status: InitStatus::Complete,
                lock_present: true,
                initialized_at: Some(chrono::Utc::now()),
            },
            service: ServiceState {
                manager: StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: Some("c".repeat(64)),
            },
            last_transaction_id: Some(uuid::Uuid::now_v7().to_string()),
            committed_at: Some(chrono::Utc::now()),
        };
        let boot = "11111111-1111-4111-8111-111111111111";
        let next = "22222222-2222-4222-8222-222222222222";
        let mut before = ServiceBefore {
            registration: Registration {
                kind: RegistrationKind::Symlink,
                target: Some("/fixture/installation/service/landscape-router.service".into()),
            },
            enabled: true,
            active: true,
            systemd_links: Some(SystemdStartupLinks {
                version: 1,
                boot_id: boot.into(),
                persistent: vec![],
                runtime: vec!["multi-user.target.wants".into()],
            }),
        };
        assert_eq!(
            restored_enablement_state(&previous, &before, boot).unwrap(),
            previous
        );
        let restored = restored_enablement_state(&previous, &before, next).unwrap();
        let mut expected = previous.clone();
        expected.service.enabled = false;
        assert_eq!(
            restored, expected,
            "only the expired enablement fact changes"
        );
        before.systemd_links = None;
        assert_eq!(
            restored_enablement_state(&previous, &before, next).unwrap(),
            previous,
            "legacy snapshots have no evidence of runtime expiry"
        );
    }
    #[test]
    fn cleanup_failure_keeps_switch_transaction_recoverable() {
        let temp =
            std::env::temp_dir().join(format!("lkit-switch-cleanup-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&temp).unwrap();
        let _guard = layout::test_territory(&temp.join("territory"));
        let root = super::super::root::normalize_install_root(&temp.join("landscape")).unwrap();
        let mut tx = super::super::transaction::TransactionFile::new_switch(
            &root,
            &semver::Version::new(1, 0, 0),
            &semver::Version::new(2, 0, 0),
        )
        .unwrap();
        tx.schema_version = 8;
        super::super::transaction::begin(&root, &tx).unwrap();
        let dir = layout::territory_transactions_dir().join(&tx.transaction_id);
        std::fs::write(&dir, b"obstruction").unwrap();
        assert!(cleanup_preparing(&root, &tx).is_err());
        assert!(
            super::super::transaction::find_unfinished(&root)
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(&dir).unwrap();
        cleanup_preparing(&root, &tx).unwrap();
        assert!(
            super::super::transaction::find_unfinished(&root)
                .unwrap()
                .is_none()
        );
    }
}
