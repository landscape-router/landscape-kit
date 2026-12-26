//! 服务管理器抽象:跨发行版 init 系统的中性契约。
//!
//! 契约只暴露 lkit 对服务的操作需求,不绑定任何具体 init 系统的概念
//! (systemd 的 unit 名、MainPID、daemon-reload、mask 等细节由各后端内部处理)。
//! 当前实现并列的 systemd、OpenRC、SysVinit 后端;主机检查识别实际运行方式,
//! 不从发行版名称或 init.d 目录单独推断后端。其他后端按实际需求接入。

use std::any::Any;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::deployment::plan::InstallError;

#[path = "manager_enablement.rs"]
mod enablement;
pub(crate) use enablement::{Enablement, SystemdStartupLinks};

/// 服务管理器后端标识。序列化在安装状态与事务文件中,
/// 新增后端时在此增加变体并处理状态 schema 演进。
///
/// lkit 明确依赖发行版自启服务:`none`(不托管运行态)不再是受支持的部署类型,
/// 安装时必须探测到可用的服务管理器,否则失败。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ServiceManagerKind {
    Systemd,
    Openrc,
    Sysvinit,
}

impl ServiceManagerKind {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Openrc => "openrc",
            Self::Sysvinit => "sysvinit",
        }
    }

    /// 当前受支持的后端集合,用于状态校验与探测顺序。
    pub(crate) fn supported() -> [Self; 3] {
        [Self::Systemd, Self::Openrc, Self::Sysvinit]
    }
}

/// Identify the running init style, not merely installed tools or distribution ID.
/// Detection does not imply that its management tools are usable.
pub(crate) fn host_kind() -> Option<ServiceManagerKind> {
    let pid1 = std::fs::read_to_string("/proc/1/comm").unwrap_or_default();
    kind_from_evidence(
        pid1.trim(),
        Path::new("/run/openrc").is_dir(),
        Path::new("/etc/init.d").is_dir()
            && (Path::new("/sbin/update-rc.d").is_file()
                || Path::new("/usr/sbin/update-rc.d").is_file()),
    )
}

fn kind_from_evidence(
    pid1: &str,
    openrc_runtime: bool,
    sysv_registration: bool,
) -> Option<ServiceManagerKind> {
    if pid1 == "systemd" {
        Some(ServiceManagerKind::Systemd)
    } else if openrc_runtime {
        Some(ServiceManagerKind::Openrc)
    } else if matches!(pid1, "init" | "sysvinit") && sysv_registration {
        Some(ServiceManagerKind::Sysvinit)
    } else {
        None
    }
}

/// lkit 需要托管的服务身份。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ManagedService {
    /// 当前 Landscape 路由器后端。
    LandscapeRouter,
    /// lkit 自身的常驻服务。
    LkitDaemon,
}

/// 服务管理器可用性。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Availability {
    /// 满足全部可用性条件。
    Available { version: String },
    /// 主机没有运行该 init 系统。
    NotDetected,
    /// 看似使用该 init 系统但环境损坏,或工具缺失/不可连接。
    Unavailable(String),
}

/// 系统注册路径的实时状态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SystemRegistration {
    /// 不存在注册链接。
    Missing,
    /// 经后端验证的逻辑定义原件。systemd 可通过开机可读副本注册。
    Symlink { target: PathBuf },
    /// 普通文件或其他无法证明归属的内容,属于所有权冲突。
    Conflict { file_type: String },
}

/// 序列化的事务前注册状态(service before JSON 的一部分)。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Registration {
    pub kind: RegistrationKind,
    pub target: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RegistrationKind {
    Missing,
    Symlink,
}

/// 受管服务事务前状态,用于失败回滚恢复注册与 enabled/active 事实。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ServiceBefore {
    pub registration: Registration,
    pub enabled: bool,
    pub active: bool,
    pub systemd_links: Option<SystemdStartupLinks>,
}

