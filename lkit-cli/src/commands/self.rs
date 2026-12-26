//! `lkit self`:管理 lkit 自身——安装/升级/移除全局常驻 daemon。
//!
//! lkit 自身与 landscape 安装完全解耦:daemon 固定读取 lkit 地盘,不绑定任何
//! landscape 根,`self remove` 不要求 landscape 已卸载。`self` 命令都不接收
//! `--install-dir`,不创建业务事务、不创建保护备份,退出码只定义 `0/1/2`。
//!
//! `self install` 把 lkit 注册为全局常驻服务(unit 原件
//! `/usr/local/lib/lkit/lkit.service`,`ExecStart=/usr/local/bin/lkit daemon`,
//! 注册链接指向全局原件),重复执行时 restart 刷新;`self upgrade` 从 GitHub
//! Release 下载对应架构二进制与 `SHA256SUMS` 校验,`lkit --version` 自检后
//! 原子替换 `/usr/local/bin/lkit`;`self remove` 停止、注销并删除全局原件,
//! 幂等可重复,不删除 CLI 二进制。

#[cfg(test)]
#[path = "self_upgrade_tests.rs"]
mod upgrade_tests;

#[path = "self_upgrade_compat.rs"]
mod upgrade_compat;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::{Args, Subcommand};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use semver::Version;
use serde::Deserialize;
use url::Url;

use crate::deployment::lock;
use crate::deployment::plan::InstallError;
use crate::deployment::runtime::InstallRuntime;
use crate::release::repository::Architecture;
use crate::release::repository::download::{DownloadClient, validate_network_url};
use crate::release::repository::github::{GithubLocation, parse_github_location};
use crate::release::repository::{Asset, AssetEncoding, RepositoryError};
use crate::service::manager::ServiceManagerKind;
use crate::service::manager::{
    Availability, Enablement, ManagedService, ServiceManager, SystemRegistration,
};

/// lkit 自身的 GitHub 仓库(与 landscape-webserver 仓库不同)。
pub(crate) const LKIT_REPOSITORY: &str = "landscape-router/landscape-kit";
/// CLI 二进制固定位置(由 install.sh 安装,self 命令只读不删)。
pub(crate) const LKIT_BINARY: &str = "/usr/local/bin/lkit";
/// 全局 unit 原件目录。
pub(crate) const LKIT_UNIT_ORIGIN_DIR: &str = "/usr/local/lib/lkit";

/// 测试钩子:环境变量 `LKIT_GLOBAL_DIR` 存在时把 `/usr/local` 重映射到该目录
/// (fixture 世界用,文档不公开),否则用真实的全局位置。
fn global_dir() -> Option<&'static Path> {
    let value = std::env::var("LKIT_GLOBAL_DIR").ok()?;
    if value.is_empty() {
        return None;
    }
    Some(Path::new(Box::leak(value.into_boxed_str())))
}

/// CLI 二进制固定位置(由 install.sh 安装,self 命令只读不删)。
pub(crate) fn lkit_binary() -> PathBuf {
    match global_dir() {
        Some(dir) => dir.join("bin/lkit"),
        None => PathBuf::from(LKIT_BINARY),
    }
}

/// 全局 unit 原件目录。
fn unit_origin_dir() -> PathBuf {
    match global_dir() {
        Some(dir) => dir.join("lib/lkit"),
        None => PathBuf::from(LKIT_UNIT_ORIGIN_DIR),
    }
}

const GITHUB_API_ROOT: &str = "https://api.github.com";

#[derive(Debug, Args)]
pub struct SelfCommand {
    #[command(subcommand)]
    pub action: SelfAction,
}

#[derive(Debug, Subcommand)]
pub enum SelfAction {
    /// 注册全局常驻 daemon 并启动
    Install(InstallSelfArgs),
    /// 通过当前系统的服务管理器重启已注册的 lkit daemon
    Restart(SelfArgs),
    /// 升级 /usr/local/bin/lkit 与常驻 daemon
    #[command(visible_alias = "update")]
    Upgrade(UpgradeArgs),
    /// 停止、注销并删除常驻 daemon(幂等)
    Remove(SelfArgs),
}

#[derive(Debug, Args)]
pub struct SelfArgs {
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InstallSelfArgs {
    /// Set a private Flare discovery key from a root-only file. Omit to keep existing settings.
    #[arg(long, value_name = "PATH")]
    pub flare_psk_file: Option<PathBuf>,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// 目标版本 tag,如 v0.2.0-rc.1；优先于自动 stable/预发布选择
    #[arg(long, value_name = "TAG")]
    pub version: Option<String>,
    /// 自动选择版本时包含已发布的预发布版本（如 RC）；默认仅 stable
    #[arg(long)]
    pub include_prerelease: bool,
    /// 控制台确认后的仓库 URL 上下文；不经由命令行参数解析。
    #[arg(skip)]
    pub(crate) repository_url: Option<String>,
    /// 测试用 Release API 根地址(仅 test-support 构建,隐藏参数)
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "URL", hide = true)]
    pub test_release_api_root: Option<String>,
    /// 测试用 Release 下载根地址(仅 test-support 构建,隐藏参数)
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "URL", hide = true)]
    pub test_release_download_root: Option<String>,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

pub async fn run(args: &SelfCommand) -> ExitCode {
    match run_inner(args).await {
        Ok(Some(message)) => {
            println!("self: {message}");
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("self: {error}");
            exit_code(&error)
        }
    }
}

fn exit_code(error: &InstallError) -> ExitCode {
    match error {
        // 参数错误与「请求 systemd 但环境不可用」均属于使用错误。
        InstallError::ParameterUsage(_)
        | InstallError::Systemd(_)
        | InstallError::UnsupportedPlatform(_) => ExitCode::from(2),
        _ => ExitCode::FAILURE,
    }
}

async fn run_inner(args: &SelfCommand) -> Result<Option<String>, InstallError> {
    let runtime = resolve_runtime(args)?;
    if !runtime.allow_non_root && unsafe { libc::geteuid() } != 0 {
        return Err(InstallError::UnsupportedPlatform(
            "self commands require root".into(),
        ));
    }
    let _lock = lock::acquire_install_lock()?;
    match &args.action {
        SelfAction::Install(args) => {
            let flare_psk = resolve_flare_psk(args, &runtime)?;
            install(&runtime, flare_psk.as_deref()).map(Some)
        }
        SelfAction::Restart(_) => restart(&runtime).map(Some),
        SelfAction::Upgrade(args) => upgrade(&runtime, args).await.map(|()| None),
        SelfAction::Remove(_) => remove(&runtime).map(Some),
    }
}

/// Read an explicitly supplied discovery key before starting the daemon.
fn resolve_flare_psk(
    args: &InstallSelfArgs,
    runtime: &InstallRuntime,
) -> Result<Option<String>, InstallError> {
    if let Some(path) = args.flare_psk_file.as_deref() {
        let psk = crate::interaction::credentials::read_password_file(path, runtime.managed_uid)?;
        validate_flare_psk(&psk)?;
        return Ok(Some(psk));
    }
    Ok(None)
}

fn validate_flare_psk(psk: &str) -> Result<(), InstallError> {
    use crate::deployment::config::FLARE_PSK_MIN_LENGTH;

    if psk.len() < FLARE_PSK_MIN_LENGTH {
        return Err(InstallError::ParameterUsage(format!(
            "the flare psk must be at least {FLARE_PSK_MIN_LENGTH} characters"
        )));
    }
    Ok(())
}

/// 把 flare psk 写入 `config.toml` 的 `[flare]` 段(保留既有字段),在 daemon
/// 启动前完成,保证 daemon 首启即用该 psk 托管 flare 服务。
fn write_flare_psk(psk: &str) -> Result<(), InstallError> {
    crate::deployment::config::update_flare(|section| {
        section.public_discovery = Some(false);
        section.psk = Some(psk.to_string());
    })
    .map(|_| ())
}

/// 交互控制台在 TUI 内执行 `lkit self install`:与 CLI 相同的 root 检查、安装锁
/// 与服务管理器语义,返回结果消息由控制台展示而不直接打印(控制台不另起 lkit
/// 进程、不解析 CLI 文本输出)。
pub(crate) fn install_daemon(psk: Option<String>) -> Result<String, InstallError> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(InstallError::UnsupportedPlatform(
            "self commands require root".into(),
        ));
    }
    let _lock = lock::acquire_install_lock()?;
    install(&InstallRuntime::production(), psk.as_deref())
}

fn require_manager(runtime: &InstallRuntime) -> Result<&dyn ServiceManager, InstallError> {
    let manager = runtime.service_manager.as_ref();
    crate::workflows::install::require_manager(manager)?;
    Ok(manager)
}

fn install(runtime: &InstallRuntime, flare_psk: Option<&str>) -> Result<String, InstallError> {
    let manager = require_manager(runtime)?;
    let binary = lkit_binary();
    let origin = unit_origin_dir().join(manager.service_name(ManagedService::LkitDaemon));
    let previous_pid = std::fs::read_to_string(crate::deployment::layout::territory_pidfile()).ok();
    install_with(manager, &binary, &origin, flare_psk, || {
        wait_for_new_daemon(manager, previous_pid)
    })?;
    Ok(crate::tr!(crate::keys::SELF_INSTALLED))
}

