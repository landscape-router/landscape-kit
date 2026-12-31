#![allow(clippy::await_holding_lock)]
use super::*;
use crate::deployment::{root::normalize_install_root, state};
use crate::package::{self, Work};
use upload::Registry;

fn install(base: &Path) {
    let root = normalize_install_root(&base.join("install")).unwrap();
    let mut state = crate::commands::backup::tests::fake_install(&root.canonical);
    state.assets.webserver.architecture =
        serde_json::from_value(json!(std::env::consts::ARCH)).unwrap();
    state::write_state(&root, &state).unwrap();
}
fn package_bytes(base: &Path, version: &str) -> Vec<u8> {
    let binary = base.join("bin");
    fs::write(&binary, package::tests::host_elf()).unwrap();
    let output = base.join(format!("{version}.lkp"));
    package::create(package::Create {
        binary,
        version: version.into(),
        pages: None,
        build_id: Some("test".into()),
        commit: None,
        note: None,
        format: package::Format::Lkp,
        output: output.clone(),
    })
    .unwrap();
    fs::read(output).unwrap()
}
fn management(files: &Registry, method: &str, mut params: Value) -> Value {
    let id = params.as_object_mut().unwrap().remove("upload_id").unwrap();
    let path = format!("/uploads/{}", id.as_str().unwrap());
    if matches!(method, "GET" | "DELETE") {
        return blocking_http(files, method, &path, Value::Null);
    }
    params["kind"] = json!(method);
    blocking_http(files, "POST", &format!("{path}/apply"), params)
}
fn approve(preview: &Value) -> Value {
    json!({"upload_id":preview["upload_id"],"sha256":preview["sha256"],"authorize_root_execution":true})
}
async fn reserve(files: &Registry, kind: &str, size: u64) -> Value {
    let req = http(
        "POST",
        "/uploads",
        &json!({"kind":kind,"size":size}).to_string(),
    );
    let (code, reply) = send_request(files.clone(), req.as_bytes()).await;
    if reply.get("error").is_none() {
        assert_eq!(code, 201);
    }
    reply
}
fn header(id: &str, size: usize) -> String {
    format!(
        "PUT /v1/uploads/{id}/content HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\n\r\n"
    )
}
async fn send(files: &Registry, kind: &str, bytes: &[u8], size: u64) -> Value {
    let ready = reserve(files, kind, size).await;
    let Some(id) = ready["upload_id"].as_str() else {
        return ready;
    };
    let payload = [header(id, bytes.len()).as_bytes(), bytes].concat();
    let (status, reply) = send_request(files.clone(), &payload).await;
    if reply.get("error").is_none() {
        assert_eq!(status, 200);
        assert_eq!(reply["upload_id"], id);
    }
    reply
}
fn parts() -> Vec<PathBuf> {
    fs::read_dir(ops::directory())
        .unwrap()
        .filter_map(|f| {
            let path = f.unwrap().path();
            (path.extension()?.to_str()? == "part").then_some(path)
        })
        .collect()
}

