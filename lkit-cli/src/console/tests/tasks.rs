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

fn local_trial(root: &std::path::Path, id: &str) -> Snapshot {
    use crate::deployment::{root, state};
    use crate::workflows::status::TrialStatus;
    let root = root::normalize_install_root(root).unwrap();
    Snapshot::Trial(Box::new(TrialStatus {
        id: id.into(),
        committed: state::tests::valid_state(&root),
        candidate: state::tests::valid_state(&root),
        deadline: chrono::Utc::now() + chrono::Duration::minutes(5),
        same_boot: true,
        service_verified: true,
        frontend_verified: true,
    }))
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
fn reconnect_requires_a_new_decision_even_if_watch_skips_offline() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    for replacement in [true, false] {
        for kind in [Decision::Network, Decision::Trial] {
            for key in ['c', 'r'] {
                let mut app = ConsoleApp::new();
                let mut state = pending("same-tx").snapshot().unwrap().clone();
                let target = state.pending_confirmation.as_mut().unwrap();
                target.kind = kind;
                if kind == Decision::Trial {
                    target.phase = Phase::AwaitingTrialConfirmation;
                }
                state.daemon_id = "old".into();
                state.seq = 42;
                app.apply_feed(Feed::Live(Arc::new(state.clone())));
                if kind == Decision::Trial {
                    app.snapshot = local_trial(&work.0, "same-tx");
                }
                press(&mut app, KeyCode::F(4));
                press(&mut app, KeyCode::Char(key));
                if replacement {
                    state.daemon_id = "new".into();
                    state.seq = 1;
                } else {
                    state.connection_epoch += 1;
                }
                app.apply_feed(Feed::Polling(Arc::new(state.clone())));
                if kind == Decision::Trial {
                    app.snapshot = local_trial(&work.0, "same-tx");
                }
                assert!(press(&mut app, KeyCode::Enter).is_none());
                assert!(app.tasks.open);
                press(&mut app, KeyCode::Char(key));
                state.seq += 1;
                app.apply_feed(Feed::Live(Arc::new(state)));
                assert!(press(&mut app, KeyCode::Enter).is_some());
            }
        }
    }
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

#[test]
fn overview_restart_requires_confirmation_and_invalidates_it_on_disconnect_or_new_work() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = ConsoleApp::new();
    let installed = Feed::Live(Arc::new(State {
        deployment: crate::daemon_protocol::Deployment {
            version: Some("1.2.3".into()),
            service_active: Some(true),
            ..Default::default()
        },
        ..Default::default()
    }));
    app.focus = Focus::Panel;
    for replacement in [Feed::Offline, pending("tx")] {
        app.apply_feed(installed.clone());
        app.snapshot = installed_snapshot();
        assert!(press(&mut app, KeyCode::Char('r')).is_none());
        assert!(app.tasks.restart_prompt);
        app.apply_feed(replacement);
        assert!(!app.tasks.restart_prompt);
    }
    app.apply_feed(installed);
    app.snapshot = installed_snapshot();
    press(&mut app, KeyCode::Char('r'));
    assert!(press(&mut app, KeyCode::Esc).is_none());
    assert!(!app.tasks.restart_prompt);
    press(&mut app, KeyCode::Char('r'));
    assert!(matches!(
        press(&mut app, KeyCode::Enter),
        Some(ConsoleAction::Command {
            command: Commands::Service(_)
        })
    ));
}

fn completed(id: &str, kind: &str) -> crate::daemon_protocol::Task {
    crate::daemon_protocol::Task {
        operation_id: id.into(),
        kind: kind.into(),
        status: crate::daemon_operations::Status::Succeeded,
        stage: crate::daemon_operations::Stage::Finished,
        current_step: None,
        started_at: None,
        progress: None,
        available_actions: vec![],
        exit_code: Some(0),
        failure_code: None,
    }
}

#[test]
fn cancel_prompt_does_not_survive_daemon_replacement() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = ConsoleApp::new();
    let mut task = completed("same-id", "backup_create");
    task.status = crate::daemon_operations::Status::Queued;
    task.exit_code = None;
    task.available_actions = vec![Action::Cancel];
    let mut state = State {
        daemon_id: "old".into(),
        queued_count: 1,
        queued_operations: vec![task],
        ..Default::default()
    };
    app.apply_feed(Feed::Live(Arc::new(state.clone())));
    press(&mut app, KeyCode::F(4));
    press(&mut app, KeyCode::Char('x'));
    state.daemon_id = "new".into();
    app.apply_feed(Feed::Live(Arc::new(state)));
    // Esc exits the panel directly only if there is no cancellation prompt.
    press(&mut app, KeyCode::Esc);
    assert!(!app.tasks.open);
}

