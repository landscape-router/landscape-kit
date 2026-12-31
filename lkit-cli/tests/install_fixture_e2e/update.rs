use std::io::Write;

use super::support::*;

fn update_prompt(
    h: &InstallHarness,
    runtime: &std::path::Path,
    next: &RepositoryServer,
    args: &[&str],
) -> Confirmation {
    Confirmation::start(
        h.command()
            .args(["update", "--accept-custom-backend", "--no-probe"])
            .args(args)
            .arg("--repository")
            .arg(&next.base_url)
            .arg("--test-runtime")
            .arg(runtime),
    )
}

fn confirm_update(h: &InstallHarness, next: &RepositoryServer, mut cli: Confirmation) {
    cli.answer(&format!("update {VERSION} -> 2.0.0"), "yes");
    cli.expect_exit(0);
    let operations = records(h);
    assert_eq!(operations.len(), 1);
    let operation = &operations[0];
    assert_eq!(operation["kind"], "switch");
    assert_eq!(operation["schema_version"], 3);
    assert_eq!(operation["status"], "succeeded");
    assert_eq!(operation["switch"]["target"], "2.0.0");
    assert_eq!(operation["switch"]["repository"]["http"], next.base_url);
    let tx: serde_json::Value = serde_json::from_slice(
        &std::fs::read(h.transactions_dir().join(format!(
            "{}.json",
            operation["transaction_id"].as_str().unwrap()
        )))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(tx["schema_version"], 8);
    assert_eq!(tx["phase"], "committed");
    let backup = h.territory.join(tx["backup"]["path"].as_str().unwrap());
    assert!(backup.is_file(), "missing protection backup {backup:?}");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], "2.0.0");
    assert_eq!(
        h.install_root.join("current").canonicalize().unwrap(),
        h.install_root
            .join("releases/2.0.0")
            .canonicalize()
            .unwrap()
    );
    let active = systemctl(&h.world, &["is-active", "landscape-router.service"]);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "active");
}

/// UP-02:确认后执行 latest 目标的实际升级,新版本进入 active。
#[test]
fn update_upgrades_to_latest_after_confirmation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("update-latest", "healthy", 10_000);
    assert_success(&harness.run());

    let next = RepositoryServer::start(repository_files_for("2.0.0"));
    let runtime = harness.daemon_runtime();
    let _daemon = harness.spawn_daemon(&runtime);
    let cli = update_prompt(&harness, &runtime, &next, &[]);
    confirm_update(&harness, &next, cli);
}

/// UP-03: 指定不存在的版本后，改正版本号并确认升级。
#[test]
fn update_retries_with_an_available_pinned_version_after_a_typo() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("update-pinned", "healthy", 30_000);
    assert_success(&h.run());
    let next = RepositoryServer::start(repository_files_for("2.0.0"));
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let state = std::fs::read(h.state_path()).unwrap();
    let current = std::fs::read_link(h.install_root.join("current")).unwrap();
    let index = h.install_root.join("current/static/index.html");
    let page = std::fs::read(&index).unwrap();
    let pid = h.running_pid();
    let transactions = transaction_count(&h.territory);
    let backups = std::fs::read_dir(h.backups_dir()).unwrap().count();

    let mut cli = update_prompt(&h, &runtime, &next, &["--version", "2.0.1"]);
    cli.expect_message("version 2.0.1 does not exist in this repository");
    cli.expect_exit(1);
    assert!(records(&h).is_empty());
    assert_eq!(transaction_count(&h.territory), transactions);
    assert_eq!(std::fs::read_dir(h.backups_dir()).unwrap().count(), backups);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
    assert_eq!(
        std::fs::read_link(h.install_root.join("current")).unwrap(),
        current
    );
    assert_eq!(std::fs::read(index).unwrap(), page);
    assert_eq!(h.running_pid(), pid);
    assert!(
        !next
            .request_paths()
            .iter()
            .any(|path| path.ends_with(".zst") || path.ends_with("static.zip"))
    );

    let retry = update_prompt(&h, &runtime, &next, &["--version", "2.0.0"]);
    confirm_update(&h, &next, retry);
    assert_ne!(h.running_pid(), pid);
    assert!(
        !next
            .request_paths()
            .iter()
            .any(|p| p == "/channels/stable.json")
    );
}