fn wait_for_new_daemon(
    manager: &dyn ServiceManager,
    previous_pid: Option<String>,
) -> Result<(), InstallError> {
    // Backgrounding init scripts can return before exec is visible in /proc.
    for _ in 0..30 {
        let current_pid =
            std::fs::read_to_string(crate::deployment::layout::territory_pidfile()).ok();
        if current_pid != previous_pid
            && manager
                .main_pid(ManagedService::LkitDaemon)
                .is_ok_and(|pid| pid != 0)
            && crate::daemon::require_capability("service-repair-v1.pid").is_ok()
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(InstallError::Systemd(
        "lkit daemon did not produce a main pid after start".into(),
    ))
}

fn restart(runtime: &InstallRuntime) -> Result<String, InstallError> {
    let manager = require_manager(runtime)?;
    let origin = unit_origin_dir().join(manager.service_name(ManagedService::LkitDaemon));
    let previous_pid = std::fs::read_to_string(crate::deployment::layout::territory_pidfile()).ok();
    restart_registered(manager, &origin, &lkit_binary())?;
    wait_for_new_daemon(manager, previous_pid)?;
    Ok(crate::tr!(crate::keys::SELF_RESTARTED))
}

fn restart_registered(
    manager: &dyn ServiceManager,
    origin: &Path,
    binary: &Path,
) -> Result<(), InstallError> {
    let service = ManagedService::LkitDaemon;
    if !owned_registration(manager, origin)? {
        return Err(InstallError::Preflight(crate::tr!(
            crate::keys::SELF_DAEMON_NOT_INSTALLED_HINT
        )));
    }
    let (definition, _) = existing_definition(origin)?.ok_or_else(|| {
        InstallError::Preflight("lkit service definition is missing; run lkit self install".into())
    })?;
    manager.validate_definition(service, &definition, binary)?;
    if manager.is_active(service)? {
        manager.restart(service)
    } else {
        manager.start(service)
    }
}

struct InstallBefore {
    registered: bool,
    definition: Option<(String, u32)>,
    enablement: Enablement,
    active: bool,
    startup_links: Option<Vec<(PathBuf, PathBuf)>>,
}

/// A same-named service belongs to lkit only when its registration points at our
/// regular definition file. Never follow a foreign definition symlink.
fn owned_registration(manager: &dyn ServiceManager, origin: &Path) -> Result<bool, InstallError> {
    let expected = origin
        .canonicalize()
        .unwrap_or_else(|_| origin.to_path_buf());
    match manager.query_registration(ManagedService::LkitDaemon)? {
        SystemRegistration::Missing => Ok(false),
        SystemRegistration::Symlink { target } if target == expected => Ok(true),
        _ => Err(InstallError::Preflight(
            "lkit service registration is an ownership conflict; refusing modification".into(),
        )),
    }
}

fn existing_definition(origin: &Path) -> Result<Option<(String, u32)>, InstallError> {
    match std::fs::symlink_metadata(origin) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some((
            std::fs::read_to_string(origin).map_err(InstallError::Io)?,
            metadata.permissions().mode() & 0o7777,
        ))),
        Ok(_) => Err(InstallError::Preflight(format!(
            "{} is not a regular managed service definition",
            origin.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn install_with(
    manager: &dyn ServiceManager,
    binary: &Path,
    origin: &Path,
    flare_psk: Option<&str>,
    ready: impl FnOnce() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let service = ManagedService::LkitDaemon;
    if !is_executable(binary) {
        return Err(InstallError::ParameterUsage(format!(
            "{} is missing or not executable; install lkit through install.sh first",
            binary.display()
        )));
    }
    let registered = owned_registration(manager, origin)?;
    let definition = existing_definition(origin)?;
    if !registered && let Some((content, _)) = &definition {
        // A definition left by an interrupted first install may be reused only
        // when its contents still identify the managed executable.
        manager.validate_definition(service, content, binary)?;
    }
    let before = InstallBefore {
        registered,
        definition,
        enablement: manager.capture_enablement(service)?,
        active: manager.is_active(service)?,
        startup_links: manager
            .startup_links(service)?
            .map(|links| {
                serde_json::from_str(&links).map_err(|error| {
                    InstallError::CorruptedState(format!("invalid startup links: {error}"))
                })
            })
            .transpose()?,
    };
    if !registered
        && (before.active
            || before.enablement.enabled
            || before
                .startup_links
                .as_ref()
                .is_some_and(|links| !links.is_empty()))
    {
        return Err(InstallError::Preflight(
            "unregistered lkit service has running state or startup links; refusing takeover"
                .into(),
        ));
    }
    let content = manager.render_definition(service, binary)?;
    manager.validate_definition(service, &content, binary)?;
    let mode = if manager.kind() == ServiceManagerKind::Systemd {
        0o600
    } else {
        0o755
    };
    std::fs::create_dir_all(origin.parent().expect("service definition has a parent"))
        .map_err(InstallError::Io)?;
    // On OpenRC and SysVinit, stop any running service while its existing definition
    // (such as a historical unsupervised `lkit daemon` script) is still in place,
    // because the new `--supervise` stop guard intentionally ignores unsupervised worker PIDs.
    let stop_before_overwrite = manager.kind() != ServiceManagerKind::Systemd
        && before.registered
        && before.active
        && before
            .definition
            .as_ref()
            .is_some_and(|(old, _)| old != &content);
    let result = (|| {
        if stop_before_overwrite {
            manager.stop_and_wait(service, &|| matches!(manager.is_active(service), Ok(false)))?;
        }
        write_unit_origin(origin, &content, mode)?;
        if let Some(psk) = flare_psk {
            write_flare_psk(psk)?;
        }
        manager.register(service, origin)?;
        if !before.enablement.enabled {
            manager.enable(service)?;
        }
        if before.active && !stop_before_overwrite {
            manager.restart(service)?;
        } else {
            manager.start(service)?;
        }
        ready()
    })();
    if let Err(error) = result {
        if let Err(recovery) = restore_install_before(manager, origin, &before) {
            return Err(InstallError::Systemd(format!(
                "{error}; restoring the previous lkit service failed: {recovery}; service definition retained"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn restore_install_before(
    manager: &dyn ServiceManager,
    origin: &Path,
    before: &InstallBefore,
) -> Result<(), InstallError> {
    let service = ManagedService::LkitDaemon;
    let registered = owned_registration(manager, origin)?;
    if before.registered {
        let current = existing_definition(origin)?;
        let definition_changed = match (&current, &before.definition) {
            (Some((cur, _)), Some((old, _))) => cur != old,
            _ => false,
        };
        if manager.kind() != ServiceManagerKind::Systemd
            && registered
            && definition_changed
            && manager.is_active(service)?
        {
            manager.stop_and_wait(service, &|| matches!(manager.is_active(service), Ok(false)))?;
        }
        if let Some((definition, mode)) = &before.definition {
            write_unit_origin(origin, definition, *mode)?;
        } else if current.is_none() {
            return Err(InstallError::Preflight(
                "owned lkit service definition could not be recreated".into(),
            ));
        }
        // An owned dangling registration is a valid recovery entry. When no old
        // definition existed, retain the new valid definition for the next retry.
        if !registered {
            manager.register(service, origin)?;
        }
        manager.refresh()?;
        restore_enabled(manager, origin, before)?;
        if before.active {
            // A failed restart may have stopped the old daemon already. Start
            // with the restored definition; start is idempotent if still active.
            manager.start(service)?;
        } else if manager.is_active(service)? {
            manager.stop_and_wait(service, &|| matches!(manager.is_active(service), Ok(false)))?;
        }
    } else {
        if registered {
            if manager.is_active(service)? {
                manager
                    .stop_and_wait(service, &|| matches!(manager.is_active(service), Ok(false)))?;
            }
            if manager.is_enabled(service)? {
                manager.disable(service)?;
            }
            manager.unregister(service, origin)?;
            manager.refresh()?;
        }
        if let Some((definition, mode)) = &before.definition {
            write_unit_origin(origin, definition, *mode)?;
        } else {
            remove_file_if_present(origin)?;
        }
    }
    Ok(())
}

fn restore_enabled(
    manager: &dyn ServiceManager,
    origin: &Path,
    before: &InstallBefore,
) -> Result<(), InstallError> {
    let service = ManagedService::LkitDaemon;
    if let Some(links) = &before.startup_links {
        crate::service::host_network::remove_managed_startup_links(manager, service, origin)?;
        for (path, target) in links {
            std::os::unix::fs::symlink(target, path).map_err(InstallError::Io)?;
        }
    } else {
        manager.restore_enablement(service, origin, &before.enablement)?;
    }
    Ok(())
}

fn remove(runtime: &InstallRuntime) -> Result<String, InstallError> {
    if crate::deployment::state::discover_landscape_root_from_unfinished_transaction()?.is_some() {
        return Err(InstallError::BlockedByTransaction(
            "finish the pending transaction before removing the lkit daemon".into(),
        ));
    }
    let manager = require_manager(runtime)?;
    let service = ManagedService::LkitDaemon;
    let origin = unit_origin_dir().join(manager.service_name(service));
    let expected = origin.canonicalize().unwrap_or_else(|_| origin.clone());
    match manager.query_registration(service)? {
        SystemRegistration::Missing => {}
        SystemRegistration::Symlink { target } if target == expected => {
            if manager.is_active(service)? {
                manager
                    .stop_and_wait(service, &|| matches!(manager.is_active(service), Ok(false)))?;
            }
            if manager.is_enabled(service)? {
                manager.disable(service)?;
            }
            manager.unregister(service, &origin)?;
        }
        _ => {
            return Err(InstallError::Preflight(
                "lkit service registration is an ownership conflict; refusing removal".into(),
            ));
        }
    }
    // Also refresh on a retry after unregister removed its link but reload failed.
    manager.refresh()?;
    remove_file_if_present(&origin)?;
    remove_empty_dir_if_present(&unit_origin_dir())?;
    Ok(crate::tr!(crate::keys::SELF_REMOVED))
}

fn upgrade_asset_name(architecture: Architecture) -> &'static str {
    match architecture {
        Architecture::X86_64 => "lkit-x86_64",
        Architecture::Aarch64 => "lkit-aarch64",
        Architecture::Riscv64 => "lkit-riscv64",
        Architecture::Loongarch64 => "lkit-loongarch64",
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedSelfUpdate {
    pub(crate) current: Version,
    pub(crate) target: Version,
    pub(crate) repository: String,
}

/// 控制台 Update 面板的 Landscape-kit 目标解析：与 `lkit self upgrade` 共享
/// Release 读取与版本校验语义，网络只读、零副作用。
pub(crate) async fn resolve_console_update(
    repository_url: &str,
    version: &str,
) -> Result<ResolvedSelfUpdate, InstallError> {
    let parsed = parse_github_location(repository_url).map_err(InstallError::Repository)?;
    let location = parsed.location.clone();
    let source = UpgradeSource::from_location(parsed)?;
    let current = current_version()?;
    let requested = if version == "latest" {
        None
    } else {
        let parsed = parse_upgrade_version(version)?;
        Some(format!("v{parsed}"))
    };
    let release = fetch_release(&source, requested.as_deref(), false).await?;
    let target = upgrade_release_version(&release, requested.as_deref(), false)?;
    Ok(ResolvedSelfUpdate {
        current,
        target,
        repository: location,
    })
}

fn source_for_repository_url(location: &str) -> Result<UpgradeSource, InstallError> {
    let parsed = parse_github_location(location).map_err(InstallError::Repository)?;
    UpgradeSource::from_location(parsed)
}

async fn upgrade(runtime: &InstallRuntime, args: &UpgradeArgs) -> Result<(), InstallError> {
    let manager = runtime.service_manager.as_ref();
    if matches!(manager.probe(), Availability::Available { .. }) {
        let origin = unit_origin_dir().join(manager.service_name(ManagedService::LkitDaemon));
        owned_registration(manager, &origin)?;
        existing_definition(&origin)?;
    }
    let architecture = Architecture::host().ok_or_else(|| {
        InstallError::UnsupportedPlatform(format!(
            "lkit self upgrade does not support architecture {}",
            std::env::consts::ARCH
        ))
    })?;
    let source = upgrade_source(args)?;
    let Some((release, version)) = resolve_upgrade_candidate(
        &source,
        args.version.as_deref(),
        args.include_prerelease,
        &current_version()?,
    )
    .await?
    else {
        return Ok(());
    };
    if version.cmp_precedence(&current_version()?).is_lt() {
        if crate::deployment::state::discover_landscape_root_from_unfinished_transaction()?
            .is_some()
        {
            return Err(InstallError::Preflight(
                "finish the pending transaction before downgrading lkit".into(),
            ));
        }
        upgrade_compat::ensure_downgrade_compatible()?;
    }
    let asset_name = upgrade_asset_name(architecture);
    let asset = unique_asset(&release.assets, asset_name).ok_or_else(|| {
        InstallError::Repository(RepositoryError::InvalidRelease(format!(
            "release {} is missing the {asset_name} asset",
            release.tag_name
        )))
    })?;
    let client = DownloadClient::new()?;
    let checksums_url = source.download_url(&format!("{}/SHA256SUMS", release.tag_name))?;
    let Some((_, body)) = client
        .get_metadata(
            checksums_url,
            github_headers(source.proxy_prefix.is_none())?,
            false,
        )
        .await
        .map_err(InstallError::Repository)?
    else {
        unreachable!("必填元数据不会返回 None")
    };
    let checksum = manifest_checksum(&body, asset_name).ok_or_else(|| {
        InstallError::Repository(RepositoryError::ChecksumParse(format!(
            "SHA256SUMS does not contain exactly one valid entry for {asset_name}"
        )))
    })?;
    let asset_url = source.asset_url(&asset.browser_download_url)?;
    let asset = Asset::checked(asset_url, checksum, asset.size, AssetEncoding::Identity)?;

    let binary = lkit_binary();
    let parent = binary.parent().ok_or_else(|| {
        InstallError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", binary.display()),
        ))
    })?;
    std::fs::create_dir_all(parent).map_err(InstallError::Io)?;
    let staged = parent.join(format!(".lkit.upgrade.{}.tmp", std::process::id()));
    let outcome = async {
        client
            .download_asset(&version, &asset, "lkit", &staged)
            .await
            .map_err(InstallError::Repository)?;
        // 下载器创建的暂存文件通常不可执行;先补上权限才能运行版本自检。
        set_staged_binary_executable(&staged)?;
        // 自检:替换前对下载的二进制执行 `lkit --version`。
        let output = Command::new(&staged)
            .arg("--version")
            .output()
            .map_err(|error| staged_execution_error(&staged, &error))?;
        verify_version_output(&output)?;
        install_staged_binary(&staged, &binary)?;
        Ok::<(), InstallError>(())
    }
    .await;
    if let Err(error) = outcome {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    // 刷新 daemon:已注册且运行中 → restart 加载新二进制;已注册未运行 → 不启动;
    // 未注册 → 仅更新 CLI 并提示。
    refresh_daemon(runtime)?;
    println!(
        "self: {}",
        crate::tr!(crate::keys::SELF_UPGRADED, version = version)
    );
    Ok(())
}

// Resolve only release metadata before inspecting assets or creating staging files.
async fn resolve_upgrade_candidate(
    source: &UpgradeSource,
    requested: Option<&str>,
    include_prerelease: bool,
    current: &Version,
) -> Result<Option<(GithubRelease, Version)>, InstallError> {
    let release = fetch_release(source, requested, include_prerelease).await?;
    let version = upgrade_release_version(&release, requested, include_prerelease)?;
    if !should_upgrade(current, &version, requested.is_some()) {
        let message = if current == &version {
            crate::tr!(crate::keys::SELF_ALREADY_LATEST, version = current)
        } else {
            crate::tr!(
                crate::keys::SELF_NO_NEWER_RELEASE,
                current = current,
                available = version
            )
        };
        println!("self: {message}");
        if requested.is_none() && !include_prerelease && !current.pre.is_empty() {
            println!(
                "self: {}",
                crate::tr!(crate::keys::SELF_PRERELEASE_UPGRADE_HINT)
            );
        }
        return Ok(None);
    }
    Ok(Some((release, version)))
}

fn should_upgrade(current: &Version, target: &Version, explicit: bool) -> bool {
    current != target
        && (explicit
            || upgrade_version_precedence(target.clone())
                .cmp_precedence(&upgrade_version_precedence(current.clone()))
                .is_gt())
}

fn staged_execution_error(path: &Path, error: &std::io::Error) -> InstallError {
    InstallError::Repository(RepositoryError::InvalidRelease(crate::tr!(
        crate::keys::SELF_STAGED_EXECUTION_FAILED,
        path = path.display(),
        error = error,
    )))
}

/// 下载、校验、自检或替换失败时保留原二进制;成功时以暂存文件原子替换目标。
fn install_staged_binary(staged: &Path, target: &Path) -> Result<(), InstallError> {
    set_staged_binary_executable(staged)?;
    std::fs::rename(staged, target).map_err(InstallError::Io)
}

fn set_staged_binary_executable(staged: &Path) -> Result<(), InstallError> {
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o755))
        .map_err(InstallError::Io)
}

fn verify_version_output(output: &std::process::Output) -> Result<(), InstallError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !stdout.trim_start().starts_with("lkit ") {
        return Err(InstallError::Repository(RepositoryError::InvalidRelease(
            "the downloaded lkit failed its version check".into(),
        )));
    }
    Ok(())
}

/// daemon 刷新是尽力而为:服务管理器不可用时跳过。
fn refresh_daemon(runtime: &InstallRuntime) -> Result<(), InstallError> {
    let manager = runtime.service_manager.as_ref();
    if !matches!(manager.probe(), Availability::Available { .. }) {
        return Ok(());
    }
    let origin = unit_origin_dir().join(manager.service_name(ManagedService::LkitDaemon));
    refresh_daemon_at(manager, &origin)
}

fn refresh_daemon_at(manager: &dyn ServiceManager, origin: &Path) -> Result<(), InstallError> {
    let service = ManagedService::LkitDaemon;
    let registered = owned_registration(manager, origin)?;
    existing_definition(origin)?;
    if registered {
        if manager.is_active(service)? {
            manager.restart(service)?;
        }
    } else {
        println!(
            "self: {}",
            crate::tr!(crate::keys::SELF_DAEMON_NOT_INSTALLED_HINT)
        );
    }
    Ok(())
}

struct UpgradeSource {
    api_root: Url,
    download_root: Url,
    repository: String,
    proxy_prefix: Option<String>,
}

impl UpgradeSource {
    fn production() -> Result<Self, InstallError> {
        let parsed = parse_github_location(LKIT_REPOSITORY).map_err(InstallError::Repository)?;
        Self::from_location(parsed)
    }

    fn from_location(parsed: GithubLocation) -> Result<Self, InstallError> {
        let prefix = parsed.proxy_prefix.as_deref().unwrap_or("");
        let api_root = source_root(&format!("{prefix}{GITHUB_API_ROOT}"))?;
        let download_root = source_root(&format!(
            "{prefix}https://github.com/{}/releases/download",
            parsed.repository
        ))?;
        Ok(Self {
            api_root,
            download_root,
            repository: parsed.repository,
            proxy_prefix: parsed.proxy_prefix,
        })
    }

    fn asset_url(&self, raw: &str) -> Result<Url, InstallError> {
        let url = Url::parse(raw)
            .map_err(RepositoryError::InvalidUrl)
            .map_err(InstallError::Repository)?;
        validate_network_url(&url).map_err(InstallError::Repository)?;
        let Some(prefix) = &self.proxy_prefix else {
            return Ok(url);
        };
        let prefixed = Url::parse(&format!("{prefix}{url}"))
            .map_err(RepositoryError::InvalidUrl)
            .map_err(InstallError::Repository)?;
        validate_network_url(&prefixed).map_err(InstallError::Repository)?;
        Ok(prefixed)
    }

    fn api_url(&self, path: &str) -> Result<Url, InstallError> {
        self.api_root
            .join(path)
            .map_err(RepositoryError::InvalidUrl)
            .map_err(InstallError::Repository)
    }

    fn download_url(&self, path: &str) -> Result<Url, InstallError> {
        self.download_root
            .join(path)
            .map_err(RepositoryError::InvalidUrl)
            .map_err(InstallError::Repository)
    }
}

fn upgrade_source(args: &UpgradeArgs) -> Result<UpgradeSource, InstallError> {
    #[cfg(feature = "test-support")]
    {
        match (
            args.test_release_api_root.as_deref(),
            args.test_release_download_root.as_deref(),
        ) {
            (None, None) => {}
            (Some(api_root), Some(download_root)) => {
                return Ok(UpgradeSource {
                    api_root: source_root(api_root)?,
                    download_root: source_root(download_root)?,
                    repository: LKIT_REPOSITORY.into(),
                    proxy_prefix: None,
                });
            }
            _ => {
                return Err(InstallError::ParameterUsage(
                    "self upgrade test release API and download roots must be provided together"
                        .into(),
                ));
            }
        }
    }
    if let Some(location) = args.repository_url.as_deref() {
        return source_for_repository_url(location);
    }
    UpgradeSource::production()
}

fn source_root(value: &str) -> Result<Url, InstallError> {
    let mut url = Url::parse(value)
        .map_err(RepositoryError::InvalidUrl)
        .map_err(InstallError::Repository)?;
    validate_network_url(&url)?;
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

async fn fetch_release(
    source: &UpgradeSource,
    version: Option<&str>,
    include_prerelease: bool,
) -> Result<GithubRelease, InstallError> {
    let client = DownloadClient::new()?;
    if let Some(tag) = version {
        // 参数错误不能触发下载或任意 tag API 请求。
        parse_upgrade_version(tag)?;
        return fetch_release_json(
            &client,
            source,
            &format!("repos/{}/releases/tags/{tag}", source.repository),
        )
        .await;
    }
    if !include_prerelease {
        return fetch_release_json(
            &client,
            source,
            &format!("repos/{}/releases/latest", source.repository),
        )
        .await;
    }

    // GitHub 按创建时间列出 Release，不保证版本号顺序；完整遍历分页再选择。
    let mut latest: Option<(Version, GithubRelease)> = None;
    for page in 1..=100 {
        let releases: Vec<GithubRelease> = fetch_release_json(
            &client,
            source,
            &format!(
                "repos/{}/releases?per_page=100&page={page}",
                source.repository
            ),
        )
        .await?;
        let count = releases.len();
        for release in releases {
            let Some(version) = eligible_release_version(&release, true) else {
                continue;
            };
            let key = upgrade_version_precedence(version);
            if latest
                .as_ref()
                .is_none_or(|(current, _)| key.cmp_precedence(current).is_gt())
            {
                latest = Some((key, release));
            }
        }
        if count < 100 {
            return latest.map(|(_, release)| release).ok_or_else(|| {
                InstallError::Repository(RepositoryError::InvalidRelease(
                    "no published lkit release with a supported version tag was found".into(),
                ))
            });
        }
    }
    Err(InstallError::Repository(RepositoryError::InvalidRelease(
        "lkit release discovery exceeded 100 pages; specify --version explicitly".into(),
    )))
}

async fn fetch_release_json<T: serde::de::DeserializeOwned>(
    client: &DownloadClient,
    source: &UpgradeSource,
    path: &str,
) -> Result<T, InstallError> {
    let Some((_, body)) = client
        .get_metadata(
            source.api_url(path)?,
            github_headers(source.proxy_prefix.is_none())?,
            false,
        )
        .await
        .map_err(InstallError::Repository)?
    else {
        unreachable!("必填元数据不会返回 None")
    };
    serde_json::from_slice(&body)
        .map_err(|error| InstallError::Repository(RepositoryError::InvalidJson(error)))
}

fn eligible_release_version(release: &GithubRelease, include_prerelease: bool) -> Option<Version> {
    if release.draft || (!include_prerelease && release.prerelease) {
        return None;
    }
    let version = parse_upgrade_version(&release.tag_name).ok()?;
    (include_prerelease || version.pre.is_empty()).then_some(version)
}

fn upgrade_release_version(
    release: &GithubRelease,
    requested: Option<&str>,
    include_prerelease: bool,
) -> Result<Version, InstallError> {
    // 显式 pin 候选版本即已选择预发布；默认分支不能被元数据误标绕过。
    let version = eligible_release_version(release, requested.is_some() || include_prerelease)
        .ok_or_else(|| InstallError::Repository(RepositoryError::InvalidRelease(format!(
            "release {:?} is a draft, an invalid version, or a prerelease not allowed by this selection",
            release.tag_name,
        ))))?;
    if let Some(requested) = requested
        && parse_upgrade_version(requested)? != version
    {
        return Err(InstallError::Repository(RepositoryError::InvalidRelease(
            format!(
                "release tag {:?} does not match requested version {requested:?}",
                release.tag_name,
            ),
        )));
    }
    Ok(version)
}

/// 本仓库同时使用 rcN 和 rc.N；按候选序号比较，而不是把 rc10 排在 rc2 前面。
fn upgrade_version_precedence(mut version: Version) -> Version {
    if let Some(number) = version.pre.as_str().strip_prefix("rc")
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
    {
        let number = number.trim_start_matches('0');
        let number = if number.is_empty() { "0" } else { number };
        version.pre = semver::Prerelease::new(&format!("rc.{number}"))
            .expect("numeric RC suffix is a valid prerelease");
    }
    version
}

fn github_headers(include_token: bool) -> Result<HeaderMap, InstallError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(concat!("lkit/", env!("CARGO_PKG_VERSION"))),
    );
    headers.insert(
        HeaderName::from_static("x-github-api-version"),
        HeaderValue::from_static("2022-11-28"),
    );
    if include_token
        && let Some(token) = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|value| !value.is_empty())
    {
        let value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            InstallError::Repository(RepositoryError::UnsafeUrl(
                "GITHUB_TOKEN contains invalid characters".into(),
            ))
        })?;
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

/// 解析 `lkit self upgrade --version` 的目标版本:接受可选 `v` 前缀,
/// 候选版必须带完整 prerelease 后缀(如 `v0.2.0-rc.1`)。
fn parse_upgrade_version(value: &str) -> Result<Version, InstallError> {
    let version = parse_release_tag(value).ok_or_else(|| {
        InstallError::ParameterUsage(format!(
            "invalid lkit version {value:?}; use a canonical semver like 0.2.0 or v0.2.0-rc.1"
        ))
    })?;
    // 候选版以发布序号结尾，兼容 rc.1 和 rc1；裸 -rc 不属于发布 tag。
    if !version.pre.is_empty()
        && version
            .pre
            .as_bytes()
            .last()
            .is_none_or(|byte| !byte.is_ascii_digit())
    {
        return Err(InstallError::ParameterUsage(format!(
            "lkit prerelease versions must end with a release number like v0.7.0-rc1 or v0.7.0-rc.1, got {value:?}"
        )));
    }
    Ok(version)
}

fn parse_release_tag(tag: &str) -> Option<Version> {
    let value = tag.strip_prefix('v').unwrap_or(tag);
    let version = Version::parse(value).ok()?;
    (version.to_string() == value).then_some(version)
}

fn current_version() -> Result<Version, InstallError> {
    Version::parse(env!("CARGO_PKG_VERSION")).map_err(|error| {
        InstallError::CorruptedState(format!(
            "invalid built-in lkit version {:?}: {error}",
            env!("CARGO_PKG_VERSION")
        ))
    })
}

fn unique_asset<'a>(assets: &'a [GithubAsset], name: &str) -> Option<&'a GithubAsset> {
    let mut matches = assets.iter().filter(|asset| asset.name == name);
    let asset = matches.next();
    if matches.next().is_some() {
        return None;
    }
    asset
}

/// 从 `SHA256SUMS` 文本中解析指定资产的校验和,与 install.sh 同规则:
/// 恰好一个 64 位小写十六进制条目,分隔符为空格或星号。
fn manifest_checksum(body: &[u8], asset_name: &str) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let mut found: Option<String> = None;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 67
            || !bytes[..64]
                .iter()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            || bytes[64] != b' '
            || !matches!(bytes[65], b' ' | b'*')
        {
            return None;
        }
        let name = &line[66..];
        if name == asset_name {
            if found.is_some() {
                return None;
            }
            found = Some(String::from_utf8_lossy(&bytes[..64]).into_owned());
        }
    }
    found
}

fn write_unit_origin(path: &Path, content: &str, mode: u32) -> Result<(), InstallError> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    file.write_all(content.as_bytes())
        .map_err(InstallError::Io)?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(InstallError::Io)?;
    file.sync_all().map_err(InstallError::Io)?;
    std::fs::rename(&tmp, path).map_err(InstallError::Io)?;
    Ok(())
}