#[tokio::test]
async fn package_requires_review_and_retries_survive_restart_and_cancellation() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Registry::default();
    let bytes = package_bytes(&work.0, "1.2.3");
    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let preview = &response;
    assert_eq!(preview["same_version"], true, "{response}");
    assert_eq!(preview["frontend"], "current_snapshot");
    assert!(ops::list().unwrap().is_empty());
    assert_eq!(fs::metadata(&parts()[0]).unwrap().mode() & 0o777, 0o600);
    let target = json!({"upload_id":preview["upload_id"]});
    assert_eq!(management(&uploads, "GET", target.clone()), *preview);
    let mut approval = approve(preview);
    assert_eq!(
        management(&uploads, "package", approval.clone())["error"]["code"],
        "confirmation_required"
    );
    approval["allow_same_version"] = json!(true);
    let mut denied = approval.clone();
    denied["authorize_root_execution"] = json!(false);
    assert_eq!(
        management(&uploads, "package", denied)["error"]["code"],
        "confirmation_required"
    );
    let replacement = layout::territory_run_dir().join("fixture-installed-lkit");
    fs::write(&replacement, b"replacement").unwrap();
    assert_eq!(
        management(&uploads, "package", approval.clone())["error"]["code"],
        "daemon_changed"
    );
    assert!(ops::list().unwrap().is_empty());
    fs::remove_file(replacement).unwrap();
    let gate = std::sync::Barrier::new(2);
    let submit = || {
        gate.wait();
        management(&uploads, "package", approval.clone())
    };
    let reply = std::thread::scope(|scope| {
        let other = scope.spawn(submit);
        let reply = submit();
        assert_eq!(reply, other.join().unwrap());
        reply
    });
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["operation_id"].as_str().unwrap();
    assert_ne!(preview["upload_id"], id);
    let record = ops::read(id).unwrap();
    assert_eq!(record.kind, ops::Kind::Custom);
    let mut changed = record.clone();
    changed.upload.as_mut().unwrap().authorize_root_execution = false;
    assert!(ops::validate_record(id, changed).is_err());
    assert!(!record.switch.as_ref().unwrap().allow_no_backup);
    let path = ops::frontend::pkg_path(id).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(parts().is_empty());
    let restarted = Registry::default();
    restarted.uploads.sweep();
    ops::reinit::cleanup_orphan_inputs().unwrap();
    assert!(path.exists());
    assert_eq!(
        management(&restarted, "DELETE", target)["error"]["code"],
        "upload_committed"
    );
    fs::write(&path, package_bytes(&work.0, "1.4.0")).unwrap();
    assert!(ops::custom::take(&record).is_err());
    ops::cancel(id).unwrap();
    assert!(!path.exists());
    assert_eq!(management(&restarted, "package", approval.clone()), reply);
    approval["sha256"] = json!("a".repeat(64));
    assert_eq!(
        management(&restarted, "package", approval)["error"]["code"],
        "upload_conflict"
    );
    assert_eq!(ops::list().unwrap().len(), 1);
}

#[tokio::test]
async fn external_backup_isolated_from_same_id_local_backup_and_rechecked() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Registry::default();
    let (backup_id, path) = local_backup(&work.0);
    let bytes = fs::read(&path).unwrap();
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(
        send(&uploads, "backup", &bad, bad.len() as u64).await["error"]["code"],
        "invalid_backup"
    );
    fs::write(&path, b"preserve me").unwrap();
    let response = send(&uploads, "backup", &bytes, bytes.len() as u64).await;
    let preview = &response;
    assert_eq!(preview["backup_id"], backup_id, "{response}");
    assert!(!response.to_string().contains("landscape_init"));
    let approval = approve(preview);
    assert_eq!(
        management(&uploads, "package", approval.clone())["error"]["code"],
        "upload_conflict"
    );
    let reply = management(&uploads, "backup", approval.clone());
    assert!(reply.get("error").is_none(), "{reply}");
    let id = reply["operation_id"].as_str().unwrap();
    let record = ops::read(id).unwrap();
    let req = record.restore.as_ref().unwrap();
    assert_eq!(req.source, ops::frontend::pkg_path(id).unwrap());
    assert!(!req.allow_no_backup);
    assert_eq!(req.backup_id, backup_id);
    let (root, installed) = protocol::installation().unwrap();
    let prepared =
        crate::workflows::restore::prepare_restore(&root, &installed, &req.workflow_args())
            .unwrap();
    assert_eq!(fs::read(&req.source).unwrap(), bytes);
    assert_eq!(prepared.sha256, req.backup_sha256);
    let mut changed = record.clone();
    changed.restore.as_mut().unwrap().source = path.clone();
    assert!(ops::validate_record(id, changed).is_err());
    assert_eq!(management(&uploads, "backup", approval), reply);
    ops::cancel(id).unwrap();
    assert!(!req.source.exists());
    assert_eq!(fs::read(path).unwrap(), b"preserve me");
}

