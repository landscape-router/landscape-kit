use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use clap::{Args, Subcommand};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::deployment::{lock, plan::InstallError, state, transaction};
use crate::interaction::{credentials, interactive};
use crate::release::artifacts::WEBSERVER_BINARY;
use crate::workflows::install;

#[derive(Debug, Args)]
pub struct Auth {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    ResetPassword {
        #[arg(long)]
        user: Option<String>,
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
    },
}

pub async fn run(args: Auth) -> ExitCode {
    let Action::ResetPassword {
        user,
        password_file,
    } = args.action;
    match reset(user.as_deref(), password_file.as_deref()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("auth: {error}");
            super::manage::exit_code(&error)
        }
    }
}

fn reset_command(binary: &Path, data: &Path, user: Option<&str>) -> Command {
    let mut cmd = Command::new(binary);
    cmd.arg("--config-dir")
        .arg(data)
        .args(["auth", "reset-password"])
        .kill_on_drop(true);
    if let Some(name) = user {
        cmd.arg(format!("--user={name}"));
    }
    cmd
}

fn supports_stdin(help: &[u8]) -> bool {
    help.split(u8::is_ascii_whitespace)
        .any(|word| word == b"--stdin")
}

async fn probe(binary: &Path, data: &Path) -> Result<(), InstallError> {
    let mut child = reset_command(binary, data, None)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(InstallError::Io)?;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let mut help = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(65536)
            .read_to_end(&mut help)
            .await?;
        Ok::<_, std::io::Error>(child.wait().await?.success() && supports_stdin(&help))
    })
    .await;
    match result {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(InstallError::ParameterUsage(crate::tr!(
            "main.auth_unsupported"
        ))),
        Ok(Err(error)) => Err(InstallError::Io(error)),
        Err(_) => Err(InstallError::Preflight(
            "Landscape auth capability check timed out".into(),
        )),
    }
}

async fn reset(user: Option<&str>, file: Option<&Path>) -> Result<(), InstallError> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(InstallError::ParameterUsage(crate::tr!(
            crate::keys::MANAGE_MUST_RUN_AS_ROOT
        )));
    }
    if let Some(name) = user {
        crate::deployment::plan::validate_admin_user(name)?;
        if name.trim() != name {
            return Err(InstallError::InvalidAdminUser);
        }
    }
    let missing = || InstallError::ParameterUsage("no managed Landscape installation".into());
    let root = state::discover_landscape_root()?.ok_or_else(missing)?;
    let (installed, data, binary) = {
        let _lock = lock::acquire_install_lock()?;
        if transaction::find_unfinished(&root)?.is_some() {
            return Err(InstallError::Preflight(
                "Landscape deployment changed or is busy".into(),
            ));
        }
        let installed = state::load_state(&root)?.ok_or_else(missing)?;
        install::check_initialization(&root, &installed)?;
        let data = root.canonical.join("data");
        if !data.join("landscape_init.lock").is_file() {
            return Err(InstallError::Preflight(
                "Landscape initialization is pending".into(),
            ));
        }
        let binary = root
            .canonical
            .join("releases")
            .join(&installed.active_version)
            .join(WEBSERVER_BINARY);
        install::verify_current_backend(&root, &installed)?;
        probe(&binary, &data).await?;
        (installed, data, binary)
    };

    let mut password = match file {
        Some(path) => credentials::read_password_file(path, 0)?,
        None if interactive::is_non_interactive() => {
            return Err(InstallError::ParameterUsage(
                "--password-file is required in non-interactive mode".into(),
            ));
        }
        None => interactive::read_password(&crate::tr!("main.auth_enter_password"))?,
    };
    credentials::validate_password(&password)?;
    if password.chars().any(char::is_control) {
        return Err(InstallError::InvalidPassword(
            "expected a single line".into(),
        ));
    }

    password.push('\n');

    // Never keep the deployment lock while waiting for the operator to type.
    let _lock = lock::acquire_install_lock()?;
    if transaction::find_unfinished(&root)?.is_some()
        || state::load_state(&root)?.as_ref() != Some(&installed)
    {
        return Err(InstallError::Preflight(
            "Landscape deployment changed or is busy".into(),
        ));
    }
    if !data.join("landscape_init.lock").is_file() {
        return Err(InstallError::Preflight(
            "Landscape initialization is pending".into(),
        ));
    }
    install::check_initialization(&root, &installed)?;
    install::verify_current_backend(&root, &installed)?;
    let mut child = reset_command(&binary, &data, user)
        .arg("--stdin")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(InstallError::Io)?;
    // Keep the password off argv and out of operation records.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(password.as_bytes())
        .await
        .map_err(InstallError::Io)?;
    if !child.wait().await.map_err(InstallError::Io)?.success() {
        return Err(InstallError::Preflight(
            "Landscape password reset failed".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn user_is_optional_and_plaintext_password_flags_are_not_accepted() {
        let parse = |flags: &[&str]| {
            crate::cli::Cli::try_parse_from(
                ["lkit", "auth", "reset-password"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
        };
        assert!(parse(&[]).is_ok());
        assert!(parse(&["--user", "ops", "--password-file", "admin.txt"]).is_ok());
        assert!(parse(&["--pass", "secret"]).is_err());
        assert!(parse(&["--enable"]).is_err());
    }

    #[test]
    fn capability_requires_a_standalone_stdin_flag() {
        assert!(supports_stdin(b"Options:\n  --stdin   Read one line\n"));
        assert!(!supports_stdin(b"--stdin-file --pass"));
        assert!(!supports_stdin(b""));
    }

    #[test]
    fn reset_targets_the_managed_data_directory_and_preserves_user() {
        let cmd = reset_command(
            Path::new("server"),
            Path::new("root with spaces/data"),
            Some("ops"),
        );
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            [
                "--config-dir",
                "root with spaces/data",
                "auth",
                "reset-password",
                "--user=ops"
            ]
        );
    }
}
