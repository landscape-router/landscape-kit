use super::super::{self as ops, Status, maintenance};
use super::*;
use serde_json::{Value, json};

use api::test_router;
use ops::layout;
use server::serve;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn http(method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} /v1{path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

async fn send_request(files: upload::Registry, bytes: &[u8]) -> (u16, Value) {
    let (mut client, server) = tokio::io::duplex(32768);
    let (_stop, stopped) = watch::channel(());
    let task = tokio::spawn(serve(server, test_router(files, stopped)));
    client.write_all(bytes).await.unwrap();
    let mut raw = String::new();
    client.read_to_string(&mut raw).await.unwrap();
    task.await.unwrap();
    let (headers, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("{raw}"));
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (
        status,
        serde_json::from_str(body).unwrap_or_else(|_| panic!("{raw}")),
    )
}

async fn exchange(bytes: &[u8]) -> Value {
    send_request(upload::Registry::default(), bytes).await.1
}

// Some fixtures drive the synchronous worker and some already own a runtime.
fn blocking_http(files: &upload::Registry, method: &str, path: &str, body: Value) -> Value {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let body = if body.is_null() {
                    String::new()
                } else {
                    body.to_string()
                };
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(send_request(
                        files.clone(),
                        http(method, path, &body).as_bytes(),
                    ))
                    .1
            })
            .join()
            .unwrap()
    })
}

fn call(method: &str, path: &str, body: Value) -> Value {
    blocking_http(&upload::Registry::default(), method, path, body)
}

#[tokio::test]
async fn only_versioned_http_routes_and_bounded_named_parameters_are_accepted() {
    let info = exchange(http("GET", "/info", "").as_bytes()).await;
    assert_eq!(info["protocol_version"], 1);
    assert_eq!(info["max_upload_bytes"], upload::MAX_SIZE);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("uploads"))
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("frontend"))
    );
    for (req, status) in [
        (http("GET", "/info", "").replace("/v1/", "/v2/"), 404),
        (http("GET", "/state", "").replace("/v1/", "/"), 404),
        (http("POST", "/info", "{}"), 405),
        (http("POST", "/backups", "{"), 400),
        (
            http("POST", "/backups", &"x".repeat(MAX_REQUEST as usize + 1)),
            413,
        ),
        (
            http("POST", "/backups", r#"{"remark":"x","remark":"y"}"#),
            400,
        ),
    ] {
        let (code, reply) = send_request(Default::default(), req.as_bytes()).await;
        assert_eq!(code, status, "{reply}");
        assert!(reply["error"]["code"].is_string());
    }
}

#[tokio::test(start_paused = true)]
async fn idle_client_is_disconnected() {
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(
        server,
        test_router(Default::default(), watch::channel(()).1),
    ));
    client.write_all(b"GET /v1").await.unwrap();
    timeout(IO_TIMEOUT * 2, task).await.unwrap().unwrap();
}

#[test]
fn rejects_unknown_fields_and_unsafe_inputs() {
    for (path, params) in [
        ("/service/restart", json!({"name":"other"})),
        ("/service/restart", json!({"service":"other"})),
        ("/service/restart", json!({"confirm_drift":"bad"})),
        ("/service/restart", json!([])),
        ("/service/restart", json!({"confirm_drift":null})),
        (
            "/backups/20261228-120000-1234abcd/restore",
            json!({"confirm_drift":true}),
        ),
        (
            "/backups/20261228-120000-1234abcd/restore",
            json!({"confirm_drift":"bad"}),
        ),
        (
            "/backups/20261228-120000-1234abcd/restore",
            json!({"file":"/tmp/foreign.lkb"}),
        ),
        ("/backups", json!({"remark":null})),
        ("/backups", json!({"remark":"a\nb"})),
        ("/backups", json!({"remark":"a".repeat(257)})),
        (
            "/upgrade/apply",
            json!({"plan_id":"f".repeat(64),"allow_no_backup":true}),
        ),
    ] {
        assert_eq!(
            call("POST", path, params),
            protocol::failure("invalid_params"),
            "{path}"
        );
    }
    for (method, path) in [
        ("GET", "/backups?offset=null"),
        ("GET", "/operations/..%2Fprivate"),
        ("DELETE", "/backups/..%2Fetc"),
    ] {
        assert_eq!(
            call(method, path, Value::Null),
            protocol::failure("invalid_params")
        );
    }
}

