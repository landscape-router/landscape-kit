//! Local HTTP client shared by the CLI and TUI.
pub(crate) mod config;
mod display;
pub(crate) mod operations;
pub(crate) mod readiness;
use crate::daemon_protocol::{Snapshot, socket_path};
use crate::deployment::plan::InstallError;
use readiness::Problem;
use reqwest::{Client, Response, StatusCode};
use std::io::{IsTerminal, Write};
use std::{process::ExitCode, sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

// Synchronous callers include both terminal workers and threads already running Tokio.
fn blocking<T: Send, E: Copy + Send>(
    future: impl Future<Output = Result<T, E>> + Send,
    unavailable: E,
) -> Result<T, E> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| unavailable)?
                    .block_on(future)
            })
            .map_err(|_| unavailable)?
            .join()
            .map_err(|_| unavailable)?
    })
}

#[derive(Debug)]
pub(crate) enum Request {
    Trial {
        transaction_id: String,
        confirm: bool,
    },
    Cancel {
        operation_id: String,
    },
    Confirm {
        transaction_id: String,
        language: crate::i18n::Language,
    },
    Rollback {
        transaction_id: String,
        language: crate::i18n::Language,
    },
}

const REQUEST: Duration = Duration::from_secs(4);
const LIMIT: usize = 256 * 1024;

#[derive(Debug, clap::Args)]
pub(crate) struct Options {
    #[arg(long, conflicts_with = "json")]
    watch: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Feed {
    Connecting,
    Offline,
    Fault(Problem),
    Live(Arc<Snapshot>),
    Polling(Arc<Snapshot>),
}

impl Feed {
    pub fn snapshot(&self) -> Option<&Snapshot> {
        match self {
            Self::Live(s) | Self::Polling(s) => Some(s),
            _ => None,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Self::Live(_) => crate::tr!("tasks.live"),
            Self::Polling(_) => crate::tr!("tasks.polling"),
            Self::Offline => crate::tr!("tasks.offline"),
            Self::Fault(issue) => issue.label(),
            Self::Connecting => crate::tr!("tasks.connecting"),
        }
    }
}

fn client() -> Result<Client, Feed> {
    build_client(Duration::from_secs(15))
}

fn build_client(read_timeout: Duration) -> Result<Client, Feed> {
    Client::builder()
        .unix_socket(socket_path())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST)
        .read_timeout(read_timeout)
        .build()
        .map_err(|_| Feed::Offline)
}

async fn get(client: &Client, route: &str) -> Result<Response, Feed> {
    let reply = timeout(
        REQUEST,
        client.get(format!("http://localhost/v1/{route}")).send(),
    )
    .await
    .map_err(|_| Feed::Offline)?
    .map_err(|_| Feed::Offline)?;
    match reply.status() {
        StatusCode::OK => Ok(reply),
        _ => Err(Feed::Offline),
    }
}

async fn once(client: &Client) -> Result<Snapshot, Feed> {
    decode(get(client, "state").await?).await
}

// One-shot CLI queries already have a durable record. Bound the entire
// optional lookup, including the response body, without opening an SSE stream.
pub(crate) async fn operation_snapshot<T: serde::de::DeserializeOwned>(id: &str) -> Option<T> {
    crate::daemon_operations::validate_id(id).ok()?;
    timeout(Duration::from_secs(1), async {
        let client = client().ok()?;
        let response = get(&client, &format!("operations/{id}")).await.ok()?;
        decode(response).await.ok()
    })
    .await
    .ok()
    .flatten()
}

async fn decode<T: serde::de::DeserializeOwned>(mut response: Response) -> Result<T, Feed> {
    timeout(REQUEST, async {
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Feed::Offline)? {
            if data.len() + chunk.len() > LIMIT {
                return Err(Feed::Offline);
            }
            data.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&data).map_err(|_| Feed::Offline)
    })
    .await
    .map_err(|_| Feed::Offline)?
}

