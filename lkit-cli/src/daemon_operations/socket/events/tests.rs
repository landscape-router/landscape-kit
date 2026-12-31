use super::super::{
    IO_TIMEOUT, MAX_REQUEST,
    api::{Api, router},
    server::serve,
};
use super::*;
use crate::daemon_operations::maintenance;
use crate::deployment::layout;
use axum::Router;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

async fn request(method: &str, path: &str, body: &str) -> BufReader<UnixStream> {
    send(
        router(Api::new(watch::channel(()).1), Arc::new(Hub::new(None))),
        method,
        path,
        body,
    )
    .await
}

async fn send(app: Router, method: &str, path: &str, body: &str) -> BufReader<UnixStream> {
    let (mut client, server) = UnixStream::pair().unwrap();
    tokio::spawn(serve(server, app));
    let request = format!(
        "{method} /v1{path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    BufReader::new(client)
}

async fn response(mut client: BufReader<UnixStream>) -> String {
    let mut response = String::new();
    timeout(IO_TIMEOUT, client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

async fn subscribe(id: &str) -> BufReader<UnixStream> {
    request("GET", &format!("/operations/{id}/events"), "").await
}

async fn event(client: &mut BufReader<UnixStream>) -> Value {
    timeout(IO_TIMEOUT, async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0, "early EOF");
            if let Some(data) = line.strip_prefix("data:") {
                return serde_json::from_str(data).unwrap();
            }
        }
    })
    .await
    .unwrap()
}

fn queued() -> String {
    maintenance::submit(
        layout::lkit_territory().display().to_string(),
        "a".repeat(64),
        maintenance::Action::Create {
            remark: "sensitive".into(),
        },
    )
    .unwrap()
    .id
}

