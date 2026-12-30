mod app;
mod backup;
mod cgroup;
mod daemon_panel;
mod events;
mod flare_panel;
mod frontend;
mod install_form;
mod mirror;
mod network_wizard;
mod notice;
mod preflight;
mod proxy_panel;
mod reinit;
mod render;
mod software;
#[cfg(all(target_os = "linux", feature = "experimental-sse"))]
mod tasks;
mod terminal;
mod update;
mod widgets;

use self::app::{ConsoleApp, ExitState};
use self::notice::Notice;
use self::render::render;
use self::terminal::ConsoleTerminal;

use std::io::IsTerminal;
use std::time::Duration;

use crossterm::event::{self, Event, KeyEventKind};

use crate::commands::Commands;

// 仅测试构建需要：console/tests/* 经 `use super::super::*;` 从 console 命名空间取用这些名字。
// 置于 cfg(test) 下，普通构建保持零未使用导入。
#[cfg(test)]
use backup::BackupListState;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
#[cfg(test)]
use network_wizard::Snapshot;
#[cfg(test)]
use preflight::PreflightState;
#[cfg(test)]
use ratatui::Terminal;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use widgets::{Focus, Menu};

/// 仅在 console 内部传递,低频构造;`Command` 携带完整命令结构便于分发,保持平坦布局。
#[allow(clippy::large_enum_variant)]
pub(crate) enum ConsoleAction {
    Quit,
    Command { command: Commands },
}

pub(crate) fn run() -> Result<ConsoleAction, String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(crate::tr!(crate::keys::CONSOLE_TERMINAL_REQUIRED));
    }
    let mut terminal = ConsoleTerminal::start()?;
    let mut app = ConsoleApp::new();
    if unsafe { libc::geteuid() } == 0 && !crate::daemon::is_running() {
        app.notice = Notice::Info(crate::tr!(crate::keys::CONSOLE_DAEMON_NOT_RUNNING_NOTICE));
    }
    #[cfg(all(target_os = "linux", feature = "experimental-sse"))]
    let mut feed = (unsafe { libc::geteuid() } == 0).then(|| {
        // F4 must work on the very first frame. Wait for daemon authority before
        // making the local takeover screen actionable.
        app.apply_feed(crate::task_status::Feed::Connecting);
        crate::task_status::subscribe()
    });
    loop {
        #[cfg(all(target_os = "linux", feature = "experimental-sse"))]
        if let Some(rx) = &mut feed
            && rx.has_changed().unwrap_or(true)
        {
            let value = rx.borrow_and_update().clone();
            if matches!(value, crate::task_status::Feed::Unsupported) {
                feed = None;
            }
            app.apply_feed(value);
        }
        app.update();
        terminal
            .terminal
            .draw(|frame| render(frame, &mut app))
            .map_err(|error| format!("draw console: {error}"))?;
        if !event::poll(Duration::from_millis(100))
            .map_err(|error| format!("poll terminal event: {error}"))?
        {
            continue;
        }
        match event::read().map_err(|error| format!("read terminal event: {error}"))? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if let Some(action) = app.handle_key(key) {
                    #[cfg(all(target_os = "linux", feature = "experimental-sse"))]
                    let Some(action) = app.task_guard(action) else {
                        continue;
                    };
                    return Ok(action);
                }
            }
            Event::Paste(value) => app.handle_paste(&value),
            Event::Resize(_, _) | Event::FocusGained | Event::FocusLost => {}
            Event::Key(_) => {}
            Event::Mouse(_) => {}
        }
    }
}

#[cfg(test)]
mod tests;

/// Console fixture runtime; absent from shipped builds.
#[cfg(feature = "test-support")]
pub(crate) fn test_runtime_path() -> Option<std::path::PathBuf> {
    std::env::var_os("LKIT_TEST_CONSOLE_RUNTIME").map(std::path::PathBuf::from)
}
pub(crate) fn root_access_available() -> bool {
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    #[cfg(feature = "test-support")]
    if let Some(path) = test_runtime_path() {
        return crate::deployment::runtime::InstallRuntime::from_test_file(&path)
            .is_ok_and(|runtime| runtime.allow_non_root);
    }
    false
}
