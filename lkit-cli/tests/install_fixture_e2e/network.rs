use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use super::support::*;

#[test]
fn takeover_can_retry_after_wrong_wan_and_lan_numbers() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("network-interface-numbers", "healthy", 30_000);
    h.seed_host_services();
    let units = [
        "NetworkManager.service",
        "firewalld.service",
        "systemd-resolved.service",
    ];
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon_with_timeout(&runtime, 180, None);
    // ens4 is number 2 in the WAN list, but number 1 once ens3 is the WAN.
    for (wan, lan, reason) in [
        ("3", None, "selection must be between 1 and 2"),
        (
            "1",
            Some("2"),
            "LAN interface selection must be between 1 and 1",
        ),
    ] {
        let mut cli = Confirmation::start(
            h.command()
                .args([
                    "install",
                    "--takeover-network",
                    "--version",
                    VERSION,
                    "--repository",
                    &h.repository.base_url,
                    "--install-dir",
                ])
                .arg(&h.install_root)
                .args(["--admin-user", "admin", "--password-file"])
                .arg(&h.password)
                .arg("--test-runtime")
                .arg(&runtime),
        );
        cli.answer("Select an option", wan);
        if let Some(lan) = lan {
            cli.answer("Select LAN interfaces", lan);
        }
        cli.expect_message(reason);
        cli.expect_exit(2);
        assert!(h.operation_records().is_empty());
        if h.transactions_dir().exists() {
            assert_eq!(transaction_count(&h.territory), 0);
        }
        assert!(!h.state_path().exists());
        assert!(!h.install_root.join("data").exists());
        assert_host_services_restored(&h, &units);
    }

    assert_success(&h.run_takeover_with_runtime(&runtime));
    let pending = read_only_transaction(&h.territory);
    assert_eq!(pending["phase"], "awaiting_network_confirmation");
    let plan = &pending["network_takeover"]["plan"];
    assert_eq!(plan["mode"]["wan"], "ens3");
    assert_eq!(plan["mode"]["lan"], serde_json::json!(["ens4"]));
    assert_eq!(
        plan["selected_macs"],
        serde_json::json!([
            {"name": "ens3", "mac": "52:54:00:12:34:01"},
            {"name": "ens4", "mac": "52:54:00:12:34:02"}
        ])
    );
    let id = pending["transaction_id"].as_str().unwrap();
    assert_success(
        &h.command()
            .args(["network", "confirm", "--transaction", id, "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    assert_eq!(read_only_transaction(&h.territory)["phase"], "committed");
    assert_host_services_masked(&h, &units);
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(state["last_transaction_id"], id);
}

#[test]
fn network_confirm_can_retry_after_correcting_the_lan_setup() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("network-correct-lan", "healthy", 30_000);
    h.seed_host_services();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
    config["network_confirm_timeout_ms"] = 180_000.into();
    write_json(&h.runtime_config, &config);
    assert_success(&h.run_takeover());
    let pending = read_only_transaction(&h.territory);
    assert_eq!(pending["phase"], "awaiting_network_confirmation");
    let id = pending["transaction_id"].as_str().unwrap();
    let pid = h.running_pid();
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let confirm = || {
        h.command()
            .args(["network", "confirm", "--transaction", id, "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap()
    };
    let reject = |reason: &str| {
        let previous = h.operation_records();
        let failed = confirm();
        assert_eq!(failed.status.code(), Some(6), "{failed:?}");
        let records = h.operation_records();
        assert_eq!(records.len(), previous.len() + 1);
        let record = records
            .iter()
            .find(|r| !previous.iter().any(|old| old["id"] == r["id"]))
            .unwrap();
        assert_eq!(record["kind"], "network_confirm");
        assert_eq!(record["network_transaction"], id);
        assert_eq!(record["status"], "failed");
        assert_eq!(record["exit_code"], 6);
        let message = record["message"].as_str().unwrap();
        assert!(message.contains(reason), "expected {reason}, got {message}");
        assert_eq!(read_only_transaction(&h.territory), pending);
        assert!(!h.state_path().exists());
        assert_eq!(h.running_pid(), pid);
    };

    let lan = h.host.join("sys/class/net/ens4");
    let unplugged = h.host.join("unplugged");
    std::fs::rename(&lan, &unplugged).unwrap();
    reject("selected interface ens4 disappeared");
    std::fs::rename(&unplugged, &lan).unwrap();
    let address = lan.join("address");
    let original = std::fs::read(&address).unwrap();
    std::fs::write(&address, "52:54:00:12:34:03\n").unwrap();
    reject("selected interface ens4 changed MAC");
    std::fs::write(&address, original).unwrap();
    let original = std::fs::read(&h.ip_state).unwrap();
    std::fs::write(&h.ip_state, "missing-address\n").unwrap();
    reject("br_lan does not have expected address");
    std::fs::write(&h.ip_state, "detached\n").unwrap();
    reject("ens4 is not attached to br_lan");
    std::fs::write(&h.ip_state, original).unwrap();

    assert_success(&confirm());
    assert_eq!(read_only_transaction(&h.territory)["phase"], "committed");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(state["last_transaction_id"], id);
}

#[test]
fn network_takeover_confirms_from_any_ssh_session() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("network-confirm", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed with {:?}\nstdout:\n{}\nstderr:\n{}\nservice log:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        harness.service_log()
    );
    assert!(
        !harness.state_path().exists(),
        "a takeover install must not commit state before confirmation"
    );
    let transaction = read_only_transaction(&harness.territory);
    assert_eq!(transaction["phase"], "awaiting_network_confirmation");
    assert_eq!(
        transaction["network_takeover"]["plan"]["mode"]["mode"],
        "routed_lan"
    );
    // Before the first commit this record is the only source of the installation root.
    let id = transaction["transaction_id"].as_str().unwrap();
    let path = harness.transactions_dir().join(format!("{id}.json"));
    let original = std::fs::read(&path).unwrap();
    let mut invalid = transaction.clone();
    invalid["network_takeover"]["plan"]["mode"]["management"]["prefix"] = 0.into();
    for damaged in [b"{".to_vec(), serde_json::to_vec(&invalid).unwrap()] {
        std::fs::write(&path, &damaged).unwrap();
        let status = harness.network_command(&["status"]);
        assert_eq!(status.status.code(), Some(6), "{status:?}");
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        assert!(!harness.state_path().exists());
    }
    std::fs::write(&path, original).unwrap();
    assert_success(&harness.network_command(&["status"]));
    assert!(
        !harness.config_path().exists(),
        "the repository record must not be written before network confirmation"
    );

    let init: toml::Value = toml::from_str(
        &std::fs::read_to_string(harness.install_root.join("data/landscape_init.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(init["ipconfigs"][0]["iface_name"].as_str(), Some("ens3"));
    assert_eq!(
        init["ipconfigs"][0]["ip_model"]["t"].as_str(),
        Some("static")
    );
    assert_eq!(
        init["ipconfigs"][0]["ip_model"]["ipv4"].as_str(),
        Some("198.51.100.20")
    );
    assert_eq!(
        init["ipconfigs"][0]["ip_model"]["default_router_ip"].as_str(),
        Some("198.51.100.1")
    );
    assert!(init.get("static_nat_mappings_v4").is_none());
    assert_eq!(init["route_wans"][0]["iface_name"].as_str(), Some("ens3"));
    assert_eq!(init["route_lans"][0]["iface_name"].as_str(), Some("br_lan"));
    assert_eq!(
        init["dhcpv4_services"][0]["config"]["server_ip_addr"].as_str(),
        Some("192.168.10.1")
    );
    assert_eq!(
        init["dhcpv4_services"][0]["config"]["ip_range_start"].as_str(),
        Some("192.168.10.100")
    );
    assert_eq!(
        init["dhcpv4_services"][0]["config"]["ip_range_end"].as_str(),
        Some("192.168.10.255")
    );
    assert_host_services_masked(
        &harness,
        &[
            "NetworkManager.service",
            "firewalld.service",
            "systemd-resolved.service",
        ],
    );

    let calls = std::fs::read_to_string(harness.world.path("systemctl-calls.jsonl")).unwrap();
    assert!(!calls.contains("\"start\",\"lkit-network-"));
    let pending = read_only_transaction(&harness.territory);
    assert!(pending["network_takeover"]["boot_id"].as_str().is_some());
    let resolved_stop = calls.find("\"stop\",\"systemd-resolved.service\"").unwrap();
    let network_manager_stop = calls.find("\"stop\",\"NetworkManager.service\"").unwrap();

    assert!(resolved_stop < network_manager_stop);

    let daemon_config = format!("[flare]\npsk = \"{}\"\n", "ab".repeat(32));
    std::fs::write(harness.config_path(), &daemon_config).unwrap();
    let runtime = harness.daemon_runtime();
    let _daemon = harness.spawn_daemon(&runtime);
    let confirm = harness
        .command()
        .args(["network", "confirm", "--test-runtime"])
        .arg(&runtime)
        .output()
        .unwrap();
    assert_success(&confirm);
    assert_eq!(
        std::fs::read_to_string(&harness.ip_state).unwrap(),
        "pre\n",
        "confirmation removed the WAN address managed by the static plan"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], VERSION);
    assert_eq!(
        std::fs::read_to_string(harness.config_path()).unwrap(),
        daemon_config,
        "network confirm must preserve daemon config"
    );
    let transaction = read_only_transaction(&harness.territory);
    assert_eq!(transaction["phase"], "committed");
    assert!(
        std::fs::read_dir(harness.host.join("units"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("lkit-network-"))
    );
}

#[test]
fn console_blocks_on_pending_network_takeover() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("console-pending-takeover", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let transaction = read_only_transaction(&harness.territory);
    assert_eq!(transaction["phase"], "awaiting_network_confirmation");

    // The offline screen still blocks navigation and permits deferring the decision.
    let mut pty = Pty::open();
    let mut command = harness.command();
    attach_pty(&mut command, &pty);
    let mut child = command.env("LKIT_LANG", "en").spawn().unwrap();
    let entered = pty.read_until("Later", Duration::from_secs(10));
    assert!(
        entered.contains("awaiting_network_confirmation"),
        "{entered:?}"
    );
    assert!(!entered.contains("Navigation"), "{entered:?}");
    pty.master.write_all(b"\r").unwrap();
    let exited = pty.read_until("\x1b[?1049l", Duration::from_secs(5));
    let status = child.wait().unwrap();
    assert!(status.success(), "later exit failed: {exited:?}");
    assert!(
        pty.echo_enabled(),
        "blocking screen exit did not restore terminal echo"
    );

    // Only the daemon can authorize a decision. Check the rendered screen since
    // the first snapshot can arrive after the terminal's initial paint.
    let _daemon = harness.spawn_daemon(&harness.daemon_runtime());
    let mut terminal = termlens::Terminal::builder()
        .size(80, 24)
        .env_clear()
        .env("LKIT_TERRITORY", &harness.territory)
        .env("LKIT_GLOBAL_DIR", harness.host.join("usr/local"))
        .env("LKIT_LANG", "en")
        .timeout(Duration::from_secs(10))
        .spawn(LKIT)
        .unwrap();
    terminal
        .wait_until(|screen| {
            screen.contains("awaiting_network_confirmation")
                && screen.contains("auto rollback")
                && screen.contains("Confirm now")
                && !screen.contains("Navigation")
        })
        .unwrap();
    terminal.send(termlens::Key::Enter).unwrap();
    assert!(terminal.wait_exit().unwrap().success());
    assert_eq!(
        read_only_transaction(&harness.territory)["phase"],
        "awaiting_network_confirmation"
    );
}

#[test]
fn takeover_timeout_survives_daemon_restart_with_a_longer_window() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("network-deadline", "healthy", 30_000);
    h.seed_host_services();
    let runtime = h.daemon_runtime();
    let daemon = h.spawn_daemon_with_timeout(&runtime, 20, None);
    let installed = h.run_takeover_with_runtime(&runtime);
    assert_success(&installed);
    let tx = read_only_transaction(&h.territory);
    assert_eq!(tx["phase"], "awaiting_network_confirmation");
    let deadline = tx["network_takeover"]["confirmation_deadline"]
        .as_str()
        .unwrap();
    let deadline = chrono::DateTime::parse_from_rfc3339(deadline).unwrap();
    let published =
        chrono::DateTime::parse_from_rfc3339(tx["updated_at"].as_str().unwrap()).unwrap();
    assert!((19_000..=20_000).contains(&(deadline - published).num_milliseconds()));
    assert!(String::from_utf8_lossy(&installed.stderr).contains(&deadline.to_rfc3339()));
    let pending = h.operation_records().pop().unwrap();
    assert_eq!(pending["status"], "awaiting_confirmation");
    drop(daemon);
    let point = "network-rolling-back";
    let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
    std::fs::write(&gate, b"pause").unwrap();
    let _replacement = h.spawn_daemon_with_timeout(&runtime, 3600, Some(point));
    assert_eq!(read_only_transaction(&h.territory), tx);
    wait_for_checkpoint(&h, point, "install");
    let rolling = read_only_transaction(&h.territory);
    std::fs::remove_file(gate).unwrap();
    assert_eq!(rolling["transaction_id"], tx["transaction_id"]);
    assert_eq!(rolling["phase"], "rolling_back");
    let started =
        chrono::DateTime::parse_from_rfc3339(rolling["updated_at"].as_str().unwrap()).unwrap();
    assert!((0..=30_000).contains(&(started - deadline).num_milliseconds()));
    h.wait_for_status(&pending, "failed", Duration::from_secs(60));
    let rolled_back = read_only_transaction(&h.territory);
    assert_eq!(rolled_back["phase"], "rolled_back");
    assert_eq!(
        rolled_back["network_takeover"]["confirmation_deadline"],
        tx["network_takeover"]["confirmation_deadline"]
    );
    let finished =
        chrono::DateTime::parse_from_rfc3339(rolled_back["updated_at"].as_str().unwrap()).unwrap();
    assert!(finished >= deadline);
    assert!(!h.state_path().exists());
    assert!(!h.install_root.join("current").exists());
    assert_host_services_restored(
        &h,
        &[
            "NetworkManager.service",
            "firewalld.service",
            "systemd-resolved.service",
        ],
    );
}

#[test]
fn automatic_network_rollback_restores_host_services() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("network-rollback", "healthy", 10_000);
    harness.seed_host_services();
    let custom = harness.host.join("units/custom.target.wants");
    std::fs::create_dir_all(&custom).unwrap();
    let link = custom.join("NetworkManager.service");
    std::os::unix::fs::symlink("../NetworkManager.service", &link).unwrap();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pending = read_only_transaction(&harness.territory);
    let recovery_units = [
        pending["network_takeover"]["rollback_service"]
            .as_str()
            .unwrap()
            .to_string(),
        pending["network_takeover"]["rollback_timer"]
            .as_str()
            .unwrap()
            .to_string(),
        pending["network_takeover"]["boot_rollback_service"]
            .as_str()
            .unwrap()
            .to_string(),
    ];
    let retry_before_rollback = harness.run();
    assert_eq!(retry_before_rollback.status.code(), Some(1));
    let retry_error = String::from_utf8_lossy(&retry_before_rollback.stderr);
    assert!(retry_error.contains("lkit network status"));
    assert!(retry_error.contains("lkit network confirm"));
    assert!(retry_error.contains("lkit network rollback"));
    assert!(harness.install_root.join("data").exists());
    let rollback = harness.network_command(&["rollback", "--automatic"]);
    assert_success(&rollback);
    assert!(!harness.state_path().exists());
    assert!(!harness.install_root.join("current").exists());
    assert!(!harness.install_root.join("data").exists());
    let transaction = read_only_transaction(&harness.territory);
    assert_eq!(transaction["phase"], "rolled_back");
    assert_host_services_restored(
        &harness,
        &[
            "NetworkManager.service",
            "firewalld.service",
            "systemd-resolved.service",
        ],
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        PathBuf::from("../NetworkManager.service")
    );
    let calls = std::fs::read_to_string(harness.world.path("systemctl-calls.jsonl")).unwrap();
    let host_units = [
        "NetworkManager.service",
        "firewalld.service",
        "systemd-resolved.service",
    ];
    let actions: Vec<Vec<String>> = calls
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let first_stop = actions
        .iter()
        .position(|args| {
            args.first().map(String::as_str) == Some("stop")
                && args
                    .last()
                    .is_some_and(|unit| host_units.contains(&unit.as_str()))
        })
        .unwrap();
    for unit in host_units {
        assert!(
            actions[..first_stop]
                .iter()
                .any(|args| args == &["mask", unit])
        );
        assert!(!actions.iter().any(|args| {
            args.last().map(String::as_str) == Some(unit)
                && args
                    .first()
                    .is_some_and(|verb| matches!(verb.as_str(), "enable" | "disable" | "unmask"))
        }));
    }
    for unit in recovery_units {
        assert!(
            !calls.contains(&format!("[\"stop\",\"{unit}\"]")),
            "automatic recovery attempted to stop its own recovery unit {unit}"
        );
    }
    std::fs::write(&harness.password, b"DifferentSecret456\n").unwrap();
    let reinstall = harness.run();
    assert_success(&reinstall);
}

#[test]
fn network_rollback_failure_preserves_scene_for_retry() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("network-rollback-failure", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert_success(&output);

    let current = harness.install_root.join("current");
    std::fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink("releases/not-the-takeover-target", &current).unwrap();

    let rollback = harness.network_command(&["rollback", "--automatic"]);
    assert_eq!(rollback.status.code(), Some(6));
    let transaction = read_only_transaction(&harness.territory);
    assert_eq!(transaction["phase"], "rolling_back");
    assert_eq!(
        std::fs::read_link(&current).unwrap(),
        PathBuf::from("releases/not-the-takeover-target")
    );
    assert!(harness.install_root.join("data").exists());
    assert!(
        harness
            .install_root
            .join(format!("releases/{VERSION}"))
            .exists()
    );
    std::fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink(format!("releases/{VERSION}"), &current).unwrap();
    assert_success(&harness.network_command(&["rollback", "--automatic"]));
    assert_eq!(
        read_only_transaction(&harness.territory)["phase"],
        "rolled_back"
    );
    assert!(!harness.install_root.join("data").exists());
}

#[test]
fn network_takeover_supports_ifupdown_without_network_manager() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("network-ifupdown", "healthy", 10_000);
    harness.seed_host_service("networking.service");

    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover with ifupdown failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let pending = read_only_transaction(&harness.territory);
    let host_services = pending["network_takeover"]["host_services"]
        .as_array()
        .unwrap();
    let networking = host_services
        .iter()
        .find(|service| service["unit"] == "networking.service")
        .unwrap();
    assert_eq!(networking["installed"], true);
    assert_eq!(networking["active"], true);
    assert_eq!(networking["enable_state"], "enabled");
    let network_manager = host_services
        .iter()
        .find(|service| service["unit"] == "NetworkManager.service")
        .unwrap();
    assert_eq!(network_manager["installed"], false);
    assert_host_services_masked(&harness, &["networking.service"]);
    assert!(
        !harness.host.join("units/NetworkManager.service").exists(),
        "NetworkManager was unexpectedly installed"
    );

    let calls = std::fs::read_to_string(harness.world.path("systemctl-calls.jsonl")).unwrap();
    assert!(calls.contains("[\"stop\",\"networking.service\"]"));
    assert!(
        !calls.contains("[\"stop\",\"NetworkManager.service\"]"),
        "the missing NetworkManager unit was stopped"
    );

    let rollback = harness.network_command(&["rollback", "--automatic"]);
    assert_success(&rollback);
    assert_host_services_restored(&harness, &["networking.service"]);
}

#[test]
fn network_takeover_rejects_other_active_network_manager() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("network-unknown-manager", "healthy", 10_000);
    harness.seed_host_service("wicked.service");

    let output = harness.run_takeover();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("preflight check failed: unknown network manager wicked.service is active")
    );
    assert!(
        !harness.transactions_dir().exists(),
        "preflight created a transaction before rejecting an unknown manager"
    );
}

