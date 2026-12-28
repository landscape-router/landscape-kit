//! Overview 面板的 flare 恢复通道弹窗:按 `f` 弹出,查看并修改 daemon 托管的
//! `[flare]` 配置(psk 等),写回 `config.toml` 后由 daemon 周期拾取。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::ConsoleApp;
use super::Notice;

use crate::deployment::config::{FLARE_PSK_MIN_LENGTH, FlareDevices, FlareSection};
use crossterm::event::KeyCode;

pub(super) mod devices;
use devices::{DevicePicker, summary};

#[derive(Default)]
pub(super) struct FlareDialog {
    pub(super) open: bool,
    pub(super) disabled: bool,
    pub(super) picker: Option<DevicePicker>,
    original: FlareSection,
    devices: FlareDevices,
    pub(super) public: bool,
    pub(super) fingerprint: Option<String>,
    /// 当前 `[flare]` 段的 psk(编辑中为明文,渲染时掩码)。
    pub(super) psk: String,
    pub(super) editing: bool,
    /// 保存失败或校验失败的提示,显示在弹窗底部。
    pub(super) notice: String,
}

impl ConsoleApp {
    /// 打开 flare 弹窗:载入当前 `[flare]` 段的 psk。
    pub(super) fn open_flare_dialog(&mut self) {
        let section = crate::deployment::config::load_flare().unwrap_or_default();
        self.flare.public = section.public_discovery.unwrap_or(section.psk.is_none());
        self.flare.disabled = !section.enabled;
        self.flare.devices = section.devices.clone();
        self.flare.picker = None;
        #[cfg(target_os = "linux")]
        {
            self.flare.fingerprint = crate::flare::identity::fingerprint().ok();
        }
        self.flare.psk = section.psk.clone().unwrap_or_default();
        self.flare.original = section;
        self.flare.editing = false;
        self.flare.notice.clear();
        self.flare.open = true;
    }

    /// 保存弹窗内的修改:校验长度后写回 `config.toml` 的 `[flare]` 段,
    /// 只更新用户修改的字段，daemon 在下一周期拾取新配置。
    pub(super) fn save_flare_dialog(&mut self) {
        let psk = self.flare.psk.trim().to_string();
        let original = &self.flare.original;
        let enabled = !self.flare.disabled;
        let discovery_changed = self.flare.public
            != original.public_discovery.unwrap_or(original.psk.is_none())
            || self.flare.psk != original.psk.as_deref().unwrap_or_default();
        if !self.flare.disabled && !self.flare.public && psk.is_empty() {
            self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_PSK_REQUIRED);
            return;
        }
        if discovery_changed && !self.flare.public && psk.len() < FLARE_PSK_MIN_LENGTH {
            self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_PSK_TOO_SHORT);
            return;
        }
        match crate::deployment::config::update_flare(|section| {
            if discovery_changed {
                section.public_discovery = Some(self.flare.public);
                section.psk = (!self.flare.public).then_some(psk);
            }
            if enabled != original.enabled {
                section.enabled = enabled;
            }
            if original.devices != self.flare.devices {
                section.devices = self.flare.devices.clone();
            }
        }) {
            Ok(_) => {
                self.flare.open = false;
                self.notice = Notice::Success(crate::tr!(crate::keys::CONSOLE_FLARE_SAVED));
            }
            Err(error) => {
                self.flare.notice =
                    crate::tr!(crate::keys::CONSOLE_FLARE_SAVE_FAILED, error = error);
            }
        }
    }
}

pub(crate) fn render_flare_dialog(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    if !app.flare.open {
        return;
    }
    let screen = frame.area();
    let width = 64.min(screen.width.saturating_sub(2));
    let height = 17.min(screen.height.saturating_sub(2));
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
    let section = &app.flare.original;
    let devices = summary(&app.flare.devices);
    let ethertype = section.ethertype;
    let forward_ports = section.ports_csv();
    let token = section
        .token
        .clone()
        .unwrap_or_else(|| crate::tr!(crate::keys::CONSOLE_FLARE_TOKEN_UNSET));
    let psk_display = if app.flare.editing {
        app.flare.psk.clone()
    } else if app.flare.psk.is_empty() {
        "<not configured>".into()
    } else {
        super::render::mask(&app.flare.psk)
    };
    let cursor = if app.flare.editing { "_" } else { "" };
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
        Line::raw(app.flare.fingerprint.as_deref().unwrap_or("").to_owned()),
        Line::raw(""),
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
