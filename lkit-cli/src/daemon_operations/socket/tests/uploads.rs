#![allow(clippy::await_holding_lock)]
use super::*;
use crate::deployment::{root::normalize_install_root, state};
use crate::package::{self, Work};
use upload::Uploads;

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
fn management(uploads: &Uploads, method: &str, params: Value) -> Value {
    let (_tx, rx) = watch::channel(());
    let line = json!({"version":1,"method":method,"params":params}).to_string();
    protocol::dispatch_until_stop(line.as_bytes(), rx, uploads)
        .map(|(v, _)| v)
        .unwrap_or_else(protocol::failure)
}
fn approve(preview: &Value) -> Value {
    json!({"upload_id":preview["upload_id"],"sha256":preview["sha256"],"authorize_root_execution":true})
}
fn header(method: &str, size: u64) -> String {
    format!(
        "{}\n",
        json!({"version":2,"method":method,"params":{"size":size}})
    )
}
async fn send(uploads: &Uploads, method: &str, bytes: &[u8], size: u64) -> Value {
    let (_tx, rx) = watch::channel(());
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(server, rx, uploads.clone()));
    let line = header(method, size);
    client.write_all(&line.as_bytes()[..6]).await.unwrap();
    // Exercise prefetch as well as the regular ready -> body handshake.
    let prefix = bytes.len().min(256);
    client
        .write_all(&[&line.as_bytes()[6..], &bytes[..prefix]].concat())
        .await
        .unwrap();
    let mut reader = BufReader::new(client);
    let mut buf = String::new();
    reader.read_line(&mut buf).await.unwrap();
    let ready: Value = serde_json::from_str(&buf).unwrap();
    if ready["success"] == false {
        task.await.unwrap().unwrap();
        return ready;
    }
    assert_eq!(ready["result"]["ready"], true);
    reader.get_mut().write_all(&bytes[prefix..]).await.unwrap();
    reader.get_mut().shutdown().await.unwrap();
    buf.clear();
    reader.read_to_string(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    let reply: Value = serde_json::from_str(&buf).unwrap();
    if reply["success"] == true {
        assert_eq!(reply["result"]["upload_id"], ready["result"]["upload_id"]);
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
    let uploads = Uploads::default();
    let bytes = package_bytes(&work.0, "1.2.3");
    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let preview = &response["result"];
    assert_eq!(preview["same_version"], true, "{response}");
    assert_eq!(preview["frontend"], "current_snapshot");
    assert!(ops::list().unwrap().is_empty());
    assert_eq!(fs::metadata(&parts()[0]).unwrap().mode() & 0o777, 0o600);
    let target = json!({"upload_id":preview["upload_id"]});
    assert_eq!(
        management(&uploads, "upload.preview", target.clone())["result"],
        *preview
    );
    let mut approval = approve(preview);
    assert_eq!(
        management(&uploads, "package.apply", approval.clone())["error"]["code"],
        "confirmation_required"
    );
    approval["allow_same_version"] = json!(true);
    let mut denied = approval.clone();
    denied["authorize_root_execution"] = json!(false);
    assert_eq!(
        management(&uploads, "package.apply", denied)["error"]["code"],
        "confirmation_required"
    );
    let gate = std::sync::Barrier::new(2);
    let submit = || {
        gate.wait();
        management(&uploads, "package.apply", approval.clone())
    };
    let reply = std::thread::scope(|scope| {
        let other = scope.spawn(submit);
        let reply = submit();
        assert_eq!(reply, other.join().unwrap());
        reply
    });
    assert_eq!(reply["success"], true, "{reply}");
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
    let restarted = Uploads::default();
    restarted.sweep();
    ops::reinit::cleanup_orphan_inputs().unwrap();
    assert!(path.exists());
    assert_eq!(
        management(&restarted, "upload.delete", target)["error"]["code"],
        "upload_committed"
    );
    fs::write(&path, package_bytes(&work.0, "1.4.0")).unwrap();
    assert!(ops::custom::take(&record).is_err());
    ops::cancel(id).unwrap();
    assert!(!path.exists());
    assert_eq!(
        management(&restarted, "package.apply", approval.clone()),
        reply
    );
    approval["sha256"] = json!("a".repeat(64));
    assert_eq!(
        management(&restarted, "package.apply", approval)["error"]["code"],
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
    let uploads = Uploads::default();
    let (backup_id, path) = local_backup(&work.0);
    let bytes = fs::read(&path).unwrap();
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(
        send(&uploads, "backup.upload", &bad, bad.len() as u64).await["error"]["code"],
        "invalid_backup"
    );
    fs::write(&path, b"preserve me").unwrap();
    let response = send(&uploads, "backup.upload", &bytes, bytes.len() as u64).await;
    let preview = &response["result"];
    assert_eq!(preview["backup_id"], backup_id, "{response}");
    assert!(!response.to_string().contains("landscape_init"));
    let approval = approve(preview);
    assert_eq!(
        management(&uploads, "package.apply", approval.clone())["error"]["code"],
        "upload_conflict"
    );
    let reply = management(&uploads, "backup.apply", approval.clone());
    assert_eq!(reply["success"], true, "{reply}");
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
    assert_eq!(management(&uploads, "backup.apply", approval), reply);
    ops::cancel(id).unwrap();
    assert!(!req.source.exists());
    assert_eq!(fs::read(path).unwrap(), b"preserve me");
}

#[tokio::test]
async fn exact_body_length_format_and_quota_are_enforced() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let uploads = Uploads::default();
    assert_eq!(
        send(&uploads, "package.upload", b"", 42).await["error"]["code"],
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
            send(&uploads, "package.upload", b"bad package", size).await["error"]["code"],
            code
        );
    }
    assert!(parts().is_empty());
    let bytes = package_bytes(&work.0, "1.0.0");
    assert_eq!(
        send(&uploads, "package.upload", &bytes, bytes.len() as u64).await["error"]["code"],
        "downgrade_not_allowed"
    );
    assert_eq!(
        send(&uploads, "backup.upload", &bytes, bytes.len() as u64).await["error"]["code"],
        "invalid_backup"
    );
    let (_tx, rx) = watch::channel(());
    let (client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(server, rx, uploads.clone()));
    let mut reader = BufReader::new(client);
    reader
        .get_mut()
        .write_all(header("backup.upload", upload::MAX_SIZE).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"ready\":true"));
    uploads.sweep();
    assert_eq!(parts().len(), 1);
    assert_eq!(
        send(&uploads, "package.upload", b"123", 3).await["error"]["code"],
        "quota_exceeded"
    );
    assert!(ops::frontend::stage_archive_unlocked(&work.0.join("bin"), 1024).is_err());
    drop(_tx);
    task.await.unwrap().unwrap();
    assert!(parts().is_empty());
}

