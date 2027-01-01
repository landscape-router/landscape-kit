//! 面板门禁的负向交互测试:渲染层显示门禁提示(非 root / 未安装)时,面板
//! 按键不得穿透到被门禁的列表/表单动作——对话框不打开、worker 不启动。
//! 键处理与渲染必须共用同一门禁谓词(`Snapshot::Installed`),此处把 app 直接
//! 摆进门禁态(含残留的列表/表单状态,对应「列表成功后现场翻转」与会话中途
//! 状态刷新),逐键断言「什么都没发生」。

use super::super::backup::{BackupListState, BackupVerifyState};
use super::super::*;
use super::support::*;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// 非 root 下 Backup 面板显示 root 门禁提示,但列表残留着早前成功加载的行:
/// Enter 不得打开详情(也不得触发自动校验),R/D 不得打开恢复/删除确认层。
#[test]
fn backup_keys_inert_when_root_required() {
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-backup-root", false);
    let mut app = backup_ready_app();
    app.snapshot = Snapshot::RootRequired;
    app.backup.state = BackupListState::Complete(backup_rows());

    app.handle_key(key(KeyCode::Down)); // 光标落到第一行备份
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.backup.details.is_none(),
        "Enter must not open backup details behind the root-required notice"
    );
    assert!(matches!(app.backup.verify, BackupVerifyState::Idle));
    app.backup.selected = 1;
    app.handle_key(key(KeyCode::Char('e')));
    assert!(app.backup.export.is_none());
    app.handle_key(key(KeyCode::Char('r')));
    assert!(!app.backup.restore_confirming);
    app.handle_key(key(KeyCode::Char('d')));
    assert!(!app.backup.delete_confirming);
}

/// 非 root 启动直接进 Backup 面板:面板只画「需要 root」提示,回车(光标在
/// 「创建备份」动作行)不得打开备注输入弹窗。
#[test]
fn backup_create_dialog_inert_when_root_required() {
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-backup-create", false);
    let mut app = backup_ready_app();
    app.snapshot = Snapshot::RootRequired;
    app.backup.state = BackupListState::NotRun;

    app.handle_key(key(KeyCode::Enter));
    assert!(
        !app.backup.editing,
        "Enter must not open the create-backup dialog behind the root-required notice"
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Root privileges are required"));
}

/// 未安装世界(另一会话卸载后现场翻转)进 Update 面板:Enter 不得进入版本
/// 编辑,也不得启动目标解析 worker。
#[test]
fn update_keys_inert_when_not_installed() {
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-update", false);
    let mut app = update_ready_app();
    app.snapshot = Snapshot::NotInstalled;

    app.handle_key(key(KeyCode::Enter)); // 光标默认在版本字段
    assert!(
        !app.update.editing,
        "Enter must not open version editing behind the not-installed notice"
    );
    app.update.selected = crate::console::update::UpdateField::Start;
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.update.resolving.is_none(),
        "Enter must not start update resolution behind the not-installed notice"
    );
    assert!(app.update.confirming.is_none());
}

/// 备份创建进行中:进度弹层排他消费全部按键,底层列表的 Enter/R/D 不得
/// 穿透打开详情/恢复/删除层。
#[test]
fn backup_list_keys_inert_while_create_runs() {
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-backup-running", false);
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    let mut app = backup_ready_app();
    app.backup.state = BackupListState::Complete(backup_rows());
    app.backup.ops = mock.clone();
    app.backup.start_create("gate snapshot");
    let sender = mock.create_sender();
    sender
        .send(super::super::backup::BackupCreateMessage::Progress(
            crate::backup::lkb::BackupProgress::Exporting,
        ))
        .unwrap();
    app.backup.poll(&mut app.notice, true);

    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('r')));
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.backup.details.is_none());
    assert!(!app.backup.restore_confirming);
    assert!(!app.backup.delete_confirming);
}

/// 非 root 世界进 Overview:左栏提示需要 root,Enter/空格/'f' 不得打开
/// 部署/查看 psk/flare 弹窗,动作键直接给出 root 提示。
#[test]
fn overview_dialogs_inert_when_root_required() {
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-overview-root", false);
    let mut app = ConsoleApp::new();
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::RootRequired;

    app.handle_key(key(KeyCode::Enter));
    assert!(
        !app.deploy_daemon_confirming,
        "Enter must not open the deploy dialog in a root-required world"
    );
    assert!(!app.show_psk);
    app.handle_key(key(KeyCode::Char('f')));
    assert!(
        !app.flare.open,
        "'f' must not open the flare dialog in a root-required world"
    );
    assert!(app.notice.contains("Root privileges are required"));
}