#[test]
fn native_network_actions_survive_observer_disconnect_and_daemon_crash() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (action, point, outcome) in [
        ("confirm", "network-finalizing", "committed"),
        ("confirm", "before-result", "committed"),
        ("rollback", "network-rolling-back", "rolled_back"),
        ("rollback", "before-result", "rolled_back"),
    ] {
        let h = InstallHarness::new("network-native-crash", "healthy", 10_000);
        h.seed_host_services();
        h.seed_host_service("systemd-networkd.service");
        h.seed_host_service("systemd-networkd.socket");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
        config["network_confirm_timeout_ms"] = 180_000.into();
        write_json(&h.runtime_config, &config);
        assert_success(&h.run_takeover());
        let tx = read_only_transaction(&h.territory);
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
                .args(["network", action, "--test-runtime"])
                .arg(&runtime)
                .spawn()
                .unwrap(),
        );
        wait_for_checkpoint(&h, point, &format!("network_{action}"));
        let record = || -> serde_json::Value {
            let paths: Vec<_> = std::fs::read_dir(h.run_dir().join("operations"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
                .collect();
            assert_eq!(paths.len(), 1);
            serde_json::from_slice(&std::fs::read(paths[0].path()).unwrap()).unwrap()
        };
        let before = record();
        assert_eq!(before["network_transaction"], tx["transaction_id"]);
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
        let replacement = h.spawn_daemon(&runtime);
        h.wait_for_status(&before, "succeeded", Duration::from_secs(50));
        let completed = record();
        assert_eq!(completed["id"], before["id"]);
        assert_eq!(completed["transaction_id"], tx["transaction_id"]);
        assert_eq!(completed["exit_code"], 0);
        drop(replacement);
        // Observe a second scheduler pass with the terminal receipt on disk.
        let _restarted = h.restart_with_terminal_queue(&runtime);
        assert_eq!(record(), completed, "terminal receipt was rewritten");
        assert_eq!(read_only_transaction(&h.territory)["phase"], outcome);
        assert_eq!(h.state_path().exists(), action == "confirm");
        if action == "rollback" {
            assert!(!h.install_root.join("data").exists());
            for unit in [
                "systemd-networkd.service",
                "systemd-networkd.socket",
                "NetworkManager.service",
                "firewalld.service",
                "systemd-resolved.service",
            ] {
                assert_eq!(
                    std::fs::read_to_string(
                        h.host.join("systemd-state/units").join(unit).join("active")
                    )
                    .unwrap()
                    .trim(),
                    "active"
                );
            }
        }
    }
}