#[tokio::test]
async fn changing_the_installation_or_staged_file_invalidates_approval_and_expiry_cleans_up() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Uploads::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let preview = &response["result"];
    let current = work.0.join("install/current/landscape-webserver");
    fs::write(&current, b"changed").unwrap();
    let approval = approve(preview);
    assert_eq!(
        management(&uploads, "package.apply", approval.clone())["error"]["code"],
        "plan_changed"
    );
    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let mut drift = approve(&response["result"]);
    assert_eq!(
        management(&uploads, "package.apply", drift.clone())["error"]["code"],
        "confirmation_required"
    );
    drift["accept_drift"] = json!(true);
    fs::write(&current, b"webserver payload 1.2.3").unwrap();
    assert_eq!(
        management(&uploads, "package.apply", drift)["error"]["code"],
        "plan_changed"
    );
    let target = json!({"upload_id":response["result"]["upload_id"]});
    for _ in 0..2 {
        assert_eq!(
            management(&uploads, "upload.delete", target.clone())["success"],
            true
        );
    }
    fs::write(&parts()[0], b"changed").unwrap();
    assert_eq!(
        management(&uploads, "package.apply", approval)["error"]["code"],
        "plan_changed"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1801)).await;
    uploads.expire();
    assert!(parts().is_empty());
    assert!(ops::list().unwrap().is_empty());
}

