use super::network_wizard::Snapshot;
use super::render::panel_block;
use super::widgets::{Focus, display_value, wrap_to_width};
use super::{ConsoleApp, Notice};
use crate::deployment::config::{RepositorySourceKind as Kind, sources};
use crate::deployment::plan::DEFAULT_HTTP_MIRROR;
use crate::release::repository::github::DEFAULT_REPOSITORY;
use crate::{keys, preferences};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    Official,
    Mirror,
    Http,
    Github,
}

impl Mode {
    fn cycle(self, back: bool) -> Self {
        use Mode::*;
        match (self, back) {
            (Official, false) | (Http, true) => Mirror,
            (Mirror, false) | (Github, true) => Http,
            (Http, false) | (Official, true) => Github,
            _ => Official,
        }
    }
    fn label(self) -> String {
        match self {
            Self::Official => "GitHub".into(),
            Self::Mirror => crate::tr!(keys::CONSOLE_REPOSITORY_MIRROR),
            Self::Http => crate::tr!(keys::CONSOLE_REPOSITORY_CUSTOM),
            Self::Github => crate::tr!(keys::CONSOLE_SOURCES_GITHUB),
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Field {
    #[default]
    Mode,
    Location,
    Probe,
    Save,
}

#[derive(Default)]
pub(super) struct SourcesPanel {
    base: Option<sources::View>,
    error: Option<String>,
    mode: Mode,
    http: String,
    github: String,
    probe: bool,
    field: Field,
    pub(super) edit: Option<String>,
}

impl SourcesPanel {
    pub(super) fn load(&mut self) {
        if self.base.is_none() && self.error.is_none() {
            match preferences::read_sources() {
                Ok(view) => self.reset(view),
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn reset(&mut self, view: sources::View) {
        let repo = &view.repository;
        self.mode = match (repo.kind, repo.location.as_str()) {
            (Kind::Github, DEFAULT_REPOSITORY) => Mode::Official,
            (Kind::Http, DEFAULT_HTTP_MIRROR) => Mode::Mirror,
            (Kind::Http, url) => {
                self.http = url.into();
                Mode::Http
            }
            (Kind::Github, name) => {
                self.github = name.into();
                Mode::Github
            }
        };
        self.probe = view.verification.auto_probe;
        self.base = Some(view);
        if self.field == Field::Location && !self.custom() {
            self.field = Field::Mode;
        }
    }

    fn custom(&self) -> bool {
        matches!(self.mode, Mode::Http | Mode::Github)
    }

    fn source(&self) -> (Kind, &str) {
        match self.mode {
            Mode::Official => (Kind::Github, DEFAULT_REPOSITORY),
            Mode::Mirror => (Kind::Http, DEFAULT_HTTP_MIRROR),
            Mode::Http => (Kind::Http, &self.http),
            Mode::Github => (Kind::Github, &self.github),
        }
    }

    fn save(&mut self) -> Result<(), String> {
        let base = self
            .base
            .as_ref()
            .ok_or_else(|| crate::tr!(keys::CONSOLE_CONFIG_UNAVAILABLE))?;
        let (kind, location) = self.source();
        let repository = (kind != base.repository.kind || location != base.repository.location)
            .then(|| sources::Repository {
                revision: base.repository.revision.clone(),
                kind,
                location: location.into(),
            });
        let verification =
            (self.probe != base.verification.auto_probe).then(|| sources::Verification {
                revision: base.verification.revision.clone(),
                auto_probe: self.probe,
            });
        let view = if repository.is_none() && verification.is_none() {
            preferences::read_sources()?
        } else {
            preferences::patch_sources(sources::Patch {
                repository,
                verification,
            })?
        };
        self.reset(view);
        Ok(())
    }

    pub(super) fn paste(&mut self, value: &str) {
        if let Some(input) = &mut self.edit {
            input.extend(value.chars().filter(|c| !c.is_control()));
        }
    }

    fn edit_key(&mut self, key: KeyEvent) {
        let Some(input) = self.edit.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.edit = None,
            KeyCode::Enter => {
                let value = input.trim().to_owned();
                if self.mode == Mode::Http {
                    self.http = value;
                } else {
                    self.github = value;
                }
                self.edit = None;
            }
            KeyCode::Backspace => {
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
    pub(super) fn handle_sources_key(&mut self, key: KeyEvent) {
        use Field::*;
        use KeyCode::*;
        let panel = &mut self.sources;
        if panel.edit.is_some() {
            panel.edit_key(key);
            return;
        }
        self.notice = Notice::Ready;
        if matches!(key.code, Esc | Tab | BackTab) {
            self.focus = Focus::Navigation;
            self.sources = Default::default();
            return;
        }
        if matches!(self.snapshot, Snapshot::RootRequired) || panel.base.is_none() {
            return;
        }
        match (panel.field, key.code) {
            (Mode, Down) if panel.custom() => panel.field = Location,
            (Mode | Location, Down) | (Save, Up) => panel.field = Probe,
            (Probe, Down) => panel.field = Save,
            (Probe, Up) if panel.custom() => panel.field = Location,
            (Location | Probe, Up) => panel.field = Mode,
            (Mode, Left | Right | Enter | Char(' ')) => {
                panel.mode = panel.mode.cycle(key.code == Left)
            }
            (Location, Enter | Char(' ')) => panel.edit = Some(panel.source().1.into()),
            (Probe, Left | Right | Enter | Char(' ')) => panel.probe = !panel.probe,
            (Save, Enter | Char(' ')) | (_, Char('s' | 'S')) => {
                self.notice = match panel.save() {
                    Ok(()) => Notice::Success(crate::tr!(keys::CONSOLE_SOURCES_SAVED)),
                    Err(error) => Notice::Error(error),
                };
            }
            _ => {}
        }
    }
}

pub(super) fn render(frame: &mut Frame<'_>, app: &ConsoleApp, area: Rect) {
    let panel = &app.sources;
    let focused = app.focus == Focus::Panel;
    let block = panel_block(&crate::tr!(keys::CONSOLE_SOURCES_MENU), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = Vec::new();
    let error = if matches!(app.snapshot, Snapshot::RootRequired) {
        Some(crate::tr!(keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED))
    } else {
        panel.error.clone()
    };
    if let Some(error) = error {
        lines.extend(
            wrap_to_width(inner.width, &error)
                .into_iter()
                .map(|s| Line::styled(s, Color::Red)),
        );
    } else {
        let mut row = |field, text: String| {
            let selected = focused && panel.field == field;
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(if panel.edit.is_some() {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    })
            } else if field == Field::Save {
                Style::default().fg(Color::Green)
            } else {
                Style::default()
            };
            lines.push(Line::styled(
                format!("{} {text}", if selected { ">" } else { " " }),
                style,
            ));
        };
        row(
            Field::Mode,
            format!(
                "{}  ‹ {} ›",
                crate::tr!(keys::CONSOLE_REPOSITORY_LABEL),
                panel.mode.label()
            ),
        );
        let label = crate::tr!(keys::CONSOLE_SOURCES_LOCATION);
        let location = panel.edit.as_deref().unwrap_or_else(|| panel.source().1);
        let visible = location
            .split_once(['?', '#'])
            .map_or(location, |(url, _)| url);
        let value = display_value(
            visible,
            usize::from(inner.width).saturating_sub(label.width() + 4),
            panel.edit.is_some(),
        );
        row(Field::Location, format!("{label}  {value}"));
        row(
            Field::Probe,
            format!(
                "[{}] {}",
                if panel.probe { "x" } else { " " },
                crate::tr!(keys::CONSOLE_SOURCES_PROBE)
            ),
        );
        row(
            Field::Save,
            format!("[ {} ]", crate::tr!(keys::CONSOLE_PROXY_SAVE)),
        );
        let help = match (panel.field, panel.mode) {
            (Field::Location, Mode::Github) => crate::tr!(keys::CONSOLE_SOURCES_GITHUB_HELP),
            (Field::Location, Mode::Http) => crate::tr!(keys::CONSOLE_REPOSITORY_URL_HELP),
            (Field::Probe, _) => crate::tr!(keys::CONSOLE_SOURCES_PROBE_HELP),
            _ => crate::tr!(keys::CONSOLE_SOURCES_HELP),
        };
        lines.push(Line::raw(""));
        lines.extend(
            wrap_to_width(inner.width, &help)
                .into_iter()
                .map(|s| Line::styled(s, Color::DarkGray)),
        );
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
