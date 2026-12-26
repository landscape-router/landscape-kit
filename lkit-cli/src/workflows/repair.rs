use std::path::Path;

use crate::deployment::transaction::Protocol;
use chrono::Utc;

use super::artifacts::{WEBSERVER_BINARY, hash_file, hash_str, verify_host_binary};
use super::health::{DocsProbe, HealthOptions, StartupOptions};
use super::manager::{ManagedService, ServiceManager};
use super::operation_control as control;
use super::pipeline;
use super::plan::InstallError;
use super::repository::{Architecture, Release, ReleaseProvider};
use super::rollback;
use super::root::InstallRoot;
use super::state::{
    ArchiveAsset, FrontendOrigin, FrontendState, InitStatus, InstallState, StateArchitecture,
    StateServiceManager,
};
use super::transaction::{Phase, StaticBackupRef, TransactionFile};
use crate::backup::snapshot::{self, Purpose};
use crate::daemon_operations::Stage;
use crate::deployment::{config::FrontendChange, layout, legality};

#[derive(Debug)]
pub(crate) enum RepairOutcome {
    Committed,
    RolledBack,
    RollbackFailed { reason: String },
}

pub(crate) struct BinaryRepairOptions<'a, P: DocsProbe> {
    pub export_base_url: String,
    pub token: &'a dyn Fn() -> Result<String, InstallError>,
    pub approved_sha256: Option<&'a str>,
    pub health: &'a HealthOptions<P>,
}