fn dns_port_result(
    reason: &str,
    inspection: Option<crate::check::model::PortInspection>,
) -> crate::check::model::CheckResult {
    use crate::check::model::{CheckResult, Status};
    let mut result = CheckResult::new("port.dns", "DNS port 53")
        .set(Status::Error, "53", reason)
        .suggestion("release DNS port 53");
    if let Some(inspection) = inspection {
        result = result.port_inspection(inspection);
    }
    result
}

fn systemd_resolved_dns_inspection() -> crate::check::model::PortInspection {
    use crate::check::model::{PortInspection, PortListenerKind, PortListenerService};
    PortInspection {
        complete: true,
        listeners: vec![PortListenerKind::HostService(
            PortListenerService::SystemdResolved,
        )],
    }
}

fn takeover_conflicts_only_report() -> crate::check::model::CheckReport {
    use crate::check::model::{CheckGroup, CheckReport, CheckResult, Status, StatusCounts};
    CheckReport {
        groups: vec![
            CheckGroup {
                title: "Host platform".into(),
                results: vec![CheckResult::new("platform.linux", "Operating system").set(
                    Status::Pass,
                    "linux",
                    "Linux detected",
                )],
            },
            CheckGroup {
                title: "Port conflicts".into(),
                results: vec![dns_port_result(
                    "systemd-resolve listening",
                    Some(systemd_resolved_dns_inspection()),
                )],
            },
            CheckGroup {
                title: "System services".into(),
                results: vec![
                    CheckResult::new("service.network_manager", "NetworkManager")
                        .set(Status::Error, "running", "NetworkManager is active")
                        .suggestion("stop and disable NetworkManager")
                        .service_active(true),
                    CheckResult::new("service.systemd_resolved", "systemd-resolved")
                        .set(Status::Error, "running", "systemd-resolved is active")
                        .suggestion("release DNS port 53")
                        .service_active(true),
                    CheckResult::new("service.firewalld", "firewalld")
                        .set(Status::Error, "running", "firewalld is active")
                        .suggestion("confirm Landscape ports are allowed")
                        .service_active(true),
                ],
            },
        ],
        summary: Status::Error,
        counts: StatusCounts {
            pass: 1,
            warning: 0,
            error: 4,
            unknown: 0,
        },
    }
}

fn dns_and_daemon_error_report() -> crate::check::model::CheckReport {
    use crate::check::model::{CheckGroup, CheckReport, CheckResult, Status, StatusCounts};
    CheckReport {
        groups: vec![
            CheckGroup {
                title: "Port conflicts".into(),
                results: vec![dns_port_result(
                    "systemd-resolve listening",
                    Some(systemd_resolved_dns_inspection()),
                )],
            },
            CheckGroup {
                title: "System services".into(),
                results: vec![
                    CheckResult::new("service.systemd_resolved", "systemd-resolved")
                        .set(Status::Warning, "running", "systemd-resolved is active")
                        .service_active(true),
                ],
            },
            CheckGroup {
                title: "lkit resident service".into(),
                results: vec![
                    CheckResult::new("service.lkit_daemon", "lkit daemon")
                        .set(Status::Error, "not running", "daemon is down")
                        .suggestion("run `lkit self install`"),
                ],
            },
        ],
        summary: Status::Error,
        counts: StatusCounts {
            pass: 0,
            warning: 1,
            error: 2,
            unknown: 0,
        },
    }
}

fn dns_report_with_service(
    reason: &str,
    inspection: Option<crate::check::model::PortInspection>,
    resolved_service: Option<crate::check::model::CheckResult>,
) -> crate::check::model::CheckReport {
    use crate::check::model::{CheckGroup, CheckReport, Status, StatusCounts};
    let mut results = vec![dns_port_result(reason, inspection)];
    if let Some(service) = resolved_service {
        results.push(service);
    }
    CheckReport {
        groups: vec![CheckGroup {
            title: "Port conflicts".into(),
            results,
        }],
        summary: Status::Error,
        counts: StatusCounts {
            pass: 0,
            warning: 0,
            error: 1,
            unknown: 0,
        },
    }
}

