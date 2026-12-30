use super::super::{self as ops, Status, maintenance};
use super::*;
use serde_json::{Value, json};

async fn exchange(line: &[u8]) -> Value {
    let (mut client, server) = tokio::io::duplex(32768);
    let (_stop, stopped) = watch::channel(());
    let task = tokio::spawn(serve(server, stopped, upload::Uploads::default()));
    client.write_all(line).await.unwrap();
    client.shutdown().await.unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).await.unwrap();
    task.await.unwrap().unwrap();
    assert!(response.ends_with('\n'));
    assert_eq!(response.lines().count(), 1);
    serde_json::from_str(&response).unwrap()
}

#[tokio::test]
async fn single_bounded_line_and_capability_discovery() {
    let info = exchange(b"{\"version\":1,\"method\":\"info\",\"params\":{}}\n{}\n").await;
    assert_eq!(
        info,
        json!({"success": true, "result": {
            "protocol_version": 1,
            "lkit_version": env!("CARGO_PKG_VERSION"),
            "methods": [
                "info", "operation.status", "operation.list", "service.restart",
                "upgrade.check", "upgrade.apply", "backup.list", "backup.create",
                "backup.delete", "backup.restore", "backup.confirm", "backup.rollback",
                "upload.preview", "upload.delete", "package.apply", "backup.apply"
            ],
            "file_transfer": {"version": 2, "methods": ["backup.download","package.upload","backup.upload"],"max_upload_bytes":536870912,"upload_ttl_seconds":1800}
        }})
    );
    assert_eq!(exchange(b"{}").await["error"]["code"], "invalid_request");
    assert_eq!(
        exchange(&vec![b'a'; MAX_REQUEST as usize + 1]).await["error"]["code"],
        "request_too_large"
    );
}

#[tokio::test(start_paused = true)]
async fn idle_client_is_disconnected() {
    let (mut client, server) = tokio::io::duplex(1024);
    let (_stop, stopped) = watch::channel(());
    let task = tokio::spawn(serve(server, stopped, upload::Uploads::default()));
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["error"]["code"],
        "timeout"
    );
}

fn call(method: &str, params: Value) -> Value {
    protocol::dispatch(
        &serde_json::to_vec(&json!({"version":1,"method":method,"params":params})).unwrap(),
    )
}