#[tokio::test]
async fn approved_upgrade_is_consumed_by_the_package_worker() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Uploads::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let reply = management(&uploads, "package.apply", approve(&response["result"]));
    let id = reply["operation_id"].as_str().unwrap();
    let record = ops::read(id).unwrap();
    let verified = ops::custom::take(&record).unwrap();
    assert_eq!(verified.sha256, response["result"]["sha256"]);
    assert_eq!(verified.manifest.version, "1.3.0");
    assert!(!ops::frontend::pkg_path(id).unwrap().exists());
}

#[tokio::test]
async fn missing_write_shutdown_times_out_and_releases_the_reservation() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let uploads = Uploads::default();
    let (_tx, rx) = watch::channel(());
    let (client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(server, rx, uploads.clone()));
    let mut reader = BufReader::new(client);
    reader
        .get_mut()
        .write_all(header("package.upload", 3).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    let target = json!({"upload_id":ready["result"]["upload_id"]});
    assert_eq!(
        management(&uploads, "upload.preview", target.clone())["error"]["code"],
        "busy"
    );
    reader.get_mut().write_all(b"abc").await.unwrap();
    tokio::time::pause();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let error: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(error["error"]["code"], "timeout");
    task.await.unwrap().unwrap();
    assert!(parts().is_empty());
    assert_eq!(
        management(&uploads, "upload.preview", target)["error"]["code"],
        "upload_unavailable"
    );
}

#[tokio::test]
async fn backup_preflight_checks_the_actual_executable_before_queuing() {
    let work = Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    install(&work.0);
    let _daemon = crate::daemon::test_queue_reader();
    let uploads = Uploads::default();
    let foreign = package::tests::foreign_elf();
    for binary in [b"not ELF".as_slice(), &foreign[..64], &foreign] {
        let source = Work::new().unwrap();
        let (id, path) = local_backup_with_binary(&source.0, binary);
        let bytes = fs::read(path).unwrap();
        // The archive checksum and declared host architecture are both valid.
        crate::backup::lkb::verify_lkb_contents(&bytes).unwrap();
        assert_eq!(
            send(&uploads, "backup.upload", &bytes, bytes.len() as u64).await["error"]["code"],
            "invalid_backup"
        );
        assert_eq!(
            management(&uploads, "backup.restore", json!({"backup_id":id}))["error"]["code"],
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
    let uploads = Uploads::default();
    let bytes = package_bytes(&work.0, "1.3.0");
    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let target = json!({"upload_id":response["result"]["upload_id"]});
    let path = parts().pop().unwrap();
    uploads.sweep();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    // A directory makes unlink fail deterministically even for root.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(
        management(&uploads, "upload.delete", target.clone())["error"]["code"],
        "storage_error"
    );
    assert_eq!(
        management(&uploads, "upload.preview", target.clone())["success"],
        true
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, &bytes).unwrap();
    assert_eq!(
        management(&uploads, "upload.delete", target)["success"],
        true
    );
    assert!(!path.exists());

    let response = send(&uploads, "package.upload", &bytes, bytes.len() as u64).await;
    let target = json!({"upload_id":response["result"]["upload_id"]});
    let path = parts().pop().unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    tokio::time::pause();
    tokio::time::advance(upload::TTL).await;
    uploads.sweep();
    assert_eq!(
        management(&uploads, "upload.preview", target.clone())["error"]["code"],
        "upload_unavailable"
    );
    assert_eq!(
        management(&uploads, "upload.delete", target)["error"]["code"],
        "storage_error"
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, &bytes).unwrap();
    let workspace = path.with_extension("work");
    fs::create_dir(&workspace).unwrap();
    uploads.sweep();
    assert!(!path.exists() && !workspace.exists());
}
