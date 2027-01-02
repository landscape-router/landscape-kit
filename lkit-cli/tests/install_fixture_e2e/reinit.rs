use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output};

use super::support::*;

fn run_reinit(harness: &InstallHarness, password: &Path) -> Output {
    run_reinit_with(harness, password, &harness.runtime_config, false)
}

fn run_reinit_with(
    harness: &InstallHarness,
    password: &Path,
    runtime: &Path,
    allow_no_backup: bool,
) -> Output {
    let mut pty = Pty::open();
    let mut command = harness.command();
    command
        .env("LKIT_LANG", "en")
        .env("LKIT_TEST_TTY", &pty.slave_path)
        .args(["reinit", "--admin-user", "admin", "--password-file"])
        .arg(password)
        .arg("--test-runtime")
        .arg(runtime);
    // Network plan, destructive confirmation, optional backup prompt, network window.
    pty.master.write_all(b"1\n1\n\n\n\nyes\n").unwrap();
    if allow_no_backup {
        command.arg("--allow-no-backup");
    } else {
        pty.master.write_all(b"yes\n").unwrap();
    }
    pty.master.write_all(b"yes\n").unwrap();
    command.output().unwrap()
}

fn assert_no_protection_backup(h: &InstallHarness) {
    for entry in std::fs::read_dir(h.backups_dir()).unwrap() {
        let path = entry.unwrap().path();
        assert_ne!(path.extension().and_then(|ext| ext.to_str()), Some("lkb"));
    }
}

// A retry leaves multiple reinit records. Follow the state written by confirm or rollback.
fn last_transaction(h: &InstallHarness) -> serde_json::Value {
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    let id = state["last_transaction_id"].as_str().unwrap();
    let path = h.transactions_dir().join(format!("{id}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn reinit_rebuilds_network_config_and_commits_after_confirmation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (harness, _territory) =
        InstallHarness::new("reinit", "healthy", 10_000).with_tmpfs_territory();
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(&harness.network_command(&["confirm"]));
    let units = [
        "NetworkManager.service",
        "firewalld.service",
        "systemd-resolved.service",
    ];
    assert_host_services_masked(&harness, &units);

    let backups_before = std::fs::read_dir(harness.backups_dir()).unwrap().count();
    let new_password = harness.world.path("reinit-password");
    std::fs::write(&new_password, b"NewSecret456\n").unwrap();
    std::fs::set_permissions(&new_password, std::fs::Permissions::from_mode(0o600)).unwrap();

    // The proposed LAN falls inside the detected WAN's 198.51.100.0/24.
    let installed = read_only_transaction(&harness.territory);
    let state_before = std::fs::read(harness.state_path()).unwrap();
    let init_path = harness.install_root.join("data/landscape_init.toml");
    let init_before = std::fs::read(&init_path).unwrap();
    let pid = harness.running_pid();
    let mut cli = Confirmation::start(
        harness
            .command()
            .args(["reinit", "--admin-user", "admin", "--password-file"])
            .arg(&new_password)
            .arg("--test-runtime")
            .arg(&harness.runtime_config),
    );
    cli.answer("Select an option", "1");
    cli.answer("Select LAN interfaces", "1");
    cli.answer("Management IPv4 address", "198.51.100.129/25");
    cli.answer("LAN DHCP range start", "");
    cli.answer("LAN DHCP range end", "");
    cli.expect_message("WAN and LAN subnets must not overlap");
    cli.expect_exit(2);
    assert_eq!(read_only_transaction(&harness.territory), installed);
    assert_eq!(std::fs::read(harness.state_path()).unwrap(), state_before);
    assert!(std::fs::read(&init_path).unwrap() == init_before);
    assert_eq!(harness.running_pid(), pid);
    assert_host_services_masked(&harness, &units);
    assert_eq!(
        std::fs::read_dir(harness.backups_dir()).unwrap().count(),
        backups_before
    );

    let reinit = run_reinit(&harness, &new_password);
    assert!(
        reinit.status.success(),
        "reinit failed with {:?}\nstdout:\n{}\nstderr:\n{}\nservice log:\n{}",
        reinit.status.code(),
        String::from_utf8_lossy(&reinit.stdout),
        String::from_utf8_lossy(&reinit.stderr),
        harness.service_log()
    );
    assert_eq!(
        transaction_of_operation(&harness.territory, "reinit")["phase"],
        "awaiting_network_confirmation",
        "reinit must always enter the network confirmation window"
    );
    assert!(
        harness.state_path().exists(),
        "the pending state must be written before confirmation"
    );
    let backups_after = std::fs::read_dir(harness.backups_dir()).unwrap().count();
    assert!(
        backups_after > backups_before,
        "reinit must create a protection .lkb backup"
    );
    let init: toml::Value = toml::from_str(&std::fs::read_to_string(init_path).unwrap()).unwrap();
    assert_eq!(init["version"].as_str(), Some(VERSION));
    assert_eq!(
        init["dhcpv4_services"][0]["config"]["server_ip_addr"].as_str(),
        Some("192.168.10.1")
    );
    assert_eq!(
        init["config"]["auth"]["admin_pass"].as_str(),
        Some("NewSecret456"),
        "the new init config must carry the newly entered credentials"
    );

    assert_success(&harness.network_command(&["confirm"]));
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], VERSION);
    assert_eq!(
        transaction_of_operation(&harness.territory, "reinit")["phase"],
        "committed"
    );
    assert!(
        harness
            .install_root
            .join("data/landscape_init.lock")
            .is_file(),
        "the rebuilt data directory must be initialized"
    );
}

