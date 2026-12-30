//! Shared, language-neutral status view. Never put operation payloads in this type.
mod client;
mod display;
pub(crate) use client::{Feed, Options, run, submit, subscribe};

use crate::daemon_operations::{Record, Stage, Status, timeline};
use crate::deployment::transaction::Phase;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Cancel {
        operation_id: String,
    },
    Confirm {
        transaction_id: String,
        #[serde(default = "crate::i18n::current")]
        language: crate::i18n::Language,
    },
    Rollback {
        transaction_id: String,
        #[serde(default = "crate::i18n::current")]
        language: crate::i18n::Language,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub daemon_id: String,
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
    pub service_active: Option<bool>,
    pub phase: Option<Phase>,
    pub unavailable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Task {
    pub operation_id: String,
    pub kind: String,
    pub status: Status,
    pub stage: Stage,
    pub started_at: Option<DateTime<Utc>>,
    pub progress: Option<Progress>,
    pub available_actions: Vec<Action>,
    pub exit_code: Option<u8>,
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
        let started_at = if op.status == Status::Running {
            timeline::read_events(&op.id).ok().and_then(|entries| {
                entries
                    .into_iter()
                    .find(|e| e.event == timeline::Event::Status(Status::Running))
                    .map(|e| e.at)
            })
        } else {
            None
        };
        Self {
            operation_id: op.id.clone(),
            kind: op.public_kind(),
            status: op.status,
            stage: op.stage,
            started_at,
            progress: (op.status == Status::Running && op.stage == Stage::Downloading).then(|| {
                Progress {
                    phase: "downloading".into(),
                    done: Some(op.downloaded_bytes),
                    total: op.total_bytes,
                }
            }),
            available_actions: if cancellable {
                vec![Action::Cancel]
            } else {
                vec![]
            },
            exit_code: op.exit_code,
        }
    }
}