#[test]
fn rejects_unknown_fields_unsafe_inputs_and_wrong_versions() {
    for (line, code) in [
        ("{", "invalid_request"),
        (r#"[1,"info",{}]"#, "invalid_request"),
        (
            r#"{"version":2,"method":"info","params":{}}"#,
            "unsupported_version",
        ),
        (
            r#"{"version":1,"method":"exec","params":{}}"#,
            "unknown_method",
        ),
        (
            r#"{"version":1,"method":"info","params":{},"cmd":"bad"}"#,
            "invalid_request",
        ),
        (
            r#"{"version":1,"method":"backup.create","params":{"remark":"x","remark":"y"}}"#,
            "invalid_params",
        ),
    ] {
        assert_eq!(
            protocol::dispatch(line.as_bytes()),
            json!({"success":false, "error":{"code":code}}),
            "{line}"
        );
    }
    for (method, params) in [
        ("service.restart", json!({"name":"other"})),
        ("service.restart", json!({"service":"other"})),
        ("service.restart", json!({"confirm_drift":"bad"})),
        (
            "backup.restore",
            json!({"backup_id":"20261228-120000-1234abcd","confirm_drift":true}),
        ),
        ("service.restart", json!([])),
        ("service.restart", json!({"confirm_drift":null})),
        (
            "backup.restore",
            json!({"backup_id":"20261228-120000-1234abcd","confirm_drift":"bad"}),
        ),
        ("backup.list", json!({"offset":null})),
        ("backup.create", json!({"remark":null})),
        ("backup.create", json!({"remark":"a\nb"})),
        ("backup.create", json!({"remark":"a".repeat(257)})),
        ("backup.delete", json!({"backup_id":"../../etc"})),
        ("backup.restore", json!({"file":"/tmp/foreign.lkb"})),
        (
            "upgrade.apply",
            json!({"plan_id":"f".repeat(64),"allow_no_backup":true}),
        ),
        ("operation.status", json!({"operation_id":"../private"})),
    ] {
        assert_eq!(
            call(method, params),
            json!({"success":false, "error":{"code":"invalid_params"}}),
            "{method}"
        );
    }
}

#[test]
fn maintenance_is_durable_private_and_never_replayed() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    assert!(directory().starts_with(&work.0));
    assert_eq!(
        call("service.restart", json!({})),
        protocol::failure("not_installed")
    );
    let queued = maintenance::submit(
        work.0.display().to_string(),
        "a".repeat(64),
        maintenance::Action::Create {
            remark: "private text".into(),
        },
    )
    .unwrap();
    let params = json!({"operation_id":queued.id});
    let status = call("operation.status", params.clone());
    assert_eq!(status["result"]["status"], "queued");
    assert!(!status.to_string().contains("private text"));
    assert!(!status.to_string().contains(&work.0.display().to_string()));
    assert_eq!(
        call("backup.confirm", params.clone()),
        protocol::failure("not_awaiting_confirmation")
    );
    let mut bad = queued.clone();
    bad.schema_version = 12;
    assert!(ops::validate_record(&queued.id, bad).is_err());
    let mut bad = queued.clone();
    bad.kind = ops::Kind::Service;
    assert!(ops::validate_record(&queued.id, bad).is_err());
    let mut claimed = ops::claim().unwrap().unwrap();
    ops::reconcile(&mut claimed, None).unwrap();
    assert_eq!(claimed.status, Status::Interrupted);
    assert!(ops::claim().unwrap().is_none());
    assert_eq!(
        call("operation.list", json!({}))["result"]["operations"][0],
        call("operation.status", params)["result"]
    );
}

#[cfg(feature = "test-support")]
#[test]
fn queued_backup_create_list_restore_and_delete_use_the_same_installation() {
    use crate::commands::backup::tests::{export_ok_server, fake_install, runtime_file};
    use crate::deployment::{root::normalize_install_root, runtime::InstallRuntime, state};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let mut installed = fake_install(&root.canonical);
    installed.assets.webserver.architecture =
        serde_json::from_value(json!(std::env::consts::ARCH)).unwrap();
    let binary = root.canonical.join("current/landscape-webserver");
    fs::write(&binary, crate::package::tests::host_elf()).unwrap();
    (
        installed.assets.webserver.sha256,
        installed.assets.webserver.size,
    ) = crate::release::artifacts::hash_file(&binary).unwrap();
    fs::set_permissions(
        root.canonical.join("current/landscape-webserver"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    state::write_state(&root, &installed).unwrap();
    let token = root.canonical.join("data/landscape_api_token");
    fs::write(&token, "tok\n").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o400)).unwrap();
    let server = export_ok_server("1.2.3");
    let runtime = InstallRuntime::from_test_file(&runtime_file(&work.0, &server.base)).unwrap();
    let queued = call("backup.create", json!({"remark":"测试"}));
    let id = queued["operation_id"].as_str().unwrap();
    assert!(ops::process_one(&runtime).unwrap());
    let receipt = ops::read(id).unwrap();
    assert_eq!(receipt.status, Status::Succeeded, "{:?}", receipt.message);
    let status = call("operation.status", json!({"operation_id":id}));
    let backup_id = status["result"]["backup_id"].as_str().unwrap();
    let rows = call("backup.list", json!({}));
    assert_eq!(rows["result"]["backups"][0]["backup_id"], backup_id);
    assert_eq!(rows["result"]["backups"][0]["remark"], "测试");
    let restore = call("backup.restore", json!({"backup_id":backup_id}));
    assert_eq!(restore["success"], true, "{restore}");
    let restored = ops::cancel(restore["operation_id"].as_str().unwrap()).unwrap();
    let request = restored.restore.unwrap();
    assert_eq!(request.backup_id, backup_id);
    assert!(!request.allow_no_backup);
    assert_eq!(request.backup_sha256.len(), 64);
    let restart = call("service.restart", json!({}));
    let restart_id = restart["operation_id"].as_str().unwrap();
    installed.last_transaction_id = Some(uuid::Uuid::now_v7().to_string());
    state::write_state(&root, &installed).unwrap();
    assert!(ops::process_one(&runtime).unwrap());
    let receipt = ops::read(restart_id).unwrap();
    assert_eq!(receipt.status, Status::Failed);
    assert!(receipt.message.unwrap().contains("installation changed"));
    let deleted = call("backup.delete", json!({"backup_id":backup_id}));
    assert!(ops::process_one(&runtime).unwrap());
    assert_eq!(
        ops::read(deleted["operation_id"].as_str().unwrap())
            .unwrap()
            .status,
        Status::Succeeded
    );
    assert_eq!(call("backup.list", json!({}))["result"]["total"], 0);
}