#[tokio::test]
async fn invalid_requests_do_not_enqueue_operations() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    for (body, status) in [
        (r#"{"remark":"a\nb"}"#, 400),
        ("[]", 400),
        (r#"{"remark":"one","remark":"two"}"#, 400),
        (r#"{"source":"bad"}"#, 400),
        ("{}", 404),
        (
            &format!(r#"{{"remark":"{}"}}"#, "x".repeat(MAX_REQUEST as usize)),
            413,
        ),
    ] {
        let reply = response(request("POST", "/backups", body).await).await;
        assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
    }
    assert!(
        response(subscribe("invalid").await)
            .await
            .starts_with("HTTP/1.1 400 ")
    );
    assert!(
        response(subscribe(&uuid::Uuid::now_v7().to_string()).await)
            .await
            .starts_with("HTTP/1.1 404 ")
    );
    assert!(ops::list().unwrap().is_empty());
}

#[tokio::test]
async fn queued_cancel_is_pushed_and_closes_the_stream() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();
    let mut client = subscribe(&id).await;
    assert_eq!(event(&mut client).await["status"], "queued");
    ops::cancel(&id).unwrap();
    let final_state = event(&mut client).await;
    assert_eq!(final_state["status"], "cancelled");
    assert!(!response(client).await.contains("data:"));
    let mut reconnect = subscribe(&id).await;
    assert_eq!(event(&mut reconnect).await, final_state);
    assert!(!response(reconnect).await.contains("data:"));
}

#[tokio::test]
async fn progress_fans_out_and_reconnect_gets_latest_then_interrupted() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();
    let mut a = subscribe(&id).await;
    let mut b = subscribe(&id).await;
    let initial = event(&mut a).await;
    assert_eq!(initial, event(&mut b).await);
    assert!(!initial.to_string().contains("sensitive"));
    assert!(!initial.to_string().contains(&work.0.display().to_string()));
    let mut record = ops::claim().unwrap().unwrap();
    for client in [&mut a, &mut b] {
        assert_eq!(event(client).await["status"], "running");
    }
    progress(&id, BackupProgress::Exporting);
    for client in [&mut a, &mut b] {
        assert_eq!(event(client).await["progress"]["phase"], "exporting");
    }
    drop(a);
    progress(
        &id,
        BackupProgress::Archiving {
            done: 4,
            total: 7,
            current: "/private".into(),
        },
    );
    let mut c = subscribe(&id).await;
    let next = event(&mut c).await;
    assert_eq!(
        next["progress"],
        json!({"phase":"archiving","done":4,"total":7})
    );
    assert_eq!(next, event(&mut b).await);
    ops::reconcile(&mut record, None).unwrap();
    for client in [&mut b, &mut c] {
        let mut snapshot = event(client).await;
        if snapshot["status"] == "running" {
            snapshot = event(client).await;
        }
        assert_eq!(snapshot["status"], "interrupted");
        assert!(snapshot.get("progress").is_none());
    }
    assert!(ops::claim().unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn stalled_submission_times_out_before_enqueue() {
    let (mut client, server) = UnixStream::pair().unwrap();
    tokio::spawn(serve(
        server,
        router(Api::new(watch::channel(()).1), Arc::new(Hub::new(None))),
    ));
    client.write_all(b"POST /v1/backups HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{").await.unwrap();
    let mut reply = String::new();
    timeout(IO_TIMEOUT * 2, client.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 408 "), "{reply}");
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn accepted_backup_matches_the_operation_receipt() {
    use crate::commands::backup::tests::{export_ok_server, fake_install, runtime_file};
    use crate::deployment::{root::normalize_install_root, runtime::InstallRuntime, state};
    use std::os::unix::fs::PermissionsExt;
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let installed = fake_install(&root.canonical);
    state::write_state(&root, &installed).unwrap();
    let token = root.canonical.join("data/landscape_api_token");
    std::fs::write(&token, "fixture").unwrap();
    std::fs::set_permissions(token, std::fs::Permissions::from_mode(0o400)).unwrap();
    let server = export_ok_server("1.2.3");
    let runtime = InstallRuntime::from_test_file(&runtime_file(&work.0, &server.base)).unwrap();

    let reply = response(request("POST", "/backups", r#"{"remark":"local"}"#).await).await;
    assert!(reply.starts_with("HTTP/1.1 202 "), "{reply}");
    let accepted: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    let id = accepted["operation_id"].as_str().unwrap();
    let mut client = subscribe(id).await;
    assert_eq!(event(&mut client).await["status"], "queued");
    assert!(
        tokio::task::spawn_blocking(move || ops::process_one(&runtime))
            .await
            .unwrap()
            .unwrap()
    );
    let events = response(client).await;
    assert!(!events.contains("local"));
    let snapshot: Value = serde_json::from_str(
        events
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .next_back()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        snapshot["status"],
        "succeeded",
        "{:?}",
        ops::read(id).unwrap().message
    );
    let raw = response(request("GET", &format!("/operations/{id}"), "").await).await;
    let status: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert!(snapshot["backup_id"].is_string());
    assert_eq!(snapshot["backup_id"], status["backup_id"]);
}

#[tokio::test]
async fn global_streams_reserve_short_requests_and_release_capacity() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();
    let hub = Arc::new(Hub::new(None));
    let app = router(Api::new(watch::channel(()).1), hub.clone());
    let mut clients = Vec::new();
    for i in 0..MAX_STREAMS {
        let path = if i == 0 {
            format!("/operations/{id}/events")
        } else {
            "/events".into()
        };
        let mut c = send(app.clone(), "GET", &path, "").await;
        let first = event(&mut c).await;
        if i > 0 {
            assert_eq!(first["queued_count"], 1);
            assert_eq!(first["queued_operations"][0]["operation_id"], id);
            assert!(!first.to_string().contains("sensitive"));
            assert!(!first.to_string().contains(&work.0.display().to_string()));
        }
        clients.push(c);
    }
    let rejected = response(send(app.clone(), "GET", "/events", "").await).await;
    assert!(rejected.starts_with("HTTP/1.1 503"), "{rejected}");
    let short = response(send(app.clone(), "GET", "/state", "").await).await;
    assert!(short.starts_with("HTTP/1.1 200"), "{short}");
    let body: crate::daemon_protocol::Snapshot =
        serde_json::from_str(short.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body.queued_count, 1);
    drop(clients.pop());
    timeout(IO_TIMEOUT, async {
        while hub.frames.receiver_count() == MAX_STREAMS - 1 {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    let mut replacement = send(app, "GET", "/events", "").await;
    assert_eq!(event(&mut replacement).await["daemon_id"], body.daemon_id);
}

#[tokio::test]
async fn global_fanout_progress_terminal_results_and_reconnect() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let a = queued();
    let b = queued();
    let hub = Arc::new(Hub::new(None));
    let app = router(Api::new(watch::channel(()).1), hub.clone());
    let mut left = send(app.clone(), "GET", "/events", "").await;
    let mut right = send(app.clone(), "GET", "/events", "").await;
    let initial = event(&mut left).await;
    assert_eq!(initial, event(&mut right).await);
    let driver = tokio::spawn(async move { hub.publish().await });
    tokio::task::yield_now().await;
    let mut claimed = ops::claim().unwrap().unwrap();
    progress(
        &a,
        BackupProgress::Archiving {
            done: 42,
            total: 100,
            current: "secret".into(),
        },
    );
    let running = event(&mut left).await;
    assert_eq!(event(&mut right).await, running);
    assert_eq!(running["active_operation"]["progress"]["done"], 42);
    assert!(!running.to_string().contains("secret"));
    ops::reconcile(&mut claimed, None).unwrap();
    ops::cancel(&b).unwrap();
    let finished = event(&mut left).await;
    assert_eq!(finished, event(&mut right).await);
    assert!(finished["active_operation"].is_null());
    assert_eq!(finished["recent_operations"][0]["status"], "cancelled");
    assert_eq!(finished["recent_operations"][1]["status"], "interrupted");
    assert!(finished["seq"].as_u64() > running["seq"].as_u64());
    let mut reconnect = send(app, "GET", "/events", "").await;
    assert_eq!(event(&mut reconnect).await, finished);
    driver.abort();
    let _ = driver.await;
}

#[tokio::test]
async fn network_decision_and_original_task_are_distinct() {
    let (_fixture, original) = ops::tests::pending_socket_restore();
    let id = original.transaction_id.as_deref().unwrap();
    let before = Hub::new(None).refresh().await.unwrap();
    let pending = before.pending_confirmation.as_ref().unwrap();
    assert_eq!(pending.operation_id.as_deref(), Some(original.id.as_str()));
    assert!(pending.allows(crate::daemon_protocol::Action::Confirm));
    assert!(
        before
            .report()
            .contains(&format!("lkit network confirm --transaction {id}"))
    );
    let decision = ops::submit_network(
        original.install_root.clone(),
        ops::Kind::NetworkRollback,
        id.into(),
    )
    .unwrap();
    let queued = Hub::new(None).refresh().await.unwrap();
    assert!(
        queued
            .pending_confirmation
            .as_ref()
            .unwrap()
            .available_actions
            .is_empty()
    );
    ops::claim_kind(true).unwrap().unwrap();
    let during = Hub::new(None).refresh().await.unwrap();
    assert_eq!(
        during.active_operation.as_ref().unwrap().operation_id,
        decision.id
    );
    assert_eq!(
        during
            .pending_confirmation
            .as_ref()
            .unwrap()
            .operation_id
            .as_deref(),
        Some(original.id.as_str())
    );
    assert!(!during.report().contains("lkit network confirm"));
}

async fn submit_action(path: &str) -> (u16, Value) {
    submit_body(path, "{}").await
}
async fn submit_body(path: &str, body: &str) -> (u16, Value) {
    let raw = response(request("POST", path, body).await).await;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        serde_json::from_str(body).unwrap(),
    )
}

#[tokio::test]
async fn concurrent_decisions_share_one_receipt_and_reject_the_opposite() {
    let (_fixture, original) = ops::tests::pending_socket_restore();
    let id = original.transaction_id.as_deref().unwrap();
    let confirm = format!("/network/{id}/confirm");
    let rollback = format!("/network/{id}/rollback");
    let (a, b, c) = tokio::join!(
        submit_action(&confirm),
        submit_action(&rollback),
        submit_action(&confirm)
    );
    assert_eq!(a, c);
    let (winner, loser) = if a.0 == 202 { (a, b) } else { (b, a) };
    assert_eq!(winner.0, 202);
    assert_eq!(loser.0, 409);
    assert_eq!(loser.1["error"]["code"], "decision_conflict");
    assert_eq!(loser.1["error"]["operation_id"], winner.1["operation_id"]);
    let queued = ops::claim_kind(true).unwrap().unwrap();
    assert_eq!(winner.1["operation_id"], queued.id);
    let retry = if queued.kind == ops::Kind::NetworkConfirm {
        &confirm
    } else {
        &rollback
    };
    assert_eq!(submit_action(retry).await, winner);
    let stop = format!("/operations/{}/cancel", queued.id);
    assert_eq!(
        submit_action(&stop).await.1["error"]["code"],
        "not_cancellable"
    );
    assert_eq!(ops::list().unwrap().len(), 2);
}

#[tokio::test]
async fn rolling_back_allows_retry_but_never_confirmation() {
    let (fixture, original) = ops::tests::pending_socket_restore();
    let mut tx = ops::read_transaction(&original).unwrap().unwrap();
    tx.phase = crate::deployment::transaction::Phase::RollingBack;
    fixture.write_tx(&tx);
    let id = tx.transaction_id;
    assert_eq!(
        submit_action(&format!("/network/{id}/confirm")).await.0,
        409
    );
    assert_eq!(
        submit_action(&format!("/network/{id}/rollback")).await.0,
        202
    );
}

#[tokio::test]
async fn cancelled_decision_can_be_replaced_and_shared_with_restore_decision() {
    let (_fixture, original) = ops::tests::pending_socket_restore();
    let id = original.transaction_id.as_deref().unwrap();
    let rollback = format!("/network/{id}/rollback");
    let decision =
        protocol::restore_decision(original.clone(), false, ops::tests::fixture_boot_id).unwrap();
    assert_eq!(submit_action(&rollback).await, (202, decision.clone()));
    let conflict = submit_action(&format!("/operations/{}/confirm", original.id)).await;
    assert_eq!(conflict.0, 409);
    assert_eq!(conflict.1["error"]["code"], "decision_conflict");
    assert_eq!(
        conflict.1["error"]["operation_id"],
        decision["operation_id"]
    );
    let stop = format!(
        "/operations/{}/cancel",
        decision["operation_id"].as_str().unwrap()
    );
    let (a, b) = tokio::join!(submit_action(&stop), submit_action(&stop));
    assert_eq!(a, b);
    assert_eq!(a, (202, decision.clone()));
    let cancelled = ops::read(decision["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(cancelled.status, ops::Status::Cancelled);
    assert_eq!(cancelled.revision, 2);
    let (code, reply) =
        submit_body(&format!("/network/{id}/confirm"), r#"{"language":"zh"}"#).await;
    assert_eq!(code, 202);
    assert_ne!(reply["operation_id"], decision["operation_id"]);
    let claimed = ops::claim_kind(true).unwrap().unwrap();
    assert_eq!(claimed.kind, ops::Kind::NetworkConfirm);
    assert_eq!(claimed.language, Some(crate::i18n::Language::Zh));
    assert_eq!(
        ops::read(&original.id).unwrap().status,
        ops::Status::AwaitingConfirmation
    );
}

#[tokio::test]
async fn malformed_or_stale_actions_never_enqueue() {
    let (_fixture, original) = ops::tests::pending_socket_restore();
    let id = original.transaction_id.unwrap();
    for raw in [
        r#"{"operation_id":"other"}"#,
        r#"{"root":"/tmp"}"#,
        r#"{"language":"zh","language":"en"}"#,
        r#"{"transaction_id":"other"}"#,
    ] {
        assert_eq!(
            submit_body(&format!("/network/{id}/confirm"), raw).await.0,
            400
        );
    }
    assert_eq!(submit_action("/operations/bad/cancel").await.0, 400);
    for action in ["confirm", "rollback"] {
        assert_eq!(
            submit_action(&format!("/network/{}/{action}", original.id))
                .await
                .0,
            409
        );
    }
    assert_eq!(ops::list().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn completed_service_repair_invalidates_both_cached_snapshot_and_service_probe() {
    use crate::deployment::{root::normalize_install_root, runtime::InstallRuntime, state};
    use crate::service::{
        host_network::TestInitManager,
        manager::{ManagedService, ServiceManagerKind},
    };
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    state::write_state(&root, &state::tests::valid_state(&root)).unwrap();
    let manager = TestInitManager::new(ServiceManagerKind::Openrc, &work.0.join("etc"));
    let runtime = Arc::new(InstallRuntime::with_test_manager(Box::new(manager)));
    let hub = Hub::new(Some(runtime.clone()));
    let initial = hub.refresh().await.unwrap();
    assert_eq!(initial.deployment.service_active, Some(false));
    let expected_hash =
        crate::release::artifacts::hash_str(&root.canonical.join("data").to_string_lossy());
    assert_eq!(
        initial.deployment.config_dir_sha256.as_deref(),
        Some(expected_hash.as_str())
    );
    let serialized = serde_json::to_string(&*initial).unwrap();
    assert!(!serialized.contains(&root.canonical.display().to_string()));
    let repair = ops::submit(root.canonical.display().to_string()).unwrap();
    ops::execute_next(|_| {
        runtime
            .service_manager
            .start(ManagedService::LandscapeRouter)
    })
    .unwrap();
    let updated = hub.refresh().await.unwrap();
    assert_eq!(updated.deployment.service_active, Some(true));
    assert_eq!(updated.recent_operations[0].operation_id, repair.id);
}

#[tokio::test]
async fn step_timeline_updates_push_current_step_over_sse_and_timeline_endpoint() {
    use ops::timeline::{Event as TimelineEvent, Step};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();

    // Invalid and nonexistent IDs are rejected by the timeline endpoint.
    assert!(
        response(request("GET", "/operations/bad-id/timeline", "").await)
            .await
            .starts_with("HTTP/1.1 400 ")
    );
    assert!(
        response(
            request(
                "GET",
                &format!("/operations/{}/timeline", uuid::Uuid::now_v7()),
                ""
            )
            .await
        )
        .await
        .starts_with("HTTP/1.1 404 ")
    );

    let mut client = subscribe(&id).await;
    let first = event(&mut client).await;
    assert_eq!(first["status"], "queued");
    assert_eq!(first["current_step"], Value::Null);
    assert_eq!(first["failure_code"], Value::Null);

    let raw = response(request("GET", &format!("/operations/{id}/timeline"), "").await).await;
    assert!(raw.starts_with("HTTP/1.1 200 "), "{raw}");
    let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["operation_id"], id);
    assert_eq!(body["entries"], json!([]));

    let mut record = ops::claim().unwrap().unwrap();
    let running = event(&mut client).await;
    assert_eq!(running["status"], "running");
    assert_eq!(running["current_step"], Value::Null);
    let revision_before = running["revision"].as_u64().unwrap();

    // Recording typed steps updates SSE current_step even when record.revision is unchanged.
    ops::timeline::record(&id, TimelineEvent::Step(Step::DownloadingBinary));
    let step1 = event(&mut client).await;
    assert_eq!(step1["revision"], revision_before);
    assert_eq!(step1["current_step"], "downloading_binary");

    ops::timeline::record(&id, TimelineEvent::Step(Step::ActivatingRelease));
    let step2 = event(&mut client).await;
    assert_eq!(step2["revision"], revision_before);
    assert_eq!(step2["current_step"], "activating_release");

    // Global state snapshot also surfaces active_operation.current_step.
    let hub = Hub::new(None);
    let snap = hub.refresh().await.unwrap();
    assert_eq!(snap.deployment.config_dir_sha256, None);
    assert_eq!(
        snap.active_operation.as_ref().and_then(|t| t.current_step),
        Some(Step::ActivatingRelease)
    );

    // REST status & timeline endpoints match the recorded sequence.
    let status_raw = response(request("GET", &format!("/operations/{id}"), "").await).await;
    let status_body: Value =
        serde_json::from_str(status_raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(status_body["current_step"], "activating_release");

    let tl_raw = response(request("GET", &format!("/operations/{id}/timeline"), "").await).await;
    let tl_body: Value = serde_json::from_str(tl_raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    let steps: Vec<&str> = tl_body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["event"]["step"].as_str())
        .collect();
    assert_eq!(steps, vec!["downloading_binary", "activating_release"]);

    // Failing with exit code 5 exposes failure_code = "rolled_back" on SSE, REST, and /v1/state.
    record.status = Status::Failed;
    record.stage = ops::Stage::Finished;
    record.exit_code = Some(5);
    record.revision += 1;
    ops::save(&record).unwrap();
    let final_ev = event(&mut client).await;
    assert_eq!(final_ev["status"], "failed");
    assert_eq!(final_ev["exit_code"], 5);
    assert_eq!(final_ev["failure_code"], "rolled_back");
    assert_eq!(final_ev["current_step"], "activating_release");
    let snap_after = Hub::new(None).refresh().await.unwrap();
    assert_eq!(
        snap_after.recent_operations[0].failure_code,
        Some(crate::daemon_protocol::FailureCode::RolledBack)
    );
    assert_eq!(
        snap_after.recent_operations[0].current_step,
        Some(Step::ActivatingRelease)
    );

    // Corrupted .events file returns 500 internal_error on /timeline while /operations/{id} degrades cleanly.
    std::fs::write(ops::directory().join(format!("{id}.events")), b"not-json").unwrap();
    let bad_tl = response(request("GET", &format!("/operations/{id}/timeline"), "").await).await;
    assert!(bad_tl.starts_with("HTTP/1.1 500 "), "{bad_tl}");
    let status_after = response(request("GET", &format!("/operations/{id}"), "").await).await;
    assert!(status_after.starts_with("HTTP/1.1 200 "), "{status_after}");
    let status_json: Value =
        serde_json::from_str(status_after.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(status_json["current_step"], Value::Null);
}

#[tokio::test]
async fn download_progress_pushes_over_sse_and_global_state_without_disk_writes() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();
    let _record = ops::claim().unwrap().unwrap();
    ops::set_stage(&id, ops::Stage::Downloading).unwrap();

    let mut client = subscribe(&id).await;
    let initial = event(&mut client).await;
    assert_eq!(initial["stage"], "downloading");
    assert_eq!(initial["downloaded_bytes"], 0);
    let revision_before = initial["revision"].as_u64().unwrap();
    let disk_before = std::fs::read(ops::directory().join(format!("{id}.json"))).unwrap();

    ops::set_progress(&id, 4096, 8192).unwrap();
    let pushed = event(&mut client).await;
    assert_eq!(pushed["revision"], revision_before);
    assert_eq!(pushed["downloaded_bytes"], 4096);
    assert_eq!(pushed["total_bytes"], 8192);
    assert_eq!(
        std::fs::read(ops::directory().join(format!("{id}.json"))).unwrap(),
        disk_before
    );

    // REST status and global /v1/state snapshot both reflect live download bytes.
    let raw = response(request("GET", &format!("/operations/{id}"), "").await).await;
    let status_body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(status_body["downloaded_bytes"], 4096);
    assert_eq!(status_body["total_bytes"], 8192);

    let snap = Hub::new(None).refresh().await.unwrap();
    let prog = snap
        .active_operation
        .as_ref()
        .and_then(|t| t.progress.as_ref())
        .unwrap();
    assert_eq!(prog.phase, "downloading");
    assert_eq!(prog.done, Some(4096));
    assert_eq!(prog.total, Some(8192));

    // Leaving Downloading flushes final bytes once and clears transient channel.
    ops::set_stage(&id, ops::Stage::Preparing).unwrap();
    let preparing = event(&mut client).await;
    assert_eq!(preparing["stage"], "preparing");
    assert_eq!(preparing["downloaded_bytes"], 4096);
    assert_eq!(preparing["total_bytes"], 8192);
    assert_eq!(ops::live_download_progress(&id), None);
}
