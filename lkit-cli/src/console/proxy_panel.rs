use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::network_wizard::Snapshot;
use super::render::{display_pad, panel_block};
use super::widgets::{Focus, wrap_to_width};
use super::{ConsoleApp, Notice};
use crate::deployment::config::preferences::ProxyView;
use crate::preferences;
use crate::proxy::{ProxyMode, ProxySection};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Field {
    #[default]
    Mode,
    All,
    Https,
    Http,
    Bypass,
    Save,
}

#[derive(Default)]
pub(super) struct ProxyPanel {
    loaded: bool,
    error: Option<String>,
    base: Option<ProxyView>,
    draft: ProxySection,
    selected: Field,
    pub(super) edit: Option<String>,
}

impl ProxyPanel {
    pub(super) fn load(&mut self) {
        if !self.loaded {
            self.loaded = true;
            match preferences::read_proxy() {
                Ok(view) => self.reset(view),
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn reset(&mut self, view: ProxyView) {
        self.draft = view.draft();
        self.base = Some(view);
    }

    fn save(&mut self) -> Result<(), String> {
        self.draft.rules()?;
        let base = self
            .base
            .as_ref()
            .ok_or_else(|| crate::tr!(crate::keys::CONSOLE_CONFIG_UNAVAILABLE))?;
        self.reset(preferences::patch_proxy(base.changes(&self.draft))?);
        Ok(())
    }

    fn has_saved_auth(&self, field: Field, value: &str) -> bool {
        let Some(view) = &self.base else { return false };
        let endpoint = match field {
            Field::All => &view.all,
            Field::Https => &view.https,
            Field::Http => &view.http,
            _ => return false,
        };
        endpoint
            .as_ref()
            .is_some_and(|e| e.authenticated && e.url == value)
    }

    fn rows(&self) -> &'static [Field] {
        if self.draft.mode == ProxyMode::Manual {
            &[
                Field::Mode,
                Field::All,
                Field::Https,
                Field::Http,
                Field::Bypass,
                Field::Save,
            ]
        } else {
            &[Field::Mode, Field::Save]
        }
    }

    fn value(&self, field: Field) -> String {
        match field {
            Field::Mode => match self.draft.mode {
                ProxyMode::Environment => crate::tr!(crate::keys::CONSOLE_PROXY_ENVIRONMENT),
                ProxyMode::Manual => crate::tr!(crate::keys::CONSOLE_PROXY_MANUAL),
                ProxyMode::Direct => crate::tr!(crate::keys::CONSOLE_PROXY_DIRECT),
            },
            Field::All => self.draft.all.clone().unwrap_or_default(),
            Field::Https => self.draft.https.clone().unwrap_or_default(),
            Field::Http => self.draft.http.clone().unwrap_or_default(),
            Field::Bypass => self.draft.no_proxy.join(", "),
            Field::Save => String::new(),
        }
    }

    fn commit_edit(&mut self, input: &str) {
        let input = input.trim();
        let url = (!input.is_empty()).then(|| input.to_string());
        match self.selected {
            Field::All => self.draft.all = url,
            Field::Https => self.draft.https = url,
            Field::Http => self.draft.http = url,
            Field::Bypass => {
                self.draft.no_proxy = input
                    .split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
                    .collect()
            }
            _ => {}
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.edit {
            input.extend(text.chars().filter(|ch| !ch.is_control()));
        }
    }

    fn edit_key(&mut self, key: KeyEvent) {
        let Some(input) = self.edit.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.edit = None,
            KeyCode::Enter => {
                let text = self.edit.take().unwrap();
                self.commit_edit(&text);
            }
            KeyCode::Backspace => {
                // Never expose saved userinfo by deleting the separator.
                if input.pop() == Some('@') {
                    input.clear();
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                input.push(c)
            }
            _ => {}
        }
    }
}

impl ConsoleApp {
    pub(super) fn handle_proxy_key(&mut self, key: KeyEvent) {
        let panel = &mut self.proxy;
        if panel.edit.is_some() {
            panel.edit_key(key);
            return;
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab)
            || (key.code == KeyCode::Left && panel.selected != Field::Mode)
        {
            self.focus = Focus::Navigation;
            self.proxy = ProxyPanel::default();
            self.notice = Notice::Ready;
            return;
        }
        if matches!(self.snapshot, Snapshot::RootRequired) || panel.error.is_some() {
            return;
        }
        let rows = panel.rows();
        let current = rows
            .iter()
            .position(|&field| field == panel.selected)
            .unwrap();
        self.notice = Notice::Ready;
        match key.code {
            KeyCode::Up => panel.selected = rows[current.saturating_sub(1)],
            KeyCode::Down => panel.selected = rows[(current + 1).min(rows.len() - 1)],
            KeyCode::Left | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ')
                if panel.selected == Field::Mode =>
            {
                use ProxyMode::*;
                panel.draft.mode = match (panel.draft.mode, key.code == KeyCode::Left) {
                    (Environment, false) | (Direct, true) => Manual,
                    (Manual, false) | (Environment, true) => Direct,
                    _ => Environment,
                };
            }
            KeyCode::Enter | KeyCode::Char(' ') if panel.selected != Field::Save => {
                panel.edit = Some(panel.value(panel.selected));
            }
            KeyCode::Enter | KeyCode::Char(' ' | 's' | 'S') => match panel.save() {
                Ok(()) => {
                    self.notice = Notice::Success(crate::tr!(crate::keys::CONSOLE_PROXY_SAVED));
                    if self.mirror.detected {
                        self.mirror.restart_probe();
                    }
                }
                Err(error) => self.notice = Notice::Error(error),
            },
            _ => {}
        }
    }
}

fn display_value(value: &str, width: usize, editing: bool) -> String {
    let mut text = match value.rsplit_once('@') {
        Some((_, host)) => format!("••••@{host}"),
        None => value.to_owned(),
    };
    if editing {
        text.push('▏');
    } else if text.is_empty() {
        text.push('—');
    }
    if text.width() > width {
        let mut used = 1;
        let mut offset = text.len();
        for (i, ch) in text.char_indices().rev() {
            used += ch.width().unwrap_or(0);
            if used > width {
                break;
            }
            offset = i;
        }
        text = format!("…{}", &text[offset..]);
    }
    text
}

pub(super) fn render(frame: &mut Frame<'_>, app: &ConsoleApp, area: Rect) {
    let panel = &app.proxy;
    let focused = app.focus == Focus::Panel;
    let block = panel_block(&crate::tr!(crate::keys::CONSOLE_PROXY_MENU), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = Vec::new();
    let error = if matches!(app.snapshot, Snapshot::RootRequired) {
        Some(crate::tr!(crate::keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED))
    } else {
        panel.error.clone()
    };
    if let Some(error) = error {
        lines.extend(
            wrap_to_width(inner.width, &error)
                .into_iter()
                .map(|line| Line::styled(line, Color::Red)),
        );
    } else {
        for &field in panel.rows() {
            let selected = field == panel.selected && focused;
            let editing = selected && panel.edit.is_some();
            let label = match field {
                Field::Mode => crate::tr!(crate::keys::CONSOLE_PROXY_MODE),
                Field::All => crate::tr!(crate::keys::CONSOLE_PROXY_ALL),
                Field::Https => "HTTPS".into(),
                Field::Http => "HTTP".into(),
                Field::Bypass => crate::tr!(crate::keys::CONSOLE_PROXY_BYPASS),
                Field::Save => crate::tr!(crate::keys::CONSOLE_PROXY_SAVE),
            };
            let marker = if selected { "> " } else { "  " };
            let text = if field == Field::Save {
                format!("{marker}[ {label} ]")
            } else {
                let mut value = panel.value(field);
                if editing {
                    value = panel.edit.clone().unwrap();
                }
                if !editing && panel.has_saved_auth(field, &value) {
                    value = format!("•••• {value}");
                }
                if field == Field::Mode {
                    value = format!("‹ {value} ›");
                }
                format!(
                    "{marker}{}  {}",
                    display_pad(&label, 10),
                    display_value(&value, inner.width.saturating_sub(14).into(), editing)
                )
            };
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(if editing { Color::Yellow } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD)
            } else if field == Field::Save {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::styled(text, style));
        }
        let help = match panel.draft.mode {
            ProxyMode::Environment => crate::tr!(crate::keys::CONSOLE_PROXY_ENV_HELP),
            ProxyMode::Direct => crate::tr!(crate::keys::CONSOLE_PROXY_DIRECT_HELP),
            ProxyMode::Manual => match panel.selected {
                Field::Http => crate::tr!(crate::keys::CONSOLE_PROXY_HTTP_HELP),
                Field::Bypass => crate::tr!(crate::keys::CONSOLE_PROXY_BYPASS_HELP),
                Field::Mode | Field::Save => crate::tr!(crate::keys::CONSOLE_PROXY_MANUAL_HELP),
                _ => crate::tr!(crate::keys::CONSOLE_PROXY_URL_HELP),
            },
        };
        let help = if panel.has_saved_auth(panel.selected, &panel.value(panel.selected)) {
            crate::tr!(crate::keys::CONSOLE_PROXY_AUTH_HELP)
        } else {
            help
        };
        lines.push(Line::raw(""));
        lines.extend(
            wrap_to_width(inner.width, &help)
                .into_iter()
                .map(|line| Line::styled(line, Color::DarkGray)),
        );
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
