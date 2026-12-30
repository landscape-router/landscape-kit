use super::super::*;
use super::support::*;
use crate::deployment::{config, plan::DEFAULT_HTTP_MIRROR};
use ratatui::backend::TestBackend;

fn open() -> ConsoleApp {
    let mut app = ConsoleApp::new();
    app.snapshot = Snapshot::NotInstalled;
    app.menu_index = Menu::ALL.iter().position(|&m| m == Menu::Sources).unwrap();
    app.update();
    press(&mut app, &[KeyCode::Enter]);
    app
}

fn press(app: &mut ConsoleApp, keys: &[KeyCode]) {
    for &code in keys {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        app.update();
    }
}

#[test]
fn source_selection_is_explicit_and_round_trips_custom_github() {
    use KeyCode::*;
    let territory = DaemonTerritory::new("sources-edit", false);
    let mut app = open();
    press(&mut app, &[Right, Esc]);
    assert!(!territory.path().join("config.toml").exists());
    press(&mut app, &[Enter, Right, Char('s')]);
    assert_eq!(
        config::load_repository().unwrap().unwrap().location,
        DEFAULT_HTTP_MIRROR
    );
    press(&mut app, &[Left, Left, Down, Enter]);
    app.handle_paste("org/");
    press(&mut app, &[Char('l'), Char('s'), Enter, Char('s')]);
    assert!(matches!(app.notice, Notice::Success(_)));
    let mut other = open();
    press(&mut other, &[Down, Enter]);
    assert_eq!(other.sources.edit.as_deref(), Some("org/ls"));
    press(&mut other, &[Esc, Down, Enter, Down, Enter]);
    assert!(!config::resolve_auto_probe_lenient());
    assert_eq!(
        config::load_repository().unwrap().unwrap().location,
        "org/ls"
    );
    press(&mut other, &[Up, Up, Up, Right, Char('s')]);
    assert_eq!(
        config::load_repository().unwrap().unwrap().location,
        "ThisSeanZhang/landscape"
    );
}

#[test]
fn invalid_source_never_leaks_credentials_or_writes_and_conflicts_keep_drafts() {
    use KeyCode::*;
    let territory = DaemonTerritory::new("sources-conflict", false);
    let mut first = open();
    let mut second = open();
    press(&mut second, &[Right, Right, Down, Enter]);
    second.handle_paste("https://a:secret@example.org/?secret");
    press(&mut second, &[Enter, Char('s')]);
    assert!(matches!(second.notice, Notice::Error(_)));
    assert!(!territory.path().join("config.toml").exists());
    let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
    term.draw(|f| render(f, &mut second)).unwrap();
    assert!(!terminal_content(&term).contains("secret"));
    press(&mut second, &[Enter]);
    second.handle_key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL));
    second.handle_paste("https://example.org/test");
    press(&mut first, &[Right, Char('s')]);
    press(&mut second, &[Enter, Char('s')]);
    assert!(matches!(second.notice, Notice::Error(_)));
    press(&mut second, &[Enter]);
    assert_eq!(
        second.sources.edit.as_deref(),
        Some("https://example.org/test")
    );
    press(&mut second, &[Esc, Esc, Enter, Down, Enter, Char('s')]);
    assert!(!config::resolve_auto_probe_lenient());
    assert_eq!(
        config::load_repository().unwrap().unwrap().location,
        DEFAULT_HTTP_MIRROR
    );
}

#[test]
fn source_settings_require_root_and_a_valid_configuration() {
    let territory = DaemonTerritory::new("sources-gate", false);
    let path = territory.path().join("config.toml");
    let mut app = open();
    app.snapshot = Snapshot::RootRequired;
    press(&mut app, &[KeyCode::Right, KeyCode::Char('s')]);
    assert!(!path.exists());
    std::fs::write(&path, "[broken").unwrap();
    press(&mut open(), &[KeyCode::Right, KeyCode::Char('s')]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken");
}

#[cfg(target_os = "linux")]
#[test]
fn losing_managed_socket_keeps_the_draft_and_does_not_save_locally() {
    use KeyCode::*;
    let territory = DaemonTerritory::new("sources-offline", false);
    let mut app = open();
    press(&mut app, &[Right, Right, Down, Enter]);
    app.handle_paste("https://example.org/");
    let socket = crate::daemon_protocol::socket_path();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(socket, b"offline").unwrap();
    press(&mut app, &[Enter, Char('s')]);
    assert!(matches!(app.notice, Notice::Error(_)));
    assert!(!territory.path().join("config.toml").exists());
    press(&mut app, &[Enter]);
    assert_eq!(app.sources.edit.as_deref(), Some("https://example.org/"));
}
