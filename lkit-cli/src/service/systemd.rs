use std::any::Any;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) use super::manager::{
    Availability, ManagedService, RegistrationKind, ServiceBefore, ServiceManager,
    ServiceManagerKind, SystemRegistration,
};
use super::plan::InstallError;
use super::transaction::HostServiceBefore;

#[path = "systemd_boot.rs"]
mod boot;
#[path = "systemd_enablement.rs"]
mod enablement;

#[cfg(test)]
#[path = "systemd_test_fixture.rs"]
pub(crate) mod workflow_fixture;

pub(crate) const UNIT_NAME: &str = "landscape-router.service";
pub(crate) const LKIT_DAEMON_UNIT_NAME: &str = "lkit.service";
pub(crate) const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Systemd {
    pub systemctl: PathBuf,
    pub system_unit_dir: PathBuf,
    pub run_systemd_dir: PathBuf,
    pub pid1_is_systemd: bool,
    pub resolv_conf: PathBuf,
}

impl Systemd {
    pub(crate) fn host() -> Self {
        Self {
            systemctl: PathBuf::from("/bin/systemctl"),
            system_unit_dir: PathBuf::from(SYSTEM_UNIT_DIR),
            run_systemd_dir: PathBuf::from("/run/systemd/system"),
            pid1_is_systemd: pid1_is_systemd(),
            resolv_conf: PathBuf::from(super::resolv::RESOLV_CONF),
        }
    }
}

impl ServiceManager for Systemd {
    fn kind(&self) -> ServiceManagerKind {
        ServiceManagerKind::Systemd
    }

    fn probe(&self) -> Availability {
        probe(self, &self.run_systemd_dir, self.pid1_is_systemd)
    }

    fn service_name(&self, service: ManagedService) -> &str {
        match service {
            ManagedService::LandscapeRouter => UNIT_NAME,
            ManagedService::LkitDaemon => LKIT_DAEMON_UNIT_NAME,
        }
    }

    fn render_definition(
        &self,
        service: ManagedService,
        canonical_root: &Path,
    ) -> Result<String, InstallError> {
        match service {
            ManagedService::LandscapeRouter => Ok(render_unit(canonical_root)),
            ManagedService::LkitDaemon => Ok(render_lkit_daemon_unit(canonical_root)),
        }
    }

    fn validate_definition(
        &self,
        service: ManagedService,
        content: &str,
        canonical_root: &Path,
    ) -> Result<(), InstallError> {
        match service {
            ManagedService::LandscapeRouter => validate_unit(content, canonical_root),
            ManagedService::LkitDaemon => validate_lkit_daemon_unit(content, canonical_root),
        }
    }

    fn query_registration(
        &self,
        service: ManagedService,
    ) -> Result<SystemRegistration, InstallError> {
        query_registration_at(self, self.service_name(service))
    }

    fn router_startup_protected(&self, origin: &Path) -> Result<bool, InstallError> {
        if !boot::registered_startup_check(self, origin)?
            || unit_property(self, UNIT_NAME, "NeedDaemonReload")? != "no"
        {
            return Ok(false);
        }
        // cat includes the actual registered fragment and drop-ins in order.
        // A later empty ExecStartPre cancels the managed check.
        let (_, effective) = run_systemctl(self, &["cat", "--no-pager", UNIT_NAME], None)?;
        Ok(super::manager::has_startup_check(self.kind(), &effective))
    }

