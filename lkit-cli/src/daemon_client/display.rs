use super::Feed;
use crate::daemon_operations::{Status, timeline};
use crate::daemon_protocol::{Action, Decision, Pending, Snapshot, Task};
use crate::deployment::transaction::Phase;
use chrono::{DateTime, Utc};
use crossterm::cursor::MoveToPreviousLine;
use crossterm::terminal::{Clear, ClearType};
use std::fmt::Write;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

impl Task {
    pub fn summary(&self) -> String {
        let key = format!("tasks.kind.{}", self.kind);
        let kind = crate::tr!(&key);
        let mut text = if self.status == Status::Running {
            let stage = match self.progress.as_ref().map(|p| p.phase.as_str()) {
                Some("archiving") => crate::tr!("tasks.archiving"),
                Some("exporting") => crate::tr!("tasks.exporting"),
                Some("finalizing") => crate::tr!("tasks.finalizing"),
                _ => crate::tr!(timeline::Event::Stage(self.stage).key()),
            };
            format!("{kind} · {stage}")
        } else {
            format!(
                "{kind} · {}",
                crate::tr!(timeline::Event::Status(self.status).key())
            )
        };
        if let Some(progress) = &self.progress
            && let Some(done) = progress.done
        {
            if let Some(total) = progress.total.filter(|&t| t > 0) {
                let _ = write!(
                    text,
                    " {}% ({done}/{total})",
                    done.saturating_mul(100)
                        .checked_div(total)
                        .unwrap_or(0)
                        .min(100)
                );
            } else {
                let _ = write!(text, " {done} B");
            }
        }
        if let Some(start) = self.started_at {
            let _ = write!(text, " · {}s", (Utc::now() - start).num_seconds().max(0));
        }
        if let Some(code) = self.exit_code
            && self.status.terminal()
        {
            let _ = write!(text, " · exit {code}");
        }
        text
    }
}

impl Pending {
    fn remaining_at(&self, now: DateTime<Utc>) -> Duration {
        match self.phase {
            Phase::AwaitingNetworkConfirmation | Phase::AwaitingTrialConfirmation => {
                (self.deadline - now).to_std().unwrap_or_default()
            }
            _ => Duration::ZERO,
        }
    }

    // A positive fraction of a second still belongs to the open window.
    // Wake at the next displayed second boundary, including the deadline.
    fn next_refresh(&self, now: DateTime<Utc>) -> Option<Duration> {
        let left = self.remaining_at(now);
        match left.subsec_nanos() {
            0 => (!left.is_zero()).then_some(Duration::from_secs(1)),
            nanos => Some(Duration::from_nanos(nanos.into())),
        }
    }

    pub fn summary(&self) -> String {
        self.summary_at(Utc::now())
    }

    fn summary_at(&self, now: DateTime<Utc>) -> String {
        if self.phase == Phase::RollingBack {
            return crate::tr!("tasks.kind.network_rollback");
        }
        if self.phase == Phase::Finalizing {
            return crate::tr!("tasks.finalizing");
        }
        let remaining = self.remaining_at(now);
        let left = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
        if left == 0 {
            return crate::tr!("tasks.expired");
        }
        let title = match self.kind {
            _ if self.available_actions.is_empty() => crate::tr!("tasks.waiting"),
            Decision::Trial => crate::tr!("tasks.trial"),
            Decision::Network => crate::tr!("tasks.pending"),
        };
        format!("{title} · {:02}:{:02}", left / 60, left % 60)
    }

    fn write_actions(&self, s: &mut String, now: DateTime<Utc>) {
        if self.remaining_at(now).is_zero() {
            return;
        }
        let command = match self.kind {
            Decision::Trial => "custom",
            Decision::Network => "network",
        };
        for (action, name) in [(Action::Confirm, "confirm"), (Action::Rollback, "rollback")] {
            if self.available_actions.contains(&action) {
                let _ = write!(
                    s,
                    "\n  lkit {command} {name} --transaction {}",
                    self.transaction_id
                );
            }
        }
    }

    pub fn address(&self) -> String {
        if self.restore {
            crate::tr!(crate::keys::RESTORE_NETWORK_ADDRESS)
        } else {
            self.management_address
                .clone()
                .unwrap_or_else(|| crate::tr!(crate::keys::TAKEOVER_DHCP_LEASE))
        }
    }
}

impl Snapshot {
    pub fn summary(&self) -> String {
        let mut result = if let Some(p) = &self.pending_confirmation {
            p.summary()
        } else if let Some(t) = &self.active_operation {
            t.summary()
        } else if self.reconciling_operation_id.is_some() {
            crate::tr!("tasks.reconciling")
        } else if let Some(phase) = self.deployment.phase {
            phase.key().into()
        } else if self.deployment.unavailable {
            crate::tr!("tasks.unknown")
        } else if self.queued_count > 0 {
            String::new()
        } else {
            crate::tr!("tasks.idle")
        };
        if self.queued_count > 0 {
            let _ = write!(
                result,
                "  {} {}",
                crate::tr!("tasks.queued"),
                self.queued_count
            );
        }
        result
    }