/// REI-01:无有效状态(未安装现场)时拒绝,退出码 2,不写任何文件。
#[test]
fn reinit_rejects_without_an_installation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-not-installed", "healthy", 10_000);

    let output = harness
        .command()
        .args(["reinit", "--admin-user", "admin", "--password-file"])
        .arg(&harness.password)
        .args(["--test-runtime"])
        .arg(&harness.runtime_config)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "reinit without an installation must be a usage error\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("install-state.json"),
        "the refusal must explain the missing installation\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !harness.state_path().exists(),
        "no state may be created by a rejected reinit"
    );
}

/// REI-01:宿主网络服务未接管时拒绝,退出码 2,不创建 reinit 事务。
#[test]
fn reinit_rejects_when_network_is_not_taken_over() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-no-takeover", "healthy", 10_000);
    assert_success(&harness.run());

    let output = harness
        .command()
        .args(["reinit", "--admin-user", "admin", "--password-file"])
        .arg(&harness.password)
        .args(["--test-runtime"])
        .arg(&harness.runtime_config)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "reinit without network takeover must be a usage error\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("handed over"),
        "the refusal must explain the missing takeover\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let has_reinit_transaction = std::fs::read_dir(harness.transactions_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .any(|entry| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(entry.path()).unwrap())
                .unwrap()["operation"]
                == "reinit"
        });
    assert!(
        !has_reinit_transaction,
        "a rejected reinit must not create a transaction"
    );
    assert!(
        harness.state_path().exists(),
        "the existing installation state must be untouched"
    );
}

