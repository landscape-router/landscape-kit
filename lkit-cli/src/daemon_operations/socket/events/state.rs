//! One publisher for all clients. Disk is authoritative, including changes made
//! by other processes. No installation lock or service probe on the async runtime.
use super::{LIVE, ops};
use crate::daemon_operations::{Record, Status};
use crate::daemon_protocol::{Action, Decision, Deployment, Pending, Snapshot, Task};
use crate::deployment::{
    plan::InstallError,
    runtime::InstallRuntime,
    state,
    transaction::{self, Phase, TransactionFile},
};
use crate::service::manager::ManagedService;
use chrono::{DateTime, Utc};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Notify, watch};
use tokio::time::Instant;

pub(in crate::daemon_operations::socket) type Frame = Option<Arc<Snapshot>>;

pub(in crate::daemon_operations::socket) struct Hub {
    runtime: Option<Arc<InstallRuntime>>,
    id: String,
    pub frames: watch::Sender<Frame>,
    writer: Mutex<Writer>,
    probe_done: Arc<Notify>,
}

#[derive(Default)]
struct Writer {
    refreshed: Option<Instant>,
    service_epoch: u64,
    seq: u64,
    service: Option<(Instant, Option<bool>)>,
    trial: Option<TrialProbe>,
}

#[derive(Clone, Copy)]
struct Observation {
    at: Instant,
    verified: bool,
}

// All subscribers share one check. Refresh before expiry so a normal recheck
// doesn't withdraw and then re-offer Confirm under the user's cursor.
struct TrialProbe {
    id: String,
    deadline: DateTime<Utc>,
    last: Option<Observation>,
    running: Option<watch::Receiver<Option<Observation>>>,
}

impl TrialProbe {
    fn finished(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|rx| rx.has_changed().unwrap_or(true))
    }

    fn update(
        &mut self,
        start: impl FnOnce() -> watch::Receiver<Option<Observation>>,
    ) -> Option<Observation> {
        if self.finished()
            && let Some(rx) = self.running.take()
        {
            self.last = Some(rx.borrow().unwrap_or_else(|| Observation {
                at: Instant::now(),
                verified: false,
            }));
        }
        if self.running.is_none()
            && self
                .last
                .is_none_or(|o| o.at.elapsed() >= Duration::from_secs(3))
        {
            self.running = Some(start());
        }
        self.last
            .filter(|o| o.at.elapsed() < Duration::from_secs(5))
    }
}

impl Writer {
    fn apply_trial(&mut self, hub: &Hub, snapshot: &mut Snapshot) {
        let Some(p) = snapshot
            .pending_confirmation
            .as_mut()
            .filter(|p| p.kind == Decision::Trial && p.allows(Action::Rollback))
        else {
            self.trial = None;
            return;
        };
        if snapshot.deployment.service_active != Some(true) {
            self.trial = None;
            return;
        }
        let Some(runtime) = &hub.runtime else { return };
        if self
            .trial
            .as_ref()
            .is_some_and(|probe| probe.id != p.transaction_id || probe.deadline != p.deadline)
        {
            self.trial = None;
        }
        let probe = self.trial.get_or_insert_with(|| TrialProbe {
            id: p.transaction_id.clone(),
            deadline: p.deadline,
            last: None,
            running: None,
        });
        let check = probe.update(|| {
            let (tx, rx) = watch::channel(None);
            let runtime = runtime.clone();
            let done = hub.probe_done.clone();
            let id = p.transaction_id.clone();
            let deadline = p.deadline;
            tokio::task::spawn_blocking(move || {
                let verified =
                    crate::workflows::status::Deployment::probe_trial(&runtime, &id, deadline);
                tx.send_replace(Some(Observation {
                    at: Instant::now(),
                    verified,
                }));
                done.notify_one();
            });
            rx
        });
        if check.is_some_and(|check| check.verified) {
            p.available_actions.insert(0, Action::Confirm);
        }
    }
}