#[tokio::test]
async fn exact_body_length_format_and_quota_are_enforced() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let uploads = Registry::default();
    assert_eq!(
        send(&uploads, "package", b"", 42).await["error"]["code"],
        "not_installed"
    );
    install(&work.0);
    for (size, code) in [
        (0, "invalid_params"),
        (upload::MAX_SIZE + 1, "file_too_large"),
        (10, "size_mismatch"),
        (12, "size_mismatch"),
        (11, "invalid_package"),
    ] {
        assert_eq!(
            send(&uploads, "package", b"bad package", size).await["error"]["code"],
            code
        );
    }
    assert!(parts().is_empty());
    let bytes = package_bytes(&work.0, "1.0.0");
    assert_eq!(
        send(&uploads, "package", &bytes, bytes.len() as u64).await["error"]["code"],
        "downgrade_not_allowed"
    );
    assert_eq!(
        send(&uploads, "backup", &bytes, bytes.len() as u64).await["error"]["code"],
        "invalid_backup"
    );
    let target = reserve(&uploads, "backup", upload::MAX_SIZE).await;
    assert!(target["upload_id"].is_string());
    uploads.uploads.sweep();
    assert_eq!(parts().len(), 1);
    assert_eq!(
        send(&uploads, "package", b"123", 3).await["error"]["code"],
        "quota_exceeded"
    );
    assert!(ops::frontend::stage_archive_unlocked(&work.0.join("bin"), 1024).is_err());
    assert_eq!(management(&uploads, "DELETE", target), json!({}));
    assert!(parts().is_empty());
}

#[tokio::test]
async fn changing_the_installation_or_staged_file_invalidates_approval_and_expiry_cleans_up() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Registry::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let preview = &response;
    let current = work.0.join("install/current/landscape-webserver");
    fs::write(&current, b"changed").unwrap();
    let approval = approve(preview);
    assert_eq!(
        management(&uploads, "package", approval.clone())["error"]["code"],
        "plan_changed"
    );
    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let mut drift = approve(&response);
    assert_eq!(
        management(&uploads, "package", drift.clone())["error"]["code"],
        "confirmation_required"
    );
    drift["accept_drift"] = json!(true);
    fs::write(&current, b"webserver payload 1.2.3").unwrap();
    assert_eq!(
        management(&uploads, "package", drift)["error"]["code"],
        "plan_changed"
    );
    let target = json!({"upload_id":response["upload_id"]});
    for _ in 0..2 {
        assert!(
            management(&uploads, "DELETE", target.clone())
                .get("error")
                .is_none()
        );
    }
    fs::write(&parts()[0], b"changed").unwrap();
    assert_eq!(
        management(&uploads, "package", approval)["error"]["code"],
        "plan_changed"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1801)).await;
    uploads.uploads.expire();
    assert!(parts().is_empty());
    assert!(ops::list().unwrap().is_empty());
}

#[tokio::test]
async fn approved_upgrade_is_consumed_by_the_package_worker() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Registry::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let reply = management(&uploads, "package", approve(&response));
    let id = reply["operation_id"].as_str().unwrap();
    let record = ops::read(id).unwrap();
    let verified = ops::custom::take(&record).unwrap();
    assert_eq!(verified.sha256, response["sha256"]);
    assert_eq!(verified.manifest.version, "1.3.0");
    assert!(!ops::frontend::pkg_path(id).unwrap().exists());
}

#[tokio::test]
async fn stalled_body_and_unused_reservation_release_quota() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let files = Registry::default();
    let ready = reserve(&files, "package", 3).await;
    let id = ready["upload_id"].as_str().unwrap();
    let unused = reserve(&files, "backup", 3).await;
    assert_eq!(reserve(&files, "backup", 3).await["error"]["code"], "busy");
    assert_eq!(
        management(&files, "GET", ready.clone())["error"]["code"],
        "busy"
    );
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(
        server,
        test_router(files.clone(), watch::channel(()).1),
    ));
    client.write_all(header(id, 3).as_bytes()).await.unwrap();
    tokio::task::yield_now().await;
    tokio::time::pause();
    let mut raw = String::new();
    client.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 408 "), "{raw}");
    task.await.unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    files.expire();
    assert!(parts().is_empty());
    for target in [ready, unused] {
        assert_eq!(
            management(&files, "GET", target)["error"]["code"],
            "upload_unavailable"
        );
    }
}