#[test]
fn preflight_gate_exempts_network_takeover_conflicts_only_when_takeover_enabled() {
    use super::super::preflight::{GateState, PreflightState, blocking_items};
    use crate::service::manager::ServiceManagerKind;
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-preflight-takeover", true);
    let report = takeover_conflicts_only_report();
    assert_eq!(report.summary, crate::check::model::Status::Error);

    let mut app = ConsoleApp::new();
    app.menu_index = 1;
    app.focus = Focus::Panel;
    app.preflight.state = PreflightState::Complete(report.clone());
    app.install.network_takeover = Some(crate::commands::install::NetworkTakeover::Interfaces);

    assert_eq!(
        app.preflight_gate(),
        GateState::None,
        "network-takeover exempt checks must not block installation when takeover_network is true"
    );
    assert!(
        blocking_items(&report, true, Some(ServiceManagerKind::Systemd)).is_empty(),
        "exempt checks must not appear in blocking_items when takeover_network is true"
    );
    app.handle_key(key(KeyCode::Down));
    assert!(
        !app.install.checks_selected && !app.preflight_dialog,
        "Down must enter the install form without opening the blocking dialog"
    );

    app.install.checks_selected = true;
    app.install.network_takeover = None;
    assert_eq!(
        app.preflight_gate(),
        GateState::Dialog,
        "without network takeover, host network service and DNS port conflicts must block"
    );
    assert_eq!(
        blocking_items(&report, false, Some(ServiceManagerKind::Systemd)).len(),
        4
    );
    app.handle_key(key(KeyCode::Down));
    assert_eq!(
        app.install.selected,
        super::super::install_form::InstallField::NetworkTakeover
    );
    assert!(!app.install.checks_selected && !app.preflight_dialog);
    assert!(app.install.network_takeover.is_none());
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.preflight_dialog);
}

#[test]
fn preflight_gate_blocks_on_daemon_while_omitting_exempt_dns_conflict() {
    use super::super::preflight::{GateState, PreflightState, blocking_items};
    use crate::service::manager::ServiceManagerKind;
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-preflight-daemon-dns", false);
    let report = dns_and_daemon_error_report();

    let mut app = ConsoleApp::new();
    app.menu_index = 1;
    app.focus = Focus::Panel;
    app.preflight.state = PreflightState::Complete(report.clone());
    app.install.network_takeover = Some(crate::commands::install::NetworkTakeover::Auto);

    assert_eq!(app.preflight_gate(), GateState::Dialog);
    assert_eq!(
        blocking_items(&report, true, Some(ServiceManagerKind::Systemd)),
        vec!["lkit daemon - run `lkit self install`"]
    );
    app.handle_key(key(KeyCode::Down));
    assert!(app.preflight_dialog);

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Install blocked"));
    assert!(content.contains("lkit daemon"));
    assert!(
        !content.contains("DNS port 53"),
        "exempt port.dns conflict must not be listed as a blocker when takeover_network is true"
    );
}

