use crate::daemon_operations as ops;
use crate::deployment::{
    plan::{InstallError, RepositoryChoice},
    root::InstallRoot,
    runtime::InstallRuntime,
    state::{self, InitStatus, StateServiceManager},
};
use crate::workflows::install;
use std::process::ExitCode;

#[derive(Debug, clap::Args)]
pub struct Reconcile {
    #[arg(long, num_args = 0..=1, value_name = "BASE_URL")]
    pub repository: Option<Option<String>>,
    #[arg(long)]
    pub accept_service_change: bool,
    #[cfg(feature = "test-support")]
    #[arg(long, hide = true)]
    pub test_runtime: Option<std::path::PathBuf>,
}

pub async fn run(args: &Reconcile) -> ExitCode {
    #[cfg(feature = "test-support")]
    if let Some(path) = args.test_runtime.as_deref() {
        match InstallRuntime::from_test_file(path) {
            Ok(runtime) if runtime.inline_fixture() => return run_fixture(args, runtime).await,
            Ok(_) => {}
            Err(error) => {
                eprintln!("reconcile: {error}");
                return super::manage::exit_code(&error);
            }
        }
    }
    match submit(args).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("reconcile: {error}");
            super::manage::exit_code(&error)
        }
    }
}

fn observe_pending(root: &InstallRoot, installed: &state::InstallState) -> bool {
    let data = root.canonical.join("data");
    installed.initialization.status == InitStatus::Pending
        && data.join("landscape_init.lock").is_file()
        && data.join("landscape.toml").is_file()
}

// Reconcile also reports a broken current link or installation root as a
// recovery failure. Limit this rule to the activation check, never config.
pub(crate) fn load_state(root: &InstallRoot) -> Result<Option<state::InstallState>, InstallError> {
    state::load_state(root).map_err(|error| match error {
        InstallError::CorruptedState(_) => InstallError::RecoveryRequired(error.to_string()),
        other => other,
    })
}

async fn submit(args: &Reconcile) -> Result<u8, InstallError> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(InstallError::UnsupportedPlatform(crate::tr!(
            crate::keys::MANAGE_MUST_RUN_AS_ROOT
        )));
    }
    crate::daemon::require_capability("operations-v3.pid")?;
    let missing = || InstallError::ParameterUsage("no installed landscape found".into());
    let root = state::discover_landscape_root()?.ok_or_else(missing)?;
    let installed = load_state(&root)?.ok_or_else(missing)?;
    let repository = super::manage::repository_override(&args.repository);
    if let Some(choice) = &repository {
        choice.clone().resolve()?;
    }
    let mut approved = None;
    if installed.service.manager == StateServiceManager::Systemd
        && !observe_pending(&root, &installed)
    {
        let content =
            std::fs::read_to_string(root.canonical.join("service/landscape-router.service"))?;
        crate::service::systemd::validate_unit(&content, &root.canonical)?;
        let digest = install::hash_str(&content);
        if installed.service.definition_sha256.as_ref() != Some(&digest) {
            if !args.accept_service_change {
                if crate::interaction::interactive::is_non_interactive() {
                    return Err(InstallError::ParameterUsage(
                        "service definition changed; use --accept-service-change".into(),
                    ));
                }
                if !crate::interaction::interactive::confirm(&crate::tr!(
                    crate::keys::EXISTING_KEEP_MODIFIED_UNIT
                ))? {
                    return Err(InstallError::UserRefused(
                        "service definition change declined".into(),
                    ));
                }
            }
            approved = Some(digest);
        } else if args.accept_service_change {
            eprintln!(
                "reconcile: {}",
                crate::tr!(crate::keys::EXISTING_ACCEPT_SERVICE_CHANGE_IGNORED_UNIT)
            );
        }
    } else if args.accept_service_change
        && installed.service.manager != StateServiceManager::Systemd
    {
        eprintln!(
            "reconcile: {}",
            crate::tr!(crate::keys::EXISTING_ACCEPT_SERVICE_CHANGE_IGNORED_NO_UNIT)
        );
    }
    ops::submit_reconcile(
        root.canonical.to_string_lossy().into_owned(),
        ops::installation_identity(&installed)?,
        repository,
        approved,
    )
    .await
}

pub(crate) async fn run_locked(
    root: &InstallRoot,
    installed: &state::InstallState,
    runtime: &InstallRuntime,
    repository: Option<RepositoryChoice>,
    approved: Option<&str>,
) -> Result<String, InstallError> {
    super::manage::check_host_conflicts(
        crate::deployment::plan::StatePresence::Installed,
        &root.canonical,
        &Some(installed.clone()),
        runtime,
        false,
        false,
    )?;
    install::run_preflight(&root.canonical, Some(installed), false, runtime, false)?;
    if observe_pending(root, installed) {
        crate::workflows::repair::observe_initialization(root, installed)?;
        return Ok(crate::tr!(
            crate::keys::EXISTING_OBSERVED_INITIALIZATION_COMPLETION
        ));
    }
    super::existing::same_version_install(
        approved.is_some(),
        super::existing::Approval::Reconcile(approved),
        root,
        installed,
        repository.map(RepositoryChoice::resolve).transpose()?,
        runtime.service_manager.as_ref(),
    )
    .await?;
    Ok(crate::tr!(
        crate::keys::EXISTING_VERSION_INSTALLED_AND_VERIFIED,
        version = installed.active_version
    ))
}

#[cfg(feature = "test-support")]
async fn run_fixture(args: &Reconcile, runtime: InstallRuntime) -> ExitCode {
    use super::manage::{InstallRequest, RequestMode};
    super::manage::run_local_request(
        &InstallRequest {
            mode: RequestMode::Reconcile,
            version: None,
            repository: super::manage::repository_override(&args.repository),
            install_dir: None,
            admin_user: None,
            password_file: None,
            interactive_password: None,
            repair_static: false,
            repair_official: false,
            repair_binary: false,
            allow_no_backup: false,
            accept_service_change: args.accept_service_change,
            force: false,
            takeover_network: false,
            network_plan: None,
            console_confirmed: false,
        },
        runtime,
    )
    .await
}