fn systemd_logical_lines(definition: &str) -> Vec<String> {
    let mut logical = Vec::new();
    let mut current = String::new();
    let mut continuing = false;
    for raw in definition.lines() {
        let trimmed_start = raw.trim_start();
        if trimmed_start.starts_with('#') || trimmed_start.starts_with(';') {
            continue;
        }
        let line = raw.trim_end_matches('\r');
        let has_continuation = line.ends_with('\\');
        let piece = if has_continuation {
            &line[..line.len() - 1]
        } else {
            line
        };
        if continuing {
            current.push(' ');
            current.push_str(piece.trim());
        } else {
            current.push_str(piece.trim());
        }
        if has_continuation {
            continuing = true;
        } else {
            let done = std::mem::take(&mut current);
            if !done.is_empty() {
                logical.push(done);
            }
            continuing = false;
        }
    }
    if !current.is_empty() {
        logical.push(current);
    }
    logical
}

pub(crate) fn has_startup_check(kind: ServiceManagerKind, definition: &str) -> bool {
    let invokes_check = |command: &str, override_argv0: bool| {
        let mut words = command.split_whitespace();
        let Some(exe) = words.next() else {
            return false;
        };
        if override_argv0 {
            words.next();
        }
        exe.rsplit('/').next() == Some("lkit") && words.eq(["network", "startup-check"])
    };
    let mut in_start_section = false;
    let mut required = false;
    if kind == ServiceManagerKind::Systemd {
        for line in systemd_logical_lines(definition) {
            let line = line.trim();
            if line.starts_with('[') {
                in_start_section = line == "[Service]";
            } else if in_start_section
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == "ExecStartPre"
            {
                let value = value.trim();
                if value.is_empty() {
                    required = false;
                    continue;
                }
                let command = value.trim_start_matches(['-', '+', '!', '@', ':']);
                let prefixes = &value[..value.len() - command.len()];
                required |=
                    !prefixes.contains('-') && invokes_check(command, prefixes.contains('@'));
            }
        }
        return required;
    }
    for line in definition.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Only the managed script's start path can gate the router process.
        match (kind, line) {
            (ServiceManagerKind::Openrc, "start() {" | "start_pre() {")
            | (ServiceManagerKind::Sysvinit, "start)") => in_start_section = true,
            (_, "}" | ";;") => in_start_section = false,
            _ => {}
        }
        if !in_start_section {
            continue;
        }
        if line.split_whitespace().next().is_some_and(|word| {
            matches!(
                word.rsplit('/').next(),
                Some("start-stop-daemon" | "landscape-webserver")
            )
        }) {
            return false;
        }
        let Some((command, on_failure)) = line.split_once("||") else {
            continue;
        };
        let mut words = on_failure.trim().trim_end_matches(';').split_whitespace();
        if invokes_check(command, false)
            && matches!(words.next(), Some("exit" | "return"))
            && words
                .next()
                .is_some_and(|code| code.parse::<u8>().is_ok_and(|n| n > 0))
            && words.next().is_none()
        {
            return true;
        }
    }
    required
}

/// 服务管理器抽象。
pub(crate) trait ServiceManager: Send + Sync {
    fn kind(&self) -> ServiceManagerKind;

    /// 探测当前主机上的可用性。
    fn probe(&self) -> Availability;

    /// init 系统视角的服务名称(如 systemd unit 名)。
    fn service_name(&self, service: ManagedService) -> &str;

    /// 渲染受管服务定义内容。`canonical_root` 为真实安装根目录。
    fn render_definition(
        &self,
        service: ManagedService,
        canonical_root: &Path,
    ) -> Result<String, InstallError>;

    /// 校验受管服务定义仍满足安全不变量。
    fn validate_definition(
        &self,
        service: ManagedService,
        content: &str,
        canonical_root: &Path,
    ) -> Result<(), InstallError>;

    /// 查询系统注册路径的状态。
    fn query_registration(
        &self,
        service: ManagedService,
    ) -> Result<SystemRegistration, InstallError>;

