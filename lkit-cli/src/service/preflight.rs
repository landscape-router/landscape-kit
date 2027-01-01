use std::path::Path;

use super::manager::ServiceManagerKind;
use super::plan::InstallError;
use super::state::InstallState;
use crate::check::model::{
    CheckReport, CheckResult, PortInspection, PortListenerKind, PortListenerService, Status,
};
use crate::deployment::runtime::{InstallRuntime, PreflightPolicy};

pub(crate) fn is_dns_listener_takeover_exempt(
    owner: PortListenerKind,
    backend: Option<ServiceManagerKind>,
    service_active: impl Fn(PortListenerService) -> bool,
) -> bool {
    match (owner, backend) {
        (PortListenerKind::HostService(service), Some(kind)) => {
            super::host_network::stops_dns_listener_service(kind, service)
                && service_active(service)
        }
        _ => false,
    }
}

pub(crate) fn is_port_dns_takeover_exempt(
    inspection: &PortInspection,
    backend: Option<ServiceManagerKind>,
    service_active: impl Fn(PortListenerService) -> bool,
) -> bool {
    inspection.complete
        && !inspection.listeners.is_empty()
        && inspection
            .listeners
            .iter()
            .all(|owner| is_dns_listener_takeover_exempt(*owner, backend, &service_active))
}

/// Confirm from a structured `CheckReport` that the host service owning a DNS
/// listener is actually active (fails closed on `Pass`, `Unknown`, absent check,
/// or `service_active != Some(true)`).
pub(crate) fn report_dns_service_active(
    report: &CheckReport,
    service: PortListenerService,
) -> bool {
    let check_id = match service {
        PortListenerService::SystemdResolved => "service.systemd_resolved",
    };
    report
        .groups
        .iter()
        .flat_map(|group| group.results.iter())
        .find(|result| result.id == check_id)
        .is_some_and(|result| {
            !matches!(result.status, Status::Pass | Status::Unknown)
                && result.service_active == Some(true)
        })
}

pub(crate) fn is_network_takeover_exempt(
    result: &CheckResult,
    backend: Option<ServiceManagerKind>,
    dns_service_active: impl Fn(PortListenerService) -> bool,
) -> bool {
    match result.id {
        "service.network_manager" | "service.systemd_resolved" | "service.firewalld" => true,
        "port.dns" => {
            result.status == Status::Error
                && result.port_inspection.as_ref().is_some_and(|inspection| {
                    is_port_dns_takeover_exempt(inspection, backend, dns_service_active)
                })
        }
        _ => false,
    }
}

/// 部署前检查:直接复用 `check` 的结构化检查函数,不解析终端文本。
/// - `error`/`unknown` 停止(端口检查例外:占用者全部被识别为当前受管进程且套接字表
///   读取完整时放行,因为受管 Landscape 会在激活阶段停止并重启);
/// - `warning` 显示后允许继续。
/// - 测试运行时可显式选择 `skip`,用于只验证部署状态机与 daemon 委托协议的
///   功能测试;生产运行时始终执行完整检查。
pub(crate) fn run_preflight(
    canonical_root: &Path,
    state: Option<&InstallState>,
    allow_sha_drift: bool,
    runtime: &InstallRuntime,
    network_takeover: bool,
) -> Result<(), InstallError> {
    if runtime.preflight == PreflightPolicy::Skip {
        return Ok(());
    }
    let report = crate::check::run_all();
    let mut managed_nm = false;
    if !network_takeover && state.is_some() {
        let root = crate::deployment::root::InstallRoot {
            install_root: canonical_root.to_path_buf(),
            canonical: canonical_root.to_path_buf(),
        };
        if let Some(lease) = crate::network::interfaces::committed(&root)?
            .and_then(|network| network.interface_lease)
        {
            lease.verify(runtime.service_manager.as_ref())?;
            managed_nm = lease.manager() == lkit_hostnet::ownership::Manager::NetworkManager;
        }
    }
    evaluate_preflight_report(
        &report,
        &runtime.os_release_path,
        network_takeover,
        Some(runtime.service_manager.kind()),
        |service| {
            report_dns_service_active(&report, service)
                && super::host_network::dns_listener_service_active(
                    runtime.service_manager.as_ref(),
                    service,
                )
        },
        |result| {
            (managed_nm && result.id == "service.network_manager" && result.status == Status::Error)
                || managed_occupancy_ok(canonical_root, state, result, allow_sha_drift)
        },
        |result| {
            crate::interaction::presentation::warning(
                result.id,
                &result.reason,
                &result.suggestion,
            );
        },
    )
}

