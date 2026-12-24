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

const SYSVINIT_NETWORK_MANAGER_NAMES: &[&str] =
    &["network-manager", "NetworkManager", "networkmanager"];

#[derive(Debug, PartialEq, Eq)]
struct UnitInfo {
    installed: bool,
    active: bool,
    enabled: bool,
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
            )),
        Some(info) if info.enabled => result
            .set(
                Status::Warning,
                crate::tr!(crate::keys::SERVICE_ENABLED_NOT_RUNNING),
                crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_ENABLED_TAKEOVER),
            )
            .suggestion(crate::tr!(crate::keys::SERVICE_DISABLE_NETWORK_MANAGER_NOW)),
        Some(info) if info.installed => result.set(
            Status::Warning,
            crate::tr!(crate::keys::SERVICE_INSTALLED_NOT_RUNNING),
            crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_INSTALLED_NOT_RUNNING),
        ),
        Some(_) => result.set(
            Status::Pass,
            crate::tr!(crate::keys::SERVICE_NOT_INSTALLED),
            crate::tr!(crate::keys::SERVICE_NETWORK_MANAGER_NOT_INSTALLED),
        ),
    }
}

fn systemd_resolved() -> CheckResult {
    let result = CheckResult::new("service.systemd_resolved", "systemd-resolved");
    match unit_info("systemd-resolved.service") {
        None => result.set(
            Status::Unknown,
            crate::tr!(crate::keys::SERVICE_QUERY_FAILED),
            query_failed_reason(),
        ),
        Some(info) if info.active || info.enabled => result
            .set(
                Status::Warning,
                crate::tr!(crate::keys::SERVICE_RUNNING_OR_ENABLED),
                crate::tr!(crate::keys::SERVICE_SYSTEMD_RESOLVED_MAY_OCCUPY_DNS),
            )
            .suggestion(crate::tr!(crate::keys::SERVICE_RELEASE_DNS_PORT_53)),
        Some(_) => result.set(
            Status::Pass,
            crate::tr!(crate::keys::SERVICE_NOT_INSTALLED_OR_ENABLED),
            crate::tr!(crate::keys::SERVICE_SYSTEMD_RESOLVED_NOT_RUNNING_OR_ENABLED),
        ),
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
            )),
        Some(info) if info.enabled => result.set(
            Status::Error,
            crate::tr!(crate::keys::SERVICE_ENABLED_NOT_RUNNING),
            crate::tr!(crate::keys::SERVICE_FIREWALLD_ENABLED_MAY_BLOCK_AFTER_RESTART),
        ),
        Some(_) => result.set(
            Status::Pass,
            crate::tr!(crate::keys::SERVICE_NOT_INSTALLED_OR_ENABLED),
            crate::tr!(crate::keys::SERVICE_FIREWALLD_NOT_RUNNING_OR_ENABLED),
        ),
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
        "NetworkManager.service" => Some(crate::service::host_network::NETWORK_MANAGER_INIT_NAMES),
        "systemd-resolved.service" => Some(&["systemd-resolved"]),
        "firewalld.service" => Some(&["firewalld"]),
        _ => None,
    }
}

fn sysvinit_script_names(unit: &str) -> Option<&'static [&'static str]> {
    match unit {
        "NetworkManager.service" => Some(SYSVINIT_NETWORK_MANAGER_NAMES),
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

fn sysvinit_info_at(
    init_d: &Path,
    rc_root: &Path,
    names: &[&str],
    status_query: impl Fn(&str) -> Option<i32>,
) -> Option<UnitInfo> {
    let installed: Vec<_> = names
        .iter()
        .copied()
        .filter(|script| init_d.join(script).is_file())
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
        match status_query(script)? {
            0 => info.active = true,
            1..=3 => {} // LSB 3.1: dead (with stale pid/lock) or not running.
            _ => return None,
        }
    }
    for entry in std::fs::read_dir(rc_root).ok()? {
        let entry = entry.ok()?;
        let dir_name = entry.file_name();
        let bytes = dir_name.as_encoded_bytes();
        if bytes.len() != 5
            || &bytes[..2] != b"rc"
            || &bytes[3..] != b".d"
            || !b"0123456S".contains(&bytes[2])
        {
            continue;
        }
        let directory = entry.path();
        if !directory.is_dir() {
            continue;
        }
        for link in std::fs::read_dir(&directory).ok()? {
            let link = link.ok()?;
            let file_name = link.file_name();
            let file_name = file_name.to_string_lossy();
            if !file_name.starts_with('S')
                || file_name.len() <= 3
                || !file_name.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
            {
                continue;
            }
            let linked_script = &file_name[3..];
            if !installed.contains(&linked_script) {
                continue;
            }
            let Ok(target) = std::fs::read_link(link.path()) else {
                continue;
            };
            if target
                .to_string_lossy()
                .ends_with(&format!("/{linked_script}"))
            {
                info.enabled = true;
            }
        }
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
        match query(script)? {
            0 => info.active = true,
            3 => {} // OpenRC: stopped.
            _ => return None,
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
