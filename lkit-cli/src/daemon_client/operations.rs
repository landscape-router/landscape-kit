//! A mutation is sent once. After its receipt only the operation ID is retried.
use super::*;
use crate::daemon_operations::{self as ops, Status, local};
use crate::daemon_protocol::Progress;
use reqwest::Method;
use serde_json::{Value, json};

fn offline(_: Feed) -> InstallError {
    InstallError::Preflight(Feed::Offline.label())
}

fn unknown() -> InstallError {
    InstallError::Preflight(crate::tr!("tasks.unknown_receipt"))
}

pub(super) fn rejected(reply: Value) -> InstallError {
    match reply["error"]["code"].as_str() {
        Some("not_installed") => InstallError::ParameterUsage(crate::tr!("tasks.absent")),
        Some("transaction_pending") => {
            InstallError::BlockedByTransaction(crate::tr!("tasks.transaction_pending"))
        }
        Some("quota_exceeded") => InstallError::QueueQuotaExceeded,
        Some("archive_changed") => InstallError::ArchiveChanged,
        Some("corrupted_state") => {
            InstallError::CorruptedInstallState(crate::tr!("tasks.check_state"))
        }
        Some("corrupted_transaction") => {
            InstallError::CorruptedTransactionRecord(crate::tr!("tasks.check_state"))
        }
        Some("plan_changed") => InstallError::Preflight(crate::tr!("tasks.plan_changed")),
        Some("backend_unavailable") => {
            InstallError::Preflight(crate::tr!("tasks.backend_unavailable"))
        }
        Some("backup_unavailable") => {
            InstallError::Preflight(crate::tr!("tasks.backup_unavailable"))
        }
        Some("installation_unavailable") => {
            InstallError::Preflight(crate::tr!("tasks.installation_unavailable"))
        }
        Some("daemon_changed") => InstallError::Preflight(crate::tr!("tasks.upgrade_daemon")),
        Some("submission_rejected") => InstallError::Preflight(crate::tr!("tasks.rejected")),
        Some("invalid_params" | "invalid_request") => {
            InstallError::ParameterUsage(crate::tr!("tasks.invalid_params"))
        }
        Some("busy") => InstallError::Preflight(crate::tr!("tasks.busy")),
        Some("not_found" | "method_not_allowed") => {
            InstallError::Preflight(crate::tr!("tasks.upgrade_daemon"))
        }
        Some("submission_failed" | "internal_error") | None => unknown(),
        Some(code) => InstallError::Preflight(format!("lkit daemon: {code}")),
    }
}

// Keep application rejections separate from transport failures: only a
// confirmed rejection (e.g. drift) can lead to a second, approved request.
pub(super) async fn write<T: serde::Serialize>(
    client: &Client,
    method: Method,
    route: &str,
    body: Option<&T>,
) -> Result<Result<String, Value>, InstallError> {
    let mut request = client
        .request(method, format!("http://localhost/v1/{route}"))
        .header(
            reqwest::header::ACCEPT_LANGUAGE,
            crate::i18n::current().code(),
        );
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(body).map_err(InstallError::StateWrite)?);
    }
    let response = request.send().await.map_err(|e| {
        if e.is_connect() {
            offline(Feed::Offline)
        } else {
            unknown()
        }
    })?;
    let status = response.status();
    let value: Value = decode(response).await.map_err(|_| unknown())?;
    if status != StatusCode::ACCEPTED {
        if value["error"]["code"].is_string() {
            return Ok(Err(value));
        }
        return Err(unknown());
    }
    let id = value["operation_id"].as_str().ok_or_else(unknown)?;
    ops::validate_id(id).map_err(|_| unknown())?;
    Ok(Ok(id.to_owned()))
}

fn work_client() -> Result<Client, InstallError> {
    // Archive staging and verification can take longer than an SSE heartbeat.
    build_client(Duration::from_secs(300)).map_err(offline)
}

pub(crate) async fn enqueue(submission: &local::Submission) -> Result<String, InstallError> {
    write(
        &work_client()?,
        Method::POST,
        "local/operations",
        Some(submission),
    )
    .await?
    .map_err(rejected)
}

