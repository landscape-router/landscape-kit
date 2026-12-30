use super::super::*;
use super::support::*;
use crate::deployment::config;
use crate::proxy::ProxyMode;
use ratatui::backend::TestBackend;

fn open() -> ConsoleApp {
    let mut app = ConsoleApp::new();
    app.snapshot = Snapshot::NotInstalled;
    app.menu_index = Menu::ALL.iter().position(|&m| m == Menu::Proxy).unwrap();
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
fn edit_save_reopen_and_discard() {
    use KeyCode::*;
    let _territory = DaemonTerritory::new("proxy-edit", false);
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let mut app = open();
    press(&mut app, &[Right, Down, Enter]);
    app.handle_paste("http://");
    press(&mut app, &[Char('l')]);
    app.handle_paste("ocalhost:7890");
    press(&mut app, &[Enter, Down, Down, Down, Enter]);
    app.handle_paste("example.org, 10.0.0.0/8, ::1");
    press(&mut app, &[Enter, Down, Enter]);
    assert!(matches!(app.notice, Notice::Success(_)));
    let saved = config::load_proxy().unwrap();
    assert!(saved.mode == ProxyMode::Manual);
    assert_eq!(saved.all.as_deref(), Some("http://localhost:7890"));
    assert_eq!(saved.no_proxy, ["example.org", "10.0.0.0/8", "::1"]);
    let mut app = open();
    press(&mut app, &[Down, Enter, Backspace, Esc, Esc]);
    assert_eq!(app.focus, Focus::Navigation);
    assert!(config::load_proxy().unwrap() == saved);
    press(&mut app, &[Enter, Right, Char('s')]);
    assert!(config::load_proxy().unwrap().mode == ProxyMode::Direct);
    press(&mut app, &[Right, Char('s')]);
    assert!(config::load_proxy().unwrap().mode == ProxyMode::Environment);
}

#[test]
fn masks_userinfo_and_refuses_invalid_edits() {
    use KeyCode::*;
    let territory = DaemonTerritory::new("proxy-invalid", false);
    let mut app = open();
    press(&mut app, &[Right, Down, Enter]);
    app.handle_paste("ftp://user:secret@proxy.example:1234");
    press(&mut app, &[Enter, Char('s')]);
    assert!(matches!(app.notice, Notice::Error(_)));
    assert!(!territory.path().join("config.toml").exists());
    let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let text = terminal_content(&terminal);
    assert!(!text.contains("secret"));
    assert!(text.contains("proxy.example"));
    press(&mut app, &[Enter]);
    app.handle_key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL));
    app.handle_paste("socks5h://127.0.0.1:1080");
    press(&mut app, &[Enter, Char('s')]);
    assert!(matches!(app.notice, Notice::Success(_)));
}

#[test]
fn cannot_overwrite_broken_config_or_edit_without_root() {
    let territory = DaemonTerritory::new("proxy-gate", false);
    let path = territory.path().join("config.toml");
    std::fs::write(&path, "[broken").unwrap();
    let mut app = open();
    press(&mut app, &[KeyCode::Right, KeyCode::Char('s')]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken");
    std::fs::remove_file(&path).unwrap();
    let mut app = open();
    app.snapshot = Snapshot::RootRequired;
    press(&mut app, &[KeyCode::Right, KeyCode::Char('s')]);
    assert!(!path.exists());
}

#[test]
fn concurrent_edit_keeps_the_draft_and_preserves_saved_credentials() {
    use KeyCode::*;
    let _territory = DaemonTerritory::new("proxy-conflict", false);
    let _language = LanguageGuard::set(crate::i18n::Language::En);
    let mut first = open();
    let mut second = open();
    press(&mut first, &[Right, Down, Enter]);
    first.handle_paste("http://user:secret@localhost:7890");
    press(&mut first, &[Enter, Char('s'), Enter]);
    assert_eq!(first.proxy.edit.as_deref(), Some("http://localhost:7890"));
    press(&mut first, &[Enter, Down, Enter]);
    first.handle_paste("http://localhost:8888");
    press(&mut first, &[Enter, Char('s')]);
    assert!(matches!(first.notice, Notice::Success(_)));
    press(&mut second, &[Right, Down, Enter]);
    second.handle_paste("http://localhost:9999");
    press(&mut second, &[Enter, Char('s')]);
    assert!(matches!(&second.notice, Notice::Error(text) if text.contains("changed")));
    press(&mut second, &[Enter]);
    assert_eq!(second.proxy.edit.as_deref(), Some("http://localhost:9999"));
    let saved = config::load_proxy().unwrap();
    assert_eq!(
        saved.all.as_deref(),
        Some("http://user:secret@localhost:7890")
    );
    assert_eq!(saved.https.as_deref(), Some("http://localhost:8888"));
}

#[cfg(target_os = "linux")]
#[test]
fn unavailable_managed_socket_does_not_fall_back_to_file_writes() {
    let territory = DaemonTerritory::new("proxy-offline", true);
    let mut app = open();
    press(&mut app, &[KeyCode::Right, KeyCode::Char('s')]);
    assert!(!territory.path().join("config.toml").exists());
}