    pub fn report(&self) -> String {
        self.report_at(Utc::now(), false)
    }

    fn report_at(&self, now: DateTime<Utc>, inline: bool) -> String {
        let d = &self.deployment;
        let version = if d.unavailable {
            crate::tr!("tasks.unknown")
        } else {
            d.version
                .clone()
                .unwrap_or_else(|| crate::tr!("tasks.absent"))
        };
        let service = match d.service_active {
            Some(true) => crate::tr!("tasks.active"),
            Some(false) => crate::tr!("tasks.stopped"),
            None => crate::tr!("tasks.unknown"),
        };
        let mut s = format!(
            "Landscape  {version} · {service}\n{}  {}",
            crate::tr!("tasks.queued"),
            self.queued_count
        );
        if let Some(p) = &self.pending_confirmation {
            s.push('\n');
            if !inline {
                let _ = write!(s, "{}  ", p.summary_at(now));
            }
            let _ = write!(s, "{}  {}", p.transaction_id, p.deadline.to_rfc3339());
            if let Some(id) = &p.operation_id {
                let _ = write!(s, "\n  lkit operation status {id}");
            }
            if p.kind == Decision::Trial {
                let _ = write!(s, "\n  lkit frontend status");
            } else {
                let _ = write!(s, "\n  {}", p.address());
            }
            if !inline {
                p.write_actions(&mut s, now);
            }
        }
        if !self.busy() {
            let _ = write!(s, "\n{}", self.summary());
        } else if self.pending_confirmation.is_none()
            && self.active_operation.is_none()
            && let Some(phase) = d.phase
        {
            let _ = write!(s, "\n{}", phase.key());
        }
        if let Some(id) = &self.reconciling_operation_id {
            let _ = write!(
                s,
                "\n{}  lkit operation status {id}",
                crate::tr!("tasks.reconciling")
            );
        }
        for task in self.active_operation.iter().chain(&self.queued_operations) {
            let _ = write!(s, "\n{}  {}", task.operation_id, task.summary());
            if task.available_actions.contains(&Action::Cancel) {
                let _ = write!(s, "\n  lkit operation cancel {}", task.operation_id);
            }
        }
        if !self.recent_operations.is_empty() {
            let _ = write!(s, "\n{}", crate::tr!("tasks.history"));
            for task in &self.recent_operations {
                let _ = write!(s, "\n{}  {}", task.operation_id, task.summary());
            }
        }
        s
    }
}

impl Feed {
    pub(super) fn refresh_after(&self, now: DateTime<Utc>) -> Option<Duration> {
        self.snapshot()?
            .pending_confirmation
            .as_ref()?
            .next_refresh(now)
    }
}

// The terminal footer contains just the action hints and the countdown.
// Only the line widths are needed to erase it, including wrapped commands.
#[derive(Default)]
pub(super) struct WatchOutput {
    action_widths: Vec<usize>,
    summary_width: usize,
}

impl WatchOutput {
    fn clear_footer(&mut self, out: &mut String, (cols, rows): (u16, u16), clear_actions: bool) {
        let wrapped = |width: usize| width.div_ceil(usize::from(cols));
        let mut erase = wrapped(std::mem::take(&mut self.summary_width));
        if clear_actions {
            erase += self.action_widths.drain(..).map(wrapped).sum::<usize>();
        }
        if erase > 0 {
            let lines = erase.min(usize::from(rows - 1)) as u16;
            let _ = write!(
                out,
                "{}{}",
                MoveToPreviousLine(lines),
                Clear(ClearType::FromCursorDown)
            );
        }
    }

    pub(super) fn render(
        &mut self,
        view: &Feed,
        changed: bool,
        now: DateTime<Utc>,
        size: Option<(u16, u16)>,
    ) -> String {
        let state = view.snapshot();
        let pending = state.and_then(|s| s.pending_confirmation.as_ref());
        let mut out = String::new();
        let inline = size.filter(|&(cols, rows)| cols > 0 && rows > 1);
        if let Some(size) = inline {
            let clear_actions = changed || pending.is_none_or(|p| p.remaining_at(now).is_zero());
            self.clear_footer(&mut out, size, clear_actions);
        } else {
            *self = Self::default();
        }

        let Some(state) = state else { return out };
        if changed {
            let _ = writeln!(out, "{}", view.label());
            out.push_str(&state.report_at(now, inline.is_some()));
        }
        if let Some(p) = pending {
            if inline.is_some() {
                if changed {
                    let start = out.len();
                    p.write_actions(&mut out, now);
                    self.action_widths
                        .extend(out[start..].lines().map(UnicodeWidthStr::width));
                    out.push('\n');
                }
                let summary = p.summary_at(now);
                self.summary_width = summary.width();
                out.push_str(&summary);
            } else if !changed {
                let _ = write!(out, "{}  {}", p.summary_at(now), p.transaction_id);
            }
        }
        out.push('\n');
        out
    }
}