impl Hub {
    pub fn new(runtime: Option<Arc<InstallRuntime>>) -> Self {
        Self {
            runtime,
            id: uuid::Uuid::now_v7().to_string(),
            frames: watch::channel(None).0,
            writer: Mutex::default(),
            probe_done: Arc::default(),
        }
    }

    // A one-shot GET can briefly await the shared check. Neither the publisher
    // nor another subscriber waits behind a large tree hash or a slow manager.
    pub async fn snapshot(&self) -> Frame {
        let frame = self.refresh().await?;
        if !frame
            .pending_confirmation
            .as_ref()
            .is_some_and(|p| p.kind == Decision::Trial)
        {
            return Some(frame);
        }
        let running = self
            .writer
            .lock()
            .await
            .trial
            .as_ref()
            .and_then(|p| p.running.clone());
        let Some(mut probe) = running else {
            return self.frames.borrow().clone();
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), probe.changed()).await;
        self.refresh().await
    }

    pub async fn refresh(&self) -> Frame {
        let mut writer = self.writer.lock().await;
        let epoch = ops::maintenance::SERVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        if writer.service_epoch != epoch {
            writer.service_epoch = epoch;
            writer.service = None;
            writer.trial = None;
            writer.refreshed = None;
        }
        if writer
            .refreshed
            .is_some_and(|last| last.elapsed() < Duration::from_millis(100))
            && !writer
                .trial
                .as_ref()
                .is_some_and(|p| p.finished() || p.deadline <= Utc::now())
        {
            return self.frames.borrow().clone();
        }
        let runtime = self.runtime.clone();
        let service = writer
            .service
            .filter(|(t, _)| t.elapsed() < Duration::from_secs(5));
        let result =
            tokio::task::spawn_blocking(move || collect(runtime.as_deref(), service)).await;
        writer.refreshed = Some(Instant::now());
        let Ok(Ok((mut snapshot, service))) = result else {
            writer.trial = None;
            self.frames.send_replace(None);
            return None;
        };
        writer.service = service;
        writer.apply_trial(self, &mut snapshot);
        snapshot.daemon_id.clone_from(&self.id);
        snapshot.seq = writer.seq;
        if let Some(old) = self.frames.borrow().as_ref()
            && **old == snapshot
        {
            return Some(old.clone());
        }
        writer.seq += 1;
        snapshot.seq = writer.seq;
        let value = Some(Arc::new(snapshot));
        self.frames.send_replace(value.clone());
        value
    }

    pub async fn publish(&self) {
        let mut live = LIVE.subscribe();
        let mut download = ops::subscribe_download_progress();
        let mut changes = super::watch_queue().ok();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if changes.is_none() {changes = super::watch_queue().ok();}
                }
                _ = live.changed() => {}
                _ = download.changed() => {}
                _ = self.probe_done.notified() => {}
                result = async {
                    let Some(fd) = &changes else {return std::future::pending().await};
                    fd.async_io(tokio::io::Interest::READABLE, |fd| rustix::io::read(fd, &mut [0u8;4096][..]).map_err(std::io::Error::from)).await
                } => {if result.is_err(){ changes = None; }}
            }
            if self.frames.receiver_count() > 0 {
                // Coalesce bursts and bound work even during fast archive updates.
                tokio::time::sleep(Duration::from_millis(120)).await;
                self.refresh().await;
            }
        }
    }
}

type Service = Option<(Instant, Option<bool>)>;

fn collect(
    runtime: Option<&InstallRuntime>,
    mut service: Service,
) -> Result<(Snapshot, Service), InstallError> {
    let records = ops::list()?;
    let mut deployment = Deployment::default();
    let pending = match deployment_state(&records, &mut deployment) {
        Ok(p) => p,
        Err(_) => {
            deployment.unavailable = true;
            None
        }
    };
    if deployment.version.is_some() {
        if let Some(runtime) = runtime {
            let (_, active) = service.get_or_insert_with(|| {
                (
                    Instant::now(),
                    runtime
                        .service_manager
                        .is_active(ManagedService::LandscapeRouter)
                        .ok(),
                )
            });
            deployment.service_active = *active;
        }
    } else {
        service = None;
    }
    Ok((assemble(&records, deployment, pending), service))
}

