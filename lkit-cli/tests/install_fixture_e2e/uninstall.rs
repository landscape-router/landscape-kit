use std::io::Write;

use super::support::*;

#[test]
fn uninstalls_an_existing_installation_through_full_cli() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("uninstall", "healthy", 10_000);
    assert_success(&harness.run());
    let config_path = harness.config_path();
    let config_before = format!("[repository]\n\n[flare]\npsk = \"{}\"\n", "ab".repeat(32));
    std::fs::write(&config_path, &config_before).unwrap();

    let runtime = harness.daemon_runtime();
    let _daemon = harness.spawn_daemon(&runtime);
    let output = harness
        .command()
        .args(["uninstall", "--non-interactive", "--yes", "--test-runtime"])
        .arg(&runtime)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "uninstall failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let receipt = "uninstalled Landscape version";
    assert_eq!(stdout.matches(receipt).count(), 1, "{stdout}\n{stderr}");
    assert!(!stderr.contains(receipt), "{stderr}");
    assert!(
        !harness.state_path().exists(),
        "install-state.json must be removed"
    );
    assert!(!harness.install_root.join("current").exists());
    assert!(!harness.install_root.join("releases").exists());
    assert!(!harness.install_root.join("data").exists());
    assert!(!harness.install_root.join("service").exists());
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        config_before,
        "config.toml must be preserved byte-for-byte"
    );
    assert!(
        harness.backups_dir().is_dir(),
        "backups/ must be preserved as the protection backup location"
    );
    assert!(
        harness.transactions_dir().is_dir(),
        "transactions/ must be preserved for diagnosis"
    );
    assert!(
        harness.logs_dir().is_dir(),
        "logs/ must be preserved in the lkit territory"
    );
    assert!(
        harness.run_dir().is_dir(),
        "run/ must be preserved in the lkit territory"
    );
    assert!(
        !harness.host.join("units/landscape-router.service").exists(),
        "the systemd registration link must be removed"
    );
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert!(!active.status.success());
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "inactive");
    let lkb_count = std::fs::read_dir(harness.backups_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("lkb"))
        .count();
    assert_eq!(lkb_count, 1, "the uninstall protection backup must be kept");

    let leftover_transactions: Vec<_> = std::fs::read_dir(harness.transactions_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    assert!(
        leftover_transactions.len() == 1,
        "only the committed uninstall receipt must remain, found: {leftover_transactions:?}"
    );

    let again = harness
        .command()
        .args(["uninstall", "--non-interactive", "--yes", "--test-runtime"])
        .arg(&runtime)
        .output()
        .unwrap();
    assert_eq!(
        again.status.code(),
        Some(2),
        "a second uninstall must be rejected with exit 2\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&again.stdout),
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("install-state.json"),
        "a second uninstall must explain the missing installation\nstderr:\n{}",
        String::from_utf8_lossy(&again.stderr)
    );
}

#[test]
fn queued_uninstall_cannot_delete_data_retained_by_the_first_terminal() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("uninstall-queued", "healthy", 30_000);
    assert_success(&h.run());
    let marker = h.install_root.join("data/keep-me");
    std::fs::write(&marker, b"user data").unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let pid = h.running_pid();
    let runtime = h.daemon_runtime();
    let point = "uninstall-stopping";
    let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
    std::fs::write(&gate, b"pause").unwrap();
    let daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
    let uninstall = || {
        let mut cmd = h.command();
        cmd.args(["uninstall", "--test-runtime"]).arg(&runtime);
        cmd
    };
    let mut first = Confirmation::start(uninstall().arg("--keep-data"));
    first.answer("type yes to continue", "yes");
    let prompt = first.answer("Continue?", "yes");
    assert!(prompt.contains("keeps the entire data/"), "{prompt}");
    assert!(prompt.contains("database and API token"), "{prompt}");
    assert!(!prompt.contains("permanently deleted"), "{prompt}");
    wait_for_checkpoint(&h, point, "uninstall");
    let tx = transaction_of_operation(&h.territory, "uninstall");
    assert_eq!(tx["uninstall_keep_data"], true);
    let backup = tx["backup"]["backup_id"].as_str().unwrap();

    // Both terminals see the same installation, but only the first keeps data.
    let mut second = Confirmation::start(&mut uninstall());
    second.answer("type yes to continue", "yes");
    second.answer("permanently deleted", "yes");
    second.expect_message("Queued");
    let records = h.operation_records();
    assert_eq!(records.len(), 2);
    let active = records.iter().find(|r| r["status"] == "running").unwrap();
    let queued = records.iter().find(|r| r["status"] == "queued").unwrap();
    assert_eq!(active["transaction_id"], tx["transaction_id"]);
    assert_eq!(queued["uninstall"]["keep_data"], false);
    assert!(queued["transaction_id"].is_null());
    assert_eq!(h.running_pid(), pid);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
    assert_eq!(std::fs::read(&marker).unwrap(), b"user data");

    std::fs::remove_file(gate).unwrap();
    first.expect_exit(0);
    second.expect_message("no Landscape installation");
    second.expect_exit(1);
    let results = h.operation_records();
    assert_eq!(results.len(), 2);
    let result = |id: &serde_json::Value| results.iter().find(|r| &r["id"] == id).unwrap();
    assert_eq!(result(&active["id"])["status"], "succeeded");
    let rejected = result(&queued["id"]);
    assert_eq!(rejected["status"], "failed");
    assert!(rejected["transaction_id"].is_null());
    let committed = read_only_transaction(&h.territory);
    assert_eq!(committed["transaction_id"], tx["transaction_id"]);
    assert_eq!(committed["phase"], "committed");
    assert_eq!(committed["backup"], tx["backup"]);
    assert!(!h.state_path().exists());
    assert!(!h.install_root.join("releases").exists());
    assert_eq!(std::fs::read(&marker).unwrap(), b"user data");
    let daemon_pid = std::fs::read_to_string(h.run_dir().join("lkit.pid")).unwrap();
    assert_eq!(daemon_pid.trim(), daemon.id().to_string());
    let args = ["backup", "verify", "--backup", backup];
    let mut verify = Confirmation::start(h.command().args(args));
    verify.expect_message(backup);
    verify.expect_exit(0);
}

