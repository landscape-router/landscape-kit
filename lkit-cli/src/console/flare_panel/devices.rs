use super::*;

pub(in crate::console) struct DevicePicker {
    mode: Mode,
    rows: Vec<Row>,
    cursor: usize,
}

struct Row {
    name: String,
    details: Option<String>,
    selected: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    All,
    Include,
    Exclude,
}

impl Mode {
    fn label(self) -> String {
        match self {
            Self::All => crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_ALL),
            Self::Include => crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_INCLUDE),
            Self::Exclude => crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_EXCLUDE),
        }
    }
}

impl From<&FlareDevices> for Mode {
    fn from(devices: &FlareDevices) -> Self {
        match devices {
            FlareDevices::All => Mode::All,
            FlareDevices::Include { .. } => Mode::Include,
            FlareDevices::Exclude { .. } => Mode::Exclude,
        }
    }
}

pub(super) fn summary(devices: &FlareDevices) -> String {
    let mode = Mode::from(devices);
    if devices.names().is_empty() {
        return if mode == Mode::Include {
            crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_NONE)
        } else {
            Mode::All.label()
        };
    }
    let names = devices.names();
    let mut text = names.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > 2 {
        text.push_str(&format!(" +{}", names.len() - 2));
    }
    format!("{}  {text}", mode.label())
}

impl FlareDialog {
    pub(in crate::console) fn open_picker(&mut self) {
        let interfaces = landscape_terrain_proto::transport::list_interfaces().unwrap_or_default();
        let rows = interfaces
            .into_iter()
            .filter(|name| FlareDevices::validate_name(name).is_ok())
            .map(|name| {
                let path = std::path::Path::new("/sys/class/net").join(&name);
                let read = |key| {
                    std::fs::read_to_string(path.join(key))
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                };
                let details = format!(
                    "{:<18} {}",
                    read("address"),
                    read("operstate").to_uppercase()
                );
                (name, details)
            });
        self.picker = Some(DevicePicker::new(&self.devices, rows));
    }

    pub(in crate::console) fn handle_picker_key(&mut self, key: KeyCode) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        match key {
            KeyCode::Enter => {
                self.devices = picker.selection();
                self.picker = None;
            }
            KeyCode::Esc => self.picker = None,
            KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                let modes = [Mode::All, Mode::Include, Mode::Exclude];
                let index = modes.iter().position(|m| *m == picker.mode).unwrap();
                picker.mode = modes[(index + if key == KeyCode::Left { 2 } else { 1 }) % 3];
            }
            KeyCode::Up => picker.cursor = picker.cursor.saturating_sub(1),
            KeyCode::Down if picker.cursor + 1 < picker.rows.len() => picker.cursor += 1,
            KeyCode::Char(' ') if picker.mode != Mode::All => {
                if let Some(row) = picker.rows.get_mut(picker.cursor) {
                    row.selected = !row.selected;
                }
            }
            _ => {}
        }
    }
}

impl DevicePicker {
    pub(in crate::console) fn new(
        devices: &FlareDevices,
        interfaces: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let mut available = interfaces
            .into_iter()
            .map(|(name, details)| (name, Some(details)))
            .collect::<std::collections::BTreeMap<_, _>>();
        for name in devices.names() {
            available.entry(name.clone()).or_default();
        }
        let rows = available
            .into_iter()
            .map(|(name, details)| Row {
                selected: devices.names().contains(&name),
                name,
                details,
            })
            .collect();
        Self {
            mode: Mode::from(devices),
            rows,
            cursor: 0,
        }
    }

    fn selection(&self) -> FlareDevices {
        let names = self
            .rows
            .iter()
            .filter(|row| row.selected)
            .map(|row| row.name.clone())
            .collect();
        match self.mode {
            Mode::All => FlareDevices::All,
            Mode::Include => FlareDevices::Include { names },
            Mode::Exclude => FlareDevices::Exclude { names },
        }
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        let highlight = Style::default().fg(Color::Cyan).bold();
        let modes = [Mode::All, Mode::Include, Mode::Exclude].map(|mode| {
            let text = mode.label();
            if self.mode == mode {
                ratatui::text::Span::styled(format!(" [{text}] "), highlight)
            } else {
                ratatui::text::Span::raw(format!("  {text}  "))
            }
        });
        let mut lines = vec![
            Line::from(modes.to_vec()),
            Line::raw(summary(&self.selection())),
        ];
        if self.mode == Mode::Exclude {
            lines.push(Line::styled(
                crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_WARNING),
                Style::default().fg(Color::Yellow),
            ));
        }
        lines.push(Line::raw(""));
        let visible = (area.height as usize).saturating_sub(lines.len() + 4);
        let start = (self.cursor + 1).saturating_sub(visible);
        for (i, row) in self.rows.iter().enumerate().skip(start).take(visible) {
            let check = if self.mode == Mode::All {
                " - "
            } else if row.selected {
                "[x]"
            } else {
                "[ ]"
            };
            let details = row
                .details
                .clone()
                .unwrap_or_else(|| crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_MISSING));
            let marker = if i == self.cursor { ">" } else { " " };
            let text = format!("{marker} {check}  {:<16} {details}", row.name);
            lines.push(Line::styled(
                text,
                if i == self.cursor {
                    highlight
                } else {
                    Style::default()
                },
            ));
        }
        lines.push(Line::raw(""));
        lines.push(Line::raw(crate::tr!(
            crate::keys::CONSOLE_FLARE_DEVICES_HINT
        )));
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::bordered().title(crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_LABEL)),
            ),
            area,
        );
    }
}