#[test]
fn networkd_takeover_preserves_startup_choices_and_restores_the_group() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for confirm in [false, true] {
        let h = InstallHarness::new("networkd-takeover", "healthy", 10_000);
        for unit in [
            "systemd-networkd.socket",
            "systemd-networkd.service",
            "systemd-networkd-wait-online.service",
            "systemd-networkd-wait-online@ens3.service",
            r"systemd-networkd-wait-online@enp\x2ds0.service",
            "systemd-networkd-wait-online@.service",
        ] {
            h.seed_host_service(unit);
        }
        let states = h.host.join("systemd-state/units");
        std::fs::remove_file(states.join("systemd-networkd-wait-online@.service/active")).unwrap();
        let socket = states.join("systemd-networkd.socket");
        std::fs::remove_file(socket.join("enabled")).unwrap();
        std::fs::remove_file(socket.join("active")).unwrap();
        let wait = states.join("systemd-networkd-wait-online.service");
        std::fs::remove_file(wait.join("active")).unwrap();
        std::fs::write(wait.join("masked"), "masked-runtime\n").unwrap();
        assert_success(&h.run_takeover());
        for unit in [
            "systemd-networkd.socket",
            "systemd-networkd.service",
            "systemd-networkd-wait-online.service",
            "systemd-networkd-wait-online@ens3.service",
            r"systemd-networkd-wait-online@enp\x2ds0.service",
            "systemd-networkd-wait-online@.service",
        ] {
            assert!(states.join(unit).join("masked").exists());
            assert!(!states.join(unit).join("active").exists());
        }
        assert!(!socket.join("enabled").exists());
        assert!(states.join("systemd-networkd.service/enabled").exists());
        if confirm {
            assert_success(&h.network_command(&["confirm"]));
            assert!(states.join("systemd-networkd.service/masked").exists());
        } else {
            assert_success(&h.network_command(&["rollback", "--automatic"]));
            assert!(states.join("systemd-networkd.service/active").exists());
            assert!(!states.join("systemd-networkd.service/masked").exists());
            assert!(!socket.join("active").exists());
            assert!(!socket.join("enabled").exists());
            assert!(!socket.join("masked").exists());
            assert_eq!(
                std::fs::read_to_string(wait.join("masked")).unwrap().trim(),
                "masked-runtime"
            );
        }
        let calls = std::fs::read_to_string(h.world.path("systemctl-calls.jsonl")).unwrap();
        for line in calls
            .lines()
            .filter(|line| line.contains("systemd-networkd"))
        {
            assert!(
                !line.contains("[\"disable\"") && !line.contains("[\"enable\""),
                "{line}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod terminals {
    use super::*;
    use serde_json::Value;
    use termlens::{Key, Terminal};

    fn terminal(h: &InstallHarness, id: &str) -> Terminal {
        let mut term = Terminal::builder()
            .size(110, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(30))
            .spawn(LKIT)
            .unwrap();
        term.wait_until(|s| s.contains("Confirm now")).unwrap();
        term.send(Key::F(4)).unwrap();
        term.wait_until(|s| {
            s.contains(id) && s.contains("C Confirm network") && s.contains("R Roll back")
        })
        .unwrap();
        term
    }

    fn records(h: &InstallHarness) -> Vec<Value> {
        let output = h.command().args(["operation", "list"]).output().unwrap();
        assert_success(&output);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn pending_takeover(name: &str) -> InstallHarness {
        let h = InstallHarness::new(name, "healthy", 10_000);
        h.seed_host_services();
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
        config["network_confirm_timeout_ms"] = 180_000.into();
        write_json(&h.runtime_config, &config);
        assert_success(&h.run_takeover());
        h
    }

    fn observe_countdown(h: &InstallHarness, id: &str) {
        let mut watch = Terminal::builder()
            .size(130, 32)
            .env_clear()
            .env("TERM", "xterm-256color")
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_LANG", "en")
            .args(["status", "--watch"])
            .timeout(Duration::from_secs(15))
            .spawn(LKIT)
            .unwrap();
        // No decision, queue change or daemon restart drives this update.
        let mut first = None;
        watch
            .wait_until(|screen| {
                let text = screen.text();
                let Some((_, tail)) = text.split_once("Verify network access · ") else {
                    return false;
                };
                assert!(!tail.contains("Verify network access"), "{text}");
                let Some(clock) = tail.split_whitespace().next() else {
                    return false;
                };
                if !text.contains(id) || clock.len() != 5 || !clock.contains(':') {
                    return false;
                }
                clock < first.get_or_insert_with(|| clock.to_owned()).as_str()
            })
            .unwrap();
        watch.send(Key::Ctrl('c')).unwrap();
        assert_eq!(watch.wait_exit().unwrap().code(), Some(130));
        assert!(records(h).is_empty());
    }

    fn takeover(cancel_first: bool) {
        let h = pending_takeover("dual-terminal");
        let tx = read_only_transaction(&h.territory);
        let id = tx["transaction_id"].as_str().unwrap();

        // Prevent claiming the decision until both terminals have observed it.
        let lock = std::fs::File::open(h.run_dir().join("install.lock")).unwrap();
        lock.lock().unwrap();
        let runtime = h.daemon_runtime();
        let mut daemon = h.spawn_daemon(&runtime);
        let socket = h.run_dir().join("control/daemon.sock");
        if !cancel_first {
            observe_countdown(&h, id);
        }
        let mut a = terminal(&h, id);
        let mut b = terminal(&h, id);
        b.send(Key::Char('r')).unwrap();
        b.wait_until(|s| s.contains("Undo network changes?"))
            .unwrap();
        a.send(Key::Char('c')).unwrap();
        a.wait_until(|s| s.contains("Enter to confirm")).unwrap();
        a.send(Key::Enter).unwrap();
        b.wait_until(|s| s.contains("Target changed") && !s.contains("Undo network changes?"))
            .unwrap();
        b.send(Key::Enter).unwrap();
        let queued = records(&h);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["network_transaction"], id);
        assert_eq!(queued[0]["status"], "queued");
        let first = queued[0]["id"].as_str().unwrap();
        a.wait_until(|s| s.contains(first)).unwrap();
        drop(a); // The observer disappears while its request is still queued.
        let decision = |action: &str| {
            h.command()
                .args(["--lang", "en", "network", action, "--transaction", id])
                .output()
                .unwrap()
        };
        let conflict = decision("rollback");
        assert!(!conflict.status.success());
        assert!(
            String::from_utf8_lossy(&conflict.stderr).contains(first),
            "{conflict:?}"
        );
        assert_eq!(records(&h).len(), 1);

        b.send(Key::Down).unwrap();
        b.wait_until(|s| s.contains(first) && s.contains("X Cancel"))
            .unwrap();
        daemon.crash();
        b.wait_until(|s| s.contains("lkit daemon is not running") && !s.contains("X Cancel"))
            .unwrap();
        let _replacement = h.spawn_daemon(&runtime);
        b.wait_until(|s| s.contains(first) && s.contains("X Cancel"))
            .unwrap();
        assert_eq!(records(&h), queued, "restart changed an unclaimed decision");
        assert_eq!(read_only_transaction(&h.territory), tx);

        if cancel_first {
            // An unreachable endpoint must never cause a local queue write.
            let moved = socket.with_extension("offline");
            std::fs::rename(&socket, &moved).unwrap();
            let cancel = h
                .command()
                .args(["operation", "cancel", first])
                .output()
                .unwrap();
            std::fs::rename(&moved, &socket).unwrap();
            assert!(!cancel.status.success());
            assert_eq!(records(&h)[0]["status"], "queued");
            b.send(Key::Char('x')).unwrap();
            b.wait_until(|s| s.contains("Cancel this task?")).unwrap();
            b.send(Key::Enter).unwrap();
            b.wait_until(|s| s.contains("Cancellation requested") && s.contains("exit 130"))
                .unwrap();
            assert_eq!(records(&h)[0]["status"], "cancelled");
            b.send(Key::Up).unwrap();
            b.wait_until(|s| s.contains(id) && s.contains("R Roll back"))
                .unwrap();
            b.send(Key::Char('r')).unwrap();
            b.wait_until(|s| s.contains("Undo network changes?"))
                .unwrap();
            b.send(Key::Enter).unwrap();
            b.wait_until(|s| s.contains("lkit: operation")).unwrap();
            drop(lock);
            assert!(b.wait_exit().unwrap().success());
            assert_eq!(read_only_transaction(&h.territory)["phase"], "rolled_back");
            assert!(!h.state_path().exists());
            let entries = records(&h);
            assert_eq!(entries.len(), 2);
            assert!(
                entries
                    .iter()
                    .any(|op| op["kind"] == "network_rollback" && op["status"] == "succeeded")
            );
        } else {
            drop(lock);
            h.wait_for_status(&queued[0], "succeeded", Duration::from_secs(50));
            b.wait_until(|s| s.contains("exit 0")).unwrap();
            let retry = decision("confirm");
            assert_success(&retry);
            assert!(String::from_utf8_lossy(&retry.stderr).contains(first));
            assert_eq!(records(&h).len(), 1);
            assert_eq!(read_only_transaction(&h.territory)["phase"], "committed");
            assert!(h.state_path().exists());
        }
    }

    #[test]
    fn concurrent_clients_cannot_commit_opposite_network_decisions() {
        if !e2e_enabled() {
            return;
        }
        require_fixture_root();
        let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let h = pending_takeover("decision-race");
        let tx = read_only_transaction(&h.territory);
        let id = tx["transaction_id"].as_str().unwrap();
        let lock = std::fs::File::open(h.run_dir().join("install.lock")).unwrap();
        lock.lock().unwrap();
        let _daemon = h.spawn_daemon(&h.daemon_runtime());
        // Both clients can enqueue. Only the losing client can exit until
        // the install lock is released, regardless of scheduling order.
        let submit = |action: &'static str| async {
            tokio::process::Command::from(h.command())
                .args(["--lang", "en", "network", action, "--transaction", id])
                .kill_on_drop(true)
                .output()
                .await
                .unwrap()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let confirm = submit("confirm");
            let rollback = submit("rollback");
            tokio::pin!(confirm, rollback);
            let (lost, confirmed) = tokio::select! {
                output = &mut confirm => (output, false),
                output = &mut rollback => (output, true),
                _ = tokio::time::sleep(Duration::from_secs(30)) => panic!("neither client received a conflict"),
            };
            let queued = records(&h);
            assert_eq!(queued.len(), 1, "{lost:?}");
            let op = queued[0]["id"].as_str().unwrap();
            assert_eq!(queued[0]["network_transaction"], id);
            assert_eq!(queued[0]["status"], "queued");
            assert_eq!(queued[0]["kind"], if confirmed { "network_confirm" } else { "network_rollback" });
            assert!(!lost.status.success() && String::from_utf8_lossy(&lost.stderr).contains(op), "{lost:?}");
            drop(lock);
            let winner = tokio::time::timeout(Duration::from_secs(60), async {
                if confirmed { confirm.await } else { rollback.await }
            }).await.expect("decision did not finish");
            assert_success(&winner);
            assert!(String::from_utf8_lossy(&winner.stderr).contains(op), "{winner:?}");
            let done = records(&h);
            assert_eq!(done.len(), 1);
            assert_eq!(done[0]["id"], op);
            assert_eq!(done[0]["status"], "succeeded");
            assert_eq!(read_only_transaction(&h.territory)["phase"], if confirmed { "committed" } else { "rolled_back" });
            assert_eq!(h.state_path().exists(), confirmed);
        });
    }

    #[test]
    fn disconnected_confirmation_is_observed_and_reuses_its_receipt() {
        if !e2e_enabled() {
            return;
        }
        require_fixture_root();
        let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        takeover(false);
    }

    #[test]
    fn another_terminal_can_cancel_a_queued_confirmation_then_roll_back() {
        if !e2e_enabled() {
            return;
        }
        require_fixture_root();
        let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        takeover(true);
    }
}