#[test]
fn maintenance_is_durable_private_and_never_replayed() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    assert!(socket_path().starts_with(&work.0));
    assert_eq!(
        call("POST", "/service/restart", json!({})),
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
    let path = format!("/operations/{}", queued.id);
    let status = call("GET", &path, Value::Null);
    assert_eq!(status["status"], "queued");
    assert!(!status.to_string().contains("private text"));
    assert!(!status.to_string().contains(&work.0.display().to_string()));
    assert_eq!(
        call("POST", &format!("{path}/confirm"), json!({})),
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
        call("GET", "/operations", Value::Null)["operations"][0],
        call("GET", &path, Value::Null)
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
    let request = http("POST", "/backups", r#"{"remark":"测试"}"#)
        .replace("Host: localhost", "Host: localhost\r\nAccept-Language: zh");
    let queued = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(exchange(request.as_bytes()));
    let id = queued["operation_id"].as_str().unwrap();
    assert_eq!(
        ops::read(id).unwrap().language,
        Some(crate::i18n::Language::Zh)
    );
    assert!(ops::process_one(&runtime).unwrap());
    let receipt = ops::read(id).unwrap();
    assert_eq!(receipt.status, Status::Succeeded, "{:?}", receipt.message);
    let status = call("GET", &format!("/operations/{}", id), Value::Null);
    let backup_id = status["backup_id"].as_str().unwrap();
    let rows = call("GET", "/backups", Value::Null);
    assert_eq!(rows["backups"][0]["backup_id"], backup_id);
    assert_eq!(rows["backups"][0]["remark"], "测试");
    let path = layout::territory_backups_dir().join(format!("{backup_id}.lkb"));
    let (digest, size) = crate::release::artifacts::hash_file(&path).unwrap();
    assert_eq!(rows["backups"][0]["size"], size);
    for mode in ["show", "verify"] {
        let detail = call(
            "GET",
            &format!("/local/backups/{backup_id}/{mode}"),
            Value::Null,
        );
        assert_eq!(detail["metadata"]["backup_id"], backup_id);
        assert_eq!(detail["sha256"], digest);
        assert_eq!(detail["size"], size);
        assert!(detail["metadata_bytes"].as_u64().unwrap() > 0);
    }
    let review = call(
        "GET",
        &format!("/local/backups/{backup_id}/review"),
        Value::Null,
    );
    assert_eq!(review["confirmation"]["Ok"]["mode"], "restore", "{review}");
    assert_eq!(
        review["confirmation"]["Ok"]["request"]["backup_sha256"], digest,
        "{review}"
    );
    assert_eq!(
        review["confirmation"]["Ok"]["request"]["backup_id"],
        backup_id
    );
    // Trial activation can switch current before committing the new state.
    let current = root.canonical.join("current");
    let original = fs::read_link(&current).unwrap();
    fs::create_dir_all(root.canonical.join("releases/2.0.0")).unwrap();
    fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink("releases/2.0.0", &current).unwrap();
    assert!(protocol::installation().is_err());
    for mode in ["full", "metadata"] {
        let local = call("GET", &format!("/local/backups/{mode}"), Value::Null);
        assert_eq!(local[0]["name"], format!("{backup_id}.lkb"));
        assert_eq!(local[0]["metadata"]["remark"], "测试");
        assert_eq!(local[0]["size"], size);
        assert_eq!(local[0]["metadata"]["backup_id"], backup_id);
    }
    fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink(original, &current).unwrap();
    let restore = call("POST", &format!("/backups/{backup_id}/restore"), json!({}));
    assert!(restore.get("error").is_none(), "{restore}");
    let restored = ops::cancel(restore["operation_id"].as_str().unwrap()).unwrap();
    let request = restored.restore.unwrap();
    assert_eq!(request.backup_id, backup_id);
    assert!(!request.allow_no_backup);
    assert_eq!(request.backup_sha256.len(), 64);
    let restart = call("POST", "/service/restart", json!({}));
    let restart_id = restart["operation_id"].as_str().unwrap();
    installed.last_transaction_id = Some(uuid::Uuid::now_v7().to_string());
    state::write_state(&root, &installed).unwrap();
    assert!(ops::process_one(&runtime).unwrap());
    let receipt = ops::read(restart_id).unwrap();
    assert_eq!(receipt.status, Status::Failed);
    assert!(receipt.message.unwrap().contains("installation changed"));
    let blocked = call("DELETE", &format!("/backups/{backup_id}"), Value::Null);
    let transaction = layout::territory_transactions_dir().join("bad.json");
    fs::create_dir_all(transaction.parent().unwrap()).unwrap();
    fs::write(&transaction, b"{").unwrap();
    assert_eq!(
        call("POST", "/backups", json!({})),
        protocol::failure("corrupted_transaction")
    );
    assert!(ops::process_one(&runtime).unwrap());
    let failed = ops::read(blocked["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(failed.exit_code, Some(6));
    assert!(path.is_file());
    fs::remove_file(transaction).unwrap();
    let deleted = call("DELETE", &format!("/backups/{backup_id}"), Value::Null);
    assert!(ops::process_one(&runtime).unwrap());
    assert_eq!(
        ops::read(deleted["operation_id"].as_str().unwrap())
            .unwrap()
            .status,
        Status::Succeeded
    );
    assert_eq!(call("GET", "/backups", Value::Null)["total"], 0);
}

#[test]
fn restart_rejects_corrupt_state_before_queueing() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0);
    let path = layout::territory_state_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{").unwrap();
    let restart = || call("POST", "/service/restart", json!({}));
    assert_eq!(restart(), protocol::failure("corrupted_state"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(restart(), protocol::failure("installation_unavailable"));
    assert!(ops::list().unwrap().is_empty());
}

#[test]
fn management_responses_without_an_installation_or_operations() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    assert_eq!(
        call("GET", "/operations", Value::Null),
        json!({"operations":[]})
    );
    let op = "/operations/019b0192-7320-7e46-a6b5-ca6516f88c15";
    assert_eq!(
        call("GET", op, Value::Null),
        protocol::failure("operation_not_found")
    );
    for action in ["confirm", "rollback"] {
        assert_eq!(
            call("POST", &format!("{op}/{action}"), json!({})),
            protocol::failure("operation_not_found")
        );
    }
    for (method, path, params) in [
        ("POST", "/service/restart", json!({})),
        ("GET", "/backups?offset=0", Value::Null),
        ("POST", "/backups", json!({"remark":"维护前"})),
        ("DELETE", "/backups/20261228-120000-1234abcd", Value::Null),
        (
            "POST",
            "/backups/20261228-120000-1234abcd/restore",
            json!({}),
        ),
        ("GET", "/upgrade/check", Value::Null),
        ("POST", "/upgrade/apply", json!({"plan_id":"a".repeat(64)})),
    ] {
        assert_eq!(
            call(method, path, params),
            protocol::failure("not_installed"),
            "{path}"
        );
    }
}

#[test]
fn retained_backups_are_accessible_and_reviewable_for_bootstrap_without_installation() {
    use crate::network::config::{LandscapeInit, NetworkMode, NetworkPlan, SelectedInterface};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    // No install-state.json exists, yet local backup list is empty rather than not_installed.
    for mode in ["full", "metadata"] {
        assert_eq!(
            call("GET", &format!("/local/backups/{mode}"), Value::Null),
            json!([])
        );
    }
    let plan = NetworkPlan {
        mode: NetworkMode::WanDhcp { wan: "eth0".into() },
        selected_macs: vec![SelectedInterface {
            name: "eth0".into(),
            mac: "02:01:02:03:04:05".into(),
        }],
    };
    let init = toml::to_string(
        &LandscapeInit::new(&semver::Version::new(1, 2, 3), "admin", "secret", &plan).unwrap(),
    )
    .unwrap();
    fs::create_dir(work.0.join("static")).unwrap();
    fs::write(work.0.join("static/index.html"), "hello").unwrap();
    fs::create_dir(work.0.join("geo_tmp")).unwrap();
    fs::write(work.0.join("binary"), crate::package::tests::host_elf()).unwrap();
    let bootstrap_ref = crate::backup::lkb::create_backup_with_backend(
        &layout::territory_backups_dir(),
        &semver::Version::new(1, 2, 3),
        std::env::consts::ARCH,
        &work.0.join("binary"),
        &init,
        &work.0.join("static"),
        &work.0.join("geo_tmp"),
        "retained",
        false,
        None,
        Some(&plan.selected_macs),
        None,
    )
    .unwrap();
    let id = bootstrap_ref.backup_id;
    let path = layout::territory_backups_dir().join(format!("{id}.lkb"));
    let (digest, size) = crate::release::artifacts::hash_file(&path).unwrap();

    for mode in ["full", "metadata"] {
        let rows = call("GET", &format!("/local/backups/{mode}"), Value::Null);
        assert_eq!(rows[0]["name"], format!("{id}.lkb"));
        assert_eq!(rows[0]["metadata"]["backup_id"], id);
        assert_eq!(rows[0]["size"], size);
    }
    for mode in ["show", "verify"] {
        let detail = call("GET", &format!("/local/backups/{id}/{mode}"), Value::Null);
        assert_eq!(detail["metadata"]["backup_id"], id);
        assert_eq!(detail["sha256"], digest);
        assert_eq!(detail["size"], size);
    }
    let review = call("GET", &format!("/local/backups/{id}/review"), Value::Null);
    assert_eq!(review["metadata"]["backup_id"], id);
    assert_eq!(
        review["confirmation"]["Ok"]["mode"], "bootstrap",
        "{review}"
    );
    assert_eq!(review["confirmation"]["Ok"]["sha256"], digest);
    assert_eq!(review["confirmation"]["Ok"]["version"], "1.2.3");
    assert_eq!(
        review["confirmation"]["Ok"]["network"]["selected_macs"][0]["mac"],
        "02:01:02:03:04:05"
    );

    // A retained backup without MAC evidence still passes integrity checks,
    // while review reports why bootstrap cannot use it.
    let plain = work.0.join("plain");
    fs::create_dir(&plain).unwrap();
    let (no_evidence_id, _) = local_backup(&plain);
    let review = call(
        "GET",
        &format!("/local/backups/{no_evidence_id}/review"),
        Value::Null,
    );
    assert_eq!(review["metadata"]["backup_id"], no_evidence_id);
    assert!(review["confirmation"]["Err"].is_string(), "{review}");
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
        run(call("POST", "/service/restart", json!({}))).status,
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
        run(call("POST", "/service/restart", json!({}))).status,
        Status::Failed
    );
    fs::write(&origin, &definition).unwrap();
    assert!(manager.lifecycle_calls().is_empty());
    let receipt = run(call("POST", "/service/restart", json!({})));
    assert_eq!(receipt.status, Status::Succeeded, "{:?}", receipt.message);
    assert_eq!(
        manager.lifecycle_calls(),
        [format!("restart:{}", manager.service_name(router))]
    );

    fs::write(&binary, b"replacement one").unwrap();
    let warning = call("POST", "/service/restart", json!({}));
    assert_eq!(warning["error"]["code"], "confirmation_required");
    let approval = json!({"confirm_drift":warning["error"]["confirmation_id"]});
    let queued = call("POST", "/service/restart", approval.clone());
    fs::write(&binary, b"replacement two").unwrap();
    assert_eq!(
        call("POST", "/service/restart", approval),
        protocol::failure("plan_changed")
    );
    assert_eq!(run(queued).status, Status::Failed);
    let warning = call("POST", "/service/restart", json!({}));
    let approval = json!({"confirm_drift":warning["error"]["confirmation_id"]});
    assert_eq!(
        run(call("POST", "/service/restart", approval.clone())).status,
        Status::Succeeded
    );
    let queued = call("POST", "/service/restart", approval);
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(run(queued).status, Status::Failed);
    let rejects = || {
        assert_eq!(
            call("POST", "/service/restart", json!({})),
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
    let request = http("GET", "/upgrade/check", "");
    let check = request.as_bytes();
    let preview = exchange(check).await;
    assert_eq!(
        preview["target_version"],
        "1.2.4",
        "{preview} {:?}",
        repo.request_paths()
    );
    let apply = http(
        "POST",
        "/upgrade/apply",
        &json!({"plan_id":preview["plan_id"]}).to_string(),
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
        let task = tokio::spawn(serve(
            server,
            test_router(Default::default(), stopped.clone()),
        ));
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
        call("GET", &format!("/operations/{}", op.id), Value::Null)["status"],
        "queued"
    );
    drop(stop);
    for (_client, task) in clients {
        timeout(Duration::from_secs(2), task)
            .await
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
        call("GET", "/backups", Value::Null)["backups"][0]["drifted_at_backup"],
        true
    );
    let warn = || call("POST", &format!("/backups/{id}/restore"), json!({}));
    let approve = |w: &Value| {
        call(
            "POST",
            &format!("/backups/{id}/restore"),
            json!({"confirm_drift":w["error"]["confirmation_id"]}),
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
    let page = rt.block_on(exchange(http("GET", "/backups", "").as_bytes()));
    assert_eq!(page["total"], 52);
    assert!(page.to_string().len() > MAX_REQUEST as usize);
    let rows = page["backups"].as_array().unwrap();
    assert_eq!(rows.len(), 50);
    assert!(rows.iter().all(|r| {
        r["metadata_available"] == true && r["drifted_at_backup"].is_null() && r["size"].is_u64()
    }));
    let next = call("GET", "/backups?offset=50", Value::Null);
    assert_eq!(next["backups"][0]["backup_id"], meta.backup_id);
    assert_eq!(
        next["backups"][1],
        json!({"metadata_available":false,"backup_id":null,"size":null})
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
    http("GET", &format!("/backups/{id}/download"), "")
}

async fn begin_download(
    id: &str,
    size: u64,
    stopped: watch::Receiver<()>,
) -> (BufReader<tokio::io::DuplexStream>, JoinHandle<()>) {
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve(server, test_router(Default::default(), stopped)));
    let request = download_request(id);
    let (start, end) = request.as_bytes().split_at(10);
    client.write_all(start).await.unwrap();
    tokio::task::yield_now().await;
    client.write_all(end).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut header = String::new();
    while !header.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut header).await.unwrap(), 0, "{header}");
    }
    assert!(header.starts_with("HTTP/1.1 200 "), "{header}");
    assert!(header.contains("content-type: application/octet-stream"));
    assert!(header.contains("cache-control: no-store"));
    assert!(header.contains(&format!("content-length: {size}\r\n")));
    assert!(header.contains(&format!(
        "content-disposition: attachment; filename=\"{id}.lkb\""
    )));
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
    task.await.unwrap();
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
    task.await.unwrap();
    assert!(bytes.len() < original.len() && original.starts_with(&bytes));
}

#[tokio::test]
async fn download_rejects_invalid_or_unsafe_backups_before_sending_the_header() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let request = download_request(&id);
    let unavailable = protocol::failure("backup_unavailable");
    for invalid in ["..%2Ffile", "invalid", "null"] {
        assert_eq!(
            exchange(download_request(invalid).as_bytes()).await,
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
    let list = || call("GET", "/backups", Value::Null);
    assert_eq!(list()["total"], 0);
    let (id, path) = local_backup(&work.0);
    assert_eq!(list()["backups"][0]["backup_id"], id);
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
    assert_eq!(
        call("POST", &format!("/backups/{id}/restore"), json!({})),
        unavailable
    );
    assert!(crate::workflows::restore::read_backup_file(&path).is_err());
    assert!(crate::commands::backup::delete_backup(&root, &id).is_err());
    let external = moved.join(path.file_name().unwrap());
    assert!(crate::workflows::restore::read_backup_file(&external).is_ok());

    fs::remove_file(&dir).unwrap();
    fs::rename(moved, dir).unwrap();
    assert_eq!(list()["backups"][0]["backup_id"], id);
    crate::commands::backup::delete_backup(&root, &id).unwrap();
    assert_eq!(
        exchange(download_request(&id).as_bytes()).await,
        unavailable
    );
    assert_eq!(list()["total"], 0);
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
    task.await.unwrap();
    assert!(received == bytes);
    assert!(crate::backup::lkb::verify_lkb_contents(&received).is_err());
    for mode in ["show", "verify", "review"] {
        assert_eq!(
            call("GET", &format!("/local/backups/{id}/{mode}"), Value::Null),
            protocol::failure("backup_unavailable")
        );
    }
    assert_eq!(
        call("POST", &format!("/backups/{id}/restore"), json!({})),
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
    let op = format!("/operations/{}", restore.id);
    assert_eq!(
        exchange(http("GET", &op, "").as_bytes()).await["status"],
        "awaiting_confirmation"
    );
    let reply = exchange(http("POST", &format!("{op}/confirm"), "{}").as_bytes()).await;
    assert!(reply.get("error").is_none(), "{reply}");
    let queued = ops::read(reply["operation_id"].as_str().unwrap()).unwrap();
    assert_eq!(queued.kind, ops::Kind::NetworkConfirm);
    assert_eq!(queued.network_transaction, restore.transaction_id);
    assert_eq!(queued.status, Status::Queued);
    assert_eq!(
        call("GET", "/backups", Value::Null)["error"]["code"],
        "not_installed"
    );
    drop(first);
    timeout(Duration::from_secs(2), first_task)
        .await
        .unwrap()
        .unwrap();
    let (_third, third_task) = begin_download(&id, size, stopped).await;
    drop(stop);
    for task in [second_task, third_task] {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    assert_eq!(download::TRANSFERS.available_permits(), 2);
}

#[tokio::test]
async fn download_times_out_only_after_thirty_seconds_without_progress() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let (id, path) = local_backup(&work.0);
    let (_stop, stopped) = watch::channel(());
    let (mut reader, mut task) = begin_download(&id, path.metadata().unwrap().len(), stopped).await;
    // Start virtual time only once the first file read has actually finished.
    reader.read_u8().await.unwrap();
    tokio::time::pause();
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(20)).await;
        // Do not let Tokio jump to the idle deadline while Hyper is waiting
        // for a real file read. Drain more than the buffered bytes and pipe
        // capacity so each iteration requires a fresh server write.
        tokio::time::resume();
        timeout(Duration::from_secs(3), reader.read_exact(&mut [0; 8193]))
            .await
            .unwrap()
            .unwrap();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        tokio::time::pause();
    }
    // A bare await would let the paused clock auto-advance to any deadline.
    assert!(timeout(Duration::from_secs(29), &mut task).await.is_err());
    timeout(Duration::from_secs(2), task)
        .await
        .expect("download still running after 31 idle seconds")
        .unwrap();
}

#[cfg(feature = "test-support")]
mod uploads;

#[test]
fn config_views_hide_secrets_and_language_does_not_invalidate_proxy_edits() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let empty = call("GET", "/config", Value::Null);
    assert_eq!(empty["ui"], json!({"language":null}));
    assert_eq!(empty["proxy"]["mode"], "environment");
    assert!(!layout::territory_config_file().exists());
    std::fs::create_dir_all(layout::lkit_territory()).unwrap();
    let path = layout::territory_config_file();
    std::fs::write(
        &path,
        r#"ui = { language = "en", other = 1 }
[flare]
psk = "unrelated-secret"
[proxy]
all = "http://proxy-user:password@[::1]:7890/" # keep endpoint note
custom = "keep"
"#,
    )
    .unwrap();
    let overview = call("GET", "/config", Value::Null);
    let proxy = &overview["proxy"];
    assert_eq!(
        proxy["all"],
        json!({"url":"http://[::1]:7890","authenticated":true})
    );
    assert_eq!(proxy, &call("GET", "/config/proxy", Value::Null));
    for secret in ["proxy-user", "password", "unrelated-secret", "custom"] {
        assert!(!overview.to_string().contains(secret));
    }
    for lang in ["zh", "en", "zh"] {
        let ui = json!({"language":lang});
        assert_eq!(call("PUT", "/config/ui", ui.clone()), ui);
        assert_eq!(call("GET", "/config/ui", Value::Null), ui);
    }
    let view: crate::deployment::config::preferences::ProxyView =
        serde_json::from_value(proxy.clone()).unwrap();
    let mut draft = view.draft();
    draft.no_proxy.push("example.org".into());
    let body = serde_json::to_value(view.changes(&draft)).unwrap();
    assert_eq!(
        body,
        json!({"revision":proxy["revision"],"no_proxy":["example.org"]})
    );
    let updated = call("PATCH", "/config/proxy", body);
    assert_eq!(updated["all"], proxy["all"]);
    assert_eq!(updated["no_proxy"], json!(["example.org"]));
    let text = std::fs::read_to_string(&path).unwrap();
    for retained in [
        "other = 1",
        "proxy-user:password",
        "# keep endpoint note",
        "unrelated-secret",
        "custom = \"keep\"",
    ] {
        assert!(text.contains(retained));
    }
    let changed = call(
        "PATCH",
        "/config/proxy",
        json!({"revision":updated["revision"],"all":"http://new:secret@[::1]:7890"}),
    );
    assert_eq!(changed["all"], updated["all"]);
    assert_ne!(changed["revision"], updated["revision"]);
    assert!(!changed.to_string().contains("secret"));
    let removed = call(
        "PATCH",
        "/config/proxy",
        json!({"revision":changed["revision"],"mode":"direct","all":null}),
    );
    assert_eq!(removed["mode"], "direct");
    assert!(removed["all"].is_null());
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("new:secret")
    );
}

#[tokio::test]
async fn config_concurrent_proxy_edits_have_one_winner() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let view = exchange(http("GET", "/config/proxy", "").as_bytes()).await;
    let save = async |port: u16| {
        let body = json!({"revision":view["revision"],"mode":"manual","https":format!("http://localhost:{port}")});
        send_request(
            Default::default(),
            http("PATCH", "/config/proxy", &body.to_string()).as_bytes(),
        )
        .await
    };
    let (a, b) = tokio::join!(save(3001), save(3002));
    let (winner, stale) = if a.0 == 200 { (a, b) } else { (b, a) };
    assert_eq!(winner.0, 200);
    assert_eq!(stale, (409, protocol::failure("config_changed")));
    assert_eq!(
        winner.1,
        exchange(http("GET", "/config/proxy", "").as_bytes()).await
    );
}

#[tokio::test]
async fn config_rejects_bad_input_without_echoing_or_writing_it() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let view = exchange(http("GET", "/config/proxy", "").as_bytes()).await;
    let rev = &view["revision"];
    for (method, path, body, status) in [
        ("PUT", "/config/ui", json!({"language":"de"}), 400),
        (
            "PUT",
            "/config/ui",
            json!({"language":"en","psk":"secret"}),
            400,
        ),
        ("PATCH", "/config/proxy", json!({"mode":"direct"}), 400),
        (
            "PATCH",
            "/config/proxy",
            json!({"revision":rev,"mode":null}),
            400,
        ),
        (
            "PATCH",
            "/config/proxy",
            json!({"revision":rev,"no_proxy":null}),
            400,
        ),
        (
            "PATCH",
            "/config/proxy",
            json!({"revision":rev,"mode":"manual"}),
            422,
        ),
        (
            "PATCH",
            "/config/proxy",
            json!({"revision":rev,"all":"ftp://user:secret@host"}),
            422,
        ),
        (
            "PATCH",
            "/config/proxy",
            json!({"revision":rev,"no_proxy":["user:secret@host"]}),
            422,
        ),
    ] {
        let result = send_request(
            Default::default(),
            http(method, path, &body.to_string()).as_bytes(),
        )
        .await;
        assert_eq!(result.0, status);
        assert!(!result.1.to_string().contains("secret"));
    }
    let path = layout::territory_config_file();
    assert!(!path.exists());
    std::fs::write(&path, "[proxy]\nall = 'secret").unwrap();
    for route in ["/config", "/config/proxy"] {
        assert_eq!(
            exchange(http("GET", route, "").as_bytes()).await,
            protocol::failure("config_unavailable")
        );
    }
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "[proxy]\nall = 'secret"
    );
}