#[test]
fn management_responses_without_an_installation_or_operations() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    assert_eq!(
        call("operation.list", json!({})),
        json!({"success":true, "result":{"operations":[]}})
    );
    for method in ["operation.status", "backup.confirm", "backup.rollback"] {
        let params = json!({"operation_id":"019b0192-7320-7e46-a6b5-ca6516f88c15"});
        assert_eq!(
            call(method, params),
            json!({"success":false, "error":{"code":"operation_not_found"}}),
            "{method}"
        );
    }
    let id = "20261228-120000-1234abcd";
    for (method, params) in [
        ("service.restart", json!({})),
        ("backup.list", json!({"offset":0})),
        ("backup.create", json!({"remark":"维护前"})),
        ("backup.delete", json!({"backup_id":id})),
        ("backup.restore", json!({"backup_id":id})),
        ("upgrade.check", json!({})),
        ("upgrade.apply", json!({"plan_id":"a".repeat(64)})),
    ] {
        assert_eq!(
            call(method, params),
            json!({"success":false, "error":{"code":"not_installed"}}),
            "{method}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_does_not_wait_for_idle_clients() {
    let (mut client, server) = tokio::io::duplex(1024);
    let (stop, stopped) = watch::channel(());
    let task = tokio::spawn(serve(server, stopped, upload::Uploads::default()));
    client.write_all(b"{").await.unwrap();
    tokio::task::yield_now().await;
    drop(stop);
    timeout(Duration::from_millis(100), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(feature = "test-support")]
#[test]
fn restart_checks_the_registered_service_and_only_runs_the_reviewed_binary() {
    use crate::deployment::{root::normalize_install_root, runtime::InstallRuntime, state};
    use crate::service::host_network::TestInitManager;
    use crate::service::manager::{ManagedService, ServiceManager, ServiceManagerKind};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let mut installed = crate::commands::backup::tests::fake_install(&root.canonical);
    let router = ManagedService::LandscapeRouter;
    let manager = TestInitManager::new(ServiceManagerKind::Openrc, &work.0.join("etc"));
    let origin = root.canonical.join("service/landscape-router.service");
    let definition = manager.render_definition(router, &root.canonical).unwrap();
    fs::write(&origin, &definition).unwrap();
    installed.service.manager = manager.kind();
    installed.service.definition_sha256 = Some(crate::release::artifacts::hash_str(&definition));
    state::write_state(&root, &installed).unwrap();
    let runtime = InstallRuntime::with_test_manager(Box::new(manager));
    let manager = runtime
        .service_manager
        .as_any()
        .downcast_ref::<TestInitManager>()
        .unwrap();
    let binary = root.canonical.join("current/landscape-webserver");
    let permissions = fs::Permissions::from_mode(0o755);
    fs::set_permissions(&binary, permissions.clone()).unwrap();
    let run = |reply: Value| {
        let id = reply["operation_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        assert!(ops::process_one(&runtime).unwrap());
        ops::read(id).unwrap()
    };
    assert_eq!(
        run(call("service.restart", json!({}))).status,
        Status::Failed
    );
    manager.register(router, &origin).unwrap();
    let unguarded = definition
        .lines()
        .filter(|line| !line.contains("network startup-check"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&origin, unguarded).unwrap();
    assert_eq!(
        run(call("service.restart", json!({}))).status,
        Status::Failed
    );
    fs::write(&origin, &definition).unwrap();
    assert!(manager.lifecycle_calls().is_empty());
    let receipt = run(call("service.restart", json!({})));
    assert_eq!(receipt.status, Status::Succeeded, "{:?}", receipt.message);
    assert_eq!(
        manager.lifecycle_calls(),
        [format!("restart:{}", manager.service_name(router))]
    );

    fs::write(&binary, b"replacement one").unwrap();
    let warning = call("service.restart", json!({}));
    assert_eq!(warning["error"]["code"], "confirmation_required");
    let approval = json!({"confirm_drift":warning["error"]["confirmation_id"]});
    let queued = call("service.restart", approval.clone());
    fs::write(&binary, b"replacement two").unwrap();
    assert_eq!(
        call("service.restart", approval),
        protocol::failure("plan_changed")
    );
    assert_eq!(run(queued).status, Status::Failed);
    let warning = call("service.restart", json!({}));
    let approval = json!({"confirm_drift":warning["error"]["confirmation_id"]});
    assert_eq!(
        run(call("service.restart", approval.clone())).status,
        Status::Succeeded
    );
    let queued = call("service.restart", approval);
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(run(queued).status, Status::Failed);
    let rejects = || {
        assert_eq!(
            call("service.restart", json!({})),
            protocol::failure("backend_unavailable")
        )
    };
    rejects();
    fs::remove_file(&binary).unwrap();
    rejects();
    std::os::unix::fs::symlink(&origin, &binary).unwrap();
    rejects();
    assert_eq!(manager.lifecycle_calls().len(), 2);
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn upgrade_resolves_the_configured_repository_through_the_wire_and_stops_promptly() {
    use crate::deployment::{root::normalize_install_root, state};
    use crate::release::repository::test_server::{TestResponse, TestServer};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let mut installed = crate::commands::backup::tests::fake_install(&root.canonical);
    installed.assets.webserver.official_verification =
        Some(state::OfficialVerification::Verified {
            official_sha256: installed.assets.webserver.sha256.clone(),
            source: None,
        });
    state::write_state(&root, &installed).unwrap();
    let revision = Arc::new(AtomicUsize::new(0));
    let current = revision.clone();
    let repo = TestServer::start(move |path| {
        let json = match path {
            "/repository.json" => json!({"protocol_version":1}),
            "/channels/stable.json" => json!({"protocol_version":1,"version":"1.2.4"}),
            "/releases/1.2.4/manifest.json" => json!({
            "protocol_version":1, "version":"1.2.4", "assets":{
                "webserver":{"x86_64":{"url":"webserver.zst","sha256":"b".repeat(64),"size":4}},
                "static":{"url":"static.zip","sha256":"c".repeat(64),"size":16+current.load(Ordering::SeqCst)}
            }}),
            _ => return TestResponse::status(404, "Not Found", vec![]),
        };
        TestResponse::ok(serde_json::to_vec(&json).unwrap())
    });
    let configure = |base: &str| {
        fs::write(layout::territory_config_file(),format!(
        "schema_version = 1\n[repository]\nkind = 'http'\nlocation = '{base}/'\n[verification]\nauto_probe = false\n"
    )).unwrap()
    };
    configure(&repo.base);
    let check = b"{\"version\":1,\"method\":\"upgrade.check\",\"params\":{}}\n";
    let preview = exchange(check).await;
    assert_eq!(
        preview["result"]["target_version"],
        "1.2.4",
        "{preview} {:?}",
        repo.request_paths()
    );
    let apply = format!(
        "{}\n",
        json!({"version":1,"method":"upgrade.apply","params":{"plan_id":preview["result"]["plan_id"]}})
    );
    revision.store(1, Ordering::SeqCst);
    assert_eq!(
        exchange(apply.as_bytes()).await,
        protocol::failure("plan_changed")
    );
    assert!(ops::list().unwrap().is_empty());
    revision.store(0, Ordering::SeqCst);
    let submitted = exchange(apply.as_bytes()).await;
    let op = ops::read(submitted["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(op.kind, ops::Kind::Switch);
    assert_eq!(op.status, Status::Queued);
    configure(&format!("{}/unavailable", repo.base));
    assert_eq!(
        exchange(check).await,
        protocol::failure("upgrade_unavailable")
    );

    // Accept the request but never send a response. The server must stop
    // without waiting for the repository timeout, even with both slots busy.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    configure(&format!("http://{}", listener.local_addr().unwrap()));
    let (stop, stopped) = watch::channel(());
    let mut clients = Vec::new();
    let mut upstream = Vec::new();
    for _ in 0..2 {
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve(server, stopped.clone(), upload::Uploads::default()));
        client.write_all(check).await.unwrap();
        clients.push((client, task));
        upstream.push(
            timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(exchange(check).await, protocol::failure("busy"));
    assert_eq!(
        call("operation.status", json!({"operation_id":op.id}))["result"]["status"],
        "queued"
    );
    drop(stop);
    for (_client, task) in clients {
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[cfg(feature = "test-support")]
#[test]
fn restore_requires_approval_bound_to_the_backup_and_installation() {
    use crate::backup::lkb;
    use crate::deployment::{legality, root::normalize_install_root, state};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let mut installed = crate::commands::backup::tests::fake_install(&root.canonical);
    installed.assets.webserver.architecture =
        serde_json::from_value(json!(std::env::consts::ARCH)).unwrap();
    state::write_state(&root, &installed).unwrap();
    let release = root.canonical.join("current");
    let binary = release.join("landscape-webserver");
    fs::write(&binary, crate::package::tests::host_elf()).unwrap();
    let backend = legality::build_backup_backend_metadata(&root, &installed).unwrap();
    let backup = lkb::create_backup_with_backend(
        &layout::territory_backups_dir(),
        &semver::Version::new(1, 2, 3),
        std::env::consts::ARCH,
        &binary,
        "version = \"1.2.3\"\n",
        &release.join("static"),
        &root.canonical.join("data/geo_tmp"),
        "drifted",
        false,
        Some(backend),
        None,
        None,
    )
    .unwrap();
    let id = backup.backup_id;
    assert_eq!(
        call("backup.list", json!({}))["result"]["backups"][0]["drifted_at_backup"],
        true
    );
    let warn = || call("backup.restore", json!({"backup_id":id}));
    let approve = |w: &Value| {
        call(
            "backup.restore",
            json!({"backup_id":id,"confirm_drift":w["error"]["confirmation_id"]}),
        )
    };
    let warning = warn();
    assert_eq!(
        warning["error"]["code"], "confirmation_required",
        "{warning}"
    );
    assert_eq!(warning["error"]["sha256"], backup.sha256);
    // A metadata edit preserves the archive payload, but changes the approved file.
    let path = layout::territory_relative(&backup.path);
    let mut bytes = fs::read(&path).unwrap();
    let index = bytes.windows(9).position(|s| s == b"\"drifted\"").unwrap();
    bytes[index + 1] = b'D';
    fs::write(path, bytes).unwrap();
    assert_eq!(approve(&warning), protocol::failure("plan_changed"));
    let warning = warn();
    installed.last_transaction_id = Some(uuid::Uuid::now_v7().to_string());
    state::write_state(&root, &installed).unwrap();
    assert_eq!(approve(&warning), protocol::failure("plan_changed"));
    assert!(ops::list().unwrap().is_empty());
    let latest = warn();
    let reply = approve(&latest);
    let record = ops::read(reply["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        record.restore.unwrap().backup_sha256,
        latest["error"]["sha256"]
    );
}

#[cfg(feature = "test-support")]
#[test]
fn metadata_is_validated_before_pagination_and_large_responses_are_not_truncated() {
    use crate::backup::lkb;
    use crate::deployment::{root::normalize_install_root, state};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let installed = crate::commands::backup::tests::fake_install(&root.canonical);
    state::write_state(&root, &installed).unwrap();
    let dir = layout::territory_backups_dir();
    let release = root.canonical.join("current");
    let original = lkb::create_backup(
        &dir,
        &semver::Version::new(1, 2, 3),
        "x86_64",
        &release.join("landscape-webserver"),
        "version = \"1.2.3\"\n",
        &release.join("static"),
        &root.canonical.join("data/geo_tmp"),
        &"测".repeat(256),
        false,
        None,
    )
    .unwrap();
    let path = layout::territory_relative(&original.path);
    let mut meta = lkb::verify_lkb(&fs::read(&path).unwrap()).unwrap();
    fs::rename(path, dir.join("renamed.lkb")).unwrap();
    // Sparse fixtures intentionally only contain the list metadata.
    meta.created_at -= chrono::Duration::days(1);
    for i in 0..51 {
        meta.backup_id = format!("{}-{i:08x}", meta.created_at.format("%Y%m%d-%H%M%S"));
        let json = serde_json::to_vec(&meta).unwrap();
        let mut header = [0u8; lkb::LKB_HEADER_LEN];
        header[..4].copy_from_slice(lkb::LKB_MAGIC);
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        header[6..10].copy_from_slice(&(json.len() as u32).to_le_bytes());
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!("{}.lkb", meta.backup_id)))
            .unwrap();
        f.write_all(&header).unwrap();
        f.write_all(&json).unwrap();
        f.set_len(lkb::LKB_MIN_LEN + 1).unwrap();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let page = rt.block_on(exchange(
        b"{\"version\":1,\"method\":\"backup.list\",\"params\":{}}\n",
    ));
    assert_eq!(page["result"]["total"], 52);
    assert!(page.to_string().len() > MAX_REQUEST as usize);
    let rows = page["result"]["backups"].as_array().unwrap();
    assert_eq!(rows.len(), 50);
    assert!(
        rows.iter()
            .all(|r| r["metadata_available"] == true && r["drifted_at_backup"].is_null())
    );
    let next = call("backup.list", json!({"offset":50}));
    assert_eq!(next["result"]["backups"][0]["backup_id"], meta.backup_id);
    assert_eq!(
        next["result"]["backups"][1],
        json!({"metadata_available":false,"backup_id":null})
    );
}

fn local_backup(base: &Path) -> (String, PathBuf) {
    local_backup_with_binary(base, &crate::package::tests::host_elf())
}

fn local_backup_with_binary(base: &Path, binary: &[u8]) -> (String, PathBuf) {
    fs::create_dir(base.join("static")).unwrap();
    fs::write(base.join("static/index.html"), "hello").unwrap();
    fs::create_dir(base.join("geo_tmp")).unwrap();
    fs::write(base.join("binary"), binary).unwrap();
    let backup = crate::backup::lkb::create_backup(
        &layout::territory_backups_dir(),
        &semver::Version::new(1, 2, 3),
        std::env::consts::ARCH,
        &base.join("binary"),
        "version = \"1.2.3\"\n",
        &base.join("static"),
        &base.join("geo_tmp"),
        "download",
        false,
        None,
    )
    .unwrap();
    (backup.backup_id, layout::territory_relative(&backup.path))
}

fn download_request(id: &str) -> String {
    format!(
        "{}\n",
        json!({"version":2,"method":"backup.download","params":{"backup_id":id}})
    )
}

async fn begin_download(
    id: &str,
    size: u64,
    stopped: watch::Receiver<()>,
) -> (
    BufReader<tokio::io::DuplexStream>,
    JoinHandle<io::Result<()>>,
) {
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(server, stopped, upload::Uploads::default()));
    let line = download_request(id);
    let (start, end) = line.as_bytes().split_at(10);
    client.write_all(start).await.unwrap();
    tokio::task::yield_now().await;
    client.write_all(end).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut header = String::new();
    reader.read_line(&mut header).await.unwrap();
    assert!(header.ends_with('\n'));
    assert_eq!(
        serde_json::from_str::<Value>(&header).unwrap(),
        json!({"success":true,"result":{"filename":format!("{id}.lkb"),"size":size}})
    );
    (reader, task)
}

#[tokio::test]
async fn download_streams_the_original_file_even_after_growth_and_replacement() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let original = fs::read(&path).unwrap();
    let (_stop, stopped) = watch::channel(());
    let (mut reader, task) = begin_download(&id, original.len() as u64, stopped).await;
    let mut file = fs::File::options().append(true).open(&path).unwrap();
    std::io::Write::write_all(&mut file, b"not part of the download").unwrap();
    drop(file);
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"replacement").unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(bytes.len(), original.len());
    assert!(bytes == original);
}

#[tokio::test]
async fn truncated_download_never_appends_an_error_frame() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let original = fs::read(&path).unwrap();
    let (_stop, stopped) = watch::channel(());
    let (mut reader, task) = begin_download(&id, original.len() as u64, stopped).await;
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(0)
        .unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(
        task.await.unwrap().unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert!(bytes.len() < original.len() && original.starts_with(&bytes));
}

#[tokio::test]
async fn download_rejects_invalid_or_unsafe_backups_before_sending_the_header() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let request = download_request(&id);
    let unavailable = protocol::failure("backup_unavailable");
    assert_eq!(
        call("backup.download", json!({"backup_id":id})),
        protocol::failure("unknown_method")
    );
    for params in [
        json!({"backup_id":"../file"}),
        json!({"backup_id":id,"path":"file"}),
        json!({"backup_id":null}),
    ] {
        let invalid = format!(
            "{}\n",
            json!({"version":2,"method":"backup.download","params":params})
        );
        assert_eq!(
            exchange(invalid.as_bytes()).await,
            protocol::failure("invalid_params")
        );
    }
    let dir = layout::territory_backups_dir();
    let other = "20000101-000000-00000000";
    fs::hard_link(&path, dir.join(format!("{other}.lkb"))).unwrap();
    assert_eq!(
        exchange(download_request(other).as_bytes()).await,
        unavailable
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let moved = work.0.join("moved");
    fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(moved.join(path.file_name().unwrap()), &path).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
    fs::remove_file(&path).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
    fs::create_dir(&path).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
    fs::remove_dir(&path).unwrap();
    let file = crate::backup::lkb::create_file_mode(&path, 0o600).unwrap();
    file.set_len(2 << 20).unwrap();
    assert_eq!(exchange(request.as_bytes()).await, unavailable);
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn listed_backup_is_rechecked_after_directory_replacement_or_deletion() {
    use crate::deployment::{root::normalize_install_root, state};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let installed = crate::commands::backup::tests::fake_install(&root.canonical);
    state::write_state(&root, &installed).unwrap();
    let list = || call("backup.list", json!({}));
    assert_eq!(list()["result"]["total"], 0);
    let (id, path) = local_backup(&work.0);
    assert_eq!(list()["result"]["backups"][0]["backup_id"], id);
    let dir = layout::territory_backups_dir();
    let moved = work.0.join("moved");
    fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    let unavailable = protocol::failure("backup_unavailable");
    assert_eq!(list(), unavailable);
    assert_eq!(
        exchange(download_request(&id).as_bytes()).await,
        unavailable
    );
    assert_eq!(call("backup.restore", json!({"backup_id":id})), unavailable);
    assert!(crate::workflows::restore::read_backup_file(&path).is_err());
    assert!(crate::commands::backup::delete_backup(&root, &id).is_err());
    let external = moved.join(path.file_name().unwrap());
    assert!(crate::workflows::restore::read_backup_file(&external).is_ok());

    fs::remove_file(&dir).unwrap();
    fs::rename(moved, dir).unwrap();
    assert_eq!(list()["result"]["backups"][0]["backup_id"], id);
    crate::commands::backup::delete_backup(&root, &id).unwrap();
    assert_eq!(
        exchange(download_request(&id).as_bytes()).await,
        unavailable
    );
    assert_eq!(list()["result"]["total"], 0);
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn download_preserves_damaged_body_but_restore_rejects_it() {
    use crate::deployment::{root::normalize_install_root, state};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let installed = crate::commands::backup::tests::fake_install(&root.canonical);
    state::write_state(&root, &installed).unwrap();
    let (id, path) = local_backup(&work.0);
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    let (_stop, stopped) = watch::channel(());
    let (mut reader, task) = begin_download(&id, bytes.len() as u64, stopped).await;
    let mut received = Vec::new();
    reader.read_to_end(&mut received).await.unwrap();
    task.await.unwrap().unwrap();
    assert!(received == bytes);
    assert!(crate::backup::lkb::verify_lkb_contents(&received).is_err());
    assert_eq!(
        call("backup.restore", json!({"backup_id":id})),
        protocol::failure("backup_unavailable")
    );
}

#[tokio::test]
async fn slow_downloads_leave_control_available_and_release_slots_on_disconnect_or_stop() {
    let (_fixture, restore) = ops::tests::pending_socket_restore();
    let (id, path) = local_backup(layout::lkit_territory());
    let size = path.metadata().unwrap().len();
    let (stop, stopped) = watch::channel(());
    let (first, first_task) = begin_download(&id, size, stopped.clone()).await;
    let (_second, second_task) = begin_download(&id, size, stopped.clone()).await;
    assert_eq!(
        exchange(download_request(&id).as_bytes()).await,
        protocol::failure("busy")
    );
    let request = |method: &str| {
        format!(
            "{}\n",
            json!({"version":1,"method":method,"params":{"operation_id":restore.id}})
        )
    };
    assert_eq!(
        exchange(request("operation.status").as_bytes()).await["result"]["status"],
        "awaiting_confirmation"
    );
    let reply = exchange(request("backup.confirm").as_bytes()).await;
    assert_eq!(reply["success"], true, "{reply}");
    let queued = ops::read(reply["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(queued.kind, ops::Kind::NetworkConfirm);
    assert_eq!(queued.network_transaction, restore.transaction_id);
    assert_eq!(queued.status, Status::Queued);
    assert_eq!(
        call("backup.list", json!({}))["error"]["code"],
        "not_installed"
    );
    drop(first);
    assert!(
        timeout(Duration::from_secs(2), first_task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let (_third, third_task) = begin_download(&id, size, stopped).await;
    drop(stop);
    for task in [second_task, third_task] {
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn download_times_out_only_after_thirty_seconds_without_progress() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let (_stop, stopped) = watch::channel(());
    tokio::time::pause();
    let (mut reader, mut task) = begin_download(&id, path.metadata().unwrap().len(), stopped).await;
    // Wait for body bytes before advancing virtual time.
    reader.read_u8().await.unwrap();
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(20)).await;
        reader.read_exact(&mut [0; 4096]).await.unwrap();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
    }
    // A bare await would let the paused clock auto-advance to any deadline.
    assert!(timeout(Duration::from_secs(29), &mut task).await.is_err());
    let result = timeout(Duration::from_secs(2), task)
        .await
        .expect("download still running after 31 idle seconds")
        .unwrap();
    assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
}

#[cfg(feature = "test-support")]
mod uploads;
