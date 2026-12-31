use super::super::*;
use super::support::*;
use crate::commands::frontend::FrontendAction;
use crate::daemon_operations::{FrontendOperationMode, FrontendOperationRequest};
use crate::i18n::Language;
use ratatui::backend::TestBackend;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
#[test]
fn frontend_input_paste_tag_policy_and_confirmation_are_separate() {
    let _language = LanguageGuard::set(Language::En);
    let _territory = DaemonTerritory::new("frontend-input", false);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
    app.snapshot = installed_snapshot();
    app.focus = Focus::Panel;
    app.handle_key(key(KeyCode::Enter));
    assert!(app.editing_any_field());
    app.handle_key(key(KeyCode::F(2)));
    assert!(app.frontend.prerelease);
    app.handle_paste("https://github.com/demo/ui/releases/tag/v1\n");
    assert!(!app.frontend.prerelease);
    assert!(app.frontend.fields[0].ends_with("v1"));
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.frontend.editing);
    let preview = || frontend::Preview {
        request: FrontendOperationRequest {
            version: "1.2.3".into(),
            state_identity: "a".repeat(64),
            mode: FrontendOperationMode::Official {
                repository: None,
                expected_config_fingerprint: "a".repeat(64),
            },
        },
        text: "Service Workers".into(),
    };
    app.frontend.preview = Some(preview());
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    assert!(terminal_content(&terminal).contains("Service Workers"));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.frontend.preview.is_none());
    app.frontend.preview = Some(preview());
    let Some(ConsoleAction::Command { command }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected a frontend command");
    };
    assert!(crate::fullscreen_command(&command));
    assert!(matches!(
        command,
        Commands::Frontend(crate::commands::frontend::Frontend {
            action: FrontendAction::Confirmed(_)
        })
    ));
}
#[test]
fn frontend_and_overview_reload_on_reentry() {
    let territory = DaemonTerritory::new("frontend-reload", false);
    let mut app = ConsoleApp::new();
    app.snapshot = installed_snapshot();
    let index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
    app.menu_index = index;
    app.update();
    assert!(app.frontend.view.section.sources.is_empty());
    app.identity = vec!["stale".into()];
    app.menu_index = 0;
    app.update();
    assert!(app.identity.is_empty());
    std::fs::write(
        territory.path().join("config.toml"),
        r#"schema_version=1
[repository]
kind="github"
location="demo/repo"
[[frontend.sources]]
id="ui"
kind="github"
location="demo/ui"
"#,
    )
    .unwrap();
    app.menu_index = index;
    app.update();
    assert_eq!(app.frontend.view.section.sources[0].id, "ui");
}

#[test]
fn update_shows_nonofficial_and_api_warnings_and_preserves_selection() {
    let _language = LanguageGuard::set(Language::En);
    let _territory = DaemonTerritory::new("frontend-update", false);
    let mut app = update_ready_app();
    let mut r = resolved("1.0.0", "2.0.0");
    r.backend_warning = Some("Replace drifted backend".into());
    r.frontend_warning = Some("Outside API range".into());
    app.update.confirming = Some(r);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let text = terminal_content(&terminal);
    assert!(text.contains("drifted") && text.contains("Outside API range"));
    app.handle_key(key(KeyCode::Char('f')));
    let Some(ConsoleAction::Command {
        command: Commands::Update(args),
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!()
    };
    assert!(args.accept_custom_backend);
    assert!(args.confirmed.unwrap().official_frontend);
}

#[test]
fn register_select_and_remove_before_installation_are_configuration_only() {
    use KeyCode::{Char, Down, Enter, Esc, F, Up};
    let _territory = DaemonTerritory::new("frontend-edit", false);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
    app.snapshot = Snapshot::NotInstalled;
    app.focus = Focus::Panel;
    app.update();
    let press = |app: &mut ConsoleApp, keys: &[KeyCode]| {
        for code in keys {
            assert!(app.handle_key(key(*code)).is_none());
            app.update();
        }
    };
    press(&mut app, &[Enter]);
    app.handle_paste("demo/ui");
    press(&mut app, &[F(2), F(3)]);
    assert!(!app.frontend.editing);
    assert_eq!(app.frontend.view.section.sources[0].id, "ui");
    assert!(app.frontend.view.section.sources[0].prerelease);
    assert!(app.frontend.view.section.active.is_none());
    press(&mut app, &[Char('s'), Esc]);
    assert!(app.frontend.view.section.active.is_none());
    press(&mut app, &[Char('s'), Enter, Char('d'), Enter]);
    assert!(app.frontend.preview.is_none());
    assert_eq!(app.frontend.view.section.active.as_deref(), Some("ui"));
    press(&mut app, &[Up, Char('s'), Enter, Down, Char('d'), Enter]);
    assert!(app.frontend.view.section.sources.is_empty());
    assert!(
        crate::deployment::config::load_frontend()
            .unwrap()
            .is_none()
    );
}

#[test]
fn frontend_stale_editor_can_refresh_without_losing_input() {
    use KeyCode::{Enter, F};
    let _language = LanguageGuard::set(Language::En);
    let _territory = DaemonTerritory::new("frontend-conflict", false);
    let open = || {
        let mut app = ConsoleApp::new();
        app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
        app.snapshot = Snapshot::NotInstalled;
        app.focus = Focus::Panel;
        app.update();
        app.handle_key(key(Enter));
        app
    };
    let mut a = open();
    let mut b = open();
    a.handle_paste("org/one");
    b.handle_paste("org/two");
    a.handle_key(key(F(3)));
    b.handle_key(key(F(3)));
    assert!(b.frontend.editing);
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    terminal.draw(|f| render(f, &mut b)).unwrap();
    assert!(terminal_content(&terminal).contains("Frontend settings changed"));
    b.handle_key(key(F(5)));
    assert_eq!(b.frontend.fields[0], "org/two");
    b.handle_key(key(F(3)));
    assert_eq!(b.frontend.view.section.sources.len(), 2);
    assert_eq!(b.frontend.view.section.sources[0].id, "one");
    assert_eq!(b.frontend.view.section.sources[1].id, "two");
}

#[cfg(target_os = "linux")]
#[test]
fn managed_frontend_unavailable_does_not_display_official_or_allow_edits() {
    let _language = LanguageGuard::set(Language::En);
    let territory = DaemonTerritory::new("frontend-offline", true);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
    app.snapshot = Snapshot::NotInstalled;
    app.focus = Focus::Panel;
    app.update();
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.frontend.editing);
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let text = terminal_content(&terminal);
    assert!(!text.contains("Configured  official"));
    assert!(text.contains("Cannot reach the lkit configuration service"));
    assert!(!territory.path().join("config.toml").exists());
}

#[test]
fn frontend_panel_handles_keys_when_snapshot_unavailable_and_ignores_ctrl_chars() {
    let _language = LanguageGuard::set(Language::En);
    let _territory = DaemonTerritory::new("frontend-unavailable", false);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Frontend).unwrap();
    app.snapshot = Snapshot::Unavailable("corrupt state".into());
    app.focus = Focus::Panel;
    app.update();

    // Enter must open the edit form even under Snapshot::Unavailable (matching render/update gates).
    app.handle_key(key(KeyCode::Enter));
    assert!(app.frontend.editing);

    // Ctrl+A / Alt+X must not leak printable characters into the input field.
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
    assert!(app.frontend.fields[0].is_empty());

    app.handle_key(key(KeyCode::Char('v')));
    assert_eq!(app.frontend.fields[0], "v");
}
