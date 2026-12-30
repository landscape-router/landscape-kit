//! Overview 面板的 flare 恢复通道弹窗:按 `f` 弹出,查看并修改 daemon 托管的
//! `[flare]` 配置(psk 等),写回 `config.toml` 后由 daemon 周期拾取。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::ConsoleApp;
use super::Notice;

use crate::deployment::config::{
    FLARE_PSK_MIN_LENGTH, FlareDevices,
    flare_settings::{Patch, State, View, ports},
};
use crate::preferences;
use crossterm::event::KeyCode;
pub(super) mod devices;
use devices::{DevicePicker, summary};

#[derive(Default)]
pub(super) struct FlareDialog {
    pub(super) open: bool,
    pub(super) disabled: bool,
    pub(super) picker: Option<DevicePicker>,
    original: Option<View>,
    devices: FlareDevices,
    pub(super) ports: String,
    pub(super) port_edit: Option<String>,
    pub(super) public: bool,
    // Only the replacement is edited here. Never prefill a stored key.
    pub(super) psk: String,
    pub(super) psk_edit: Option<String>,
    pub(super) notice: String,
    #[cfg(target_os = "linux")]
    refresh: Option<tokio::sync::oneshot::Receiver<Result<View, &'static str>>>,
    #[cfg(target_os = "linux")]
    last_refresh: Option<std::time::Instant>,
    disconnected: bool,
    stale: bool,
}

impl FlareDialog {
    fn from_view(view: View) -> Self {
        Self {
            open: true,
            public: view.public_discovery,
            disabled: !view.enabled,
            devices: view.devices.clone(),
            ports: view.ports_csv(),
            original: Some(view),
            ..Self::default()
        }
    }

    // Only refresh the runtime. Keep drafts bound to the revision originally opened.
    #[cfg(target_os = "linux")]
    pub(super) fn poll(&mut self) {
        use tokio::sync::oneshot::{self, error::TryRecvError};
        let Some(base) = &mut self.original else {
            return;
        };
        if !self.open || base.runtime.is_none() {
            return;
        }
        if let Some(rx) = &mut self.refresh {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(Ok(new)) => {
                    self.disconnected = false;
                    self.stale = new.revision != base.revision;
                    base.runtime = new.runtime;
                    base.fingerprint = new.fingerprint;
                }
                _ => self.disconnected = true,
            }
            self.refresh = None;
        }
        if self
            .last_refresh
            .is_some_and(|t| t.elapsed() < crate::daemon::DAEMON_CYCLE_INTERVAL)
        {
            return;
        }
        self.last_refresh = Some(std::time::Instant::now());
        let (tx, rx) = oneshot::channel();
        self.refresh = Some(rx);
        tokio::spawn(async move {
            let _ = tx.send(crate::daemon_client::config::poll_flare().await);
        });
    }

    fn status(&self) -> String {
        if self.disconnected {
            return crate::tr!(crate::keys::CONSOLE_CONFIG_DAEMON_UNAVAILABLE);
        }
        if self.stale {
            return crate::tr!(crate::keys::CONSOLE_FLARE_CHANGED);
        }
        let Some(rt) = self.original.as_ref().and_then(|v| v.runtime.as_ref()) else {
            return crate::tr!(crate::keys::CONSOLE_FLARE_OFFLINE);
        };
        let mut text = match rt.state {
            State::Disabled => crate::tr!(crate::keys::CONSOLE_FLARE_DISABLED),
            State::Pending => crate::tr!(crate::keys::CONSOLE_FLARE_PENDING),
            State::Failed => crate::tr!(crate::keys::CONSOLE_FLARE_FAILED),
            State::Running | State::Partial => crate::tr!(crate::keys::CONSOLE_FLARE_LISTENING),
        };
        if !rt.listening.is_empty() {
            text.push_str("  ");
            text.push_str(&rt.listening.join(", "));
        }
        if !rt.missing.is_empty() {
            text.push_str("  ·  ");
            text.push_str(&crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_MISSING));
            text.push(' ');
            text.push_str(&rt.missing.join(", "));
        }
        text
    }
}

impl ConsoleApp {
    pub(super) fn open_flare_dialog(&mut self) {
        match preferences::read_flare() {
            Ok(view) => self.flare = FlareDialog::from_view(view),
            Err(e) => self.notice = Notice::Error(e),
        }
    }

