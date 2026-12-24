use super::super::*;
use super::support::*;

use super::super::update::*;
use super::super::widgets::*;
use crate::commands::lkit_self::ResolvedSelfUpdate;
use crate::deployment::config::RepositorySourceKind;
use crate::i18n::Language;
use ratatui::backend::TestBackend;

#[test]
fn update_panel_renders_current_version_and_form() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = update_ready_app();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("[Landscape] Current version  1.2.3"));
    assert!(content.contains(&format!(
        "[Landscape-kit] Current version  {}",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(content.contains("Target"));
    assert!(content.contains("Landscape"));
    assert!(content.contains("latest"));
    assert!(content.contains("Current source (http: https://example.com/releases/)"));
    assert!(content.contains("[ Start update ]"));
}

#[test]
fn update_menu_without_installation_shows_requirements() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.menu_index = 3;
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Landscape is not installed"));
    assert!(content.contains("Update requires an existing installation"));
}

#[test]
fn update_panel_navigation_edits_version_and_repository_url_for_all_sources() {
    let mut app = update_ready_app();
    assert_eq!(app.update.selected, UpdateField::Version);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Repository);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::RepositoryUrl);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Start);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::RepositoryUrl);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Repository);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Version);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Target);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.update.selected, UpdateField::Version);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.update.editing);
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(app.update.version, "latest1.2");
    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(app.update.version, "latest1.");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.update.editing);

    app.update.selected = UpdateField::RepositoryUrl;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.update.editing);
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert!(app.update.repository_url.is_empty());
    app.handle_paste("https://gh-proxy.org/https://github.com/owner/repo");
    assert_eq!(
        app.update.repository_url,
        "https://gh-proxy.org/https://github.com/owner/repo"
    );
    assert_eq!(app.exit_state, ExitState::Idle);
}

#[test]
fn update_target_switch_prefills_lkit_repository_url() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = update_ready_app();
    app.update.selected = UpdateField::Target;
    assert_eq!(app.update.target, UpdateTarget::Landscape);
    assert_eq!(app.update.repository_url, "https://example.com/releases/");

    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.target, UpdateTarget::Lkit);
    assert_eq!(
        app.update.repository_url,
        crate::release::repository::github::web_url(crate::commands::lkit_self::LKIT_REPOSITORY)
    );
    let lkit_url = app.update.repository_url.clone();
    app.update.selected = UpdateField::RepositoryUrl;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.update.editing);
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.handle_paste("https://gh-proxy.org/https://github.com/owner/lkit");
    assert_eq!(
        app.update.repository_url,
        "https://gh-proxy.org/https://github.com/owner/lkit"
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    app.update.selected = UpdateField::Target;
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.update.target, UpdateTarget::Landscape);
    assert_eq!(app.update.repository_url, "https://example.com/releases/");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.update.target, UpdateTarget::Lkit);
    assert_eq!(app.update.repository_url, lkit_url);
}

