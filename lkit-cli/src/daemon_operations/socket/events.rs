//! Global and per-operation SSE streams share a bounded subscription pool.
pub(super) mod state;
use super::{
    api::{Error, error, reserve},
    protocol,
};
use crate::backup::lkb::BackupProgress;
use crate::daemon_operations::{self as ops, Record, Status};
use axum::{
    Extension, Json,
    extract::Path,
    response::sse::{Event, KeepAlive, Sse},
};
use futures_util::stream;
use rustix::fs::inotify;
use serde_json::{Value, json};
use state::Hub;
use std::{
    io,
    os::fd::OwnedFd,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    sync::{Semaphore, watch},
};
pub(super) const MAX_STREAMS: usize = 16;
// Only one backup executes under the install lock. Keep just its latest
// counters, never the current filename, remark or raw operation record.
type Progress = Option<(String, Value)>;
static LIVE: LazyLock<watch::Sender<Progress>> = LazyLock::new(|| watch::channel(None).0);

pub(in crate::daemon_operations) fn progress(id: &str, update: BackupProgress) {
    let value = match update {
        BackupProgress::Exporting => json!({"phase":"exporting"}),
        BackupProgress::Archiving { done, total, .. } => {
            json!({"phase":"archiving","done":done,"total":total})
        }
        BackupProgress::Finalizing => json!({"phase":"finalizing"}),
    };
    LIVE.send_replace(Some((id.to_owned(), value)));
}

struct Subscription {
    record: Record,
    current_step: Option<ops::timeline::Step>,
    changes: AsyncFd<OwnedFd>,
    live: watch::Receiver<Progress>,
    download: watch::Receiver<ops::DownloadProgress>,
}

impl Subscription {
    async fn open(id: String) -> Result<Self, Error> {
        ops::validate_id(&id).map_err(|_| error("invalid_params"))?;
        // Register before the initial read. Atomic renames also catch CLI
        // cancellations made outside the daemon process.
        let changes = watch_queue().map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => error("operation_not_found"),
            _ => error("internal_error"),
        })?;
        let live = LIVE.subscribe();
        let download = ops::subscribe_download_progress();
        let (record, current_step) = load(id).await.map_err(error)?;
        Ok(Self {
            record,
            current_step,
            changes,
            live,
            download,
        })
    }

    fn snapshot(&mut self) -> Value {
        let live_download = self
            .download
            .borrow_and_update()
            .as_ref()
            .filter(|(id, _, _)| *id == self.record.id)
            .map(|(_, done, total)| (*done, *total));
        let mut body = protocol::status_with_live(&self.record, self.current_step, live_download);
        if let Some((id, value)) = self.live.borrow_and_update().as_ref()
            && self.record.status == Status::Running
            && *id == self.record.id
        {
            body["progress"] = value.clone();
        }
        body
    }

    async fn changed(&mut self) -> io::Result<()> {
        loop {
            tokio::select! {
                biased;
                result = self.changes.async_io(tokio::io::Interest::READABLE, |fd| {
                    rustix::io::read(fd, &mut [0u8; 4096][..]).map_err(io::Error::from)
                }) => {
                    result?;
                    let (next, next_step) = load(self.record.id.clone()).await.map_err(io::Error::other)?;
                    if next.revision != self.record.revision || next_step != self.current_step {
                        self.record = next;
                        self.current_step = next_step;
                        return Ok(());
                    }
                }
                result = self.live.changed() => {
                    result.map_err(io::Error::other)?;
                    if self.record.status == Status::Running
                        && self.live.borrow().as_ref().is_some_and(|(id, _)| *id == self.record.id)
                    {
                        return Ok(());
                    }
                }
                result = self.download.changed() => {
                    result.map_err(io::Error::other)?;
                    if self.record.status == Status::Running
                        && self.record.stage == ops::Stage::Downloading
                        && self
                            .download
                            .borrow()
                            .as_ref()
                            .is_some_and(|(id, _, _)| *id == self.record.id)
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
}

fn watch_queue() -> io::Result<AsyncFd<OwnedFd>> {
    let fd = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        ops::directory(),
        inotify::WatchFlags::MOVED_TO | inotify::WatchFlags::DELETE,
    )?;
    AsyncFd::new(fd)
}

async fn load(id: String) -> Result<(Record, Option<ops::timeline::Step>), &'static str> {
    tokio::task::spawn_blocking(move || {
        let record = protocol::read_operation(&id)?;
        let step = (record.status != Status::Queued)
            .then(|| ops::timeline::read_current_step(&record.id))
            .flatten();
        Ok((record, step))
    })
    .await
    .map_err(|_| "internal_error")?
}

pub(super) async fn snapshot(
    Extension(hub): Extension<Arc<Hub>>,
) -> Result<Json<crate::daemon_protocol::Snapshot>, Error> {
    let state = hub
        .snapshot()
        .await
        .ok_or_else(|| error("state_unavailable"))?;
    Ok(Json((*state).clone()))
}

pub(super) async fn global(
    Extension(hub): Extension<Arc<Hub>>,
    Extension(slots): Extension<Arc<Semaphore>>,
) -> Result<impl axum::response::IntoResponse, Error> {
    let permit = reserve(slots)?;
    let rx = hub.frames.subscribe();
    hub.refresh()
        .await
        .ok_or_else(|| error("state_unavailable"))?;
    let updates = stream::try_unfold((rx, permit, true), |(mut rx, permit, first)| async move {
        if !first && rx.changed().await.is_err() {
            return Ok::<_, io::Error>(None);
        }
        let snapshot = rx
            .borrow_and_update()
            .clone()
            .ok_or_else(|| io::Error::other("state unavailable"))?;
        let event = Event::default()
            .event("state")
            .json_data(&*snapshot)
            .map_err(io::Error::other)?;
        Ok(Some((event, (rx, permit, false))))
    });
    Ok(Sse::new(updates).keep_alive(KeepAlive::default().interval(Duration::from_secs(5))))
}

pub(super) async fn events(
    Extension(slots): Extension<Arc<Semaphore>>,
    Path(id): Path<String>,
) -> Result<impl axum::response::IntoResponse, Error> {
    let permit = reserve(slots)?;
    let sub = Subscription::open(id).await?;
    let updates = stream::try_unfold((sub, permit, true), |(mut sub, permit, first)| async move {
        if !first {
            if sub.record.status.terminal() {
                return Ok::<_, io::Error>(None);
            }
            sub.changed().await?;
        }
        let event = Event::default()
            .event("operation")
            .json_data(sub.snapshot())
            .map_err(io::Error::other)?;
        Ok(Some((event, (sub, permit, false))))
    });
    Ok(Sse::new(updates).keep_alive(KeepAlive::default().interval(Duration::from_secs(5))))
}

#[cfg(test)]
mod tests;