/// REI-02:交互确认拒绝时先于任何修改返回(退出码 1),不创建事务、不创建
/// `.lkb`、不停止服务、不改写数据。
#[test]
fn reinit_refused_confirmation_leaves_no_side_effects() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-refused", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(&harness.network_command(&["confirm"]));

    let backups_before = std::fs::read_dir(harness.backups_dir()).unwrap().count();
    let init_path = harness.install_root.join("data/landscape_init.toml");
    let init_before = std::fs::read_to_string(&init_path).unwrap();
    let new_password = harness.world.path("reinit-refused-password");
    std::fs::write(&new_password, b"NewSecret456\n").unwrap();
    std::fs::set_permissions(&new_password, std::fs::Permissions::from_mode(0o600)).unwrap();

    // 网络计划向导后,第一个确认(重配置计划)输入 no 拒绝。
    let mut pty = Pty::open();
    pty.master.write_all(b"1\n1\n\n\n\nno\n").unwrap();
    let refused = Command::new(LKIT)
        .env(
            lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
            &harness.world.systemctl_config,
        )
        .env("LKIT_TERRITORY", &harness.territory)
        .env("LKIT_TEST_TTY", &pty.slave_path)
        .args(["reinit", "--admin-user", "admin", "--password-file"])
        .arg(&new_password)
        .args(["--test-runtime"])
        .arg(&harness.runtime_config)
        .output()
        .unwrap();
    assert_eq!(
        refused.status.code(),
        Some(1),
        "a refused reinit must fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        std::fs::read_dir(harness.backups_dir()).unwrap().count(),
        backups_before,
        "a refused reinit must not create a protection .lkb"
    );
    assert_eq!(
        std::fs::read_to_string(&init_path).unwrap(),
        init_before,
        "a refused reinit must not touch the data directory"
    );
    let has_reinit_transaction = std::fs::read_dir(harness.transactions_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .any(|entry| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(entry.path()).unwrap())
                .unwrap()["operation"]
                == "reinit"
        });
    assert!(
        !has_reinit_transaction,
        "a refused reinit must not create a transaction"
    );
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert_eq!(
        String::from_utf8_lossy(&active.stdout).trim(),
        "active",
        "the service must keep running after a refused reinit"
    );
}

/// REI-03:导出接口不可用时保持原现场,恢复接口后可以直接重试。
#[test]
fn reinit_blocks_on_missing_export_api_and_retries_with_protection() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("reinit-export-retry", "healthy", 10_000);
    h.seed_host_services();
    assert_success(&h.run_takeover());
    assert_success(&h.network_command(&["confirm"]));
    let state = std::fs::read(h.state_path()).unwrap();
    let data = h.install_root.join("data");
    let init = data.join("landscape_init.toml");
    let original = std::fs::read(&init).unwrap();
    let db = data.join("landscape_db.sqlite");
    let original_db = std::fs::read(&db).unwrap();
    let pid = h.running_pid();
    std::fs::write(&h.password, b"NewSecret456\n").unwrap();

    // Only the export route is missing. Health checks still reach the running service.
    let mut runtime: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
    let base = runtime["export_base_url"].as_str().unwrap();
    runtime["export_base_url"] = format!("{base}/unsupported").into();
    let missing_export = h.world.path("missing-export.json");
    write_json(&missing_export, &runtime);
    let refused = run_reinit_with(&h, &h.password, &missing_export, false);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("returned 404 Not Found"));
    let failed = transaction_of_operation(&h.territory, "reinit");
    assert_eq!(failed["phase"], "failed");
    assert_eq!(failed["no_backup"], false);
    assert!(failed["backup"].is_null());
    assert_no_protection_backup(&h);
    assert_eq!(h.running_pid(), pid);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
    assert!(std::fs::read(&init).unwrap() == original);
    assert_eq!(std::fs::read(&db).unwrap(), original_db);

    assert_success(&run_reinit(&h, &h.password));
    assert_success(&h.network_command(&["confirm"]));
    let retry = last_transaction(&h);
    assert_ne!(retry["transaction_id"], failed["transaction_id"]);
    assert_eq!(retry["operation"], "reinit");
    assert_eq!(retry["phase"], "committed");
    assert_eq!(retry["no_backup"], false);
    let backup = retry["backup"]["backup_id"].as_str().unwrap();
    assert!(h.backups_dir().join(format!("{backup}.lkb")).is_file());
    let rebuilt = std::fs::read_to_string(init).unwrap();
    assert!(rebuilt.contains("NewSecret456"));
}