#[test]
fn update_lkit_resolution_branches_confirm_and_dispatch() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = update_ready_app();
    let mock = std::sync::Arc::new(MockUpdateOps::manual());
    app.update.ops = mock.clone();
    app.update.target = UpdateTarget::Lkit;
    app.update.repository_url = "https://gh-proxy.org/https://github.com/owner/lkit".into();
    app.update.version = "latest".into();
    app.update.selected = UpdateField::Start;
    let mut notice = Notice::Ready;

    app.start_update_resolution().unwrap();
    assert!(app.update.lkit_resolving.is_some());
    mock.resolve_self_sender()
        .send(Ok(ResolvedSelfUpdate {
            current: semver::Version::new(0, 6, 2),
            target: semver::Version::new(0, 7, 0),
            repository: "https://gh-proxy.org/https://github.com/owner/lkit".into(),
        }))
        .unwrap();
    app.update.poll(&mut notice);
    assert!(app.update.lkit_resolving.is_none());
    assert!(app.update.lkit_confirming.is_some());
    assert!(notice.is_empty());

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm update"));
    assert!(content.contains("0.6.2 -> target 0.7.0"));
    assert!(content.contains("https://gh-proxy.org/https://github.com/owner/lkit"));
    assert!(content.contains("atomically replaces"));
    assert!(content.contains("/usr/local/bin/lkit"));
    assert!(content.contains("Ctrl+C Exit  Enter Update  Esc Cancel"));

    let action = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    let ConsoleAction::Command { command } = action else {
        panic!("expected lkit update command");
    };
    let Commands::Self_(self_command) = command else {
        panic!("expected self upgrade command");
    };
    let crate::commands::lkit_self::SelfAction::Upgrade(args) = self_command.action else {
        panic!("expected self upgrade action");
    };
    assert_eq!(args.version.as_deref(), Some("v0.7.0"));
    assert!(!args.include_prerelease);
    assert_eq!(
        args.repository_url.as_deref(),
        Some("https://gh-proxy.org/https://github.com/owner/lkit")
    );
    assert!(app.update.lkit_confirming.is_none());

    app.update.apply_self_resolution(
        &mut notice,
        ResolvedSelfUpdate {
            current: semver::Version::new(0, 7, 0),
            target: semver::Version::new(0, 7, 0),
            repository: "https://github.com/owner/lkit".into(),
        },
    );
    assert!(notice.contains("already up to date"));
    assert!(app.update.lkit_confirming.is_none());

    notice = Notice::Ready;
    app.update.apply_self_resolution(
        &mut notice,
        ResolvedSelfUpdate {
            current: semver::Version::new(0, 7, 0),
            target: semver::Version::new(0, 6, 0),
            repository: "https://github.com/owner/lkit".into(),
        },
    );
    assert!(notice.contains("downgrading"));
    assert!(app.update.lkit_confirming.is_none());
}

#[test]
fn update_lkit_rejects_invalid_repository_url_before_resolving() {
    let mut app = update_ready_app();
    let mock = std::sync::Arc::new(MockUpdateOps::manual());
    app.update.ops = mock;
    app.update.target = UpdateTarget::Lkit;
    app.update.repository_url = "https://gh-proxy.org/http://github.com/owner/lkit".into();
    app.update.selected = UpdateField::Start;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.update.lkit_resolving.is_none());
    assert!(matches!(app.notice, Notice::Error(_)));
}

#[test]
fn update_repository_switch_prefills_and_validates_each_url() {
    let mut app = update_ready_app();
    app.update.selected = UpdateField::Repository;

    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Github);
    assert_eq!(
        app.update.repository_url,
        crate::release::repository::github::web_url(
            crate::release::repository::github::DEFAULT_REPOSITORY
        )
    );

    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Mirror);
    assert_eq!(
        app.update.repository_url,
        crate::deployment::plan::DEFAULT_HTTP_MIRROR
    );

    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Custom);
    assert_eq!(
        app.update.repository_url,
        crate::deployment::plan::DEFAULT_HTTP_MIRROR
    );

    let proxied = "https://gh-proxy.org/https://github.com/owner/repo";
    app.update.repository = UpdateRepositoryMode::Github;
    app.update.repository_url = proxied.into();
    assert_eq!(
        app.update.repository_choice().unwrap(),
        crate::deployment::plan::RepositoryChoice::Github(proxied.into())
    );

    app.update.repository_url = "https://gh-proxy.org/http://github.com/owner/repo".into();
    assert!(app.update.repository_choice().is_err());

    app.update.repository = UpdateRepositoryMode::Mirror;
    app.update.repository_url = "not a url".into();
    assert!(app.update.repository_choice().is_err());

    app.update.repository = UpdateRepositoryMode::Custom;
    app.update.repository_url = "https://mirror.example/releases/".into();
    assert_eq!(
        app.update.repository_choice().unwrap(),
        crate::deployment::plan::RepositoryChoice::Http("https://mirror.example/releases/".into())
    );
}

#[test]
fn update_repository_cycles_within_available_options() {
    let mut app = update_ready_app();
    app.update.selected = UpdateField::Repository;
    app.update.repository = UpdateRepositoryMode::Current;

    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Github);
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Mirror);
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Custom);
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.update.repository, UpdateRepositoryMode::Current);

    app.update.current_source = None;
    app.update.repository = UpdateRepositoryMode::Current;
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.update.repository,
        UpdateRepositoryMode::Github,
        "Current must not be reachable without a config source"
    );
}

