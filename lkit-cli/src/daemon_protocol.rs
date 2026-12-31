//! Shared, language-neutral status view. Never put operation payloads in this type.
use crate::daemon_operations::{Record, Stage, Status, timeline};
use crate::deployment::transaction::Phase;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub daemon_id: String,
    /// Client-local only. A watch receiver may skip an intermediate offline frame.
    #[serde(skip)]
    pub connection_epoch: u64,
    pub seq: u64,
    pub deployment: Deployment,
    pub active_operation: Option<Task>,
    pub reconciling_operation_id: Option<String>,
    pub queued_count: usize,
    pub queued_operations: Vec<Task>,
    pub pending_confirmation: Option<Pending>,
    pub recent_operations: Vec<Task>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Deployment {
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_root_sha256: Option<String>,
    pub service_active: Option<bool>,
    pub phase: Option<Phase>,
    pub unavailable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailureCode {
    Failed,
    InvalidUsage,
    RolledBack,
    RecoveryIncomplete,
}

impl FailureCode {
    pub(crate) fn from_record(status: Status, exit_code: Option<u8>) -> Option<Self> {
        if status != Status::Failed {
            return None;
        }
        Some(match exit_code {
            Some(2) => Self::InvalidUsage,
            Some(5) => Self::RolledBack,
            Some(6) => Self::RecoveryIncomplete,
            _ => Self::Failed,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Task {
    pub operation_id: String,
    pub kind: String,
    pub status: Status,
    pub stage: Stage,
    #[serde(default)]
    pub current_step: Option<timeline::Step>,
    pub started_at: Option<DateTime<Utc>>,
    pub progress: Option<Progress>,
    pub available_actions: Vec<Action>,
    pub exit_code: Option<u8>,
    #[serde(default)]
    pub failure_code: Option<FailureCode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Progress {
    pub phase: String,
    #[serde(default)]
    pub done: Option<u64>,
    #[serde(default)]
    pub total: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Cancel,
    Confirm,
    Rollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Network,
    Trial,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub kind: Decision,
    pub transaction_id: String,
    pub operation_id: Option<String>,
    pub phase: Phase,
    pub deadline: DateTime<Utc>,
    pub management_address: Option<String>,
    pub restore: bool,
    pub target_version: Option<String>,
    pub available_actions: Vec<Action>,
}

impl Pending {
    pub fn allows(&self, action: Action) -> bool {
        self.deadline > Utc::now() && self.available_actions.contains(&action)
    }
}

impl Snapshot {
    pub fn busy(&self) -> bool {
        self.active_operation.is_some()
            || self.reconciling_operation_id.is_some()
            || self.pending_confirmation.is_some()
            || self.queued_count > 0
            || self.deployment.phase.is_some()
    }

    pub fn tasks(&self) -> impl Iterator<Item = &Task> {
        self.active_operation
            .iter()
            .chain(&self.queued_operations)
            .chain(&self.recent_operations)
    }
}

impl Task {
    pub fn from_record(op: &Record) -> Self {
        let cancellable = op.status == Status::Queued
            || (op.status == Status::Running
                && op.stage == Stage::Downloading
                && op.cancellable
                && !op.cancel_requested
                && op.kind != crate::daemon_operations::Kind::Service);
        let (started_at, current_step) = if op.status == Status::Queued {
            (None, None)
        } else {
            match timeline::read_events(&op.id) {
                Ok(entries) => {
                    let started_at = (op.status == Status::Running).then(|| {
                        entries
                            .iter()
                            .find(|e| e.event == timeline::Event::Status(Status::Running))
                            .map(|e| e.at)
                    });
                    (started_at.flatten(), timeline::latest_step(&entries))
                }
                Err(_) => (None, None),
            }
        };
        Self {
            operation_id: op.id.clone(),
            kind: op.public_kind(),
            status: op.status,
            stage: op.stage,
            current_step,
            started_at,
            progress: (op.status == Status::Running && op.stage == Stage::Downloading).then(|| {
                let (done, total) = crate::daemon_operations::live_download_progress(&op.id)
                    .unwrap_or((op.downloaded_bytes, op.total_bytes));
                Progress {
                    phase: "downloading".into(),
                    done: Some(done),
                    total,
                }
            }),
            available_actions: if cancellable {
                vec![Action::Cancel]
            } else {
                vec![]
            },
            exit_code: op.exit_code,
            failure_code: FailureCode::from_record(op.status, op.exit_code),
        }
    }
}

pub(crate) fn socket_path() -> std::path::PathBuf {
    use crate::deployment::layout;
    if layout::lkit_territory() == std::path::Path::new(layout::LKIT_TERRITORY) {
        "/run/lkit/daemon.sock".into()
    } else {
        layout::territory_run_dir().join("control/daemon.sock")
    }
}