/// REI-03/08:无保护备份时仍需确认,下一次重建初始化失败仍能恢复已确认的数据。
#[test]
fn reinit_without_backup_can_commit_and_recover_from_failed_initialization() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("reinit-no-backup", "export_error", 10_000);
    h.seed_host_services();
    assert_success(&h.run_takeover());
    assert_success(&h.network_command(&["confirm"]));
    std::fs::write(&h.password, b"NewSecret456\n").unwrap();
    let allowed = run_reinit_with(&h, &h.password, &h.runtime_config, true);
    assert_success(&allowed);
    let warning = String::from_utf8_lossy(&allowed.stderr);
    assert!(
        warning.contains("config export returned status 500"),
        "{warning}"
    );
    assert!(warning.contains("continuing without a portable configuration snapshot"));
    let pending = transaction_of_operation(&h.territory, "reinit");
    assert_eq!(pending["phase"], "awaiting_network_confirmation");
    assert_eq!(pending["no_backup"], true);
    assert!(pending["backup"].is_null());
    assert_no_protection_backup(&h);
    assert_success(&h.network_command(&["confirm"]));
    let committed = last_transaction(&h);
    assert_eq!(committed["transaction_id"], pending["transaction_id"]);
    assert_eq!(committed["phase"], "committed");
    let data = h.install_root.join("data");
    let init = data.join("landscape_init.toml");
    let original = std::fs::read_to_string(&init).unwrap();
    assert!(original.contains("NewSecret456"));
    let db = data.join("landscape_db.sqlite");
    let inode = std::fs::metadata(&db).unwrap().ino();
    let pid = h.running_pid();
    let starts = || {
        std::fs::read_to_string(h.world.path("systemctl-calls.jsonl"))
            .unwrap()
            .matches(r#"["start","landscape-router.service"]"#)
            .count()
    };
    let before = starts();

    // The running process keeps returning 500. Subsequent starts leave existing
    // init artifacts intact, but cannot initialize an empty data directory.
    let path = h.world.path("landscape.json");
    let mut fixture = lkit_test_fixture::LandscapeFixtureConfig::read(&path).unwrap();
    fixture.scenario = lkit_test_fixture::Scenario::MissingInitArtifacts;
    write_json(&path, &serde_json::to_value(fixture).unwrap());
    std::fs::write(&h.password, b"AnotherSecret789\n").unwrap();
    let rolled_back = run_reinit_with(&h, &h.password, &h.runtime_config, true);
    assert_eq!(rolled_back.status.code(), Some(5), "{rolled_back:?}");
    let stderr = String::from_utf8_lossy(&rolled_back.stderr);
    assert!(
        stderr.contains("config export returned status 500"),
        "{stderr}"
    );
    assert!(stderr.contains("previous installation was restored automatically"));
    assert_eq!(starts(), before + 2, "expected both service starts");
    let restored = last_transaction(&h);
    assert_ne!(restored["transaction_id"], committed["transaction_id"]);
    assert_eq!(restored["operation"], "reinit");
    assert_eq!(restored["phase"], "rolled_back");
    assert_eq!(restored["no_backup"], true);
    assert!(restored["backup"].is_null());
    assert_no_protection_backup(&h);
    assert!(std::fs::read_to_string(init).unwrap() == original);
    assert_eq!(std::fs::metadata(db).unwrap().ino(), inode);
    assert_ne!(h.running_pid(), pid);
}

/// REI-08:激活和回滚复检都命中故障探针，原数据恢复，事务保留在回滚中。
#[test]
fn reinit_rolls_back_when_activation_health_check_fails() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-health-fail", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "takeover install failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(&harness.network_command(&["confirm"]));
    let init_path = harness.install_root.join("data/landscape_init.toml");
    let original_init = std::fs::read_to_string(&init_path).unwrap();
    assert!(original_init.contains("Secret123"));

    let new_password = harness.world.path("reinit-health-password");
    std::fs::write(&new_password, b"NewSecret456\n").unwrap();
    std::fs::set_permissions(&new_password, std::fs::Permissions::from_mode(0o600)).unwrap();

    // The repository records each probe and returns 404 for this missing route.
    let mut runtime: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&harness.runtime_config).unwrap()).unwrap();
    runtime["health"]["base_url"] = format!("{}reinit-fault", harness.repository.base_url).into();
    runtime["health"]["startup_timeout_ms"] = 1_500.into();
    let broken_runtime = harness.world.path("reinit-broken-health.json");
    std::fs::write(
        &broken_runtime,
        serde_json::to_vec_pretty(&runtime).unwrap(),
    )
    .unwrap();

    let reinit = run_reinit_with(&harness, &new_password, &broken_runtime, false);
    assert_eq!(
        reinit.status.code(),
        Some(6),
        "the rollback health check must fail with the injected 404\nstdout:\n{}\nstderr:\n{}\nservice log:\n{}",
        String::from_utf8_lossy(&reinit.stdout),
        String::from_utf8_lossy(&reinit.stderr),
        harness.service_log()
    );
    let stderr = String::from_utf8_lossy(&reinit.stderr);
    let probes = harness
        .repository
        .request_paths()
        .into_iter()
        .filter(|path| path == "/reinit-fault/api/docs")
        .count();
    assert!(
        probes >= 2,
        "expected health probes, got {probes}: {stderr}"
    );
    assert_eq!(
        stderr
            .matches("startup did not reach all conditions within")
            .count(),
        2,
        "both activation and rollback must hit the injected probe timeout: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&init_path).unwrap(),
        original_init,
        "the rollback must restore the previous data directory"
    );
    let transaction = transaction_of_operation(&harness.territory, "reinit");
    assert_eq!(transaction["phase"], "rolling_back");
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert_eq!(
        String::from_utf8_lossy(&active.stdout).trim(),
        "active",
        "the rollback must restore the running service"
    );
}