/// UNI-08:网络接管特征(宿主网络服务被 stop/disable/mask)时交互确认警告,
/// 确认后继续卸载,服务停止、状态删除。
#[test]
fn uninstall_confirms_network_takeover_before_continuing() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("uninstall-takeover", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(&harness.network_command(&["confirm"]));
    assert_host_services_masked(
        &harness,
        &[
            "NetworkManager.service",
            "firewalld.service",
            "systemd-resolved.service",
        ],
    );

    let mut pty = Pty::open();
    let mut command = harness.command();
    command
        .args(["uninstall", "--test-runtime"])
        .arg(&harness.runtime_config);
    attach_pty(&mut command, &pty);
    let mut child = command.spawn().unwrap();
    pty.read_until("type yes to continue", std::time::Duration::from_secs(60));
    pty.master.write_all(b"yes\nyes\n").unwrap();
    let prompt = pty
        .read_until("host network services", std::time::Duration::from_secs(60))
        .replace('\x1b', "");
    assert!(
        prompt.contains("NetworkManager"),
        "the confirmation must describe the masked host services:\n{prompt}"
    );
    pty.master.write_all(b"yes\n").unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "uninstall failed with {status:?}\npty output:\n{prompt}"
    );
    assert!(!harness.state_path().exists());
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert!(!active.status.success());
}

/// UNI-11:安装状态损坏时拒绝卸载(退出码非 0),不触碰任何现场。
#[test]
fn uninstall_rejects_corrupted_installation_state() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("uninstall-corrupted", "healthy", 10_000);
    assert_success(&harness.run());
    let config_path = harness.config_path();
    std::fs::write(&config_path, b"[repository]\n").unwrap();
    let config_before = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(harness.state_path(), b"{not valid json").unwrap();

    let output = harness
        .command()
        .args(["uninstall", "--non-interactive", "--yes", "--test-runtime"])
        .arg(&harness.runtime_config)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "uninstall with corrupted state must be rejected\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        config_before,
        "a rejected uninstall must not touch config.toml"
    );
    assert!(
        harness.install_root.join("current").exists(),
        "the installation must be untouched"
    );
}

#[test]
fn native_uninstall_preserves_keep_data_across_crashes_and_retains_its_receipt() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for point in [
        "uninstall-stopping",
        "uninstall-state-removed",
        "before-result",
    ] {
        let h = InstallHarness::new("uninstall-native-crash", "healthy", 30_000);
        assert_success(&h.run());
        let marker = h.install_root.join("data/keep-me");
        std::fs::write(&marker, b"keep across recovery").unwrap();
        let runtime = h.daemon_runtime();
        let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
        struct Observer(std::process::Child);
        impl Drop for Observer {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let observer = Observer(
            h.command()
                .args([
                    "uninstall",
                    "--yes",
                    "--non-interactive",
                    "--keep-data",
                    "--test-runtime",
                ])
                .arg(&runtime)
                .spawn()
                .unwrap(),
        );
        wait_for_checkpoint(&h, point, "uninstall");
        let record = || -> serde_json::Value {
            let files: Vec<_> = std::fs::read_dir(h.run_dir().join("operations"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|e| e == "json"))
                .collect();
            assert_eq!(files.len(), 1);
            serde_json::from_slice(&std::fs::read(files[0].path()).unwrap()).unwrap()
        };
        let before = record();
        assert!(
            !h.command()
                .args(["operation", "cancel", before["id"].as_str().unwrap()])
                .output()
                .unwrap()
                .status
                .success()
        );
        drop(observer);
        daemon.crash();
        std::fs::remove_file(gate).unwrap();
        let _daemon = h.spawn_daemon(&runtime);
        h.wait_for_status(&before, "succeeded", std::time::Duration::from_secs(50));
        assert!(!h.state_path().exists());
        assert!(!h.install_root.join("releases").exists());
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep across recovery");
        assert_eq!(record()["transaction_id"], before["transaction_id"]);
        let tx: serde_json::Value = serde_json::from_slice(
            &std::fs::read(h.transactions_dir().join(format!(
                "{}.json",
                before["transaction_id"].as_str().unwrap()
            )))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tx["schema_version"], 10);
        assert_eq!(tx["uninstall_keep_data"], true);
        assert_eq!(tx["phase"], "committed");
        assert_success(
            &h.command()
                .args(["operation", "status", before["id"].as_str().unwrap()])
                .output()
                .unwrap(),
        );
    }
}