    fn register(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError> {
        register_at(self, self.service_name(service), origin)
    }

    fn unregister(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError> {
        unregister_at(self, self.service_name(service), origin)
    }

    fn is_enabled(&self, service: ManagedService) -> Result<bool, InstallError> {
        is_enabled_at(self, self.service_name(service))
    }

    fn capture_enablement(
        &self,
        service: ManagedService,
    ) -> Result<super::manager::Enablement, InstallError> {
        let unit = self.service_name(service);
        let origin = match query_registration_at(self, unit)? {
            SystemRegistration::Symlink { target } => Some(target),
            SystemRegistration::Missing => None,
            SystemRegistration::Conflict { .. } => {
                return Err(systemd_error(
                    "cannot capture foreign service enablement".into(),
                ));
            }
        };
        let captured = enablement::capture(
            self,
            unit,
            origin.as_deref(),
            &crate::network::takeover::current_boot_id()?,
        )?;
        if captured.enabled != is_enabled_at(self, unit)? {
            return Err(systemd_error(
                "service enablement does not match its owned startup links".into(),
            ));
        }
        Ok(captured)
    }

    fn restore_enablement(
        &self,
        service: ManagedService,
        origin: &Path,
        before: &super::manager::Enablement,
    ) -> Result<(), InstallError> {
        restore_enablement_at(self, self.service_name(service), origin, before)
    }

    fn enable(&self, service: ManagedService) -> Result<(), InstallError> {
        enable_at(self, self.service_name(service))
    }

    fn disable(&self, service: ManagedService) -> Result<(), InstallError> {
        disable_at(self, self.service_name(service))
    }

    fn is_active(&self, service: ManagedService) -> Result<bool, InstallError> {
        is_active_at(self, self.service_name(service))
    }

    fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
        active_state_at(self, self.service_name(service))
    }

    fn start(&self, service: ManagedService) -> Result<(), InstallError> {
        start_at(self, self.service_name(service))
    }

    fn stop(&self, service: ManagedService) -> Result<(), InstallError> {
        stop_at(self, self.service_name(service))
    }

    fn restart(&self, service: ManagedService) -> Result<(), InstallError> {
        unit_command(self, "restart", self.service_name(service))
    }

    fn refresh(&self) -> Result<(), InstallError> {
        daemon_reload(self)
    }

    fn refresh_definition(
        &self,
        service: ManagedService,
        origin: &Path,
    ) -> Result<(), InstallError> {
        if service == ManagedService::LandscapeRouter {
            boot::publish(self, origin, false)?;
        }
        daemon_reload(self)
    }

    fn definition_needs_refresh(
        &self,
        service: ManagedService,
        origin: &Path,
    ) -> Result<bool, InstallError> {
        if service == ManagedService::LandscapeRouter {
            boot::needs_refresh(self, origin)
        } else {
            Ok(false)
        }
    }

    fn main_pid(&self, service: ManagedService) -> Result<u32, InstallError> {
        main_pid_at(self, self.service_name(service))
    }

    #[cfg(test)]
    fn executable_sha256(&self, pid: u32) -> Result<String, InstallError> {
        workflow_fixture::executable_sha256(self, pid)
    }

    fn has_live_router_process(&self, canonical_root: &Path) -> Result<bool, InstallError> {
        super::process::has_live_router_process(canonical_root)
    }

    fn restore_registration(
        &self,
        service: ManagedService,
        before: &ServiceBefore,
        origin: &Path,
    ) -> Result<(), InstallError> {
        restore_registration_at(self, self.service_name(service), before, origin)
    }

    fn resolv_conf(&self) -> &Path {
        &self.resolv_conf
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 从 trait 对象向下转型到 systemd 后端。只用于显式要求 systemd 的操作
/// (network takeover、旧部署迁移),调用方必须先通过 probe 保证可用。
pub(crate) fn downcast(manager: &dyn ServiceManager) -> Result<&Systemd, InstallError> {
    manager
        .as_any()
        .downcast_ref::<Systemd>()
        .ok_or_else(|| systemd_error("operation requires the systemd service manager".into()))
}

/// 可用性判断。`run_systemd_dir` 注入用于测试;默认 `/run/systemd/system`。
pub(crate) fn probe(
    systemd: &Systemd,
    run_systemd_dir: &Path,
    pid1_is_systemd: bool,
) -> Availability {
    if !pid1_is_systemd {
        return Availability::NotDetected;
    }
    if !run_systemd_dir.is_dir() {
        return Availability::NotDetected;
    }
    if !systemd.systemctl.is_file() {
        return Availability::Unavailable(
            "the systemctl binary is missing on a host running systemd".into(),
        );
    }
    if !is_executable(&systemd.systemctl) {
        return Availability::Unavailable(
            "the systemctl binary is not executable on a host running systemd".into(),
        );
    }
    match run_systemctl(systemd, &["show", "--property=Version"], None) {
        Ok((_, output)) => {
            let version = output
                .lines()
                .find_map(|line| line.strip_prefix("Version="))
                .unwrap_or_default()
                .to_string();
            Availability::Available { version }
        }
        Err(_) => Availability::Unavailable(
            "systemctl show --property=Version cannot connect to the systemd manager".into(),
        ),
    }
}

pub(crate) fn pid1_is_systemd() -> bool {
    std::fs::read_link("/proc/1/exe")
        .ok()
        .map(|path| path.file_name().is_some_and(|name| name == "systemd"))
        .unwrap_or(false)
}

/// 渲染受管 Landscape unit 原件内容。`ExecStart` 使用真实绝对路径。
pub(crate) fn render_unit(canonical_root: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Landscape Router\n\
         After=network-online.target lkit.service\n\
         Wants=network-online.target lkit.service\n\
         {1}\n\
         \n\
         [Service]\n\
         ExecStartPre=/usr/local/bin/lkit network startup-check\n\
         ExecStart={0}/current/landscape-webserver --config-dir {0}/data --web {0}/current/static\n\
         User=root\n\
         Restart=always\n\
         LimitMEMLOCK=infinity\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        canonical_root.display(),
        boot::mount_requirement(canonical_root)
    )
}

/// 渲染 lkit 常驻服务 unit 原件内容。二进制为全局 `/usr/local/bin/lkit`
/// (fixture 世界经 `LKIT_GLOBAL_DIR` 重映射),unit 原件位于
/// `/usr/local/lib/lkit/lkit.service`,不复制到任何安装根;`canonical_root`
/// 参数携带该二进制路径,与 `self install` 校验的是同一个路径。
pub(crate) fn render_lkit_daemon_unit(binary: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Lkit daemon\n\
         After=local-fs.target\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         ExecStart={} daemon --supervise\n\
         User=root\n\
         Restart=always\n\
         RestartSec=10\n\
         TimeoutStopSec=infinity\n\
         KillMode=process\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        binary.display()
    )
}

/// 解析 unit 内容。返回按 section 分组的 `(key, value)` 列表。
/// 无法解析(非注释、非 section、非空且不含 `=` 的行)时返回错误。
fn parse_unit(content: &str) -> Result<Vec<(String, String)>, InstallError> {
    let mut entries = Vec::new();
    for (index, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(systemd_error(format!(
                "unit line {} is not parseable: {raw_line:?}",
                index + 1
            )));
        };
        entries.push((key.trim().to_string(), value.trim().to_string()));
    }
    Ok(entries)
}

