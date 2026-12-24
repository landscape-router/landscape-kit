#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use crate::service::manager::{ServiceManagerKind, host_kind};

use super::model::{CheckResult, Status};

const UNIT_DIRS: [&str; 3] = [
    "/etc/systemd/system/",
    "/usr/lib/systemd/system/",
    "/lib/systemd/system/",
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UnitInfo {
    pub(crate) installed: bool,
    pub(crate) active: bool,
    pub(crate) enabled: bool,
}

pub fn run() -> Vec<CheckResult> {
    vec![
        network_manager(),
        systemd_resolved(),
        firewalld(),
        selinux(),
    ]
}

fn network_manager() -> CheckResult {
    let result = CheckResult::new("service.network_manager", "NetworkManager");
    match unit_info("NetworkManager.service") {
        None => result.set(
            Status::Unknown,
            crate::tr!(crate::keys::SERVICE_QUERY_FAILED),
            query_failed_reason(),
        ),
        Some(info) if info.active => result
            .set(
                Status::Error,
                crate::tr!(crate::keys::SERVICE_RUNNING),
                crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_RUNNING_TAKEOVER),
            )
            .suggestion(crate::tr!(
                crate::keys::SERVICE_STOP_AND_DISABLE_NETWORK_MANAGER
            ))
            .service_active(true),
        Some(info) if info.enabled => result
            .set(
                Status::Warning,
                crate::tr!(crate::keys::SERVICE_ENABLED_NOT_RUNNING),
                crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_ENABLED_TAKEOVER),
            )
            .suggestion(crate::tr!(crate::keys::SERVICE_DISABLE_NETWORK_MANAGER_NOW))
            .service_active(false),
        Some(info) if info.installed => result
            .set(
                Status::Warning,
                crate::tr!(crate::keys::SERVICE_INSTALLED_NOT_RUNNING),
                crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_INSTALLED_NOT_RUNNING),
            )
            .service_active(false),
        Some(_) => result
            .set(
                Status::Pass,
                crate::tr!(crate::keys::SERVICE_NOT_INSTALLED),
                crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_NOT_INSTALLED),
            )
            .service_active(false),
    }
}

fn systemd_resolved() -> CheckResult {
    systemd_resolved_result(unit_info("systemd-resolved.service"), query_failed_reason)
}

fn systemd_resolved_result(
    info: Option<UnitInfo>,
    failed_reason: impl FnOnce() -> String,
) -> CheckResult {
    let result = CheckResult::new("service.systemd_resolved", "systemd-resolved");
    match info {
        None => result.set(
            Status::Unknown,
            crate::tr!(crate::keys::SERVICE_QUERY_FAILED),
            failed_reason(),
        ),
        Some(info) if info.active || info.enabled => result
            .set(
                Status::Warning,
                crate::tr!(crate::keys::SERVICE_RUNNING_OR_ENABLED),
                crate::tr!(crate::keys::SERVICE_SYSTEMD_RESOLVED_MAY_OCCUPY_DNS),
            )
            .suggestion(crate::tr!(crate::keys::SERVICE_RELEASE_DNS_PORT_53))
            .service_active(info.active),
        Some(info) => result
            .set(
                Status::Pass,
                crate::tr!(crate::keys::SERVICE_NOT_INSTALLED_OR_ENABLED),
                crate::tr!(crate::keys::SERVICE_SYSTEMD_RESOLVED_NOT_RUNNING_OR_ENABLED),
            )
            .service_active(info.active),
    }
}