fn deployment_state(
    records: &[Record],
    deployment: &mut Deployment,
) -> Result<Option<Pending>, InstallError> {
    let installed = state::read_state()?;
    let root = match installed {
        Some(s) => {
            let root = crate::deployment::root::normalize_install_root(std::path::Path::new(
                &s.canonical_install_root,
            ))?;
            let data_dir = root.canonical.join("data");
            let config_dir = std::fs::canonicalize(&data_dir).unwrap_or(data_dir);
            deployment.version = Some(s.active_version);
            deployment.config_dir_sha256 = Some(crate::release::artifacts::hash_str(
                &config_dir.to_string_lossy(),
            ));
            root
        }
        None => match state::discover_landscape_root_from_unfinished_transaction()? {
            Some(root) => root,
            None => return Ok(None),
        },
    };
    let Some(tx) = transaction::find_unfinished(&root)? else {
        return Ok(None);
    };
    deployment.phase = Some(tx.phase);
    pending_for(&tx, records)
}

pub(in crate::daemon_operations::socket) fn window_open(tx: &TransactionFile) -> bool {
    #[cfg(test)]
    if let Some(guard) = &tx.restore_confirmation {
        return crate::workflows::restore::confirmation::check_window_in_boot(
            guard,
            ops::tests::fixture_boot_id,
        )
        .is_ok();
    }
    crate::network::takeover::validate_action(tx, true).is_ok()
}

fn pending_for(tx: &TransactionFile, records: &[Record]) -> Result<Option<Pending>, InstallError> {
    let (kind, deadline) = if tx.phase == Phase::AwaitingTrialConfirmation {
        (Decision::Trial, crate::workflows::trial::deadline(tx)?)
    } else if let Some((deadline, _)) = tx.confirmation_window()
        && matches!(
            tx.phase,
            Phase::AwaitingNetworkConfirmation | Phase::Finalizing | Phase::RollingBack
        )
    {
        (Decision::Network, deadline)
    } else {
        return Ok(None);
    };
    let id = &tx.transaction_id;
    let original = records
        .iter()
        .find(|r| r.transaction_id.as_ref() == Some(id) && !ops::is_decision(r.kind));
    let deciding = records
        .iter()
        .any(|r| r.network_transaction.as_ref() == Some(id) && !r.status.terminal());
    let mut actions = vec![];
    if !deciding
        && deadline > Utc::now()
        && match kind {
            Decision::Network => tx.phase == Phase::AwaitingNetworkConfirmation && window_open(tx),
            Decision::Trial => crate::workflows::trial::validate_decision(tx, true).is_ok(),
        }
    {
        if kind == Decision::Network {
            actions.push(Action::Confirm);
        }
        actions.push(Action::Rollback);
    }
    Ok(Some(Pending {
        kind,
        transaction_id: id.clone(),
        operation_id: original.map(|r| r.id.clone()),
        phase: tx.phase,
        deadline,
        restore: tx.uses_backup_address(),
        management_address: tx
            .network_takeover
            .as_ref()
            .and_then(|n| n.plan.management_address())
            .map(|a| a.to_string()),
        target_version: tx.target_version.clone(),
        available_actions: actions,
    }))
}

