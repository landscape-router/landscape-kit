use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use super::support::*;

struct OldInstance {
    child: Child,
}

impl Drop for OldInstance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 从 runtime.json 读取固定端口,构造并启动运行中的旧手工部署:
/// 配置目录(特征文件 + static + static.zip)+ fixture 实例 + 旧 unit 状态标记。
fn start_manual_install(harness: &InstallHarness) -> (PathBuf, OldInstance) {
    let runtime: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&harness.runtime_config).unwrap()).unwrap();
    let health = &runtime["health"];
    let dns = health["dns_udp_port"].as_u64().unwrap() as u16;
    let http = health["http_port"].as_u64().unwrap() as u16;
    let https = health["https_port"].as_u64().unwrap() as u16;

    let source = harness.world.path("manual");
    let static_dir = source.join("static");
    std::fs::create_dir_all(static_dir.join("assets")).unwrap();
    std::fs::write(static_dir.join("index.html"), "manual static").unwrap();
    std::fs::write(static_dir.join("assets/app.js"), "manual asset").unwrap();
    std::fs::write(source.join("static.zip"), b"manual static archive").unwrap();
    std::fs::write(
        source.join("landscape.toml"),
        format!("version = \"{VERSION}\"\n"),
    )
    .unwrap();
    std::fs::write(source.join("landscape_init.lock"), b"").unwrap();

    let landscape_config = harness.world.path("manual-landscape.json");
    std::fs::write(
        &landscape_config,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "scenario": "healthy",
            "listen_address": "127.0.0.1",
            "dns_tcp_port": dns,
            "dns_udp_port": dns,
            "http_port": http,
            "https_port": https,
            "ready_delay_ms": 500,
            "exit_after_ms": 2000,
            "start_exit_code": 1,
            "export_version": VERSION,
            "export_content": format!("version = \"{VERSION}\"\n"),
        }))
        .unwrap(),
    )
    .unwrap();
    let child = Command::new(LANDSCAPE_FIXTURE)
        .env(lkit_test_fixture::FIXTURE_CONFIG_ENV, &landscape_config)
        .args([
            "--config-dir",
            source.to_str().unwrap(),
            "--web",
            static_dir.to_str().unwrap(),
        ])
        .spawn()
        .unwrap();
    let instance = OldInstance { child };

    // 等待导出 API 就绪,确保识别与导出阶段可用。
    wait_for_docs(https);

    // 旧 unit:ExecStart 指向运行中的 fixture,并预置 active/enabled/pid 状态,
    // 使 fake systemctl 的 stop 能真正结束旧实例进程。
    let legacy_unit = harness.host.join("units/legacy-landscape.service");
    std::fs::write(
        &legacy_unit,
        format!(
            "[Unit]\nDescription=Legacy Landscape\n\n[Service]\nExecStart={LANDSCAPE_FIXTURE} --config-dir {0} --web {0}/static\nRestart=always\nUser=root\nLimitMEMLOCK=infinity\n\n[Install]\nWantedBy=multi-user.target\n",
            source.display()
        ),
    )
    .unwrap();
    let legacy_state = harness
        .host
        .join("systemd-state/units/legacy-landscape.service");
    std::fs::create_dir_all(&legacy_state).unwrap();
    std::fs::write(legacy_state.join("active"), b"active\n").unwrap();
    std::fs::write(legacy_state.join("enabled"), b"enabled\n").unwrap();
    std::fs::write(
        legacy_state.join("main.pid"),
        format!("{}\n", instance.child.id()),
    )
    .unwrap();
    (source, instance)
}

fn wait_for_docs(https_port: u16) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{https_port}/api/docs");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if client
                .get(&url)
                .send()
                .await
                .ok()
                .is_some_and(|r| r.status().is_success())
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        panic!("old instance did not become ready on port {https_port}");
    });
}

fn migrate_command(harness: &InstallHarness, source: &Path, runtime: &Path) -> Command {
    let mut command = Command::new(LKIT);
    command
        .env(
            lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
            &harness.world.systemctl_config,
        )
        .env("LKIT_TERRITORY", &harness.territory)
        .args([
            "migrate",
            "--non-interactive",
            "--yes",
            "--no-probe",
            "--from",
        ])
        .arg(source)
        .args(["--repository"])
        .arg(&harness.repository.base_url)
        .args(["--install-dir"])
        .arg(&harness.install_root)
        .args(["--test-runtime"])
        .arg(runtime);
    command
}

