use crate::deployment::runtime::InstallRuntime;
#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;

use super::manage::{InstallRequest, RequestMode};
use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RepairTarget {
    Static,
    Binary,
    Service,
}

#[derive(Debug, Args)]
pub struct Repair {
    #[arg(value_enum)]
    pub target: RepairTarget,
    #[arg(long, num_args = 0..=1, value_name = "BASE_URL")]
    pub repository: Option<Option<String>>,
    /// Ignore custom frontend sources and use the official repository unless --repository is given
    #[arg(long)]
    pub official: bool,
    /// Authorize replacing the backend currently on disk
    #[arg(long)]
    pub yes: bool,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

pub async fn run(args: &Repair) -> ExitCode {
    if (args.yes && args.target != RepairTarget::Binary)
        || (args.target == RepairTarget::Service && (args.repository.is_some() || args.official))
        || (args.target == RepairTarget::Binary && args.official)
    {
        eprintln!("lkit: invalid options for repair target");
        return ExitCode::from(2);
    }
    let runtime = match InstallRuntime::for_command(
        #[cfg(feature = "test-support")]
        args.test_runtime.as_deref(),
    ) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("lkit: {error}");
            return super::manage::exit_code(&error);
        }
    };
    if !runtime.inline_fixture() {
        use crate::daemon_operations::Kind;
        let kind = match args.target {
            RepairTarget::Service => Kind::Service,
            RepairTarget::Static => Kind::Static,
            RepairTarget::Binary => Kind::Binary,
        };
        return match crate::daemon_operations::submit_and_wait(
            &runtime,
            kind,
            super::manage::repository_override(&args.repository),
            args.official,
            args.yes,
        )
        .await
        {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("lkit repair: {error}");
                super::manage::exit_code(&error)
            }
        };
    }
    #[cfg(feature = "test-support")]
    if args.target == RepairTarget::Service {
        return service_result(crate::workflows::repair_service::run(&runtime));
    }
    let binary = args.target == RepairTarget::Binary;
    super::manage::run_local_request(
        &InstallRequest {
            mode: if binary {
                RequestMode::RepairBinary { yes: args.yes }
            } else {
                RequestMode::RepairStatic
            },
            version: None,
            repository: super::manage::repository_override(&args.repository),
            install_dir: None,
            admin_user: None,
            password_file: None,
            interactive_password: None,
            repair_static: !binary,
            repair_binary: binary,
            repair_official: !binary && args.official,
            allow_no_backup: false,
            accept_service_change: false,
            force: false,
            takeover_network: false,
            network_plan: None,
            console_confirmed: false,
        },
        runtime,
    )
    .await
}

#[cfg(feature = "test-support")]
fn service_result(result: Result<(), crate::deployment::plan::InstallError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lkit repair service: {error}");
            super::manage::exit_code(&error)
        }
    }
}