fn remove_file_if_present(path: &Path) -> Result<(), InstallError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn remove_empty_dir_if_present(path: &Path) -> Result<(), InstallError> {
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // 目录非空时不视为失败:原件已删除,空目录清理是尽力而为。
        Err(_) => Ok(()),
    }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn resolve_runtime(_args: &SelfCommand) -> Result<InstallRuntime, InstallError> {
    #[cfg(feature = "test-support")]
    if let Some(path) = test_runtime(_args) {
        return InstallRuntime::from_test_file(path);
    }
    Ok(InstallRuntime::production())
}

#[cfg(feature = "test-support")]
fn test_runtime(args: &SelfCommand) -> Option<&Path> {
    match &args.action {
        SelfAction::Install(args) => args.test_runtime.as_deref(),
        SelfAction::Restart(args) | SelfAction::Remove(args) => args.test_runtime.as_deref(),
        SelfAction::Upgrade(args) => args.test_runtime.as_deref(),
    }
}
#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[cfg(test)]
mod tests {
    use clap::{Command, FromArgMatches};

    use super::*;

    fn parse(args: &[&str]) -> Result<SelfCommand, clap::Error> {
        let command = <SelfCommand as Args>::augment_args(Command::new("self"));
        let matches = command.try_get_matches_from(args)?;
        SelfCommand::from_arg_matches(&matches)
    }