#[test]
fn config_flare_credentials_and_revisions_are_isolated() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let view = call("GET", "/config/flare", Value::Null);
    assert_eq!(view["public_discovery"], true);
    let patch = |body| call("PATCH", "/config/flare", body);
    let private = patch(
        json!({"revision":view["revision"],"public_discovery":false,"psk":"a-secret-psk","token":"a-secret-token","forward_ports":[22,443],"devices":{"mode":"include","names":["lan0"]}}),
    );
    assert_eq!(private["psk_set"], true);
    assert_eq!(private["token_set"], true);
    assert_eq!(private, call("GET", "/config/flare", Value::Null));
    assert!(!private.to_string().contains("secret"));
    assert_eq!(
        call("POST", "/config/flare/psk", json!({})),
        json!({"psk":"a-secret-psk","revision":private["revision"]})
    );
    assert_eq!(
        call("GET", "/config/flare/psk", Value::Null),
        protocol::failure("method_not_allowed")
    );
    call("PUT", "/config/ui", json!({"language":"zh"}));
    let next = patch(json!({"revision":private["revision"],"psk":"another-secret-psk"}));
    assert_ne!(next["revision"], private["revision"]);
    assert_eq!(next["forward_ports"], json!([22, 443]));
    assert_eq!(
        patch(json!({"revision":private["revision"],"enabled":false})),
        protocol::failure("config_changed")
    );
    let cleared = patch(json!({"revision":next["revision"],"public_discovery":true,"token":null}));
    assert_eq!(cleared["psk_set"], false);
    assert_eq!(cleared["token_set"], false);
    assert!(
        !std::fs::read_to_string(layout::territory_config_file())
            .unwrap()
            .contains("secret")
    );
}

