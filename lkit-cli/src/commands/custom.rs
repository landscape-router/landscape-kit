use super::frontend::prompt_yes;
use crate::interaction::interactive::is_non_interactive;
use crate::{
    daemon_operations::{
        SwitchRequest,
        custom::{self, CustomRequest},
        installation_identity,
    },
    deployment::{
        legality::{self, BackendStatus},
        plan::{self, InstallError},
        root,
        runtime::InstallRuntime,
        state,
    },
    package,
    strict_tar::invalid,
};
use std::{path::PathBuf, process::ExitCode};

#[derive(Debug, clap::Subcommand)]
enum Action {
    Confirm {
        #[arg(long, value_name = "ID", value_parser = super::parse_operation_or_transaction_id)]
        transaction: Option<String>,
    },
    Rollback {
        #[arg(long, value_name = "ID", value_parser = super::parse_operation_or_transaction_id)]
        transaction: Option<String>,
    },
}
#[derive(Debug, Default, clap::Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Custom {
    #[arg(value_name = "PACKAGE_FILE")]
    file: Option<PathBuf>,
    #[command(subcommand)]
    action: Option<Action>,
    #[arg(long, conflicts_with = "allow_no_backup")]
    allow_same_version: bool,
    #[arg(long,value_parser=crate::workflows::trial::duration,conflicts_with="allow_no_backup")]
    trial: Option<u64>,
    #[arg(long)]
    install_dir: Option<PathBuf>,
    #[arg(long)]
    admin_user: Option<String>,
    #[arg(long)]
    password_file: Option<PathBuf>,
    #[arg(long)]
    takeover_network: bool,
    #[arg(long,num_args=0..=1)]
    repository: Option<Option<String>>,
    #[arg(long)]
    no_probe: bool,
    #[arg(long)]
    expect_sha256: Option<String>,
    #[arg(long)]
    keep_frontend: bool,
    #[arg(long)]
    accept_drift: bool,
    #[arg(long)]
    accept_service_change: bool,
    #[arg(long)]
    allow_no_backup: bool,
    #[arg(long)]
    yes: bool,
}
impl Custom {
    pub(crate) fn trial_decision(id: &str, confirm: bool) -> Self {
        Self {
            action: Some(if confirm {
                Action::Confirm {
                    transaction: Some(id.into()),
                }
            } else {
                Action::Rollback {
                    transaction: Some(id.into()),
                }
            }),
            ..Self::default()
        }
    }
}
pub async fn run(args: Custom) -> ExitCode {
    match submit(args).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("custom: {e}");
            super::manage::exit_code(&e)
        }
    }
}
async fn submit(a: Custom) -> Result<u8, InstallError> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(InstallError::Preflight(
            "custom deployment requires root".into(),
        ));
    }
    if let Some(action) = a.action {
        let (confirm, expected) = match action {
            Action::Confirm { transaction } => (true, transaction),
            Action::Rollback { transaction } => (false, transaction),
        };
        let id = match expected {
            Some(id) => id,
            None => {
                let root =
                    state::discover_landscape_root()?.ok_or_else(|| invalid("no installation"))?;
                let tx = crate::deployment::transaction::find_unfinished(&root)?
                    .ok_or_else(|| invalid("no pending custom trial"))?;
                crate::workflows::trial::validate_decision(&tx, confirm)?;
                tx.transaction_id
            }
        };
        return crate::daemon_operations::submit_trial_and_wait(confirm, id).await;
    }
    let file = a
        .file
        .ok_or_else(|| invalid("expected a package file, confirm or rollback"))?;
    let p = package::verify(&file, a.expect_sha256.as_deref())?;
    let m = &p.manifest;
    m.check_host()?;
    let installed = state::read_state()?;
    let runtime = InstallRuntime::production();
    let mut request = CustomRequest {
        version: m.version.clone(),
        sha256: p.sha256.clone(),
        admin_user: None,
        network: None,
        keep_frontend: a.keep_frontend,
        accept_drift: a.accept_drift,
        no_probe: a.no_probe,
        authorized: false,
        allow_same_version: a.allow_same_version,
        trial: a.trial,
    };
    let (root, switch) = if let Some(state) = installed {
        if a.install_dir.is_some()
            || a.admin_user.is_some()
            || a.password_file.is_some()
            || a.takeover_network
        {
            return Err(invalid(
                "installation options only apply to a first install",
            ));
        }
        let from = lkit_repository::parse_deploy_version(&state.active_version).map_err(invalid)?;
        if m.version()? == from && !a.allow_same_version {
            if a.yes || is_non_interactive() || a.allow_no_backup {
                return Err(invalid(
                    "same-version replacement requires --allow-same-version and a protection backup",
                ));
            }
            prompt_yes("Replace this entire release at the same version? Type yes: ")?;
            request.allow_same_version = true;
        }
        if m.version()? < from {
            return Err(invalid(
                "custom requires a higher version, use lkit restore for downgrades",
            ));
        }
        let root =
            state::discover_landscape_root()?.ok_or_else(|| invalid("installation missing"))?;
        let status = legality::inspect_backend(&root, &state)?.status;
        if status == BackendStatus::Drifted && !a.accept_drift {
            if is_non_interactive() || a.yes {
                return Err(InstallError::UserRefused(
                    "backend drift detected, pass --accept-drift".into(),
                ));
            }
            prompt_yes("Backend has drifted. Type yes to replace it: ")?;
            request.accept_drift = true;
        }
        let switch = SwitchRequest {
            official_frontend: false,
            approval: None,
            state_identity: installation_identity(&state)?,
            from_version: state.active_version,
            target: m.version.clone(),
            repository: super::manage::repository_override(&a.repository),
            accept_service_change: a.accept_service_change,
            allow_no_backup: a.allow_no_backup,
            accept_custom_backend: true,
            no_probe: a.no_probe,
        };
        (root, Some(switch))
    } else {
        crate::network::config_cli::require_install_version(&m.version()?)?;
        if a.trial.is_some()
            || a.allow_same_version
            || a.keep_frontend
            || a.allow_no_backup
            || a.accept_drift
            || a.accept_service_change
        {
            return Err(invalid("switch options require an installation"));
        }
        if m.assets.pages.is_none()
            && crate::deployment::config::resolve_active_frontend()?.is_none()
        {
            return Err(invalid(
                "first installation needs static.zip or an active frontend source",
            ));
        }
        let selected = plan::select_install_root(
            a.install_dir.as_deref(),
            std::env::var("LKIT_INSTALL_DIR").ok().as_deref(),
        )?;
        let root = root::normalize_install_root(&selected)?;
        crate::workflows::install::native::validate_root(&root)?;
        (root, None)
    };
    let pages = if m.assets.pages.is_some() && !a.keep_frontend {
        "package"
    } else if switch.is_some() {
        "current static snapshot"
    } else {
        "configured frontend source"
    };
    eprintln!(
        "{}\nPackage SHA-256 {}\nFrontend {pages}\nThis program will run as root and can modify the host. Rollback covers only managed files, services and network snapshots.",
        serde_json::to_string_pretty(m)?,
        p.sha256
    );
    if !a.yes {
        if is_non_interactive() {
            return Err(invalid("non-interactive custom deployment requires --yes"));
        }
        prompt_yes("Type yes to authorize root execution: ")?;
    }
    request.authorized = true;
    crate::daemon::require_capability(custom::CAPABILITY)?;
    let mut password = None;
    if switch.is_none() {
        let install = super::Install {
            version: None,
            repository: None,
            install_dir: a.install_dir,
            admin_user: a.admin_user,
            password_file: a.password_file,
            interactive_password: None,
            from_console: false,
            force: false,
            takeover_network: a.takeover_network,
            network_plan: None,
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        let c = super::manage::resolve_credentials(&install.request(None), runtime.managed_uid)?;
        request.admin_user = Some(c.admin_user);
        password = Some(c.password);
        if a.takeover_network {
            crate::network::takeover::preflight(&runtime)?;
            let (interfaces, routes) =
                crate::network::discovery::discover(&runtime.sys_class_net, &runtime.ip_command)?;
            request.network = Some(crate::network::discovery::prompt_plan(
                &interfaces,
                &routes,
                &mut crate::interaction::interactive::Tty::open()?,
            )?);
        }
    }
    custom::submit_and_wait(
        root.canonical.to_string_lossy().into_owned(),
        request,
        switch,
        p,
        password.as_deref(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Args, Command, FromArgMatches};
    #[test]
    fn parses_trial_decisions_and_rejects_unprotected_swaps() {
        let parse = |args: Vec<&str>| {
            Custom::augment_args(Command::new("custom"))
                .try_get_matches_from(args)
                .and_then(|m| Custom::from_arg_matches(&m))
        };
        assert!(matches!(
            parse(vec!["custom", "confirm"]).unwrap().action,
            Some(Action::Confirm { .. })
        ));
        assert!(matches!(
            parse(vec!["custom", "rollback"]).unwrap().action,
            Some(Action::Rollback { .. })
        ));
        assert_eq!(
            parse(vec!["custom", "f", "--trial", "5m"]).unwrap().trial,
            Some(300)
        );
        assert!(
            parse(vec![
                "custom",
                "p",
                "--allow-no-backup",
                "--allow-same-version"
            ])
            .is_err()
        );
    }
}
