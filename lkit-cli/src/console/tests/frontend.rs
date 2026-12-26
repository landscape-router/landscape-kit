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
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(ConsoleAction::Command {
            command: Commands::Frontend(crate::commands::frontend::Frontend {
                action: FrontendAction::Confirmed(_)
            })
        })
    ));
}
#[test]
fn update_shows_nonofficial_and_api_warnings_and_preserves_selection() {
    let _language = LanguageGuard::set(Language::En);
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