#[tokio::test]
async fn config_flare_rejects_invalid_edits_without_writing() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let v = exchange(http("GET", "/config/flare", "").as_bytes()).await;
    for (mut body, status) in [
        (json!({"enabled":null}), 400),
        (json!({"psk_set":true}), 400),
        (json!({"devices":[]}), 400),
        (json!({"devices":"any"}), 400),
        (json!({"public_discovery":false}), 422),
        (json!({"public_discovery":false,"psk":"short"}), 422),
        (json!({"public_discovery":true,"psk":"a-secret-psk"}), 422),
        (json!({"forward_ports":[]}), 422),
        (json!({"forward_ports":[0]}), 422),
        (json!({"forward_ports":vec![80;651]}), 422),
        (
            json!({"devices":{"mode":"include","names":["bad/name"]}}),
            422,
        ),
        (json!({"token":""}), 422),
        (json!({"token":"   "}), 422),
        (json!({"token":"bad\ntoken"}), 422),
        (json!({"token":"x".repeat(257)}), 422),
        (json!({"ethertype":42}), 422),
        (json!({"mac":"secret"}), 422),
    ] {
        body["revision"] = v["revision"].clone();
        let (code, reply) = send_request(
            Default::default(),
            http("PATCH", "/config/flare", &body.to_string()).as_bytes(),
        )
        .await;
        assert_eq!(code, status);
        assert!(!reply.to_string().contains("secret"));
    }
    assert!(!layout::territory_config_file().exists());
}

