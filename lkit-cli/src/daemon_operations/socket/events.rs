//! Opt-in status and backup API. The durable queue remains authoritative.
mod state;
use super::{IO_TIMEOUT, MAX_CONNECTIONS, MAX_REQUEST, Server, bind, directory, protocol};
use crate::backup::lkb::BackupProgress;
use crate::daemon_operations::{self as ops, Record, Status};
use crate::deployment::runtime::InstallRuntime;
use axum::Extension;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustix::fs::inotify;
use serde_json::{Value, json};
use state::Hub;
use std::io;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;

const MAX_STREAMS: usize = 16;
const HTTP_CONNECTIONS: usize = MAX_STREAMS + MAX_CONNECTIONS;

type Error = (StatusCode, Json<Value>);
type Gate = Arc<Mutex<()>>;

fn error(code: &'static str) -> Error {
    let status = match code {
        "invalid_params" => StatusCode::BAD_REQUEST,
        "operation_not_found" | "not_installed" => StatusCode::NOT_FOUND,
        "busy" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(protocol::failure(code)))
}

async fn parse<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Error> {
    let Json(raw) = tokio::time::timeout(
        IO_TIMEOUT,
        Json::<Box<serde_json::value::RawValue>>::from_request(request, &()),
    )
    .await
    .map_err(|_| {
        (
            StatusCode::REQUEST_TIMEOUT,
            Json(protocol::failure("timeout")),
        )
    })?
    .map_err(|rejection| {
        (
            rejection.status(),
            Json(protocol::failure("invalid_request")),
        )
    })?;
    // Serde can also deserialize structs from positional arrays. Require the
    // same named fields as the management socket, including duplicate checks.
    if !raw.get().starts_with('{') {
        return Err(error("invalid_params"));
    }
    serde_json::from_str(raw.get()).map_err(|_| error("invalid_params"))
}

async fn create(
    State(gate): State<Gate>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    let input = parse(request).await?;
    // Once accepted, finish persisting even if the HTTP client disconnects.
    let guard = gate.try_lock_owned().map_err(|_| error("busy"))?;
    let reply = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        protocol::create_backup(input)
    })
    .await
    .map_err(|_| error("internal_error"))?
    .map_err(error)?;
    Ok((StatusCode::ACCEPTED, Json(reply)))
}

async fn action(request: Request) -> Result<(StatusCode, Json<Value>), Error> {
    use crate::task_status::Request as Action;
    let input = parse(request).await?;
    let record = tokio::task::spawn_blocking(move || match input {
        Action::Cancel { operation_id } => {
            use crate::deployment::plan::InstallError;
            ops::validate_id(&operation_id).map_err(|_| error("invalid_params"))?;
            ops::cancel(&operation_id).map_err(|e| match e {
                InstallError::Io(e) if e.kind() == io::ErrorKind::NotFound => {
                    error("operation_not_found")
                }
                InstallError::ParameterUsage(_) => (
                    StatusCode::CONFLICT,
                    Json(protocol::failure("not_cancellable")),
                ),
                _ => error("internal_error"),
            })
        }
        Action::Confirm {
            transaction_id,
            language,
        } => crate::i18n::with_language(language, || {
            decide(transaction_id, ops::Kind::NetworkConfirm)
        }),
        Action::Rollback {
            transaction_id,
            language,
        } => crate::i18n::with_language(language, || {
            decide(transaction_id, ops::Kind::NetworkRollback)
        }),
    })
    .await
    .map_err(|_| error("internal_error"))??;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"success":true,"operation_id":record.id})),
    ))
}

