pub mod auth;
pub mod backup;
pub mod check;
pub mod custom;
pub(crate) mod existing;
pub mod flare;
pub mod frontend;
pub mod install;
#[path = "self.rs"]
pub mod lkit_self;
pub(crate) mod manage;
pub mod migrate;
pub mod network;
pub mod operation;
pub mod package;
pub mod reconcile;
pub mod reinit;
pub mod repair;
pub mod restore;
#[cfg(target_os = "linux")]
pub mod service;
pub mod set_mirror;
pub mod software;
pub mod switch;
pub mod uninstall;
pub mod update;

use clap::Subcommand;

pub use backup::Backup;
pub use check::Check;
pub use flare::Flare;
pub use frontend::Frontend;
pub use install::Install;
pub use lkit_self::SelfCommand;
pub use migrate::Migrate;
pub use network::Network;
pub use reconcile::Reconcile;
pub use reinit::Reinit;
pub use repair::Repair;
pub use restore::Restore;
pub use set_mirror::SetMirror;
pub use software::Software;
pub use switch::Switch;
pub use uninstall::Uninstall;
pub use update::Update;

fn parse_operation_or_transaction_id(value: &str) -> Result<String, String> {
    crate::daemon_operations::validate_id(value).map_err(|_| crate::tr!("tasks.invalid_id"))?;
    Ok(value.to_owned())
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Auth(auth::Auth),
    Operation(operation::OperationCommand),
    #[cfg(target_os = "linux")]
    Status(crate::daemon_client::Options),
    #[cfg(target_os = "linux")]
    Service(service::Service),
    Check(Check),
    Install(Install),
    Migrate(Migrate),
    Network(Network),
    Switch(Switch),
    Update(Update),
    Repair(Repair),
    Restore(Restore),
    Reinit(Reinit),
    Backup(Backup),
    Reconcile(Reconcile),
    SetMirror(SetMirror),
    Software(Software),
    Uninstall(Uninstall),
    #[command(name = "self")]
    Self_(SelfCommand),
    Flare(Flare),
    Frontend(Frontend),
    /// Create, inspect or fetch portable Landscape releases
    Package(package::Package),
    /// Deploy a verified local release as root
    Custom(custom::Custom),
    Daemon(crate::daemon::Daemon),
}