#[test]
fn declining_uninstall_at_each_prompt_preserves_the_running_installation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("uninstall-declined", "healthy", 30_000);
    h.seed_host_services();
    assert_success(&h.run_takeover());
    assert_success(&h.network_command(&["confirm"]));
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let state = std::fs::read(h.state_path()).unwrap();
    let marker = h.install_root.join("data/keep");
    std::fs::write(&marker, b"user data").unwrap();
    let pid = h.running_pid();
    let tx = transaction_count(&h.territory);
    let backups = std::fs::read_dir(h.backups_dir()).unwrap().count();
    let before = h.operation_records();
    let unchanged = || {
        assert_eq!(h.operation_records(), before);
        assert_eq!(transaction_count(&h.territory), tx);
        assert_eq!(std::fs::read_dir(h.backups_dir()).unwrap().count(), backups);
        assert_eq!(std::fs::read(&marker).unwrap(), b"user data");
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(h.running_pid(), pid);
        assert_host_services_masked(
            &h,
            &[
                "NetworkManager.service",
                "firewalld.service",
                "systemd-resolved.service",
            ],
        );
    };
    let uninstall = || {
        let mut cmd = h.command();
        cmd.args(["uninstall", "--test-runtime"]).arg(&runtime);
        cmd
    };
    let missing = uninstall().arg("--non-interactive").output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--yes"));
    unchanged();

    let prompts = [
        "type yes to continue",
        "permanently deleted",
        "host network services",
    ];
    for (i, prompt) in prompts.iter().enumerate() {
        let mut cli = Confirmation::start(&mut uninstall());
        for earlier in &prompts[..i] {
            cli.answer(earlier, "yes");
        }
        cli.answer(prompt, "no");
        cli.expect_exit(1);
        unchanged();
    }

    let mut cli = Confirmation::start(uninstall().arg("--keep-data"));
    cli.answer("type yes to continue", "yes");
    cli.answer("keeps the entire data/ directory", "no");
    cli.expect_exit(1);
    unchanged();

    let mut cli = Confirmation::start(uninstall().args(["--keep-data", "--lang", "zh"]));
    cli.answer("输入 yes 继续", "yes");
    let prompt = cli.answer("是否继续？", "yes");
    assert!(prompt.contains("保留整个 data/ 目录"), "{prompt}");
    assert!(prompt.contains("数据库和 API token"), "{prompt}");
    assert!(!prompt.contains("永久删除"), "{prompt}");
    cli.answer("卸载不会恢复这些服务", "no");
    cli.expect_exit(1);
    unchanged();

    assert_success(
        &uninstall()
            .args(["--non-interactive", "--yes"])
            .output()
            .unwrap(),
    );
    assert!(!h.state_path().exists());
    assert!(!marker.exists());
}

#[test]
fn missing_export_token_blocks_uninstall_until_restored() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("uninstall-protection", "healthy", 30_000);
    assert_success(&h.run());
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let uninstall = || {
        h.command()
            .args(["uninstall", "--non-interactive", "--yes", "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap()
    };
    let state = std::fs::read(h.state_path()).unwrap();
    let pid = h.running_pid();
    let token = h.install_root.join("data/landscape_api_token");
    let moved = h.host.join("saved-token");
    std::fs::rename(&token, &moved).unwrap();
    let failed = uninstall();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let records = h.operation_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "failed");
    assert!(
        records[0]["message"]
            .as_str()
            .unwrap()
            .contains("landscape_api_token")
    );
    assert_eq!(
        transaction_of_operation(&h.territory, "uninstall")["phase"],
        "failed"
    );
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
    assert_eq!(h.running_pid(), pid);
    assert!(!std::fs::read_dir(h.backups_dir()).unwrap().any(|e| {
        e.unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "lkb")
    }));

    std::fs::rename(moved, token).unwrap();
    assert_success(&uninstall());
    assert!(!h.state_path().exists());
    assert!(std::fs::read_dir(h.backups_dir()).unwrap().any(|e| {
        e.unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "lkb")
    }));
}
