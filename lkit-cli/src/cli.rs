use clap::{CommandFactory, Parser};

use crate::commands::Commands;
use crate::deployment;
use crate::i18n::Language;
use crate::keys;

#[derive(Debug, Parser)]
#[command(name = "lkit", version)]
pub(crate) struct Cli {
    /// Do not open a terminal or prompt for input
    #[arg(long, global = true)]
    pub(crate) non_interactive: bool,
    /// Show daemon operation steps and diagnostic state on stderr
    #[arg(long, global = true)]
    pub(crate) debug: bool,
    /// Output language override: en or zh; unsupported values use English
    #[arg(long, global = true, value_name = "LANG")]
    pub(crate) lang: Option<String>,
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

static DEBUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn configure_debug(enabled: bool) {
    DEBUG.store(enabled, std::sync::atomic::Ordering::Relaxed);
}
pub(crate) fn debug_enabled() -> bool {
    DEBUG.load(std::sync::atomic::Ordering::Relaxed)
}

/// 读取配置预设的语言。宽容读取:`config.toml` 缺失或损坏时一律返回 `None`,
/// 语言解析回落到系统 locale。
pub(crate) async fn configured_language(cli: &Cli) -> Option<Language> {
    if cli.lang.is_some() || std::env::var(crate::i18n::LANGUAGE_ENV).is_ok_and(|v| !v.is_empty()) {
        return None;
    }
    // Reject an unconfirmed restore without even querying the daemon's UI preferences.
    if let Some(Commands::Restore(args)) = &cli.command
        && args.missing_yes(cli.non_interactive)
    {
        return None;
    }
    #[cfg(target_os = "linux")]
    if !matches!(cli.command, Some(Commands::Daemon(_)))
        && crate::daemon_protocol::socket_path().exists()
        && let Ok(ui) = crate::daemon_client::config::language().await
    {
        return ui.language;
    }
    deployment::config::load_language()
}

pub(crate) fn localized_command() -> clap::Command {
    let command = Cli::command()
        .mut_arg("non_interactive", |arg| {
            arg.help(crate::tr_static!(keys::MAIN_NON_INTERACTIVE_HELP))
        })
        .mut_arg("debug", |arg| {
            arg.help(crate::tr_static!("main.debug_help"))
        })
        .mut_arg("lang", |arg| {
            arg.help(crate::tr_static!(keys::MAIN_LANG_HELP))
        });
    let command = localize_subcommands(command);
    #[cfg(target_os = "linux")]
    let command = command
        .mut_subcommand("service", |cmd| {
            cmd.about(crate::tr_static!("tasks.service"))
                .mut_subcommand("status", |cmd| {
                    cmd.about(crate::tr_static!("tasks.service_status"))
                })
                .mut_subcommand("restart", |cmd| {
                    cmd.about(crate::tr_static!("tasks.restart"))
                        .mut_arg("confirm_drift", |a| {
                            a.help(crate::tr_static!("tasks.drift_help"))
                        })
                })
        })
        .mut_subcommand("status", |cmd| {
            cmd.about(crate::tr_static!("tasks.about"))
                .mut_arg("watch", |a| a.help(crate::tr_static!("tasks.watch")))
                .mut_arg("json", |a| a.help(crate::tr_static!("tasks.json")))
        });
    if crate::i18n::current() == Language::Zh {
        localize_help(command)
    } else {
        command
    }
}

const ZH_ROOT_HELP_TEMPLATE: &str = "{before-help}{about-with-newline}\n用法：{usage}\n\n命令：\n{subcommands}\n选项：\n{options}{after-help}";
const ZH_COMMAND_HELP_TEMPLATE: &str =
    "{before-help}{about-with-newline}\n用法：{usage}\n\n选项：\n{options}{after-help}";

fn localize_help(mut command: clap::Command) -> clap::Command {
    let has_subcommands = command.has_subcommands();
    let has_version = command.get_version().is_some();
    command = command
        .disable_help_subcommand(true)
        .disable_help_flag(true)
        .arg(
            clap::Arg::new("help")
                .short('h')
                .long("help")
                .help("打印帮助")
                .action(clap::ArgAction::Help),
        )
        .help_template(if has_subcommands {
            ZH_ROOT_HELP_TEMPLATE
        } else {
            ZH_COMMAND_HELP_TEMPLATE
        });
    if has_version {
        command = command.disable_version_flag(true).arg(
            clap::Arg::new("version")
                .short('V')
                .long("version")
                .help("打印版本")
                .action(clap::ArgAction::Version),
        );
    }
    command.mut_subcommands(localize_help)
}

fn localize_subcommands(command: clap::Command) -> clap::Command {
    command
        .mut_subcommand("auth", |command| {
            command
                .about(crate::tr_static!("main.auth_about"))
                .mut_subcommand("reset-password", |command| {
                    command
                        .about(crate::tr_static!("main.auth_reset_about"))
                        .mut_arg("user", |arg| {
                            arg.help(crate::tr_static!("main.auth_user_help"))
                        })
                        .mut_arg("password_file", |arg| {
                            arg.help(crate::tr_static!("main.auth_file_help"))
                        })
                })
        })
        .mut_subcommand("check", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_CHECK_ABOUT))
                .mut_arg("verbose", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_VERBOSE_HELP))
                })
                .mut_arg("color", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_COLOR_HELP))
                        .hide_default_value(crate::i18n::current() == Language::Zh)
                        .hide_possible_values(crate::i18n::current() == Language::Zh)
                })
        })
        .mut_subcommand("install", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_INSTALL_ABOUT))
                .mut_arg("version", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_VERSION_HELP))
                })
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_HELP))
                })
                .mut_arg("install_dir", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_INSTALL_DIR_HELP))
                })
                .mut_arg("admin_user", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ADMIN_USER_HELP))
                })
                .mut_arg("password_file", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_PASSWORD_FILE_HELP))
                })
                .mut_arg("force", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_FORCE_HELP))
                })
                .mut_arg("takeover_network", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_TAKEOVER_NETWORK_HELP))
                })
        })
        .mut_subcommand("migrate", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_MIGRATE_ABOUT))
                .mut_arg("from", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_MIGRATE_FROM_HELP))
                })
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_HELP))
                })
                .mut_arg("yes", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_MIGRATE_YES_HELP))
                })
                .mut_arg("install_dir", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_INSTALL_DIR_HELP))
                })
        })
        .mut_subcommand("network", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_NETWORK_ABOUT))
                .mut_subcommand("status", |command| {
                    command.about(crate::tr_static!(keys::MAIN_NETWORK_STATUS_ABOUT))
                })
                .mut_subcommand("confirm", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_NETWORK_CONFIRM_ABOUT))
                        .mut_arg("transaction", |a| {
                            a.help(crate::tr_static!("tasks.transaction"))
                        })
                })
                .mut_subcommand("rollback", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_NETWORK_ROLLBACK_ABOUT))
                        .mut_arg("transaction", |a| {
                            a.help(crate::tr_static!("tasks.transaction"))
                        })
                })
        })
        .mut_subcommand("switch", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_SWITCH_ABOUT))
                .mut_arg("version", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SWITCH_VERSION_HELP))
                })
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_OVERRIDE_HELP))
                })
                .mut_arg("accept_service_change", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ACCEPT_SERVICE_CHANGE_HELP))
                })
                .mut_arg("allow_no_backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ALLOW_NO_BACKUP_HELP))
                })
        })
        .mut_subcommand("backup", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_BACKUP_ABOUT))
                .mut_subcommand("create", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_BACKUP_CREATE_ABOUT))
                        .mut_arg("remark", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_REMARK_HELP))
                        })
                        .mut_arg("output", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_OUTPUT_HELP))
                        })
                })
                .mut_subcommand("list", |command| {
                    command.about(crate::tr_static!(keys::MAIN_BACKUP_LIST_ABOUT))
                })
                .mut_subcommand("show", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_BACKUP_SHOW_ABOUT))
                        .mut_arg("backup", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_ID_HELP))
                        })
                        .mut_arg("file", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_FILE_HELP))
                        })
                })
                .mut_subcommand("verify", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_BACKUP_VERIFY_ABOUT))
                        .mut_arg("backup", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_ID_HELP))
                        })
                        .mut_arg("file", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_FILE_HELP))
                        })
                })
                .mut_subcommand("export", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_BACKUP_EXPORT_ABOUT))
                        .mut_arg("backup", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_ID_HELP))
                        })
                        .mut_arg("output", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_OUTPUT_HELP))
                        })
                })
                .mut_subcommand("delete", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_BACKUP_DELETE_ABOUT))
                        .mut_arg("backup", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_ID_HELP))
                        })
                        .mut_arg("yes", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_BACKUP_DELETE_YES_HELP))
                        })
                })
        })
        .mut_subcommand("restore", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_RESTORE_ABOUT))
                .mut_arg("backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_BACKUP_ID_HELP))
                })
                .mut_arg("file", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_BACKUP_FILE_HELP))
                })
                .mut_arg("allow_no_backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_RESTORE_ALLOW_NO_BACKUP_HELP))
                })
                .mut_arg("yes", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_RESTORE_YES_HELP))
                })
        })
        .mut_subcommand("reinit", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_REINIT_ABOUT))
                .mut_arg("admin_user", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ADMIN_USER_HELP))
                })
                .mut_arg("password_file", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_PASSWORD_FILE_HELP))
                })
                .mut_arg("allow_no_backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REINIT_ALLOW_NO_BACKUP_HELP))
                })
                .mut_arg("yes", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REINIT_YES_HELP))
                })
        })
        .mut_subcommand("update", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_UPDATE_ABOUT))
                .mut_arg("version", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_UPDATE_VERSION_HELP))
                })
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_OVERRIDE_HELP))
                })
                .mut_arg("accept_service_change", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ACCEPT_SERVICE_CHANGE_HELP))
                })
                .mut_arg("allow_no_backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ALLOW_NO_BACKUP_HELP))
                })
        })
        .mut_subcommand("set-mirror", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_SET_MIRROR_ABOUT))
                .mut_arg("mirror", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_MIRROR_HELP))
                })
                .mut_arg("list", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_LIST_HELP))
                })
                .mut_arg("show", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_SHOW_HELP))
                })
                .mut_arg("restore", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_RESTORE_HELP))
                })
                .mut_arg("check", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_CHECK_HELP))
                })
                .mut_arg("replace_security", |arg| {
                    arg.help(crate::tr_static!(
                        keys::MAIN_SET_MIRROR_REPLACE_SECURITY_HELP
                    ))
                })
                .mut_arg("keep_cdrom", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_KEEP_CDROM_HELP))
                })
                .mut_arg("yes", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_SET_MIRROR_YES_HELP))
                })
        })
        .mut_subcommand("repair", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_REPAIR_ABOUT))
                .mut_arg("target", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPAIR_TARGET_HELP))
                })
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_OVERRIDE_HELP))
                })
                .mut_arg("official", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPAIR_OFFICIAL_HELP))
                })
        })
        .mut_subcommand("reconcile", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_RECONCILE_ABOUT))
                .mut_arg("repository", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_REPOSITORY_OVERRIDE_HELP))
                })
                .mut_arg("accept_service_change", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_ACCEPT_SERVICE_CHANGE_HELP))
                })
        })
        .mut_subcommand("software", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_SOFTWARE_ABOUT))
                .mut_subcommand("list", |command| {
                    command.about(crate::tr_static!(keys::MAIN_SOFTWARE_LIST_ABOUT))
                })
                .mut_subcommand("install", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_SOFTWARE_INSTALL_ABOUT))
                        .mut_arg("source", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_SOFTWARE_SOURCE_HELP))
                        })
                        .mut_arg("yes", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_SOFTWARE_YES_HELP))
                        })
                })
        })
        .mut_subcommand("uninstall", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_UNINSTALL_ABOUT))
                .mut_arg("yes", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_UNINSTALL_YES_HELP))
                })
                .mut_arg("allow_no_backup", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_UNINSTALL_ALLOW_NO_BACKUP_HELP))
                })
                .mut_arg("keep_data", |arg| {
                    arg.help(crate::tr_static!(keys::MAIN_UNINSTALL_KEEP_DATA_HELP))
                })
        })
        .mut_subcommand("frontend", |command| {
            command
                .about(crate::tr_static!(keys::MAIN_FRONTEND_ABOUT))
                .mut_subcommand("add", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_FRONTEND_ADD_ABOUT))
                        .mut_arg("id", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_ADD_ID_HELP))
                        })
                        .mut_arg("location", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_ADD_LOCATION_HELP))
                        })
                        .mut_arg("name", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_ADD_NAME_HELP))
                        })
                        .mut_arg("activate", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_ADD_ACTIVATE_HELP))
                        })
                })
                .mut_subcommand("select", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_FRONTEND_SELECT_ABOUT))
                        .mut_arg("id", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_SELECT_ID_HELP))
                        })
                })
                .mut_subcommand("remove", |command| {
                    command
                        .about(crate::tr_static!(keys::MAIN_FRONTEND_REMOVE_ABOUT))
                        .mut_arg("id", |arg| {
                            arg.help(crate::tr_static!(keys::MAIN_FRONTEND_REMOVE_ID_HELP))
                        })
                })
                .mut_subcommand("list", |command| {
                    command.about(crate::tr_static!(keys::MAIN_FRONTEND_LIST_ABOUT))
                })
                .mut_subcommand("status", |command| {
                    command.about(crate::tr_static!(keys::MAIN_FRONTEND_STATUS_ABOUT))
                })
        })
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::Cli;

    const OPERATION_ID: &str = "01912345-6789-7abc-8def-0123456789ab";

    #[test]
    fn invalid_target_versions_are_usage_errors() {
        for command in ["install", "switch", "update"] {
            for value in ["bad", "v1.2", "1.2.3-rc.1", "1.2.3+build"] {
                let args = ["lkit", command, "--version", value];
                let error = Cli::try_parse_from(args).unwrap_err();
                assert_eq!(error.exit_code(), 2, "{args:?}");
            }
            for value in ["latest", "1.2.3", "v1.2.3"] {
                Cli::try_parse_from(["lkit", command, "--version", value]).unwrap();
            }
        }
    }

    #[test]
    fn operation_and_transaction_ids_must_be_canonical_uuids() {
        let uppercase = OPERATION_ID.to_uppercase();
        let compact = OPERATION_ID.replace('-', "");
        let commands: [&[&str]; 6] = [
            &["lkit", "operation", "status"],
            &["lkit", "operation", "cancel"],
            &["lkit", "network", "confirm", "--transaction"],
            &["lkit", "network", "rollback", "--transaction"],
            &["lkit", "custom", "confirm", "--transaction"],
            &["lkit", "custom", "rollback", "--transaction"],
        ];
        for args in commands {
            let parse = |id| Cli::try_parse_from(args.iter().copied().chain([id]));
            for id in ["test-id", uppercase.as_str(), compact.as_str()] {
                let error = parse(id).unwrap_err();
                assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
                assert_eq!(error.exit_code(), 2, "{args:?} {id}");
            }
            parse(OPERATION_ID).unwrap();
        }
    }

    #[test]
    fn debug_is_global_and_does_not_enable_non_interactive_mode() {
        for args in [
            vec!["lkit", "--debug", "install"],
            vec!["lkit", "install", "--debug"],
            vec!["lkit", "operation", "status", OPERATION_ID, "--debug"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.debug);
            assert!(!cli.non_interactive);
        }
        assert!(!Cli::try_parse_from(["lkit", "install"]).unwrap().debug);
    }

    #[test]
    fn rejects_removed_worker_transport_arguments() {
        for args in [
            vec!["lkit", "--internal-daemon-worker", "install"],
            vec![
                "lkit",
                "migrate",
                "--from",
                "/source",
                "--resume",
                "transaction",
            ],
            vec![
                "lkit",
                "migrate",
                "--from",
                "/source",
                "--console-confirmed",
            ],
            vec!["lkit", "install", "--network-plan-file", "/plan"],
            vec!["lkit", "reinit", "--network-plan-file", "/plan"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn reports_package_version() {
        assert_eq!(
            Cli::command().render_version().to_string().trim(),
            concat!("lkit ", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn accepts_non_interactive_before_or_after_subcommand() {
        for args in [
            ["lkit", "--non-interactive", "install"],
            ["lkit", "install", "--non-interactive"],
        ] {
            assert!(Cli::try_parse_from(args).unwrap().non_interactive);
        }
    }

    #[test]
    fn accepts_language_before_or_after_subcommand() {
        for args in [
            ["lkit", "--lang", "zh", "check"],
            ["lkit", "check", "--lang", "zh"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().lang.as_deref(),
                Some("zh")
            );
        }
    }

    #[test]
    fn accepts_bare_command_for_interactive_console() {
        let cli = Cli::try_parse_from(["lkit"]).unwrap();
        assert!(cli.command.is_none());
        assert!(!cli.non_interactive);
    }
}
