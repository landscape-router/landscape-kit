use std::path::PathBuf;
use std::process::ExitCode;

use crate::deployment::runtime::InstallRuntime;
use crate::deployment::{lock, plan, root, state, transaction};
use crate::interaction::credentials::{self, Credentials};
use crate::network::config::NetworkPlan;
use crate::release::repository::provider_for;
use crate::workflows::install as pipeline;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestMode {
    #[cfg(feature = "test-support")]
    Reconcile,
    Install,
    Switch {
        accept_custom_backend: bool,
        no_probe: bool,
    },
    RepairStatic,
    RepairBinary {
        yes: bool,
    },
}

pub(crate) struct InstallRequest {
    pub(crate) mode: RequestMode,
    /// Target version: `<version>` or `latest`
    pub(crate) version: Option<String>,

    /// Explicit repository source. None keeps the command's default source.
    pub(crate) repository: Option<plan::RepositoryChoice>,

    /// Full install root directory
    pub(crate) install_dir: Option<PathBuf>,

    /// First-install admin username, defaults to `admin`
    pub(crate) admin_user: Option<String>,

    /// First-install password read from a restricted file
    pub(crate) password_file: Option<PathBuf>,

    /// First-install password captured by the interactive console.
    pub(crate) interactive_password: Option<String>,

    /// Restore official static pages from the target release
    pub(crate) repair_static: bool,

    /// Restore the official static pages unconditionally, ignoring any configured
    /// custom frontend source (`lkit repair static --official`)
    pub(crate) repair_official: bool,

    /// Repair the same-version backend.
    pub(crate) repair_binary: bool,

    /// Authorize switching while the managed service is stopped without a
    /// configuration snapshot; no `.lkb` backup is created in this case
    pub(crate) allow_no_backup: bool,

    /// Non-interactively accept a modified managed systemd unit
    pub(crate) accept_service_change: bool,

    /// The interactive console already confirmed the operation; skip every
    /// /dev/tty prompt (delegated workers cannot read TUI keyboard input)
    pub(crate) console_confirmed: bool,

    /// Prompt the user to manually clean the existing directory before a clean install
    pub(crate) force: bool,

    /// Interactively configure Landscape as the host network owner.
    pub(crate) takeover_network: bool,

    /// Network plan captured by the full-screen console.
    pub(crate) network_plan: Option<NetworkPlan>,
}

// Keep usage errors at the CLI boundary: TargetVersion::parse also reads stored targets.
pub(super) fn parse_target_version(value: &str) -> Result<String, plan::InstallError> {
    plan::TargetVersion::parse(value)?;
    Ok(value.to_owned())
}

pub(crate) fn repository_override(
    value: &Option<Option<String>>,
) -> Option<plan::RepositoryChoice> {
    match value {
        None => None,
        Some(None) => Some(plan::RepositoryChoice::Mirror),
        Some(Some(value)) if value == "github" => Some(plan::RepositoryChoice::Github(
            crate::release::repository::github::DEFAULT_REPOSITORY.into(),
        )),
        Some(Some(url)) => Some(plan::RepositoryChoice::Http(url.clone())),
    }
}

pub(super) async fn run_local_request(args: &InstallRequest, runtime: InstallRuntime) -> ExitCode {
    // 单实例守卫:install 是唯一允许在已有状态前解析根的安装命令,但任何有效安装
    // 状态都会拒绝再安装(无论 --install-dir),必须先卸载。损坏状态直接报错。
    if args.mode == RequestMode::Install {
        match state::read_state() {
            Ok(Some(_)) => {
                eprintln!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_SINGLE_INSTANCE_REFUSED)
                );
                return ExitCode::from(2);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("install: {error}");
                return exit_code(&error);
            }
        }
    }
    if args.force {
        return run_force(args);
    }
    let (plan, _lock) = match execute(args, &runtime).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    match (args.mode, plan.state) {
        (RequestMode::Install, plan::StatePresence::FirstInstall) => {
            run_first_install(args, &plan, &runtime).await
        }
        (RequestMode::Install, plan::StatePresence::Installed) => {
            eprintln!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_INSTALLATION_ALREADY_EXISTS)
            );
            ExitCode::from(2)
        }
        (_, plan::StatePresence::FirstInstall) => {
            eprintln!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_COMMAND_REQUIRES_EXISTING_INSTALLATION)
            );
            ExitCode::from(2)
        }
        (_, plan::StatePresence::Installed) => super::existing::run(args, &plan, &runtime).await,
    }
}