// Only a missing or abandoned socket allows offline inspection. Never bypass
// a live daemon's rejection, permissions error or response validation.
pub(super) fn unavailable_socket(mut err: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        {
            return true;
        }
        let Some(next) = err.source() else {
            return false;
        };
        err = next;
    }
}

fn backup_offline() -> InstallError {
    InstallError::Preflight(crate::tr!("tasks.control_unavailable"))
}

pub(super) fn read_rejected(reply: Value) -> InstallError {
    match reply["error"]["code"].as_str() {
        Some("submission_failed" | "internal_error") | None => backup_offline(),
        _ => rejected(reply),
    }
}

async fn backup_get(route: &str) -> Result<Response, InstallError> {
    let response = work_client()?
        .get(format!("http://localhost/v1/{route}"))
        .send()
        .await
        .map_err(|_| backup_offline())?;
    if response.status() != StatusCode::OK {
        return Err(read_rejected(
            decode(response).await.map_err(|_| backup_offline())?,
        ));
    }
    Ok(response)
}

async fn backup_data(route: &str, limit: usize) -> Result<Vec<u8>, InstallError> {
    let mut response = backup_get(route).await?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| backup_offline())? {
        if data.len() + chunk.len() > limit {
            return Err(InstallError::Preflight("backup response too large".into()));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(crate) async fn backups(full: bool) -> Result<Vec<local::BackupRow>, InstallError> {
    let mode = if full { "full" } else { "metadata" };
    let data = backup_data(&format!("local/backups/{mode}"), 64 * 1024 * 1024).await?;
    decode_catalog(&data)
}

async fn backup_detail<T: serde::de::DeserializeOwned>(
    id: &str,
    mode: &str,
) -> Result<T, InstallError> {
    let data = backup_data(&format!("local/backups/{id}/{mode}"), 2 * 1024 * 1024).await?;
    serde_json::from_slice(&data).map_err(|_| backup_offline())
}

pub(crate) async fn inspect_backup(
    id: &str,
    full: bool,
) -> Result<crate::backup::lkb::Inspection, InstallError> {
    let detail: crate::backup::lkb::Inspection =
        backup_detail(id, if full { "verify" } else { "show" }).await?;
    if detail.metadata.backup_id != id {
        return Err(InstallError::InvalidBackup("backup ID mismatch".into()));
    }
    Ok(detail)
}

pub(crate) async fn review_backup(
    id: &str,
) -> Result<crate::commands::backup::inspect::Review, InstallError> {
    use crate::commands::backup::inspect::ReviewTarget;
    let review: crate::commands::backup::inspect::Review = backup_detail(id, "review").await?;
    let expected_source =
        crate::deployment::layout::territory_backups_dir().join(format!("{id}.lkb"));
    if review.metadata.backup_id != id
        || review
            .confirmation
            .as_ref()
            .is_ok_and(|target| match target {
                ReviewTarget::Restore(confirmation) => {
                    let request = &confirmation.request;
                    request.backup_id != id
                        || request.target_version != review.metadata.landscape_version
                        || request.source != expected_source
                }
                ReviewTarget::Bootstrap(request) => {
                    request.version != review.metadata.landscape_version
                        || request.source != expected_source
                        || !lkit_repository::is_valid_sha256(&request.sha256)
                        || request.network.validate_bootstrap().is_err()
                }
            })
    {
        return Err(InstallError::InvalidBackup("backup review mismatch".into()));
    }
    Ok(review)
}

pub(crate) async fn download_backup(id: &str) -> Result<Response, InstallError> {
    backup_get(&format!("backups/{id}/download")).await
}

fn decode_catalog(data: &[u8]) -> Result<Vec<local::BackupRow>, InstallError> {
    let rows: Vec<local::BackupRow> = serde_json::from_slice(data).map_err(|_| backup_offline())?;
    for row in &rows {
        if row.name.contains('/')
            || !row.name.ends_with(".lkb")
            || row.metadata.as_ref().is_some_and(|m| {
                !crate::backup::lkb::backup_id_format_ok(&m.backup_id)
                    || row.name != format!("{}.lkb", m.backup_id)
            })
        {
            return Err(InstallError::InvalidBackup(
                "invalid backup list entry".into(),
            ));
        }
    }
    Ok(rows)
}

pub(crate) async fn create(remark: &str) -> Result<String, InstallError> {
    write(
        &client().map_err(offline)?,
        Method::POST,
        "backups",
        Some(&json!({"remark":remark})),
    )
    .await?
    .map_err(rejected)
}

pub(crate) async fn delete(id: &str) -> Result<String, InstallError> {
    if !crate::backup::lkb::backup_id_format_ok(id) {
        return Err(InstallError::ParameterUsage("invalid backup ID".into()));
    }
    write::<Value>(
        &client().map_err(offline)?,
        Method::DELETE,
        &format!("backups/{id}"),
        None,
    )
    .await?
    .map_err(rejected)
}

fn approve_drift(
    warning: &str,
    token: &str,
    confirm: impl FnOnce(&str) -> Result<bool, InstallError>,
) -> Result<(), InstallError> {
    let guidance = || {
        InstallError::ParameterUsage(format!(
            "{warning}\nlkit service restart --confirm-drift {token}"
        ))
    };
    if crate::interaction::interactive::is_non_interactive() {
        return Err(guidance());
    }
    match confirm(&format!("{warning} {}", crate::tr!("tasks.approve"))) {
        Ok(true) => Ok(()),
        Ok(false) => Err(InstallError::UserRefused(warning.into())),
        Err(InstallError::NonInteractive(_)) => Err(guidance()),
        Err(e) => Err(e),
    }
}

pub(crate) async fn restart(confirmation: Option<&str>) -> Result<String, InstallError> {
    let client = work_client()?;
    let mut body = json!({});
    if let Some(token) = confirmation {
        body["confirm_drift"] = json!(token);
    }
    match write(&client, Method::POST, "service/restart", Some(&body)).await? {
        Ok(id) => Ok(id),
        Err(reply)
            if confirmation.is_none() && reply["error"]["code"] == "confirmation_required" =>
        {
            let digest = |key: &str| {
                reply["error"][key]
                    .as_str()
                    .filter(|s| lkit_repository::is_valid_sha256(s))
                    .ok_or_else(unknown)
            };
            let token = digest("confirmation_id")?;
            let warning = crate::tr!("tasks.drift", sha = digest("sha256")?);
            approve_drift(&warning, token, crate::interaction::interactive::confirm)?;
            write(
                &client,
                Method::POST,
                "service/restart",
                Some(&json!({"confirm_drift":token})),
            )
            .await?
            .map_err(rejected)
        }
        Err(reply) => Err(rejected(reply)),
    }
}

#[derive(serde::Deserialize, Clone, PartialEq, Debug)]
pub(crate) struct Update {
    operation_id: String,
    kind: String,
    backup_id: Option<String>,
    pub revision: u64,
    pub status: Status,
    exit_code: Option<u8>,
    #[serde(default)]
    pub downloaded_bytes: Option<u64>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    pub progress: Option<Progress>,
}

async fn listen(
    client: &Client,
    id: &str,
    tx: &watch::Sender<Option<Update>>,
    unavailable: &mut Option<Instant>,
) -> Result<(), Feed> {
    let mut response = get(client, &format!("operations/{id}/events")).await?;
    let mut decoder = Decoder::default();
    while let Some(chunk) = response.chunk().await.map_err(|_| Feed::Offline)? {
        if let Some(update) = decoder.push::<Update>(&chunk)? {
            if update.operation_id != id {
                return Err(Feed::Offline);
            }
            *unavailable = None;
            let done = update.status.terminal();
            tx.send_replace(Some(update));
            if done {
                return Ok(());
            }
        }
    }
    Err(Feed::Offline)
}

async fn follow_one(client: &Client, id: &str, tx: &watch::Sender<Option<Update>>) {
    let route = format!("operations/{id}");
    let mut unavailable = None;
    while listen(client, id, tx, &mut unavailable).await.is_err() {
        // Fetch immediately after disconnect. Retain only the latest snapshot
        // even when archive events arrive faster than the screen can redraw.
        for _ in 0..5 {
            let result = async { decode::<Update>(get(client, &route).await?).await }.await;
            match result {
                Ok(update) if update.operation_id == id => {
                    unavailable = None;
                    let done = update.status.terminal();
                    tx.send_replace(Some(update));
                    if done {
                        return;
                    }
                }
                _ => {
                    let since = unavailable.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(30) {
                        return;
                    }
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
}

pub(crate) fn track(id: &str) -> Result<watch::Receiver<Option<Update>>, InstallError> {
    ops::validate_id(id)?;
    let client = client().map_err(offline)?;
    let id = id.to_owned();
    let (tx, rx) = watch::channel(None);
    tokio::spawn(async move {
        tokio::select! {
            _ = tx.closed() => {},
            _ = follow_one(&client, &id, &tx) => {},
        }
    });
    Ok(rx)
}

fn disconnected(id: &str) -> InstallError {
    InstallError::Preflight(crate::tr!("tasks.disconnected", id = id))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    Updated,
    /// A nonterminal receipt is displayable, but can no longer be followed.
    Detached,
}

// Private messages, transaction context and exit details stay on the host.
// Read them on durable changes and once more when observation ends.
pub(crate) async fn refresh(
    rx: &mut watch::Receiver<Option<Update>>,
    record: &mut ops::Record,
) -> Result<Refresh, InstallError> {
    // changed() can deliver one unread snapshot after the sender has gone.
    if rx.changed().await.is_err() || rx.has_changed().is_err() {
        let latest = ops::read(&record.id).map_err(|_| disconnected(&record.id))?;
        if latest.kind != record.kind || ops::observed_outcome(&latest).is_none() {
            return Err(disconnected(&record.id));
        }
        *record = latest;
        return Ok(if record.status.terminal() {
            Refresh::Updated
        } else {
            Refresh::Detached
        });
    }
    let update = rx.borrow_and_update();
    let Some(update) = &*update else {
        return Ok(Refresh::Updated);
    };
    if update.revision > record.revision || update.status != record.status {
        *record = ops::read(&record.id)?;
    }
    if record.status == Status::Running
        && record.stage == ops::Stage::Downloading
        && update.revision == record.revision
        && let Some(done) = update.downloaded_bytes
    {
        record.downloaded_bytes = done;
        record.total_bytes = update.total_bytes;
    }
    Ok(Refresh::Updated)
}

pub(crate) async fn maintenance(
    id: &str,
    expected: &str,
    progress: impl FnMut(crate::backup::lkb::BackupProgress),
) -> Result<Option<String>, InstallError> {
    wait_for_maintenance(id, expected, track(id)?, progress).await
}

async fn wait_for_maintenance(
    id: &str,
    expected: &str,
    mut updates: watch::Receiver<Option<Update>>,
    mut progress: impl FnMut(crate::backup::lkb::BackupProgress),
) -> Result<Option<String>, InstallError> {
    use crate::backup::lkb::BackupProgress;
    while updates.changed().await.is_ok() {
        let Some(update) = updates.borrow_and_update().clone() else {
            continue;
        };
        if update.kind != expected {
            return Err(unknown());
        }
        if update.status.terminal() {
            // Private diagnostic text is intentionally absent from public events.
            return maintenance_result(
                id,
                update.status,
                update.exit_code,
                update.backup_id,
                || ops::read(id).ok().and_then(|record| record.message),
            );
        }
        if let Some(p) = update.progress {
            match p.phase.as_str() {
                "exporting" => progress(BackupProgress::Exporting),
                "archiving" => progress(BackupProgress::Archiving {
                    done: p.done.unwrap_or_default(),
                    total: p.total.unwrap_or_default(),
                    current: String::new(),
                }),
                "finalizing" => progress(BackupProgress::Finalizing),
                _ => {}
            }
        }
    }
    // The worker may have committed just before the socket closed. Never
    // replay a mutation or infer success from a partially written result.
    final_maintenance_result(id, expected)
}

fn final_maintenance_result(id: &str, expected: &str) -> Result<Option<String>, InstallError> {
    let record = ops::read(id).map_err(|_| disconnected(id))?;
    if record.public_kind() != expected {
        return Err(unknown());
    }
    let backup_id = record.public_backup_id().map(str::to_owned);
    maintenance_result(id, record.status, record.exit_code, backup_id, || {
        record.message
    })
}

fn maintenance_result(
    id: &str,
    status: Status,
    exit_code: Option<u8>,
    backup_id: Option<String>,
    message: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, InstallError> {
    match status {
        Status::Succeeded => Ok(backup_id),
        Status::Cancelled => Err(InstallError::OperationCancelled(id.to_owned())),
        Status::Failed | Status::Interrupted => {
            let message = message().unwrap_or_else(|| format!("{status:?}"));
            let message = format!("{id}: {message}");
            if exit_code == Some(6) {
                Err(InstallError::RecoveryRequired(message))
            } else {
                Err(InstallError::Preflight(message))
            }
        }
        _ => Err(disconnected(id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn live_maintenance_reports_cancellation_without_a_local_receipt() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let id = uuid::Uuid::now_v7().to_string();
        let updates = |kind: &str, status: Status, exit_code| {
            let (tx, rx) = watch::channel(None);
            tx.send_replace(Some(Update {
                operation_id: id.clone(),
                kind: kind.into(),
                backup_id: None,
                revision: 2,
                status,
                exit_code,
                downloaded_bytes: None,
                total_bytes: None,
                progress: None,
            }));
            rx
        };
        for kind in ["backup_create", "backup_delete", "service_restart"] {
            let rx = updates(kind, Status::Cancelled, None);
            let error = wait_for_maintenance(&id, kind, rx, |_| panic!())
                .await
                .unwrap_err();
            assert_eq!(error.management_exit_code(), 130);
            assert!(error.to_string().contains(&id));
            let rx = updates(kind, Status::Failed, Some(6));
            let error = wait_for_maintenance(&id, kind, rx, |_| panic!())
                .await
                .unwrap_err();
            assert_eq!(error.management_exit_code(), 6);
        }
        let rx = updates("backup_create", Status::Cancelled, None);
        let mismatch = wait_for_maintenance(&id, "backup_delete", rx, |_| panic!())
            .await
            .unwrap_err();
        assert_eq!(mismatch.to_string(), unknown().to_string());
        for status in [Status::Failed, Status::Interrupted] {
            let rx = updates("backup_create", status, None);
            let error = wait_for_maintenance(&id, "backup_create", rx, |_| panic!())
                .await
                .unwrap_err();
            assert_eq!(error.management_exit_code(), 1);
            assert!(error.to_string().contains(&format!("{id}: {status:?}")));
        }
    }

    #[test]
    fn disconnected_maintenance_only_accepts_a_matching_final_receipt() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let id = uuid::Uuid::now_v7().to_string();
        let backup = "20260101-000000-1234abcd";
        std::fs::create_dir_all(ops::directory()).unwrap();
        let path = ops::directory().join(format!("{id}.json"));
        let write = |status: &str, exit_code: Option<u8>| {
            let record = json!({
                "id": id, "schema_version": 13, "kind": "maintenance", "status": status,
                "install_root": work.0, "message": "worker diagnostic", "exit_code": exit_code,
                "maintenance": {
                    "state_identity": "a".repeat(64), "action": {"kind":"create","remark":""},
                    "created_backup_id": (status != "cancelled").then_some(backup)
                }
            });
            std::fs::write(&path, record.to_string()).unwrap();
        };
        let result = || final_maintenance_result(&id, "backup_create");
        assert!(result().is_err());
        write("running", None);
        assert!(result().unwrap_err().to_string().contains(&id));
        for status in ["failed", "interrupted"] {
            write(status, None);
            let error = result().unwrap_err();
            assert_eq!(error.management_exit_code(), 1);
            assert!(error.to_string().contains("worker diagnostic"));
        }
        write("failed", Some(6));
        assert_eq!(result().unwrap_err().management_exit_code(), 6);
        write("cancelled", None);
        let error = result().unwrap_err();
        assert_eq!(error.management_exit_code(), 130);
        assert!(error.to_string().contains(&id));
        let mismatch = final_maintenance_result(&id, "backup_delete").unwrap_err();
        assert_eq!(mismatch.to_string(), unknown().to_string());
        write("succeeded", None);
        assert!(final_maintenance_result(&id, "backup_delete").is_err());
        assert_eq!(result().unwrap().as_deref(), Some(backup));
    }

    async fn endpoint() -> (Client, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::builder()
            .no_proxy()
            .resolve("localhost", listener.local_addr().unwrap())
            .build()
            .unwrap();
        (client, listener)
    }

    async fn respond(listener: &TcpListener, expected: &str, response: &str) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        let mut n = 0;
        while !buffer[..n].windows(4).any(|s| s == b"\r\n\r\n") {
            let read = socket.read(&mut buffer[n..]).await.unwrap();
            assert_ne!(read, 0);
            n += read;
        }
        let request = std::str::from_utf8(&buffer[..n]).unwrap();
        assert!(request.starts_with(expected), "{request}");
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn stream_disconnect_and_busy_fall_back_to_same_id_only() {
        for busy in [true, false] {
            let (client, listener) = endpoint().await;
            let id = uuid::Uuid::now_v7().to_string();
            let (tx, rx) = watch::channel(None);
            let server = async {
                let first = if busy {
                    "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".to_owned()
                } else {
                    let frame = json!({"operation_id":id, "kind":"backup_create","revision":2, "status":"running","progress":{"phase":"archiving","done":3,"total":4}});
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {frame}\n\n"
                    )
                };
                respond(
                    &listener,
                    &format!("GET /v1/operations/{id}/events "),
                    &first,
                )
                .await;
                let result = json!({"operation_id":id,"kind":"backup_create","revision":3,"status":"succeeded"});
                respond(
                    &listener,
                    &format!("GET /v1/operations/{id} "),
                    &format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{result}"),
                )
                .await;
            };
            timeout(REQUEST, async {
                tokio::join!(server, follow_one(&client, &id, &tx));
            })
            .await
            .unwrap();
            assert_eq!(rx.borrow().as_ref().unwrap().status, Status::Succeeded);
        }
    }

    #[tokio::test]
    async fn lost_or_malformed_receipt_never_replays_post() {
        for reply in [
            "",
            "HTTP/1.1 202 Accepted\r\nConnection: close\r\n\r\n{\"operation_id\":\"invalid\"}",
        ] {
            let (client, listener) = endpoint().await;
            let body = json!({});
            let (_, result) = timeout(REQUEST, async {
                tokio::join!(
                    respond(&listener, "POST /v1/backups ", reply),
                    write(&client, Method::POST, "backups", Some(&body))
                )
            })
            .await
            .unwrap();
            assert!(matches!(result, Err(InstallError::Preflight(_))));
        }
    }

    #[test]
    fn invalid_catalog_names_do_not_escape_the_local_directory() {
        let row = |name: &str| serde_json::to_vec(&json!([{"name":name,"metadata":null}])).unwrap();
        assert!(decode_catalog(&row("../outside.lkb")).is_err());
        assert!(decode_catalog(&row("unexpected.txt")).is_err());
        assert_eq!(decode_catalog(&row("damaged.lkb")).unwrap().len(), 1);
    }
    #[test]
    fn rejection_is_distinct_from_uncertain_publication() {
        let reject = |code: &str| rejected(json!({"error":{"code":code}}));
        assert!(matches!(
            reject("quota_exceeded"),
            InstallError::QueueQuotaExceeded
        ));
        assert!(matches!(
            reject("invalid_params"),
            InstallError::ParameterUsage(_)
        ));
        assert!(matches!(
            reject("archive_changed"),
            InstallError::ArchiveChanged
        ));
        for code in ["corrupted_state", "corrupted_transaction"] {
            assert_eq!(reject(code).management_exit_code(), 6);
        }
        assert_eq!(reject("invalid_params").management_exit_code(), 2);
        assert_eq!(reject("transaction_pending").management_exit_code(), 1);
        for code in [
            "plan_changed",
            "backend_unavailable",
            "backup_unavailable",
            "installation_unavailable",
        ] {
            let message = reject(code).to_string();
            assert!(!message.contains(code));
            assert_ne!(message, unknown().to_string());
        }
        assert_ne!(
            reject("submission_rejected").to_string(),
            unknown().to_string()
        );
        assert_eq!(
            reject("submission_failed").to_string(),
            unknown().to_string()
        );
    }

    #[test]
    fn drift_needs_explicit_approval_and_guides_headless_clients() {
        use crate::interaction::interactive;
        let _guard = interactive::test_guard();
        let previous = interactive::is_non_interactive();
        interactive::configure(false);
        let warning = "SHA-256 abc";
        assert!(approve_drift(warning, "token", |_| Ok(true)).is_ok());
        assert!(matches!(
            approve_drift(warning, "token", |_| Ok(false)),
            Err(InstallError::UserRefused(_))
        ));
        let missing = approve_drift(warning, "token", |_| {
            Err(InstallError::NonInteractive("tty".into()))
        })
        .unwrap_err();
        interactive::configure(true);
        let explicit = approve_drift(warning, "token", |_| panic!()).unwrap_err();
        interactive::configure(previous);
        assert!(matches!(missing, InstallError::ParameterUsage(_)));
        assert_eq!(explicit.to_string(), missing.to_string());
        assert!(
            missing
                .to_string()
                .contains("SHA-256 abc\nlkit service restart --confirm-drift token")
        );
    }

    #[tokio::test]
    async fn refresh_overlays_live_download_bytes_only_for_matching_revision_and_present_fields() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let mut record = ops::claim_for_test(work.0.display().to_string());
        ops::set_stage(&record.id, ops::Stage::Downloading).unwrap();
        record = ops::read(&record.id).unwrap();
        let rev = record.revision;
        let op_id = record.id.clone();
        let op_kind = record.public_kind();

        let (tx, mut rx) = watch::channel(None);
        let mk = |revision, status, downloaded_bytes, total_bytes| Update {
            operation_id: op_id.clone(),
            kind: op_kind.clone(),
            backup_id: None,
            revision,
            status,
            exit_code: None,
            downloaded_bytes,
            total_bytes,
            progress: None,
        };

        // Matching revision updates live bytes in memory.
        tx.send_replace(Some(mk(rev, Status::Running, Some(1024), Some(4096))));
        refresh(&mut rx, &mut record).await.unwrap();
        assert_eq!(
            (record.downloaded_bytes, record.total_bytes),
            (1024, Some(4096))
        );

        // Omitted fields (e.g. older daemon) do not clobber existing bytes.
        tx.send_replace(Some(mk(rev, Status::Running, None, None)));
        refresh(&mut rx, &mut record).await.unwrap();
        assert_eq!(
            (record.downloaded_bytes, record.total_bytes),
            (1024, Some(4096))
        );

        // Stale revision does not overwrite newer bytes.
        tx.send_replace(Some(mk(rev - 1, Status::Running, Some(12), Some(4096))));
        refresh(&mut rx, &mut record).await.unwrap();
        assert_eq!(
            (record.downloaded_bytes, record.total_bytes),
            (1024, Some(4096))
        );

        // Transitioning out of Downloading reloads durable state and ignores download updates.
        ops::set_progress(&record.id, 4096, 4096).unwrap();
        ops::set_stage(&record.id, ops::Stage::Preparing).unwrap();
        let next_rev = ops::read(&record.id).unwrap().revision;
        tx.send_replace(Some(mk(next_rev, Status::Running, Some(1), Some(2))));
        refresh(&mut rx, &mut record).await.unwrap();
        assert_eq!(record.stage, ops::Stage::Preparing);
        assert_eq!(
            (record.downloaded_bytes, record.total_bytes),
            (4096, Some(4096))
        );
    }
}
