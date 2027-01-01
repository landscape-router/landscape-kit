use super::*;
use crate::deployment::{plan, root, runtime::InstallRuntime, state, transaction};
use lkit_hostnet::ownership::Manager;

fn takeover_error(mode: Option<NetworkTakeover>, error: plan::InstallError) -> plan::InstallError {
    if mode != Some(NetworkTakeover::Auto) {
        return error;
    }
    match error {
        plan::InstallError::UnsupportedPlatform(reason) => plan::InstallError::UnsupportedPlatform(
            crate::tr!("console.takeover_auto_failed", error = reason),
        ),
        plan::InstallError::Preflight(reason) => plan::InstallError::Preflight(crate::tr!(
            "console.takeover_auto_failed",
            error = reason
        )),
        other => {
            plan::InstallError::Preflight(crate::tr!("console.takeover_auto_failed", error = other))
        }
    }
}

fn resolve_manager(
    mode: NetworkTakeover,
    detect: impl FnOnce() -> Result<Manager, plan::InstallError>,
) -> Result<Option<Manager>, plan::InstallError> {
    match mode {
        NetworkTakeover::Exclusive => Ok(None),
        NetworkTakeover::Interfaces | NetworkTakeover::Auto => detect()
            .map(Some)
            .map_err(|error| takeover_error(Some(mode), error)),
    }
}

pub(super) async fn run(args: &Install, runtime: InstallRuntime) -> ExitCode {
    match submit(args, runtime).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("install: {e}");
            super::super::manage::exit_code(&e)
        }
    }
}
async fn submit(args: &Install, runtime: InstallRuntime) -> Result<u8, plan::InstallError> {
    if state::read_state()?.is_some() {
        return Err(plan::InstallError::ParameterUsage(
            "Landscape is already installed; uninstall it before installing again".into(),
        ));
    }
    let takeover = args.takeover();
    if args.network_plan.is_some() && takeover.is_none() {
        return Err(plan::InstallError::ParameterUsage(
            "install requires a structured takeover plan; internal plan files are unsupported"
                .into(),
        ));
    }
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(plan::InstallError::UnsupportedPlatform(
            "install requires root".into(),
        ));
    }
    let selected = plan::select_install_root(
        args.install_dir.as_deref(),
        std::env::var("LKIT_INSTALL_DIR").ok().as_deref(),
    )?;
    let root = root::normalize_install_root(&selected)?;
    crate::workflows::install::native::validate_root(&root)?;
    if transaction::find_unfinished(&root)?.is_some() {
        return Err(plan::InstallError::ParameterUsage(
            "unfinished transaction; inspect lkit network status or wait for daemon recovery"
                .into(),
        ));
    }
    let target = plan::TargetVersion::parse_install(args.version.as_deref().unwrap_or("latest"))?;
    let repository = super::super::manage::repository_override(&args.repository)
        .map(Ok)
        .unwrap_or_else(crate::deployment::config::resolve_default_choice)?;
    repository.clone().resolve()?;
    crate::daemon::require_capability(if args.requires_interface_manager() {
        crate::daemon_operations::INSTALL_INTERFACES_CAPABILITY
    } else {
        "install-v1.pid"
    })
    .map_err(|error| takeover_error(takeover, error))?;
    crate::workflows::install::require_manager(runtime.service_manager.as_ref())?;
    if takeover.is_some() {
        crate::network::takeover::preflight(&runtime)?;
    }
    crate::service::preflight::run_preflight(
        &root.canonical,
        None,
        false,
        &runtime,
        takeover.is_some(),
    )?;
    let credentials =
        super::super::manage::resolve_credentials(&args.request(None), runtime.managed_uid)?;
    plan::validate_admin_user(&credentials.admin_user)?;
    let (network, interface_manager) = if let Some(mode) = takeover {
        let plan = if let Some(plan) = &args.network_plan {
            plan.validate()?;
            plan.clone()
        } else {
            let (interfaces, routes) =
                crate::network::discovery::discover(&runtime.sys_class_net, &runtime.ip_command)?;
            let mut tty = crate::interaction::interactive::Tty::open()?;
            eprintln!(
                "{}\n{}",
                mode.scope(),
                crate::tr!("console.takeover_global")
            );
            crate::network::discovery::prompt_plan(&interfaces, &routes, &mut tty)?
        };
        let manager =
            resolve_manager(mode, || crate::network::interfaces::detect(&runtime, &plan))?;
        (Some(plan), manager)
    } else {
        (None, None)
    };
    crate::daemon_operations::submit_install_and_wait(
        root.canonical.to_string_lossy().into_owned(),
        crate::daemon_operations::InstallRequest {
            target: target.to_string(),
            repository,
            admin_user: credentials.admin_user,
            network,
            interface_manager,
        },
        &credentials.password,
        args.from_console,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_exclusive_takeover_can_skip_the_manager() {
        assert_eq!(
            resolve_manager(NetworkTakeover::Exclusive, || panic!(
                "unexpected detection"
            ))
            .unwrap(),
            None
        );
        for mode in [NetworkTakeover::Auto, NetworkTakeover::Interfaces] {
            assert_eq!(
                resolve_manager(mode, || Ok(Manager::Networkd)).unwrap(),
                Some(Manager::Networkd)
            );
            let error = resolve_manager(mode, || {
                Err(plan::InstallError::UnsupportedPlatform(
                    "unsupported manager".into(),
                ))
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("unsupported manager"));
            assert_eq!(
                error.contains("--network-takeover exclusive"),
                mode == NetworkTakeover::Auto
            );
        }
    }
}