fn migration_backup_count(harness: &InstallHarness) -> usize {
    let backups = harness.backups_dir();
    if !backups.exists() {
        return 0;
    }
    std::fs::read_dir(backups)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "lkb"))
        .count()
}

#[test]
fn migrates_manual_deployment_through_full_cli() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("migrate", "healthy", 10_000);
    let (source, _old_instance) = start_manual_install(&harness);
    let output = migrate_command(&harness, &source, &harness.runtime_config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "lkit migrate failed with {:?}\nstdout:\n{}\nstderr:\n{}\nservice log:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        harness.service_log()
    );
    assert!(
        !output.stdout.contains(&0x1b) && !output.stderr.contains(&0x1b),
        "non-interactive output contains terminal control sequences"
    );

    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(
        state["active_version"], VERSION,
        "migration must not upgrade"
    );
    assert_eq!(state["initialization"]["status"], "complete");
    assert_eq!(state["service"]["manager"], "systemd");
    assert_eq!(state["service"]["verified"], true);

    let release = harness.install_root.join("releases").join(VERSION);
    assert!(release.join("landscape-webserver").is_file());
    assert!(release.join("static/index.html").is_file());
    assert_eq!(
        std::fs::read_link(harness.install_root.join("current")).unwrap(),
        PathBuf::from(format!("releases/{VERSION}"))
    );
    assert_eq!(
        std::fs::read_to_string(harness.install_root.join("data/landscape_init.toml")).unwrap(),
        format!("version = \"{VERSION}\"\n")
    );
    assert_eq!(migration_backup_count(&harness), 1);

    assert!(
        !harness.host.join("units/legacy-landscape.service").exists(),
        "the legacy unit file must be moved out of the unit dir"
    );
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert_success(&active);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "active");
    let main_pid = systemctl(
        &harness.world,
        &[
            "show",
            "--property=MainPID",
            "--value",
            "landscape-router.service",
        ],
    );
    assert_success(&main_pid);
    let pid: u32 = String::from_utf8_lossy(&main_pid.stdout)
        .trim()
        .parse()
        .unwrap();
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap();
    assert_eq!(
        executable,
        release.join("landscape-webserver").canonicalize().unwrap(),
        "the new managed instance must run from the migrated release"
    );
}

#[test]
fn migrate_retries_after_replacing_a_static_symlink_with_a_regular_file() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("migrate-static", "healthy", 10_000);
    let (source, mut old) = start_manual_install(&h);
    let asset = "static/assets/theme.css";
    let shared = h.world.path("shared-theme.css");
    let theme = "body { color: navy; }";
    std::fs::write(&shared, theme).unwrap();
    std::os::unix::fs::symlink(&shared, source.join(asset)).unwrap();
    let originals = [
        source.join("landscape.toml"),
        source.join("landscape_db.sqlite"),
        source.join("static.zip"),
        h.host.join("units/legacy-landscape.service"),
    ]
    .map(|path| {
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    });

    let mut migrate = migrate_command(&h, &source, &h.runtime_config);
    let failed = migrate.output().unwrap();
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert_eq!(failed.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("static.zip") && stderr.contains(asset),
        "{stderr}"
    );
    let tx = read_only_transaction(&h.territory);
    assert_eq!(tx["operation"], "migrate");
    assert_eq!(tx["phase"], "failed");
    assert!(tx["backup"].is_null());
    assert_eq!(migration_backup_count(&h), 0);
    assert!(!h.state_path().exists());
    assert!(!h.install_root.exists());
    assert!(old.child.try_wait().unwrap().is_none());
    assert_host_services_restored(&h, &["legacy-landscape.service"]);
    for (path, bytes) in originals {
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
    }
    assert_eq!(std::fs::read_link(source.join(asset)).unwrap(), shared);
    assert_eq!(std::fs::read_to_string(&shared).unwrap(), theme);

    // 用户只整理旧站点的静态文件，在同一目标目录直接重试。
    std::fs::remove_file(source.join(asset)).unwrap();
    std::fs::copy(&shared, source.join(asset)).unwrap();
    assert_success(&migrate.output().unwrap());
    assert_eq!(migration_backup_count(&h), 1);
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(state["active_version"], VERSION);
    assert_eq!(state["service"]["verified"], true);
    let current = h.install_root.join("current");
    assert_eq!(std::fs::read_to_string(current.join(asset)).unwrap(), theme);
    let packed = std::fs::File::open(current.join("static.zip")).unwrap();
    let mut zip = zip::ZipArchive::new(packed).unwrap();
    assert_eq!(
        std::io::read_to_string(zip.by_name(asset).unwrap()).unwrap(),
        theme
    );
    assert_success(&systemctl(
        &h.world,
        &["is-active", "landscape-router.service"],
    ));
}

