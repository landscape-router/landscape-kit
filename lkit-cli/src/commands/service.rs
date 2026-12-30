//! Manage the registered Landscape service. lkit self restart controls the daemon itself.
use crate::daemon_client::{self, operations};
use crate::deployment::plan::InstallError;
use std::process::ExitCode;

#[derive(Debug, clap::Args)]
pub struct Service {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    Status,
    Restart {
        #[arg(long, value_name = "TOKEN")]
        confirm_drift: Option<String>,
    },
}

impl Service {
    pub(crate) fn restart() -> Self {
        Self {
            action: Action::Restart {
                confirm_drift: None,
            },
        }
    }
}

pub async fn run(command: Service) -> ExitCode {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("{}", crate::tr!(crate::keys::MANAGE_MUST_RUN_AS_ROOT));
        return ExitCode::FAILURE;
    }
    let result = match command.action {
        Action::Status => daemon_client::service_status()
            .await
            .map(|status| println!("{status}")),
        Action::Restart { confirm_drift } => restart(confirm_drift.as_deref()).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lkit service: {error}");
            super::manage::exit_code(&error)
        }
    }
}

async fn restart(confirmation: Option<&str>) -> Result<(), InstallError> {
    let id = operations::restart(confirmation).await?;
    crate::daemon_operations::announce(&id);
    operations::maintenance(&id, "service_restart", |_| {}).await?;
    println!("{}", crate::tr!("tasks.restarted"));
    Ok(())
}