    /// 以当前用户为 managed_uid 的运行时,供读取 root-only psk 文件。
    fn test_runtime() -> InstallRuntime {
        let mut runtime = InstallRuntime::production();
        runtime.managed_uid = unsafe { libc::geteuid() };
        runtime
    }

    struct FakeState {
        registration: SystemRegistration,
        active: bool,
        enabled: bool,
        captured_enablement: Option<Enablement>,
        restored_enablement: Option<Enablement>,
        fail: Option<&'static str>,
        calls: Vec<&'static str>,
    }
    struct FakeService {
        path: PathBuf,
        state: std::sync::Mutex<FakeState>,
    }
    impl FakeService {
        fn action(&self, name: &'static str) -> Result<(), InstallError> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(name);
            if state.fail == Some(name) {
                state.fail = None;
                return Err(InstallError::Systemd(format!("injected {name} failure")));
            }
            match name {
                "start" | "restart" => state.active = true,
                "stop" => state.active = false,
                "enable" => state.enabled = true,
                "disable" => state.enabled = false,
                "register" => {
                    state.registration = SystemRegistration::Symlink {
                        target: self.path.clone(),
                    }
                }
                "unregister" => state.registration = SystemRegistration::Missing,
                _ => {}
            }
            Ok(())
        }
    }
    impl ServiceManager for FakeService {
        fn kind(&self) -> ServiceManagerKind {
            ServiceManagerKind::Systemd
        }
        fn probe(&self) -> Availability {
            Availability::Available {
                version: "fake".into(),
            }
        }
        fn service_name(&self, _: ManagedService) -> &str {
            "lkit.service"
        }
        fn render_definition(&self, _: ManagedService, _: &Path) -> Result<String, InstallError> {
            Ok("managed new definition".into())
        }
        fn validate_definition(
            &self,
            _: ManagedService,
            text: &str,
            _: &Path,
        ) -> Result<(), InstallError> {
            if text.starts_with("managed ") {
                Ok(())
            } else {
                Err(InstallError::Preflight("foreign definition".into()))
            }
        }
        fn query_registration(
            &self,
            _: ManagedService,
        ) -> Result<SystemRegistration, InstallError> {
            Ok(self.state.lock().unwrap().registration.clone())
        }
        fn register(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            self.action("register")
        }
        fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
            self.action("unregister")
        }
        fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.state.lock().unwrap().enabled)
        }
        fn capture_enablement(&self, _: ManagedService) -> Result<Enablement, InstallError> {
            let state = self.state.lock().unwrap();
            Ok(state.captured_enablement.clone().unwrap_or(Enablement {
                enabled: state.enabled,
                systemd_links: None,
            }))
        }
        fn restore_enablement(
            &self,
            _: ManagedService,
            origin: &Path,
            before: &Enablement,
        ) -> Result<(), InstallError> {
            assert_eq!(origin, self.path);
            let mut state = self.state.lock().unwrap();
            state.calls.push("restore-enable");
            state.restored_enablement = Some(before.clone());
            state.enabled = before.enabled;
            Ok(())
        }
        fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.action("enable")
        }
        fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
            self.action("disable")
        }
        fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
            Ok(self.state.lock().unwrap().active)
        }
        fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
            Ok(if self.is_active(service)? {
                "active"
            } else {
                "inactive"
            }
            .into())
        }
        fn start(&self, _: ManagedService) -> Result<(), InstallError> {
            self.action("start")
        }
        fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
            self.action("stop")
        }
        fn restart(&self, _: ManagedService) -> Result<(), InstallError> {
            self.action("restart")
        }
        fn refresh(&self) -> Result<(), InstallError> {
            self.action("refresh")
        }
        fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
            Ok(1)
        }
        fn restore_registration(
            &self,
            _: ManagedService,
            _: &crate::service::manager::ServiceBefore,
            _: &Path,
        ) -> Result<(), InstallError> {
            panic!("unexpected generic restore")
        }
        fn resolv_conf(&self) -> &Path {
            &self.path
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    fn installation_fixture(
        registered: bool,
        active: bool,
        enabled: bool,
    ) -> (PathBuf, PathBuf, FakeService) {
        let dir = std::env::temp_dir().join(format!("lkit-self-install-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("lkit");
        std::fs::write(&binary, b"fixture executable, never executed").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let origin = dir.join("lkit.service");
        if registered {
            write_unit_origin(&origin, "managed old definition", 0o640).unwrap();
        }
        let manager = FakeService {
            path: origin.clone(),
            state: std::sync::Mutex::new(FakeState {
                registration: if registered {
                    SystemRegistration::Symlink { target: origin }
                } else {
                    SystemRegistration::Missing
                },
                active,
                enabled,
                captured_enablement: None,
                restored_enablement: None,
                fail: None,
                calls: vec![],
            }),
        };
        (dir, binary, manager)
    }
    fn readiness_failure() -> Result<(), InstallError> {
        Err(InstallError::Systemd("injected readiness failure".into()))
    }

    #[test]
    fn install_and_upgrade_reject_foreign_registration_without_mutation() {
        for registration in [
            SystemRegistration::Conflict {
                file_type: "file".into(),
            },
            SystemRegistration::Symlink {
                target: PathBuf::from("/foreign/service"),
            },
        ] {
            let (dir, binary, manager) = installation_fixture(true, true, true);
            manager.state.lock().unwrap().registration = registration.clone();
            assert!(
                install_with(
                    &manager,
                    &binary,
                    &manager.path,
                    Some("unused-recovery-secret"),
                    || Ok(())
                )
                .is_err()
            );
            assert!(refresh_daemon_at(&manager, &manager.path).is_err());
            let state = manager.state.lock().unwrap();
            assert_eq!(state.registration, registration);
            assert!(state.calls.is_empty());
            assert!(state.active && state.enabled);
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "managed old definition"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn install_rejects_foreign_definition_and_symlink_before_registration() {
        let (dir, binary, manager) = installation_fixture(false, false, false);
        std::fs::write(&manager.path, "foreign definition").unwrap();
        assert!(install_with(&manager, &binary, &manager.path, None, || Ok(())).is_err());
        assert_eq!(
            std::fs::read_to_string(&manager.path).unwrap(),
            "foreign definition"
        );
        std::fs::remove_file(&manager.path).unwrap();
        let external = dir.join("external");
        std::fs::write(&external, "managed external definition").unwrap();
        std::os::unix::fs::symlink(&external, &manager.path).unwrap();
        assert!(install_with(&manager, &binary, &manager.path, None, || Ok(())).is_err());
        assert_eq!(std::fs::read_link(&manager.path).unwrap(), external);
        assert!(manager.state.lock().unwrap().calls.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repeated_install_failure_restores_owned_definition_and_service_state() {
        for (active, enabled, failure) in [
            (true, true, Some("restart")),
            (true, true, None),
            (false, false, Some("start")),
            (false, false, None),
        ] {
            let (dir, binary, manager) = installation_fixture(true, active, enabled);
            manager.state.lock().unwrap().fail = failure;
            assert!(
                install_with(&manager, &binary, &manager.path, None, readiness_failure).is_err()
            );
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "managed old definition"
            );
            assert_eq!(
                std::fs::metadata(&manager.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            let state = manager.state.lock().unwrap();
            assert_eq!(state.active, active);
            assert_eq!(state.enabled, enabled);
            assert!(matches!(
                state.registration,
                SystemRegistration::Symlink { .. }
            ));
            assert!(!state.calls.contains(&"unregister"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn failed_self_install_restores_the_exact_enablement_snapshot() {
        use crate::service::manager::SystemdStartupLinks;
        for persistent in [vec![], vec!["custom.target.wants".to_string()]] {
            let (dir, binary, manager) = installation_fixture(true, true, true);
            let captured = Enablement {
                enabled: true,
                systemd_links: Some(SystemdStartupLinks {
                    version: 1,
                    boot_id: "0198c3d2-0000-7000-8000-000000000001".into(),
                    persistent,
                    runtime: vec!["multi-user.target.wants".into()],
                }),
            };
            manager.state.lock().unwrap().captured_enablement = Some(captured.clone());
            assert!(
                install_with(&manager, &binary, &manager.path, None, readiness_failure).is_err()
            );
            let state = manager.state.lock().unwrap();
            assert_eq!(state.restored_enablement, Some(captured));
            assert!(state.active && state.enabled);
            assert!(!state.calls.contains(&"enable"));
            assert!(!state.calls.contains(&"disable"));
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "managed old definition"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn owned_dangling_registration_can_be_repaired_and_keeps_definition_on_failure() {
        for ready_ok in [true, false] {
            let (dir, binary, manager) = installation_fixture(true, false, true);
            std::fs::remove_file(&manager.path).unwrap();
            let result = install_with(&manager, &binary, &manager.path, None, || {
                if ready_ok {
                    Ok(())
                } else {
                    readiness_failure()
                }
            });
            assert_eq!(result.is_ok(), ready_ok);
            assert_eq!(
                std::fs::read_to_string(&manager.path).unwrap(),
                "managed new definition"
            );
            let state = manager.state.lock().unwrap();
            assert!(matches!(
                state.registration,
                SystemRegistration::Symlink { .. }
            ));
            assert!(state.enabled);
            assert_eq!(state.active, ready_ok);
            assert!(!state.calls.contains(&"unregister"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn failure_restores_exact_openrc_and_sysv_runlevel_links() {
        use crate::service::{openrc::Openrc, sysvinit::Sysvinit};
        for openrc in [true, false] {
            let dir =
                std::env::temp_dir().join(format!("lkit-self-links-{}", uuid::Uuid::now_v7()));
            let init = dir.join("etc/init.d");
            std::fs::create_dir_all(&init).unwrap();
            let origin = dir.join("origin");
            std::fs::write(&origin, "managed service").unwrap();
            let registration = init.join("lkit.service");
            std::os::unix::fs::symlink(&origin, &registration).unwrap();
            let (old, added) = if openrc {
                (
                    vec![
                        dir.join("etc/runlevels/boot/lkit.service"),
                        dir.join("etc/runlevels/custom/lkit.service"),
                    ],
                    dir.join("etc/runlevels/default/lkit.service"),
                )
            } else {
                (
                    vec![
                        dir.join("etc/rc2.d/K20lkit.service"),
                        dir.join("etc/rc3.d/S41lkit.service"),
                    ],
                    dir.join("etc/rc2.d/S20lkit.service"),
                )
            };
            for path in old.iter().chain(std::iter::once(&added)) {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            let manager: Box<dyn ServiceManager> = if openrc {
                Box::new(Openrc {
                    rc_service: dir.join("unused"),
                    rc_update: dir.join("unused"),
                    init_d_dir: init,
                    resolv_conf: dir.join("unused"),
                })
            } else {
                Box::new(Sysvinit {
                    update_rc_d: dir.join("unused"),
                    init_d_dir: init,
                    rc_d_glob: dir.join("etc/rc?.d"),
                    resolv_conf: dir.join("unused"),
                })
            };
            for path in &old {
                std::os::unix::fs::symlink(&registration, path).unwrap();
            }
            let captured = manager
                .startup_links(ManagedService::LkitDaemon)
                .unwrap()
                .unwrap();
            std::fs::remove_file(&old[0]).unwrap();
            std::os::unix::fs::symlink(&registration, &added).unwrap();
            let before = InstallBefore {
                registered: true,
                definition: None,
                enablement: Enablement {
                    enabled: true,
                    systemd_links: None,
                },
                active: false,
                startup_links: Some(serde_json::from_str(&captured).unwrap()),
            };
            restore_enabled(manager.as_ref(), &origin, &before).unwrap();
            assert_eq!(
                manager
                    .startup_links(ManagedService::LkitDaemon)
                    .unwrap()
                    .as_deref(),
                Some(captured.as_str())
            );
            assert!(!added.exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn first_install_failure_removes_only_new_registration_and_definition() {
        let (dir, binary, manager) = installation_fixture(false, false, false);
        assert!(install_with(&manager, &binary, &manager.path, None, readiness_failure).is_err());
        assert!(!manager.path.exists());
        let state = manager.state.lock().unwrap();
        assert_eq!(state.registration, SystemRegistration::Missing);
        assert!(!state.active && !state.enabled);
        assert!(state.calls.contains(&"stop"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn openrc_and_sysvinit_self_install_stops_legacy_unsupervised_daemon_before_overwriting_and_rolls_back_cleanly()
     {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum RunningProcess {
            LegacyUnsupervised,
            Supervised,
        }

        struct LegacyMigrationState {
            registration: SystemRegistration,
            enabled: bool,
            running: Option<RunningProcess>,
            leaked_unsupervised_lock: bool,
            calls: Vec<&'static str>,
        }

        struct LegacyMigrationManager {
            kind: ServiceManagerKind,
            origin: PathBuf,
            state: std::sync::Mutex<LegacyMigrationState>,
        }

        impl LegacyMigrationManager {
            fn script_requires_supervise(&self) -> bool {
                std::fs::read_to_string(&self.origin)
                    .map(|text| text.contains("--supervise"))
                    .unwrap_or(false)
            }
        }

        impl ServiceManager for LegacyMigrationManager {
            fn kind(&self) -> ServiceManagerKind {
                self.kind
            }
            fn probe(&self) -> Availability {
                Availability::Available {
                    version: "test".into(),
                }
            }
            fn service_name(&self, _: ManagedService) -> &str {
                "lkit.service"
            }
            fn render_definition(
                &self,
                service: ManagedService,
                binary: &Path,
            ) -> Result<String, InstallError> {
                match self.kind {
                    ServiceManagerKind::Openrc => crate::service::openrc::Openrc {
                        rc_service: PathBuf::new(),
                        rc_update: PathBuf::new(),
                        init_d_dir: PathBuf::new(),
                        resolv_conf: PathBuf::new(),
                    }
                    .render_definition(service, binary),
                    ServiceManagerKind::Sysvinit => crate::service::sysvinit::Sysvinit {
                        update_rc_d: PathBuf::new(),
                        init_d_dir: PathBuf::new(),
                        rc_d_glob: PathBuf::new(),
                        resolv_conf: PathBuf::new(),
                    }
                    .render_definition(service, binary),
                    ServiceManagerKind::Systemd => unreachable!(),
                }
            }
            fn validate_definition(
                &self,
                service: ManagedService,
                content: &str,
                binary: &Path,
            ) -> Result<(), InstallError> {
                match self.kind {
                    ServiceManagerKind::Openrc => crate::service::openrc::Openrc {
                        rc_service: PathBuf::new(),
                        rc_update: PathBuf::new(),
                        init_d_dir: PathBuf::new(),
                        resolv_conf: PathBuf::new(),
                    }
                    .validate_definition(service, content, binary),
                    ServiceManagerKind::Sysvinit => crate::service::sysvinit::Sysvinit {
                        update_rc_d: PathBuf::new(),
                        init_d_dir: PathBuf::new(),
                        rc_d_glob: PathBuf::new(),
                        resolv_conf: PathBuf::new(),
                    }
                    .validate_definition(service, content, binary),
                    ServiceManagerKind::Systemd => unreachable!(),
                }
            }
            fn query_registration(
                &self,
                _: ManagedService,
            ) -> Result<SystemRegistration, InstallError> {
                Ok(self.state.lock().unwrap().registration.clone())
            }
            fn register(&self, _: ManagedService, origin: &Path) -> Result<(), InstallError> {
                let mut state = self.state.lock().unwrap();
                state.calls.push("register");
                state.registration = SystemRegistration::Symlink {
                    target: origin.to_path_buf(),
                };
                Ok(())
            }
            fn unregister(&self, _: ManagedService, _: &Path) -> Result<(), InstallError> {
                let mut state = self.state.lock().unwrap();
                state.calls.push("unregister");
                state.registration = SystemRegistration::Missing;
                Ok(())
            }
            fn is_enabled(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(self.state.lock().unwrap().enabled)
            }
            fn enable(&self, _: ManagedService) -> Result<(), InstallError> {
                let mut state = self.state.lock().unwrap();
                state.calls.push("enable");
                state.enabled = true;
                Ok(())
            }
            fn disable(&self, _: ManagedService) -> Result<(), InstallError> {
                let mut state = self.state.lock().unwrap();
                state.calls.push("disable");
                state.enabled = false;
                Ok(())
            }
            fn is_active(&self, _: ManagedService) -> Result<bool, InstallError> {
                Ok(self.state.lock().unwrap().running.is_some())
            }
            fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
                Ok(if self.is_active(service)? {
                    "active".into()
                } else {
                    "inactive".into()
                })
            }
            fn start(&self, _: ManagedService) -> Result<(), InstallError> {
                let requires_supervise = self.script_requires_supervise();
                let mut state = self.state.lock().unwrap();
                state.calls.push("start");
                if state.leaked_unsupervised_lock || state.running.is_some() {
                    return Err(InstallError::Systemd(
                        "previous daemon process still holds the instance lock".into(),
                    ));
                }
                state.running = Some(if requires_supervise {
                    RunningProcess::Supervised
                } else {
                    RunningProcess::LegacyUnsupervised
                });
                Ok(())
            }
            fn stop(&self, _: ManagedService) -> Result<(), InstallError> {
                let requires_supervise = self.script_requires_supervise();
                let mut state = self.state.lock().unwrap();
                state.calls.push("stop");
                match (requires_supervise, state.running) {
                    // Models the exact OpenRC/SysVinit `--supervise` stop-guard behavior:
                    // if the new `--supervise` script runs against an unsupervised `lkit daemon`,
                    // it clears the pidfile without stopping the worker, leaking the instance lock!
                    (true, Some(RunningProcess::LegacyUnsupervised)) => {
                        state.leaked_unsupervised_lock = true;
                        state.running = None;
                    }
                    (false, Some(RunningProcess::Supervised)) => {
                        // Legacy unsupervised stop without `--supervise` guard or mismatch.
                        state.running = None;
                    }
                    _ => {
                        state.running = None;
                    }
                }
                Ok(())
            }
            fn restart(&self, service: ManagedService) -> Result<(), InstallError> {
                self.state.lock().unwrap().calls.push("restart");
                self.stop(service)?;
                self.start(service)
            }
            fn main_pid(&self, _: ManagedService) -> Result<u32, InstallError> {
                Ok(1)
            }
            fn restore_registration(
                &self,
                _: ManagedService,
                _: &crate::service::manager::ServiceBefore,
                _: &Path,
            ) -> Result<(), InstallError> {
                Ok(())
            }
            fn resolv_conf(&self) -> &Path {
                &self.origin
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        for kind in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
            // 1. Successful migration from running legacy unsupervised `lkit daemon` to `--supervise`.
            {
                let dir = std::env::temp_dir().join(format!(
                    "lkit-self-legacy-migrate-ok-{}",
                    uuid::Uuid::now_v7()
                ));
                std::fs::create_dir_all(&dir).unwrap();
                let binary = dir.join("lkit");
                std::fs::write(&binary, b"fixture-binary").unwrap();
                std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
                let origin = dir.join("lkit.service");
                let legacy_script = if kind == ServiceManagerKind::Openrc {
                    format!(
                        "#!/sbin/openrc-run\ncommand=\"{}\"\ncommand_args=\"daemon\"\ncommand_user=\"root\"\npidfile=\"/run/lkit.pid\"\n",
                        binary.display()
                    )
                } else {
                    format!(
                        "#!/bin/sh\nstart-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec {} -- daemon\n",
                        binary.display()
                    )
                };
                write_unit_origin(&origin, &legacy_script, 0o755).unwrap();

                let manager = LegacyMigrationManager {
                    kind,
                    origin: origin.clone(),
                    state: std::sync::Mutex::new(LegacyMigrationState {
                        registration: SystemRegistration::Symlink {
                            target: origin.clone(),
                        },
                        enabled: true,
                        running: Some(RunningProcess::LegacyUnsupervised),
                        leaked_unsupervised_lock: false,
                        calls: Vec::new(),
                    }),
                };

                install_with(&manager, &binary, &origin, None, || Ok(())).unwrap();
                let state = manager.state.lock().unwrap();
                assert!(!state.leaked_unsupervised_lock);
                assert_eq!(state.running, Some(RunningProcess::Supervised));
                assert_eq!(state.calls, vec!["stop", "register", "start"]);
                assert!(
                    std::fs::read_to_string(&origin)
                        .unwrap()
                        .contains("--supervise")
                );
                std::fs::remove_dir_all(dir).unwrap();
            }

            // 2. Failed readiness after starting the new supervisor stops the new supervisor
            // under the new script, restores the legacy script, and restarts the legacy daemon.
            {
                let dir = std::env::temp_dir().join(format!(
                    "lkit-self-legacy-migrate-rollback-{}",
                    uuid::Uuid::now_v7()
                ));
                std::fs::create_dir_all(&dir).unwrap();
                let binary = dir.join("lkit");
                std::fs::write(&binary, b"fixture-binary").unwrap();
                std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
                let origin = dir.join("lkit.service");
                let legacy_script = format!("# legacy {kind:?} unsupervised daemon\n");
                write_unit_origin(&origin, &legacy_script, 0o755).unwrap();

                let manager = LegacyMigrationManager {
                    kind,
                    origin: origin.clone(),
                    state: std::sync::Mutex::new(LegacyMigrationState {
                        registration: SystemRegistration::Symlink {
                            target: origin.clone(),
                        },
                        enabled: true,
                        running: Some(RunningProcess::LegacyUnsupervised),
                        leaked_unsupervised_lock: false,
                        calls: Vec::new(),
                    }),
                };

                assert!(install_with(&manager, &binary, &origin, None, readiness_failure).is_err());
                let state = manager.state.lock().unwrap();
                assert!(!state.leaked_unsupervised_lock);
                assert_eq!(state.running, Some(RunningProcess::LegacyUnsupervised));
                assert_eq!(std::fs::read_to_string(&origin).unwrap(), legacy_script);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn cleanup_failure_retains_definition_for_retry() {
        let (dir, binary, manager) = installation_fixture(false, false, false);
        manager.state.lock().unwrap().fail = Some("stop");
        let error =
            install_with(&manager, &binary, &manager.path, None, readiness_failure).unwrap_err();
        assert!(error.to_string().contains("injected stop failure"));
        assert!(manager.path.is_file());
        assert!(matches!(
            manager.state.lock().unwrap().registration,
            SystemRegistration::Symlink { .. }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrade_refreshes_only_an_owned_running_service() {
        for (registered, active) in [(false, false), (true, false), (true, true)] {
            let (dir, _, manager) = installation_fixture(registered, active, true);
            refresh_daemon_at(&manager, &manager.path).unwrap();
            assert_eq!(
                manager.state.lock().unwrap().calls,
                if registered && active {
                    vec!["restart"]
                } else {
                    vec![]
                }
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn service_origin_modes_support_systemd_and_executable_init_scripts() {
        let dir = std::env::temp_dir().join(format!("lkit-self-origin-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let origin = dir.join("lkit.service");
        for mode in [0o600, 0o755] {
            write_unit_origin(&origin, "service definition", mode).unwrap();
            assert_eq!(
                std::fs::metadata(&origin).unwrap().permissions().mode() & 0o777,
                mode
            );
            assert_eq!(
                std::fs::read_to_string(&origin).unwrap(),
                "service definition"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_uses_only_the_registered_daemon() {
        for (registered, active, expected) in [
            (true, true, vec!["restart"]),
            (true, false, vec!["start"]),
            (false, false, vec![]),
        ] {
            let (dir, binary, manager) = installation_fixture(registered, active, false);
            let result = restart_registered(&manager, &manager.path, &binary);
            assert_eq!(result.is_ok(), registered);
            assert_eq!(manager.state.lock().unwrap().calls, expected);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn parses_subcommands() {
        assert!(matches!(
            parse(&["self", "restart"]).unwrap().action,
            SelfAction::Restart(_)
        ));
        assert!(matches!(
            parse(&["self", "install"]).unwrap().action,
            SelfAction::Install(_)
        ));
        assert!(matches!(
            parse(&["self", "remove"]).unwrap().action,
            SelfAction::Remove(_)
        ));
        let upgrade = parse(&["self", "upgrade"]).unwrap();
        match upgrade.action {
            SelfAction::Upgrade(args) => assert!(args.version.is_none()),
            _ => panic!("expected upgrade"),
        }
        // `update` 是 `upgrade` 的可见别名,两种写法都指向同一动作。
        let aliased = parse(&["self", "update", "--version", "v0.2.0"]).unwrap();
        match aliased.action {
            SelfAction::Upgrade(args) => assert_eq!(args.version.as_deref(), Some("v0.2.0")),
            _ => panic!("expected upgrade via the update alias"),
        }
        let upgrade = parse(&["self", "upgrade", "--version", "v0.2.0-rc.1"]).unwrap();
        match upgrade.action {
            SelfAction::Upgrade(args) => {
                assert_eq!(args.version.as_deref(), Some("v0.2.0-rc.1"))
            }
            _ => panic!("expected upgrade"),
        }
    }

    #[test]
    fn rejects_install_dir() {
        assert!(parse(&["self", "install", "--install-dir", "/srv/x"]).is_err());
        assert!(parse(&["self", "remove", "--install-dir", "/srv/x"]).is_err());
        assert!(parse(&["self", "upgrade", "--install-dir", "/srv/x"]).is_err());
    }

    #[test]
    fn parses_the_flare_psk_file_flag_on_install_only() {
        let install =
            parse(&["self", "install", "--flare-psk-file", "/run/secrets/flare"]).unwrap();
        match install.action {
            SelfAction::Install(args) => assert_eq!(
                args.flare_psk_file.as_deref(),
                Some(std::path::Path::new("/run/secrets/flare"))
            ),
            _ => panic!("expected install"),
        }
        assert!(
            parse(&["self", "remove", "--flare-psk-file", "/x"]).is_err(),
            "remove must not accept the flare psk file"
        );
    }

    #[test]
    fn resolves_the_flare_psk_from_a_restricted_file() {
        use std::os::unix::fs::PermissionsExt;

        let territory =
            std::env::temp_dir().join(format!("lkit-self-flare-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&territory);
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        let psk_file = territory.join("psk");
        std::fs::write(&psk_file, b"an-operator-chosen-secret\n").unwrap();
        std::fs::set_permissions(&psk_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let runtime = test_runtime();
        let args = InstallSelfArgs {
            flare_psk_file: Some(psk_file),
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        assert_eq!(
            resolve_flare_psk(&args, &runtime).unwrap(),
            Some("an-operator-chosen-secret".to_string())
        );
        assert!(
            crate::deployment::config::load_flare().is_none(),
            "resolution alone must not write the config"
        );
        write_flare_psk("an-operator-chosen-secret").unwrap();
        assert_eq!(
            crate::deployment::config::load_flare()
                .unwrap()
                .psk
                .as_deref(),
            Some("an-operator-chosen-secret")
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&territory);
    }

    #[test]
    fn keeps_an_existing_flare_psk_without_prompting() {
        let territory =
            std::env::temp_dir().join(format!("lkit-self-flare-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&territory);
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        crate::deployment::config::save_flare(&crate::deployment::config::FlareSection {
            psk: Some("an-existing-recovery-secret".into()),
            ..crate::deployment::config::default_flare_section()
        })
        .unwrap();
        let runtime = test_runtime();
        let args = InstallSelfArgs {
            flare_psk_file: None,
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        assert_eq!(
            resolve_flare_psk(&args, &runtime).unwrap(),
            None,
            "an existing psk must not be replaced or re-prompted"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&territory);
    }

    #[test]
    fn non_interactive_without_a_psk_keeps_the_discovery_default() {
        let _interactive_guard = crate::interaction::interactive::test_guard();
        crate::interaction::interactive::configure(true);
        let territory =
            std::env::temp_dir().join(format!("lkit-self-flare-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&territory);
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        let runtime = test_runtime();
        let args = InstallSelfArgs {
            flare_psk_file: None,
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        let resolved = resolve_flare_psk(&args, &runtime);
        crate::interaction::interactive::configure(false);
        drop(guard);
        let _ = std::fs::remove_dir_all(&territory);
        assert_eq!(
            resolved.unwrap(),
            None,
            "non-interactive resolution must fall back to daemon auto-generation"
        );
    }

    #[test]
    fn rejects_a_short_flare_psk_from_the_file() {
        use std::os::unix::fs::PermissionsExt;

        let territory =
            std::env::temp_dir().join(format!("lkit-self-flare-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&territory);
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        let psk_file = territory.join("psk");
        std::fs::write(&psk_file, b"short\n").unwrap();
        std::fs::set_permissions(&psk_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let runtime = test_runtime();
        let args = InstallSelfArgs {
            flare_psk_file: Some(psk_file),
            #[cfg(feature = "test-support")]
            test_runtime: None,
        };
        assert!(matches!(
            resolve_flare_psk(&args, &runtime),
            Err(InstallError::ParameterUsage(_))
        ));
        drop(guard);
        let _ = std::fs::remove_dir_all(&territory);
    }

    #[test]
    fn write_flare_psk_preserves_existing_fields() {
        let territory =
            std::env::temp_dir().join(format!("lkit-self-flare-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&territory);
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        crate::deployment::config::save_flare(&crate::deployment::config::FlareSection {
            psk: Some("old-secret".into()),
            devices: Some("eth0".into()),
            ..crate::deployment::config::default_flare_section()
        })
        .unwrap();
        write_flare_psk("a-new-operator-secret").unwrap();
        let section = crate::deployment::config::load_flare().unwrap();
        assert_eq!(section.psk.as_deref(), Some("a-new-operator-secret"));
        assert_eq!(
            section.devices.as_deref(),
            Some("eth0"),
            "existing flare fields must be preserved"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&territory);
    }

    #[test]
    fn rejects_unknown_subcommands() {
        assert!(parse(&["self", "status"]).is_err());
        assert!(parse(&["self"]).is_err());
    }

    #[test]
    fn parses_upgrade_versions() {
        assert_eq!(
            parse_upgrade_version("0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            parse_upgrade_version("v0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            parse_upgrade_version("v0.2.0-rc.1").unwrap(),
            Version::parse("0.2.0-rc.1").unwrap()
        );
        for value in ["0.7.0-rc1", "v0.7.0-rc1", "v0.7.0-rc.1"] {
            assert_eq!(
                parse_upgrade_version(value).unwrap(),
                Version::parse(value.trim_start_matches('v')).unwrap()
            );
        }
        for invalid in [
            "latest",
            "",
            "0.19",
            "release-0.19.2",
            "v0.2.0-rc",
            "v0.7.0-rc1extra",
        ] {
            assert!(parse_upgrade_version(invalid).is_err(), "{invalid}");
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn parses_test_release_roots_for_upgrade() {
        let parsed = parse(&[
            "self",
            "upgrade",
            "--test-release-api-root",
            "http://127.0.0.1:3000/api/",
            "--test-release-download-root",
            "http://127.0.0.1:3001/downloads/",
        ])
        .unwrap();
        match parsed.action {
            SelfAction::Upgrade(args) => {
                assert_eq!(
                    args.test_release_api_root.as_deref(),
                    Some("http://127.0.0.1:3000/api/")
                );
                assert_eq!(
                    args.test_release_download_root.as_deref(),
                    Some("http://127.0.0.1:3001/downloads/")
                );
            }
            _ => panic!("expected upgrade"),
        }
    }

    #[test]
    fn parses_release_tags() {
        assert_eq!(
            parse_release_tag("v0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            parse_release_tag("0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            parse_release_tag("v0.2.0-rc.1").unwrap(),
            Version::parse("0.2.0-rc.1").unwrap()
        );
        assert!(parse_release_tag("latest").is_none());
        assert!(parse_release_tag("0.19").is_none());
    }

    #[test]
    fn verifies_version_output() {
        let ok = std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: b"lkit 0.2.0\n".to_vec(),
            stderr: Vec::new(),
        };
        assert!(verify_version_output(&ok).is_ok());

        let wrong_prefix = std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: b"not lkit 0.2.0\n".to_vec(),
            stderr: Vec::new(),
        };
        assert!(verify_version_output(&wrong_prefix).is_err());
    }

    #[test]
    fn makes_the_staged_binary_executable_before_self_check() {
        let dir = std::env::temp_dir().join(format!(
            "lkit-self-test-executable-staged-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(".lkit.tmp");
        std::fs::write(&staged, b"#!/bin/sh\nprintf 'lkit 0.2.0\\n'\n").unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644)).unwrap();

        set_staged_binary_executable(&staged).unwrap();
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(&staged).unwrap(),
            b"#!/bin/sh\nprintf 'lkit 0.2.0\\n'\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installs_staged_binary_atomically() {
        let dir =
            std::env::temp_dir().join(format!("lkit-self-test-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(".lkit.tmp");
        std::fs::write(&staged, b"binary").unwrap();
        let target = dir.join("lkit");
        install_staged_binary(&staged, &target).unwrap();
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"binary");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, "installed binary must be executable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_files_when_staged_binary_cannot_replace_target() {
        let dir = std::env::temp_dir().join(format!(
            "lkit-self-test-replace-failure-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(".lkit.tmp");
        let target = dir.join("lkit");
        std::fs::write(&staged, b"binary").unwrap();
        std::fs::create_dir(&target).unwrap();

        assert!(install_staged_binary(&staged, &target).is_err());
        assert!(
            staged.exists(),
            "failed replacement must not discard staging"
        );
        assert!(
            target.is_dir(),
            "failed replacement must preserve the target"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_selects_static_assets_for_all_supported_architectures() {
        for key in ["x86_64", "aarch64", "riscv64", "loongarch64"] {
            assert_eq!(
                upgrade_asset_name(Architecture::from_key(key).unwrap()),
                format!("lkit-{key}")
            );
        }
    }

    #[test]
    fn extracts_exactly_one_manifest_checksum() {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let body = format!("{digest}  lkit-x86_64\n{digest} *lkit-aarch64\n");
        assert_eq!(
            manifest_checksum(body.as_bytes(), "lkit-x86_64").as_deref(),
            Some(digest)
        );
        assert!(manifest_checksum(body.as_bytes(), "lkit-aarch64").is_some());
        assert!(manifest_checksum(body.as_bytes(), "missing").is_none());

        let duplicate = format!("{digest}  lkit-x86_64\n{digest} *lkit-x86_64\n");
        assert!(manifest_checksum(duplicate.as_bytes(), "lkit-x86_64").is_none());
    }

    #[test]
    fn rejects_malformed_manifest_lines() {
        let upper =
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF  lkit-x86_64\n";
        assert!(manifest_checksum(upper.as_bytes(), "lkit-x86_64").is_none());
        let no_separator =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/lkit-x86_64\n";
        assert!(manifest_checksum(no_separator.as_bytes(), "lkit-x86_64").is_none());
        let path = format!(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  {}\n",
            "sub/dir/lkit-x86_64"
        );
        assert!(manifest_checksum(path.as_bytes(), "lkit-x86_64").is_none());
    }
}