/// 参数或环境不匹配返回 `2`，安装状态或事务记录损坏返回 `6`，操作取消返回 `130`，普通失败返回 `1`。
pub(super) fn exit_code(error: &plan::InstallError) -> ExitCode {
    ExitCode::from(error.management_exit_code())
}

/// v1 `--force` 语义:不删除、不移动、不覆盖、不隔离任何文件。
/// 显示规范化安装根目录,警告目录可能包含数据库、凭据、证书、备份和用户文件,
/// 提示用户自行检查并删除整个安装根目录,不输出可直接复制执行的 `rm -rf`,
/// 返回退出码 `1`。用户清理完成后重新执行不带 `--force` 的安装。
fn run_force(args: &InstallRequest) -> ExitCode {
    if args.repair_static || args.repair_binary || args.accept_service_change {
        eprintln!(
            "install: {}",
            crate::tr!(crate::keys::MANAGE_FORCE_CANNOT_BE_COMBINED)
        );
        return ExitCode::from(2);
    }
    let install_root = match plan::select_install_root(
        args.install_dir.as_deref(),
        std::env::var("LKIT_INSTALL_DIR").ok().as_deref(),
    ) {
        Ok(install_root) => install_root,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let normalized = match root::normalize_install_root(&install_root) {
        Ok(normalized) => normalized,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let _lock = match lock::acquire_install_lock() {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    if let Err(error) = root::verify_landscape_root_clean(&normalized) {
        eprintln!("install: {error}");
        return exit_code(&error);
    }
    eprintln!(
        "install: {} {}",
        crate::tr!(crate::keys::MANAGE_INSTALL_ROOT_IS),
        normalized.canonical.display()
    );
    eprintln!(
        "install: {}",
        crate::tr!(crate::keys::MANAGE_FORCE_DOES_NOT_MODIFY)
    );
    eprintln!(
        "install: {}",
        crate::tr!(crate::keys::MANAGE_INSTALL_ROOT_MAY_CONTAIN)
    );
    eprintln!(
        "install: {}",
        crate::tr!(crate::keys::MANAGE_MANUALLY_DELETE_INSTALL_ROOT)
    );
    ExitCode::FAILURE
}

async fn run_first_install(
    args: &InstallRequest,
    plan: &plan::Plan,
    runtime: &InstallRuntime,
) -> ExitCode {
    let credentials = match resolve_credentials(args, runtime.managed_uid) {
        Ok(credentials) => credentials,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let spec = match plan.provider.as_ref() {
        Some(spec) => spec,
        None => {
            let error = plan::InstallError::CorruptedState(
                "first install plan is missing a repository source".into(),
            );
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let provider = match provider_for(spec.kind, &spec.location) {
        Ok(provider) => provider,
        Err(error) => {
            let error = plan::InstallError::from(error);
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let network_plan = if let Some(network_plan) = args.network_plan.clone() {
        Some(network_plan)
    } else if args.takeover_network {
        let (interfaces, routes) = match crate::network::discovery::discover(
            &runtime.sys_class_net,
            &runtime.ip_command,
        ) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("install: {error}");
                return exit_code(&error);
            }
        };
        let mut tty = match crate::interaction::interactive::Tty::open() {
            Ok(tty) => tty,
            Err(error) => {
                eprintln!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_TAKEOVER_REQUIRES_INTERACTIVE_TERMINAL,
                        error = error
                    )
                );
                return exit_code(&error);
            }
        };
        match crate::network::discovery::prompt_plan(&interfaces, &routes, &mut tty) {
            Ok(plan) => Some(plan),
            Err(error) => {
                eprintln!("install: {error}");
                return exit_code(&error);
            }
        }
    } else {
        None
    };
    let health_options = match runtime.health_options() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("install: {error}");
            return exit_code(&error);
        }
    };
    let result = if let Some(network) = network_plan.as_ref() {
        pipeline::first_install_with_network(pipeline::FirstInstallArgs {
            root: &plan.root,
            provider: &provider,
            target: &plan.target,
            credentials: &credentials,
            manager: runtime.service_manager.as_ref(),
            health_options: &health_options,
            network: Some(network),
            runtime: Some(runtime),
        })
        .await
    } else {
        pipeline::first_install(
            &plan.root,
            &provider,
            &plan.target,
            &credentials,
            runtime.service_manager.as_ref(),
            &health_options,
        )
        .await
    };
    match result {
        Ok(outcome) => {
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            println!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_SYSTEMD_UNIT_REGISTERED)
            );
            println!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_FLARE_AVAILABLE)
            );
            if let Some(address) = outcome.pending_network_address {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION)
                );
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_RECONNECT_AND_RUN_CONFIRM,
                        address = address
                    )
                );
            } else if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION_DHCP)
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_MANAGEMENT_INTERFACE)
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            println!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_SYSTEMD_UNIT_REGISTERED)
            );
            if let Some(address) = outcome.pending_network_address {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION)
                );
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_RECONNECT_AND_RUN_CONFIRM,
                        address = address
                    )
                );
            } else if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION_DHCP)
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_MANAGEMENT_INTERFACE)
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            println!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_SYSTEMD_UNIT_REGISTERED)
            );
            if let Some(address) = outcome.pending_network_address {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION)
                );
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_RECONNECT_AND_RUN_CONFIRM,
                        address = address
                    )
                );
            } else if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION_DHCP)
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_MANAGEMENT_INTERFACE)
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_ACTIVATED_AWAITING_NETWORK_CONFIRMATION,
                        version = outcome.release.version
                    )
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_COMMITTED_FIRST_INSTALL,
                        version = outcome.release.version
                    )
                );
            }
            println!(
                "install: {}",
                crate::tr!(crate::keys::MANAGE_SYSTEMD_UNIT_REGISTERED)
            );
            if let Some(address) = outcome.pending_network_address {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION)
                );
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_RECONNECT_AND_RUN_CONFIRM,
                        address = address
                    )
                );
            } else if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_TAKEOVER_AWAITING_CONFIRMATION_DHCP)
                );
            } else {
                println!(
                    "install: {}",
                    crate::tr!(crate::keys::MANAGE_MANAGEMENT_INTERFACE)
                );
            }
            if outcome.pending_network_confirmation {
                println!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::MANAGE_CONFIRM_BEFORE_ROLLBACK,
                        seconds = runtime.network_confirm_timeout.as_secs()
                    )
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("install: {error}");
            exit_code(&error)
        }
    }
}