/// update 确认被拒时返回退出码 1,不创建事务、版本不变。
#[test]
fn update_refused_confirmation_leaves_the_installation_untouched() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("update-refused", "healthy", 10_000);
    assert_success(&harness.run());
    let transactions_before = std::fs::read_dir(harness.transactions_dir())
        .unwrap()
        .count();

    let next = RepositoryServer::start(repository_files_for("2.0.0"));
    let mut pty = Pty::open();
    pty.master.write_all(b"no\n").unwrap();
    let mut command = harness.command();
    command
        .args(["update", "--accept-custom-backend", "--no-probe"])
        .arg("--repository")
        .arg(&next.base_url)
        .args(["--test-runtime"])
        .arg(&harness.runtime_config);
    attach_pty(&mut command, &pty);
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "a refused update must exit 1\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], VERSION);
    assert_eq!(
        std::fs::read_dir(harness.transactions_dir())
            .unwrap()
            .count(),
        transactions_before,
        "a refused update must not create a transaction"
    );
    assert!(records(&harness).is_empty());
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "active");
}

fn records(h: &InstallHarness) -> Vec<serde_json::Value> {
    let output = h.command().args(["operation", "list"]).output().unwrap();
    assert_success(&output);
    serde_json::from_slice(&output.stdout).unwrap()
}
#[track_caller]
fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for update"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
struct Frontend(std::process::Child);
impl Drop for Frontend {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn start(
    h: &InstallHarness,
    runtime: &std::path::Path,
    pty: &Pty,
    repository: Option<&str>,
) -> Frontend {
    let mut command = h.command();
    command
        .args([
            "update",
            "--accept-custom-backend",
            "--no-probe",
            "--test-runtime",
        ])
        .arg(runtime);
    if let Some(repository) = repository {
        command.arg("--repository").arg(repository);
    }
    attach_pty(&mut command, pty);
    Frontend(command.spawn().unwrap())
}

#[test]
fn confirmation_pins_latest_and_default_source_across_configuration_changes() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("update-pinned-confirmation", "healthy", 30_000);
    assert_success(&h.run());
    let next = RepositoryServer::start(repository_files_for("2.0.0"));
    let changed = RepositoryServer::start(repository_files_for("3.0.0"));
    let config = h.territory.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "schema_version = 1\n[repository]\nkind = \"http\"\nlocation = \"{}\"\n",
            next.base_url
        ),
    )
    .unwrap();
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let mut pty = Pty::open();
    pty.master.write_all(b"\n").unwrap();
    let mut frontend = start(&h, &runtime, &pty, None);
    let prompt = pty.read_until("yes", std::time::Duration::from_secs(30));
    assert!(prompt.contains("2.0.0"), "{prompt}");
    assert!(prompt.contains(&next.base_url), "{prompt}");
    assert!(records(&h).is_empty());
    next.replace_file(
        "/channels/stable.json",
        br#"{"protocol_version":1,"version":"3.0.0"}"#.to_vec(),
    );
    std::fs::write(
        &config,
        format!(
            "schema_version = 1\n[repository]\nkind = \"http\"\nlocation = \"{}\"\n",
            changed.base_url
        ),
    )
    .unwrap();
    pty.master.write_all(b"yes\n").unwrap();
    assert!(frontend.0.wait().unwrap().success());
    let operation = records(&h).pop().unwrap();
    assert_eq!(operation["status"], "succeeded");
    assert_eq!(operation["switch"]["target"], "2.0.0");
    assert_eq!(operation["switch"]["repository"]["http"], next.base_url);
    assert!(changed.request_paths().is_empty());
    assert_eq!(
        next.request_paths()
            .iter()
            .filter(|p| p.as_str() == "/channels/stable.json")
            .count(),
        1
    );
}

#[test]
fn update_rejects_installation_changes_during_confirmation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("update-state-changed", "healthy", 30_000);
    assert_success(&h.run());
    let next = RepositoryServer::start(repository_files_for("2.0.0"));
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let mut pty = Pty::open();
    let mut frontend = start(&h, &runtime, &pty, Some(&next.base_url));
    let prompt = pty.read_until("yes", std::time::Duration::from_secs(30));
    assert!(prompt.contains("2.0.0"), "{prompt}");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    state["service"]["verified"] = false.into();
    std::fs::write(h.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();
    pty.master.write_all(b"yes\n").unwrap();
    assert!(!frontend.0.wait().unwrap().success());
    let operation = records(&h).pop().unwrap();
    assert_eq!(operation["status"], "failed");
    assert!(operation["transaction_id"].is_null());
    assert!(
        operation["message"]
            .as_str()
            .unwrap()
            .contains("state changed")
    );
    assert!(
        !next
            .request_paths()
            .iter()
            .any(|p| p.ends_with(".zst") || p.ends_with("static.zip"))
    );
}

