use super::manage::exit_code;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;

use crate::deployment::runtime::InstallRuntime;
use crate::deployment::{layout, plan, state};
#[cfg(feature = "test-support")]
use crate::deployment::{lock, transaction};
use crate::workflows::restore::RestoreArgs;
#[cfg(feature = "test-support")]
use crate::workflows::restore::{RestoreOptions, RestoreOutcome};

const BOOTSTRAP_CONFIRMATION_REQUIRED: &str =
    "empty-host restore requires --yes and --accept-network-config in non-interactive mode";

#[derive(Debug, Args)]
pub struct Restore {
    /// lkit 地盘 `backups/` 下的备份 ID
    #[arg(long, value_name = "ID", conflicts_with = "file")]
    pub backup: Option<String>,
    /// 外部复制的 `.lkb` 文件路径
    #[arg(long, value_name = "PATH", conflicts_with = "backup")]
    pub file: Option<PathBuf>,
    /// Installation root for empty-host backup installation
    #[arg(long)]
    pub install_dir: Option<PathBuf>,
    /// Authorize the imported network settings on an empty host
    #[arg(long)]
    pub accept_network_config: bool,
    /// 保护备份无法创建时继续,不产生可移植的当前配置快照
    #[arg(long)]
    pub allow_no_backup: bool,
    /// 非交互模式确认恢复
    #[arg(long)]
    pub yes: bool,
    /// 控制台已确认恢复计划（内部参数，交互模式也跳过 tty 确认）
    #[arg(long, hide = true)]
    pub console_confirmed: bool,
    #[arg(skip)]
    pub(crate) confirmed: Option<ConfirmedRestore>,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

impl Restore {
    fn external_file(&self) -> Result<Option<PathBuf>, plan::InstallError> {
        self.file
            .as_deref()
            .map(crate::backup::local::external_path)
            .transpose()
    }

