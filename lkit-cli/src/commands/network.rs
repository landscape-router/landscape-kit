#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct Network {
    #[command(subcommand)]
    pub action: NetworkAction,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true, global = true)]
    pub test_runtime: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum NetworkAction {
    /// Validate the Landscape service startup recovery barrier
    #[command(hide = true)]
    StartupCheck,
    /// Show pending network changes or the committed network takeover
    Status,
    /// Confirm connectivity after installation, reinitialization or restore
    Confirm {
        /// Only confirm this transaction
        #[arg(long, value_name = "ID", value_parser = super::parse_operation_or_transaction_id)]
        transaction: Option<String>,
    },
    /// Roll back unconfirmed installation, reinitialization or restore
    Rollback {
        #[arg(long, hide = true)]
        automatic: bool,
        /// Only roll back this transaction
        #[arg(
            long,
            value_name = "ID",
            value_parser = super::parse_operation_or_transaction_id,
            conflicts_with = "automatic"
        )]
        transaction: Option<String>,
    },
}

impl Network {
    pub(crate) fn decision(id: &str, confirm: bool) -> Self {
        let transaction = Some(id.to_owned());
        Self {
            action: if confirm {
                NetworkAction::Confirm { transaction }
            } else {
                NetworkAction::Rollback {
                    automatic: false,
                    transaction,
                }
            },
            #[cfg(feature = "test-support")]
            test_runtime: None,
        }
    }

    pub(crate) fn expected_transaction(&self) -> Option<&str> {
        match &self.action {
            NetworkAction::Confirm { transaction }
            | NetworkAction::Rollback { transaction, .. } => transaction.as_deref(),
            _ => None,
        }
    }
}

pub async fn run(args: &Network) -> ExitCode {
    crate::network::takeover::run_command(args).await
}

#[cfg(test)]
mod tests {
    use clap::{Command, FromArgMatches};

    use super::*;

    fn parse(args: &[&str]) -> Result<Network, clap::Error> {
        let command = <Network as Args>::augment_args(Command::new("network"));
        let matches = command.try_get_matches_from(args)?;
        Network::from_arg_matches(&matches)
    }

    #[test]
    fn parses_confirmation_and_rejects_removed_install_dir() {
        let network = parse(&["network", "confirm"]).unwrap();
        assert!(matches!(
            network.action,
            NetworkAction::Confirm { transaction: None }
        ));
        assert!(parse(&["network", "confirm", "--install-dir", "/opt/landscape"]).is_err());
    }

    #[test]
    fn decisions_can_pin_the_displayed_transaction() {
        let id = "01912345-6789-7abc-8def-0123456789ab";
        for name in ["confirm", "rollback"] {
            let command = parse(&["network", name, "--transaction", id]).unwrap();
            assert_eq!(command.expected_transaction(), Some(id));
        }
        let args = ["network", "rollback", "--automatic", "--transaction", id];
        let error = parse(&args).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn automatic_rollback_is_available_to_recovery_unit() {
        let network = parse(&["network", "rollback", "--automatic"]).unwrap();
        assert!(matches!(
            network.action,
            NetworkAction::Rollback {
                automatic: true,
                ..
            }
        ));
    }
}