#[test]
fn update_rejects_changed_assets_for_the_approved_version_before_download() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("update-release-changed", "healthy", 30_000);
    assert_success(&h.run());
    let original = std::fs::read(h.state_path()).unwrap();
    let files = repository_files_for("2.0.0");
    let path = "/releases/2.0.0/manifest.json";
    let mut manifest: serde_json::Value = serde_json::from_slice(&files[path]).unwrap();
    let next = RepositoryServer::start(files);
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let mut pty = Pty::open();
    let mut frontend = start(&h, &runtime, &pty, Some(&next.base_url));
    let prompt = pty.read_until("yes", std::time::Duration::from_secs(30));
    assert!(prompt.contains("2.0.0"), "{prompt}");
    manifest["assets"]["static"]["sha256"] = "0".repeat(64).into();
    next.replace_file(path, serde_json::to_vec(&manifest).unwrap());
    pty.master.write_all(b"yes\n").unwrap();
    assert!(!frontend.0.wait().unwrap().success());
    let operation = records(&h).pop().unwrap();
    assert_eq!(operation["status"], "failed");
    assert!(operation["transaction_id"].is_null());
    assert!(
        operation["message"]
            .as_str()
            .unwrap()
            .contains("changed since approval"),
        "{operation}"
    );
    assert_eq!(std::fs::read(h.state_path()).unwrap(), original);
    let active = systemctl(&h.world, &["is-active", "landscape-router.service"]);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "active");
    assert!(
        !next
            .request_paths()
            .iter()
            .any(|p| p.ends_with(".zst") || p.ends_with("static.zip"))
    );
}

#[test]
fn disconnected_update_download_can_be_cancelled_and_observed_after_restart() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("update-disconnect", "healthy", 30_000);
    assert_success(&h.run());
    let original_state = std::fs::read(h.state_path()).unwrap();
    let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next = RepositoryServer::start_gated(
        repository_files_for("2.0.0"),
        Some((".zst".into(), gate.clone())),
    );
    let runtime = h.daemon_runtime();
    let daemon = h.spawn_daemon(&runtime);
    let mut pty = Pty::open();
    pty.master.write_all(b"yes\n").unwrap();
    let mut frontend = start(&h, &runtime, &pty, Some(&next.base_url));
    wait_until(|| next.request_paths().iter().any(|p| p.ends_with(".zst")));
    unsafe {
        libc::kill(frontend.0.id() as i32, libc::SIGINT);
    }
    assert_eq!(frontend.0.wait().unwrap().code(), Some(130));
    let operation = records(&h).pop().unwrap();
    assert_eq!(operation["status"], "running");
    assert_eq!(operation["cancel_requested"], false);
    let id = operation["id"].as_str().unwrap();
    assert_success(
        &h.command()
            .args(["operation", "status", id])
            .output()
            .unwrap(),
    );
    assert_success(
        &h.command()
            .args(["operation", "cancel", id])
            .output()
            .unwrap(),
    );
    h.wait_for_status(&operation, "cancelled", std::time::Duration::from_secs(45));
    let result = records(&h).pop().unwrap();
    assert_eq!(result["exit_code"], 130);
    assert_eq!(result["cancel_cleaned"], true);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), original_state);
    let requests = next.request_paths();
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(daemon);
    let _daemon = h.restart_with_terminal_queue(&runtime);
    assert_eq!(records(&h), vec![result]);
    assert_eq!(next.request_paths(), requests);
}

#[test]
fn update_operations_recover_after_frontend_and_daemon_exit() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for point in ["switch-activated", "before-result"] {
        let h = InstallHarness::new("update-crash", "healthy", 30_000);
        assert_success(&h.run());
        let next = RepositoryServer::start(repository_files_for("2.0.0"));
        let runtime = h.daemon_runtime();
        let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
        let mut pty = Pty::open();
        pty.master.write_all(b"yes\n").unwrap();
        let frontend = start(&h, &runtime, &pty, Some(&next.base_url));
        wait_for_checkpoint(&h, point, "switch");
        let operation = records(&h).pop().unwrap();
        assert_eq!(operation["status"], "running");
        assert!(
            !h.command()
                .args(["operation", "cancel", operation["id"].as_str().unwrap()])
                .output()
                .unwrap()
                .status
                .success()
        );
        let requests = next.request_paths();
        drop(frontend);
        daemon.crash();
        std::fs::remove_file(gate).unwrap();
        let _daemon = h.spawn_daemon(&runtime);
        let committed = point == "before-result";
        h.wait_for_status(
            &operation,
            if committed { "succeeded" } else { "failed" },
            std::time::Duration::from_secs(45),
        );
        let result = records(&h).pop().unwrap();
        assert_eq!(result["transaction_id"], operation["transaction_id"]);
        assert_eq!(result["exit_code"], if committed { 0 } else { 5 });
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
        assert_eq!(
            state["active_version"],
            if committed { "2.0.0" } else { VERSION }
        );
        assert_eq!(next.request_paths(), requests);
    }
}
