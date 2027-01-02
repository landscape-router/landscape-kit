//! The highlighted row is bound to an ID, never to its position in the queue.
use super::{ConsoleAction, ConsoleApp, Notice, network_wizard::Snapshot as Local};
use crate::commands::{Commands, Network};
use crate::daemon_client::Feed;
use crate::daemon_protocol::{Action, Decision, Pending, Snapshot, Task};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Paragraph, Wrap},
};

#[derive(Default)]
pub(super) struct Panel {
    pub(super) feed: Option<Feed>,
    pub open: bool,
    pub restart_prompt: bool,
    selected: Option<String>,
    prompt: Option<Action>,
    notice: Option<String>,
    cancelling: Option<tokio::sync::oneshot::Receiver<String>>,
}

#[derive(Clone, Copy)]
enum Row<'a> {
    Decision(&'a Pending),
    Operation(&'a Task),
}

impl<'a> Row<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Decision(p) => &p.transaction_id,
            Self::Operation(t) => &t.operation_id,
        }
    }
    fn label(self) -> String {
        match self {
            Self::Decision(p) => p.summary(),
            Self::Operation(t) => t.summary(),
        }
    }
    fn allows(self, a: Action, local: &Local) -> bool {
        match self {
            Self::Decision(p) if p.kind == Decision::Trial => {
                a != Action::Cancel
                    && p.allows(a)
                    && match local {
                        Local::Trial(trial) => {
                            trial.id == p.transaction_id && trial.allows(a == Action::Confirm)
                        }
                        // A damaged installation can still be rolled back by ID.
                        _ => a == Action::Rollback,
                    }
            }
            Self::Decision(p) => a != Action::Cancel && p.allows(a),
            Self::Operation(t) => a == Action::Cancel && t.available_actions.contains(&a),
        }
    }
}