pub(crate) async fn submit(request: Request) -> Result<String, InstallError> {
    if !socket_path().exists() {
        return Err(InstallError::Preflight(Feed::Offline.label()));
    }
    let client = client().map_err(|mode| InstallError::Preflight(mode.label()))?;
    let unknown = || InstallError::Preflight(crate::tr!("tasks.unknown_receipt"));
    let (id, route, body) = match &request {
        Request::Trial {
            transaction_id: id,
            confirm,
        } => (
            id,
            format!(
                "local/trials/{id}/{}",
                if *confirm { "confirm" } else { "rollback" }
            ),
            serde_json::json!({"language":crate::i18n::current()}),
        ),
        Request::Cancel { operation_id: id } => {
            (id, format!("operations/{id}/cancel"), serde_json::json!({}))
        }
        Request::Confirm {
            transaction_id: id,
            language,
        } => (
            id,
            format!("network/{id}/confirm"),
            serde_json::json!({"language":language}),
        ),
        Request::Rollback {
            transaction_id: id,
            language,
        } => (
            id,
            format!("network/{id}/rollback"),
            serde_json::json!({"language":language}),
        ),
    };
    crate::daemon_operations::validate_id(id)?;
    let value = match operations::write(&client, reqwest::Method::POST, &route, Some(&body)).await?
    {
        Ok(id) => {
            if let Request::Cancel { operation_id } = &request
                && operation_id != &id
            {
                return Err(unknown());
            }
            return Ok(id);
        }
        Err(value) => value,
    };
    let msg = match value["error"]["code"].as_str() {
        Some("decision_conflict") => crate::tr!(
            "tasks.conflict",
            id = value["error"]["operation_id"]
                .as_str()
                .ok_or_else(unknown)?
        ),
        Some("not_awaiting_confirmation") => crate::tr!("tasks.stale_target"),
        Some("not_cancellable") => crate::tr!("tasks.not_cancellable"),
        Some("operation_not_found") => crate::tr!("tasks.not_found"),
        Some("invalid_params") => crate::tr!("tasks.invalid_id"),
        _ => return Err(operations::rejected(value)),
    };
    Err(InstallError::ParameterUsage(msg))
}

// Axum emits a single JSON data line per state event. Chunk boundaries are
// independent of lines, including for multibyte UTF-8. Ignore heartbeat comments.
#[derive(Default)]
struct Decoder(Vec<u8>);
impl Decoder {
    fn push<T: serde::de::DeserializeOwned>(&mut self, chunk: &[u8]) -> Result<Option<T>, Feed> {
        let mut latest = None;
        for part in chunk.split_inclusive(|c| *c == b'\n') {
            if self.0.len() + part.len() > LIMIT {
                return Err(Feed::Offline);
            }
            self.0.extend_from_slice(part);
            if self.0.ends_with(b"\n") {
                if let Some(data) = self.0.strip_prefix(b"data:") {
                    latest = Some(serde_json::from_slice(data).map_err(|_| Feed::Offline)?);
                }
                self.0.clear();
            }
        }
        Ok(latest)
    }
}

async fn stream(client: &Client, tx: &watch::Sender<Feed>, epoch: u64) -> Result<(), Feed> {
    let mut response = get(client, "events").await?;
    let mut decoder = Decoder::default();
    while let Some(chunk) = response.chunk().await.map_err(|_| Feed::Offline)? {
        if let Some(mut state) = decoder.push::<Snapshot>(&chunk)? {
            state.connection_epoch = epoch;
            tx.send_replace(Feed::Live(Arc::new(state)));
        }
    }
    Err(Feed::Offline)
}

fn publish(tx: &watch::Sender<Feed>, value: Feed) {
    tx.send_if_modified(|old| {
        if *old == value {
            false
        } else {
            *old = value;
            true
        }
    });
}

async fn follow(tx: &watch::Sender<Feed>) {
    let client = match client() {
        Ok(c) => c,
        Err(mode) => {
            publish(tx, mode);
            return;
        }
    };
    watch_endpoint(tx, &client).await;
}