/// 校验 unit 原件是否满足受管安全不变量:
/// - 可解析;
/// - `ExecStart` 恰好指向本安装根目录的受管命令;
/// - `User=root`、`Restart=always`、`WantedBy=multi-user.target`;
/// - Landscape 额外要求 `LimitMEMLOCK=infinity`;
/// - daemon 额外要求 `KillMode=process`(停服时只向主进程发信号,daemon
///   能完成进行中的委托请求,不会通过 cgroup 信号杀死执行子进程);
/// - 不包含明显的凭据内容。
pub(crate) fn validate_unit(content: &str, canonical_root: &Path) -> Result<(), InstallError> {
    let expected = format!(
        "{0}/current/landscape-webserver --config-dir {0}/data --web {0}/current/static",
        canonical_root.display()
    );
    validate_definition(content, expected, true, false)
}

fn validate_lkit_daemon_unit(content: &str, binary: &Path) -> Result<(), InstallError> {
    let expected = format!("{} daemon --supervise", binary.display());
    validate_definition(content, expected, false, true)
}

fn validate_definition(
    content: &str,
    expected_exec: String,
    require_memlock: bool,
    require_kill_mode_process: bool,
) -> Result<(), InstallError> {
    let entries = parse_unit(content)?;
    let mut exec_start: Option<&str> = None;
    let mut user: Option<&str> = None;
    let mut restart: Option<&str> = None;
    let mut memlock: Option<&str> = None;
    let mut wanted_by: Option<&str> = None;
    let mut kill_mode: Option<&str> = None;
    for (key, value) in &entries {
        match key.as_str() {
            "ExecStart" => exec_start = Some(value),
            "User" => user = Some(value),
            "Restart" => restart = Some(value),
            "LimitMEMLOCK" => memlock = Some(value),
            "WantedBy" => wanted_by = Some(value),
            "KillMode" => kill_mode = Some(value),
            _ => {}
        }
        let lower = value.to_ascii_lowercase();
        if lower.contains("admin_pass")
            || lower.contains("admin_password")
            || lower.contains("landscape_admin")
            || lower.contains("landscape_password")
            || lower.contains("bearer ")
        {
            return Err(systemd_error(
                "unit must not contain credential material".into(),
            ));
        }
    }
    if exec_start != Some(expected_exec.as_str()) {
        return Err(systemd_error(
            "unit ExecStart must be the managed command for this install root".into(),
        ));
    }
    if user != Some("root") {
        return Err(systemd_error("unit User must be root".into()));
    }
    if restart != Some("always") {
        return Err(systemd_error("unit Restart must be always".into()));
    }
    if require_memlock && memlock != Some("infinity") {
        return Err(systemd_error("unit LimitMEMLOCK must be infinity".into()));
    }
    if require_kill_mode_process && kill_mode != Some("process") {
        return Err(systemd_error("unit KillMode must be process".into()));
    }
    if wanted_by != Some("multi-user.target") {
        return Err(systemd_error(
            "unit WantedBy must be multi-user.target".into(),
        ));
    }
    Ok(())
}

fn query_registration_at(
    systemd: &Systemd,
    unit: &str,
) -> Result<SystemRegistration, InstallError> {
    let path = systemd.system_unit_dir.join(unit);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(SystemRegistration::Missing)
        }
        Err(error) => Err(InstallError::Io(error)),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                let mut target = std::fs::read_link(&path).map_err(InstallError::Io)?;
                if unit == UNIT_NAME {
                    target = boot::logical_target(systemd, target)?;
                }
                Ok(SystemRegistration::Symlink { target })
            } else {
                Ok(SystemRegistration::Conflict {
                    file_type: format!("{:?}", metadata.file_type()),
                })
            }
        }
    }
}

