use super::super::network_wizard::*;
use super::super::*;
use super::support::*;
use crate::i18n::Language;
use crate::network::config::{DEFAULT_MANAGEMENT_CIDR, NetworkMode};
use crate::network::discovery::Interface;
use ratatui::backend::TestBackend;

#[test]
fn network_wizard_is_full_screen_and_supports_keyboard_selection() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Select the WAN interface"));
    assert!(content.contains("not found"));
    assert!(!content.contains("Navigation"));

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().selected_wan().name,
        "ens33"
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert_eq!(wizard.focus, 0);
    assert_eq!(wizard.wan_mode, WanMode::Dhcp);
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().wan_mode,
        WanMode::Static
    );
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().wan_mode, WanMode::Dhcp);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 1);
    assert!(!wizard.editing);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().step, WizardStep::Lan);
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().lan_selected[0]);
}

#[test]
fn network_wizard_dhcp_panel_highlights_confirm_button_on_focus() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert_eq!(wizard.focus, 0);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 1);
    assert!(!wizard.editing);

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("> [ Confirm and continue ]"));
}

#[test]
fn network_wizard_builds_wan_only_dhcp_plan_without_lan() {
    let mut wizard = NetworkWizard {
        interfaces: vec![Interface {
            name: "ens32".into(),
            mac: "00:0c:29:a4:09:08".into(),
            operstate: "up".into(),
            addresses: Vec::new(),
        }],
        routes: Vec::new(),
        wan: 0,
        step: WizardStep::Lan,
        wan_mode: WanMode::Dhcp,
        address: String::new(),
        gateway: String::new(),
        focus: 0,
        lan_candidates: Vec::new(),
        lan_cursor: 0,
        lan_selected: Vec::new(),
        management: DEFAULT_MANAGEMENT_CIDR.into(),
        dhcp_start: String::new(),
        dhcp_end: String::new(),
        editing: false,
        cancel_confirming: false,
        error: None,
    };
    let plan = wizard.plan().unwrap();
    assert!(matches!(plan.mode, NetworkMode::WanDhcp { .. }));
    wizard.set_wan(0);
    assert!(wizard.lan_candidates.is_empty());
}

#[test]
fn network_wizard_prefills_static_from_discovery() {
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(routes_armed_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert_eq!(wizard.wan_mode, WanMode::Static);
    assert_eq!(wizard.address, "10.1.1.105/24");
    assert_eq!(wizard.gateway, "10.1.1.1");
}

#[test]
fn network_wizard_defaults_to_dhcp_without_complete_static_pair() {
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert_eq!(wizard.wan_mode, WanMode::Dhcp);
    assert!(wizard.address.is_empty());
    assert!(wizard.gateway.is_empty());
}

#[test]
fn network_wizard_wan_config_edits_static_fields_and_validates() {
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(routes_armed_wizard());
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert!(wizard.editing);
    assert_eq!(wizard.focus, 1);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().focus, 2);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().focus, 1);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 2);
    assert!(wizard.editing);

    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::WanConfig);
    assert!(wizard.editing);
    assert!(!app.notice.is_empty());

    app.network_wizard.as_mut().unwrap().gateway = "10.1.1.1".into();
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 3);
    assert!(!wizard.editing);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::Lan);
    assert!(!wizard.editing);
}

#[test]
fn network_wizard_confirm_requires_enter_to_start() {
    let _territory = DaemonTerritory::new("wizard-confirm", true);
    let mut app = ConsoleApp::new();
    app.install.password = "Secret123".into();
    app.install.password_confirmation = "Secret123".into();
    app.network_wizard = Some(sample_network_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::Confirm
    );

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().step, WizardStep::Lan);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::Confirm
    );
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(ConsoleAction::Command { .. })
    ));
    assert!(app.network_wizard.is_none());
}

#[test]
fn network_wizard_lan_dhcp_edits_all_fields_on_one_page() {
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::LanDhcp);
    assert!(wizard.editing);
    assert_eq!(wizard.focus, 0);
    assert_eq!(wizard.dhcp_start, "192.168.10.100");
    assert_eq!(wizard.dhcp_end, "192.168.10.255");

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.network_wizard.as_mut().unwrap().dhcp_start = "192.168.10.150".into();
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 2);
    assert!(wizard.editing);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.focus, 3);
    assert!(!wizard.editing);

    let plan = wizard.plan().unwrap();
    assert!(matches!(plan.mode, NetworkMode::RoutedLan { .. }));

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::Confirm
    );
}

#[test]
fn network_wizard_first_page_esc_opens_cancel_confirmation() {
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().cancel_confirming);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.network_wizard.as_ref().unwrap().cancel_confirming);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.network_wizard.is_none());

    app.network_wizard = Some(sample_network_wizard());
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::Wan);
    assert!(!wizard.cancel_confirming);
}

#[test]
fn wizard_cancel_confirmation_fits_on_narrow_terminals() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.network_wizard = Some(sample_network_wizard());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().cancel_confirming);

    let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("Cancel wizard") && content.contains("Esc continue wizard"),
        "the cancel dialog must show its title and the full hint line without truncation"
    );
}