#[test]
fn config_sources_merge_independent_edits_and_reject_partial_conflicts() {
    use crate::deployment::{config, legality};
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let path = layout::territory_config_file();
    let get = || call("GET", "/config/sources", Value::Null);
    let save = |body| call("PATCH", "/config/sources", body);
    let initial = get();
    assert_eq!(initial, call("GET", "/config", Value::Null)["sources"]);
    assert_eq!(initial["repository"]["location"], "ThisSeanZhang/landscape");
    assert_eq!(initial["verification"]["auto_probe"], true);
    assert!(!path.exists());
    assert!(legality::probe_enabled(false));
    assert!(!legality::probe_enabled(true));
    std::fs::create_dir_all(layout::lkit_territory()).unwrap();
    std::fs::write(
        &path,
        r#"schema_version = 1
repository = {kind="github", location="ThisSeanZhang/landscape", extra=17}
[verification]
extra = "keep"
[proxy]
mode = "direct" # preserve
"#,
    )
    .unwrap();
    let mut repo = initial["repository"].clone();
    repo["kind"] = json!("http");
    repo["location"] = json!("https://example.org/releases");
    let first = save(json!({"repository":repo}));
    assert_eq!(
        first["repository"]["location"],
        "https://example.org/releases/"
    );
    assert_eq!(first["verification"], initial["verification"]);
    let mut verification = initial["verification"].clone();
    verification["auto_probe"] = json!(false);
    let second = save(json!({"verification":verification}));
    assert_eq!(second["repository"], first["repository"]);
    assert_eq!(second["verification"]["auto_probe"], false);
    assert!(!legality::probe_enabled(false));
    assert_eq!(get(), second);
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(
        before.contains("extra=17")
            && before.contains("extra = \"keep\"")
            && before.contains("# preserve")
    );
    let mut updated = second["repository"].clone();
    updated["location"] = json!("https://another.example.org");
    assert_eq!(
        save(json!({"repository":updated,"verification":verification})),
        protocol::failure("config_changed")
    );
    assert_eq!(
        save(json!({"repository":repo})),
        protocol::failure("config_changed")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let mut both = second;
    both["repository"]["kind"] = json!("github");
    both["repository"]["location"] = json!("example/project");
    both["verification"]["auto_probe"] = json!(true);
    let latest = save(both);
    assert_eq!(latest["repository"]["location"], "example/project");
    assert_eq!(
        config::load_repository().unwrap().unwrap().location,
        "example/project"
    );
    assert!(legality::probe_enabled(false));
    assert!(!legality::probe_enabled(true));
    assert_eq!(get(), latest);
}

#[tokio::test]
async fn config_sources_reject_invalid_requests_without_writes_or_secrets() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let path = layout::territory_config_file();
    let view = exchange(http("GET", "/config/sources", "").as_bytes()).await;
    let r = &view["repository"]["revision"];
    let v = &view["verification"]["revision"];
    for (body, status) in [
        (json!({}), 400),
        (json!({"repository":null}), 400),
        (json!({"repository":[r,"github","owner/repo"]}), 400),
        (json!({"verification":[v,false]}), 400),
        (json!({"verification":{"auto_probe":false}}), 400),
        (
            json!({"verification":{"revision":v,"auto_probe":null}}),
            400,
        ),
        (
            json!({"verification":{"revision":v,"auto_probe":true,"other":0}}),
            400,
        ),
        (
            json!({"repository":{"revision":"bad","kind":"http","location":"https://example.org"}}),
            400,
        ),
        (
            json!({"repository":{"revision":r,"kind":"github","location":"bad"}}),
            422,
        ),
        (
            json!({"repository":{"revision":r,"kind":"http","location":"http://example.org"}}),
            422,
        ),
        (
            json!({"repository":{"revision":r,"kind":"http","location":"https://example.org/?secret"}}),
            422,
        ),
        (
            json!({"repository":{"revision":r,"kind":"http","location":"https://a:secret@example.org"},"verification":{"revision":v,"auto_probe":false}}),
            422,
        ),
    ] {
        let (code, reply) = send_request(
            Default::default(),
            http("PATCH", "/config/sources", &body.to_string()).as_bytes(),
        )
        .await;
        assert_eq!(code, status);
        assert!(!reply.to_string().contains("secret"));
        assert!(!path.exists());
    }
    std::fs::create_dir_all(layout::lkit_territory()).unwrap();
    for text in [
        "schema_version = 2\n[repository]\nkind='github'\nlocation='org/repo'",
        "schema_version = 1\n[repository]\nkind='http'\nlocation='https://user:secret@example.org'",
        "schema_version = 1\n[repository]\nkind='github'\nlocation='org/repo'\n[verification]\nauto_probe='secret'",
    ] {
        std::fs::write(&path, text).unwrap();
        let overview = exchange(http("GET", "/config", "").as_bytes()).await;
        assert!(overview["sources"].is_null() && !overview.to_string().contains("secret"));
        for (method, body) in [("GET", String::new()), ("PATCH", view.to_string())] {
            let reply = exchange(http(method, "/config/sources", &body).as_bytes()).await;
            assert_eq!(reply, protocol::failure("config_unavailable"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn config_frontend_tracks_one_snapshot_and_preserves_other_edits() {
    use crate::deployment::config;
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let path = layout::territory_config_file();
    let get = || call("GET", "/config/frontend", Value::Null);
    let patch = |base: &Value, mut edit: Value| {
        edit["revision"] = base["revision"].clone();
        call("PATCH", "/config/frontend", edit)
    };
    let initial = get();
    assert_eq!(initial, call("GET", "/config", Value::Null)["frontend"]);
    assert_eq!(
        initial["revision"],
        config::frontend_section_fingerprint().unwrap()
    );
    assert!(!path.exists());
    let added = patch(
        &initial,
        json!({"action":"add","id":"panel","location":"https://github.com/demo/panel/releases/tag/v1","asset":"ui.zip","pin_sha256":"a".repeat(64)}),
    );
    assert_eq!(added["sources"][0]["tag"], "v1", "{added}");
    assert_eq!(added["sources"][0]["location"], "demo/panel");
    assert!(added["active"].is_null());
    assert_eq!(
        added["revision"],
        config::frontend_section_fingerprint().unwrap()
    );
    let stale = config::FrontendChange::prepare(added["revision"].as_str().unwrap(), None).unwrap();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("extra = 14 # keep source note\n[proxy]\nmode = 'direct' # keep proxy\n");
    std::fs::write(&path, text).unwrap();
    let select = json!({"action":"select","id":"panel"});
    assert_eq!(
        patch(&initial, select.clone()),
        protocol::failure("config_changed")
    );
    let active = patch(&added, select);
    assert_eq!(active["active"], "panel");
    assert!(stale.apply().is_err());
    assert_eq!(get(), active);
    let remove = json!({"action":"remove","id":"panel"});
    assert_eq!(
        patch(&active, remove.clone()),
        protocol::failure("invalid_frontend")
    );
    assert_eq!(
        patch(
            &active,
            json!({"action":"add","id":"panel","location":"org/different"})
        ),
        protocol::failure("invalid_frontend")
    );
    let changed = patch(
        &active,
        json!({"action":"add","id":"alternate","location":"https://example.org/ui","activate":true}),
    );
    assert_eq!(changed["active"], "alternate");
    assert_eq!(changed["sources"][1]["location"], "https://example.org/ui/");
    assert_eq!(changed["sources"][0], added["sources"][0]);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("extra = 14 # keep source note") && text.contains("# keep proxy"));
    let official = patch(&changed, json!({"action":"select","id":"official"}));
    assert!(official["active"].is_null());
    let removed = patch(&official, remove);
    assert_eq!(removed["sources"][0]["id"], "alternate");
    assert_eq!(removed["sources"].as_array().unwrap().len(), 1);
    assert_eq!(removed, call("GET", "/config", Value::Null)["frontend"]);
}

#[tokio::test]
async fn config_frontend_invalid_edits_never_write_or_echo_input() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let path = layout::territory_config_file();
    let view = exchange(http("GET", "/config/frontend", "").as_bytes()).await;
    for (mut body, status) in [
        (json!({"action":"apply","id":"new"}), 400),
        (
            json!({"action":"select","id":"official","activate":true}),
            400,
        ),
        (
            json!({"action":"add","id":"new","location":"demo/ui","unexpected":true}),
            400,
        ),
        (
            json!({"action":"add","id":"new","location":"demo/ui","activate":null}),
            400,
        ),
        (json!({"action":"remove","id":"missing"}), 422),
        (json!({"action":"select","id":"missing"}), 422),
        (
            json!({"action":"add","id":"official","location":"owner/ui"}),
            422,
        ),
        (
            json!({"action":"add","id":"x","location":"https://a:secret@example.org/"}),
            422,
        ),
        (
            json!({"action":"add","id":"x","location":"https://github.com/demo/ui/issues"}),
            422,
        ),
        (
            json!({"action":"add","id":"x","location":"https://example.org/","asset":"ui.zip"}),
            422,
        ),
        (
            json!({"action":"add","id":"x","location":"demo/ui","tag":"v1","prerelease":true}),
            422,
        ),
        (
            json!({"action":"add","id":"x","location":"demo/ui","pin_sha256":"secret"}),
            422,
        ),
    ] {
        body["revision"] = view["revision"].clone();
        let (code, reply) = send_request(
            Default::default(),
            http("PATCH", "/config/frontend", &body.to_string()).as_bytes(),
        )
        .await;
        assert_eq!(code, status, "{body} {reply}");
        assert!(!reply.to_string().contains("secret"));
        assert!(!path.exists());
    }
    std::fs::create_dir_all(layout::lkit_territory()).unwrap();
    let text = "schema_version=1\nrepository={kind='github',location='a/b'}\nfrontend={sources=[{id='x',kind='http',location='https://example.org/?secret'}]}";
    std::fs::write(&path, text).unwrap();
    let reply = exchange(http("GET", "/config/frontend", "").as_bytes()).await;
    assert_eq!(reply, protocol::failure("config_unavailable"));
    let overview = exchange(http("GET", "/config", "").as_bytes()).await;
    assert!(overview["frontend"].is_null() && !overview.to_string().contains("secret"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn config_frontend_preserves_inline_sources() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    std::fs::create_dir_all(layout::lkit_territory()).unwrap();
    let path = layout::territory_config_file();
    std::fs::write(&path,"schema_version=1\nrepository={kind='github',location='a/b'}\nfrontend={extra=2,sources=[{id='x',kind='github',location='a/x',key=21}]}").unwrap();
    let view = call("GET", "/config/frontend", Value::Null);
    let added = call(
        "PATCH",
        "/config/frontend",
        json!({"revision":view["revision"],"action":"add","id":"y","location":"a/y"}),
    );
    assert_eq!(added["sources"][1]["id"], "y");
    let removed = call(
        "PATCH",
        "/config/frontend",
        json!({"revision":added["revision"],"action":"remove","id":"y"}),
    );
    assert_eq!(removed, view);
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("extra=2") && text.contains("key=21"));
}

#[test]
fn local_submission_is_typed_and_does_not_publish_credentials_or_paths() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let route = "/local/operations";
    let request = json!({
        "root":work.0.join("install"),"language":"zh",
        "action":{"install":{"request":{
            "target":"latest","repository":{"http":"https://example.invalid/"},"admin_user":"admin","network":null
        },"password":"Secret123"}}
    });
    let mut bad = request.clone();
    bad["action"]["install"]["command"] = "unexpected".into();
    assert_eq!(
        call("POST", route, bad),
        protocol::failure("invalid_params")
    );
    let mut bad = request.clone();
    bad["root"] = "relative".into();
    assert!(call("POST", route, bad)["error"].is_object());
    assert!(ops::list().unwrap().is_empty());
    let reply = call("POST", route, request);
    let id = reply["operation_id"].as_str().unwrap();
    assert_eq!(reply, json!({"operation_id":id}));
    let record = ops::read(id).unwrap();
    assert_eq!(record.language, Some(crate::i18n::Language::Zh));
    assert_eq!(record.kind, ops::Kind::Install);
    assert!(
        !serde_json::to_string(&record)
            .unwrap()
            .contains("Secret123")
    );
    let status = call("GET", &format!("/operations/{id}"), Value::Null);
    assert_eq!(status["revision"], 1);
    for secret in [
        "Secret123",
        "example.invalid",
        "admin",
        work.0.to_str().unwrap(),
    ] {
        assert!(!status.to_string().contains(secret));
    }
    let input = ops::reinit::input_path(id).unwrap();
    assert_eq!(fs::read_to_string(&input).unwrap(), "Secret123");
    assert_eq!(
        fs::metadata(&input).unwrap().permissions().mode() & 0o777,
        0o600
    );
    ops::cancel(id).unwrap();
    assert!(!input.exists());
}

#[test]
fn frontend_approval_binds_the_bytes_and_length_before_enqueue() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();
    let file = work.0.join("pages.zip");
    fs::write(&file, b"preview").unwrap();
    let (sha, size) = crate::release::artifacts::hash_file(&file).unwrap();
    let submit = |n: u64| {
        call(
            "POST",
            "/local/operations",
            json!({
                "root":work.0.join("install"),"language":"en",
                "action":{"archive":{"version":"1.2.3","state_identity":"a".repeat(64),"path":file,"sha256":sha,"size":n}}
            }),
        )
    };
    assert_eq!(submit(size + 1), protocol::failure("archive_changed"));
    fs::remove_file(&file).unwrap();
    assert_eq!(submit(size), protocol::failure("archive_changed"));
    std::os::unix::fs::symlink(work.0.join("absent"), &file).unwrap();
    assert_eq!(submit(size), protocol::failure("archive_changed"));
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"changed").unwrap();
    assert_eq!(submit(size), protocol::failure("archive_changed"));
    assert!(ops::list().unwrap().is_empty());
    assert!(
        !fs::read_dir(ops::directory()).unwrap().any(|p| p
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".pkg"))
    );
    fs::write(&file, b"preview").unwrap();
    assert!(submit(size)["operation_id"].is_string());
}