#[test]
fn preflight_gate_blocks_unmanaged_mixed_unknown_inactive_and_non_systemd_dns_listeners_on_takeover()
 {
    use super::super::install_form::InstallForm;
    use super::super::preflight::{GateState, PreflightState, blocking_items};
    use crate::check::model::{
        CheckResult, PortInspection, PortListenerKind, PortListenerService, Status,
    };
    use crate::service::manager::ServiceManagerKind;
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let _territory = DaemonTerritory::new("gate-preflight-dns-unmanaged", true);

    let active_resolved_service = || {
        CheckResult::new("service.systemd_resolved", "systemd-resolved")
            .set(Status::Warning, "running", "systemd-resolved is active")
            .service_active(true)
    };

    // Even when systemd-resolved.service IS active, foreign (including independently launched
    // user.slice systemd-resolved), mixed, unknown, incomplete, or unattributed listeners block.
    let blocking_cases = [
        (
            "dnsmasq or user-session systemd-resolved",
            Some(PortInspection {
                complete: true,
                listeners: vec![PortListenerKind::Foreign],
            }),
        ),
        (
            "systemd-resolve and dnsmasq listening",
            Some(PortInspection {
                complete: true,
                listeners: vec![
                    PortListenerKind::HostService(PortListenerService::SystemdResolved),
                    PortListenerKind::Foreign,
                ],
            }),
        ),
        (
            "unknown owner",
            Some(PortInspection {
                complete: true,
                listeners: vec![PortListenerKind::Unreadable],
            }),
        ),
        (
            "incomplete socket inspection",
            Some(PortInspection {
                complete: false,
                listeners: vec![PortListenerKind::HostService(
                    PortListenerService::SystemdResolved,
                )],
            }),
        ),
        ("missing structured ownership", None),
    ];

    for (reason, inspection) in blocking_cases {
        let report = dns_report_with_service(reason, inspection, Some(active_resolved_service()));
        let mut app = ConsoleApp::new();
        app.menu_index = 1;
        app.focus = Focus::Panel;
        app.install = InstallForm::for_backend(Some(ServiceManagerKind::Systemd));
        app.preflight.state = PreflightState::Complete(report.clone());

        assert_eq!(
            app.preflight_gate(),
            GateState::Dialog,
            "port.dns ({reason}) must stay blocking during takeover"
        );
        assert_eq!(
            blocking_items(&report, true, Some(ServiceManagerKind::Systemd)),
            vec!["DNS port 53 - release DNS port 53"],
            "port.dns ({reason}) must appear in blocking_items"
        );
    }

    // When service.systemd_resolved is absent, Pass, Unknown, or inactive (enabled-only),
    // port.dns MUST fail closed and stay blocking even on systemd.
    let inactive_service_cases = [
        ("absent service.systemd_resolved", None),
        (
            "inactive service.systemd_resolved (Pass)",
            Some(
                CheckResult::new("service.systemd_resolved", "systemd-resolved")
                    .set(Status::Pass, "inactive", "not running")
                    .service_active(false),
            ),
        ),
        (
            "enabled-only service.systemd_resolved (Warning, active=false)",
            Some(
                CheckResult::new("service.systemd_resolved", "systemd-resolved")
                    .set(Status::Warning, "enabled", "enabled not running")
                    .service_active(false),
            ),
        ),
        (
            "unknown service.systemd_resolved (Unknown)",
            Some(
                CheckResult::new("service.systemd_resolved", "systemd-resolved").set(
                    Status::Unknown,
                    "unknown",
                    "query failed",
                ),
            ),
        ),
    ];
    for (label, service_check) in inactive_service_cases {
        let report = dns_report_with_service(
            "systemd-resolve listening",
            Some(systemd_resolved_dns_inspection()),
            service_check,
        );
        let mut app = ConsoleApp::new();
        app.menu_index = 1;
        app.focus = Focus::Panel;
        app.install = InstallForm::for_backend(Some(ServiceManagerKind::Systemd));
        app.preflight.state = PreflightState::Complete(report.clone());

        assert_eq!(
            app.preflight_gate(),
            GateState::Dialog,
            "port.dns must stay blocking for {label}"
        );
        assert_eq!(
            blocking_items(&report, true, Some(ServiceManagerKind::Systemd)),
            vec!["DNS port 53 - release DNS port 53"],
            "port.dns must appear in blocking_items for {label}"
        );
    }

    // Even active systemd-resolved stays blocking on non-systemd backends that do not stop it.
    let resolved_report = dns_report_with_service(
        "systemd-resolve listening",
        Some(systemd_resolved_dns_inspection()),
        Some(active_resolved_service()),
    );
    for backend in [ServiceManagerKind::Openrc, ServiceManagerKind::Sysvinit] {
        let mut app = ConsoleApp::new();
        app.menu_index = 1;
        app.focus = Focus::Panel;
        app.install = InstallForm::for_backend(Some(backend));
        app.preflight.state = PreflightState::Complete(resolved_report.clone());

        assert_eq!(
            app.preflight_gate(),
            GateState::Dialog,
            "systemd-resolved port.dns must stay blocking on {backend:?}"
        );
        assert_eq!(
            blocking_items(&resolved_report, true, Some(backend)),
            vec!["DNS port 53 - release DNS port 53"]
        );
    }
}