/// 校验新来源的落盘后端与状态记录完全一致(解压后比对)。
fn verify_backend_identity(
    built: &super::artifacts::BuiltRelease,
    state: &InstallState,
) -> Result<(), InstallError> {
    if built.webserver_sha256 != state.assets.webserver.sha256
        || built.webserver_size != state.assets.webserver.size
    {
        return Err(InstallError::UserRefused(
            "the new repository provides a different backend binary than the recorded installation; refusing to switch source"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn static_provider(
    repository: Option<&super::plan::RepositoryChoice>,
    official: bool,
) -> Result<ReleaseProvider, InstallError> {
    let spec = match repository {
        Some(choice) => choice.clone().resolve()?,
        None if official => crate::daemon_operations::frontend::official_repository(None)?,
        None => super::config::resolve_default_choice()?.resolve()?,
    };
    Ok(super::repository::provider_for(spec.kind, &spec.location)?)
}

/// 纯静态页面修复:不停止 Landscape、不创建 `.lkb`,也不做任何运行态检查。
/// 静态文件由运行中的 Landscape 热加载,因此只需备份现有 `static/`、
/// 原子替换为目标静态内容并提交状态;失败时从备份恢复。
///
/// 意图驱动:配置了激活的自定义前端源且未指定 `--official` 时,重新拉取该前端源
/// 的 latest/stable 并应用;否则恢复所选仓库的页面。仓库路径成功后刷新版本目录
/// `static.zip` 并更新 state 中的 static archive 身份(可修复恢复/手工替换造成的
/// 身份漂移)。下载物仍与其解析来源的元数据严格校验,不再以 state 身份为门槛,
/// 因此 `repair static` 在任何状态下都可用。
///
/// 前端源解析是**宽容**的:config.toml 损坏、缺失或 active 指向不存在的 id 时一律
/// 按所选仓库修复处理。显式 `--repository` 在配置损坏时仍能绕过配置工作。
pub(crate) async fn repair_static(
    root: &InstallRoot,
    provider: &ReleaseProvider,
    state: &InstallState,
    official: bool,
) -> Result<(), InstallError> {
    repair_static_inner(root, provider, state, official, None).await
}

async fn repair_static_inner(
    root: &InstallRoot,
    provider: &ReleaseProvider,
    state: &InstallState,
    official: bool,
    config_fingerprint: Option<&str>,
) -> Result<(), InstallError> {
    let architecture = architecture_from_state(state);
    let active = lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
        InstallError::CorruptedState(format!(
            "invalid active version {:?}: {error}",
            state.active_version
        ))
    })?;
    let custom_source = if official {
        None
    } else {
        crate::deployment::config::resolve_active_frontend_lenient()
    };
    let mut transaction = TransactionFile::new_repair_static(root)?;
    transaction.select_protocol(Protocol::AssetRepair);
    crate::deployment::transaction::workspace::select(&mut transaction);
    control::associate(&transaction)?;
    super::transaction::begin(root, &transaction)?;
    let live_static = root.canonical.join("current/static");
    let mut activated = false;

    let result: Result<(), InstallError> = async {
        let tx_dir = tx_dir(root, &transaction);
        std::fs::create_dir_all(&tx_dir).map_err(InstallError::Io)?;
        let new_static = tx_dir.join("static");
        let backup_dir = tx_dir.join("static-backup");
        // 解耦后端官方仓库查询：仅发布仓库路径请求后端 Release；激活自定义前端源时
        // 直接拉取该前端源，支持开发版 prerelease 后端与离线/不可达后端仓库。
        let (repository_release, applied_frontend) = control::download(async {
            if let Some(source) = custom_source.as_ref() {
                let frontend_state = crate::frontend::fetch_from_source(source, &active, &tx_dir)
                    .await
                    .map_err(|error| {
                        InstallError::FrontendSource(format!(
                            "{error}; use `lkit repair static --official` to restore the official frontend pages"
                        ))
                    })?;
                Ok((None, frontend_state))
            } else {
                let release = provider.release(&active, architecture).await?;
                pipeline::fetch_static_asset(&release, &tx_dir).await?;
                let frontend_state = super::input::repository_frontend(
                    &new_static, &release, Some((provider.kind(), provider.location())),
                )?;
                Ok((Some(release), frontend_state))
            }
        })
        .await?;
        let from_repository = repository_release.is_some();
        control::phase(Stage::Preparing)?;
        let workspace = super::transaction::workspace::prepare(root, &transaction)?;
        let staged_static = workspace.join("static-new");
        rollback::copy_tree_into(&new_static, &staged_static)?;
        super::repair_snapshot::sync_tree(&staged_static)?;
        rollback::copy_tree_into(&live_static, &backup_dir)?;
        transaction.static_backup = Some(StaticBackupRef {
            path: format!("transactions/{}/static-backup", transaction.transaction_id),
            target: format!("releases/{}/static", state.active_version),
        });
        let change = config_fingerprint.map(|fp| FrontendChange::prepare(fp, None)).transpose()?;
        let change = super::repair_snapshot::save(root, &transaction, state, change)?;
        super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;

        control::phase(Stage::Activating)?;
        super::transaction::mark_phase(root, &transaction, Phase::Activating)?;
        activated = true;
        if from_repository {
            refresh_version_static_zip(root, &state.active_version, &tx_dir.join("static.zip"))?;
        }
        #[cfg(not(feature = "test-support"))]
        crate::frontend::replace_static_dir(&root.canonical.join("current"), &staged_static)?;
        #[cfg(feature = "test-support")]
        {
            let replaced = workspace.join("static-replaced");
            std::fs::rename(&live_static, &replaced)?;
            crate::frontend::sync_parents(&live_static, &replaced)?;
            control::checkpoint("static-removed")?;
            std::fs::rename(&staged_static, &live_static).map_err(|error| {
                let _ = std::fs::rename(&replaced, &live_static);
                InstallError::Io(error)
            })?;
            crate::frontend::sync_parents(&staged_static, &live_static)?;
            control::checkpoint("static-installed")?;
        }
        let mut updated = state.clone();
        if let Some(release) = repository_release.as_ref() {
            updated.assets.static_archive = ArchiveAsset {
                sha256: release.assets.static_archive.sha256.clone(),
                size: release.assets.static_archive.size,
            };
        }
        updated.frontend = Some(applied_frontend);
        updated.last_transaction_id = Some(transaction.transaction_id.clone());
        updated.committed_at = Some(Utc::now());
        super::state::write_state(root, &updated)?;
        #[cfg(feature = "test-support")]
        control::checkpoint("static-state-written")?;
        if let Some(change) = change {
            change.apply()?;
        }
        super::transaction::mark_phase(root, &transaction, Phase::Committed)?;
        if from_repository && custom_source.is_some() {
            eprintln!(
                "repair: {}",
                crate::tr!(crate::keys::REPAIR_STATIC_OFFICIAL_REAPPLY_NOTE)
            );
        }
        Ok(())
    }
    .await;

    match result {
        Ok(()) => Ok(()),
        Err(error) if activated => {
            control::phase(Stage::RollingBack)?;
            super::repair_snapshot::restore(root, &transaction)?;
            Err(error)
        }
        Err(error) => {
            cleanup_preparing(root, &transaction)?;
            Err(error)
        }
    }
}

/// 官方路径成功后,把本次下载校验过的官方 `static.zip` 刷新到版本目录,修复
/// 恢复/手工替换造成的身份漂移。经同目录临时文件 + rename 原子完成。
fn refresh_version_static_zip(
    root: &InstallRoot,
    active_version: &str,
    downloaded: &Path,
) -> Result<(), InstallError> {
    let target = root
        .canonical
        .join("releases")
        .join(active_version)
        .join("static.zip");
    let tmp = target.with_extension("zip.tmp");
    std::fs::copy(downloaded, &tmp).map_err(InstallError::Io)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(&tmp, &target)?;
    rollback::sync_directory(target.parent().unwrap())
}

fn restore_static(live_static: &Path, tx_dir: &Path) -> Result<(), InstallError> {
    let _ = std::fs::remove_dir_all(live_static);
    rollback::copy_tree_into(&tx_dir.join("static-backup"), live_static)
}

async fn official_target(
    provider: &ReleaseProvider,
    version: &semver::Version,
    arch: Architecture,
) -> Result<Release, InstallError> {
    match provider.release(version, arch).await {
        Err(super::repository::RepositoryError::VersionUnavailable { .. }) => {
            Err(InstallError::UserRefused(format!(
                "no official release exists for {version}. Use lkit update --accept-custom-backend, restore a trusted .lkb backup or reinstall"
            )))
        }
        result => Ok(result?),
    }
}

fn release_disk_hash(release: &Release) -> Option<&str> {
    let binary = &release.assets.webserver;
    match binary.encoding {
        super::repository::AssetEncoding::Identity => Some(&binary.sha256),
        super::repository::AssetEncoding::Zstd => binary.sha256_decompressed.as_deref(),
    }
}

fn replacement_requires_approval(status: legality::BackendStatus, trusted: bool) -> bool {
    status == legality::BackendStatus::Drifted || (trusted && !status.is_official())
}

/// CLI approval is bound to the current bytes. A queued confirmation cannot be
/// reused after the executable changes outside lkit.
pub(crate) async fn replacement_approval(
    root: &InstallRoot,
    installed: &InstallState,
    repository: Option<&crate::deployment::plan::RepositoryChoice>,
    yes: bool,
) -> Result<Option<String>, InstallError> {
    let Ok(version) = lkit_repository::parse_stable_version(&installed.active_version) else {
        return Ok(None);
    };
    let inspection = legality::inspect_backend(root, installed)?;
    if yes {
        return Ok(Some(inspection.disk_sha256));
    }
    if crate::interaction::interactive::is_non_interactive() || inspection.status.is_official() {
        return Ok(None);
    }
    let source = match repository {
        Some(choice) => choice.clone(),
        None => crate::deployment::config::resolve_default_choice()?,
    }
    .resolve()?;
    let provider = super::repository::provider_for(source.kind, &source.location)?;
    let trusted = legality::is_trusted_official_source(provider.kind(), provider.location());
    if !replacement_requires_approval(inspection.status, trusted) {
        return Ok(None);
    }
    let replacement = if trusted {
        let release =
            official_target(&provider, &version, architecture_from_state(installed)).await?;
        if release_disk_hash(&release) == Some(&inspection.disk_sha256) {
            return Ok(None);
        }
        "official build"
    } else {
        "build recorded by the installation"
    };
    if !crate::interaction::interactive::confirm(&format!(
        "Replace the {} backend {} with the {replacement} for {version} and restart Landscape?",
        inspection.status.label(),
        inspection.disk_sha256
    ))? {
        return Err(InstallError::UserRefused(
            "backend replacement declined".into(),
        ));
    }
    Ok(Some(inspection.disk_sha256))
}

fn require_unchanged_binary(actual: &str, expected: &str) -> Result<(), InstallError> {
    if actual != expected {
        return Err(InstallError::UserRefused(
            "the active backend changed since confirmation; confirm its current disk digest and retry"
                .into(),
        ));
    }
    Ok(())
}

fn promote_metadata(
    root: &InstallRoot,
    state: &InstallState,
    inspection: &legality::BackendInspection,
    source: String,
) -> Result<(), InstallError> {
    let version = lkit_repository::parse_stable_version(&state.active_version)
        .map_err(crate::strict_tar::invalid)?;
    let mut tx = TransactionFile::new_repair_binary(root, &version)?;
    tx.select_protocol(Protocol::VerifyBackend);
    control::associate(&tx)?;
    super::transaction::begin(root, &tx)?;
    let mut updated = state.clone();
    let binary = &mut updated.assets.webserver;
    if binary.sha256 != inspection.disk_sha256 {
        binary.build_id = None;
        binary.commit = None;
    }
    binary.sha256 = inspection.disk_sha256.clone();
    binary.size = inspection.disk_size;
    binary.official_verification = Some(super::state::OfficialVerification::Verified {
        official_sha256: inspection.disk_sha256.clone(),
        source: Some(source),
    });
    updated.last_transaction_id = Some(tx.transaction_id.clone());
    updated.committed_at = Some(Utc::now());
    super::state::write_state(root, &updated)?;
    super::transaction::mark_phase(root, &tx, Phase::Committed)
}

pub(crate) fn recover_promotion(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    let installed = super::state::load_state(root)?
        .ok_or_else(|| InstallError::Preflight("missing promotion state".into()))?;
    let published = installed.last_transaction_id.as_ref() == Some(&tx.transaction_id);
    if published
        && (Some(&installed.active_version) != tx.target_version.as_ref()
            || !legality::inspect_backend(root, &installed)?
                .status
                .is_official())
    {
        return Err(InstallError::CorruptedTransaction(
            "promotion state does not match the active backend".into(),
        ));
    }
    super::transaction::mark_phase(
        root,
        tx,
        if published {
            Phase::Committed
        } else {
            Phase::Failed
        },
    )
}

pub(crate) async fn repair_binary<P: DocsProbe>(
    root: &InstallRoot,
    provider: &ReleaseProvider,
    state: &InstallState,
    manager: &dyn ServiceManager,
    options: &BinaryRepairOptions<'_, P>,
) -> Result<RepairOutcome, InstallError> {
    let architecture = architecture_from_state(state);
    let active = lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
        InstallError::CorruptedState(format!(
            "invalid active version {:?}: {error}",
            state.active_version
        ))
    })?;
    if !active.pre.is_empty() || !active.build.is_empty() {
        return Err(InstallError::UserRefused(format!(
            "active version {active} is a non-mainline prerelease build and cannot be promoted in place; upgrade with `lkit update --accept-custom-backend`, restore an official `.lkb` backup, or reinstall"
        )));
    }
    pipeline::check_initialization(root, state)?;

    let inspection = legality::inspect_backend(root, state)?;
    if let Some(approved) = options.approved_sha256 {
        require_unchanged_binary(&inspection.disk_sha256, approved)?;
    }
    if inspection.status == legality::BackendStatus::Drifted {
        legality::verify_running_backend(manager, &inspection.disk_sha256)?;
    }
    let trusted = legality::is_trusted_official_source(provider.kind(), provider.location());
    let official_release = if trusted {
        let release = official_target(provider, &active, architecture).await?;
        if release_disk_hash(&release) == Some(&inspection.disk_sha256) {
            legality::verify_running_backend(manager, &inspection.disk_sha256)?;
            require_unchanged_binary(
                &legality::inspect_backend(root, state)?.disk_sha256,
                &inspection.disk_sha256,
            )?;
            if !inspection.status.is_official() {
                promote_metadata(
                    root,
                    state,
                    &inspection,
                    format!("{}:{}", provider.kind().key(), provider.location()),
                )?;
            }
            return Ok(RepairOutcome::Committed);
        }
        Some(release)
    } else {
        None
    };
    if options.approved_sha256.is_none()
        && replacement_requires_approval(inspection.status, trusted)
    {
        return Err(InstallError::UserRefused(
            "backend replacement requires confirmation, use lkit repair binary --yes".into(),
        ));
    }

    let mut transaction = TransactionFile::new_repair_binary(root, &active)?;
    transaction.select_protocol(Protocol::AssetRepair);
    crate::deployment::transaction::workspace::select(&mut transaction);
    control::associate(&transaction)?;
    super::transaction::begin(root, &transaction)?;
    let mut activated = false;

    let result: Result<(), InstallError> = async {
        let tx_dir = tx_dir(root, &transaction);
        std::fs::create_dir_all(&tx_dir).map_err(InstallError::Io)?;
        let new_binary_dir = super::transaction::workspace::prepare(root, &transaction)?;
        let built = control::download(async {
            let release = match official_release {
                Some(release) => release,
                None => provider.release(&active, architecture).await?,
            };
            pipeline::fetch_webserver_asset(&release, &new_binary_dir).await
        })
        .await?;
        control::phase(Stage::Preparing)?;
        let candidate = new_binary_dir.join(WEBSERVER_BINARY);
        verify_host_binary(&candidate)?;
        super::repair_snapshot::sync_tree(&new_binary_dir)?;
        // 若当前已是已验证官方后端，则拒绝从不同摘要的第三方来源静默切换；
        // 若当前为 custom / unverified / drifted，允许用主线下载产物替换转正。
        if inspection.status.is_official() || !trusted {
            verify_backend_identity(&built, state)?;
        }
        let current_binary = root
            .canonical
            .join("releases")
            .join(&state.active_version)
            .join(WEBSERVER_BINARY);
        transaction.backup = Some(
            snapshot::create(
                root,
                state,
                &options.export_base_url,
                options.token,
                &crate::tr!(crate::keys::BACKUP_AUTO_REMARK_REPAIR),
                Purpose::Protection {
                    manager,
                    expected_sha256: Some(&inspection.disk_sha256),
                },
            )
            .await?,
        );
        let previous_binary = tx_dir.join("repaired-binary");
        std::fs::copy(&current_binary, &previous_binary).map_err(InstallError::Io)?;
        require_unchanged_binary(&hash_file(&previous_binary)?.0, &inspection.disk_sha256)?;
        rollback::write_file_atomic(
            &tx_dir.join("repaired-binary.sha256"),
            inspection.disk_sha256.as_bytes(),
            0o600,
        )?;

        let unit_sha = {
            transaction.systemd_before = Some(super::pipeline::capture_before(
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
            let origin = root.canonical.join("service/landscape-router.service");
            Some(hash_str(
                &std::fs::read_to_string(origin).map_err(InstallError::Io)?,
            ))
        };
        rollback::write_state_snapshot(root, &transaction.transaction_id, state)?;
        super::repair_snapshot::sync_tree(&tx_dir)?;
        require_unchanged_binary(
            &legality::inspect_backend(root, state)?.disk_sha256,
            &inspection.disk_sha256,
        )?;
        super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;
        control::phase(Stage::Stopping)?;
        {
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
        }
        control::phase(Stage::Activating)?;
        transaction.begin_activation(root)?;
        activated = true;
        std::fs::rename(&candidate, &current_binary)?;
        crate::frontend::sync_parents(&candidate, &current_binary)?;

        {
            control::phase(Stage::Verifying)?;
            #[cfg(feature = "test-support")]
            control::checkpoint("binary-before-start")?;
            transaction.permit_candidate_start(root)?;
            manager.start(ManagedService::LandscapeRouter)?;
            let pid = manager.main_pid(ManagedService::LandscapeRouter)?;
            if pid == 0 {
                return Err(InstallError::Systemd(
                    "service did not produce a main pid after start".into(),
                ));
            }
            let startup = StartupOptions {
                ports: &options.health.ports,
                expected_pid: pid,
                docs: &options.health.docs,
                unit_state: Some(&(|| manager.active_state(ManagedService::LandscapeRouter).ok())),
                init_required: false,
                data_dir: &root.canonical.join("data"),
                startup_timeout: options.health.startup_timeout,
                stable_duration: options.health.stable_duration,
            };
            health_wait_and_observe(&startup).await?;
        }
        let mut new_state = state.clone();
        new_state.assets.webserver.sha256 = built.webserver_sha256.clone();
        new_state.assets.webserver.size = built.webserver_size;
        new_state.assets.webserver.build_id = None;
        new_state.assets.webserver.commit = None;
        new_state.assets.webserver.official_verification = Some(
            crate::deployment::legality::verification_for_deployed_release(
                provider,
                &built.webserver_sha256,
                built.decompressed_verified,
            ),
        );
        new_state.service.definition_sha256 = unit_sha;
        new_state.service.verified = true;
        new_state.service.enabled = transaction.systemd_before.as_ref().unwrap().enabled_now()?;
        new_state.last_transaction_id = Some(transaction.transaction_id.clone());
        new_state.committed_at = Some(Utc::now());
        super::state::write_state(root, &new_state)?;
        super::transaction::mark_phase(root, &transaction, Phase::Committed)?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => Ok(RepairOutcome::Committed),
        Err(error) if activated => {
            control::phase(Stage::RollingBack)?;
            match rollback::rollback_switch(root, &transaction, state, manager, options.health)
                .await
            {
                Ok(()) => Ok(RepairOutcome::RolledBack),
                Err(rollback_error) => {
                    eprintln!(
                        "install: {}",
                        crate::tr!(
                            crate::keys::REPAIR_ROLLBACK_FAILED,
                            rollback_error = rollback_error
                        )
                    );
                    Ok(RepairOutcome::RollbackFailed {
                        reason: error.to_string(),
                    })
                }
            }
        }
        Err(error) => {
            let durable = crate::deployment::transaction::find_unfinished(root)?;
            if let Some(tx) = durable {
                recover_assets(root, &tx, manager, options.health).await?;
            }
            Err(error)
        }
    }
}

async fn health_wait_and_observe<P: DocsProbe>(
    options: &StartupOptions<'_, P>,
) -> Result<(), InstallError> {
    super::health::wait_for_startup(options).await?;
    super::health::observe_stable(options).await
}

/// 无 systemd 环境 pending→complete 初始化观测 repair:
/// 不启动/停止进程、不访问端口或 API、不创建 `.lkb`、不改变 active version。
/// 任一步失败时保持旧状态并将事务标为 `failed`。
pub(crate) fn observe_initialization(
    root: &InstallRoot,
    state: &InstallState,
) -> Result<(), InstallError> {
    let transaction = TransactionFile::new_observation_repair(root)?;
    super::transaction::begin(root, &transaction)?;
    let result = (|| {
        let data = root.canonical.join("data");
        pipeline::check_initialization(root, state)?;
        if !data.join("landscape_init.lock").is_file() || !data.join("landscape.toml").is_file() {
            return Err(InstallError::CorruptedState(
                "the initialization lock or persistent config disappeared during the observation repair"
                    .into(),
            ));
        }
        let mut updated = state.clone();
        updated.initialization = super::state::InitializationState {
            status: InitStatus::Complete,
            lock_present: true,
            initialized_at: Some(Utc::now()),
        };
        updated.service.verified = false;
        updated.last_transaction_id = Some(transaction.transaction_id.clone());
        updated.committed_at = Some(Utc::now());
        super::state::write_state(root, &updated)?;
        super::transaction::mark_phase(root, &transaction, Phase::Committed)?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = super::transaction::mark_phase(root, &transaction, Phase::Failed);
            Err(error)
        }
    }
}

fn parse_active_version(state: &InstallState) -> Result<semver::Version, InstallError> {
    super::pipeline::parse_stable_version(&state.active_version)
        .map_err(|error| InstallError::CorruptedState(format!("invalid active version: {error}")))
}

fn architecture_from_state(state: &InstallState) -> Architecture {
    match state.assets.webserver.architecture {
        StateArchitecture::X86_64 => Architecture::X86_64,
        StateArchitecture::Aarch64 => Architecture::Aarch64,
        StateArchitecture::Riscv64 => Architecture::Riscv64,
        StateArchitecture::Loongarch64 => Architecture::Loongarch64,
    }
}

fn tx_dir(_root: &InstallRoot, transaction: &TransactionFile) -> std::path::PathBuf {
    layout::territory_transactions_dir().join(&transaction.transaction_id)
}

/// Caller holds the install lock; no interactive frontend state is consulted.
pub(crate) async fn run_assets(
    runtime: &crate::deployment::runtime::InstallRuntime,
    record: &crate::daemon_operations::Record,
) -> Result<u8, InstallError> {
    use crate::daemon_operations::Kind;
    let root = crate::deployment::root::normalize_install_root(Path::new(&record.install_root))?;
    let installed = super::state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation".into()))?;
    let args = record
        .assets
        .as_ref()
        .ok_or_else(|| InstallError::ParameterUsage("missing repair parameters".into()))?;
    if installed.active_version != args.version
        || crate::daemon_operations::installation_identity(&installed)? != args.state_identity
    {
        return Err(InstallError::Preflight(
            "installation state changed since submission".into(),
        ));
    }
    let ports: Vec<_> = runtime
        .health_ports
        .iter()
        .map(|port| (port.protocol, port.port))
        .collect();
    if record.kind == Kind::Binary {
        crate::service::process::check_conflicts_relaxed(&root.canonical, &installed, &ports)?;
    } else {
        crate::service::process::check_conflicts(&root.canonical, &installed, &ports)?;
    }
    pipeline::run_preflight(
        &root.canonical,
        Some(&installed),
        record.kind == Kind::Binary,
        runtime,
        false,
    )?;
    if record.kind == Kind::Static {
        let custom_source = if args.official {
            None
        } else {
            crate::deployment::config::resolve_active_frontend_lenient()
        };
        if let Some(source) = custom_source {
            apply_frontend_remote(&root, &installed, &source, None, None).await?;
        } else {
            let provider = static_provider(args.repository.as_ref(), args.official)?;
            repair_static(&root, &provider, &installed, args.official).await?;
        }
        return Ok(0);
    }
    let choice = match &args.repository {
        Some(choice) => choice.clone(),
        None => crate::deployment::config::resolve_default_choice()?,
    };
    let spec = choice.resolve()?;
    let provider = crate::release::repository::provider_for(spec.kind, &spec.location)?;
    let manager = runtime.service_manager.as_ref();
    if manager.kind() != installed.service.manager
        || !matches!(
            manager.probe(),
            crate::service::manager::Availability::Available { .. }
        )
    {
        return Err(InstallError::Preflight(
            "matching service backend is unavailable".into(),
        ));
    }
    if !manager.is_active(ManagedService::LandscapeRouter)? {
        return Err(InstallError::Preflight(
            "binary repair requires a running managed service for export and backup".into(),
        ));
    }
    let origin = root.canonical.join("service/landscape-router.service");
    if !matches!(manager.query_registration(ManagedService::LandscapeRouter)?, crate::service::manager::SystemRegistration::Symlink {target} if target == origin)
    {
        return Err(InstallError::Preflight(
            "service registration is not owned by this installation".into(),
        ));
    }
    if !matches!(installed.service.definition_sha256.as_ref(), Some(hash) if crate::release::artifacts::hash_file(&origin)?.0 == *hash)
    {
        return Err(InstallError::Preflight(
            "service definition identity mismatch".into(),
        ));
    }
    let health = runtime.health_options()?;
    let data = root.canonical.join("data");
    let options = BinaryRepairOptions {
        export_base_url: runtime.export_base_url.clone(),
        token: &|| {
            crate::backup::export::read_api_token(
                &data.join("landscape_api_token"),
                runtime.managed_uid,
            )
        },
        approved_sha256: args.replace_sha256.as_deref(),
        health: &health,
    };
    match repair_binary(&root, &provider, &installed, manager, &options).await? {
        RepairOutcome::Committed => Ok(0),
        RepairOutcome::RolledBack => Ok(5),
        RepairOutcome::RollbackFailed { reason } => {
            eprintln!("repair recovery failed: {reason}");
            Ok(6)
        }
    }
}
/// daemon 原生前端操作执行入口（`lkit frontend use` / `lkit frontend apply`）。
/// 复用 `repair static` 的 schema v7 静态替换事务、目录快照与崩溃恢复机制：
/// - `RemoteSource` / `LocalArchive` 完全解耦后端官方仓库，不查询后端 `Release`；
/// - `RemoteSource` / `Official` 在静态替换成功后按提交时的乐观锁指纹条件更新 `[frontend]` 配置。
pub(crate) async fn run_frontend_operation(
    runtime: &crate::deployment::runtime::InstallRuntime,
    record: &crate::daemon_operations::Record,
) -> Result<u8, InstallError> {
    use crate::daemon_operations::FrontendOperationMode;

    let args = record
        .frontend
        .as_ref()
        .ok_or_else(|| InstallError::Preflight("missing frontend operation parameters".into()))?;
    let root = crate::deployment::root::normalize_install_root(Path::new(&record.install_root))?;
    let installed = super::state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation state".into()))?;
    if installed.active_version != args.version
        || crate::daemon_operations::installation_identity(&installed)? != args.state_identity
    {
        return Err(InstallError::Preflight(
            "installation changed since frontend operation submission".into(),
        ));
    }
    pipeline::run_preflight(&root.canonical, Some(&installed), false, runtime, false)?;

    match &args.mode {
        FrontendOperationMode::RemoteSource {
            source,
            preview_sha256,
            expected_config_fingerprint,
        } => {
            apply_frontend_remote(
                &root,
                &installed,
                source,
                Some(preview_sha256),
                Some(expected_config_fingerprint.as_str()),
            )
            .await?;
        }
        FrontendOperationMode::Official {
            repository,
            expected_config_fingerprint,
        } => {
            let spec =
                crate::daemon_operations::frontend::official_repository(repository.as_ref())?;
            let provider = crate::release::repository::provider_for(spec.kind, &spec.location)?;
            repair_static_inner(
                &root,
                &provider,
                &installed,
                true,
                Some(expected_config_fingerprint),
            )
            .await?;
        }
        FrontendOperationMode::LocalArchive {
            archive_sha256,
            archive_size,
        } => {
            apply_frontend_local(&root, &installed, record, archive_sha256, *archive_size)?;
        }
    }
    Ok(0)
}

async fn apply_frontend_remote(
    root: &InstallRoot,
    state: &InstallState,
    source: &crate::deployment::config::FrontendSource,
    preview_sha256: Option<&str>,
    expected_config_fingerprint: Option<&str>,
) -> Result<(), InstallError> {
    let active = lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
        InstallError::CorruptedState(format!(
            "invalid active version {:?}: {error}",
            state.active_version
        ))
    })?;
    let mut transaction = TransactionFile::new_repair_static(root)?;
    transaction.select_protocol(Protocol::AssetRepair);
    crate::deployment::transaction::workspace::select(&mut transaction);
    control::associate(&transaction)?;
    super::transaction::begin(root, &transaction)?;
    let live_static = root.canonical.join("current/static");
    let mut activated = false;

    let result: Result<(), InstallError> = async {
        let tx_dir = tx_dir(root, &transaction);
        std::fs::create_dir_all(&tx_dir).map_err(InstallError::Io)?;
        let new_static = tx_dir.join("static");
        let backup_dir = tx_dir.join("static-backup");
        let applied_frontend = control::download(async {
            crate::frontend::fetch_from_source(source, &active, &tx_dir)
                .await
                .map_err(|error| {
                    InstallError::FrontendSource(format!(
                        "{error}; use `lkit repair static --official` to restore the official frontend pages"
                    ))
                })
        })
        .await?;
        if preview_sha256.is_some() && applied_frontend.asset_sha256.as_deref()!=preview_sha256{return Err(InstallError::Preflight("frontend release changed since preview".into()))}
        control::phase(Stage::Preparing)?;
        let workspace = super::transaction::workspace::prepare(root, &transaction)?;
        let staged_static = workspace.join("static-new");
        rollback::copy_tree_into(&new_static, &staged_static)?;
        super::repair_snapshot::sync_tree(&staged_static)?;
        rollback::copy_tree_into(&live_static, &backup_dir)?;
        transaction.static_backup = Some(StaticBackupRef {
            path: format!("transactions/{}/static-backup", transaction.transaction_id),
            target: format!("releases/{}/static", state.active_version),
        });
        let change = expected_config_fingerprint.map(|fp| FrontendChange::prepare(fp, Some(source))).transpose()?;
        let change = super::repair_snapshot::save(root, &transaction, state, change)?;
        super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;

        control::phase(Stage::Activating)?;
        super::transaction::mark_phase(root, &transaction, Phase::Activating)?;
        activated = true;
        crate::frontend::replace_static_dir(&root.canonical.join("current"), &staged_static)?;
        let mut updated = state.clone();
        updated.frontend = Some(applied_frontend);
        updated.last_transaction_id = Some(transaction.transaction_id.clone());
        updated.committed_at = Some(Utc::now());
        super::state::write_state(root, &updated)?;
        if let Some(change) = change {
            change.apply()?;
        }
        super::transaction::mark_phase(root, &transaction, Phase::Committed)?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => Ok(()),
        Err(error) if activated => {
            control::phase(Stage::RollingBack)?;
            super::repair_snapshot::restore(root, &transaction)?;
            Err(error)
        }
        Err(error) => {
            cleanup_preparing(root, &transaction)?;
            Err(error)
        }
    }
}