#[test]
fn reinit_rollback_restores_previous_data() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-rollback", "healthy", 10_000);
    harness.seed_host_services();
    let output = harness.run_takeover();
    assert!(output.status.success());
    assert_success(&harness.network_command(&["confirm"]));
    let original_init =
        std::fs::read_to_string(harness.install_root.join("data/landscape_init.toml")).unwrap();
    assert!(original_init.contains("Secret123"));

    let new_password = harness.world.path("reinit-password");
    std::fs::write(&new_password, b"NewSecret456\n").unwrap();
    std::fs::set_permissions(&new_password, std::fs::Permissions::from_mode(0o600)).unwrap();
    let reinit = run_reinit(&harness, &new_password);
    assert!(
        reinit.status.success(),
        "reinit failed:\n{}",
        String::from_utf8_lossy(&reinit.stderr)
    );
    let rebuilt =
        std::fs::read_to_string(harness.install_root.join("data/landscape_init.toml")).unwrap();
    assert!(rebuilt.contains("NewSecret456"));

    let rollback = harness.network_command(&["rollback"]);
    assert_success(&rollback);
    let transaction = transaction_of_operation(&harness.territory, "reinit");
    assert_eq!(transaction["phase"], "rolled_back");
    assert_eq!(transaction["operation"], "reinit");
    let restored =
        std::fs::read_to_string(harness.install_root.join("data/landscape_init.toml")).unwrap();
    assert_eq!(
        restored, original_init,
        "the rollback must restore the previous data directory byte-for-byte"
    );
    assert!(
        harness
            .install_root
            .join("data/landscape_db.sqlite")
            .is_file(),
        "the restored data must contain the original database"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], VERSION);
    assert!(
        std::fs::read_dir(harness.host.join("units"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("lkit-network-")),
        "the rollback must remove the recovery units"
    );
}