fn evaluate_preflight_report(
    report: &CheckReport,
    os_release_path: &Path,
    network_takeover: bool,
    backend: Option<ServiceManagerKind>,
    dns_service_active: impl Fn(PortListenerService) -> bool,
    mut check_managed_occupancy: impl FnMut(&CheckResult) -> bool,
    mut on_warning: impl FnMut(&CheckResult),
) -> Result<(), InstallError> {
    let mut failures = Vec::new();
    for group in &report.groups {
        for result in &group.results {
            let overridden;
            let result = match result.id {
                "platform.distribution"
                    if os_release_path != Path::new(crate::check::platform::OS_RELEASE_PATH) =>
                {
                    overridden =
                        crate::check::platform::platform_distribution_from(os_release_path);
                    &overridden
                }
                _ => result,
            };
            if network_takeover && is_network_takeover_exempt(result, backend, &dns_service_active)
            {
                continue;
            }
            match result.status {
                Status::Pass => {}
                Status::Warning => on_warning(result),
                Status::Error | Status::Unknown => {
                    if check_managed_occupancy(result) {
                        continue;
                    }
                    failures.push(result_message(result));
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(InstallError::Preflight(failures.join("; ")))
    }
}

fn result_message(result: &CheckResult) -> String {
    let mut message = format!("{}: {}", result.id, result.reason);
    if !result.suggestion.is_empty() {
        message.push_str(&crate::tr!(crate::keys::PREFLIGHT_SUGGESTION_PREFIX));
        message.push_str(&result.suggestion);
    }
    message
}

/// 端口检查占用者全部是当前受管进程且套接字表读取完整时放行;
/// 无法识别、存在未解析套接字或检查结果不完整时不放行。
/// `allow_sha_drift` 用于 `--repair-binary`,允许执行文件摘要漂移的受管进程。
fn managed_occupancy_ok(
    canonical_root: &Path,
    state: Option<&InstallState>,
    result: &CheckResult,
    allow_sha_drift: bool,
) -> bool {
    managed_occupancy_ok_with(
        canonical_root,
        state,
        result,
        allow_sha_drift,
        super::process::inspect_ports,
        super::process::read_process,
    )
}

fn managed_occupancy_ok_with(
    canonical_root: &Path,
    state: Option<&InstallState>,
    result: &CheckResult,
    allow_sha_drift: bool,
    inspect: impl FnOnce(
        &[(super::process::Protocol, u16)],
    ) -> Result<super::process::PortSocketOccupancy, String>,
    read_proc: impl Fn(u32) -> Option<super::process::Process>,
) -> bool {
    if result.status == Status::Unknown {
        return false;
    }
    if result
        .port_inspection
        .as_ref()
        .is_some_and(|inspection| !inspection.complete)
    {
        return false;
    }
    let Some(state) = state else {
        return false;
    };
    let checks: &[(super::process::Protocol, u16)] = match result.id {
        "port.dns" => &[
            (super::process::Protocol::Tcp, 53),
            (super::process::Protocol::Udp, 53),
        ],
        "port.http" => &[(super::process::Protocol::Tcp, 6300)],
        "port.https" => &[(super::process::Protocol::Tcp, 6443)],
        _ => return false,
    };
    let Ok(occupancy) = inspect(checks) else {
        return false;
    };
    if occupancy.unresolved_sockets > 0 || occupancy.pids.is_empty() {
        return false;
    }
    if allow_sha_drift {
        occupancy.pids.iter().all(|pid| {
            read_proc(*pid)
                .map(|process| {
                    super::process::is_managed(&process, canonical_root, state)
                        || super::process::is_managed_relaxed(&process, canonical_root, state)
                })
                .unwrap_or(false)
        })
    } else {
        occupancy.pids.iter().all(|pid| {
            read_proc(*pid)
                .map(|process| super::process::is_managed(&process, canonical_root, state))
                .unwrap_or(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::model::{CheckGroup, CheckReport, StatusCounts};
    use crate::deployment::state::{
        ArchiveAsset, Assets, InitStatus, InitializationState, ServiceState, StateArchitecture,
        StateServiceManager, WebserverAsset,
    };
    use crate::service::process::{PortSocketOccupancy, Process};

    fn dns_result(status: Status, inspection: Option<PortInspection>) -> CheckResult {
        let mut result = CheckResult::new("port.dns", "DNS port 53")
            .set(status, "53 occupied", "another service is listening")
            .suggestion("stop the conflicting DNS service");
        if let Some(inspection) = inspection {
            result = result.port_inspection(inspection);
        }
        result
    }

    fn report_with(results: Vec<CheckResult>) -> CheckReport {
        let summary = crate::check::model::aggregate_status(results.iter().map(|r| r.status));
        CheckReport {
            groups: vec![CheckGroup {
                title: "Test".into(),
                results,
            }],
            summary,
            counts: StatusCounts::default(),
        }
    }

    fn resolved_service_check(status: Status, active: Option<bool>) -> CheckResult {
        let mut result =
            CheckResult::new("service.systemd_resolved", "systemd-resolved").set(status, "", "");
        if let Some(active) = active {
            result = result.service_active(active);
        }
        result
    }

    fn sample_state(canonical: &Path) -> InstallState {
        InstallState {
            schema_version: 1,
            layout_version: 2,
            install_root: canonical.display().to_string(),
            canonical_install_root: canonical.display().to_string(),
            active_version: "0.25.1".into(),
            assets: Assets {
                webserver: WebserverAsset {
                    architecture: StateArchitecture::X86_64,
                    sha256: "a".repeat(64),
                    size: 1,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: ArchiveAsset {
                    sha256: "b".repeat(64),
                    size: 1,
                },
            },
            frontend: None,
            initialization: InitializationState {
                status: InitStatus::Pending,
                lock_present: false,
                initialized_at: None,
            },
            service: ServiceState {
                manager: StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: None,
            },
            last_transaction_id: None,
            committed_at: None,
        }
    }

    fn managed_process(canonical: &Path, state: &InstallState) -> Process {
        Process {
            pid: 378,
            exe_link: canonical
                .join("releases")
                .join(&state.active_version)
                .join("landscape-webserver")
                .display()
                .to_string(),
            exe_sha256: Some(state.assets.webserver.sha256.clone()),
            args: vec![
                "landscape-webserver".into(),
                "--config-dir".into(),
                canonical.join("data").display().to_string(),
                "--web".into(),
                canonical.join("current/static").display().to_string(),
            ],
            cgroup: None,
        }
    }

    #[test]
    fn preflight_message_keeps_remediation_suggestion() {
        let result = CheckResult::new("dependency.pppd", "pppd command")
            .set(Status::Error, "not found", "pppd command not found")
            .suggestion("run `apt install ppp`");
        assert_eq!(
            result_message(&result),
            "dependency.pppd: pppd command not found; suggestion: run `apt install ppp`"
        );
    }

    #[test]
    fn network_takeover_exemption_preserves_host_services_and_scopes_port_dns() {
        for check_id in [
            "service.network_manager",
            "service.systemd_resolved",
            "service.firewalld",
        ] {
            let result =
                CheckResult::new(check_id, check_id).set(Status::Error, "active", "active");
            for backend in [
                Some(ServiceManagerKind::Systemd),
                Some(ServiceManagerKind::Openrc),
                Some(ServiceManagerKind::Sysvinit),
                None,
            ] {
                assert!(
                    is_network_takeover_exempt(&result, backend, |_| false),
                    "{check_id} must be exempt during network takeover on {backend:?}"
                );
            }
        }

        // port.dns held solely by systemd-resolved is exempt ONLY on systemd with complete
        // inspection AND confirmed active systemd-resolved.service.
        let resolved_only = dns_result(
            Status::Error,
            Some(PortInspection {
                complete: true,
                listeners: vec![
                    PortListenerKind::HostService(PortListenerService::SystemdResolved),
                    PortListenerKind::HostService(PortListenerService::SystemdResolved),
                ],
            }),
        );
        assert!(is_network_takeover_exempt(
            &resolved_only,
            Some(ServiceManagerKind::Systemd),
            |_| true,
        ));
        assert!(
            !is_network_takeover_exempt(&resolved_only, Some(ServiceManagerKind::Systemd), |_| {
                false
            }),
            "port.dns must stay blocking when systemd-resolved.service is inactive or lookup fails"
        );
        for backend in [
            Some(ServiceManagerKind::Openrc),
            Some(ServiceManagerKind::Sysvinit),
            None,
        ] {
            assert!(
                !is_network_takeover_exempt(&resolved_only, backend, |_| true),
                "systemd-resolved port.dns must not be exempt on {backend:?}"
            );
        }

        // Foreign, mixed, unreadable, incomplete, or unattributed port.dns stays blocking even on systemd.
        let blocking_dns_cases = [
            dns_result(
                Status::Error,
                Some(PortInspection {
                    complete: true,
                    listeners: vec![PortListenerKind::Foreign],
                }),
            ),
            dns_result(
                Status::Error,
                Some(PortInspection {
                    complete: true,
                    listeners: vec![
                        PortListenerKind::HostService(PortListenerService::SystemdResolved),
                        PortListenerKind::Foreign,
                    ],
                }),
            ),
            dns_result(
                Status::Error,
                Some(PortInspection {
                    complete: true,
                    listeners: vec![PortListenerKind::Unreadable],
                }),
            ),
            dns_result(
                Status::Error,
                Some(PortInspection {
                    complete: false,
                    listeners: vec![PortListenerKind::HostService(
                        PortListenerService::SystemdResolved,
                    )],
                }),
            ),
            dns_result(Status::Error, None),
            dns_result(
                Status::Unknown,
                Some(PortInspection {
                    complete: false,
                    listeners: Vec::new(),
                }),
            ),
        ];
        for case in &blocking_dns_cases {
            assert!(
                !is_network_takeover_exempt(case, Some(ServiceManagerKind::Systemd), |_| true),
                "port.dns case must remain blocking: {:?}",
                case.port_inspection
            );
        }

        for check_id in [
            "port.http",
            "port.https",
            "service.lkit_daemon",
            "kernel.cgroup",
            "openrc.cgroup_boot",
        ] {
            let result = CheckResult::new(check_id, check_id)
                .set(Status::Error, "error", "blocked")
                .port_inspection(PortInspection {
                    complete: true,
                    listeners: vec![PortListenerKind::HostService(
                        PortListenerService::SystemdResolved,
                    )],
                });
            assert!(
                !is_network_takeover_exempt(&result, Some(ServiceManagerKind::Systemd), |_| true),
                "{check_id} must not be exempt during network takeover"
            );
        }
    }

    #[test]
    fn cli_preflight_requires_active_systemd_resolved_service_for_port_dns_exemption() {
        let os_release = Path::new(crate::check::platform::OS_RELEASE_PATH);
        let resolved_dns = dns_result(
            Status::Error,
            Some(PortInspection {
                complete: true,
                listeners: vec![PortListenerKind::HostService(
                    PortListenerService::SystemdResolved,
                )],
            }),
        );

        // Active systemd-resolved.service on systemd takeover -> exempt.
        let active_report = report_with(vec![
            resolved_dns.clone(),
            resolved_service_check(Status::Warning, Some(true)),
        ]);
        assert!(
            evaluate_preflight_report(
                &active_report,
                os_release,
                true,
                Some(ServiceManagerKind::Systemd),
                |service| report_dns_service_active(&active_report, service),
                |_| false,
                |_| {},
            )
            .is_ok()
        );
        // Without takeover -> blocking.
        assert!(
            evaluate_preflight_report(
                &active_report,
                os_release,
                false,
                Some(ServiceManagerKind::Systemd),
                |service| report_dns_service_active(&active_report, service),
                |_| false,
                |_| {},
            )
            .is_err()
        );
        // Non-systemd backend -> blocking.
        assert!(
            evaluate_preflight_report(
                &active_report,
                os_release,
                true,
                Some(ServiceManagerKind::Openrc),
                |service| report_dns_service_active(&active_report, service),
                |_| false,
                |_| {},
            )
            .is_err()
        );
        // Unit lookup failure -> blocking (fails closed even if report had active=true).
        assert!(
            evaluate_preflight_report(
                &active_report,
                os_release,
                true,
                Some(ServiceManagerKind::Systemd),
                |_| false,
                |_| false,
                |_| {},
            )
            .is_err()
        );

        // Absent, Pass, Unknown, or inactive-but-enabled service.systemd_resolved -> blocking.
        let inactive_reports = [
            report_with(vec![resolved_dns.clone()]),
            report_with(vec![
                resolved_dns.clone(),
                resolved_service_check(Status::Pass, Some(false)),
            ]),
            report_with(vec![
                resolved_dns.clone(),
                resolved_service_check(Status::Unknown, None),
            ]),
            report_with(vec![
                resolved_dns.clone(),
                resolved_service_check(Status::Warning, Some(false)),
            ]),
            report_with(vec![
                resolved_dns,
                resolved_service_check(Status::Warning, None),
            ]),
        ];
        for report in &inactive_reports {
            assert!(
                evaluate_preflight_report(
                    report,
                    os_release,
                    true,
                    Some(ServiceManagerKind::Systemd),
                    |service| report_dns_service_active(report, service),
                    |_| false,
                    |_| {},
                )
                .is_err(),
                "port.dns must stay blocking when service.systemd_resolved is not confirmed active"
            );
        }

        // Mixed systemd-resolved + foreign listener stays blocking even with active service.
        let mixed = report_with(vec![
            dns_result(
                Status::Error,
                Some(PortInspection {
                    complete: true,
                    listeners: vec![
                        PortListenerKind::HostService(PortListenerService::SystemdResolved),
                        PortListenerKind::Foreign,
                    ],
                }),
            ),
            resolved_service_check(Status::Warning, Some(true)),
        ]);
        assert!(
            evaluate_preflight_report(
                &mixed,
                os_release,
                true,
                Some(ServiceManagerKind::Systemd),
                |service| report_dns_service_active(&mixed, service),
                |_| false,
                |_| {},
            )
            .is_err()
        );
    }

    #[test]
    fn managed_occupancy_fallback_never_overrides_incomplete_socket_inspection() {
        let canonical = Path::new("/opt/landscape");
        let state = sample_state(canonical);
        let process = managed_process(canonical, &state);

        // Status::Unknown must never be overridden even if fallback sees a managed PID.
        let unknown_http = CheckResult::new("port.http", "HTTP")
            .set(Status::Unknown, "6300 unknown", "cannot read all tables")
            .port_inspection(PortInspection {
                complete: false,
                listeners: vec![PortListenerKind::Managed],
            });
        assert!(!managed_occupancy_ok_with(
            canonical,
            Some(&state),
            &unknown_http,
            false,
            |_| panic!("Status::Unknown must reject before inspecting sockets"),
            |_| Some(process.clone()),
        ));

        // Incomplete port_inspection on Status::Error must also be rejected.
        let incomplete_error = CheckResult::new("port.http", "HTTP")
            .set(Status::Error, "6300 occupied", "occupied")
            .port_inspection(PortInspection {
                complete: false,
                listeners: vec![PortListenerKind::Managed],
            });
        assert!(!managed_occupancy_ok_with(
            canonical,
            Some(&state),
            &incomplete_error,
            false,
            |_| panic!("incomplete inspection must reject before fallback"),
            |_| Some(process.clone()),
        ));

        // Unreadable /proc/net during fallback inspection must return false.
        let complete_error = CheckResult::new("port.http", "HTTP")
            .set(Status::Error, "6300 occupied", "occupied")
            .port_inspection(PortInspection {
                complete: true,
                listeners: vec![PortListenerKind::Managed],
            });
        assert!(!managed_occupancy_ok_with(
            canonical,
            Some(&state),
            &complete_error,
            false,
            |_| Err("/proc/net/tcp6: permission denied".into()),
            |_| Some(process.clone()),
        ));

        // Unresolved socket alongside a managed PID must return false.
        assert!(!managed_occupancy_ok_with(
            canonical,
            Some(&state),
            &complete_error,
            false,
            |_| Ok(PortSocketOccupancy {
                pids: vec![378],
                unresolved_sockets: 1,
            }),
            |_| Some(process.clone()),
        ));

        // Complete inspection with only managed PID returns true.
        assert!(managed_occupancy_ok_with(
            canonical,
            Some(&state),
            &complete_error,
            false,
            |_| Ok(PortSocketOccupancy {
                pids: vec![378],
                unresolved_sockets: 0,
            }),
            |_| Some(process.clone()),
        ));
    }
}