/// 创建系统注册链接(指向受管原件),使用临时链接加原子 rename。
/// 已存在相同目标链接时视为已注册;其他内容属于所有权冲突。
fn register_at(systemd: &Systemd, unit: &str, unit_origin: &Path) -> Result<(), InstallError> {
    if unit == UNIT_NAME {
        boot::publish(systemd, unit_origin, true)?;
        return daemon_reload(systemd);
    }
    let unit_origin = unit_origin.canonicalize().map_err(InstallError::Io)?;
    let path = systemd.system_unit_dir.join(unit);
    match query_registration_at(systemd, unit)? {
        SystemRegistration::Symlink { target } if target == unit_origin => {
            daemon_reload(systemd)?;
            return Ok(());
        }
        SystemRegistration::Missing => {}
        _ => {
            return Err(systemd_error(format!(
                "{} is an ownership conflict; refusing to overwrite",
                path.display()
            )));
        }
    }
    let tmp = systemd.system_unit_dir.join(format!(".{unit}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    symlink(&unit_origin, &tmp).map_err(InstallError::Io)?;
    std::fs::rename(&tmp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        InstallError::Io(error)
    })?;
    daemon_reload(systemd)
}

/// 移除系统注册链接(仅当它指向受管原件),并执行 daemon-reload。
fn unregister_at(systemd: &Systemd, unit: &str, unit_origin: &Path) -> Result<(), InstallError> {
    if unit == UNIT_NAME {
        boot::unregister(systemd, unit_origin)?;
        return daemon_reload(systemd);
    }
    // 受管原件尚未写入(如切换期取消的回滚)时无法 canonicalize,回退原值:
    // 不存在原件也不可能存在指向它的注册链接,比较自然不匹配。
    let unit_origin = unit_origin
        .canonicalize()
        .unwrap_or_else(|_| unit_origin.to_path_buf());
    let path = systemd.system_unit_dir.join(unit);
    match query_registration_at(systemd, unit)? {
        SystemRegistration::Symlink { target } if target == unit_origin => {
            std::fs::remove_file(&path).map_err(InstallError::Io)?;
        }
        SystemRegistration::Missing => return Ok(()),
        _ => {
            return Err(systemd_error(format!(
                "{} is an ownership conflict; refusing to remove",
                path.display()
            )));
        }
    }
    daemon_reload(systemd)
}

fn is_enabled_at(systemd: &Systemd, unit: &str) -> Result<bool, InstallError> {
    let output = systemctl_output(systemd, &["is-enabled", unit])?;
    let state = String::from_utf8_lossy(&output.stdout);
    parse_enabled_state(state.trim())
        .ok_or_else(|| query_error(systemd, &["is-enabled", unit], &output, state.trim()))
}

fn parse_enabled_state(state: &str) -> Option<bool> {
    match state.trim() {
        "enabled" | "enabled-runtime" => Some(true),
        "disabled" | "static" | "indirect" | "masked" | "masked-runtime" | "generated"
        | "transient" | "not-found" | "linked" | "linked-runtime" | "alias" => Some(false),
        // systemd 252 对缺失 unit 将错误写入 stderr 且以非零退出,
        // stdout 为空;管理器可达性由 probe 保证,这里表示未启用。
        "" => Some(false),
        _ => None,
    }
}

fn is_active_at(systemd: &Systemd, unit: &str) -> Result<bool, InstallError> {
    let output = systemctl_output(systemd, &["is-active", unit])?;
    let state = String::from_utf8_lossy(&output.stdout);
    match state.trim() {
        "active" | "reloading" => Ok(true),
        "inactive" | "failed" | "activating" | "deactivating" | "maintenance" | "unknown" => {
            Ok(false)
        }
        value => Err(query_error(systemd, &["is-active", unit], &output, value)),
    }
}

/// 查询 unit 的 ActiveState(`active`/`inactive`/`activating`/`failed`)。
fn active_state_at(systemd: &Systemd, unit: &str) -> Result<String, InstallError> {
    let (_, output) = run_systemctl(
        systemd,
        &["show", "--property=ActiveState", "--value", unit],
        None,
    )?;
    Ok(output.trim().to_string())
}

/// 查询 unit 的 MainPID(未运行时为 0)。
fn main_pid_at(systemd: &Systemd, unit: &str) -> Result<u32, InstallError> {
    let (_, output) = run_systemctl(
        systemd,
        &["show", "--property=MainPID", "--value", unit],
        None,
    )?;
    output
        .trim()
        .parse::<u32>()
        .map_err(|_| systemd_error(format!("invalid MainPID output {:?}", output.trim())))
}

fn enable_at(systemd: &Systemd, unit: &str) -> Result<(), InstallError> {
    run_systemctl(systemd, &["enable", unit], None).map(|_| ())
}

fn disable_at(systemd: &Systemd, unit: &str) -> Result<(), InstallError> {
    run_systemctl(systemd, &["disable", unit], None).map(|_| ())
}

fn start_at(systemd: &Systemd, unit: &str) -> Result<(), InstallError> {
    run_systemctl(systemd, &["start", unit], None).map(|_| ())
}

fn stop_at(systemd: &Systemd, unit: &str) -> Result<(), InstallError> {
    run_systemctl(systemd, &["stop", unit], None).map(|_| ())
}

pub(crate) fn daemon_reload(systemd: &Systemd) -> Result<(), InstallError> {
    run_systemctl(systemd, &["daemon-reload"], None).map(|_| ())
}

/// Confirm whether a host systemd unit is loaded and currently `active`.
/// Fails closed with `Err` on unexpected `systemctl` errors or output.
pub(crate) fn is_host_unit_active(systemd: &Systemd, unit: &str) -> Result<bool, InstallError> {
    validate_unit_name(unit)?;
    let load = unit_property(systemd, unit, "LoadState")?;
    let installed = !matches!(load.as_str(), "not-found" | "error" | "");
    if !installed {
        return Ok(false);
    }
    let output = systemctl_output(systemd, &["is-active", unit])?;
    let state = String::from_utf8_lossy(&output.stdout);
    match state.trim() {
        "active" => Ok(true),
        "inactive" | "failed" | "activating" | "deactivating" | "reloading" | "maintenance"
        | "unknown" => Ok(false),
        value => Err(query_error(systemd, &["is-active", unit], &output, value)),
    }
}

pub(crate) fn inspect_host_service(
    systemd: &Systemd,
    unit: &str,
) -> Result<HostServiceBefore, InstallError> {
    validate_unit_name(unit)?;
    let load = unit_property(systemd, unit, "LoadState")?;
    let installed = !matches!(load.as_str(), "not-found" | "error" | "");
    let active = installed && unit_query(systemd, "is-active", unit)? == "active";
    let enable_state = if installed {
        unit_query(systemd, "is-enabled", unit)?
    } else {
        "not-found".into()
    };
    Ok(HostServiceBefore {
        unit: unit.to_string(),
        installed,
        active,
        enable_state,
    })
}

pub(crate) fn restore_host_service(
    systemd: &Systemd,
    before: &HostServiceBefore,
) -> Result<(), InstallError> {
    if !before.installed {
        return Ok(());
    }
    unit_command(systemd, "unmask", &before.unit)?;
    match before.enable_state.as_str() {
        "enabled" | "linked" | "alias" => unit_command(systemd, "enable", &before.unit)?,
        "enabled-runtime" | "linked-runtime" => {
            run_systemctl(systemd, &["enable", "--runtime", &before.unit], None)?;
        }
        "masked" => unit_command(systemd, "mask", &before.unit)?,
        "masked-runtime" => {
            run_systemctl(systemd, &["mask", "--runtime", &before.unit], None)?;
        }
        _ => {}
    }
    if before.active {
        unit_command(systemd, "start", &before.unit)?;
    } else {
        unit_command(systemd, "stop", &before.unit)?;
    }
    Ok(())
}

pub(crate) fn unit_command(systemd: &Systemd, verb: &str, unit: &str) -> Result<(), InstallError> {
    validate_unit_name(unit)?;
    run_systemctl(systemd, &[verb, unit], None).map(|_| ())
}

pub(crate) fn unit_query(
    systemd: &Systemd,
    verb: &str,
    unit: &str,
) -> Result<String, InstallError> {
    validate_unit_name(unit)?;
    let output = systemctl_output(systemd, &[verb, unit])?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !value.is_empty() {
        Ok(value)
    } else if output.status.success() {
        Ok("active".into())
    } else {
        Ok(if verb == "is-enabled" {
            "not-found".into()
        } else {
            "inactive".into()
        })
    }
}

pub(crate) fn unit_property(
    systemd: &Systemd,
    unit: &str,
    property: &str,
) -> Result<String, InstallError> {
    validate_unit_name(unit)?;
    if property.is_empty() || !property.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(systemd_error("invalid systemd property name".into()));
    }
    let argument = format!("--property={property}");
    let (_, output) = run_systemctl(systemd, &["show", &argument, "--value", unit], None)?;
    Ok(output.trim().to_string())
}