#[test]
fn stale_install_decisions_leave_reinit_pending_until_rollback_with_current_id() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("reinit-stale-id", "healthy", 30_000);
    h.seed_host_services();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
    config["network_confirm_timeout_ms"] = 180_000.into();
    write_json(&h.runtime_config, &config);
    assert_success(&h.run_takeover());
    let install = read_only_transaction(&h.territory);
    let old_id = install["transaction_id"].as_str().unwrap();
    let runtime = h.daemon_runtime();
    let decide = |action: &str, target: &str| {
        h.command()
            .env("LKIT_LANG", "en")
            .args(["network", action, "--transaction", target, "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap()
    };
    // Save the receipt a user would see in the first terminal.
    {
        let _daemon = h.spawn_daemon(&runtime);
        assert_success(&decide("confirm", old_id));
    }
    let original_records = h.operation_records();
    assert_eq!(original_records.len(), 1);
    let receipt = &original_records[0];
    assert_eq!(receipt["kind"], "network_confirm");
    assert_eq!(receipt["network_transaction"], old_id);
    assert_eq!(receipt["status"], "succeeded");
    let operation_id = receipt["id"].as_str().unwrap();
    let init = h.install_root.join("data/landscape_init.toml");
    let original = std::fs::read(&init).unwrap();
    std::fs::write(&h.password, b"NewSecret456\n").unwrap();
    assert_success(&run_reinit(&h, &h.password));
    let pending = transaction_of_operation(&h.territory, "reinit");
    assert_eq!(pending["phase"], "awaiting_network_confirmation");
    let id = pending["transaction_id"].as_str().unwrap();
    assert_ne!(id, old_id);
    // Read the current terminal's status before daemon recovery polls the install lock.
    let status = h.network_command(&["status"]);
    assert_success(&status);
    assert!(String::from_utf8_lossy(&status.stdout).contains(id));
    let rebuilt = std::fs::read(&init).unwrap();
    assert!(rebuilt != original);
    let state = std::fs::read(h.state_path()).unwrap();
    let pid = h.running_pid();
    let units = [
        "NetworkManager.service",
        "firewalld.service",
        "systemd-resolved.service",
    ];
    let assert_pending = || {
        assert_eq!(h.operation_records(), original_records);
        assert_eq!(transaction_of_operation(&h.territory, "reinit"), pending);
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert!(std::fs::read(&init).unwrap() == rebuilt);
        assert_eq!(h.running_pid(), pid);
        assert_host_services_masked(&h, &units);
    };
    // A malformed ID must fail at argument parsing even with the daemon offline.
    for action in ["confirm", "rollback"] {
        assert_invalid_transaction_ids(&h, "network", action, id);
        assert_pending();
    }

    let _daemon = h.spawn_daemon(&runtime);
    let replay = decide("confirm", old_id);
    assert_success(&replay);
    assert!(
        String::from_utf8_lossy(&replay.stderr).contains(operation_id),
        "{replay:?}"
    );
    assert_pending();

    let conflict = decide("rollback", old_id);
    assert_eq!(conflict.status.code(), Some(2), "{conflict:?}");
    let error = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        error.contains("Another decision was accepted for this transaction")
            && error.contains(operation_id),
        "{conflict:?}"
    );
    assert_pending();

    // Copying the operation ID instead of the transaction ID cannot target reinit.
    let wrong_id = decide("rollback", operation_id);
    assert_eq!(wrong_id.status.code(), Some(2), "{wrong_id:?}");
    assert!(
        String::from_utf8_lossy(&wrong_id.stderr)
            .contains("The transaction changed or is no longer awaiting confirmation"),
        "{wrong_id:?}"
    );
    assert_pending();

    assert_success(&decide("rollback", id));
    let records = h.operation_records();
    assert_eq!(records.len(), 2);
    assert!(records.contains(receipt));
    let rollback = records
        .iter()
        .find(|r| r["network_transaction"] == id)
        .unwrap();
    assert_eq!(rollback["kind"], "network_rollback");
    assert_eq!(rollback["status"], "succeeded");
    assert_eq!(
        transaction_of_operation(&h.territory, "reinit")["phase"],
        "rolled_back"
    );
    assert!(std::fs::read(init).unwrap() == original);
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(restored["last_transaction_id"], id);
    assert_host_services_masked(&h, &units);
}

