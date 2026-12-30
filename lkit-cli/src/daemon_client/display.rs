use crate::daemon_operations::{Status, timeline};
use crate::daemon_protocol::{Action, Decision, Pending, Snapshot, Task};
use crate::deployment::transaction::Phase;
use chrono::Utc;
use std::fmt::Write;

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
    pub fn summary(&self) -> String {
        let left = (self.deadline - Utc::now()).num_seconds().max(0);
        if self.phase == Phase::RollingBack {
            return crate::tr!("tasks.kind.network_rollback");
        }
        if self.phase == Phase::Finalizing {
            return crate::tr!("tasks.finalizing");
        }
        if left == 0 {
            return crate::tr!("tasks.expired");
        }
        let title = match self.kind {
            Decision::Trial => crate::tr!("tasks.trial"),
            Decision::Network if self.available_actions.is_empty() => crate::tr!("tasks.waiting"),
            Decision::Network => crate::tr!("tasks.pending"),
        };
        format!("{title} · {:02}:{:02}", left / 60, left % 60)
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
            let _ = write!(
                s,
                "\n{}  {}  {}",
                p.summary(),
                p.transaction_id,
                p.deadline.to_rfc3339()
            );
            if let Some(id) = &p.operation_id {
                let _ = write!(s, "\n  lkit operation status {id}");
            }
            if p.kind == Decision::Trial {
                let _ = write!(s, "\n  lkit frontend status");
                for (action, name) in [(Action::Confirm, "confirm"), (Action::Rollback, "rollback")]
                {
                    if p.allows(action) {
                        let _ = write!(
                            s,
                            "\n  lkit custom {name} --transaction {}",
                            p.transaction_id
                        );
                    }
                }
            } else {
                let _ = write!(s, "\n  {}", p.address());
                for (action, name) in [(Action::Confirm, "confirm"), (Action::Rollback, "rollback")]
                {
                    if p.allows(action) {
                        let _ = write!(
                            s,
                            "\n  lkit network {name} --transaction {}",
                            p.transaction_id
                        );
                    }
                }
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