#[test]
fn reconcile_rejects_corrupt_state_without_a_receipt_or_raw_details() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let state = layout::territory_state_path();
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    fs::write(state, "invalid").unwrap();
    let reply = call(
        "POST",
        "/local/operations",
        json!({
            "root": work.0, "language":"en",
            "action":{"reconcile":{"state_identity":"a".repeat(64)}}
        }),
    );
    assert_eq!(reply, protocol::failure("corrupted_state"));
    assert!(ops::list().unwrap().is_empty());
}

#[test]
fn only_the_private_legacy_operations_layout_is_migrated() {
    let work = crate::package::Work::new().unwrap();
    let dir = work.0.join("run");
    fs::create_dir(&dir).unwrap();
    let meta = fs::metadata(&dir).unwrap();
    let owner = (meta.uid(), meta.gid());
    let chmod =
        |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let child = dir.join("operations");
    chmod(&dir, 0o755);
    assert!(prepare_directory(&dir, owner).is_err());
    std::os::unix::fs::symlink(&work.0, &child).unwrap();
    assert!(prepare_directory(&dir, owner).is_err());
    fs::remove_file(&child).unwrap();
    fs::create_dir(&child).unwrap();
    chmod(&child, 0o755);
    assert!(prepare_directory(&dir, owner).is_err());
    chmod(&child, 0o700);
    fs::write(child.join("keep"), b"unchanged").unwrap();
    fs::write(dir.join("unrelated"), b"keep").unwrap();
    assert!(prepare_directory(&dir, owner).is_err());
    fs::remove_file(dir.join("unrelated")).unwrap();
    assert!(prepare_directory(&dir, (owner.0.wrapping_add(1), owner.1)).is_err());
    chmod(&dir, 0o775);
    assert!(prepare_directory(&dir, owner).is_err());
    for mode in [0o755, 0o750, 0o700] {
        chmod(&dir, mode);
        prepare_directory(&dir, owner).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::read(child.join("keep")).unwrap(), b"unchanged");
    }
}