pub(crate) fn resolve_credentials(
    args: &InstallRequest,
    managed_uid: u32,
) -> Result<Credentials, plan::InstallError> {
    let admin_user = args
        .admin_user
        .clone()
        .unwrap_or_else(|| "admin".to_string());
    let password = match (&args.interactive_password, &args.password_file) {
        (Some(password), None) => password.clone(),
        (None, Some(path)) => credentials::read_password_file(path, managed_uid)?,
        (None, None) => {
            match crate::interaction::interactive::read_password(&crate::tr!(
                crate::keys::MANAGE_ENTER_ADMIN_PASSWORD
            )) {
                Ok(password) => password,
                Err(plan::InstallError::NonInteractive(reason)) => {
                    return Err(plan::InstallError::ParameterUsage(format!(
                        "--password-file is required in non-interactive mode: {reason}; install lkit first and run `sudo lkit install ...` directly from a terminal, or provide a root-owned 0400/0600 password file"
                    )));
                }
                Err(error) => return Err(error),
            }
        }
        (Some(_), Some(_)) => {
            return Err(plan::InstallError::ParameterUsage(
                "interactive password and --password-file cannot be combined".into(),
            ));
        }
    };
    credentials::validate_password(&password)?;
    Ok(Credentials {
        admin_user,
        password,
    })
}