pub(super) fn validate_unit_name(unit: &str) -> Result<(), InstallError> {
    let invalid = || systemd_error(format!("invalid systemd unit name {unit:?}"));
    if unit.is_empty() || unit.len() > 255 {
        return Err(invalid());
    }
    let mut bytes = unit.bytes();
    while let Some(byte) = bytes.next() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-' | b'.' | b'@') {
            continue;
        }
        if byte == b'\\'
            && bytes.next() == Some(b'x')
            && bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
            && bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        return Err(invalid());
    }
    Ok(())
}

/// 从 ExecStart 值中提取 config 目录,支持长形式 `--config-dir <path>`、
/// `--config-dir=<path>` 与短形式 `-c <path>`(真实手工部署的 unit 常用
/// clap 短形式),`<path>` 按 systemd 双引号/反斜杠规则解析。
fn exec_config_dir(exec_start: &str) -> Option<PathBuf> {
    let tokens = exec_tokens(exec_start);
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == "--config-dir" || tokens[index] == "-c" {
            if let Some(path) = tokens.get(index + 1) {
                return Some(PathBuf::from(path));
            }
        } else if let Some(path) = tokens[index].strip_prefix("--config-dir=")
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
        index += 1;
    }
    None
}

/// 宽容的 systemd ExecStart 分词:支持双引号字符串与反斜杠转义,
/// 其余空白作为分隔符。不实现完整的 systemd 引号规则,只用于定位参数。
fn exec_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_token = true;
                while let Some(inner) = chars.next() {
                    match inner {
                        '\\' => {
                            if let Some(next) = chars.next() {
                                current.push(next);
                            }
                        }
                        '"' => break,
                        other => current.push(other),
                    }
                }
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            other if other.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// 在系统 unit 目录中查找 ExecStart 携带 `--config-dir <dir>` 的 service unit。
/// 用于发现指向旧手工部署 config 目录的旧 Landscape unit。
pub(crate) fn find_units_serving_config_dir(
    systemd: &Systemd,
    config_dir: &Path,
) -> Result<Vec<String>, InstallError> {
    let mut dirs = vec![systemd.system_unit_dir.clone()];
    for dir in [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
    ] {
        let path = PathBuf::from(dir);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    find_units_serving_config_dir_in(&dirs, config_dir)
}

pub(crate) fn find_units_serving_config_dir_in(
    dirs: &[PathBuf],
    config_dir: &Path,
) -> Result<Vec<String>, InstallError> {
    let config_dir = config_dir.canonicalize().map_err(InstallError::Io)?;
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".service") {
                continue;
            }
            let entry_path = entry.path();
            let Ok(link_meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if link_meta.is_dir() {
                continue;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            if !std::fs::metadata(&entry_path).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&entry_path) else {
                continue;
            };
            let Ok(entries) = parse_unit(&content) else {
                continue;
            };
            let Some(exec_start) = entries
                .iter()
                .find(|(key, _)| key == "ExecStart")
                .map(|(_, value)| value)
            else {
                continue;
            };
            let Some(served) = exec_config_dir(exec_start) else {
                continue;
            };
            let served = served.canonicalize().unwrap_or(served);
            if served == config_dir {
                found.push(name);
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// 查询 unit 原件的绝对路径(`systemctl show --property=FragmentPath`)。
pub(crate) fn fragment_path(systemd: &Systemd, unit: &str) -> Result<String, InstallError> {
    let value = unit_property(systemd, unit, "FragmentPath")?;
    if value.is_empty() {
        return Err(systemd_error(format!(
            "unit {unit} reports an empty FragmentPath"
        )));
    }
    Ok(value)
}

/// 从 `/proc/<pid>/cgroup` 内容提取进程所属的 systemd unit 名。
/// cgroup v2 形如 `0::/system.slice/landscape-router.service`;
/// cgroup v1 形如 `1:name=systemd:/system.slice/landscape-router.service`。
/// 进程不属于任何 `.service`(如容器、前台进程)时返回 None。
pub(crate) fn cgroup_unit_name(content: &str) -> Option<String> {
    let path = content.trim().rsplit_once(':')?.1;
    let name = Path::new(path).file_name()?.to_str()?.to_string();
    name.ends_with(".service").then_some(name)
}

/// 读取进程 cgroup 并提取所属 unit 名。
pub(crate) fn unit_from_cgroup(pid: u32) -> Option<String> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    cgroup_unit_name(&content)
}

/// 恢复注册链接与 enabled/active 状态,并执行 daemon-reload。
/// 期望状态为「不存在」的恢复(未注册/未启用/未运行)采用宽容路径,
/// 已经处于期望状态时不视为失败;期望状态为「存在」的恢复失败则报错。
fn restore_registration_at(
    systemd: &Systemd,
    unit: &str,
    before: &ServiceBefore,
    unit_origin: &Path,
) -> Result<(), InstallError> {
    before.validate()?;
    match &before.registration.kind {
        RegistrationKind::Missing => unregister_at(systemd, unit, unit_origin)?,
        RegistrationKind::Symlink if unit == UNIT_NAME => {
            let target = before.registration.target.as_deref().ok_or_else(|| {
                systemd_error("symlink registration is missing its target".into())
            })?;
            boot::publish(systemd, Path::new(target), true)?;
        }
        RegistrationKind::Symlink => {
            // 受管原件尚未写入时(切换期取消的回滚)无法 canonicalize,回退原值。
            let unit_origin = unit_origin
                .canonicalize()
                .unwrap_or_else(|_| unit_origin.to_path_buf());
            if matches!(
                query_registration_at(systemd, unit)?,
                SystemRegistration::Symlink { target }
                    if target == unit_origin
            ) {
                std::fs::remove_file(systemd.system_unit_dir.join(unit))
                    .map_err(InstallError::Io)?;
            }
            let target = before.registration.target.as_deref().ok_or_else(|| {
                systemd_error("symlink registration is missing its target".into())
            })?;
            restore_registration_link_at(systemd, unit, Path::new(target))?;
        }
    }
    restore_enablement_at(systemd, unit, unit_origin, &before.enablement())?;
    // systemctl disable may also remove the primary linked-unit registration.
    // Preserve a registered-but-disabled snapshot without creating memberships.
    if unit == UNIT_NAME && before.registration.kind == RegistrationKind::Symlink {
        let target =
            before.registration.target.as_deref().ok_or_else(|| {
                systemd_error("symlink registration is missing its target".into())
            })?;
        boot::publish(systemd, Path::new(target), true)?;
    }
    daemon_reload(systemd)
}

fn restore_enablement_at(
    systemd: &Systemd,
    unit: &str,
    origin: &Path,
    before: &super::manager::Enablement,
) -> Result<(), InstallError> {
    before.validate()?;
    if let Some(links) = &before.systemd_links {
        enablement::restore(
            systemd,
            unit,
            origin,
            links,
            &crate::network::takeover::current_boot_id()?,
        )?;
    } else if before.enabled {
        // Legacy records contain no evidence about runtime membership.
        enable_at(systemd, unit)?;
    } else if is_enabled_at(systemd, unit)? {
        let registered = matches!(query_registration_at(systemd, unit)?, SystemRegistration::Symlink { target } if target == origin);
        disable_at(systemd, unit)?;
        if registered {
            register_at(systemd, unit, origin)?;
        }
    }
    daemon_reload(systemd)
}

/// 创建指向任意目标的注册链接(原子替换),所有权冲突时拒绝。
fn restore_registration_link_at(
    systemd: &Systemd,
    unit: &str,
    target: &Path,
) -> Result<(), InstallError> {
    let target = target.canonicalize().map_err(InstallError::Io)?;
    let path = systemd.system_unit_dir.join(unit);
    match query_registration_at(systemd, unit)? {
        SystemRegistration::Symlink { target: existing } if existing == target => return Ok(()),
        SystemRegistration::Missing => {}
        _ => {
            return Err(systemd_error(format!(
                "{} is an ownership conflict; refusing to overwrite",
                path.display()
            )));
        }
    }
    let tmp = systemd.system_unit_dir.join(format!(".{unit}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    symlink(&target, &tmp).map_err(InstallError::Io)?;
    std::fs::rename(&tmp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        InstallError::Io(error)
    })
}

pub(super) fn run_systemctl(
    systemd: &Systemd,
    args: &[&str],
    _env: Option<&[(&str, &str)]>,
) -> Result<(std::process::ExitStatus, String), InstallError> {
    let output = systemctl_output(systemd, args)?;
    if output.status.success() {
        #[cfg(test)]
        if matches!(args, ["start" | "restart", UNIT_NAME]) {
            workflow_fixture::record_start(systemd)?;
        }
        Ok((
            output.status,
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(systemd_error(format!(
            "{} {} failed with status {:?}: {}",
            systemd.systemctl.display(),
            args.join(" "),
            output.status.code(),
            stderr.trim()
        )))
    }
}

fn systemctl_output(
    systemd: &Systemd,
    args: &[&str],
) -> Result<std::process::Output, InstallError> {
    Command::new(&systemd.systemctl)
        .args(args)
        .output()
        .map_err(|error| {
            systemd_error(format!(
                "failed to run {}: {error}",
                systemd.systemctl.display()
            ))
        })
}

fn query_error(
    systemd: &Systemd,
    args: &[&str],
    output: &std::process::Output,
    value: &str,
) -> InstallError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    systemd_error(format!(
        "{} {} returned unknown state {value:?} with status {:?}: {}",
        systemd.systemctl.display(),
        args.join(" "),
        output.status.code(),
        stderr.trim()
    ))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn systemd_error(reason: String) -> InstallError {
    InstallError::Systemd(reason)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lkit-systemd-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn fake_systemctl(dir: &Path, behavior: &str) -> PathBuf {
        let script = dir.join("systemctl");
        std::fs::write(&script, behavior).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn fake_systemd(dir: &Path) -> Systemd {
        Systemd {
            systemctl: dir.join("systemctl"),
            system_unit_dir: dir.join("units"),
            run_systemd_dir: dir.join("run"),
            pid1_is_systemd: true,
            resolv_conf: dir.join("resolv.conf"),
        }
    }

    #[test]
    fn probes_availability() {
        let dir = temp_dir("probe");
        let systemd = fake_systemd(&dir);
        let fake = fake_systemctl(
            &dir,
            "#!/bin/sh\ncase \"$*\" in\n  *--property=Version) echo \"Version=252.19\" ;;\n  *) exit 1 ;;\nesac\n",
        );
        std::fs::create_dir_all(dir.join("run")).unwrap();
        assert_eq!(
            probe(&systemd, &dir.join("run"), true),
            Availability::Available {
                version: "252.19".into()
            }
        );
        assert_eq!(
            probe(&systemd, &dir.join("run"), false),
            Availability::NotDetected
        );
        assert_eq!(
            probe(&systemd, &dir.join("missing"), true),
            Availability::NotDetected
        );
        std::fs::remove_file(&fake).unwrap();
        assert!(matches!(
            probe(&systemd, &dir.join("run"), true),
            Availability::Unavailable(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_and_validates_unit() {
        let root = Path::new("/srv/landscape");
        let content = render_unit(root);
        assert!(content.contains("ExecStartPre=/usr/local/bin/lkit network startup-check"));
        assert!(validate_unit(&content, root).is_ok());
        assert!(content.contains("After=network-online.target lkit.service\n"));
        assert!(content.contains("Wants=network-online.target lkit.service\n"));
        assert!(content.contains("RequiresMountsFor=\"/srv/landscape\"\n"));
        assert!(!content.contains("Requires="));
        assert!(!content.contains("BindsTo="));

        let tampered = content.replace("User=root", "User=landscape");
        assert!(validate_unit(&tampered, root).is_err());

        let other_root = content.replace("/srv/landscape", "/srv/other");
        assert!(validate_unit(&other_root, root).is_err());

        let secret = format!("{content}\nEnvironment=ADMIN_PASS=hunter2\n");
        assert!(validate_unit(&secret, root).is_err());

        assert!(validate_unit("[Unit]\nnot a key value line\n", root).is_err());
        assert!(validate_unit("", root).is_err());
    }

    #[test]
    fn renders_and_validates_lkit_daemon_unit() {
        let binary = Path::new("/usr/local/bin/lkit");
        let content = render_lkit_daemon_unit(binary);
        assert!(content.contains("ExecStart=/usr/local/bin/lkit daemon"));
        assert!(!content.contains("/srv/landscape"));
        assert!(!content.contains("landscape-router.service"));
        assert!(!content.contains("Type=notify"));
        assert!(validate_lkit_daemon_unit(&content, binary).is_ok());

        let tampered = content.replace("/usr/local/bin/lkit", "/usr/local/bin/other");
        assert!(validate_lkit_daemon_unit(&tampered, binary).is_err());

        let without_kill_mode = content.replace("KillMode=process\n", "");
        assert!(validate_lkit_daemon_unit(&without_kill_mode, binary).is_err());

        assert!(validate_unit(&content, binary).is_err());
    }

    #[test]
    fn registration_lifecycle() {
        let dir = temp_dir("reg");
        let systemd = fake_systemd(&dir);
        std::fs::create_dir_all(&systemd.system_unit_dir).unwrap();
        let origin = dir.join("service/landscape-router.service");
        std::fs::create_dir_all(origin.parent().unwrap()).unwrap();
        std::fs::write(&origin, render_unit(&dir)).unwrap();
        let fake = fake_systemctl(&dir, "#!/bin/sh\nexit 0\n");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let service = ManagedService::LandscapeRouter;

        assert_eq!(
            systemd.query_registration(service).unwrap(),
            SystemRegistration::Missing
        );
        systemd.register(service, &origin).unwrap();
        assert_eq!(
            systemd.query_registration(service).unwrap(),
            SystemRegistration::Symlink {
                target: origin.canonicalize().unwrap()
            }
        );
        systemd.register(service, &origin).unwrap();

        let conflict = dir.join("units/landscape-router.service");
        std::fs::remove_file(&conflict).unwrap();
        std::fs::write(&conflict, "plain file\n").unwrap();
        assert!(matches!(
            systemd.query_registration(service).unwrap(),
            SystemRegistration::Conflict { .. }
        ));
        assert!(systemd.register(service, &origin).is_err());
        assert!(systemd.unregister(service, &origin).is_err());

        std::fs::remove_file(&conflict).unwrap();
        systemd.register(service, &origin).unwrap();
        systemd.unregister(service, &origin).unwrap();
        assert_eq!(
            systemd.query_registration(service).unwrap(),
            SystemRegistration::Missing
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queries_and_controls_state() {
        let dir = temp_dir("state");
        let systemd = fake_systemd(&dir);
        let behavior = r#"#!/bin/sh
case "$*" in
  "is-enabled landscape-router.service") echo enabled;;
  "is-active landscape-router.service") echo active;;
  "show --property=ActiveState --value landscape-router.service") echo active;;
  *) echo "fake called: $*" >&2; exit 1;;
esac
"#;
        fake_systemctl(&dir, behavior);
        let service = ManagedService::LandscapeRouter;
        assert!(systemd.is_enabled(service).unwrap());
        assert!(systemd.is_active(service).unwrap());
        assert_eq!(systemd.active_state(service).unwrap(), "active");
        assert!(systemd.enable(service).is_err());
        assert!(systemd.stop(service).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accepts_expected_negative_query_exit_codes() {
        let dir = temp_dir("negative-state");
        let systemd = fake_systemd(&dir);
        fake_systemctl(
            &dir,
            r#"#!/bin/sh
case "$*" in
  "is-enabled landscape-router.service") echo disabled; exit 1;;
  "is-active landscape-router.service") echo inactive; exit 3;;
  *) exit 1;;
esac
"#,
        );
        let service = ManagedService::LandscapeRouter;
        assert!(!systemd.is_enabled(service).unwrap());
        assert!(!systemd.is_active(service).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_waits_for_exit() {
        let dir = temp_dir("stop");
        let systemd = fake_systemd(&dir);
        fake_systemctl(&dir, "#!/bin/sh\nexit 0\n");
        let service = ManagedService::LandscapeRouter;
        if let Err(error) = systemd.stop_and_wait(service, &(|| true)) {
            panic!("stop_and_wait failed: {error:?}");
        }
        assert!(matches!(
            systemd.stop_and_wait(service, &(|| false)),
            Err(InstallError::Systemd(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真实手工部署的 unit 常用 clap 短形式 `-c`,exec_config_dir 必须
    /// 与 `--config-dir` 同样识别,否则旧 unit 发现失败。
    #[test]
    fn exec_config_dir_accepts_short_and_long_forms() {
        assert_eq!(
            exec_config_dir(
                "/root/.landscape-router/landscape-webserver-x86_64 -c /root/.landscape-router"
            ),
            Some(PathBuf::from("/root/.landscape-router"))
        );
        assert_eq!(
            exec_config_dir(
                "/srv/landscape/current/landscape-webserver --config-dir /srv/landscape/data --web /srv/landscape/current/static"
            ),
            Some(PathBuf::from("/srv/landscape/data"))
        );
        assert_eq!(
            exec_config_dir(
                "/srv/landscape/current/landscape-webserver --config-dir=\"/srv/landscape/data\" --web /srv/landscape/current/static"
            ),
            Some(PathBuf::from("/srv/landscape/data"))
        );
        assert_eq!(
            exec_config_dir("/srv/landscape/current/landscape-webserver"),
            None
        );
    }

    /// 短形式 `-c` 的旧 unit 能被按 config 目录发现。
    #[test]
    fn finds_units_serving_config_dir_with_short_flag() {
        let dir = temp_dir("find-units");
        let systemd = fake_systemd(&dir);
        std::fs::create_dir_all(&systemd.system_unit_dir).unwrap();
        let legacy = dir.join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        let binary = legacy.join("landscape-webserver-x86_64");
        std::fs::write(
            systemd.system_unit_dir.join("legacy-landscape.service"),
            format!(
                "[Unit]\nDescription=Legacy\n\n[Service]\nExecStart={0} -c {1}\nRestart=always\nUser=root\nLimitMEMLOCK=infinity\n\n[Install]\nWantedBy=multi-user.target\n",
                binary.display(),
                legacy.display()
            ),
        )
        .unwrap();
        std::fs::write(
            systemd.system_unit_dir.join("other.service"),
            "[Unit]\n[Service]\nExecStart=/usr/bin/other\n",
        )
        .unwrap();
        let found = find_units_serving_config_dir(&systemd, &legacy).unwrap();
        assert_eq!(found, vec!["legacy-landscape.service"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 从 cgroup 内容提取进程所属 unit 名,覆盖 cgroup v1/v2 与无关 cgroup。
    #[test]
    fn extracts_unit_name_from_cgroup() {
        assert_eq!(
            cgroup_unit_name("0::/system.slice/landscape-router.service\n"),
            Some("landscape-router.service".into())
        );
        assert_eq!(
            cgroup_unit_name("1:name=systemd:/system.slice/landscape-router.service\n"),
            Some("landscape-router.service".into())
        );
        assert_eq!(cgroup_unit_name("0::/\n"), None);
        assert_eq!(cgroup_unit_name("0::/system.slice/foo.scope\n"), None);
        assert_eq!(cgroup_unit_name("not a cgroup line"), None);
    }
}