#[test]
fn restore_decision_reuses_existing_receipt_after_transaction_commits() {
    let (_fixture, mut op) = ops::tests::pending_socket_restore();
    let tx_id = op.transaction_id.clone().unwrap();
    let tx_path = layout::territory_transactions_dir().join(format!("{tx_id}.json"));
    let mut tx: crate::deployment::transaction::TransactionFile =
        serde_json::from_slice(&fs::read(&tx_path).unwrap()).unwrap();
    let boot_id = tx.restore_confirmation.as_ref().unwrap().boot_id.clone();

    let first = protocol::restore_decision(op.clone(), true, || Ok(boot_id.clone())).unwrap();
    let decision_id = first["operation_id"].as_str().unwrap().to_string();

    // Even after the worker commits the transaction and moves phase out of
    // AwaitingNetworkConfirmation, retrying the same decision returns the same
    // receipt and the opposite decision still reports a conflict.
    tx.phase = crate::deployment::transaction::Phase::Committed;
    fs::write(&tx_path, serde_json::to_vec(&tx).unwrap()).unwrap();
    op.status = ops::Status::Succeeded;
    ops::save(&op).unwrap();

    let retry = protocol::restore_decision(op.clone(), true, || Ok(boot_id.clone())).unwrap();
    assert_eq!(retry["operation_id"], json!(decision_id));
    let conflict = protocol::restore_decision(op, false, || Ok(boot_id)).unwrap();
    assert_eq!(
        conflict,
        json!({"error":{"code":"decision_conflict","operation_id":decision_id}})
    );
}