fn apply_frontend_local(
    root: &InstallRoot,
    state: &InstallState,
    record: &crate::daemon_operations::Record,
    archive_sha256: &str,
    archive_size: u64,
) -> Result<(), InstallError> {
    let active = lkit_repository::parse_deploy_version(&state.active_version).map_err(|error| {
        InstallError::CorruptedState(format!(
            "invalid active version {:?}: {error}",
            state.active_version
        ))
    })?;
    let mut transaction = TransactionFile::new_repair_static(root)?;
    transaction.select_protocol(Protocol::AssetRepair);
    crate::deployment::transaction::workspace::select(&mut transaction);
    control::associate(&transaction)?;
    super::transaction::begin(root, &transaction)?;
    let live_static = root.canonical.join("current/static");
    let mut activated = false;

    let result: Result<(), InstallError> = (|| {
        control::phase(Stage::Preparing)?;
        let tx_dir = tx_dir(root, &transaction);
        std::fs::create_dir_all(&tx_dir).map_err(InstallError::Io)?;
        let local_zip = tx_dir.join("local-frontend.zip");
        crate::daemon_operations::frontend::take_staged_archive(
            record,
            archive_sha256,
            archive_size,
            &local_zip,
        )?;
        let new_static = tx_dir.join("static");
        crate::release::repository::download::extract_frontend_archive(
            &active,
            &local_zip,
            archive_size,
            &new_static,
        )?;
        let metadata = crate::frontend::read_frontend_metadata(&new_static);
        if let Some(warning) =
            crate::frontend::compatibility_warning("local frontend", &new_static, &active)
        {
            eprintln!("{warning}");
        }
        let tree_sha256 = super::repair_snapshot::tree_digest(&new_static).ok();
        let applied_frontend = FrontendState {
            origin: FrontendOrigin::Local,
            source_id: None,
            location: None,
            resolved_tag: None,
            asset_sha256: Some(archive_sha256.to_string()),
            tree_sha256,
            name: metadata.name,
            version: metadata.version,
            applied_at: Some(Utc::now()),
        };

        let backup_dir = tx_dir.join("static-backup");
        let workspace = super::transaction::workspace::prepare(root, &transaction)?;
        let staged_static = workspace.join("static-new");
        rollback::copy_tree_into(&new_static, &staged_static)?;
        super::repair_snapshot::sync_tree(&staged_static)?;
        rollback::copy_tree_into(&live_static, &backup_dir)?;
        transaction.static_backup = Some(StaticBackupRef {
            path: format!("transactions/{}/static-backup", transaction.transaction_id),
            target: format!("releases/{}/static", state.active_version),
        });
        super::repair_snapshot::save(root, &transaction, state, None)?;
        super::transaction::mark_phase(root, &transaction, Phase::Prepared)?;

        control::phase(Stage::Activating)?;
        super::transaction::mark_phase(root, &transaction, Phase::Activating)?;
        activated = true;
        crate::frontend::replace_static_dir(&root.canonical.join("current"), &staged_static)?;
        let mut updated = state.clone();
        updated.frontend = Some(applied_frontend);
        updated.last_transaction_id = Some(transaction.transaction_id.clone());
        updated.committed_at = Some(Utc::now());
        super::state::write_state(root, &updated)?;
        super::transaction::mark_phase(root, &transaction, Phase::Committed)?;
        Ok(())
    })();

    match result {
        Ok(()) => Ok(()),
        Err(error) if activated => {
            control::phase(Stage::RollingBack)?;
            super::repair_snapshot::restore(root, &transaction)?;
            Err(error)
        }
        Err(error) => {
            cleanup_preparing(root, &transaction)?;
            Err(error)
        }
    }
}

