use super::*;
use crate::daemon_operations::maintenance;
use crate::deployment::layout;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

async fn request(method: &str, path: &str, body: &str) -> BufReader<UnixStream> {
    send(
        router(Gate::default(), Arc::new(Hub::new(None))),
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
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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
        router(Gate::default(), Arc::new(Hub::new(None))),
    ));
    client.write_all(b"POST /backups HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{").await.unwrap();
    let mut reply = String::new();
    timeout(IO_TIMEOUT * 2, client.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 408 "), "{reply}");
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn accepted_backup_matches_the_management_socket_receipt() {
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
    let query = json!({"version":1,"method":"operation.status","params":{"operation_id":id}});
    let status = protocol::dispatch(query.to_string().as_bytes());
    assert!(snapshot["backup_id"].is_string());
    assert_eq!(snapshot["backup_id"], status["result"]["backup_id"]);
}

#[tokio::test]
async fn global_streams_reserve_short_requests_and_release_capacity() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let _reader = crate::daemon::test_queue_reader();
    let id = queued();
    let hub = Arc::new(Hub::new(None));
    let app = router(Gate::default(), hub.clone());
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
    let body: crate::task_status::Snapshot =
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
    let app = router(Gate::default(), hub.clone());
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
    assert!(pending.allows(crate::task_status::Action::Confirm));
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

#[tokio::test(start_paused = true)]
async fn slow_writer_times_out_only_under_backpressure() {
    let (inner, mut reader) = tokio::io::duplex(1);
    let mut writer = TimedIo {
        inner,
        blocked: None,
    };
    tokio::time::sleep(IO_TIMEOUT * 2).await;
    writer.write_all(b"a").await.unwrap();
    assert_eq!(reader.read_u8().await.unwrap(), b'a');
    assert_eq!(
        writer.write_all(b"bc").await.unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}
