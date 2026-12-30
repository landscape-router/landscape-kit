use super::super::*;
use super::support::*;
use crate::commands::network::NetworkAction;
use crate::daemon_client::Feed;
use crate::daemon_protocol::{Action, Decision, Pending, Snapshot as State};
use crate::deployment::{layout, transaction::Phase};
use crate::i18n::Language;
use ratatui::backend::TestBackend;
use std::sync::Arc;

fn pending(id: &str) -> Feed {
    Feed::Polling(Arc::new(State {
        pending_confirmation: Some(Pending {
            kind: Decision::Network,
            transaction_id: id.into(),
            operation_id: Some("restore-a".into()),
            phase: Phase::AwaitingNetworkConfirmation,
            deadline: chrono::Utc::now() + chrono::Duration::minutes(2),
            restore: true,
            management_address: None,
            target_version: None,
            available_actions: vec![Action::Confirm, Action::Rollback],
        }),
        ..Default::default()
    }))
}

fn press(app: &mut ConsoleApp, code: KeyCode) -> Option<ConsoleAction> {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn overview_and_details_preserve_a_draft_and_bind_the_visible_transaction() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.apply_feed(pending("network-a"));
    let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let view = terminal_content(&terminal);
    assert!(
        view.contains("Verify network access") && view.contains("F4"),
        "{view}"
    );
    app.menu_index = 1;
    app.focus = Focus::Panel;
    app.install.editing = true;
    app.install.version = "v0.25".into();
    press(&mut app, KeyCode::F(4));
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let view = terminal_content(&terminal);
    assert!(
        view.contains("network-a") && view.contains("R Roll back"),
        "{view}"
    );
    app.handle_paste("overwrite");
    press(&mut app, KeyCode::Char('r'));
    app.apply_feed(pending("network-b"));
    assert!(press(&mut app, KeyCode::Enter).is_none());
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.install.version, "v0.25");
    assert!(app.install.editing && app.focus == Focus::Panel);
    press(&mut app, KeyCode::F(4));
    press(&mut app, KeyCode::Char('r'));
    let Some(ConsoleAction::Command {
        command: Commands::Network(network),
    }) = press(&mut app, KeyCode::Enter)
    else {
        panic!("expected rollback")
    };
    assert_eq!(network.expected_transaction(), Some("network-b"));
    assert!(matches!(
        network.action,
        NetworkAction::Rollback {
            automatic: false,
            ..
        }
    ));
}

#[test]
fn disconnect_and_expiry_cannot_confirm_stale_target() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = ConsoleApp::new();
    app.apply_feed(pending("tx"));
    press(&mut app, KeyCode::F(4));
    press(&mut app, KeyCode::Char('c'));
    app.apply_feed(Feed::Offline);
    assert!(press(&mut app, KeyCode::Enter).is_none());
    let Feed::Polling(mut expired) = pending("tx") else {
        unreachable!()
    };
    Arc::make_mut(&mut expired)
        .pending_confirmation
        .as_mut()
        .unwrap()
        .deadline = chrono::Utc::now();
    app.apply_feed(Feed::Live(expired));
    press(&mut app, KeyCode::Char('c'));
    assert!(press(&mut app, KeyCode::Enter).is_none());
}

#[test]
fn f4_works_before_first_frame_but_decisions_wait_for_daemon() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = ConsoleApp::new();
    app.snapshot = pending_takeover_snapshot();
    app.apply_feed(Feed::Connecting);
    assert!(!app.takeover_confirm_allowed());
    press(&mut app, KeyCode::F(4));
    assert!(app.tasks.open);
    press(&mut app, KeyCode::Char('c'));
    app.apply_feed(pending("tx-1"));
    assert!(press(&mut app, KeyCode::Enter).is_none());
    press(&mut app, KeyCode::Char('c'));
    let Some(ConsoleAction::Command {
        command: Commands::Network(network),
    }) = press(&mut app, KeyCode::Enter)
    else {
        panic!("expected network confirmation")
    };
    assert_eq!(network.expected_transaction(), Some("tx-1"));
}