#[test]
fn short_finished_task_invalidates_restart_prompt() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = ConsoleApp::new();
    let mut state = State::default();
    state.deployment.version = Some("1.2.3".into());
    app.apply_feed(Feed::Live(Arc::new(state.clone())));
    app.snapshot = installed_snapshot();
    app.focus = Focus::Panel;
    press(&mut app, KeyCode::Char('r'));
    assert_eq!(app.hints(), crate::tr!("tasks.restart_keys"));
    state
        .recent_operations
        .push(completed("elsewhere", "service_restart"));
    app.apply_feed(Feed::Live(Arc::new(state)));
    assert!(!app.tasks.restart_prompt);
}

#[test]
fn shared_backup_refresh_skips_local_receipt_and_preserves_selection() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let mut app = backup_ready_app();
    let mock = Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();
    let mut state = State::default();
    app.apply_feed(Feed::Live(Arc::new(state.clone())));
    app.snapshot = installed_snapshot();
    app.backup.stale = false;
    app.backup.last_mutation = Some("local".into());
    app.backup.selected = 1;
    state
        .recent_operations
        .push(completed("local", "backup_delete"));
    app.apply_feed(Feed::Live(Arc::new(state.clone())));
    assert!(!app.backup.stale);
    for (id, status) in [
        ("failed", crate::daemon_operations::Status::Failed),
        ("cancelled", crate::daemon_operations::Status::Cancelled),
    ] {
        let mut task = completed(id, "backup_create");
        task.status = status;
        state.recent_operations.push(task);
        app.apply_feed(Feed::Live(Arc::new(state.clone())));
        assert!(!app.backup.stale);
    }
    state
        .recent_operations
        .push(completed("other", "repair_binary"));
    app.apply_feed(Feed::Live(Arc::new(state)));
    assert!(app.backup.stale);
    app.backup.poll(&mut app.notice, true);
    app.backup.start();
    let sender = mock.list_sender();
    app.backup.stale = true;
    app.backup.poll(&mut app.notice, true);
    let mut first = sample_backup_entry();
    first.path = "new.lkb".into();
    sender.send(Ok(vec![first, sample_backup_entry()])).unwrap();
    app.backup.poll(&mut app.notice, true);
    assert_eq!(app.backup.selected, 2);
    app.backup_menu_active = true;
    app.update();
    app.update();
    assert!(!app.backup.stale);
    mock.list_sender()
        .send(Ok(vec![sample_backup_entry()]))
        .unwrap();
    app.update();
    assert_eq!(app.backup.selected, 1);
    app.backup.stale = true;
    app.update();
    app.update();
    mock.list_sender().send(Err("busy".into())).unwrap();
    app.update();
    app.backup.start();
    mock.list_sender()
        .send(Ok(vec![sample_backup_entry()]))
        .unwrap();
    app.update();
    assert_eq!(app.backup.selected, 0);
}

#[test]
fn trial_confirmation_does_not_follow_a_replacement_transaction() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let mut app = ConsoleApp::new();
    let trial = |id| {
        let mut s = pending(id).snapshot().unwrap().clone();
        let p = s.pending_confirmation.as_mut().unwrap();
        p.kind = Decision::Trial;
        p.phase = Phase::AwaitingTrialConfirmation;
        Feed::Live(Arc::new(s))
    };
    app.apply_feed(trial("trial-a"));
    app.snapshot = local_trial(&work.0, "trial-a");
    press(&mut app, KeyCode::F(4));
    press(&mut app, KeyCode::Char('c'));
    app.apply_feed(trial("trial-b"));
    app.snapshot = local_trial(&work.0, "trial-b");
    assert!(press(&mut app, KeyCode::Enter).is_none());
    for key in ['c', 'r'] {
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::F(4));
        press(&mut app, KeyCode::Char(key));
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(ConsoleAction::Command {
                command: Commands::Custom(_)
            })
        ));
    }
}

