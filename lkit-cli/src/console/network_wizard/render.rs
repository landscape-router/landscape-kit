use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use super::super::ConsoleApp;
use super::super::render::display_pad;
use super::{NetworkWizard, Snapshot, WanMode, WizardStep};
use crate::commands::install::NetworkTakeover;

/// 以本地时区格式化时刻，如 `2026-08-17 00:22:18 -04:00`。
fn local_time(time: chrono::DateTime<chrono::Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string()
}

/// 倒计时文本：`1h 5m 30s` / `5m 30s` / `30s`，非负。
fn format_remaining(seconds: i64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

pub(crate) fn render_network_wizard(
    frame: &mut Frame<'_>,
    wizard: &NetworkWizard,
    takeover: Option<NetworkTakeover>,
) {
    let area = frame.area();
    let error_lines = wizard
        .error
        .as_deref()
        .map(|error| super::super::render::capped_wrap(error, area.width.max(1)))
        .unwrap_or_default();
    let footer_height = if error_lines.is_empty() {
        2
    } else {
        (error_lines.len() as u16) + 1
    };
    let [title, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(footer_height),
    ])
    .areas(area);
    frame.render_widget(
        Paragraph::new(crate::tr!(crate::keys::CONSOLE_LANDSCAPE_NETWORK_TAKEOVER))
            .style(Style::default().add_modifier(Modifier::BOLD))
            .block(Block::default().borders(Borders::BOTTOM)),
        title,
    );
    let mut lines = Vec::new();
    macro_rules! push {
        ($line:expr) => {
            lines.push($line)
        };
    }
    match wizard.step {
        WizardStep::Wan => {
            push!(Line::styled(
                crate::tr!(crate::keys::CONSOLE_SELECT_WAN_INTERFACE),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            push!(Line::raw(""));
            for (index, iface) in wizard.interfaces.iter().enumerate() {
                let selected = index == wizard.wan;
                let address = iface
                    .addresses
                    .first()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| crate::tr!(crate::keys::CONSOLE_NO_IPV4));
                let gateway = wizard
                    .routes
                    .iter()
                    .find(|route| route.iface == iface.name)
                    .map(|route| route.gateway.to_string())
                    .unwrap_or_else(|| crate::tr!(crate::keys::CONSOLE_GATEWAY_NOT_FOUND));
                push!(Line::styled(
                    format!(
                        "{}{}  {}  {}  {}  gw {}",
                        if selected { "> " } else { "  " },
                        index + 1,
                        iface.name,
                        iface.mac,
                        address,
                        gateway
                    ),
                    if selected {
                        Style::default().fg(Color::Black).bg(Color::Cyan)
                    } else {
                        Style::default()
                    },
                ));
            }
        }
        WizardStep::WanConfig => {
            push!(Line::styled(
                crate::tr!(crate::keys::CONSOLE_WAN_IPV4_MODE),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            push!(Line::raw(""));
            let tab_focus = wizard.focus == 0;
            let mut tab_spans = Vec::new();
            for (mode, label) in [
                (WanMode::Static, crate::tr!(crate::keys::CONSOLE_TAB_STATIC)),
                (WanMode::Dhcp, crate::tr!(crate::keys::CONSOLE_TAB_DHCP)),
            ] {
                let tab_text = format!("[ {label} ]");
                let active = wizard.wan_mode == mode;
                let style = if tab_focus && active {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else if tab_focus || active {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                tab_spans.push(Span::styled(tab_text, style));
                tab_spans.push(Span::raw("  "));
            }
            push!(Line::from(tab_spans));
            push!(Line::raw(""));
            if wizard.wan_mode == WanMode::Static {
                push!(wizard_field_row(
                    wizard.focus == 1,
                    wizard.editing,
                    &crate::tr!(crate::keys::CONSOLE_IPV4_ADDRESS_CIDR),
                    &wizard.address,
                ));
                push!(wizard_field_row(
                    wizard.focus == 2,
                    wizard.editing,
                    &crate::tr!(crate::keys::CONSOLE_DEFAULT_GATEWAY),
                    &wizard.gateway,
                ));
            } else {
                push!(Line::styled(
                    crate::tr!(crate::keys::CONSOLE_WAN_DHCP_CLIENT_HINT),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            push!(Line::raw(""));
            push!(wizard_confirm_button_row(
                wizard.focus == wizard.focus_max(),
            ));
        }
        WizardStep::Lan => {
            push!(Line::styled(
                crate::tr!(crate::keys::CONSOLE_SELECT_LAN_INTERFACES),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            push!(Line::raw(""));
            if wizard.lan_candidates.is_empty() {
                push!(Line::raw(crate::tr!(
                    crate::keys::CONSOLE_NO_OTHER_INTERFACES
                )));
            }
            for (index, iface) in wizard.lan_candidates.iter().enumerate() {
                let cursor = index == wizard.lan_cursor;
                push!(Line::styled(
                    format!(
                        "{}[{}] {}  {}  {}",
                        if cursor { "> " } else { "  " },
                        if wizard.lan_selected[index] { "x" } else { " " },
                        iface.name,
                        iface.mac,
                        if iface.operstate == "up" {
                            crate::tr!(crate::keys::CONSOLE_LINK_UP)
                        } else {
                            crate::tr!(crate::keys::CONSOLE_LINK_DOWN)
                        }
                    ),
                    if cursor {
                        Style::default().fg(Color::Black).bg(Color::Cyan)
                    } else {
                        Style::default()
                    },
                ));
            }
        }
        WizardStep::LanDhcp => {
            push!(Line::styled(
                crate::tr!(crate::keys::CONSOLE_LAN_DHCP_CONFIGURATION),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            push!(Line::raw(""));
            push!(wizard_field_row(
                wizard.focus == 0,
                wizard.editing,
                &crate::tr!(crate::keys::CONSOLE_LAN_MANAGEMENT_IPV4_ADDRESS),
                &wizard.management,
            ));
            push!(wizard_field_row(
                wizard.focus == 1,
                wizard.editing,
                &crate::tr!(crate::keys::CONSOLE_LAN_DHCP_RANGE_START),
                &wizard.dhcp_start,
            ));
            push!(wizard_field_row(
                wizard.focus == 2,
                wizard.editing,
                &crate::tr!(crate::keys::CONSOLE_LAN_DHCP_RANGE_END),
                &wizard.dhcp_end,
            ));
            push!(Line::raw(""));
            push!(wizard_confirm_button_row(wizard.focus == 3));
        }
        WizardStep::Confirm => {
            let wan = wizard.selected_wan();
            push!(Line::styled(
                crate::tr!(crate::keys::CONSOLE_CONFIRM_NETWORK_TAKEOVER_PLAN),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            if let Some(mode) = takeover {
                let warning = Style::default().fg(Color::Yellow);
                push!(Line::styled(mode.scope(), warning));
                push!(Line::styled(crate::tr!("console.takeover_global"), warning));
            }
            push!(Line::raw(crate::tr!(
                crate::keys::CONSOLE_CONFIRM_WAN_INTERFACE,
                name = wan.name,
                mac = wan.mac
            )));
            push!(Line::raw(match wizard.wan_mode {
                WanMode::Static => crate::tr!(
                    crate::keys::CONSOLE_CONFIRM_WAN_MODE_STATIC,
                    address = wizard.address,
                    gateway = wizard.gateway
                ),
                WanMode::Dhcp => {
                    crate::tr!(crate::keys::CONSOLE_CONFIRM_WAN_MODE_DHCP)
                }
            }));
            let lan: Vec<&str> = wizard
                .lan_candidates
                .iter()
                .zip(&wizard.lan_selected)
                .filter(|(_, selected)| **selected)
                .map(|(iface, _)| iface.name.as_str())
                .collect();
            if lan.is_empty() {
                push!(Line::raw(crate::tr!(
                    crate::keys::CONSOLE_CONFIRM_LAN_MODE_WAN_ONLY
                )));
            } else {
                let names = lan.join(", ");
                push!(Line::raw(crate::tr!(
                    crate::keys::CONSOLE_CONFIRM_LAN_INTERFACES,
                    names = names
                )));
                push!(Line::raw(crate::tr!(
                    crate::keys::CONSOLE_CONFIRM_MANAGEMENT,
                    management = wizard.management
                )));
                push!(Line::raw(crate::tr!(
                    crate::keys::CONSOLE_CONFIRM_DHCP_RANGE,
                    start = wizard.dhcp_start,
                    end = wizard.dhcp_end
                )));
                push!(Line::styled(
                    crate::tr!(crate::keys::CONSOLE_CONFIRM_LAN_FLUSH_NOTE),
                    Style::default().fg(Color::Yellow),
                ));
            }
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_NETWORK_PANEL_TITLE)))
            .wrap(Wrap { trim: false }),
        body,
    );
    if error_lines.is_empty() {
        frame.render_widget(
            Paragraph::new(wizard_hints(wizard)).style(Style::default().fg(Color::DarkGray)),
            footer,
        );
    } else {
        let mut footer_lines: Vec<Line<'_>> = error_lines
            .into_iter()
            .map(|line| Line::styled(line, Style::default().fg(Color::Red)))
            .collect();
        footer_lines.push(Line::styled(
            wizard_hints(wizard),
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(Paragraph::new(footer_lines), footer);
    }
    if wizard.cancel_confirming {
        render_wizard_cancel_confirmation(frame, wizard);
    }
}

fn wizard_field_row(focused: bool, editing: bool, label: &str, value: &str) -> Line<'static> {
    let style = if focused {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let marker = if focused && editing { "_" } else { "" };
    Line::from(vec![
        Span::styled(if focused { "> " } else { "  " }, style),
        Span::styled(display_pad(label, 28), style),
        Span::styled(format!("{value}{marker}"), style),
    ])
}

fn wizard_confirm_button_row(focused: bool) -> Line<'static> {
    let style = if focused {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    };
    Line::from(vec![
        Span::styled(if focused { "> " } else { "  " }, style),
        Span::styled(
            format!(
                "[ {} ]",
                crate::tr!(crate::keys::CONSOLE_CONFIRM_AND_CONTINUE)
            ),
            style,
        ),
    ])
}

fn wizard_hints(wizard: &NetworkWizard) -> String {
    if wizard.cancel_confirming {
        return crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_CANCEL);
    }
    match wizard.step {
        WizardStep::Wan => crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_WAN),
        WizardStep::WanConfig => crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_CONFIG),
        WizardStep::Lan => crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_LAN),
        WizardStep::LanDhcp => crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_EDIT),
        WizardStep::Confirm => crate::tr!(crate::keys::CONSOLE_WIZARD_HINT_CONFIRM),
    }
}

fn render_wizard_cancel_confirmation(frame: &mut Frame<'_>, wizard: &NetworkWizard) {
    let screen = frame.area();
    let width = 52.min(screen.width.saturating_sub(2));
    let height = 4.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(""),
            // 向导整屏替换主界面,提示来源是向导自身底栏,与它共用同一结果。
            Line::styled(wizard_hints(wizard), Style::default().fg(Color::DarkGray)),
        ])
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_CANCEL_WIZARD))),
        area,
    );
}
pub(crate) fn render_pending_takeover(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let Snapshot::AwaitingNetworkConfirmation {
        transaction_id,
        phase,
        deadline,
        management_address,
    } = &app.snapshot
    else {
        return;
    };
    let confirm_allowed = app.takeover_confirm_allowed();
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = 19.min(screen.height);
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let now = chrono::Utc::now();
    let remaining = (*deadline - now).num_seconds().max(0);
    let mut lines = vec![
        Line::styled(
            crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_TITLE),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_TRANSACTION,
            id = transaction_id
        )),
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_PHASE,
            phase = phase
        )),
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_ADDRESS,
            address = management_address
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| crate::tr!(crate::keys::TAKEOVER_DHCP_LEASE))
        )),
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_DEADLINE,
            deadline = local_time(*deadline)
        )),
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_NOW,
            now = local_time(now)
        )),
        Line::styled(
            crate::tr!(
                crate::keys::CONSOLE_TAKEOVER_PENDING_COUNTDOWN,
                remaining = format_remaining(remaining)
            ),
            if remaining <= 60 {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            },
        ),
        Line::raw(""),
    ];
    if confirm_allowed {
        lines.push(Line::raw(crate::tr!(
            crate::keys::CONSOLE_TAKEOVER_PENDING_HINT
        )));
        lines.push(Line::raw(""));
    }
    if height < 19 || width < 76 {
        lines.retain(|line| line.width() > 0);
    }
    let later = crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_LATER);
    lines.push(Line::from(Span::styled(
        if app.takeover_choice == 0 {
            format!("> {later}")
        } else {
            format!("  {later}")
        },
        if app.takeover_choice == 0 {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        },
    )));
    let confirm = crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_CONFIRM);
    let confirm_line = if confirm_allowed {
        if app.takeover_choice == 1 {
            format!("> {confirm}")
        } else {
            format!("  {confirm}")
        }
    } else if *phase == "rolling_back" {
        crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_ROLLING_BACK)
    } else {
        crate::tr!("tasks.unavailable")
    };
    lines.push(Line::from(Span::styled(
        confirm_line,
        if confirm_allowed && app.takeover_choice == 1 {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        },
    )));
    if confirm_allowed {
        let selected = app.takeover_choice == 2;
        lines.push(Line::styled(
            format!(
                "{} {}",
                if selected { ">" } else { " " },
                crate::tr!("tasks.rollback")
            ),
            if selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            },
        ));
    }
    lines.push(Line::styled(
        crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_KEY_HINT),
        Style::default().fg(Color::DarkGray),
    ));
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered().title(crate::tr!(crate::keys::CONSOLE_TAKEOVER_PENDING_WINDOW)),
        ),
        area,
    );
}