async fn execute(
    args: &InstallRequest,
    runtime: &InstallRuntime,
) -> Result<(plan::Plan, lock::InstallLock), plan::InstallError> {
    check_environment(runtime)?;
    if args.takeover_network {
        if args.mode != RequestMode::Install {
            return Err(plan::InstallError::ParameterUsage(
                "--takeover-network is only valid for first install".into(),
            ));
        }
        crate::network::takeover::preflight(runtime)?;
    }
    let target = match &args.version {
        Some(value) if args.mode == RequestMode::Install => {
            plan::TargetVersion::parse_install(value)?
        }
        Some(value) => plan::TargetVersion::parse(value)?,
        None => plan::TargetVersion::Latest,
    };
    if let Some(user) = &args.admin_user {
        plan::validate_admin_user(user)?;
    }
    let normalized = match args.install_dir.as_deref() {
        Some(install_dir) => {
            let selected = plan::select_install_root(
                Some(install_dir),
                std::env::var("LKIT_INSTALL_DIR").ok().as_deref(),
            )?;
            root::normalize_install_root(&selected)?
        }
        None => match state::discover_landscape_root()? {
            Some(root) => root,
            None => {
                return Err(plan::InstallError::ParameterUsage(
                    "no installed landscape found; run `lkit install` first".into(),
                ));
            }
        },
    };
    let lock = lock::acquire_install_lock()?;
    if let Some(transaction) = transaction::find_unfinished(&normalized)? {
        let health = runtime.health_options()?;
        if transaction.network_takeover.is_some()
            && matches!(
                transaction.phase,
                transaction::Phase::AwaitingNetworkConfirmation
                    | transaction::Phase::Finalizing
                    | transaction::Phase::RollingBack
            )
        {
            return Err(plan::InstallError::BlockedByTransaction(format!(
                "network takeover {} is {}; use `lkit network status`, `lkit network confirm`, or `lkit network rollback`",
                transaction.transaction_id,
                transaction.phase.key()
            )));
        }
        transaction::recover_interrupted(
            &normalized,
            &transaction,
            runtime.service_manager.as_ref(),
            &health,
        )
        .await?;
    }
    let loaded = state::load_state(&normalized)?;
    let presence = if loaded.is_some() {
        plan::StatePresence::Installed
    } else {
        plan::StatePresence::FirstInstall
    };
    plan::validate_applicability(
        presence,
        &normalized.canonical,
        plan::UsageFlags {
            admin_user: args.admin_user.is_some(),
            password_file: args.password_file.is_some() || args.interactive_password.is_some(),
            repair_static: args.repair_static,
            repair_binary: args.repair_binary,
            accept_service_change: args.accept_service_change,
            force: args.force,
        },
    )?;
    check_host_conflicts(
        presence,
        &normalized.canonical,
        &loaded,
        runtime,
        args.repair_binary,
        args.takeover_network,
    )?;
    pipeline::run_preflight(
        &normalized.canonical,
        loaded.as_ref(),
        args.repair_binary,
        runtime,
        args.takeover_network,
    )?;
    let repository = match (&args.repository, presence) {
        (Some(choice), _) => Some(choice.clone()),
        (None, plan::StatePresence::FirstInstall) if args.mode == RequestMode::Install => {
            Some(crate::deployment::config::resolve_default_choice()?)
        }
        (None, plan::StatePresence::FirstInstall) | (None, plan::StatePresence::Installed) => None,
    };
    let plan = plan::build_plan(normalized, target, repository, presence)?;
    Ok((plan, lock))
}

/// 检测旧手工部署与固定端口上的冲突进程。
type PortBinding = (crate::service::process::Protocol, u16);

/// Partition required host-conflict ports into `(dns_ports, other_ports)`.
/// When port 53 is among the runtime's required ports (production defaults list
/// `UDP/53`, `TCP/6300`, `TCP/6443`), explicitly inspect BOTH `UDP/53` and `TCP/53`
/// without duplicate entries so foreign TCP/53 listeners cannot bypass conflict checks.
fn select_conflict_ports(
    health_ports: &[crate::service::health::PortCheck],
    network_takeover: bool,
) -> (Vec<PortBinding>, Vec<PortBinding>) {
    let mut ports = Vec::with_capacity(health_ports.len() + 1);
    let mut has_port_53 = false;
    for check in health_ports {
        let entry = (check.protocol, check.port);
        if check.port == 53 {
            has_port_53 = true;
        }
        if !ports.contains(&entry) {
            ports.push(entry);
        }
    }
    if has_port_53 {
        for required_dns in [
            (crate::service::process::Protocol::Udp, 53),
            (crate::service::process::Protocol::Tcp, 53),
        ] {
            if !ports.contains(&required_dns) {
                ports.push(required_dns);
            }
        }
    }
    ports
        .into_iter()
        .partition(|(_, port)| network_takeover && *port == 53)
}