#[test]
fn migrate_rolls_back_and_restores_legacy_unit_on_activation_failure() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("migrate-rollback", "healthy", 10_000);
    let (source, _old_instance) = start_manual_install(&harness);

    // 新实例启动即退出(start_exit_code 1):激活失败进入回滚。
    let runtime: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&harness.runtime_config).unwrap()).unwrap();
    let health = &runtime["health"];
    let failing_config = harness.world.path("failing-landscape.json");
    std::fs::write(
        &failing_config,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "scenario": "start_exit",
            "listen_address": "127.0.0.1",
            "dns_tcp_port": health["dns_udp_port"],
            "dns_udp_port": health["dns_udp_port"],
            "http_port": health["http_port"],
            "https_port": health["https_port"],
            "ready_delay_ms": 500,
            "exit_after_ms": 2000,
            "start_exit_code": 1,
            "export_version": VERSION,
            "export_content": format!("version = \"{VERSION}\"\n"),
        }))
        .unwrap(),
    )
    .unwrap();
    let systemctl_config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&harness.world.systemctl_config).unwrap()).unwrap();
    let mut updated = systemctl_config.clone();
    updated["landscape_config"] = serde_json::json!(failing_config);
    std::fs::write(
        &harness.world.systemctl_config,
        serde_json::to_vec_pretty(&updated).unwrap(),
    )
    .unwrap();

    let output = migrate_command(&harness, &source, &harness.runtime_config)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(5),
        "expected exit code 5 after rollback\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        harness
            .host
            .join("units/legacy-landscape.service")
            .is_file(),
        "the legacy unit file must be restored on rollback"
    );
    assert!(!harness.install_root.join("releases").join(VERSION).exists());
    assert!(!harness.install_root.join("data").exists());
    assert!(!harness.install_root.join("current").exists());
    assert!(!harness.state_path().exists());
}

/// The daemon executes the typed migration request without a child CLI.
#[test]
fn migrates_manual_deployment_through_native_daemon() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("migrate-daemon", "healthy", 20_000);
    let daemon_runtime = harness.daemon_runtime();
    let _daemon = harness.spawn_daemon(&daemon_runtime);
    let (source, mut old) = start_manual_install(&harness);

    // 选中了有完整配置文件的副本，但运行中的旧实例仍指向原目录。
    let copy = harness.world.path("manual-copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::copy(source.join("landscape.toml"), copy.join("landscape.toml")).unwrap();
    let refused = migrate_command(&harness, &copy, &daemon_runtime)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("unidentified processes") && stderr.contains(&old.child.id().to_string()),
        "{stderr}"
    );
    assert!(harness.operation_records().is_empty());
    if harness.transactions_dir().exists() {
        assert_eq!(transaction_count(&harness.territory), 0);
    }
    assert_eq!(migration_backup_count(&harness), 0);
    assert!(old.child.try_wait().unwrap().is_none());
    assert_host_services_restored(&harness, &["legacy-landscape.service"]);

    let output = migrate_command(&harness, &source, &daemon_runtime)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "lkit migrate (delegated) failed with {:?}\nstdout:\n{}\nstderr:\n{}\nservice log:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        harness.service_log()
    );
    assert!(
        !output.stdout.contains(&0x1b) && !output.stderr.contains(&0x1b),
        "non-interactive output contains terminal control sequences"
    );
    let stdout = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Migrated Landscape"),
        "the operation receipt must announce the committed migration\nstdout:\n{stdout}"
    );

    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(harness.state_path()).unwrap()).unwrap();
    assert_eq!(
        state["active_version"], VERSION,
        "migration must not upgrade"
    );
    assert_eq!(state["initialization"]["status"], "complete");
    assert_eq!(state["service"]["manager"], "systemd");
    assert_eq!(state["service"]["verified"], true);
    assert!(
        !harness.host.join("units/legacy-landscape.service").exists(),
        "the legacy unit file must be moved out of the unit dir"
    );
    let active = systemctl(&harness.world, &["is-active", "landscape-router.service"]);
    assert_success(&active);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), "active");
    assert_eq!(migration_backup_count(&harness), 1);
}