#[tokio::test]
async fn backup_preflight_checks_the_actual_executable_before_queuing() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Registry::default();
    let foreign = package::tests::foreign_elf();
    for binary in [b"not ELF".as_slice(), &foreign[..64], &foreign] {
        let source = Work::new().unwrap();
        let (id, path) = local_backup_with_binary(&source.0, binary);
        let bytes = fs::read(path).unwrap();
        // The archive checksum and declared host architecture are both valid.
        crate::backup::lkb::verify_lkb_contents(&bytes).unwrap();
        assert_eq!(
            send(&uploads, "backup", &bytes, bytes.len() as u64).await["error"]["code"],
            "invalid_backup"
        );
        assert_eq!(
            call("POST", &format!("/backups/{id}/restore"), json!({}))["error"]["code"],
            "backup_unavailable"
        );
        assert!(parts().is_empty());
        assert!(ops::list().unwrap().is_empty());
    }
}

#[tokio::test]
async fn deletion_reports_storage_failure_and_sweep_retries_only_orphans() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let uploads = Registry::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let target = json!({"upload_id":response["upload_id"]});
    let path = parts().pop().unwrap();
    uploads.uploads.sweep();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    // A directory makes unlink fail deterministically even for root.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(
        management(&uploads, "DELETE", target.clone())["error"]["code"],
        "storage_error"
    );
    assert!(
        management(&uploads, "GET", target.clone())
            .get("error")
            .is_none()
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, &bytes).unwrap();
    assert!(
        management(&uploads, "DELETE", target)
            .get("error")
            .is_none()
    );
    assert!(!path.exists());

    let response = send(&uploads, "package", &bytes, bytes.len() as u64).await;
    let target = json!({"upload_id":response["upload_id"]});
    let path = parts().pop().unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    tokio::time::pause();
    tokio::time::advance(upload::TTL).await;
    uploads.uploads.sweep();
    assert_eq!(
        management(&uploads, "GET", target.clone())["error"]["code"],
        "upload_unavailable"
    );
    assert_eq!(
        management(&uploads, "DELETE", target)["error"]["code"],
        "storage_error"
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, &bytes).unwrap();
    let workspace = path.with_extension("work");
    fs::create_dir(&workspace).unwrap();
    uploads.uploads.sweep();
    assert!(!path.exists() && !workspace.exists());
}

#[tokio::test]
async fn content_requires_binary_length_and_a_disconnected_writer_releases_the_slot() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let files = Registry::default();
    let ready = reserve(&files, "backup", 4096).await;
    let id = ready["upload_id"].as_str().unwrap();
    let request = header(id, 4096);
    for (raw, status) in [
        (request.replace("Content-Length: 4096\r\n", ""), 411),
        (
            request.replace("application/octet-stream", "application/json"),
            415,
        ),
    ] {
        let (code, reply) = send_request(files.clone(), raw.as_bytes()).await;
        assert_eq!(code, status, "{reply}");
    }

    // A small buffer forces the receiver to start consuming the body.
    let (mut client, server) = tokio::io::duplex(256);
    let task = tokio::spawn(serve(
        server,
        test_router(files.clone(), watch::channel(()).1),
    ));
    client.write_all(request.as_bytes()).await.unwrap();
    client.write_all(&[1; 2048]).await.unwrap();
    drop(client);
    timeout(IO_TIMEOUT, task).await.unwrap().unwrap();
    assert!(parts().is_empty());
    assert_eq!(download::TRANSFERS.available_permits(), 2);
    assert_eq!(
        management(&files, "GET", ready),
        protocol::failure("upload_unavailable")
    );
    assert!(ops::list().unwrap().is_empty());
}