async fn watch_endpoint(tx: &watch::Sender<Feed>, client: &Client) {
    let mut epoch = 0;
    let mut backoff = 5u64;
    let mut retry = Instant::now();
    loop {
        // Negotiate on connection and reconnection. Never accept a snapshot
        // from an incompatible endpoint, even when /state still responds.
        if let Err(issue) = readiness::probe(client).await {
            if tx.borrow().snapshot().is_some() {
                epoch += 1;
            }
            publish(tx, Feed::Fault(issue));
            sleep(Duration::from_secs(2)).await;
            retry = Instant::now();
            continue;
        }
        if Instant::now() >= retry {
            let _ = stream(client, tx, epoch).await;
            if matches!(&*tx.borrow(), Feed::Live(_)) {
                epoch += 1;
                publish(tx, Feed::Offline);
                backoff = 5;
                retry = Instant::now() + Duration::from_secs(backoff);
                continue;
            }
            retry = Instant::now()
                + Duration::from_millis(rand::random_range(5000..=backoff * 1000 + 500).min(30000));
            backoff = (backoff * 2).min(30);
        }
        loop {
            let mut state = match once(client).await {
                Ok(state) => state,
                Err(_) => {
                    epoch += 1;
                    publish(tx, Feed::Fault(Problem::unreachable()));
                    sleep(Duration::from_secs(2)).await;
                    retry = Instant::now();
                    break;
                }
            };
            // Polls use independent connections. A replacement daemon can
            // appear between successful requests with no transport error.
            if tx
                .borrow()
                .snapshot()
                .is_some_and(|old| old.daemon_id != state.daemon_id)
            {
                epoch += 1;
                publish(tx, Feed::Offline);
                retry = Instant::now();
                break;
            }
            state.connection_epoch = epoch;
            let seconds = if state.busy() { 1 } else { 3 };
            publish(tx, Feed::Polling(Arc::new(state)));
            tokio::time::sleep_until(retry.min(Instant::now() + Duration::from_secs(seconds)))
                .await;
            if Instant::now() >= retry {
                break;
            }
        }
    }
}

pub(crate) fn subscribe() -> watch::Receiver<Feed> {
    let (tx, rx) = watch::channel(Feed::Connecting);
    tokio::spawn(async move {
        tokio::select! {
            _=tx.closed()=>{},
            _=follow(&tx)=>{},
        }
    });
    rx
}

async fn checked_snapshot() -> Result<Snapshot, Feed> {
    let client = client()?;
    readiness::probe(&client).await.map_err(Feed::Fault)?;
    once(&client)
        .await
        .map_err(|_| Feed::Fault(Problem::unreachable()))
}

pub(crate) async fn service_status() -> Result<String, InstallError> {
    let offline = |mode: Feed| InstallError::Preflight(mode.label());
    let state = checked_snapshot().await.map_err(offline)?;
    describe_service(state.deployment)
}
fn describe_service(
    deployment: crate::daemon_protocol::Deployment,
) -> Result<String, InstallError> {
    if deployment.unavailable {
        return Err(InstallError::Preflight(Feed::Offline.label()));
    }
    if deployment.version.is_none() {
        return Ok(crate::tr!("tasks.absent"));
    }
    match deployment.service_active {
        Some(true) => Ok(crate::tr!("tasks.active")),
        Some(false) => Ok(crate::tr!("tasks.stopped")),
        None => Err(InstallError::Preflight(crate::tr!("tasks.unknown"))),
    }
}

async fn next_view(
    feed: &mut watch::Receiver<Feed>,
    refresh: Option<Instant>,
) -> Option<(Feed, bool)> {
    let changed = if let Some(at) = refresh {
        match tokio::time::timeout_at(at, feed.changed()).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => return None,
            Err(_) => false,
        }
    } else {
        feed.changed().await.ok()?;
        true
    };
    // A disconnect or replacement can arrive between the timeout and the read.
    // Always render the latest value, including coalesced connection changes.
    let view = feed.borrow_and_update();
    Some((view.clone(), changed || view.has_changed()))
}