    /// Script backends execute the registered origin. systemd can instead
    /// load a boot copy and additional drop-ins.
    fn router_startup_protected(&self, origin: &Path) -> Result<bool, InstallError> {
        if !matches!(self.query_registration(ManagedService::LandscapeRouter)?,
            SystemRegistration::Symlink { target } if target == origin)
        {
            return Ok(false);
        }
        Ok(has_startup_check(
            self.kind(),
            &std::fs::read_to_string(origin)?,
        ))
    }

    /// 创建系统注册链接(指向受管定义原件)。
    fn register(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError>;

    /// 移除系统注册链接。
    fn unregister(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError>;

    /// Exact init startup links, when the backend uses runlevel directories.
    fn startup_links(&self, _service: ManagedService) -> Result<Option<String>, InstallError> {
        Ok(None)
    }
    fn is_enabled(&self, service: ManagedService) -> Result<bool, InstallError>;
    fn capture_enablement(&self, service: ManagedService) -> Result<Enablement, InstallError> {
        Ok(Enablement {
            enabled: self.is_enabled(service)?,
            systemd_links: None,
        })
    }
    fn restore_enablement(
        &self,
        service: ManagedService,
        _origin: &Path,
        before: &Enablement,
    ) -> Result<(), InstallError> {
        if before.systemd_links.is_some() {
            return Err(InstallError::Preflight(
                "exact systemd enablement requires the systemd backend".into(),
            ));
        }
        if self.is_enabled(service)? == before.enabled {
            return Ok(());
        }
        if before.enabled {
            self.enable(service)?;
        } else {
            self.disable(service)?;
        }
        if self.is_enabled(service)? != before.enabled {
            return Err(InstallError::Systemd(format!(
                "{} did not reach its captured enabled state ({})",
                self.service_name(service),
                before.enabled
            )));
        }
        Ok(())
    }
    fn enable(&self, service: ManagedService) -> Result<(), InstallError>;
    fn disable(&self, service: ManagedService) -> Result<(), InstallError>;
    fn is_active(&self, service: ManagedService) -> Result<bool, InstallError>;
    fn active_state(&self, service: ManagedService) -> Result<String, InstallError>;
    fn start(&self, service: ManagedService) -> Result<(), InstallError>;
    fn stop(&self, service: ManagedService) -> Result<(), InstallError>;
    fn restart(&self, service: ManagedService) -> Result<(), InstallError>;

    /// 停止服务并等待 `wait_for_exit` 判定进程退出,超时报错。
    fn stop_and_wait(
        &self,
        service: ManagedService,
        wait_for_exit: &dyn Fn() -> bool,
    ) -> Result<(), InstallError> {
        self.stop(service)?;
        for _ in 0..30 {
            if wait_for_exit() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(InstallError::Systemd(
            "service did not exit within the timeout after stop".into(),
        ))
    }

    /// 重新加载服务定义(如 systemd daemon-reload);无此概念的后端为 no-op。
    fn refresh(&self) -> Result<(), InstallError> {
        Ok(())
    }

    /// Publish a verified definition to the backend and refresh its view.
    fn refresh_definition(
        &self,
        _service: ManagedService,
        _origin: &Path,
    ) -> Result<(), InstallError> {
        self.refresh()
    }

    /// Whether backend publication differs from the installation-local original.
    fn definition_needs_refresh(
        &self,
        _service: ManagedService,
        _origin: &Path,
    ) -> Result<bool, InstallError> {
        Ok(false)
    }

    fn main_pid(&self, service: ManagedService) -> Result<u32, InstallError>;

    fn executable_sha256(&self, pid: u32) -> Result<String, InstallError> {
        let path = PathBuf::from(format!("/proc/{pid}/exe"));
        crate::release::artifacts::hash_file(&path).map(|(digest, _)| digest)
    }

    /// Whether a managed router process for `canonical_root` is currently alive
    /// independently of init registration files. All production backends
    /// (`Systemd`, `Openrc`, `Sysvinit`) inspect `/proc`; in-process test
    /// doubles override or default to `Ok(false)` to stay host-isolated.
    fn has_live_router_process(&self, _canonical_root: &Path) -> Result<bool, InstallError> {
        Ok(false)
    }

    /// 恢复注册与 enabled/active 状态(失败回滚用)。默认实现:
    /// 先恢复注册,再按事务前 active 事实启动或停止。
    fn restore_before(
        &self,
        service: ManagedService,
        before: &ServiceBefore,
        origin: &Path,
    ) -> Result<(), InstallError> {
        self.restore_registration(service, before, origin)?;
        if before.active {
            self.start(service)?;
        } else if self.is_active(service).unwrap_or(false) {
            self.stop(service)?;
        }
        Ok(())
    }

    /// 只恢复注册与 enabled 状态,不改变 active 状态(回滚顺序要求先恢复注册)。
    fn restore_registration(
        &self,
        service: ManagedService,
        before: &ServiceBefore,
        origin: &Path,
    ) -> Result<(), InstallError>;

    /// 主机 `/etc/resolv.conf` 路径(宿主状态,由管理器配置携带)。
    fn resolv_conf(&self) -> &Path;

    /// 向下转型,供需要具体后端能力的调用方(如 network takeover)使用。
    fn as_any(&self) -> &dyn Any;
}

/// 通用事务前状态捕获:注册 + enabled + active。
/// 注册所有权冲突时阻断(不能自动接管)。
pub(crate) fn capture_before(
    manager: &dyn ServiceManager,
    service: ManagedService,
) -> Result<ServiceBefore, InstallError> {
    let (kind, target) = match manager.query_registration(service)? {
        SystemRegistration::Missing => (RegistrationKind::Missing, None),
        SystemRegistration::Symlink { target } => (
            RegistrationKind::Symlink,
            Some(target.display().to_string()),
        ),
        SystemRegistration::Conflict { file_type } => {
            return Err(InstallError::Systemd(format!(
                "cannot take over {}: {file_type} ownership conflict",
                manager.service_name(service)
            )));
        }
    };
    let enablement = manager.capture_enablement(service)?;
    let before = ServiceBefore {
        registration: Registration { kind, target },
        enabled: enablement.enabled,
        active: manager.is_active(service)?,
        systemd_links: enablement.systemd_links,
    };
    before.validate()?;
    Ok(before)
}

/// 扫描 `/proc/*/cmdline`,返回第一个命令行包含 `pattern` 的进程 pid。
/// 供没有 MainPID 概念的 init 后端(OpenRC、sysvinit)解析主进程。
pub(crate) fn pid_of_command(pattern: &str) -> Option<i64> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return None;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i64>() else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let Ok(content) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let text = String::from_utf8_lossy(&content).replace('\0', " ");
        if text.contains(pattern) {
            return Some(pid);
        }
    }
    None
}

#[cfg(test)]
#[path = "manager_enablement_restore_tests.rs"]
mod enablement_restore_tests;

#[cfg(test)]
mod init_detection_tests {
    use super::*;

    #[test]
    fn running_backend_takes_precedence_over_installed_compatibility_tools() {
        assert_eq!(
            kind_from_evidence("systemd", true, true),
            Some(ServiceManagerKind::Systemd)
        );
        assert_eq!(
            kind_from_evidence("init", true, true),
            Some(ServiceManagerKind::Openrc)
        );
        assert_eq!(
            kind_from_evidence("init", false, true),
            Some(ServiceManagerKind::Sysvinit)
        );
    }

    #[test]
    fn init_directory_or_tools_alone_do_not_identify_a_container_backend() {
        assert_eq!(kind_from_evidence("python", false, true), None);
        assert_eq!(kind_from_evidence("init", false, false), None);
        assert_eq!(kind_from_evidence("", false, true), None);
    }
}