#[test]
fn wizard_render_shows_gateway_and_confirm_summary() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    let mut app = ConsoleApp::new();
    app.install.password = "Secret123".into();
    app.install.password_confirmation = "Secret123".into();
    app.network_wizard = Some(routes_armed_wizard());

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("10.1.1.105/24"));
    assert!(content.contains("gw 10.1.1.1"));

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::WanConfig
    );
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("WAN IPv4 mode"));
    assert!(content.contains("[ Static ]"));
    assert!(content.contains("[ DHCP client ]"));
    assert!(content.contains("Confirm and continue"));

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::Confirm
    );

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm network takeover plan"));
    assert!(content.contains("ens32"));
    assert!(content.contains("00:0c:29:a4:09:08"));
    assert!(content.contains("10.1.1.105/24"));
    assert!(content.contains("WAN-only"));
    assert!(content.contains("Exclusive stops host network managers"));
    assert!(content.contains("systemd-resolved and firewalld"));
    assert!(!content.contains("Selected LAN interfaces"));
}

#[test]
fn confirm_shows_the_scope_and_dispatches_the_same_plan_and_mode() {
    use crate::commands::install::NetworkTakeover;
    let _language = LanguageGuard::set(Language::En);
    let territory = DaemonTerritory::new("wizard-scope", true);
    for (mode, description) in [
        (
            NetworkTakeover::Auto,
            "Auto takes over selected interfaces only",
        ),
        (
            NetworkTakeover::Interfaces,
            "Interfaces mode leaves unselected interfaces",
        ),
        (
            NetworkTakeover::Exclusive,
            "Exclusive stops host network managers",
        ),
    ] {
        let mut app = ConsoleApp::new();
        app.install.network_takeover = Some(mode);
        app.install.install_dir = territory.path().join("landscape").display().to_string();
        app.install.password = "Secret123".into();
        app.install.password_confirmation = app.install.password.clone();
        let mut wizard = sample_network_wizard();
        wizard.apply_wan_selection();
        wizard.step = WizardStep::Confirm;
        let expected = wizard.plan().unwrap();
        app.network_wizard = Some(wizard);

        let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let content = terminal_content(&terminal);
        assert!(content.contains(description));
        assert!(content.contains("systemd-resolved and firewalld"));
        let Some(ConsoleAction::Command {
            command: Commands::Install(install),
        }) = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        else {
            panic!("confirmation must dispatch an install");
        };
        assert_eq!(install.network_takeover, Some(mode));
        assert!(!install.takeover_network);
        assert_eq!(install.network_plan.as_ref(), Some(&expected));
    }
}

#[test]
fn wizard_renders_validation_error_in_footer_and_clears_on_navigation_or_edit() {
    let _territory = DaemonTerritory::new("wizard-validation", false);
    let _language = LanguageGuard::set(Language::En);
    let mut wizard = sample_network_wizard();
    wizard.interfaces[0].addresses = vec!["192.168.10.20/24".parse().unwrap()];
    wizard.routes = vec![crate::network::discovery::DefaultRoute {
        iface: "ens32".into(),
        gateway: "192.168.10.254".parse().unwrap(),
    }];

    let mut app = ConsoleApp::new();
    app.install.password = "Secret123".into();
    app.install.password_confirmation = "Secret123".into();
    app.network_wizard = Some(wizard);

    // Wan -> WanConfig (Static 192.168.10.20/24 gw 192.168.10.254) -> Lan
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.network_wizard.as_ref().unwrap().step, WizardStep::Lan);

    // Select ens33 as LAN -> LanDhcp (default 192.168.10.1/24 overlaps WAN) -> Confirm
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::LanDhcp
    );
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::Confirm
    );

    // Confirming an overlapping WAN/LAN plan keeps the wizard open and renders the error.
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
    let wizard = app.network_wizard.as_ref().unwrap();
    assert_eq!(wizard.step, WizardStep::Confirm);
    assert!(
        wizard
            .error
            .as_deref()
            .is_some_and(|error| error.contains("WAN and LAN subnets must not overlap"))
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("WAN and LAN subnets must not overlap"),
        "wizard footer must display the validation error:\n{content}"
    );

    // Narrow minimum terminal (72x18) wraps the error cleanly without dropping the reason or hints.
    let mut narrow = Terminal::new(TestBackend::new(72, 18)).unwrap();
    narrow.draw(|frame| render(frame, &mut app)).unwrap();
    let narrow_content = terminal_content(&narrow);
    let collapsed = narrow_content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        collapsed.contains("WAN and LAN subnets must not overlap")
            && narrow_content.contains("Enter start installation"),
        "narrow wizard footer must render wrapped validation error and hints:\n{narrow_content}"
    );

    // Navigating back clears the error from state and rendered frame.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.network_wizard.as_ref().unwrap().step,
        WizardStep::LanDhcp
    );
    assert!(app.network_wizard.as_ref().unwrap().error.is_none());
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    assert!(!terminal_content(&terminal).contains("WAN and LAN subnets must not overlap"));

    // Field edit validation error also renders in the wizard footer and clears on edit.
    let wizard = app.network_wizard.as_mut().unwrap();
    wizard.focus = 0;
    wizard.editing = true;
    wizard.management = "not-a-cidr".into();
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().error.is_some());
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    assert!(terminal_content(&terminal).contains("address/prefix"));

    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().error.is_none());

    // Pasting into an edited field after a validation error also clears the stale error.
    let wizard = app.network_wizard.as_mut().unwrap();
    wizard.management = "still-bad".into();
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.network_wizard.as_ref().unwrap().error.is_some());
    app.handle_paste("192.168.20.1/24");
    let wizard = app.network_wizard.as_ref().unwrap();
    assert!(wizard.error.is_none());
    assert!(wizard.management.contains("192.168.20.1/24"));
}