async fn watch_status(mut feed: watch::Receiver<Feed>) -> ExitCode {
    let mut stdout = std::io::stdout();
    let terminal = stdout.is_terminal() && std::env::var_os("TERM").is_none_or(|t| t != "dumb");
    let mut output = display::WatchOutput::default();
    let mut refresh = None;
    while let Some((view, changed)) = next_view(&mut feed, refresh).await {
        let instant = Instant::now();
        let now = chrono::Utc::now();
        refresh = view.refresh_after(now).map(|delay| instant + delay);
        let size = terminal
            .then(crossterm::terminal::size)
            .and_then(Result::ok);
        let frame = output.render(&view, changed, now, size);
        if stdout
            .write_all(frame.as_bytes())
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return ExitCode::FAILURE;
        }
        if view.snapshot().is_none() {
            eprintln!("{}", view.label());
        }
    }
    ExitCode::FAILURE
}

pub(crate) async fn run(args: Options) -> ExitCode {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!(
            "{}",
            crate::tr!(crate::keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED)
        );
        return ExitCode::FAILURE;
    }
    if args.watch {
        return watch_status(subscribe()).await;
    }
    match checked_snapshot().await {
        Ok(state) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string(&state).expect("serializable snapshot")
                );
            } else {
                println!("{}\n{}", crate::tr!("tasks.connected"), state.report());
            }
            ExitCode::SUCCESS
        }
        Err(mode) => {
            eprintln!("{}", mode.label());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_protocol::{Action, Decision, Pending};
    use crate::deployment::transaction::Phase;
    use chrono::{DateTime, TimeDelta, Utc};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn service_status_distinguishes_stopped_unknown_and_unavailable() {
        let mut d = crate::daemon_protocol::Deployment::default();
        assert_eq!(
            describe_service(d.clone()).unwrap(),
            crate::tr!("tasks.absent")
        );
        d.version = Some("1.2.3".into());
        assert!(describe_service(d.clone()).is_err());
        for (flag, label) in [(true, "tasks.active"), (false, "tasks.stopped")] {
            d.service_active = Some(flag);
            assert_eq!(describe_service(d.clone()).unwrap(), crate::tr!(label));
        }
        d.unavailable = true;
        assert!(describe_service(d).is_err());
    }

    fn sample(daemon: &str, seq: u64) -> Snapshot {
        Snapshot {
            daemon_id: daemon.into(),
            seq,
            ..Default::default()
        }
    }

    fn decision(kind: Decision, deadline: DateTime<Utc>) -> Snapshot {
        let (phase, id) = match kind {
            Decision::Network => (Phase::AwaitingNetworkConfirmation, "network-tx"),
            Decision::Trial => (Phase::AwaitingTrialConfirmation, "trial-tx"),
        };
        Snapshot {
            pending_confirmation: Some(Pending {
                kind,
                transaction_id: id.into(),
                operation_id: None,
                phase,
                deadline,
                management_address: None,
                restore: false,
                target_version: None,
                available_actions: vec![Action::Confirm, Action::Rollback],
            }),
            ..sample(id, 1)
        }
    }

    #[test]
    fn decision_countdown_keeps_the_last_fraction_and_expires_without_a_snapshot() {
        let end = Utc::now();
        for (kind, command, label) in [
            (Decision::Network, "network", "tasks.pending"),
            (Decision::Trial, "custom", "tasks.trial"),
        ] {
            let state = Arc::new(decision(kind, end));
            let id = &state.pending_confirmation.as_ref().unwrap().transaction_id;
            let view = Feed::Live(state.clone());
            let mut output = display::WatchOutput::default();
            let now = end - TimeDelta::milliseconds(1250);
            assert_eq!(view.refresh_after(now), Some(Duration::from_millis(250)));
            let first = output.render(&view, true, now, None);
            assert!(first.contains(&format!("{} · 00:02", crate::tr!(label))));
            assert!(first.contains(&format!("lkit {command} confirm --transaction {id}")));
            assert!(!first.contains('\x1b'));

            let second = end - TimeDelta::seconds(1);
            assert_eq!(view.refresh_after(second), Some(Duration::from_secs(1)));
            let last = end - TimeDelta::nanoseconds(1);
            assert_eq!(view.refresh_after(last), Some(Duration::from_nanos(1)));
            assert_eq!(
                output.render(&view, false, last, None),
                format!("{} · 00:01  {id}\n", crate::tr!(label))
            );
            let report = output.render(&view, true, last, None);
            assert!(report.contains(" confirm --transaction"));
            assert!(report.contains(" rollback --transaction"));
            assert_eq!(view.refresh_after(end), None);
            assert_eq!(
                output.render(&view, false, end, None),
                format!("{}  {id}\n", crate::tr!("tasks.expired"))
            );
            let expired = output.render(&view, true, end, None);
            assert!(!expired.contains("--transaction"));
        }
    }

    #[test]
    fn terminal_ticks_replace_only_the_clock_then_clear_wrapped_actions() {
        let end = Utc::now();
        let view = Feed::Polling(Arc::new(decision(Decision::Trial, end)));
        let mut output = display::WatchOutput::default();
        let size = Some((40, 24));
        let first = output.render(&view, true, end - TimeDelta::seconds(2), size);
        assert!(first.contains("lkit custom confirm --transaction trial-tx"));
        let tick = output.render(&view, false, end - TimeDelta::seconds(1), size);
        assert!(tick.starts_with("\x1b[1F"));
        assert!(tick.ends_with("00:01\n"));
        assert!(!tick.contains("lkit"));
        let expired = output.render(&view, false, end, size);
        assert!(expired.starts_with("\x1b[5F\x1b[J"));
        assert!(expired.contains(&crate::tr!("tasks.expired")));
        assert!(!expired.contains("--transaction"));
    }

    #[tokio::test(start_paused = true)]
    async fn countdown_wakes_locally_and_yields_to_disconnect_or_replacement() {
        let now = Utc::now();
        let end = now + TimeDelta::seconds(5);
        let old = Feed::Live(Arc::new(decision(Decision::Network, end)));
        let (tx, mut rx) = watch::channel(old.clone());
        let at = Instant::now() + old.refresh_after(now).unwrap();
        assert_eq!(
            next_view(&mut rx, Some(at)).await,
            Some((old.clone(), false))
        );
        assert!(Instant::now() >= at);

        let size = Some((100, 24));
        let mut output = display::WatchOutput::default();
        let first = output.render(&old, true, now, size);
        assert!(first.contains("lkit network confirm --transaction network-tx"));
        tx.send_replace(Feed::Offline);
        let (offline, changed) = next_view(&mut rx, Some(at)).await.unwrap();
        assert!(changed);
        assert_eq!(offline.refresh_after(now), None);
        assert_eq!(output.render(&offline, changed, now, size), "\x1b[3F\x1b[J");
        assert!(
            timeout(Duration::from_secs(10), next_view(&mut rx, None))
                .await
                .is_err()
        );

        tx.send_replace(old);
        tx.send_replace(Feed::Offline);
        tx.send_replace(Feed::Polling(Arc::new(decision(Decision::Trial, end))));
        let (new, changed) = next_view(&mut rx, Some(at)).await.unwrap();
        assert!(changed);
        let report = output.render(&new, changed, now, size);
        assert!(report.contains("lkit custom confirm --transaction trial-tx"));
        assert!(!report.contains("network-tx"));
        drop(tx);
        assert!(next_view(&mut rx, Some(at)).await.is_none());
    }

    #[test]
    fn only_waiting_decisions_schedule_ticks() {
        let now = Utc::now();
        let idle = Feed::Live(Arc::new(sample("idle", 1)));
        assert_eq!(idle.refresh_after(now), None);
        assert_eq!(Feed::Fault(Problem::Incompatible).refresh_after(now), None);
        let mut state = decision(Decision::Network, now + TimeDelta::seconds(10));
        state
            .pending_confirmation
            .as_mut()
            .unwrap()
            .available_actions
            .clear();
        let view = Feed::Live(Arc::new(state.clone()));
        assert_eq!(view.refresh_after(now), Some(Duration::from_secs(1)));
        assert!(!state.report().contains("--transaction"));
        for phase in [Phase::RollingBack, Phase::Finalizing] {
            state.pending_confirmation.as_mut().unwrap().phase = phase;
            let view = Feed::Live(Arc::new(state.clone()));
            assert_eq!(view.refresh_after(now), None);
            assert!(!state.report().contains(&crate::tr!("tasks.expired")));
        }
    }

    #[test]
    fn split_utf8_heartbeats_and_coalesced_snapshots() {
        let body = serde_json::to_string(&sample("实例", 1)).unwrap();
        let mut decoder = Decoder::default();
        let mut state = None;
        for byte in format!(": heartbeat\n\nevent: state\ndata: {body}\n\n").bytes() {
            if let Some(frame) = decoder.push::<Snapshot>(&[byte]).unwrap() {
                state = Some(frame);
            }
        }
        assert_eq!(state.unwrap(), sample("实例", 1));
        let next = serde_json::to_string(&sample("实例", 2)).unwrap();
        assert_eq!(
            decoder
                .push::<Snapshot>(format!("data: {body}\n\ndata: {next}\n\n").as_bytes())
                .unwrap()
                .unwrap(),
            sample("实例", 2)
        );
        assert!(decoder.push::<Snapshot>(&vec![b'x'; LIMIT + 1]).is_err());
    }

    #[tokio::test]
    async fn polling_rechecks_a_replacement_before_exposing_its_actions() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::builder()
            .no_proxy()
            .resolve("localhost", listener.local_addr().unwrap())
            .build()
            .unwrap();
        let (tx, mut rx) = watch::channel(Feed::Polling(Arc::new(sample("old", 42))));
        let follow = tokio::spawn(async move { watch_endpoint(&tx, &client).await });
        let compatible = r#"{"protocol_version":1,"capabilities":["state","events","operations"]}"#;
        let incompatible = compatible.replace(":1", ":2");
        let unexpected = serde_json::to_string(&sample("unsupported", 1)).unwrap();
        let exercise = async {
            for (path, code, body) in [
                ("info", 200, compatible),
                ("events", 503, ""),
                ("state", 200, &unexpected),
                ("info", 200, &incompatible),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 2048];
                let n = socket.read(&mut bytes).await.unwrap();
                assert!(bytes[..n].starts_with(format!("GET /v1/{path} ").as_bytes()));
                if body == incompatible {
                    assert_eq!(*rx.borrow_and_update(), Feed::Offline);
                }
                socket.write_all(format!("HTTP/1.1 {code} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            rx.changed().await.unwrap();
            assert_eq!(*rx.borrow(), Feed::Fault(Problem::Incompatible));
        };
        timeout(Duration::from_secs(5), exercise).await.unwrap();
        follow.abort();
    }

    #[tokio::test]
    async fn subscription_full_polls_then_accepts_new_instance_first_frame() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::builder()
            .no_proxy()
            .resolve("localhost", listener.local_addr().unwrap())
            .build()
            .unwrap();
        let (tx, mut rx) = watch::channel(Feed::Connecting);
        let follow = tokio::spawn(async move { watch_endpoint(&tx, &client).await });
        let exercise = async {
            let mut count = 0;
            let mut incompatible = true;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0u8; 2048];
                let n = socket.read(&mut bytes).await.unwrap();
                let request = std::str::from_utf8(&bytes[..n]).unwrap();
                if incompatible {
                    assert!(request.starts_with("GET /v1/info "));
                    socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    rx.changed().await.unwrap();
                    assert_eq!(*rx.borrow_and_update(), Feed::Fault(Problem::Incompatible));
                    incompatible = false;
                    continue;
                }
                if request.starts_with("GET /v1/info ") {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"protocol_version\":1,\"capabilities\":[\"state\",\"events\",\"operations\"]}").await.unwrap();
                    continue;
                }
                if request.starts_with("GET /v1/events ") {
                    if count == 0 {
                        socket.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                        continue;
                    }
                    let body = serde_json::to_string(&sample("new", 1)).unwrap();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {body}\n\n").as_bytes()).await.unwrap();
                    rx.changed().await.unwrap();
                    assert_eq!(
                        *rx.borrow_and_update(),
                        Feed::Live(Arc::new(sample("new", 1)))
                    );
                    drop(socket);
                    // Do not offer the old actions while the first poll is outstanding.
                    rx.changed().await.unwrap();
                    assert_eq!(*rx.borrow_and_update(), Feed::Offline);
                    // A fast poll can replace Offline before the UI wakes up.
                    // Even an identical snapshot must carry a new local epoch.
                    continue;
                }
                assert!(request.starts_with("GET /v1/state "));
                let reconnect = matches!(&*rx.borrow(), Feed::Offline);
                let state = if reconnect {
                    sample("new", 1)
                } else {
                    sample("old", 9)
                };
                let body = serde_json::to_string(&state).unwrap();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                if reconnect {
                    rx.changed().await.unwrap();
                    let mut expected = state;
                    expected.connection_epoch = 1;
                    assert_eq!(*rx.borrow(), Feed::Polling(Arc::new(expected)));
                    break;
                }
                if count == 0 {
                    rx.changed().await.unwrap();
                    assert_eq!(
                        *rx.borrow_and_update(),
                        Feed::Polling(Arc::new(sample("old", 9)))
                    );
                }
                count += 1;
            }
        };
        timeout(Duration::from_secs(15), exercise).await.unwrap();
        follow.abort();
    }

    #[test]
    fn explicit_daemon_rejections_do_not_report_unknown_receipt() {
        let unknown = crate::tr!("tasks.unknown_receipt");
        for code in [
            "busy",
            "daemon_changed",
            "not_found",
            "method_not_allowed",
            "invalid_request",
            "timeout",
        ] {
            let err = operations::rejected(serde_json::json!({"error": {"code": code}}));
            assert!(
                !err.to_string().contains(&unknown),
                "explicit rejection {code} must not report unknown_receipt: {err}"
            );
        }
        let uncertain =
            operations::rejected(serde_json::json!({"error": {"code": "internal_error"}}));
        assert!(uncertain.to_string().contains(&unknown), "{uncertain}");

        for reply in [
            serde_json::json!({"error": {"code": "internal_error"}}),
            serde_json::json!({"error": {}}),
        ] {
            let err = operations::read_rejected(reply);
            assert!(
                !err.to_string().contains(&unknown),
                "read-only GET must not report unknown_receipt: {err}"
            );
        }
    }

    #[test]
    fn config_client_classifies_http_errors_by_section() {
        use reqwest::StatusCode;
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::PAYLOAD_TOO_LARGE,
        ] {
            assert_eq!(
                config::classify_status("proxy", status),
                Err("invalid_proxy")
            );
            assert_eq!(
                config::classify_status("flare", status),
                Err("invalid_flare")
            );
            assert_eq!(
                config::classify_status("flare/psk", status),
                Err("invalid_flare")
            );
            assert_eq!(
                config::classify_status("frontend", status),
                Err("invalid_frontend")
            );
            assert_eq!(
                config::classify_status("sources", status),
                Err("invalid_repository")
            );
            assert_eq!(
                config::classify_status("ui", status),
                Err("daemon_unavailable")
            );
        }
        assert_eq!(
            config::classify_status("ui", StatusCode::CONFLICT),
            Err("config_changed")
        );
        assert_eq!(
            config::classify_status("ui", StatusCode::INTERNAL_SERVER_ERROR),
            Err("config_unavailable")
        );
        assert_eq!(config::classify_status("ui", StatusCode::OK), Ok(()));
    }
}