/// 检测旧手工部署与固定端口上的冲突进程。
/// 已安装环境:受管进程放行,无法确认的占用者阻断;
/// 首次安装:任何固定端口占用者都阻断;启用网络接管时,TCP/UDP 53 端口仅在全部监听者
/// 均归属于当前接管后端会停止且正处于运行态的宿主服务(且套接字表完整可读)时放行。
/// `allow_sha_drift` 用于 `--repair-binary`,允许执行文件摘要漂移的受管进程。
pub(crate) fn check_host_conflicts(
    presence: plan::StatePresence,
    canonical: &std::path::Path,
    loaded: &Option<state::InstallState>,
    runtime: &InstallRuntime,
    allow_sha_drift: bool,
    network_takeover: bool,
) -> Result<(), plan::InstallError> {
    let old = std::path::Path::new("/root/.landscape-router");
    if old.exists() {
        eprintln!(
            "install: {}",
            crate::tr!(crate::keys::MANAGE_OLD_MANUAL_DEPLOYMENT_WARNING)
        );
    }
    check_host_conflicts_with(
        presence,
        canonical,
        loaded.as_ref(),
        &runtime.health_ports,
        runtime.service_manager.kind(),
        allow_sha_drift,
        network_takeover,
        crate::service::process::inspect_ports,
        crate::service::process::read_process,
        |service| {
            crate::service::host_network::dns_listener_service_active(
                runtime.service_manager.as_ref(),
                service,
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn check_host_conflicts_with(
    presence: plan::StatePresence,
    canonical: &std::path::Path,
    loaded: Option<&state::InstallState>,
    health_ports: &[crate::service::health::PortCheck],
    backend: crate::service::manager::ServiceManagerKind,
    allow_sha_drift: bool,
    network_takeover: bool,
    inspect: impl Fn(
        &[(crate::service::process::Protocol, u16)],
    ) -> Result<crate::service::process::PortSocketOccupancy, String>,
    read_proc: impl Fn(u32) -> Option<crate::service::process::Process>,
    dns_service_active: impl Fn(crate::check::model::PortListenerService) -> bool,
) -> Result<(), plan::InstallError> {
    let (dns_ports, other_ports) = select_conflict_ports(health_ports, network_takeover);
    check_ports_conflicts_with(
        presence,
        canonical,
        loaded,
        &other_ports,
        allow_sha_drift,
        None,
        &inspect,
        &read_proc,
        &dns_service_active,
    )?;
    if !dns_ports.is_empty() {
        check_ports_conflicts_with(
            presence,
            canonical,
            loaded,
            &dns_ports,
            allow_sha_drift,
            Some(backend),
            &inspect,
            &read_proc,
            &dns_service_active,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_ports_conflicts_with(
    presence: plan::StatePresence,
    canonical: &std::path::Path,
    loaded: Option<&state::InstallState>,
    ports: &[(crate::service::process::Protocol, u16)],
    allow_sha_drift: bool,
    takeover_dns_backend: Option<crate::service::manager::ServiceManagerKind>,
    inspect: impl FnOnce(
        &[(crate::service::process::Protocol, u16)],
    ) -> Result<crate::service::process::PortSocketOccupancy, String>,
    read_proc: impl Fn(u32) -> Option<crate::service::process::Process>,
    dns_service_active: impl Fn(crate::check::model::PortListenerService) -> bool,
) -> Result<(), plan::InstallError> {
    if ports.is_empty() {
        return Ok(());
    }
    let occupancy = inspect(ports).map_err(|err| {
        plan::InstallError::ProcessConflict(format!(
            "cannot inspect listeners on ports {ports:?}: {err}"
        ))
    })?;
    if occupancy.unresolved_sockets > 0 {
        #[cfg(feature = "test-support")]
        eprintln!(
            "port check failed: checked={ports:?} unresolved_sockets={}",
            occupancy.unresolved_sockets
        );
        return Err(plan::InstallError::ProcessConflict(format!(
            "ports {:?} have {} listener(s) with unreadable owner information",
            ports, occupancy.unresolved_sockets
        )));
    }
    if occupancy.pids.is_empty() {
        return Ok(());
    }

    let is_installed = matches!(
        (presence, loaded),
        (plan::StatePresence::Installed, Some(_))
    );
    let mut conflicts = Vec::new();
    let mut dns_listeners = Vec::new();
    for pid in occupancy.pids {
        let process = read_proc(pid);
        if let (plan::StatePresence::Installed, Some(state)) = (presence, loaded)
            && process.as_ref().is_some_and(|p| {
                crate::service::process::is_managed(p, canonical, state)
                    || (allow_sha_drift
                        && crate::service::process::is_managed_relaxed(p, canonical, state))
            })
        {
            continue;
        }
        if takeover_dns_backend.is_some() {
            let kind = match process.as_ref() {
                Some(p) => crate::service::process::dns_listener_service(p)
                    .map_or(crate::check::model::PortListenerKind::Foreign, |service| {
                        crate::check::model::PortListenerKind::HostService(service)
                    }),
                None => crate::check::model::PortListenerKind::Unreadable,
            };
            dns_listeners.push(kind);
            if !crate::service::preflight::is_dns_listener_takeover_exempt(
                kind,
                takeover_dns_backend,
                &dns_service_active,
            ) {
                conflicts.push(pid);
            }
            continue;
        }
        conflicts.push(pid);
    }

    if takeover_dns_backend.is_some() && !dns_listeners.is_empty() {
        let inspection = crate::check::model::PortInspection {
            complete: true,
            listeners: dns_listeners,
        };
        if !crate::service::preflight::is_port_dns_takeover_exempt(
            &inspection,
            takeover_dns_backend,
            &dns_service_active,
        ) {
            return Err(plan::InstallError::ProcessConflict(format!(
                "the fixed ports are occupied by processes {conflicts:?} that cannot be confirmed as part of a managed install"
            )));
        }
    }

    if !conflicts.is_empty() {
        #[cfg(feature = "test-support")]
        eprintln!("port conflict: checked={ports:?} conflicting_pids={conflicts:?}");
        return Err(plan::InstallError::ProcessConflict(if is_installed {
            format!("ports {ports:?} are occupied by unidentified processes {conflicts:?}")
        } else {
            format!(
                "the fixed ports are occupied by processes {conflicts:?} that cannot be confirmed as part of a managed install"
            )
        }));
    }
    Ok(())
}

fn check_environment(runtime: &InstallRuntime) -> Result<(), plan::InstallError> {
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(plan::InstallError::UnsupportedPlatform(crate::tr!(
            crate::keys::MANAGE_MUST_RUN_AS_ROOT
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_input_and_refusal_keep_their_management_exit_codes() {
        use plan::InstallError;

        let usage = InstallError::ParameterUsage("missing backup ID".into());
        let backup = InstallError::InvalidBackup("invalid archive".into());
        let refused = InstallError::UserRefused("cancelled".into());
        assert_eq!(exit_code(&usage), ExitCode::from(2));
        assert_eq!(exit_code(&backup), ExitCode::FAILURE);
        assert_eq!(exit_code(&refused), ExitCode::FAILURE);
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn management_commands_reject_corrupt_state_before_submission() {
        use crate::cli::Cli;
        use crate::commands::{Commands, backup, frontend, network, restore, switch};
        use crate::deployment::layout;
        use clap::Parser;

        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0);
        let path = layout::territory_state_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{").unwrap();
        let runtime = backup::tests::runtime_file(&work.0, "http://127.0.0.1");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&runtime).unwrap()).unwrap();
        config["execution"] = "daemon".into();
        std::fs::write(&runtime, config.to_string()).unwrap();

        for args in [
            &["switch", "--version", "0.25.1"][..],
            &["restore", "--backup", "20260807-131500-ab12cd34", "--yes"],
            &["frontend", "use", "official"],
            &["network", "status"],
        ] {
            let argv = ["lkit"].into_iter().chain(args.iter().copied());
            let cli = Cli::try_parse_from(argv).unwrap();
            let code = match cli.command.unwrap() {
                Commands::Switch(mut args) => {
                    args.test_runtime = Some(runtime.clone());
                    switch::run(&args).await
                }
                Commands::Restore(mut args) => {
                    args.test_runtime = Some(runtime.clone());
                    restore::run(&args).await
                }
                Commands::Frontend(args) => frontend::run(&args).await,
                Commands::Network(mut args) => {
                    args.test_runtime = Some(runtime.clone());
                    network::run(&args).await
                }
                _ => unreachable!(),
            };
            assert_eq!(code, ExitCode::from(6), "{args:?}");
            assert_eq!(std::fs::read(&path).unwrap(), b"{");
        }
    }

    fn request_with_password(password: Option<&str>) -> InstallRequest {
        InstallRequest {
            mode: RequestMode::Install,
            version: None,
            repository: None,
            install_dir: None,
            admin_user: Some("admin".into()),
            password_file: None,
            interactive_password: password.map(str::to_string),
            repair_static: false,
            repair_binary: false,
            repair_official: false,
            allow_no_backup: false,
            accept_service_change: false,
            force: false,
            takeover_network: false,
            network_plan: None,
            console_confirmed: false,
        }
    }

    #[test]
    fn resolves_console_password_without_opening_a_tty() {
        let request = request_with_password(Some("Secret123"));
        let credentials = resolve_credentials(&request, unsafe { libc::geteuid() }).unwrap();
        assert_eq!(credentials.admin_user, "admin");
        assert_eq!(credentials.password, "Secret123");
    }

    #[test]
    fn validates_console_password_complexity() {
        let request = request_with_password(Some("lowercase1"));
        assert!(matches!(
            resolve_credentials(&request, unsafe { libc::geteuid() }),
            Err(plan::InstallError::InvalidPassword(_))
        ));
    }

    #[test]
    fn non_cli_version_errors_remain_runtime_failures() {
        use crate::release::repository::RepositoryError;

        let invalid = plan::TargetVersion::parse("1.2").unwrap_err();
        let release = RepositoryError::InvalidRelease("invalid version".into());
        let missing = RepositoryError::VersionUnavailable {
            version: semver::Version::new(1, 2, 3),
        };
        for error in [invalid, release.into(), missing.into()] {
            assert_eq!(exit_code(&error), ExitCode::FAILURE);
        }
    }

    #[test]
    fn maps_cli_repository_overrides_to_domain_choices() {
        assert_eq!(repository_override(&None), None);
        assert_eq!(
            repository_override(&Some(None)),
            Some(plan::RepositoryChoice::Mirror)
        );
        assert_eq!(
            repository_override(&Some(Some("github".into()))),
            Some(plan::RepositoryChoice::Github(
                crate::release::repository::github::DEFAULT_REPOSITORY.into()
            ))
        );
        assert_eq!(
            repository_override(&Some(Some("https://example.com/releases/".into()))),
            Some(plan::RepositoryChoice::Http(
                "https://example.com/releases/".into()
            ))
        );
    }

    #[test]
    fn check_host_conflicts_production_ports_inspect_both_udp_and_tcp_53_and_verify_systemd_unit() {
        use crate::service::health::default_port_checks;
        use crate::service::manager::ServiceManagerKind;
        use crate::service::process::{PortSocketOccupancy, Process, Protocol};

        let canonical = std::path::Path::new("/opt/landscape");
        let prod_ports = default_port_checks();
        let (takeover_dns, takeover_other) = select_conflict_ports(&prod_ports, true);
        assert_eq!(takeover_dns, vec![(Protocol::Udp, 53), (Protocol::Tcp, 53)]);
        assert_eq!(
            takeover_other,
            vec![(Protocol::Tcp, 6300), (Protocol::Tcp, 6443)]
        );
        let (plain_dns, plain_other) = select_conflict_ports(&prod_ports, false);
        assert!(plain_dns.is_empty());
        assert_eq!(
            plain_other,
            vec![
                (Protocol::Udp, 53),
                (Protocol::Tcp, 6300),
                (Protocol::Tcp, 6443),
                (Protocol::Tcp, 53),
            ]
        );

        let resolved_in_unit = Process {
            pid: 100,
            exe_link: "/usr/lib/systemd/systemd-resolved".into(),
            exe_sha256: None,
            args: vec!["/usr/lib/systemd/systemd-resolved".into()],
            cgroup: Some("0::/system.slice/systemd-resolved.service\n".into()),
        };
        let resolved_in_user_slice = Process {
            pid: 101,
            exe_link: "/usr/lib/systemd/systemd-resolved".into(),
            exe_sha256: None,
            args: vec!["/usr/lib/systemd/systemd-resolved".into()],
            cgroup: Some("0::/user.slice/user-1000.slice/session-1.scope\n".into()),
        };
        let resolved_missing_cgroup = Process {
            pid: 102,
            exe_link: "/usr/lib/systemd/systemd-resolved".into(),
            exe_sha256: None,
            args: vec!["/usr/lib/systemd/systemd-resolved".into()],
            cgroup: None,
        };
        let dnsmasq = Process {
            pid: 200,
            exe_link: "/usr/sbin/dnsmasq".into(),
            exe_sha256: None,
            args: vec!["dnsmasq".into()],
            cgroup: Some("0::/system.slice/dnsmasq.service\n".into()),
        };

        // 1. Foreign TCP/53 listener (UDP/53 free) MUST be rejected via production port selection,
        // both with and without takeover.
        for takeover in [true, false] {
            let inspect_tcp53_only = |ports: &[(Protocol, u16)]| {
                let pids = if ports.contains(&(Protocol::Tcp, 53)) {
                    vec![200]
                } else {
                    Vec::new()
                };
                Ok(PortSocketOccupancy {
                    pids,
                    unresolved_sockets: 0,
                })
            };
            assert!(
                check_host_conflicts_with(
                    plan::StatePresence::FirstInstall,
                    canonical,
                    None,
                    &prod_ports,
                    ServiceManagerKind::Systemd,
                    false,
                    takeover,
                    inspect_tcp53_only,
                    |pid| (pid == 200).then(|| dnsmasq.clone()),
                    |_| true,
                )
                .is_err(),
                "foreign TCP/53 listener must be rejected (takeover={takeover})"
            );
        }

        // 2. Active systemd-owned systemd-resolved on UDP/53 + TCP/53:
        // exempted on systemd takeover, rejected without takeover, rejected when inactive/error,
        // and rejected on non-systemd backends.
        let inspect_both_53 = |ports: &[(Protocol, u16)]| {
            let pids =
                if ports.contains(&(Protocol::Udp, 53)) || ports.contains(&(Protocol::Tcp, 53)) {
                    vec![100]
                } else {
                    Vec::new()
                };
            Ok(PortSocketOccupancy {
                pids,
                unresolved_sockets: 0,
            })
        };
        assert!(
            check_host_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &prod_ports,
                ServiceManagerKind::Systemd,
                false,
                true,
                inspect_both_53,
                |pid| (pid == 100).then(|| resolved_in_unit.clone()),
                |_| true,
            )
            .is_ok()
        );
        assert!(
            check_host_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &prod_ports,
                ServiceManagerKind::Systemd,
                false,
                false,
                inspect_both_53,
                |pid| (pid == 100).then(|| resolved_in_unit.clone()),
                |_| true,
            )
            .is_err()
        );
        assert!(
            check_host_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &prod_ports,
                ServiceManagerKind::Systemd,
                false,
                true,
                inspect_both_53,
                |pid| (pid == 100).then(|| resolved_in_unit.clone()),
                |_| false,
            )
            .is_err(),
            "inactive or failed systemd-resolved.service lookup must block takeover"
        );
        for backend in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            assert!(
                check_host_conflicts_with(
                    plan::StatePresence::FirstInstall,
                    canonical,
                    None,
                    &prod_ports,
                    backend,
                    false,
                    true,
                    inspect_both_53,
                    |pid| (pid == 100).then(|| resolved_in_unit.clone()),
                    |_| true,
                )
                .is_err(),
                "systemd-resolved must stay blocking on {backend:?}"
            );
        }

        // 3. Independently launched systemd-resolved in user.slice (active OR inactive unit)
        // and missing cgroup MUST be rejected.
        for (pid, proc_view) in [
            (101u32, resolved_in_user_slice.clone()),
            (102u32, resolved_missing_cgroup.clone()),
        ] {
            for unit_active in [true, false] {
                assert!(
                    check_host_conflicts_with(
                        plan::StatePresence::FirstInstall,
                        canonical,
                        None,
                        &prod_ports,
                        ServiceManagerKind::Systemd,
                        false,
                        true,
                        |ports| Ok(PortSocketOccupancy {
                            pids: if ports.iter().any(|(_, p)| *p == 53) {
                                vec![pid]
                            } else {
                                Vec::new()
                            },
                            unresolved_sockets: 0,
                        }),
                        |p| (p == pid).then(|| proc_view.clone()),
                        |_| unit_active,
                    )
                    .is_err(),
                    "pid {pid} (unit_active={unit_active}) must not be exempted"
                );
            }
        }

        // 4. Mixed systemd-resolved + dnsmasq, unreadable process, unresolved socket,
        // and unreadable /proc/net MUST be rejected.
        let dns_ports = [(Protocol::Udp, 53), (Protocol::Tcp, 53)];
        assert!(
            check_ports_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &dns_ports,
                false,
                Some(ServiceManagerKind::Systemd),
                |_| Ok(PortSocketOccupancy {
                    pids: vec![100, 200],
                    unresolved_sockets: 0,
                }),
                |pid| match pid {
                    100 => Some(resolved_in_unit.clone()),
                    200 => Some(dnsmasq.clone()),
                    _ => None,
                },
                |_| true,
            )
            .is_err()
        );
        assert!(
            check_ports_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &dns_ports,
                false,
                Some(ServiceManagerKind::Systemd),
                |_| Ok(PortSocketOccupancy {
                    pids: vec![100],
                    unresolved_sockets: 0,
                }),
                |_| None,
                |_| true,
            )
            .is_err()
        );
        assert!(
            check_ports_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &dns_ports,
                false,
                Some(ServiceManagerKind::Systemd),
                |_| Ok(PortSocketOccupancy {
                    pids: vec![100],
                    unresolved_sockets: 1,
                }),
                |pid| (pid == 100).then(|| resolved_in_unit.clone()),
                |_| true,
            )
            .is_err()
        );
        assert!(
            check_ports_conflicts_with(
                plan::StatePresence::FirstInstall,
                canonical,
                None,
                &dns_ports,
                false,
                Some(ServiceManagerKind::Systemd),
                |_| Err("/proc/net/udp6: permission denied".into()),
                |_| None,
                |_| true,
            )
            .is_err()
        );
    }
}