#[test]
fn trial_screen_requires_a_live_matching_decision_and_resets_on_disconnect() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    let local = || local_trial(&work.0, "trial-a");
    let mut s = pending("trial-a").snapshot().unwrap().clone();
    let p = s.pending_confirmation.as_mut().unwrap();
    p.kind = Decision::Trial;
    p.phase = Phase::AwaitingTrialConfirmation;
    app.apply_feed(Feed::Live(Arc::new(s.clone())));
    app.snapshot = local();
    press(&mut app, KeyCode::Down);
    assert_eq!(app.takeover_choice, 1);
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    press(&mut app, KeyCode::F(4));
    for service_verified in [false, true] {
        app.snapshot = local();
        press(&mut app, KeyCode::Char('c'));
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        assert!(terminal_content(&terminal).contains("Keep this trial version?"));
        // A fresh local inspection can veto a cached daemon hint.
        let Snapshot::Trial(t) = &mut app.snapshot else {
            unreachable!()
        };
        t.service_verified = service_verified;
        t.frontend_verified = !service_verified;
        app.update();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let view = terminal_content(&terminal);
        assert!(view.contains("R Roll back"), "{view}");
        assert!(!view.contains("Keep trial version") && !view.contains("Keep this trial"));
        press(&mut app, KeyCode::Char('c'));
        assert!(press(&mut app, KeyCode::Enter).is_none());
    }
    press(&mut app, KeyCode::Char('r'));
    let Snapshot::Trial(t) = &mut app.snapshot else {
        unreachable!()
    };
    t.deadline = chrono::Utc::now();
    app.update();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let view = terminal_content(&terminal);
    assert!(!view.contains("Restore the previous version?") && !view.contains("R Roll back"));
    assert!(press(&mut app, KeyCode::Enter).is_none());
    press(&mut app, KeyCode::Esc);
    app.snapshot = local();
    let p = s.pending_confirmation.as_mut().unwrap();
    p.available_actions.clear();
    assert!(p.summary().contains("Waiting"));
    for feed in [
        Feed::Offline,
        Feed::Connecting,
        pending("trial-a"),
        Feed::Live(Arc::new(s)),
    ] {
        app.apply_feed(feed);
        app.snapshot = local();
        press(&mut app, KeyCode::Down);
        assert_eq!(app.takeover_choice, 0);
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let view = terminal_content(&terminal);
        assert!(
            view.contains("F4") && view.contains("Decision unavailable"),
            "{view}"
        );
        assert!(!view.contains("Keep trial build") && !view.contains("Roll back now"));
        app.takeover_choice = 1;
        assert!(press(&mut app, KeyCode::Enter).is_none());
        app.takeover_choice = 0;
    }
}

#[test]
fn overview_distinguishes_service_and_api_failures_and_recovers_in_place() {
    use crate::daemon_client::readiness::Problem;
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.focus = Focus::Panel;
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    for fault in [
        Problem::Stopped,
        Problem::Unavailable,
        Problem::Incompatible,
    ] {
        app.apply_feed(Feed::Fault(fault));
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let view = terminal_content(&terminal);
        assert!(view.contains(&fault.label()), "{view}");
        assert_eq!(
            view.contains("[ Deploy the lkit daemon ]"),
            fault == Problem::Stopped,
            "{view}"
        );
        assert!(!view.contains("daemon: running"));
        if fault != Problem::Stopped {
            press(&mut app, KeyCode::Enter);
            assert!(!app.deploy_daemon_confirming && !app.show_psk);
            press(&mut app, KeyCode::F(4));
            terminal.draw(|frame| render(frame, &mut app)).unwrap();
            assert!(terminal_content(&terminal).contains("lkit self restart"));
            press(&mut app, KeyCode::Esc);
        }
    }
    app.apply_feed(Feed::Live(Arc::new(State::default())));
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let view = terminal_content(&terminal);
    assert!(view.contains("daemon: running"), "{view}");
    assert!(!view.contains("lkit self restart"));
}

#[test]
fn apply_feed_moves_focus_off_disabled_menu_when_daemon_blocks_mutations() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.snapshot = Snapshot::NotInstalled;
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Install).unwrap();
    app.focus = Focus::Panel;

    // When daemon reports a pending confirmation, Install becomes disabled; apply_feed
    // must pull cursor and focus back to Overview/Navigation instead of leaving
    // the user stranded on a disabled panel.
    app.apply_feed(pending("network-a"));
    assert_eq!(app.menu(), Menu::Overview);
    assert_eq!(app.focus, Focus::Navigation);
}

#[test]
fn dropped_feed_sender_transitions_live_to_offline_once() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    let (tx, rx) = tokio::sync::watch::channel(Feed::Connecting);
    tx.send(Feed::Live(Arc::new(State::default()))).unwrap();
    let mut feed = Some(rx);

    poll_feed(&mut app, &mut feed);
    assert!(feed.is_some());
    assert!(matches!(app.tasks.feed, Some(Feed::Live(_))));

    drop(tx);
    poll_feed(&mut app, &mut feed);
    assert!(feed.is_none(), "dropped sender must clear feed receiver");
    assert_eq!(app.tasks.feed, Some(Feed::Offline));

    // Subsequent ticks must be no-ops rather than re-applying stale Live state.
    poll_feed(&mut app, &mut feed);
    assert_eq!(app.tasks.feed, Some(Feed::Offline));
}

#[test]
fn apply_feed_menu_bounce_clears_update_and_reinit_confirmation_modals() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.snapshot = Snapshot::Installed {
        version: "1.0.0".into(),
        manager: "systemd",
        initialized: true,
    };
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Reinit).unwrap();
    app.focus = Focus::Panel;
    app.reinit.confirming = true;

    // Pending confirmation disables Reinit; apply_feed must bounce back to
    // Overview/Navigation AND clear stale confirmation state.
    app.apply_feed(pending("network-a"));
    assert_eq!(app.menu(), Menu::Overview);
    assert_eq!(app.focus, Focus::Navigation);
    assert!(!app.reinit.confirming);
}