fn assemble(
    records: &[Record],
    deployment: Deployment,
    pending_confirmation: Option<Pending>,
) -> Snapshot {
    // A decision and the operation waiting for it can coexist. Never infer an
    // actionable confirmation from the older operation's status alone.
    let mut active_operation = records
        .iter()
        .filter(|r| matches!(r.status, Status::Running | Status::Recovering))
        .max_by_key(|r| (r.status == Status::Running, ops::is_decision(r.kind)))
        .map(Task::from_record);
    if let Some(task) = &mut active_operation
        && task.status == Status::Running
        && let Some((id, value)) = LIVE.borrow().as_ref()
        && *id == task.operation_id
    {
        task.progress = serde_json::from_value(value.clone()).ok();
    }
    let queued = records.iter().filter(|r| r.status == Status::Queued);
    Snapshot {
        daemon_id: String::new(),
        connection_epoch: 0,
        seq: 0,
        deployment,
        active_operation,
        reconciling_operation_id: records
            .iter()
            .find(|r| {
                r.status == Status::AwaitingConfirmation
                    && pending_confirmation
                        .as_ref()
                        .and_then(|p| p.operation_id.as_ref())
                        != Some(&r.id)
            })
            .map(|r| r.id.clone()),
        queued_count: queued.clone().count(),
        queued_operations: queued.take(16).map(Task::from_record).collect(),
        pending_confirmation,
        recent_operations: records
            .iter()
            .rev()
            .filter(|r| r.status.terminal())
            .take(10)
            .map(Task::from_record)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn slow_trial_check_preserves_service_status() {
        use crate::service::{host_network::TestInitManager, manager::ServiceManagerKind};

        let work = crate::package::Work::new().unwrap();
        let manager = TestInitManager::new(ServiceManagerKind::Openrc, &work.0.join("etc"));
        let runtime = InstallRuntime::with_test_manager(Box::new(manager));
        let hub = Hub::new(Some(Arc::new(runtime)));
        let deadline = Utc::now() + chrono::Duration::minutes(5);
        let pending = Pending {
            kind: Decision::Trial,
            transaction_id: "trial".into(),
            operation_id: None,
            phase: Phase::AwaitingTrialConfirmation,
            deadline,
            management_address: None,
            restore: false,
            target_version: None,
            available_actions: vec![Action::Rollback],
        };
        let mut snapshot = assemble(&[], Deployment::default(), Some(pending));
        snapshot.deployment.service_active = Some(true);
        let (_sender, running) = watch::channel(None);
        let mut writer = Writer {
            trial: Some(TrialProbe {
                id: "trial".into(),
                deadline,
                last: None,
                running: Some(running),
            }),
            ..Writer::default()
        };
        tokio::time::advance(Duration::from_secs(6)).await;
        writer.apply_trial(&hub, &mut snapshot);
        assert_eq!(snapshot.deployment.service_active, Some(true));
        let pending = snapshot.pending_confirmation.unwrap();
        assert!(pending.allows(Action::Rollback));
        assert!(!pending.allows(Action::Confirm));
    }

    #[tokio::test(start_paused = true)]
    async fn trial_probe_shares_work_and_expires_while_a_recheck_is_slow() {
        let mut probe = TrialProbe {
            id: "trial".into(),
            deadline: Utc::now() + chrono::Duration::minutes(5),
            last: None,
            running: None,
        };
        fn unexpected() -> watch::Receiver<Option<Observation>> {
            panic!("duplicate trial probe")
        }
        let (first, rx) = watch::channel(None);
        assert!(probe.update(|| rx).is_none());
        assert!(probe.update(unexpected).is_none());
        first.send_replace(Some(Observation {
            at: Instant::now(),
            verified: true,
        }));
        drop(first);
        assert!(probe.update(unexpected).unwrap().verified);
        tokio::time::advance(Duration::from_secs(3)).await;
        let (second, rx) = watch::channel(None);
        assert!(probe.update(|| rx).unwrap().verified);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(probe.update(unexpected).is_none());
        second.send_replace(Some(Observation {
            at: Instant::now(),
            verified: false,
        }));
        assert!(!probe.update(unexpected).unwrap().verified);
        assert!(!probe.update(unexpected).unwrap().verified);
    }
}