#[test]
fn update_resolution_branches_like_the_update_command() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = update_ready_app();
    let mut notice = Notice::Ready;

    app.update
        .apply_resolution(&mut notice, resolved("1.2.3", "1.2.3"));
    assert!(notice.contains("already up to date"));
    assert!(app.update.confirming.is_none());

    notice = Notice::Ready;
    app.update
        .apply_resolution(&mut notice, resolved("1.2.4", "1.2.3"));
    assert!(notice.contains("downgrading"));
    assert!(app.update.confirming.is_none());

    notice = Notice::Ready;
    app.update
        .apply_resolution(&mut notice, resolved("1.2.3", "1.2.4"));
    assert!(notice.is_empty(), "an upgrade must not set the notice");
    let confirming = app.update.confirming.as_ref().unwrap();
    assert_eq!(confirming.current.to_string(), "1.2.3");
    assert_eq!(confirming.target.to_string(), "1.2.4");
}

#[test]
fn update_confirmation_builds_console_confirmed_command() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = update_ready_app();
    app.update.confirming = Some(resolved("1.2.3", "1.2.4"));

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm update"));
    assert!(content.contains("Confirm update"));
    assert!(content.contains("1.2.3 -> target 1.2.4"));
    assert!(content.contains("Ctrl+C Exit  Enter Update  Esc Cancel"));

    let action = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    let ConsoleAction::Command { command } = action else {
        panic!("expected update command");
    };
    let Commands::Update(update) = command else {
        panic!("expected update request");
    };
    assert_eq!(update.version.as_deref(), Some("1.2.4"));
    assert!(
        update.repository.is_none(),
        "Current source must not forward --repository"
    );
    assert!(
        update.console_confirmed,
        "the console must mark the update as confirmed so no TTY prompt appears"
    );
    assert_eq!(update.confirmed.unwrap(), resolved("1.2.3", "1.2.4"));
}

#[test]
fn update_dispatch_uses_resolved_context_not_mutable_form_fields() {
    let mut app = update_ready_app();
    for mode in [
        UpdateRepositoryMode::Current,
        UpdateRepositoryMode::Github,
        UpdateRepositoryMode::Mirror,
        UpdateRepositoryMode::Custom,
    ] {
        app.update.confirming = Some(resolved("1.2.3", "1.2.4"));
        app.update.repository = mode;
        app.update.version = "latest".into();
        app.update.repository_url = "https://changed.example/".into();
        let ConsoleAction::Command {
            command: Commands::Update(update),
        } = app.update_action()
        else {
            panic!("expected update");
        };
        assert_eq!(update.confirmed, Some(resolved("1.2.3", "1.2.4")));
        assert_eq!(update.version.as_deref(), Some("1.2.4"));
    }
}
#[test]
fn editing_or_new_resolution_invalidates_confirmation() {
    let mut app = update_ready_app();
    app.update.confirming = Some(resolved("1.2.3", "1.2.4"));
    app.update.change(true);
    assert!(app.update.confirming.is_none());
    app.update.confirming = Some(resolved("1.2.3", "1.2.4"));
    app.update.editable_value_mut();
    assert!(app.update.confirming.is_none());
    app.update.confirming = Some(resolved("1.2.3", "1.2.4"));
    let mut notice = Notice::Ready;
    app.update
        .apply_resolution(&mut notice, resolved("1.2.3", "1.2.3"));
    assert!(app.update.confirming.is_none());
}

#[test]
fn update_confirmation_esc_cancels_and_stays_in_panel() {
    let mut app = update_ready_app();
    app.update.confirming = Some(resolved("1.2.3", "1.2.4"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.update.confirming.is_none());
    assert_eq!(app.exit_state, ExitState::Idle);
}

#[test]
fn update_confirmation_wraps_the_pipeline_note_on_narrow_terminals() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = update_ready_app();
    app.update.confirming = Some(resolved("1.2.3", "1.3.0"));

    let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("automatic rollback"),
        "the update pipeline note must wrap inside the confirm dialog instead of truncating"
    );
}