fn firewalld() -> CheckResult {
    let result = CheckResult::new("service.firewalld", "firewalld");
    match unit_info("firewalld.service") {
        None => result.set(
            Status::Unknown,
            crate::tr!(crate::keys::SERVICE_QUERY_FAILED),
            query_failed_reason(),
        ),
        Some(info) if info.active => result
            .set(
                Status::Error,
                crate::tr!(crate::keys::SERVICE_RUNNING),
                crate::tr!(crate::keys::SERVICE_FIREWALLD_MAY_BLOCK_RULES),
            )
            .suggestion(crate::tr!(
                crate::keys::SERVICE_CONFIRM_LANDSCAPE_PORTS_ALLOWED
            ))
            .service_active(true),
        Some(info) if info.enabled => result
            .set(
                Status::Error,
                crate::tr!(crate::keys::SERVICE_ENABLED_NOT_RUNNING),
                crate::tr!(crate::keys::SERVICE_FIREWALLD_ENABLED_MAY_BLOCK_AFTER_RESTART),
            )
            .service_active(false),
        Some(_) => result
            .set(
                Status::Pass,
                crate::tr!(crate::keys::SERVICE_NOT_INSTALLED_OR_ENABLED),
                crate::tr!(crate::keys::SERVICE_FIREWALLD_NOT_RUNNING_OR_ENABLED),
            )
            .service_active(false),
    }
}

fn selinux() -> CheckResult {
    selinux_at(Path::new("/sys/fs/selinux/enforce"))
}

fn selinux_at(enforce: &Path) -> CheckResult {
    let result = CheckResult::new("security.selinux", "SELinux");
    match std::fs::read_to_string(enforce) {
        Ok(raw) => {
            let value = raw.trim();
            if value == "1" {
                result
                    .set(
                        Status::Warning,
                        "enforcing",
                        crate::tr!(crate::keys::SERVICE_SELINUX_ENFORCING_MODE),
                    )
                    .suggestion(crate::tr!(crate::keys::SERVICE_REQUIRE_SELINUX_PERMISSIONS))
            } else {
                result.set(
                    Status::Pass,
                    "permissive",
                    crate::tr!(crate::keys::SERVICE_SELINUX_NOT_ENFORCING),
                )
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => result.set(
            Status::Pass,
            crate::tr!(crate::keys::SERVICE_DISABLED),
            crate::tr!(crate::keys::SERVICE_SELINUX_DISABLED),
        ),
        Err(_) => result.set(
            Status::Unknown,
            crate::tr!(crate::keys::SERVICE_UNAVAILABLE),
            crate::tr!(crate::keys::SERVICE_UNABLE_READ_SELINUX_STATUS),
        ),
    }
}

fn query_failed_reason() -> String {
    query_failed_reason_for(host_kind())
}

fn query_failed_reason_for(kind: Option<ServiceManagerKind>) -> String {
    match kind {
        Some(ServiceManagerKind::Openrc) => crate::tr!(crate::keys::OPENRC_SERVICE_QUERY_FAILED),
        Some(ServiceManagerKind::Sysvinit) => crate::tr!(crate::keys::SERVICE_QUERY_FAILED),
        Some(ServiceManagerKind::Systemd) | None => {
            crate::tr!(crate::keys::SERVICE_SYSTEMCTL_UNAVAILABLE_OR_QUERY_FAILED)
        }
    }
}

fn unit_info(unit: &str) -> Option<UnitInfo> {
    unit_info_for(host_kind(), unit)
}

fn openrc_script_names(unit: &str) -> Option<&'static [&'static str]> {
    match unit {
        "NetworkManager.service" => Some(crate::service::host_network::network_manager_names(
            ServiceManagerKind::Openrc,
        )),
        "systemd-resolved.service" => Some(&["systemd-resolved"]),
        "firewalld.service" => Some(&["firewalld"]),
        _ => None,
    }
}

fn sysvinit_script_names(unit: &str) -> Option<&'static [&'static str]> {
    match unit {
        "NetworkManager.service" => Some(crate::service::host_network::network_manager_names(
            ServiceManagerKind::Sysvinit,
        )),
        "systemd-resolved.service" => Some(&["systemd-resolved"]),
        "firewalld.service" => Some(&["firewalld"]),
        _ => None,
    }
}