impl Panel {
    pub fn poll_cancel(&mut self) {
        use tokio::sync::oneshot::error::TryRecvError;
        if let Some(rx) = &mut self.cancelling {
            self.notice = Some(match rx.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Closed) => crate::tr!("tasks.unknown_receipt"),
            });
            self.cancelling = None;
        }
    }

    pub fn enabled(&self) -> bool {
        self.feed.is_some()
    }
    fn state(&self) -> Option<&Snapshot> {
        self.feed.as_ref()?.snapshot()
    }
    fn rows(&self) -> Vec<Row<'_>> {
        self.state().map_or_else(Vec::new, |s| {
            s.pending_confirmation
                .iter()
                .map(Row::Decision)
                .chain(s.tasks().map(Row::Operation))
                .collect()
        })
    }
    fn current(&self) -> Option<Row<'_>> {
        self.rows()
            .into_iter()
            .find(|r| Some(r.id()) == self.selected.as_deref())
    }
    pub fn permits(&self, id: &str, kind: Decision, action: Action) -> bool {
        match &self.feed {
            None => true,
            _ => self
                .state()
                .and_then(|s| s.pending_confirmation.as_ref())
                .is_some_and(|p| p.transaction_id == id && p.kind == kind && p.allows(action)),
        }
    }
    pub fn can_restart(&self) -> bool {
        self.state().is_some_and(|s| {
            !s.busy() && !s.deployment.unavailable && s.deployment.version.is_some()
        })
    }

    pub fn blocked(&self) -> bool {
        self.state()
            .is_some_and(|s| s.pending_confirmation.is_some())
    }
    pub fn invalidate_prompt(&mut self, local: &Local, reconnected: bool) {
        if self
            .prompt
            .is_some_and(|a| reconnected || self.current().is_none_or(|row| !row.allows(a, local)))
        {
            self.prompt = None;
            self.notice = Some(crate::tr!("tasks.changed"));
        }
    }

    pub fn key(&mut self, key: KeyCode, local: &Local) -> Option<ConsoleAction> {
        if !self.open {
            self.open = true;
            self.selected = self.rows().first().map(|r| r.id().to_owned());
            self.notice = None;
            return None;
        }
        if let Some(action) = self.prompt {
            if key == KeyCode::Esc {
                self.prompt = None;
            }
            if key != KeyCode::Enter {
                return None;
            }
            self.prompt = None;
            let Some(row) = self.current().filter(|r| r.allows(action, local)) else {
                self.notice = Some(crate::tr!("tasks.changed"));
                return None;
            };
            match row {
                Row::Decision(p) => {
                    return Some(ConsoleAction::Command {
                        command: match p.kind {
                            Decision::Network => Commands::Network(Network::decision(
                                &p.transaction_id,
                                action == Action::Confirm,
                            )),
                            Decision::Trial => {
                                Commands::Custom(crate::commands::custom::Custom::trial_decision(
                                    &p.transaction_id,
                                    action == Action::Confirm,
                                ))
                            }
                        },
                    });
                }
                Row::Operation(t) => {
                    let id = t.operation_id.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    self.cancelling = Some(rx);
                    self.notice = Some(crate::tr!("tasks.submitting"));
                    tokio::spawn(async move {
                        let message = match crate::daemon_operations::request_cancel(&id).await {
                            Ok(_) => crate::tr!("tasks.cancelled"),
                            Err(error) => error.to_string(),
                        };
                        let _ = tx.send(format!("{id} · {message}"));
                    });
                }
            }
            return None;
        }
        self.notice = None;
        match key {
            KeyCode::Esc | KeyCode::F(4) => self.open = false,
            KeyCode::Down | KeyCode::Up => {
                let rows = self.rows();
                let index = rows
                    .iter()
                    .position(|r| Some(r.id()) == self.selected.as_deref());
                self.selected = if rows.is_empty() {
                    None
                } else {
                    let next = index.map_or(0, |i| {
                        if key == KeyCode::Down {
                            (i + 1) % rows.len()
                        } else {
                            (i + rows.len() - 1) % rows.len()
                        }
                    });
                    Some(rows[next].id().to_owned())
                };
            }
            _ => {
                let action = match key {
                    KeyCode::Char('x' | 'X') => Action::Cancel,
                    KeyCode::Char('c' | 'C') => Action::Confirm,
                    KeyCode::Char('r' | 'R') => Action::Rollback,
                    _ => return None,
                };
                if self.cancelling.is_none()
                    && self.current().is_some_and(|r| r.allows(action, local))
                {
                    self.prompt = Some(action);
                }
            }
        }
        None
    }

    pub fn overview(
        &self,
        mut lines: Vec<Line<'static>>,
        area: Rect,
        focused: bool,
    ) -> Vec<Line<'static>> {
        if focused && self.can_restart() {
            lines.push(Line::styled(
                crate::tr!("tasks.restart_hint"),
                Style::default().fg(Color::Cyan),
            ));
        }
        if let Some(state) = self.state()
            && state.busy()
            && area.width >= 52
            && area.height >= 17
        {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                format!("[F4] {}", crate::tr!("tasks.details")),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::raw(state.summary()));
            if let Some(p) = &state.pending_confirmation
                && p.kind == Decision::Network
            {
                lines.push(Line::raw(p.address()));
            } else if let Some(task) = &state.active_operation {
                lines.push(Line::raw(task.operation_id.clone()));
            }
        }
        lines
    }

    pub fn banner(&self, frame: &mut Frame<'_>, area: Rect) {
        let Some(feed) = &self.feed else { return };
        let summary = self.state().map(Snapshot::summary).unwrap_or_default();
        let color = if self.blocked() || matches!(feed, Feed::Offline | Feed::Fault(_)) {
            Color::Yellow
        } else {
            Color::Cyan
        };
        frame.render_widget(
            Paragraph::new(Line::styled(
                format!(
                    "[F4] {} · {}  {summary}",
                    crate::tr!("tasks.details"),
                    feed.label()
                ),
                Style::default().fg(color),
            )),
            area,
        );
    }

    pub fn render(&self, frame: &mut Frame<'_>, local: &Local) {
        let area = frame.area();
        let block = Block::bordered().title(format!(
            " {} · {} ",
            crate::tr!("tasks.details"),
            self.feed.as_ref().map(Feed::label).unwrap_or_default()
        ));
        let region = block.inner(area);
        frame.render_widget(block, area);
        let rows = self.rows();
        let selected = self.current();
        let mut lines = vec![];
        if let Some(Feed::Fault(issue)) = &self.feed {
            lines.push(Line::styled(
                issue.hint(),
                Style::default().fg(Color::Yellow),
            ));
        }
        if let Some(row) = selected {
            lines.push(Line::styled(
                row.label(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::raw(row.id().to_owned()));
            if let Row::Decision(p) = row {
                if p.kind == Decision::Network {
                    lines.push(Line::raw(p.address()));
                    if p.allows(Action::Confirm) {
                        lines.push(Line::raw(crate::tr!(
                            crate::keys::CONSOLE_TAKEOVER_PENDING_HINT
                        )));
                    } else {
                        lines.push(Line::raw(crate::tr!("tasks.unavailable")));
                    }
                } else {
                    lines.push(Line::raw(format!(
                        "{} · lkit frontend status",
                        p.target_version.as_deref().unwrap_or_default()
                    )));
                }
                if let Some(id) = &p.operation_id {
                    lines.push(Line::raw(format!("lkit operation status {id}")));
                }
                lines.push(Line::raw(p.deadline.to_rfc3339()));
            }
            let trial = matches!(row, Row::Decision(p) if p.kind == Decision::Trial);
            if let Some(action) = self.prompt.filter(|&a| row.allows(a, local)) {
                let msg = match action {
                    Action::Confirm if trial => crate::tr!("tasks.keep_trial"),
                    Action::Rollback if trial => crate::tr!("tasks.undo_trial"),
                    Action::Confirm => crate::tr!("tasks.verify"),
                    Action::Rollback => crate::tr!("tasks.undo"),
                    Action::Cancel => crate::tr!("tasks.stop"),
                };
                lines.push(Line::styled(msg, Style::default().fg(Color::Yellow)));
            } else {
                let mut hints = vec![crate::tr!("tasks.select"), crate::tr!("tasks.back")];
                for (action, label) in [
                    (
                        Action::Confirm,
                        if trial {
                            "tasks.confirm_trial"
                        } else {
                            "tasks.confirm"
                        },
                    ),
                    (Action::Rollback, "tasks.revert"),
                    (Action::Cancel, "tasks.cancel"),
                ] {
                    if row.allows(action, local) {
                        hints.push(crate::tr!(label));
                    }
                }
                lines.push(Line::styled(
                    hints.join("  "),
                    Style::default().fg(Color::Green),
                ));
            }
        } else {
            let hint = if let Some(id) = &self.selected {
                lines.push(Line::raw(id.clone()));
                crate::tr!("tasks.changed")
            } else {
                self.state().map(Snapshot::summary).unwrap_or_default()
            };
            lines.push(Line::raw(format!(
                "{}  {}  {hint}",
                crate::tr!("tasks.select"),
                crate::tr!("tasks.back")
            )));
        }
        if let Some(message) = &self.notice {
            lines.push(Line::styled(
                message.clone(),
                Style::default().fg(Color::Yellow),
            ));
        }
        lines.push(Line::raw(""));
        let top = Paragraph::new(lines).wrap(Wrap { trim: false });
        let height = top.line_count(region.width) as u16;
        frame.render_widget(top, region);
        let space = region.height.saturating_sub(height) as usize;
        let offset = rows
            .iter()
            .position(|r| Some(r.id()) == self.selected.as_deref())
            .map_or(0, |i| (i + 1).saturating_sub(space));
        for (i, row) in rows.into_iter().skip(offset).take(space).enumerate() {
            let selected = Some(row.id()) == self.selected.as_deref();
            let prefix = if selected { ">" } else { " " };
            let id = row.id();
            let line = format!(
                "{prefix} {}  {}",
                id.get(id.len().saturating_sub(8)..).unwrap_or(id),
                row.label()
            );
            let style = if selected {
                Style::default().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::default()
            };
            frame.render_widget(
                Paragraph::new(line).style(style),
                Rect::new(region.x, region.y + height + i as u16, region.width, 1),
            );
        }
    }
}

impl ConsoleApp {
    pub(super) fn apply_feed(&mut self, feed: Feed) {
        let previous = self.tasks.state();
        let next = feed.snapshot();
        // watch may coalesce the disconnect and the first new snapshot. Even
        // a durable transaction with the same ID needs a fresh user decision.
        let reconnected = previous.zip(next).is_some_and(|(old, new)| {
            old.daemon_id != new.daemon_id || old.connection_epoch != new.connection_epoch
        });
        let refresh = next.is_some_and(|s| {
            // ConsoleApp::new just inspected this build. The first matching
            // frame needn't hash the same files again on the terminal thread.
            if matches!(self.tasks.feed, Some(Feed::Connecting))
                && let Local::Trial(trial) = &self.snapshot
                && let Some(p) = &s.pending_confirmation
                && p.kind == Decision::Trial
                && p.transaction_id == trial.id
                && p.deadline == trial.deadline
                && p.allows(Action::Confirm) == trial.can_confirm()
            {
                return false;
            }
            previous.is_none_or(|old| {
                old.deployment.version != s.deployment.version
                    || old.deployment.unavailable != s.deployment.unavailable
                    || old.deployment.phase != s.deployment.phase
                    || old.pending_confirmation != s.pending_confirmation
                    || (old.deployment.service_active != s.deployment.service_active
                        && s.pending_confirmation
                            .as_ref()
                            .is_some_and(|p| p.kind == Decision::Trial))
                    || reconnected
            })
        });
        if self.menu() == super::widgets::Menu::Backup
            && next.is_some_and(|state| {
                previous.is_none_or(|old| {
                    reconnected
                        || state.recent_operations.iter().any(|task| {
                            let changed = match task.kind.as_str() {
                                "backup_create" | "backup_delete" => {
                                    task.status == crate::daemon_operations::Status::Succeeded
                                }
                                "switch" | "repair_binary" | "custom" | "restore" | "reinit"
                                | "uninstall" | "bootstrap" | "install" => true,
                                _ => false,
                            };
                            changed
                                && self.backup.last_mutation.as_deref() != Some(&task.operation_id)
                                && !old
                                    .recent_operations
                                    .iter()
                                    .any(|r| r.operation_id == task.operation_id)
                        })
                })
            })
        {
            self.backup.stale = true;
        }
        let invalidate_restart = self.tasks.restart_prompt
            && previous.zip(next).is_none_or(|(old, new)| {
                reconnected
                    || old.deployment != new.deployment
                    || new.busy()
                    || new.recent_operations.iter().any(|t| {
                        !old.recent_operations
                            .iter()
                            .any(|r| r.operation_id == t.operation_id)
                    })
            });
        if invalidate_restart {
            self.tasks.restart_prompt = false;
            self.notice = Notice::Error(crate::tr!("tasks.changed"));
        }
        self.tasks.feed = Some(feed);
        if self.tasks.open && self.tasks.selected.is_none() {
            self.tasks.selected = self.tasks.rows().first().map(|r| r.id().to_owned());
        }
        if refresh {
            let fresh = Local::load();
            // Existing sessions observe newly pending network changes in the
            // banner. Do not override drafts or swap an open decision's target.
            if !matches!(fresh, Local::AwaitingNetworkConfirmation { .. })
                || self.takeover_pending()
            {
                if self.takeover_pending() || matches!(self.snapshot, Local::Trial(_)) {
                    self.takeover_choice = 0;
                }
                self.replace_snapshot(fresh);
                self.clear_workflow_modals();
                if matches!(self.snapshot, Local::Installed { .. }) {
                    self.identity = super::frontend::identity();
                }
            }
        }
        self.tasks.invalidate_prompt(&self.snapshot, reconnected);
        self.reset_disabled_menu_focus();
        if (self.takeover_pending() && !self.takeover_confirm_allowed())
            || (matches!(self.snapshot, Local::Trial(_)) && self.trial_actions().next().is_none())
        {
            self.takeover_choice = 0;
        }
    }

    pub(super) fn task_guard(&mut self, action: ConsoleAction) -> Option<ConsoleAction> {
        if self.tasks.blocked()
            && matches!(
                action,
                ConsoleAction::Command {
                    command: Commands::Service(_)
                        | Commands::Install(_)
                        | Commands::Reinit(_)
                        | Commands::Restore(_)
                        | Commands::Update(_)
                        | Commands::Switch(_)
                        | Commands::Uninstall(_)
                        | Commands::Frontend(_)
                }
            )
        {
            self.notice = Notice::Error(crate::tr!("tasks.blocked"));
            return None;
        }
        Some(action)
    }
}