    pub(crate) fn missing_yes(&self, non_interactive: bool) -> bool {
        let confirmed = self.console_confirmed && self.confirmed.is_some();
        non_interactive && !self.yes && !confirmed
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum ConfirmedRestore {
    Installed(RestoreConfirmation),
    Bootstrap {
        root: String,
        request: crate::workflows::bootstrap::Request,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RestoreConfirmation {
    pub root: String,
    pub request: crate::daemon_operations::RestoreRequest,
}

pub(crate) fn confirmed_backup(
    root: &crate::deployment::root::InstallRoot,
    installed: &state::InstallState,
    source: PathBuf,
    prepared: &crate::workflows::restore::PreparedRestore,
) -> Result<RestoreConfirmation, plan::InstallError> {
    Ok(RestoreConfirmation {
        root: root.canonical.to_string_lossy().into_owned(),
        request: crate::daemon_operations::RestoreRequest {
            from_version: installed.active_version.clone(),
            state_identity: crate::daemon_operations::installation_identity(installed)?,
            source: std::path::absolute(source).map_err(plan::InstallError::Io)?,
            backup_id: prepared.metadata.backup_id.clone(),
            backup_sha256: prepared.sha256.clone(),
            target_version: prepared.metadata.landscape_version.clone(),
            allow_no_backup: false,
        },
    })
}

pub async fn run(args: &Restore) -> ExitCode {
    if args.console_confirmed && args.confirmed.is_none() {
        eprintln!("restore: missing restore confirmation context");
        return ExitCode::from(2);
    }
    if args.missing_yes(crate::interaction::interactive::is_non_interactive()) {
        // Only use the state file's presence to choose the empty-host hint.
        let reason = if (args.file.is_some() || args.backup.is_some())
            && matches!(layout::territory_state_path().try_exists(), Ok(false))
        {
            BOOTSTRAP_CONFIRMATION_REQUIRED
        } else {
            crate::workflows::restore::YES_REQUIRED
        };
        let error = plan::InstallError::ParameterUsage(reason.into());
        eprintln!("restore: {error}");
        return exit_code(&error);
    }
    let runtime = match InstallRuntime::for_command(
        #[cfg(feature = "test-support")]
        args.test_runtime.as_deref(),
    ) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    #[cfg(feature = "test-support")]
    if runtime.inline_fixture()
        && args.install_dir.is_none()
        && !args.accept_network_config
        && ((args.file.is_none() && args.backup.is_none())
            || matches!(state::read_state(), Ok(Some(_))))
    {
        return run_inline(args, runtime).await;
    }
    match submit(args, runtime).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("restore: {error}");
            exit_code(&error)
        }
    }
}
async fn submit(args: &Restore, runtime: InstallRuntime) -> Result<u8, plan::InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(plan::InstallError::ParameterUsage(
            "restore requires root".into(),
        ));
    }
    if args.console_confirmed {
        return match args.confirmed.as_ref() {
            Some(ConfirmedRestore::Installed(confirmation)) => {
                crate::daemon_operations::submit_restore_and_wait(
                    confirmation.root.clone(),
                    confirmation.request.clone(),
                    true,
                )
                .await
            }
            Some(ConfirmedRestore::Bootstrap { root, request }) => {
                crate::daemon_operations::bootstrap::submit_and_wait(
                    root.clone(),
                    request.clone(),
                    true,
                )
                .await
            }
            None => Err(plan::InstallError::ParameterUsage(
                "missing restore confirmation context".into(),
            )),
        };
    }
    let file = args.external_file()?;
    if state::read_state()?.is_none() {
        if let Some(path) = &file {
            return submit_bootstrap_file(args, path, &runtime).await;
        }
        if let Some(id) = &args.backup {
            return submit_bootstrap_backup(args, id, &runtime).await;
        }
    }
    if args.install_dir.is_some() || args.accept_network_config {
        return Err(plan::InstallError::ParameterUsage(
            "--install-dir and --accept-network-config require an empty host with --backup or --file"
                .into(),
        ));
    }
    let root = state::discover_landscape_root()?.ok_or_else(|| {
        plan::InstallError::ParameterUsage(crate::tr!(
            crate::keys::RESTORE_REQUIRES_EXISTING_INSTALLATION
        ))
    })?;
    let installed = state::load_state(&root)?.ok_or_else(|| {
        plan::InstallError::ParameterUsage(crate::tr!(
            crate::keys::RESTORE_REQUIRES_EXISTING_INSTALLATION
        ))
    })?;
    let workflow = RestoreArgs {
        backup_id: args.backup.clone(),
        file_path: file,
        allow_no_backup: args.allow_no_backup,
        yes: args.yes,
        console_confirmed: args.console_confirmed,
    };
    let (metadata, mut confirmation) = match (&workflow.backup_id, &workflow.file_path) {
        (Some(id), None) => {
            let review = super::backup::inspect::review(id).await?;
            let confirmation = match review
                .confirmation
                .map_err(plan::InstallError::InvalidBackup)?
            {
                super::backup::inspect::ReviewTarget::Restore(confirmation) => confirmation,
                super::backup::inspect::ReviewTarget::Bootstrap(_) => {
                    return Err(plan::InstallError::Preflight(
                        "installation changed during backup review".into(),
                    ));
                }
            };
            if confirmation.request.state_identity
                != crate::daemon_operations::installation_identity(&installed)?
                || confirmation.root != root.canonical.to_string_lossy()
            {
                return Err(plan::InstallError::Preflight(
                    "installation changed during backup review".into(),
                ));
            }
            (review.metadata, confirmation)
        }
        (None, Some(path)) => {
            let prepared =
                crate::workflows::restore::prepare_restore(&root, &installed, &workflow)?;
            let confirmation = confirmed_backup(&root, &installed, path.clone(), &prepared)?;
            (prepared.metadata, confirmation)
        }
        _ => {
            return Err(plan::InstallError::ParameterUsage(
                "choose one restore backup".into(),
            ));
        }
    };
    crate::workflows::restore::confirm_plan(
        &workflow,
        &installed,
        &metadata,
        &crate::interaction::interactive::confirm,
    )?;
    confirmation.request.allow_no_backup = args.allow_no_backup;
    crate::daemon_operations::submit_restore_and_wait(
        confirmation.root,
        confirmation.request,
        false,
    )
    .await
}

#[cfg(feature = "test-support")]
async fn run_inline(args: &Restore, runtime: InstallRuntime) -> ExitCode {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        eprintln!(
            "restore: {}",
            crate::tr!(crate::keys::MANAGE_MUST_RUN_AS_ROOT)
        );
        return ExitCode::FAILURE;
    }
    let file_path = match args.external_file() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    let normalized = match state::discover_landscape_root() {
        Ok(Some(root)) => root,
        Ok(None) => {
            eprintln!(
                "restore: {}",
                crate::tr!(crate::keys::RESTORE_REQUIRES_EXISTING_INSTALLATION)
            );
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    let _lock = match lock::acquire_install_lock() {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    let health = match runtime.health_options() {
        Ok(health) => health,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    let unfinished = match transaction::find_unfinished(&normalized) {
        Ok(transaction) => transaction,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    };
    if let Some(transaction) = unfinished
        && let Err(error) = transaction::recover_interrupted(
            &normalized,
            &transaction,
            runtime.service_manager.as_ref(),
            &health,
        )
        .await
    {
        eprintln!("restore: {error}");
        return exit_code(&error);
    }
    let Some(state) = (match state::load_state(&normalized) {
        Ok(state) => state,
        Err(error) => {
            eprintln!("restore: {error}");
            return exit_code(&error);
        }
    }) else {
        // 状态在锁后消失(如已完成的卸载事务):按未安装处理。
        eprintln!(
            "restore: {}",
            crate::tr!(crate::keys::RESTORE_REQUIRES_EXISTING_INSTALLATION)
        );
        return ExitCode::from(2);
    };
    let data_dir = normalized.canonical.join("data");
    let options = RestoreOptions {
        export_base_url: runtime.export_base_url.clone(),
        token: &(|| {
            crate::backup::export::read_api_token(
                &data_dir.join("landscape_api_token"),
                runtime.managed_uid,
            )
        }),
        confirm: &|prompt| crate::interaction::interactive::confirm(prompt),
        health: &health,
    };
    let args = RestoreArgs {
        backup_id: args.backup.clone(),
        file_path,
        allow_no_backup: args.allow_no_backup,
        yes: args.yes,
        console_confirmed: args.console_confirmed,
    };
    match crate::workflows::restore::restore_version(
        &normalized,
        &state,
        runtime.service_manager.as_ref(),
        &args,
        &options,
    )
    .await
    {
        Ok(RestoreOutcome::AwaitingConfirmation) => {
            println!(
                "restore: {}",
                crate::tr!(crate::keys::RESTORE_AWAITING_CONFIRMATION)
            );
            ExitCode::SUCCESS
        }
        Ok(RestoreOutcome::Committed { version, backup_id }) => {
            println!(
                "restore: {}",
                crate::tr!(
                    crate::keys::RESTORE_COMMITTED,
                    version = version,
                    backup_id = backup_id
                )
            );
            ExitCode::SUCCESS
        }
        Ok(RestoreOutcome::RolledBack { version }) => {
            eprintln!(
                "restore: {}",
                crate::tr!(crate::keys::RESTORE_FAILED_ROLLED_BACK, version = version)
            );
            ExitCode::from(5)
        }
        Ok(RestoreOutcome::RollbackFailed { version, reason }) => {
            eprintln!(
                "restore: {}",
                crate::tr!(
                    crate::keys::RESTORE_FAILED_ROLLBACK_FAILED,
                    version = version,
                    reason = reason
                )
            );
            ExitCode::from(6)
        }
        Err(error) => {
            eprintln!("restore: {error}");
            exit_code(&error)
        }
    }
}

pub(crate) fn prepare_bootstrap_target(
    install_dir: Option<&std::path::Path>,
    request: &crate::workflows::bootstrap::Request,
    runtime: &InstallRuntime,
) -> Result<crate::deployment::root::InstallRoot, plan::InstallError> {
    let root = crate::deployment::root::normalize_install_root(&plan::select_install_root(
        install_dir,
        None,
    )?)?;
    crate::workflows::bootstrap::validate_root(&root)?;
    crate::daemon::require_capability(crate::daemon_operations::bootstrap::CAPABILITY)?;
    crate::workflows::install::native::ensure_clean_first_install_service(
        runtime.service_manager.as_ref(),
    )?;
    crate::network::takeover::verify_interfaces(&request.network, runtime)?;
    Ok(root)
}

fn check_bootstrap_args(args: &Restore) -> Result<(), plan::InstallError> {
    use crate::interaction::interactive;
    use plan::InstallError;
    if args.allow_no_backup {
        return Err(InstallError::ParameterUsage(
            "--allow-no-backup requires an existing installation".into(),
        ));
    }
    if interactive::is_non_interactive() && (!args.yes || !args.accept_network_config) {
        return Err(InstallError::ParameterUsage(
            BOOTSTRAP_CONFIRMATION_REQUIRED.into(),
        ));
    }
    Ok(())
}

async fn submit_bootstrap_file(
    args: &Restore,
    path: &std::path::Path,
    runtime: &InstallRuntime,
) -> Result<u8, plan::InstallError> {
    use crate::workflows::bootstrap;
    check_bootstrap_args(args)?;
    let root = crate::deployment::root::normalize_install_root(&plan::select_install_root(
        args.install_dir.as_deref(),
        None,
    )?)?;
    bootstrap::validate_root(&root)?;
    crate::daemon::require_capability(crate::daemon_operations::bootstrap::CAPABILITY)?;
    crate::workflows::install::native::ensure_clean_first_install_service(
        runtime.service_manager.as_ref(),
    )?;
    let backup = bootstrap::Backup::open(path, None)?;
    let request = backup.request.clone();
    let id = backup.id.clone();
    let status = backup.status;
    drop(backup);
    crate::network::takeover::verify_interfaces(&request.network, runtime)?;
    confirm_and_submit_bootstrap(args, &root, &id, status, request).await
}

async fn submit_bootstrap_backup(
    args: &Restore,
    id: &str,
    runtime: &InstallRuntime,
) -> Result<u8, plan::InstallError> {
    super::backup::validate_id(id)?;
    check_bootstrap_args(args)?;
    let root = crate::deployment::root::normalize_install_root(&plan::select_install_root(
        args.install_dir.as_deref(),
        None,
    )?)?;
    crate::workflows::bootstrap::validate_root(&root)?;
    crate::daemon::require_capability(crate::daemon_operations::bootstrap::CAPABILITY)?;
    crate::workflows::install::native::ensure_clean_first_install_service(
        runtime.service_manager.as_ref(),
    )?;
    let review = super::backup::inspect::review(id).await?;
    let request = match review
        .confirmation
        .map_err(plan::InstallError::InvalidBackup)?
    {
        super::backup::inspect::ReviewTarget::Bootstrap(request) => request,
        super::backup::inspect::ReviewTarget::Restore(_) => {
            return Err(plan::InstallError::Preflight(
                "installation changed during backup review".into(),
            ));
        }
    };
    crate::network::takeover::verify_interfaces(&request.network, runtime)?;
    let status = review.metadata.backend_status_label();
    confirm_and_submit_bootstrap(args, &root, &review.metadata.backup_id, status, request).await
}

async fn confirm_and_submit_bootstrap(
    args: &Restore,
    root: &crate::deployment::root::InstallRoot,
    backup_id: &str,
    status: &str,
    request: crate::workflows::bootstrap::Request,
) -> Result<u8, plan::InstallError> {
    use crate::interaction::interactive;
    use plan::InstallError;
    let network = &request.network;
    eprintln!(
        "Restore minimal backup {backup_id} to {}. This runs Landscape {} as root (backup backend label {status}, unverified).",
        root.canonical.display(),
        request.version,
    );
    eprintln!(
        "Import the original administrator credentials, interface bindings, routes, NAT and DNS. Runtime data outside the backup is unavailable."
    );
    for nic in &network.selected_macs {
        eprintln!("{} ({})", nic.name, nic.mac);
    }
    eprintln!("Landscape applies the network settings and management address from the backup.");
    eprintln!(
        "After reconnecting run `lkit network confirm`. Timeout or reboot before confirmation restores the original host."
    );
    if !args.accept_network_config && !interactive::confirm("Authorize this network takeover?")? {
        return Err(InstallError::UserRefused(
            "network takeover declined".into(),
        ));
    }
    if !args.yes
        && !interactive::confirm("Trust this backup and perform the first install as root?")?
    {
        return Err(InstallError::UserRefused(
            "backup installation declined".into(),
        ));
    }
    crate::daemon_operations::bootstrap::submit_and_wait(
        root.canonical.display().to_string(),
        request,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_cli_accepts_bootstrap_flags_with_backup_or_file() {
        let parse = |args: &[&str]| {
            crate::cli::localized_command()
                .try_get_matches_from(["lkit", "restore"].into_iter().chain(args.iter().copied()))
        };
        let id = "20260807-131500-ab12cd34";
        assert!(
            parse(&[
                "--backup",
                id,
                "--install-dir",
                "/srv/landscape",
                "--accept-network-config",
                "--yes",
            ])
            .is_ok()
        );
        assert!(
            parse(&[
                "--file",
                "./backup.lkb",
                "--install-dir",
                "/srv/landscape",
                "--accept-network-config",
                "--yes",
            ])
            .is_ok()
        );
        assert!(parse(&["--backup", id, "--file", "./backup.lkb"]).is_err());
    }

    #[test]
    fn bootstrap_arg_checks_reject_allow_no_backup_and_missing_confirmations() {
        let _guard = crate::interaction::interactive::test_guard();
        crate::interaction::interactive::configure(true);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::interaction::interactive::configure(false);
            }
        }
        let _reset = Reset;
        let base = || Restore {
            backup: Some("20260807-131500-ab12cd34".into()),
            file: None,
            install_dir: None,
            accept_network_config: true,
            allow_no_backup: false,
            yes: true,
            console_confirmed: false,
            confirmed: None,
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        assert!(check_bootstrap_args(&base()).is_ok());

        let mut no_backup = base();
        no_backup.allow_no_backup = true;
        assert!(matches!(
            check_bootstrap_args(&no_backup),
            Err(plan::InstallError::ParameterUsage(_))
        ));

        let mut no_accept = base();
        no_accept.accept_network_config = false;
        assert!(matches!(
            check_bootstrap_args(&no_accept),
            Err(plan::InstallError::ParameterUsage(_))
        ));

        let mut no_yes = base();
        no_yes.yes = false;
        assert!(matches!(
            check_bootstrap_args(&no_yes),
            Err(plan::InstallError::ParameterUsage(_))
        ));
    }
}