#[cfg(feature = "test-support")]
#[tokio::test(start_paused = true)]
async fn upload_registry_drain_expired_removes_only_expired_reservations() {
    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let root = crate::deployment::root::normalize_install_root(&work.0.join("install")).unwrap();
    let state = crate::commands::backup::tests::fake_install(&root.canonical);
    crate::deployment::state::write_state(&root, &state).unwrap();
    let registry = upload::Registry::default();
    let begin = |size| {
        serde_json::from_value::<upload::Begin>(json!({"kind": "package", "size": size})).unwrap()
    };

    let first = registry.reserve(begin(16)).unwrap()["upload_id"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::advance(download::IDLE_TIMEOUT / 2).await;
    let second = registry.reserve(begin(16)).unwrap()["upload_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Advance past the first reservation's idle deadline while keeping the second live.
    tokio::time::advance(download::IDLE_TIMEOUT / 2 + Duration::from_secs(1)).await;
    let expired = registry.drain_expired();
    assert_eq!(expired.len(), 1);
    drop(expired);

    assert_eq!(registry.take(&first, 16).err(), Some("upload_unavailable"));
    assert!(registry.take(&second, 16).is_ok());
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn frontend_check_and_apply_enforce_registered_targets_confirmation_and_plan_binding() {
    use crate::commands::backup::tests::fake_install;
    use crate::deployment::{root::normalize_install_root, state};
    use crate::release::repository::test_server::{TestResponse, TestServer};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::Write;

    let work = crate::package::Work::new().unwrap();
    let _guard = layout::test_territory(&work.0.join("territory"));
    let _reader = crate::daemon::test_queue_reader();

    // Without an installation, frontend check fails with 404 not_installed.
    let (code, body) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":"official"}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 404, "{body}");
    assert_eq!(body, protocol::failure("not_installed"));

    let root = normalize_install_root(&work.0.join("install")).unwrap();
    let installed = fake_install(&root.canonical);
    state::write_state(&root, &installed).unwrap();

    // Serve an HTTP v1 custom frontend archive declaring api_min_version 2.0.0 (> 1.2.3).
    let make_zip = |metadata: &[u8]| {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("static/frontend.json", opts).unwrap();
        zip.write_all(metadata).unwrap();
        zip.start_file("static/index.html", opts).unwrap();
        zip.write_all(b"<h1>custom</h1>").unwrap();
        let zip_bytes = zip.finish().unwrap().into_inner();
        let mut hasher = Sha256::new();
        hasher.update(&zip_bytes);
        let zip_sha = crate::release::artifacts::hex(&hasher.finalize());
        let zip_size = zip_bytes.len() as u64;
        (zip_bytes, zip_sha, zip_size)
    };
    let (zip_bytes, zip_sha, zip_size) = make_zip(
        br#"{"name":"Custom UI","version":"2.0.0","author":"Ada","description":"Test UI","api_min_version":"2.0.0"}"#,
    );
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_hits = hits.clone();
    let files = HashMap::from([
        (
            "/repository.json".to_string(),
            br#"{"protocol_version":1}"#.to_vec(),
        ),
        (
            "/channels/stable.json".to_string(),
            br#"{"protocol_version":1,"version":"1.0.0"}"#.to_vec(),
        ),
        (
            "/releases/1.0.0/manifest.json".to_string(),
            format!(
                r#"{{"protocol_version":1,"version":"1.0.0","assets":{{"webserver":{{}},"static":{{"url":"static.zip","sha256":"{zip_sha}","size":{zip_size}}}}}}}"#
            )
            .into_bytes(),
        ),
        ("/releases/1.0.0/static.zip".to_string(), zip_bytes),
    ]);
    let server = TestServer::start(move |path| {
        server_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match files.get(path) {
            Some(body) => TestResponse::ok(body.clone()),
            None => TestResponse::status(404, "Not Found", Vec::new()),
        }
    });

    // Also serve an older frontend declaring api_max_version 1.0.0 (< 1.2.3) and an empty failing server.
    let (old_bytes, old_sha, old_size) =
        make_zip(br#"{"name":"Legacy UI","version":"0.9.0","api_max_version":"1.0.0"}"#);
    let old_files = HashMap::from([
        (
            "/repository.json".to_string(),
            br#"{"protocol_version":1}"#.to_vec(),
        ),
        (
            "/channels/stable.json".to_string(),
            br#"{"protocol_version":1,"version":"0.9.0"}"#.to_vec(),
        ),
        (
            "/releases/0.9.0/manifest.json".to_string(),
            format!(
                r#"{{"protocol_version":1,"version":"0.9.0","assets":{{"webserver":{{}},"static":{{"url":"static.zip","sha256":"{old_sha}","size":{old_size}}}}}}}"#
            )
            .into_bytes(),
        ),
        ("/releases/0.9.0/static.zip".to_string(), old_bytes),
    ]);
    let old_server = TestServer::start(move |path| match old_files.get(path) {
        Some(body) => TestResponse::ok(body.clone()),
        None => TestResponse::status(404, "Not Found", Vec::new()),
    });
    let broken_server = TestServer::start(|_| TestResponse::status(500, "Error", Vec::new()));

    // Register custom, legacy, and broken sources via /v1/config/frontend.
    let mut revision = exchange(http("GET", "/config/frontend", "").as_bytes()).await["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let mut added = Value::Null;
    for (id, location, name) in [
        ("custom", server.base.as_str(), "Custom Display"),
        ("legacy", old_server.base.as_str(), "Legacy Display"),
        ("broken", broken_server.base.as_str(), "Broken Display"),
    ] {
        let add_body = json!({
            "revision": revision,
            "action": "add",
            "id": id,
            "location": location,
            "name": name
        });
        let (code, view) = send_request(
            Default::default(),
            http("PATCH", "/config/frontend", &add_body.to_string()).as_bytes(),
        )
        .await;
        assert_eq!(code, 200, "{view}");
        revision = view["revision"].as_str().unwrap().to_string();
        added = view;
    }

    // Empty target -> 400; unregistered or URL target -> 422.
    let (code, body) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":""}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body, protocol::failure("invalid_params"));

    for bad_target in ["missing", &server.base, "owner/repo"] {
        let (code, body) = send_request(
            Default::default(),
            http(
                "POST",
                "/frontend/check",
                &json!({"target": bad_target}).to_string(),
            )
            .as_bytes(),
        )
        .await;
        assert_eq!(code, 422, "{body}");
        assert_eq!(body, protocol::failure("invalid_frontend"));
    }

    // Malformed plan_id -> 400 invalid_params; unregistered target on apply -> 422 even when confirm_same_origin is false.
    let (code, body) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            r#"{"target":"custom","plan_id":"not-a-sha256","confirm_same_origin":true}"#,
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body, protocol::failure("invalid_params"));

    let (code, body) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({"target": "missing", "plan_id": "0".repeat(64)}).to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 422, "{body}");
    assert_eq!(body, protocol::failure("invalid_frontend"));

    // Legacy source reports backend_too_new; unreachable source reports frontend_unavailable.
    let (code, legacy_check) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":"legacy"}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 200, "{legacy_check}");
    assert_eq!(legacy_check["compatible"], false);
    assert_eq!(legacy_check["compatibility"], "backend_too_new");

    let (code, broken_check) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":"broken"}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 500, "{broken_check}");
    assert_eq!(broken_check, protocol::failure("frontend_unavailable"));

    // Preview registered custom source.
    let (code, check) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":"custom"}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 200, "{check}");
    assert_eq!(check["target"], "custom");
    assert_eq!(check["origin"], "http");
    assert_eq!(check["source_name"], "Custom Display");
    assert_eq!(check["backend_version"], "1.2.3");
    assert_eq!(check["config_revision"], added["revision"]);
    assert_eq!(check["sha256"], zip_sha);
    assert_eq!(check["same_origin_warning"], true);
    assert_eq!(check["compatible"], false);
    assert_eq!(check["compatibility"], "backend_too_old");
    assert_eq!(check["metadata"]["name"], "Custom UI");
    assert_eq!(check["metadata"]["api_min_version"], "2.0.0");
    let custom_plan = check["plan_id"].as_str().unwrap().to_string();

    // Missing same-origin confirmation -> 409 confirmation_required.
    let (code, body) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({"target": "custom", "plan_id": custom_plan}).to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body, protocol::failure("confirmation_required"));

    // Wrong plan_id -> 409 plan_changed.
    let (code, body) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({
                "target": "custom",
                "plan_id": "0".repeat(64),
                "confirm_same_origin": true
            })
            .to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body, protocol::failure("plan_changed"));

    // Confirmed apply enqueues a Kind::Frontend RemoteSource operation with Accept-Language.
    let apply_req = http(
        "POST",
        "/frontend/apply",
        &json!({
            "target": "custom",
            "plan_id": custom_plan,
            "confirm_same_origin": true
        })
        .to_string(),
    )
    .replace("Host: localhost", "Host: localhost\r\nAccept-Language: zh");
    let (code, applied) = send_request(Default::default(), apply_req.as_bytes()).await;
    assert_eq!(code, 202, "{applied}");
    let op_id = applied["operation_id"].as_str().unwrap();
    let op = ops::read(op_id).unwrap();
    assert_eq!(op.kind, ops::Kind::Frontend);
    assert_eq!(op.language, Some(crate::i18n::Language::Zh));
    match op.frontend.unwrap().mode {
        ops::FrontendOperationMode::RemoteSource {
            source,
            preview_sha256,
            expected_config_fingerprint,
        } => {
            assert_eq!(source.id, "custom");
            assert_eq!(preview_sha256, zip_sha);
            assert_eq!(expected_config_fingerprint, added["revision"]);
        }
        other => panic!("expected RemoteSource, got {other:?}"),
    }

    // Official target previews without same-origin warning and applies without confirm_same_origin.
    let (code, official_check) = send_request(
        Default::default(),
        http("POST", "/frontend/check", r#"{"target":"official"}"#).as_bytes(),
    )
    .await;
    assert_eq!(code, 200, "{official_check}");
    assert_eq!(official_check["origin"], "official");
    assert_eq!(official_check["same_origin_warning"], false);
    assert_eq!(official_check["compatible"], true);
    assert_eq!(official_check["compatibility"], "compatible");
    assert_eq!(official_check["sha256"], Value::Null);
    assert_eq!(official_check["metadata"], Value::Null);
    let official_plan = official_check["plan_id"].as_str().unwrap().to_string();

    let (code, applied_official) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({"target": "official", "plan_id": official_plan}).to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 202, "{applied_official}");
    let off_op = ops::read(applied_official["operation_id"].as_str().unwrap()).unwrap();
    assert!(matches!(
        off_op.frontend.unwrap().mode,
        ops::FrontendOperationMode::Official { .. }
    ));

    // Mutating [frontend] config invalidates previously checked plan_ids.
    let (code, _) = send_request(
        Default::default(),
        http(
            "PATCH",
            "/config/frontend",
            &json!({"revision": added["revision"], "action": "select", "id": "custom"}).to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 200);
    let (code, stale) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({"target": "official", "plan_id": official_plan}).to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 409, "{stale}");
    assert_eq!(stale, protocol::failure("plan_changed"));

    // Unfinished transaction blocks apply with 409 transaction_pending before any remote download.
    let tx = crate::deployment::transaction::TransactionFile::new_repair_static(&root).unwrap();
    crate::deployment::transaction::begin(&root, &tx).unwrap();
    let hits_before = hits.load(std::sync::atomic::Ordering::SeqCst);
    let (code, pending) = send_request(
        Default::default(),
        http(
            "POST",
            "/frontend/apply",
            &json!({
                "target": "custom",
                "plan_id": custom_plan,
                "confirm_same_origin": true
            })
            .to_string(),
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(code, 409, "{pending}");
    assert_eq!(pending, protocol::failure("transaction_pending"));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        hits_before,
        "transaction_pending must reject before downloading remote frontend archive"
    );
}