    pub(super) fn save_flare_dialog(&mut self) {
        let Some(base) = &self.flare.original else {
            return;
        };
        let psk = self.flare.psk.trim();
        if !self.flare.public && psk.is_empty() && !base.psk_set {
            self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_PSK_REQUIRED);
            return;
        }
        if !self.flare.public && !psk.is_empty() && psk.len() < FLARE_PSK_MIN_LENGTH {
            self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_PSK_TOO_SHORT);
            return;
        }
        let Ok(forward_ports) = ports(&self.flare.ports) else {
            self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_INVALID_PORTS);
            return;
        };
        let patch = Patch {
            revision: base.revision.clone(),
            enabled: (self.flare.disabled == base.enabled).then_some(!self.flare.disabled),
            public_discovery: (base.public_discovery != self.flare.public)
                .then_some(self.flare.public),
            psk: (!self.flare.public && !psk.is_empty()).then(|| Some(psk.to_owned())),
            devices: (base.devices != self.flare.devices).then(|| self.flare.devices.clone()),
            forward_ports: (base.forward_ports != forward_ports).then_some(forward_ports),
            ..Default::default()
        };
        match preferences::patch_flare(patch) {
            Ok(view) => {
                self.flare = if view.runtime.is_some() {
                    FlareDialog::from_view(view)
                } else {
                    FlareDialog::default()
                };
                self.notice = Notice::Success(crate::tr!(crate::keys::CONSOLE_FLARE_SAVED));
            }
            Err(error) => {
                self.flare.notice =
                    crate::tr!(crate::keys::CONSOLE_FLARE_SAVE_FAILED, error = error)
            }
        }
    }
}

pub(crate) fn render_flare_dialog(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    if !app.flare.open {
        return;
    }
    let screen = frame.area();
    let width = 78.min(screen.width.saturating_sub(2));
    let height = 19.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    if let Some(picker) = &app.flare.picker {
        picker.render(frame, area);
        return;
    }
    let Some(section) = &app.flare.original else {
        return;
    };
    let devices = summary(&app.flare.devices);
    let ethertype = section.ethertype;
    let forward_ports = app
        .flare
        .port_edit
        .as_ref()
        .map(|v| format!("{v}▏"))
        .unwrap_or_else(|| app.flare.ports.clone());
    let forward_ports = if forward_ports.chars().count() > width.saturating_sub(22) as usize {
        let tail = forward_ports
            .chars()
            .rev()
            .take(width.saturating_sub(23) as usize)
            .collect::<Vec<_>>();
        format!("…{}", tail.into_iter().rev().collect::<String>())
    } else {
        forward_ports
    };
    let token = if section.token_set {
        "••••".to_owned()
    } else {
        crate::tr!(crate::keys::CONSOLE_FLARE_TOKEN_UNSET)
    };
    let psk_display = if let Some(input) = &app.flare.psk_edit {
        super::render::mask(input)
    } else if !app.flare.psk.is_empty() && !app.flare.public {
        super::render::mask(&app.flare.psk)
    } else if section.psk_set && !app.flare.public {
        "••••••••".to_owned()
    } else {
        crate::tr!(crate::keys::CONSOLE_SHOW_PSK_EMPTY)
    };
    let cursor = if app.flare.psk_edit.is_some() {
        "_"
    } else {
        ""
    };
    let mut lines = vec![
        Line::styled(
            crate::tr!(crate::keys::CONSOLE_FLARE_DIALOG_PURPOSE),
            Style::default().fg(Color::DarkGray),
        ),
        Line::raw(format!(
            "[{}] {}    [{}] {}",
            if app.flare.disabled { " " } else { "x" },
            crate::tr!(crate::keys::CONSOLE_FLARE_ENABLED),
            if app.flare.public { "x" } else { " " },
            crate::tr!(crate::keys::CONSOLE_FLARE_PUBLIC)
        )),
        Line::raw(section.fingerprint.clone().unwrap_or_default()),
        Line::styled(app.flare.status(), Style::default().fg(Color::Cyan)),
        Line::from(vec![
            super::render::display_pad(&crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_LABEL), 19)
                .into(),
            devices.into(),
        ]),
        Line::from(vec![
            super::render::display_pad(&crate::tr!(crate::keys::CONSOLE_FLARE_ETHERTYPE_LABEL), 19)
                .into(),
            format!("0x{ethertype:04x}").into(),
        ]),
        Line::from(vec![
            super::render::display_pad(
                &crate::tr!(crate::keys::CONSOLE_FLARE_FORWARD_PORTS_LABEL),
                19,
            )
            .into(),
            forward_ports.into(),
        ]),
        Line::from(vec![
            super::render::display_pad(&crate::tr!(crate::keys::CONSOLE_FLARE_TOKEN_LABEL), 19)
                .into(),
            token.into(),
        ]),
        Line::from(vec![
            super::render::display_pad(&crate::tr!(crate::keys::CONSOLE_FLARE_PSK_LABEL), 19)
                .into(),
            psk_display.into(),
            cursor.into(),
        ]),
    ];
    if app.flare.port_edit.is_some() {
        lines.push(Line::raw(crate::tr!(crate::keys::CONSOLE_FLARE_PORTS_HELP)));
    }
    if section.psk_set && app.flare.public && !section.public_discovery {
        lines.push(Line::styled(
            crate::tr!(crate::keys::CONSOLE_FLARE_CLEAR_WARNING),
            Color::Yellow,
        ));
    }
    // 保存失败的提示先于按键说明收尾;按键说明与底栏共用同一来源。
    if !app.flare.notice.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            app.flare.notice.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    lines.push(Line::raw(""));
    lines.push(super::render::dialog_hint_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_FLARE_DIALOG_TITLE))),
        area,
    );
}