#[test]
fn native_migration_recovers_crashes_without_replaying_the_source_operation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for point in [
        "migrate-before-stop",
        "migrate-activated",
        "migrate-state-written",
        "before-result",
    ] {
        let h = InstallHarness::new("migrate-native-crash", "healthy", 20_000);
        let runtime = h.daemon_runtime();
        let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
        std::fs::create_dir_all(h.run_dir()).unwrap();
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
        let (source, _old) = start_manual_install(&h);
        let legacy_name = if point == "migrate-before-stop" {
            "landscape-router.service"
        } else {
            "legacy-landscape.service"
        };
        if legacy_name == "landscape-router.service" {
            std::fs::rename(
                h.host.join("units/legacy-landscape.service"),
                h.host.join("units").join(legacy_name),
            )
            .unwrap();
            std::fs::rename(
                h.host.join("systemd-state/units/legacy-landscape.service"),
                h.host.join("systemd-state/units").join(legacy_name),
            )
            .unwrap();
        }
        let mut observer = OldInstance {
            child: migrate_command(&h, &source, &runtime).spawn().unwrap(),
        };
        wait_for_checkpoint(&h, point, "migrate");
        let record = || migration_record(&h).unwrap();
        let before = record();
        assert!(before.get("argv").is_none());
        assert!(before.get("env").is_none());
        let cancel = h
            .command()
            .args(["operation", "cancel", before["id"].as_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            !cancel.status.success(),
            "running migration must not be cancelled"
        );
        unsafe {
            libc::kill(observer.child.id() as i32, libc::SIGINT);
        }
        assert!(wait_for(5, || observer.child.try_wait().unwrap().is_some()));
        assert_eq!(observer.child.wait().unwrap().code(), Some(130));
        assert_eq!(record()["status"], "running");
        daemon.crash();
        std::fs::remove_file(gate).unwrap();
        let _daemon = h.spawn_daemon(&runtime);
        let committed = matches!(point, "migrate-state-written" | "before-result");
        h.wait_for_status(
            &before,
            if committed { "succeeded" } else { "failed" },
            Duration::from_secs(40),
        );
        let after = record();
        assert_eq!(after["id"], before["id"]);
        assert_eq!(after["transaction_id"], before["transaction_id"]);
        assert_eq!(h.state_path().exists(), committed);
        assert_eq!(h.host.join("units").join(legacy_name).is_file(), !committed);
        assert!(source.join("landscape.toml").is_file());
        if !committed {
            assert_eq!(after["exit_code"], 5);
            assert!(!h.install_root.join("current").exists());
            assert!(!h.install_root.join("data").exists());
        }
    }
}

fn migration_record(h: &InstallHarness) -> Option<serde_json::Value> {
    std::fs::read_dir(h.run_dir().join("operations"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|e| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(e.path()).ok()?).ok()
        })
        .find(|r| r["kind"] == "migrate")
}

fn wait_for(seconds: u64, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn native_migration_requires_the_unmanaged_source_to_actually_exit() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for stop_source in [true, false] {
        let h = InstallHarness::new(
            "migrate-foreground",
            "healthy",
            if stop_source { 20_000 } else { 3_000 },
        );
        let runtime = h.daemon_runtime();
        let _daemon = h.spawn_daemon(&runtime);
        let (source, mut old) = start_manual_install(&h);
        std::fs::remove_file(h.host.join("units/legacy-landscape.service")).unwrap();
        let mut observer = OldInstance {
            child: migrate_command(&h, &source, &runtime).spawn().unwrap(),
        };
        let record = || migration_record(&h);
        assert!(
            wait_for(OPERATION_COMPLETION_TIMEOUT.as_secs(), || record()
                .is_some_and(|r| r["stage"] == "waiting_for_source_stop")),
            "migration did not reach manual-stop stage: {:?}",
            record()
        );
        assert!(
            old.child.try_wait().unwrap().is_none(),
            "daemon must not kill the unmanaged source"
        );
        assert!(
            !h.install_root.join("current").exists(),
            "source still owns the ports"
        );
        if stop_source {
            old.child.kill().unwrap();
            old.child.wait().unwrap();
        }
        assert!(
            wait_for(40, || observer.child.try_wait().unwrap().is_some()),
            "migration did not finish: {:?}",
            record()
        );
        assert_eq!(
            observer.child.wait().unwrap().code(),
            Some(if stop_source { 0 } else { 5 })
        );
        assert_eq!(h.state_path().exists(), stop_source);
        if !stop_source {
            assert!(old.child.try_wait().unwrap().is_none());
            assert!(
                record().unwrap()["message"]
                    .as_str()
                    .unwrap()
                    .contains("did not stop")
            );
        }
    }
}