fn decide(id: String, kind: ops::Kind) -> Result<Record, Error> {
    use crate::deployment::{plan::InstallError, transaction::Phase};
    use crate::network::takeover;
    ops::validate_id(&id).map_err(|_| error("invalid_params"))?;
    ops::enqueue_network(kind, id.clone(), || {
        let (root, tx) = takeover::current_transaction()?;
        if tx.transaction_id != id || tx.phase != Phase::AwaitingNetworkConfirmation {
            return Err(InstallError::ParameterUsage(
                "not awaiting confirmation".into(),
            ));
        }
        if kind == ops::Kind::NetworkConfirm {
            if !state::window_open(&tx) {
                return Err(InstallError::ParameterUsage(
                    "confirmation window closed".into(),
                ));
            }
        } else {
            takeover::validate_action(&tx, false)?;
        }
        Ok(root.canonical.to_string_lossy().into_owned())
    })
    .map_err(|e| match e {
        ops::NetworkError::Conflict(id) => (
            StatusCode::CONFLICT,
            Json(json!({
                "success": false, "error": {"code":"decision_conflict","operation_id":id}
            })),
        ),
        ops::NetworkError::Other(InstallError::ParameterUsage(_)) => (
            StatusCode::CONFLICT,
            Json(protocol::failure("not_awaiting_confirmation")),
        ),
        ops::NetworkError::Other(_) => error("submission_failed"),
    })
}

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
    changes: AsyncFd<OwnedFd>,
    live: watch::Receiver<Progress>,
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
        let record = load(id).await.map_err(error)?;
        Ok(Self {
            record,
            changes,
            live,
        })
    }

    fn snapshot(&mut self) -> Value {
        let mut body = protocol::status(&self.record);
        body["revision"] = json!(self.record.revision);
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
                    let next = load(self.record.id.clone()).await.map_err(io::Error::other)?;
                    if next.revision != self.record.revision {
                        self.record = next;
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

async fn load(id: String) -> Result<Record, &'static str> {
    tokio::task::spawn_blocking(move || protocol::read_operation(&id))
        .await
        .map_err(|_| "internal_error")?
}

fn reserve(slots: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Error> {
    slots.try_acquire_owned().map_err(|_| error("busy"))
}

async fn snapshot(
    Extension(hub): Extension<Arc<Hub>>,
) -> Result<Json<crate::task_status::Snapshot>, Error> {
    let state = hub
        .refresh()
        .await
        .ok_or_else(|| error("state_unavailable"))?;
    Ok(Json((*state).clone()))
}

async fn global(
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

async fn events(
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
    Ok(Sse::new(updates).keep_alive(KeepAlive::default()))
}

fn router(gate: Gate, hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/state", get(snapshot))
        .route("/events", get(global))
        .route("/backups", post(create))
        .route("/actions", post(action))
        .route("/operations/{id}/events", get(events))
        .layer(DefaultBodyLimit::max(MAX_REQUEST as usize))
        .layer(Extension(hub))
        .layer(Extension(Arc::new(Semaphore::new(MAX_STREAMS))))
        .with_state(gate)
}

// Limit only time blocked on writes. An idle SSE reader may stay connected
// indefinitely, but an abandoned socket must eventually release its permit.
struct TimedIo<T> {
    inner: T,
    blocked: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<T: AsyncRead + Unpin> AsyncRead for TimedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TimedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if result.is_ready() {
            self.blocked = None;
        } else {
            let timer = self
                .blocked
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(IO_TIMEOUT)));
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// Reserve capacity for short requests independently of the SSE limit. Own the HTTP
// connection tasks so shutdown also drops stalled clients and open streams.
async fn serve(stream: UnixStream, app: Router) {
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(IO_TIMEOUT)
        .keep_alive(false)
        .serve_connection(
            TokioIo::new(TimedIo {
                inner: stream,
                blocked: None,
            }),
            TowerToHyperService::new(app),
        )
        .await;
}

pub(crate) async fn start(runtime: Arc<InstallRuntime>) -> io::Result<Option<Server>> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(None);
    }
    let (listener, bound) = bind(&directory(), "events.sock").await?;
    let (stop, mut stopped) = watch::channel(());
    let task = tokio::spawn(async move {
        let gate = Gate::default();
        let hub = Arc::new(Hub::new(Some(runtime)));
        let app = router(gate.clone(), hub.clone());
        let publisher = hub.publish();
        tokio::pin!(publisher);
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stopped.changed() => break,
                _ = &mut publisher => break,
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                stream = listener.accept(), if clients.len() < HTTP_CONNECTIONS => match stream {
                    Ok((stream, _)) if stream.peer_cred().is_ok_and(|cred| cred.uid() == 0) => {
                        clients.spawn(serve(stream, app.clone()));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("lkit daemon: events socket accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        drop(listener);
        drop(bound);
        clients.shutdown().await;
        let _finished = gate.lock().await;
    });
    Ok(Some(Server { stop, task }))
}

#[cfg(test)]
mod tests;