#[test]
fn update_load_config_offers_current_source_and_reports_corruption() {
    let dir = std::env::temp_dir().join(format!("lkit-console-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = crate::deployment::layout::test_territory(&dir);
    let install_dir = dir.display().to_string();

    let mut app = update_ready_app();
    app.install.install_dir = install_dir.clone();
    app.update.current_source = None;

    app.update.load_config();
    assert!(app.update.current_source.is_none());
    assert!(app.update.config_error.is_none());
    assert_eq!(app.update.repository, UpdateRepositoryMode::Github);
    assert_eq!(
        app.update.repository_url,
        crate::release::repository::github::web_url(
            crate::release::repository::github::DEFAULT_REPOSITORY
        )
    );

    let preset = "schema_version = 1\n\n[repository]\nkind = \"http\"\nlocation = \"https://example.com/releases/\"\n";
    std::fs::write(dir.join("config.toml"), preset).unwrap();
    app.update.load_config();
    assert_eq!(
        app.update.repository,
        UpdateRepositoryMode::Current,
        "a valid config source must become the default option"
    );
    let source = app.update.current_source.as_ref().unwrap();
    assert_eq!(source.kind, RepositorySourceKind::Http);
    assert_eq!(source.location, "https://example.com/releases/");
    assert_eq!(app.update.repository_url, "https://example.com/releases/");
    assert!(app.update.config_error.is_none());

    std::fs::write(dir.join("config.toml"), "not a config").unwrap();
    app.update.load_config();
    assert!(app.update.current_source.is_none());
    assert!(app.update.config_error.is_some());
    assert_eq!(app.update.repository, UpdateRepositoryMode::Github);
    assert_eq!(
        app.update.repository_url,
        crate::release::repository::github::web_url(
            crate::release::repository::github::DEFAULT_REPOSITORY
        )
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uninstall_panel_renders_summary_and_opens_confirmation() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.focus = Focus::Panel;
    app.snapshot = installed_snapshot();
    app.uninstall.confirmation = Some(crate::commands::uninstall::UninstallConfirmation {
        root: "/fixture".into(),
        request: crate::daemon_operations::UninstallRequest {
            from_version: "1.2.3".into(),
            state_identity: "a".repeat(64),
            allow_no_backup: false,
            keep_data: false,
        },
    });

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal
        .draw(|frame| render_uninstall(frame, &mut app, frame.area()))
        .unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Uninstall"));
    assert!(content.contains("1.2.3"));
    assert!(content.contains("Start uninstall"));
    assert!(
        content.contains("permanently deleted"),
        "the panel must warn about the data loss scope"
    );
    assert!(
        content.contains("config.toml, backups/, transactions/"),
        "the panel must list the retained items"
    );

    app.handle_uninstall_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.uninstall.confirming);

    terminal
        .draw(|frame| render_uninstall_confirmation(frame, &mut app))
        .unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm uninstall"));
    assert!(content.contains("Version 1.2.3"));
    // Uninstall is absent from Menu::ALL. Direct renderer coverage does not
    // assert an active-menu keyboard hint for this hidden panel.

    app.handle_uninstall_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !app.uninstall.confirming,
        "Esc must cancel the confirmation"
    );
    assert!(app.uninstall.confirmation.is_none());
}

#[test]
fn uninstall_confirmation_builds_typed_command() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.focus = Focus::Panel;
    app.snapshot = installed_snapshot();
    app.uninstall.confirmation = Some(crate::commands::uninstall::UninstallConfirmation {
        root: "/fixture".into(),
        request: crate::daemon_operations::UninstallRequest {
            from_version: "1.2.3".into(),
            state_identity: "a".repeat(64),
            allow_no_backup: false,
            keep_data: false,
        },
    });

    app.handle_uninstall_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Some(Some(ConsoleAction::Command { command })) =
        app.handle_uninstall_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    else {
        panic!("confirming Enter must dispatch the uninstall command");
    };
    let Commands::Uninstall(uninstall) = command else {
        panic!("expected uninstall");
    };
    assert!(uninstall.yes);
    assert!(uninstall.console_confirmed);
    assert_eq!(
        uninstall.confirmed.unwrap().request.state_identity,
        "a".repeat(64)
    );
}

#[test]
fn uninstall_menu_requires_an_installation() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;

    terminal
        .draw(|frame| render_uninstall(frame, &mut app, frame.area()))
        .unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Uninstall requires an installed Landscape"));

    assert!(
        !app.menu_available(Menu::Uninstall),
        "the uninstall menu must be skipped when nothing is installed"
    );
}