#[test]
fn native_reinit_recovers_activation_and_releases_the_queue_for_network_confirmation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for point in ["reinit-activated", "reinit-awaiting"] {
        let h = InstallHarness::new("reinit-native-crash", "healthy", 10_000);
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
        config["network_confirm_timeout_ms"] = 180_000.into();
        write_json(&h.runtime_config, &config);
        h.seed_host_services();
        assert_success(&h.run_takeover());
        assert_success(&h.network_command(&["confirm"]));
        std::fs::write(h.install_root.join("data/original-marker"), b"original").unwrap();
        let runtime = h.daemon_runtime();
        let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
        let mut pty = Pty::open();
        pty.master
            .write_all(b"1\n1\n\n\n\nyes\nyes\nyes\n")
            .unwrap();
        struct Observer(std::process::Child);
        impl Drop for Observer {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let observer = Observer(
            h.command()
                .env("LKIT_TEST_TTY", &pty.slave_path)
                .args(["reinit", "--admin-user", "admin", "--password-file"])
                .arg(&h.password)
                .arg("--test-runtime")
                .arg(&runtime)
                .spawn()
                .unwrap(),
        );
        wait_for_checkpoint(&h, point, "reinit");
        let reinit_record = || -> serde_json::Value {
            std::fs::read_dir(h.run_dir().join("operations"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
                .map(|e| {
                    serde_json::from_slice::<serde_json::Value>(&std::fs::read(e.path()).unwrap())
                        .unwrap()
                })
                .find(|r| r["kind"] == "reinit")
                .unwrap()
        };
        let before = reinit_record();
        assert!(!before.to_string().contains("Secret123"));
        assert!(
            !h.run_dir()
                .join("operations")
                .join(format!("{}.password", before["id"].as_str().unwrap()))
                .exists()
        );
        let before_tx = transaction_of_operation(&h.territory, "reinit");
        assert_eq!(before_tx["schema_version"], 11);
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
        if point == "reinit-activated" {
            h.wait_for_status(&before, "failed", std::time::Duration::from_secs(50));
            assert_eq!(reinit_record()["exit_code"], 5);
            assert_eq!(
                std::fs::read(h.install_root.join("data/original-marker")).unwrap(),
                b"original"
            );
        } else {
            h.wait_for_status(
                &before,
                "awaiting_confirmation",
                std::time::Duration::from_secs(50),
            );
            assert_eq!(
                transaction_of_operation(&h.territory, "reinit")["network_takeover"]["confirmation_deadline"],
                before_tx["network_takeover"]["confirmation_deadline"]
            );
            assert_success(
                &h.command()
                    .args(["network", "confirm", "--test-runtime"])
                    .arg(&runtime)
                    .output()
                    .unwrap(),
            );
            h.wait_for_status(&before, "succeeded", std::time::Duration::from_secs(50));
            assert_eq!(reinit_record()["exit_code"], 0);
        }
        assert_eq!(reinit_record()["id"], before["id"]);
        assert_eq!(reinit_record()["transaction_id"], before["transaction_id"]);
    }
}

#[test]
fn reinit_rejects_reactivated_host_manager_after_committed_takeover() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-host-manager-drift", "healthy", 10_000);
    harness.seed_host_services();
    assert_success(&harness.run_takeover());
    assert_success(&harness.network_command(&["confirm"]));
    let state = std::fs::read(harness.state_path()).unwrap();
    let data = std::fs::read(harness.install_root.join("data/landscape_init.toml")).unwrap();
    let before = transaction_count(&harness.territory);
    // Firewalld remains stopped, but that alone must not authorize reinit.
    assert_success(&systemctl(
        &harness.world,
        &["unmask", "NetworkManager.service"],
    ));
    assert_success(&systemctl(
        &harness.world,
        &["start", "NetworkManager.service"],
    ));
    let output = run_reinit(&harness, &harness.password);
    assert!(
        !output.status.success(),
        "reactivated host manager must block reinit"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("NetworkManager.service"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(transaction_count(&harness.territory), before);
    assert_eq!(std::fs::read(harness.state_path()).unwrap(), state);
    assert_eq!(
        std::fs::read(harness.install_root.join("data/landscape_init.toml")).unwrap(),
        data
    );
}

#[test]
fn reinit_accepts_proven_takeover_without_installed_host_network_services() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("reinit-no-host-services", "healthy", 10_000);
    assert_success(&harness.run_takeover());
    assert_success(&harness.network_command(&["confirm"]));
    let installed = transaction_of_operation(&harness.territory, "install");
    assert!(
        installed["network_takeover"]["host_services"]
            .as_array()
            .unwrap()
            .iter()
            .all(|service| service["installed"] == false)
    );
    assert_success(&run_reinit(&harness, &harness.password));
    assert_eq!(
        transaction_of_operation(&harness.territory, "reinit")["phase"],
        "awaiting_network_confirmation"
    );
    assert_success(&harness.network_command(&["rollback"]));
    assert_eq!(
        transaction_of_operation(&harness.territory, "reinit")["phase"],
        "rolled_back"
    );
}
