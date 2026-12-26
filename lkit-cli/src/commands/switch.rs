#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;

use super::manage::{InstallRequest, RequestMode};

#[derive(Debug, Args)]
pub struct Switch {
    #[arg(long, value_name = "VERSION")]
    pub version: String,
    #[arg(long, num_args = 0..=1, value_name = "BASE_URL")]
    pub repository: Option<Option<String>>,
    /// Allow replacing a non-official (`custom` / `drifted`) backend during upgrade
    #[arg(long)]
    pub accept_custom_backend: bool,
    /// Disable automatic read-only official checksum probing for this command
    #[arg(long)]
    pub no_probe: bool,
    #[arg(long)]
    pub accept_service_change: bool,
    /// Allow switching while the managed service is stopped; no .lkb backup is
    /// created in this case and automatic rollback cannot restore previous data
    #[arg(long)]
    pub allow_no_backup: bool,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

pub async fn run(args: &Switch) -> ExitCode {
    match native_runtime(args) {
        Ok(Some(runtime)) => {
            return match submit(args, &runtime).await {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    eprintln!("lkit switch: {error}");
                    super::manage::exit_code(&error)
                }
            };
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("lkit switch: {error}");
            return super::manage::exit_code(&error);
        }
    }

    super::manage::run_request(&InstallRequest {
        mode: RequestMode::Switch {
            accept_custom_backend: args.accept_custom_backend,
            no_probe: args.no_probe,
        },
        version: Some(args.version.clone()),
        repository: super::manage::repository_override(&args.repository),
        install_dir: None,
        admin_user: None,
        password_file: None,
        interactive_password: None,
        repair_static: false,
        repair_official: false,
        repair_binary: false,
        allow_no_backup: args.allow_no_backup,
        accept_service_change: args.accept_service_change,
        force: false,
        takeover_network: false,
        network_plan: None,
        console_confirmed: false,
        #[cfg(feature = "test-support")]
        test_runtime: args.test_runtime.clone(),
    })
    .await
}

fn native_runtime(
    _args: &Switch,
) -> Result<Option<crate::deployment::runtime::InstallRuntime>, crate::deployment::plan::InstallError>
{
    #[cfg(feature = "test-support")]
    if let Some(path) = &_args.test_runtime {
        if !crate::deployment::runtime::InstallRuntime::test_uses_daemon(path)? {
            return Ok(None);
        }
        return crate::deployment::runtime::InstallRuntime::from_test_file(path).map(Some);
    }
    Ok(Some(
        crate::deployment::runtime::InstallRuntime::production(),
    ))
}
async fn submit(
    args: &Switch,
    runtime: &crate::deployment::runtime::InstallRuntime,
) -> Result<u8, crate::deployment::plan::InstallError> {
    use crate::deployment::{plan::InstallError, state};
    let target = crate::deployment::plan::TargetVersion::parse(&args.version)?;
    let installed = state::read_state()?
        .ok_or_else(|| InstallError::ParameterUsage("no Landscape installation".into()))?;
    let mut accept_custom_backend = args.accept_custom_backend;
    let mut repository = super::manage::repository_override(&args.repository);
    let mut version = args.version.clone();
    if !accept_custom_backend && let Ok(mut tty) = crate::interaction::interactive::Tty::open() {
        use crate::deployment::legality;
        let root = state::discover_landscape_root()?
            .ok_or_else(|| InstallError::Preflight("no Landscape installation".into()))?;
        let inspection = legality::inspect_backend(&root, &installed)?;
        let current = lkit_repository::parse_deploy_version(&installed.active_version)
            .map_err(|e| InstallError::CorruptedState(e.to_string()))?;
        let (status, _) = legality::evaluate_with_probe(
            &inspection,
            &current,
            crate::workflows::install::architecture_from_state(&installed),
            legality::probe_enabled(args.no_probe),
        )
        .await;
        if !status.is_official() {
            let choice = match repository.clone() {
                Some(choice) => choice,
                None => crate::deployment::config::resolve_default_choice()?,
            };
            let resolved =
                super::update::resolve_update_target(&installed, &choice, &target).await?;
            if resolved.target > current {
                if !tty.confirm(&format!(
                    "Current backend is {}. Type yes to replace it with Landscape {}",
                    status.label(),
                    resolved.target
                ))? {
                    return Err(InstallError::UserRefused("switch cancelled".into()));
                }
                accept_custom_backend = true;
                version = resolved.target.to_string();
                repository = Some(resolved.repository);
            }
        }
    }
    crate::daemon_operations::submit_switch_and_wait(
        runtime,
        crate::daemon_operations::SwitchRequest {
            official_frontend: false,
            state_identity: crate::daemon_operations::installation_identity(&installed)?,
            from_version: installed.active_version,
            target: version,
            repository,
            accept_service_change: args.accept_service_change,
            allow_no_backup: args.allow_no_backup,
            accept_custom_backend,
            no_probe: args.no_probe,
        },
    )
    .await
}