pub(crate) fn cleanup_preparing(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    super::transaction::workspace::cleanup_preparing(root, tx)?;
    let dir = tx_dir(root, tx);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(InstallError::Io(e)),
    }
    super::transaction::mark_phase(root, tx, Phase::Failed)
}
pub(crate) async fn recover_assets<P: DocsProbe>(
    root: &InstallRoot,
    tx: &TransactionFile,
    manager: &dyn ServiceManager,
    health: &super::health::HealthOptions<P>,
) -> Result<(), InstallError> {
    match tx.phase {
        Phase::Preparing => cleanup_preparing(root, tx),
        Phase::Prepared | Phase::Stopping => {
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
            super::switch::write_restored_enablement(root, tx)?;
            cleanup_preparing(root, tx)
        }
        Phase::Activating | Phase::Verifying | Phase::RollingBack if tx.static_backup.is_some() => {
            super::repair_snapshot::restore(root, tx)
        }
        Phase::Activating | Phase::Verifying | Phase::RollingBack if tx.backup.is_some() => {
            let snapshot = rollback::read_state_snapshot(root, &tx.transaction_id)?;
            if manager.kind() != snapshot.service.manager {
                return Err(InstallError::Preflight("recovery backend mismatch".into()));
            }
            rollback::rollback_switch(root, tx, &snapshot, manager, health).await
        }
        _ => Err(InstallError::CorruptedTransaction(
            "asset repair lacks recovery evidence".into(),
        )),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::package::tests::{foreign_elf, host_elf};
    use crate::service::manager::{Availability, ServiceBefore, SystemRegistration};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::super::health::HealthOptions;
    use super::super::repository::ProviderKind;
    use super::super::repository::provider_for;
    use super::super::repository::test_server::{TestResponse, TestServer};
    use super::super::state::{
        ArchiveAsset, Assets, InitializationState, STATE_LAYOUT_VERSION, STATE_SCHEMA_VERSION,
        ServiceState, StateArchitecture, StateServiceManager, WebserverAsset,
    };
    use super::*;

    pub(crate) struct FakeManager {
        root: std::path::PathBuf,
        resolv: std::path::PathBuf,
        backend: StateServiceManager,
        active: AtomicBool,
        enabled: AtomicBool,
        stops: AtomicUsize,
        starts: AtomicUsize,
        running_sha256: String,
    }
    impl FakeManager {
        pub(crate) fn new(root: &Path, backend: StateServiceManager) -> Self {
            Self {
                root: root.into(),
                resolv: root.join("resolv.conf"),
                backend,
                active: AtomicBool::new(true),
                enabled: AtomicBool::new(true),
                stops: AtomicUsize::new(0),
                starts: AtomicUsize::new(0),
                running_sha256: sha256_bytes(&host_elf()).0,
            }
        }

        pub(crate) fn with_running_binary(mut self, payload: &[u8]) -> Self {
            self.running_sha256 = sha256_bytes(payload).0;
            self
        }
    }
    impl ServiceManager for FakeManager {
        fn kind(&self) -> StateServiceManager {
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
            Ok("fake definition".into())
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
                target: self.root.join("service/landscape-router.service"),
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
            Ok(self.active.load(Ordering::SeqCst))
        }
        fn active_state(&self, _: ManagedService) -> Result<String, InstallError> {
            Ok(if self.active.load(Ordering::SeqCst) {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.active.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.active.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn restart(&self, service: ManagedService) -> Result<(), InstallError> {
            self.stop(service)?;
            self.start(service)
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(std::process::id())
        }
        fn executable_sha256(&self, pid: u32) -> Result<String, InstallError> {
            assert_eq!(pid, std::process::id());
            Ok(self.running_sha256.clone())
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

    const DRIFTED_PAYLOAD: &[u8] = b"drifted webserver payload";

    /// 建立隔离测试现场:landscape 根与 lkit 地盘并列在临时目录树下,
    /// 地盘由 `test_territory` 指向,返回 (landscape 根, 地盘守卫)。
    fn temp_root(name: &str) -> (std::path::PathBuf, layout::TerritoryOverride) {
        let temp =
            std::env::temp_dir().join(format!("lkit-repair-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = layout::test_territory(&territory);
        (temp.join("landscape"), guard)
    }

    fn sha256_bytes(bytes: &[u8]) -> (String, u64) {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let hex = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        (hex, bytes.len() as u64)
    }

    fn build_static_zip(html: &str) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("static/index.html", options).unwrap();
        writer.write_all(html.as_bytes()).unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn repository_files_for(version: &str, payload: &[u8], html: &str) -> HashMap<String, Vec<u8>> {
        let webserver_zst = zstd::encode_all(payload, 3).unwrap();
        let (webserver_sha, webserver_size) = sha256_bytes(&webserver_zst);
        let static_zip = build_static_zip(html);
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let manifest = serde_json::json!({
            "protocol_version": 1,
            "version": version,
            "assets": {
                "webserver": {
                    "x86_64": {
                        "url": "landscape-webserver-x86_64.zst",
                        "sha256": webserver_sha,
                        "size": webserver_size,
                    }
                },
                "static": {
                    "url": "static.zip",
                    "sha256": static_sha,
                    "size": static_size,
                }
            }
        })
        .to_string();
        HashMap::from([
            (
                "/repository.json".into(),
                br#"{"protocol_version":1}"#.to_vec(),
            ),
            (
                "/channels/stable.json".to_string(),
                format!(r#"{{"protocol_version":1,"version":"{version}"}}"#).into_bytes(),
            ),
            (
                format!("/releases/{version}/manifest.json"),
                manifest.into_bytes(),
            ),
            (
                format!("/releases/{version}/landscape-webserver-x86_64.zst"),
                webserver_zst,
            ),
            (format!("/releases/{version}/static.zip"), static_zip),
        ])
    }

    fn start_repository(
        name: &str,
        files: HashMap<String, Vec<u8>>,
    ) -> (
        TestServer,
        InstallRoot,
        ReleaseProvider,
        layout::TerritoryOverride,
    ) {
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let (root, guard) = temp_root(name);
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root,
        };
        let provider = provider_for(ProviderKind::Http, &server.base).unwrap();
        (server, install_root, provider, guard)
    }

    fn install_state(
        root: &InstallRoot,
        manager: StateServiceManager,
        init_status: InitStatus,
        static_sha: &str,
        static_size: u64,
    ) -> InstallState {
        let (webserver_sha, webserver_size) = sha256_bytes(&host_elf());
        InstallState {
            schema_version: STATE_SCHEMA_VERSION,
            layout_version: STATE_LAYOUT_VERSION,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            active_version: "1.2.3".into(),
            assets: Assets {
                webserver: WebserverAsset {
                    architecture: StateArchitecture::X86_64,
                    sha256: webserver_sha,
                    size: webserver_size,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: ArchiveAsset {
                    sha256: static_sha.into(),
                    size: static_size,
                },
            },
            frontend: None,
            initialization: InitializationState {
                status: init_status,
                lock_present: init_status == InitStatus::Complete,
                initialized_at: (init_status == InitStatus::Complete).then(chrono::Utc::now),
            },
            service: ServiceState {
                manager,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: Some("d".repeat(64)),
            },
            last_transaction_id: None,
            committed_at: Some(chrono::Utc::now()),
        }
    }

    struct FakeDocs;

    impl DocsProbe for FakeDocs {
        async fn docs_ok(&self) -> bool {
            true
        }
    }

    struct FailingDocs;

    impl DocsProbe for FailingDocs {
        async fn docs_ok(&self) -> bool {
            false
        }
    }

    /// 以落盘二进制作为阶段信号:激活验证期间二进制是修复后的可信内容
    /// (探测失败),回滚从 `.lkb` 重建后恢复为漂移内容(探测成功)。
    /// 事件驱动,不依赖墙钟,消除并行负载下的时序竞态。
    struct RepairedBinaryDocs {
        binary: std::path::PathBuf,
    }

    impl DocsProbe for RepairedBinaryDocs {
        async fn docs_ok(&self) -> bool {
            std::fs::read(&self.binary)
                .map(|bytes| bytes == DRIFTED_PAYLOAD)
                .unwrap_or(false)
        }
    }

    fn none_health() -> HealthOptions<FakeDocs> {
        HealthOptions {
            docs: FakeDocs,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(5),
            stable_duration: std::time::Duration::from_millis(100),
        }
    }

    fn failing_health<P: DocsProbe>(docs: P) -> HealthOptions<P> {
        HealthOptions {
            docs,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(2),
            stable_duration: std::time::Duration::from_millis(100),
        }
    }

    /// 初始化 watcher:模拟运行中的后端在 `landscape_init.toml` 落盘后
    /// 创建 `landscape_init.lock` 与 `landscape.toml`(回滚健康检查要求)。
    fn init_watcher(
        data_dir: std::path::PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let watcher_stop = stop.clone();
        std::thread::spawn(move || {
            while !watcher_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if data_dir.join("landscape_init.toml").is_file() {
                    let _ = std::fs::write(data_dir.join("landscape_init.lock"), b"");
                    let _ = std::fs::write(data_dir.join("landscape.toml"), b"");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
    }

    fn activate_version(root: &InstallRoot, version: &str) {
        let release = root.canonical.join("releases").join(version);
        std::fs::create_dir_all(release.join("static")).unwrap();
        std::fs::write(release.join("static/index.html"), "<h1>default</h1>").unwrap();
        let _ = std::fs::remove_file(root.canonical.join("current"));
        std::os::unix::fs::symlink(
            format!("releases/{version}"),
            root.canonical.join("current"),
        )
        .unwrap();
    }

    fn load_transaction_json() -> serde_json::Value {
        let entries: Vec<_> = std::fs::read_dir(layout::territory_transactions_dir())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        let path = entries
            .iter()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .expect("the transaction json must exist");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn frontend_recovery_restores_config_pages_archive_and_state() {
        use crate::deployment::config;
        for official in [true, false] {
            let files = repository_files_for("1.2.3", &host_elf(), "<h1>official</h1>");
            let (_server, root, provider, _guard) = start_repository("frontend-config", files);
            activate_version(&root, "1.2.3");
            let state = install_state(
                &root,
                StateServiceManager::Systemd,
                InitStatus::Complete,
                &"a".repeat(64),
                1,
            );
            crate::deployment::state::write_state(&root, &state).unwrap();
            let archive = root.canonical.join("current/static.zip");
            std::fs::write(&archive, b"baseline").unwrap();
            let (_remote, location, (sha, _)) = frontend_server("<h1>remote</h1>");
            let source = config::FrontendSource {
                id: "remote".into(),
                name: None,
                kind: config::RepositorySourceKind::Http,
                location,
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            };
            if official {
                config::update_frontend(|s| {
                    s.active = Some(source.id.clone());
                    s.sources.push(source.clone());
                    Ok(())
                })
                .unwrap();
            }
            let before = config::load_frontend().unwrap();
            let fp = config::frontend_section_fingerprint().unwrap();
            if official {
                repair_static_inner(&root, &provider, &state, true, Some(&fp))
                    .await
                    .unwrap();
            } else {
                apply_frontend_remote(&root, &state, &source, Some(&sha), Some(&fp))
                    .await
                    .unwrap();
            }
            assert_ne!(before, config::load_frontend().unwrap());
            let mut tx: TransactionFile = serde_json::from_value(load_transaction_json()).unwrap();
            tx.phase = Phase::Activating;
            crate::deployment::transaction::persist(&root, &tx).unwrap();
            for _ in 0..2 {
                super::super::repair_snapshot::restore(&root, &tx).unwrap();
                assert_eq!(config::load_frontend().unwrap(), before);
                assert_eq!(std::fs::read(&archive).unwrap(), b"baseline");
                assert_eq!(
                    std::fs::read(root.canonical.join("current/static/index.html")).unwrap(),
                    b"<h1>default</h1>"
                );
                assert_eq!(
                    crate::deployment::state::load_state(&root)
                        .unwrap()
                        .unwrap(),
                    state
                );
            }
            std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn official_frontend_ignores_untrusted_config_and_rejects_explicit_third_party() {
        use crate::daemon_operations::frontend::official_repository;
        use crate::deployment::plan::{DEFAULT_HTTP_MIRROR, RepositoryChoice};
        let (root, _guard) = temp_root("official-repo");
        std::fs::write(
            layout::territory_config_file(),
            "schema_version = 1\n[repository]\nkind = \"github\"\nlocation = \"third/party\"\n",
        )
        .unwrap();
        assert_eq!(
            official_repository(None).unwrap().location,
            DEFAULT_HTTP_MIRROR
        );
        assert_eq!(
            static_provider(None, true).unwrap().location(),
            DEFAULT_HTTP_MIRROR
        );
        assert_eq!(
            static_provider(None, false).unwrap().location(),
            "third/party"
        );
        assert!(
            official_repository(Some(&RepositoryChoice::Github("third/party".into()))).is_err()
        );
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn static_recovery_restores_directory_archive_and_state_at_each_crash_boundary() {
        for had_archive in [false, true] {
            for phase in [Phase::Activating, Phase::RollingBack] {
                let files = repository_files_for("1.2.3", &host_elf(), "<h1>new</h1>");
                let (_server, root, provider, _guard) = start_repository("static-recovery", files);
                activate_version(&root, "1.2.3");
                let archive = root.canonical.join("releases/1.2.3/static.zip");
                let old_archive = build_static_zip("<h1>old archive</h1>");
                if had_archive {
                    std::fs::write(&archive, &old_archive).unwrap();
                }
                let (hash, size) = sha256_bytes(&old_archive);
                let state = install_state(
                    &root,
                    StateServiceManager::Systemd,
                    InitStatus::Complete,
                    &hash,
                    size,
                );
                crate::deployment::state::write_state(&root, &state).unwrap();
                repair_static(&root, &provider, &state, false)
                    .await
                    .unwrap();
                let mut tx: TransactionFile =
                    serde_json::from_value(load_transaction_json()).unwrap();
                tx.phase = phase;
                crate::deployment::transaction::persist(&root, &tx).unwrap();
                let fake = FakeManager::new(&root.canonical, StateServiceManager::Systemd);
                // State was written and assets replaced, but the commit receipt is absent.
                recover_assets(&root, &tx, &fake, &none_health())
                    .await
                    .unwrap();
                recover_assets(&root, &tx, &fake, &none_health())
                    .await
                    .unwrap();
                assert_eq!(
                    std::fs::read_to_string(root.canonical.join("current/static/index.html"))
                        .unwrap(),
                    "<h1>default</h1>"
                );
                if had_archive {
                    assert_eq!(std::fs::read(&archive).unwrap(), old_archive);
                } else {
                    assert!(!archive.exists());
                }
                assert_eq!(
                    crate::deployment::state::load_state(&root)
                        .unwrap()
                        .unwrap(),
                    state
                );
                assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
                assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
                assert!(!layout::territory_backups_dir().exists());
                assert_eq!(load_transaction_json()["phase"], "rolled_back");
                std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn corrupt_static_preimage_blocks_recovery_without_overwriting_live_assets() {
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>new</h1>");
        let (_server, root, provider, _guard) = start_repository("static-corrupt-snapshot", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("releases/1.2.3/static.zip"),
            b"old archive",
        )
        .unwrap();
        let (hash, size) = sha256_bytes(b"old archive");
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &hash,
            size,
        );
        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();
        let mut tx: TransactionFile = serde_json::from_value(load_transaction_json()).unwrap();
        tx.phase = Phase::Activating;
        crate::deployment::transaction::persist(&root, &tx).unwrap();
        std::fs::write(tx_dir(&root, &tx).join("previous-static.zip"), b"corrupt").unwrap();
        let fake = FakeManager::new(&root.canonical, StateServiceManager::Systemd);
        assert!(
            recover_assets(&root, &tx, &fake, &none_health())
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>new</h1>"
        );
        assert!(
            crate::deployment::transaction::find_unfinished(&root)
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn restores_static_pages_from_the_repository() {
        let static_zip = build_static_zip("<h1>new</h1>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>new</h1>");
        let (_server, root, provider, _guard) = start_repository("static-ok", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("current/static/index.html"),
            "<h1>old</h1>",
        )
        .unwrap();
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &static_sha,
            static_size,
        );

        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>new</h1>"
        );
        let entries: Vec<_> = std::fs::read_dir(layout::territory_transactions_dir())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "transaction json plus its diagnostics directory"
        );
        let tx_dir = entries
            .iter()
            .find(|entry| entry.path().is_dir())
            .expect("the transaction diagnostics directory must exist")
            .path();
        assert!(
            tx_dir.join("static-backup/index.html").is_file(),
            "static backup must preserve the previous pages"
        );
        assert!(
            !layout::territory_config_file().exists(),
            "repair must not create config.toml"
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    #[tokio::test]
    async fn static_repair_commits_without_any_runtime_check_for_systemd_too() {
        let static_zip = build_static_zip("<h1>new</h1>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>new</h1>");
        let (_server, root, provider, _guard) = start_repository("static-systemd", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("current/static/index.html"),
            "<h1>old</h1>",
        )
        .unwrap();
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &static_sha,
            static_size,
        );

        // systemd 管理下的安装同样只做纯文件替换,不探测 /api/docs、不重启服务。
        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>new</h1>"
        );
        let updated = super::super::state::load_state(&root).unwrap().unwrap();
        assert_eq!(updated.service.manager, StateServiceManager::Systemd);
        assert!(updated.service.verified);
        assert!(
            !layout::territory_backups_dir().exists(),
            "static repair must not create a .lkb backup"
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    #[tokio::test]
    async fn repairs_static_from_a_repository_with_different_assets() {
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>other</h1>");
        let (_server, root, provider, _guard) = start_repository("static-mismatch", files);
        activate_version(&root, "1.2.3");
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"e".repeat(64),
            99,
        );

        // 记录身份与仓库不一致时,repair 仍以仓库为准恢复官方页面,并更新
        // state 身份、刷新版本目录 static.zip。
        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();
        let updated = crate::deployment::state::load_state(&root)
            .unwrap()
            .unwrap();
        let release = provider
            .release(
                &semver::Version::new(1, 2, 3),
                super::super::repository::Architecture::X86_64,
            )
            .await
            .unwrap();
        assert_eq!(
            updated.assets.static_archive.sha256, release.assets.static_archive.sha256,
            "the state identity must be updated to the repository's official asset"
        );
        assert_eq!(
            std::fs::read(root.canonical.join("current/static/index.html")).unwrap(),
            b"<h1>other</h1>"
        );
        let (refreshed_sha, _) =
            sha256_bytes(&std::fs::read(root.canonical.join("releases/1.2.3/static.zip")).unwrap());
        assert_eq!(
            refreshed_sha, release.assets.static_archive.sha256,
            "the version dir static.zip must be refreshed with the official asset"
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    /// e2e 契约:显式 `--repository` 的 `repair static` 在 config.toml 损坏时仍能
    /// 恢复官方页面——前端源解析是宽容的,损坏配置按"未配置自定义前端"处理。
    #[tokio::test]
    async fn static_repair_falls_back_to_official_pages_when_the_config_is_corrupted() {
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>official</h1>");
        let (_server, root, provider, _guard) = start_repository("corrupt-config-repair", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("current/static/index.html"),
            "<h1>customized</h1>",
        )
        .unwrap();
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"a".repeat(64),
            1,
        );
        std::fs::write(layout::territory_config_file(), b"not valid toml [[[").unwrap();

        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>official</h1>",
            "a corrupted config must fall back to the official static repair"
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    /// 前端源 TestServer:stable 通道 + 只声明 static 的 manifest + static.zip。
    fn frontend_server(html: &str) -> (TestServer, String, (String, u64)) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "static/index.html",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(html.as_bytes()).unwrap();
        let zip_bytes = zip.finish().unwrap().into_inner();
        let (sha, size) = sha256_bytes(&zip_bytes);
        let files: HashMap<String, Vec<u8>> = HashMap::from([
            ("/repository.json".into(), br#"{"protocol_version":1}"#.to_vec()),
            (
                "/channels/stable.json".into(),
                br#"{"protocol_version":1,"version":"1.0.0"}"#.to_vec(),
            ),
            (
                "/releases/1.0.0/manifest.json".into(),
                format!(
                    r#"{{"protocol_version":1,"version":"1.0.0","assets":{{"webserver":{{}},"static":{{"url":"static.zip","sha256":"{sha}","size":{size}}}}}}}"#
                )
                .into_bytes(),
            ),
            ("/releases/1.0.0/static.zip".into(), zip_bytes),
        ]);
        let server = TestServer::start(move |path| match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let location = server.base.clone();
        (server, location, (sha, size))
    }

    #[tokio::test]
    async fn static_repair_restores_the_configured_custom_frontend() {
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>official</h1>");
        let (_server, root, provider, _guard) = start_repository("custom-repair", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("current/static/index.html"),
            "<h1>official</h1>",
        )
        .unwrap();
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"a".repeat(64),
            1,
        );
        let (frontend_server, location, _) = frontend_server("<h1>custom</h1>");
        let _ = frontend_server;
        std::fs::write(
            layout::territory_config_file(),
            format!(
                "schema_version = 1\n\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n\n[frontend]\nactive = \"custom\"\n\n[[frontend.sources]]\nid = \"custom\"\nkind = \"http\"\nlocation = \"{location}\"\n"
            ),
        )
        .unwrap();

        // 激活自定义前端源时,repair static 恢复自定义前端;state 身份保持原样。
        super::super::state::write_state(&root, &state).unwrap();
        let state_before = crate::deployment::state::load_state(&root)
            .unwrap()
            .unwrap();
        repair_static(&root, &provider, &state, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>custom</h1>"
        );
        let updated = crate::deployment::state::load_state(&root)
            .unwrap()
            .unwrap();
        assert_eq!(
            updated.assets.static_archive, state_before.assets.static_archive,
            "custom repair must not touch the official zip identity"
        );
        assert!(
            !root.canonical.join("releases/1.2.3/static.zip").exists(),
            "custom repair must not touch the version dir static.zip (official baseline only)"
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    #[tokio::test]
    async fn static_repair_official_bypasses_custom_pages_but_records_explicit_http_repository() {
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>official</h1>");
        let (_server, root, provider, _guard) = start_repository("official-repair", files);
        activate_version(&root, "1.2.3");
        std::fs::write(
            root.canonical.join("current/static/index.html"),
            "<h1>customized</h1>",
        )
        .unwrap();
        let state = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"a".repeat(64),
            1,
        );
        let (frontend_server, location, _) = frontend_server("<h1>custom</h1>");
        let _ = frontend_server;
        std::fs::write(
            layout::territory_config_file(),
            format!(
                "schema_version = 1\n\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n\n[frontend]\nactive = \"custom\"\n\n[[frontend.sources]]\nid = \"custom\"\nkind = \"http\"\nlocation = \"{location}\"\n"
            ),
        )
        .unwrap();

        let choice = crate::deployment::plan::RepositoryChoice::Http(provider.location().into());
        let provider = static_provider(Some(&choice), true).unwrap();
        repair_static(&root, &provider, &state, true).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.canonical.join("current/static/index.html")).unwrap(),
            "<h1>official</h1>"
        );
        let updated = crate::deployment::state::load_state(&root)
            .unwrap()
            .unwrap();
        let frontend = updated.frontend.unwrap();
        assert_eq!(frontend.origin, FrontendOrigin::Http);
        assert_eq!(frontend.location.as_deref(), Some(provider.location()));
        let release = provider
            .release(
                &semver::Version::new(1, 2, 3),
                super::super::repository::Architecture::X86_64,
            )
            .await
            .unwrap();
        assert_eq!(
            updated.assets.static_archive.sha256,
            release.assets.static_archive.sha256
        );
        let _ = std::fs::remove_dir_all(root.install_root.parent().unwrap());
    }

    #[tokio::test]
    async fn third_party_drift_requires_approval_for_the_current_disk_digest() {
        let installed_binary = host_elf();
        let files = repository_files_for("1.2.3", &installed_binary, "<h1>page</h1>");
        let (server, root, provider, _guard) = start_repository("binary-repair-approval", files);
        let (state, binary) = install_drifted_backend(&root);
        let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
            .with_running_binary(DRIFTED_PAYLOAD);
        let mut options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &|| panic!("unapproved repair must not export"),
            approved_sha256: None,
            health: &none_health(),
        };
        let error = repair_binary(&root, &provider, &state, &manager, &options)
            .await
            .unwrap_err();
        assert!(matches!(error, InstallError::UserRefused(_)));
        assert!(error.to_string().contains("requires confirmation"));

        let approval = replacement_approval(
            &root,
            &state,
            Some(&super::super::plan::RepositoryChoice::Http(
                server.base.clone(),
            )),
            true,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(approval, sha256_bytes(DRIFTED_PAYLOAD).0);
        options.approved_sha256 = Some(&approval);
        let mismatched = FakeManager::new(&root.canonical, StateServiceManager::Systemd);
        let error = repair_binary(&root, &provider, &state, &mismatched, &options)
            .await
            .unwrap_err();
        assert!(matches!(error, InstallError::Preflight(_)));
        assert!(
            error
                .to_string()
                .contains("running backend differs from disk")
        );

        for current in [
            b"backend changed while repair was queued".as_slice(),
            installed_binary.as_slice(),
        ] {
            std::fs::write(&binary, current).unwrap();
            let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
                .with_running_binary(current);
            let error = repair_binary(&root, &provider, &state, &manager, &options)
                .await
                .unwrap_err();
            assert!(matches!(error, InstallError::UserRefused(_)));
            assert!(error.to_string().contains("changed since confirmation"));
            assert!(server.request_paths().is_empty());
            assert!(!layout::territory_transactions_dir().exists());
            assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
            assert_eq!(std::fs::read(&binary).unwrap(), current);
        }
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    fn install_drifted_backend(root: &InstallRoot) -> (InstallState, std::path::PathBuf) {
        activate_version(root, "1.2.3");
        let binary = root.canonical.join("current/landscape-webserver");
        std::fs::write(&binary, DRIFTED_PAYLOAD).unwrap();
        std::fs::create_dir_all(root.canonical.join("data")).unwrap();
        std::fs::write(root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        let state = install_state(
            root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"b".repeat(64),
            1,
        );
        (state, binary)
    }

    #[tokio::test]
    async fn protection_rejects_a_different_running_build_even_when_disk_matches_state() {
        let (dir, _guard) = temp_root("protection-running-build");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir,
        };
        let (state, binary) = install_drifted_backend(&root);
        std::fs::write(&binary, host_elf()).unwrap();
        assert_eq!(hash_file(&binary).unwrap().0, state.assets.webserver.sha256);
        let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
            .with_running_binary(DRIFTED_PAYLOAD);
        let err = snapshot::create(
            &root,
            &state,
            "http://127.0.0.1:0",
            &|| panic!("must check the running executable before export"),
            "protection",
            Purpose::Protection {
                manager: &manager,
                expected_sha256: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("running backend differs from disk"),
            "{err}"
        );
        assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
        assert!(!layout::territory_backups_dir().exists());
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn repair_rejects_a_foreign_executable_before_export() {
        let foreign = foreign_elf();
        let files = repository_files_for("1.2.3", &foreign, "<h1>page</h1>");
        let (server, root, provider, _guard) =
            start_repository("binary-repair-architecture", files);
        let (mut state, binary) = install_drifted_backend(&root);
        (state.assets.webserver.sha256, state.assets.webserver.size) = sha256_bytes(&foreign);
        let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
            .with_running_binary(DRIFTED_PAYLOAD);
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &|| panic!("a foreign executable must not trigger an export"),
            approved_sha256: Some(&approved_sha256),
            health: &none_health(),
        };
        let error = repair_binary(&root, &provider, &state, &manager, &options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ELF architecture"));
        assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
        assert!(!layout::territory_backups_dir().exists());
        assert_eq!(std::fs::read(binary).unwrap(), DRIFTED_PAYLOAD);
        assert_eq!(load_transaction_json()["phase"], "failed");
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn repair_rejects_a_backend_changed_during_download() {
        let (dir, _guard) = temp_root("binary-repair-download-race");
        let root = InstallRoot {
            install_root: dir.clone(),
            canonical: dir,
        };
        let (state, binary) = install_drifted_backend(&root);
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
            .with_running_binary(DRIFTED_PAYLOAD);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>page</h1>");
        let server_binary = binary.clone();
        let server = TestServer::start(move |path| {
            if path.ends_with(".zst") {
                std::fs::write(&server_binary, b"new disk backend").unwrap();
            }
            match files.get(path) {
                Some(body) => TestResponse::ok(body.clone()),
                None => TestResponse::status(404, "Not Found", Vec::new()),
            }
        });
        let provider = provider_for(ProviderKind::Http, &server.base).unwrap();
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &|| panic!("a backend changed during preparation must not export"),
            approved_sha256: Some(&approved_sha256),
            health: &none_health(),
        };
        let error = repair_binary(&root, &provider, &state, &manager, &options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed during preparation"));
        assert!(!layout::territory_backups_dir().exists());
        assert_eq!(load_transaction_json()["phase"], "failed");
        assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&binary).unwrap(), b"new disk backend");
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn repair_rejects_invalid_protection_export_before_stopping() {
        let mut files = repository_files_for("1.2.3", &host_elf(), "<h1>page</h1>");
        files.insert(
            crate::backup::export::EXPORT_PATH.into(),
            serde_json::to_vec(&serde_json::json!({
                "data": {
                    "filename": "landscape_init_v1.2.3.toml",
                    "version": "1.2.3",
                    "content": "admin_password = PRIVATE_CONFIGURATION"
                }
            }))
            .unwrap(),
        );
        let (server, root, provider, _guard) = start_repository("binary-repair-bad-export", files);
        let (state, binary) = install_drifted_backend(&root);
        let manager = FakeManager::new(&root.canonical, StateServiceManager::Systemd)
            .with_running_binary(DRIFTED_PAYLOAD);
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &|| Ok("tok".into()),
            approved_sha256: Some(&approved_sha256),
            health: &none_health(),
        };
        let error = repair_binary(&root, &provider, &state, &manager, &options)
            .await
            .unwrap_err();
        assert!(matches!(error, InstallError::ExportFailed(_)));
        assert!(!error.to_string().contains("PRIVATE_CONFIGURATION"));
        assert!(!layout::territory_backups_dir().exists());
        assert_eq!(load_transaction_json()["phase"], "failed");
        assert_eq!(manager.stops.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(binary).unwrap(), DRIFTED_PAYLOAD);
        std::fs::remove_dir_all(root.canonical.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn repairs_drifted_backend_with_systemd() {
        for backend in StateServiceManager::supported() {
            check_repairs_drifted_backend_with_systemd(backend).await;
        }
    }
    async fn check_repairs_drifted_backend_with_systemd(backend: StateServiceManager) {
        let static_zip = build_static_zip("<h1>page</h1>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>page</h1>");
        let server = TestServer::start(move |path| {
            match path {
            "/api/v1/system/config/export" => TestResponse::ok(
                br#"{"data":{"filename":"landscape_init_v1.2.3.toml","version":"1.2.3","content":"version = \"1.2.3\"\n"}}"#
                    .to_vec(),
            ),
            other => match files.get(other) {
                Some(body) => TestResponse::ok(body.clone()),
                None => TestResponse::status(404, "Not Found", Vec::new()),
            },
        }
        });
        let (root, _guard) = temp_root("binary-repair");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        let provider = provider_for(ProviderKind::Http, &server.base).unwrap();
        activate_version(&install_root, "1.2.3");
        let systemd = FakeManager::new(&root, backend).with_running_binary(DRIFTED_PAYLOAD);
        std::fs::create_dir_all(install_root.canonical.join("service")).unwrap();
        std::fs::write(
            install_root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\nDescription=Landscape Router\n",
        )
        .unwrap();
        std::fs::write(
            install_root.canonical.join("releases/1.2.3/static.zip"),
            &static_zip,
        )
        .unwrap();
        let binary = install_root
            .canonical
            .join("releases/1.2.3/landscape-webserver");
        std::fs::write(&binary, DRIFTED_PAYLOAD).unwrap();
        std::fs::create_dir_all(install_root.canonical.join("data")).unwrap();
        std::fs::write(install_root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(install_root.canonical.join("data/landscape.toml"), b"").unwrap();
        let state = install_state(
            &install_root,
            backend,
            InitStatus::Complete,
            &static_sha,
            static_size,
        );

        static TOKEN: fn() -> Result<String, InstallError> = || Ok("tok".into());
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            approved_sha256: Some(&approved_sha256),
            health: &none_health(),
        };
        let outcome = repair_binary(&install_root, &provider, &state, &systemd, &options)
            .await
            .unwrap();
        assert!(matches!(outcome, RepairOutcome::Committed));

        assert_eq!(std::fs::read(&binary).unwrap(), &host_elf());
        let entries: Vec<_> = std::fs::read_dir(layout::territory_transactions_dir())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        let tx_dir = entries
            .iter()
            .find(|entry| entry.path().is_dir())
            .expect("the transaction diagnostics directory must exist")
            .path();
        assert_eq!(
            std::fs::read(tx_dir.join("repaired-binary")).unwrap(),
            DRIFTED_PAYLOAD,
            "the pre-repair binary must be preserved in the transaction diagnostics directory"
        );
        assert!(layout::territory_backups_dir().read_dir().unwrap().count() >= 2);
        let file = layout::territory_backups_dir()
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "lkb"))
            .unwrap();
        let metadata =
            crate::backup::lkb::verify_lkb_contents(&std::fs::read(file).unwrap()).unwrap();
        assert!(metadata.auto);
        let backend_meta = metadata.backend.unwrap();
        assert!(backend_meta.drifted_at_backup);
        assert_eq!(backend_meta.binary_sha256, approved_sha256);
        let state = super::super::state::load_state(&install_root)
            .unwrap()
            .unwrap();
        assert_eq!(state.service.manager, backend);
        assert_eq!(systemd.stops.load(Ordering::SeqCst), 1);
        assert_eq!(systemd.starts.load(Ordering::SeqCst), 1);
        let (expected_sha, _) = sha256_bytes(&host_elf());
        assert_eq!(state.assets.webserver.sha256, expected_sha);
        assert!(
            super::super::transaction::find_unfinished(&install_root)
                .unwrap()
                .is_none()
        );
        assert!(
            !layout::territory_config_file().exists(),
            "repair must not create config.toml"
        );
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[tokio::test]
    async fn binary_repair_rolls_back_when_activation_fails() {
        for backend in StateServiceManager::supported() {
            check_binary_repair_rolls_back_when_activation_fails(backend).await;
        }
    }
    async fn check_binary_repair_rolls_back_when_activation_fails(backend: StateServiceManager) {
        let static_zip = build_static_zip("<h1>page</h1>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>page</h1>");
        let server = TestServer::start(move |path| {
            match path {
            "/api/v1/system/config/export" => TestResponse::ok(
                br#"{"data":{"filename":"landscape_init_v1.2.3.toml","version":"1.2.3","content":"version = \"1.2.3\"\n"}}"#
                    .to_vec(),
            ),
            other => match files.get(other) {
                Some(body) => TestResponse::ok(body.clone()),
                None => TestResponse::status(404, "Not Found", Vec::new()),
            },
        }
        });
        let (root, _guard) = temp_root("binary-repair-rollback");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        let provider = provider_for(ProviderKind::Http, &server.base).unwrap();
        activate_version(&install_root, "1.2.3");
        let systemd = FakeManager::new(&root, backend).with_running_binary(DRIFTED_PAYLOAD);
        std::fs::create_dir_all(install_root.canonical.join("service")).unwrap();
        std::fs::write(
            install_root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\nDescription=Landscape Router\n",
        )
        .unwrap();
        std::fs::write(
            install_root.canonical.join("releases/1.2.3/static.zip"),
            &static_zip,
        )
        .unwrap();
        let binary = install_root
            .canonical
            .join("releases/1.2.3/landscape-webserver");
        std::fs::write(&binary, DRIFTED_PAYLOAD).unwrap();
        std::fs::create_dir_all(install_root.canonical.join("data")).unwrap();
        std::fs::write(install_root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(install_root.canonical.join("data/landscape.toml"), b"").unwrap();
        let state = install_state(
            &install_root,
            backend,
            InitStatus::Complete,
            &static_sha,
            static_size,
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        init_watcher(install_root.canonical.join("data"), stop.clone());
        // 修复前 `.lkb` 保留漂移二进制;激活验证失败后回滚从 `.lkb` 重建,
        // 探测恢复为漂移内容后通过,与 `repairs_drifted_backend_with_systemd`
        // 共用修复前二进制存档断言。
        let health = failing_health(RepairedBinaryDocs {
            binary: binary.clone(),
        });
        static TOKEN: fn() -> Result<String, InstallError> = || Ok("tok".into());
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            approved_sha256: Some(&approved_sha256),
            health: &health,
        };
        let outcome = repair_binary(&install_root, &provider, &state, &systemd, &options)
            .await
            .unwrap();
        assert!(
            matches!(outcome, RepairOutcome::RolledBack),
            "expected rolled back repair, got {outcome:?}"
        );

        assert_eq!(
            std::fs::read(&binary).unwrap(),
            DRIFTED_PAYLOAD,
            "the pre-repair binary must be restored from the .lkb"
        );
        assert_eq!(
            std::fs::read_link(install_root.canonical.join("current")).unwrap(),
            std::path::PathBuf::from("releases/1.2.3")
        );
        let state = super::super::state::load_state(&install_root)
            .unwrap()
            .unwrap();
        let (recorded_sha, _) = sha256_bytes(&host_elf());
        assert_eq!(state.assets.webserver.sha256, recorded_sha);
        assert_eq!(state.service.manager, backend);
        let tx = load_transaction_json();
        assert_eq!(tx["phase"], "rolled_back");
        assert_eq!(tx["operation"], "repair");
        assert!(tx["backup"].is_object());
        assert!(
            super::super::transaction::find_unfinished(&install_root)
                .unwrap()
                .is_none()
        );
        assert!(
            !layout::territory_config_file().exists(),
            "repair must not create config.toml"
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[tokio::test]
    async fn binary_repair_rollback_failure_returns_rollback_failed() {
        for backend in StateServiceManager::supported() {
            check_binary_repair_rollback_failure_returns_rollback_failed(backend).await;
        }
    }
    async fn check_binary_repair_rollback_failure_returns_rollback_failed(
        backend: StateServiceManager,
    ) {
        let static_zip = build_static_zip("<h1>page</h1>");
        let (static_sha, static_size) = sha256_bytes(&static_zip);
        let files = repository_files_for("1.2.3", &host_elf(), "<h1>page</h1>");
        let server = TestServer::start(move |path| {
            match path {
            "/api/v1/system/config/export" => TestResponse::ok(
                br#"{"data":{"filename":"landscape_init_v1.2.3.toml","version":"1.2.3","content":"version = \"1.2.3\"\n"}}"#
                    .to_vec(),
            ),
            other => match files.get(other) {
                Some(body) => TestResponse::ok(body.clone()),
                None => TestResponse::status(404, "Not Found", Vec::new()),
            },
        }
        });
        let (root, _guard) = temp_root("binary-repair-rollback-failed");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        let provider = provider_for(ProviderKind::Http, &server.base).unwrap();
        activate_version(&install_root, "1.2.3");
        let systemd = FakeManager::new(&root, backend).with_running_binary(DRIFTED_PAYLOAD);
        std::fs::create_dir_all(install_root.canonical.join("service")).unwrap();
        std::fs::write(
            install_root
                .canonical
                .join("service/landscape-router.service"),
            b"[Unit]\nDescription=Landscape Router\n",
        )
        .unwrap();
        std::fs::write(
            install_root.canonical.join("releases/1.2.3/static.zip"),
            &static_zip,
        )
        .unwrap();
        let binary = install_root
            .canonical
            .join("releases/1.2.3/landscape-webserver");
        std::fs::write(&binary, DRIFTED_PAYLOAD).unwrap();
        std::fs::create_dir_all(install_root.canonical.join("data")).unwrap();
        std::fs::write(install_root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(install_root.canonical.join("data/landscape.toml"), b"").unwrap();
        let state = install_state(
            &install_root,
            backend,
            InitStatus::Complete,
            &static_sha,
            static_size,
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        init_watcher(install_root.canonical.join("data"), stop.clone());
        // 探测恒失败:激活验证失败触发回滚,回滚自身的健康检查同样失败,
        // 返回人工恢复结果;事务保持可重试的回滚状态且诊断目录保留。
        let health = failing_health(FailingDocs);
        static TOKEN: fn() -> Result<String, InstallError> = || Ok("tok".into());
        let approved_sha256 = sha256_bytes(DRIFTED_PAYLOAD).0;
        let options = BinaryRepairOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            approved_sha256: Some(&approved_sha256),
            health: &health,
        };
        let outcome = repair_binary(&install_root, &provider, &state, &systemd, &options)
            .await
            .unwrap();
        let RepairOutcome::RollbackFailed { reason } = outcome else {
            panic!("expected rollback failed repair, got {outcome:?}");
        };
        assert!(!reason.is_empty());

        let tx = load_transaction_json();
        assert_eq!(
            tx["phase"], "rolling_back",
            "a failed rollback must retain a blocking, retryable transaction"
        );
        assert_eq!(tx["operation"], "repair");
        let tx_dir =
            layout::territory_transactions_dir().join(tx["transaction_id"].as_str().unwrap());
        assert!(
            install_root
                .canonical
                .join(tx["install_workspace"].as_str().unwrap())
                .join("failed-data")
                .is_dir(),
            "the interrupted data must be preserved for manual recovery"
        );
        assert!(
            tx_dir.join("restore").is_dir(),
            "the verified backup extraction must be preserved for recovery"
        );
        assert!(
            tx_dir.join("repaired-binary").is_file(),
            "the pre-repair binary must be preserved for manual recovery"
        );
        assert_eq!(
            std::fs::read(&binary).unwrap(),
            DRIFTED_PAYLOAD,
            "the release rebuilt from the .lkb stays in place"
        );
        assert!(
            super::super::transaction::find_unfinished(&install_root)
                .unwrap()
                .is_some()
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn observes_pending_initialization_as_complete() {
        let (root, _guard) = temp_root("observe");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        activate_version(&install_root, "1.2.3");
        let state = install_state(
            &install_root,
            StateServiceManager::Systemd,
            InitStatus::Pending,
            &"b".repeat(64),
            1,
        );
        std::fs::create_dir_all(install_root.canonical.join("data")).unwrap();
        std::fs::write(
            install_root.canonical.join("data/landscape_init.toml"),
            b"version = \"1.2.3\"\n",
        )
        .unwrap();
        std::fs::write(install_root.canonical.join("data/landscape_init.lock"), b"").unwrap();
        std::fs::write(install_root.canonical.join("data/landscape.toml"), b"").unwrap();

        observe_initialization(&install_root, &state).unwrap();

        assert!(
            layout::territory_state_path().is_file(),
            "the install state must live in the lkit territory"
        );
        assert!(
            !install_root.canonical.join("state").exists(),
            "the landscape root must not hold lkit metadata"
        );
        let updated = super::super::state::load_state(&install_root)
            .unwrap()
            .unwrap();
        assert_eq!(updated.initialization.status, InitStatus::Complete);
        assert!(updated.initialization.lock_present);
        assert!(updated.initialization.initialized_at.is_some());
        assert!(!updated.service.verified);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn observation_repair_fails_when_lock_disappears() {
        let (root, _guard) = temp_root("observe-missing");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        activate_version(&install_root, "1.2.3");
        let state = install_state(
            &install_root,
            StateServiceManager::Systemd,
            InitStatus::Pending,
            &"b".repeat(64),
            1,
        );
        std::fs::create_dir_all(install_root.canonical.join("data")).unwrap();
        std::fs::write(install_root.canonical.join("data/landscape.toml"), b"").unwrap();
        super::super::state::write_state(&install_root, &state).unwrap();

        assert!(observe_initialization(&install_root, &state).is_err());
        let updated = super::super::state::load_state(&install_root)
            .unwrap()
            .unwrap();
        assert_eq!(updated.initialization.status, InitStatus::Pending);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[tokio::test]
    async fn custom_frontend_repair_static_decouples_from_backend_repo_and_supports_prerelease() {
        use std::io::Write;

        let (root, _guard) = temp_root("custom-fe-decoupled");
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        let prerelease_ver = "0.30.0-dev.1";
        activate_version(&install_root, prerelease_ver);
        std::fs::write(
            install_root
                .canonical
                .join("releases")
                .join(prerelease_ver)
                .join("static/index.html"),
            b"<h1>old</h1>",
        )
        .unwrap();

        // 构造扁平根目录布局的第三方前端包（无 static/ 前缀）
        let flat_zip = {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            zip.start_file("index.html", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"<h1>vista-flat</h1>").unwrap();
            zip.finish().unwrap().into_inner()
        };
        let (fe_sha, fe_size) = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(&flat_zip);
            (
                h.finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                flat_zip.len() as u64,
            )
        };
        let fe_files = HashMap::from([
            ("/repository.json".to_string(), br#"{"protocol_version":1}"#.to_vec()),
            (
                "/channels/stable.json".to_string(),
                br#"{"protocol_version":1,"version":"0.1.0"}"#.to_vec(),
            ),
            (
                "/releases/0.1.0/manifest.json".to_string(),
                format!(
                    r#"{{"protocol_version":1,"version":"0.1.0","assets":{{"webserver":{{}},"static":{{"url":"static.zip","sha256":"{fe_sha}","size":{fe_size}}}}}}}"#
                )
                .into_bytes(),
            ),
            ("/releases/0.1.0/static.zip".to_string(), flat_zip),
        ]);
        let fe_server = TestServer::start(move |path| match fe_files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        });

        // 写入自定义前端配置，同时将后端仓库指向一个不可达地址
        std::fs::write(
            layout::territory_config_file(),
            format!(
                "schema_version = 1\n[repository]\nkind = \"http\"\nlocation = \"http://127.0.0.1:1/dead-backend/\"\n[frontend]\nactive = \"vista\"\n[[frontend.sources]]\nid = \"vista\"\nkind = \"http\"\nlocation = \"{}\"\n",
                fe_server.base
            ),
        )
        .unwrap();

        let mut state = install_state(
            &install_root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"b".repeat(64),
            10,
        );
        state.active_version = prerelease_ver.into();
        super::super::state::write_state(&install_root, &state).unwrap();

        let dead_backend =
            provider_for(ProviderKind::Http, "http://127.0.0.1:1/dead-backend/").unwrap();
        repair_static(&install_root, &dead_backend, &state, false)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(install_root.canonical.join("current/static/index.html")).unwrap(),
            b"<h1>vista-flat</h1>"
        );
        let updated = super::super::state::load_state(&install_root)
            .unwrap()
            .unwrap();
        let deployed = updated.frontend.expect("frontend state must be recorded");
        assert_eq!(deployed.origin, FrontendOrigin::Http);
        assert_eq!(deployed.source_id.as_deref(), Some("vista"));
        assert_eq!(deployed.asset_sha256.as_deref(), Some(fe_sha.as_str()));
        assert!(deployed.tree_sha256.is_some());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[tokio::test]
    async fn repair_binary_refuses_prerelease_version_with_guidance() {
        let root =
            std::env::temp_dir().join(format!("lkit-repair-prerelease-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let territory = root.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = layout::test_territory(&territory);
        let install_root = InstallRoot {
            install_root: root.join("install"),
            canonical: root.join("install"),
        };
        let mut state = install_state(
            &install_root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"a".repeat(64),
            10,
        );
        state.active_version = "0.30.0-dev.1".into();
        let provider = provider_for(ProviderKind::Http, "http://127.0.0.1:1/unused/").unwrap();
        let manager = crate::service::systemd::workflow_fixture::new(&root);
        let health = super::super::health::HealthOptions {
            docs: FakeDocs,
            ports: Vec::new(),
            startup_timeout: std::time::Duration::from_secs(1),
            stable_duration: std::time::Duration::from_millis(10),
        };
        let options = BinaryRepairOptions {
            export_base_url: "http://127.0.0.1:1".into(),
            token: &|| Ok("tok".into()),
            approved_sha256: None,
            health: &health,
        };
        let err = repair_binary(&install_root, &provider, &state, &manager, &options)
            .await
            .unwrap_err();
        assert!(matches!(err, InstallError::UserRefused(_)));
        assert!(err.to_string().contains("prerelease"));
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn metadata_promotion_commits_and_recovers_on_either_side_of_state_publication() {
        use crate::deployment::{state, transaction};
        let w = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&w.0.join("territory"));
        let root = crate::deployment::root::normalize_install_root(&w.0.join("install")).unwrap();
        let dir = root.canonical.join("releases/1.2.3");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("releases/1.2.3", root.canonical.join("current")).unwrap();
        let binary = dir.join(WEBSERVER_BINARY);
        std::fs::write(&binary, host_elf()).unwrap();
        let original = install_state(
            &root,
            StateServiceManager::Systemd,
            InitStatus::Complete,
            &"c".repeat(64),
            123,
        );
        state::write_state(&root, &original).unwrap();
        let inspection = legality::inspect_backend(&root, &original).unwrap();
        let mut interrupted =
            TransactionFile::new_repair_binary(&root, &semver::Version::new(1, 2, 3)).unwrap();
        interrupted.schema_version = 16;
        transaction::begin(&root, &interrupted).unwrap();
        recover_promotion(&root, &interrupted).unwrap();
        assert!(transaction::find_unfinished(&root).unwrap().is_none());
        assert_eq!(state::load_state(&root).unwrap().unwrap(), original);
        promote_metadata(&root, &original, &inspection, "github:official".into()).unwrap();
        let updated = state::load_state(&root).unwrap().unwrap();
        assert!(
            legality::inspect_backend(&root, &updated)
                .unwrap()
                .status
                .is_official()
        );
        let mut tx = transaction::find_committed_operation(&root, transaction::Operation::Repair)
            .unwrap()
            .unwrap();
        assert_eq!(tx.schema_version, 16);
        assert!(tx.backup.is_none());
        assert!(transaction::mark_phase(&root, &tx, Phase::Stopping).is_err());
        tx.phase = Phase::Preparing;
        transaction::persist(&root, &tx).unwrap();
        recover_promotion(&root, &tx).unwrap();
        assert!(transaction::find_unfinished(&root).unwrap().is_none());
        assert_eq!(state::load_state(&root).unwrap().unwrap(), updated);
        assert!(!layout::territory_backups_dir().exists());
        assert_eq!(std::fs::read(&binary).unwrap(), &host_elf());
    }
}