fn unit_info_for(kind: Option<ServiceManagerKind>, unit: &str) -> Option<UnitInfo> {
    match kind {
        Some(ServiceManagerKind::Openrc) => {
            let scripts = openrc_script_names(unit)?;
            openrc_info_at(
                Path::new("/etc/init.d"),
                Path::new("/etc/runlevels"),
                scripts,
                |script| {
                    Command::new("/sbin/rc-service")
                        .args([script, "status"])
                        .output()
                        .ok()?
                        .status
                        .code()
                },
            )
        }
        Some(ServiceManagerKind::Sysvinit) => {
            let scripts = sysvinit_script_names(unit)?;
            let init_d = Path::new("/etc/init.d");
            sysvinit_info_at(init_d, Path::new("/etc"), scripts, |script| {
                sysvinit_status_code(init_d, script)
            })
        }
        Some(ServiceManagerKind::Systemd) | None => {
            let installed = UNIT_DIRS
                .iter()
                .any(|dir| Path::new(dir).join(unit).exists());
            let is_active = systemctl_equals(unit, "is-active", "active");
            let is_enabled = systemctl_equals(unit, "is-enabled", "enabled");
            Some(UnitInfo {
                installed,
                active: is_active?,
                enabled: is_enabled?,
            })
        }
    }
}

fn sysvinit_status_code(init_d: &Path, script: &str) -> Option<i32> {
    let path = init_d.join(script);
    let is_exec = std::fs::metadata(&path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0));
    let output = if is_exec {
        Command::new(&path).arg("status").output().ok()?
    } else {
        Command::new("sh").arg(&path).arg("status").output().ok()?
    };
    output.status.code()
}

pub(crate) fn sysvinit_info_at(
    init_d: &Path,
    rc_root: &Path,
    names: &[&str],
    status_query: impl Fn(&str) -> Option<i32>,
) -> Option<UnitInfo> {
    let mut installed = Vec::new();
    for &script in names {
        match std::fs::metadata(init_d.join(script)) {
            Ok(meta) if meta.is_file() => installed.push(script),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    let mut info = UnitInfo {
        installed: !installed.is_empty(),
        active: false,
        enabled: false,
    };
    if installed.is_empty() {
        return Some(info);
    }
    let mut installed_canonical = Vec::with_capacity(installed.len());
    for script in &installed {
        installed_canonical.push(std::fs::canonicalize(init_d.join(script)).ok()?);
    }
    for script in &installed {
        if crate::service::host_network::init_status_is_active(
            ServiceManagerKind::Sysvinit,
            status_query(script),
        )? {
            info.active = true;
        }
    }
    let scan =
        crate::service::host_network::scan_sysvinit_links(rc_root, &installed_canonical, false)
            .ok()?;
    if !scan.links.is_empty() {
        info.enabled = true;
    } else if scan.indeterminate {
        return None;
    }
    Some(info)
}

fn openrc_info_at(
    init: &Path,
    runlevels: &Path,
    scripts: &[&str],
    query: impl Fn(&str) -> Option<i32>,
) -> Option<UnitInfo> {
    let installed: Vec<_> = scripts
        .iter()
        .copied()
        .filter(|script| init.join(script).is_file())
        .collect();
    let mut info = UnitInfo {
        installed: !installed.is_empty(),
        active: false,
        enabled: false,
    };
    if installed.is_empty() {
        return Some(info);
    }
    for script in &installed {
        if crate::service::host_network::init_status_is_active(
            ServiceManagerKind::Openrc,
            query(script),
        )? {
            info.active = true;
        }
    }
    for level in std::fs::read_dir(runlevels).ok()? {
        let level = level.ok()?;
        if installed
            .iter()
            .any(|script| level.path().join(script).exists())
        {
            info.enabled = true;
        }
    }
    Some(info)
}

fn systemctl_equals(unit: &str, verb: &str, expected: &str) -> Option<bool> {
    let output = Command::new("systemctl").args([verb, unit]).output().ok()?;
    let status = output.status;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !text.is_empty() {
        Some(text == expected)
    } else if status.success() {
        Some(true)
    } else if verb == "is-enabled" {
        // systemd 252 对不存在的 unit 把错误写入 stderr 且以非零退出,
        // stdout 为空;此时判定为未启用(管理器是否可达由 is-active 检查),
        // 与新版本 systemd 在 stdout 输出 "not-found" 的语义一致。
        Some(false)
    } else {
        None
    }
}
