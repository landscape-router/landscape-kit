use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::support::{
    Confirmation, E2E_LOCK, InstallHarness, LKIT, VERSION, e2e_enabled, read_only_transaction,
    wait_for_checkpoint, write_valid_state_at,
};

/// daemon 周期恢复:CLI 进程消失后遗留的未完成事务由 daemon 自动按
/// `recover_interrupted` 语义恢复(SSH 断开、崩溃等场景的续跑/回滚)。
/// 本测试直接构造一个 `activating` 阶段的 install 事务(模拟 CLI 死于
/// 激活中途),断言 daemon 完成清理并标记 `failed`。daemon 固定读取 lkit
/// 地盘(docs/commands/self.md):pidfile 写地盘 `run/lkit.pid`,恢复目标从
/// 地盘的状态与事务发现 landscape 根。
#[test]
fn daemon_recovers_an_interrupted_install_transaction() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("daemon-recover", "healthy", 30_000);
    let canonical = prepare_interrupted_install(&harness);
    // Simulate stale PID files whose PID has been reused by this live test
    // process. Only the daemon instance lock may prohibit recovery startup.
    std::fs::create_dir_all(harness.run_dir()).unwrap();
    let stale_pid = std::process::id().to_string();
    for name in ["lkit.pid", "network-recovery-v1.pid"] {
        std::fs::write(harness.run_dir().join(name), &stale_pid).unwrap();
    }

    let mut daemon = spawn_daemon(&harness);
    let transaction_file = harness.transactions_dir().join("t.json");
    wait_for(
        || {
            let Ok(content) = std::fs::read_to_string(&transaction_file) else {
                return false;
            };
            content.contains("\"phase\": \"failed\"")
                && !canonical.join("releases").join(VERSION).exists()
                && !canonical.join("current").exists()
                && !canonical.join("data/landscape_init.toml").exists()
        },
        "daemon must recover the interrupted install transaction",
    );
    assert!(
        harness.run_dir().join("lkit.pid").is_file(),
        "daemon must keep running after recovery"
    );

    terminate(&mut daemon);
    assert!(
        !harness.run_dir().join("lkit.pid").exists(),
        "daemon must remove its pidfile on shutdown"
    );
}

#[test]
fn duplicate_daemon_during_startup_leaves_recovery_to_the_original_process() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("daemon-duplicate", "healthy", 30_000);
    let root = prepare_interrupted_install(&h);
    let pending = read_only_transaction(&h.territory);
    let current = root.join("current");
    let target = std::fs::read_link(&current).unwrap();
    let runtime = h.daemon_runtime();
    let point = "daemon-starting";
    std::fs::create_dir_all(h.run_dir()).unwrap();
    let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
    std::fs::write(&gate, b"pause").unwrap();
    let mut owner = h.spawn_daemon_at_checkpoint(&runtime, point);
    wait_for_checkpoint(&h, point, "daemon");

    let mut command = h.command();
    command.args(["daemon", "--test-runtime"]).arg(&runtime);
    let mut duplicate = Confirmation::start(&mut command);
    let busy = std::io::Error::from_raw_os_error(libc::EWOULDBLOCK);
    duplicate.expect_message(&busy.to_string());
    duplicate.expect_exit(1);
    let pid = |name: &str| std::fs::read_to_string(h.run_dir().join(name)).unwrap();
    assert_eq!(pid("lkit.pid").trim(), owner.id().to_string());
    assert_eq!(pid("network-recovery-v1.pid"), pid("lkit.pid"));
    assert_eq!(read_only_transaction(&h.territory), pending);
    assert_eq!(std::fs::read_link(&current).unwrap(), target);
    assert!(current.exists());

    std::fs::remove_file(gate).unwrap();
    wait_for(
        || read_only_transaction(&h.territory)["phase"] == "failed",
        "the original daemon must recover the interrupted install",
    );
    assert!(!current.is_symlink());
    assert!(!root.join("releases").join(VERSION).exists());
    terminate(owner.child_mut());
    assert!(!h.run_dir().join("lkit.pid").exists());
    assert!(!h.run_dir().join("network-recovery-v1.pid").exists());
    let replacement = h.spawn_daemon(&runtime);
    assert_eq!(pid("lkit.pid").trim(), replacement.id().to_string());
}

/// daemon 尊重安装锁:CLI 命令持有锁期间,daemon 不触碰事务;
/// 锁释放后下一个周期才执行恢复。
#[test]
fn daemon_defers_while_the_install_lock_is_held() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("daemon-lock", "healthy", 30_000);
    prepare_interrupted_install(&harness);

    std::fs::create_dir_all(harness.run_dir()).unwrap();
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(harness.run_dir().join("install.lock"))
        .unwrap();
    let locked = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "test must hold the install lock");

    let point = "recovery-lock-busy";
    let daemon = harness.spawn_daemon_at_checkpoint(&harness.runtime_config, point);
    let transaction_file = harness.transactions_dir().join("t.json");
    wait_for_checkpoint(&harness, point, "daemon");
    let content = std::fs::read_to_string(&transaction_file).unwrap();
    assert!(
        content.contains("\"phase\": \"activating\""),
        "daemon must not recover while the lock is held"
    );

    drop(lock_file);
    wait_for(
        || {
            std::fs::read_to_string(&transaction_file)
                .map(|content| content.contains("\"phase\": \"failed\""))
                .unwrap_or(false)
        },
        "daemon must recover after the lock is released",
    );

    drop(daemon);
}

/// 构造中断现场:landscape 根(install_root)有暂存的 release/current/data;
/// lkit 地盘有有效安装状态(active_version 与目标不同,确保恢复走回滚而不是
/// 判定已完成)、进行中事务与事务日志。
fn prepare_interrupted_install(harness: &InstallHarness) -> std::path::PathBuf {
    let root = &harness.install_root;
    std::fs::create_dir_all(root).unwrap();
    let canonical = std::fs::canonicalize(root).unwrap();

    std::fs::create_dir_all(canonical.join("releases").join(VERSION)).unwrap();
    std::fs::write(
        canonical
            .join("releases")
            .join(VERSION)
            .join("landscape-webserver"),
        b"staged backend",
    )
    .unwrap();
    std::os::unix::fs::symlink(format!("releases/{VERSION}"), canonical.join("current")).unwrap();
    std::fs::create_dir_all(canonical.join("data")).unwrap();
    std::fs::write(
        canonical.join("data/landscape_init.toml"),
        b"version = \"x\"\n",
    )
    .unwrap();

    write_valid_state_at(&harness.state_path(), &canonical, "1.2.4");
    std::fs::create_dir_all(harness.logs_dir()).unwrap();
    std::fs::write(harness.logs_dir().join("t.log"), b"phase: activating\n").unwrap();
    std::fs::create_dir_all(harness.transactions_dir()).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let transaction = serde_json::json!({
        "schema_version": 4,
        "transaction_id": "t",
        "operation": "install",
        "phase": "activating",
        "install_root": canonical.display().to_string(),
        "canonical_install_root": canonical.display().to_string(),
        "from_version": null,
        "target_version": VERSION,
        "from_service_manager": null,
        "target_service_manager": null,
        "previous_current": null,
        "target_release": format!("releases/{VERSION}"),
        "backup": null,
        "restore_backup": null,
        "no_backup": false,
        "static_backup": null,
        "systemd_before": null,
        "resolv_conf_backup": null,
        "network_takeover": null,
        "legacy_unit": null,
        "log_path": "logs/t.log",
        "started_at": now,
        "updated_at": now,
    });
    std::fs::write(
        harness.transactions_dir().join("t.json"),
        serde_json::to_vec_pretty(&transaction).unwrap(),
    )
    .unwrap();
    canonical
}

fn spawn_daemon(harness: &InstallHarness) -> std::process::Child {
    Command::new(LKIT)
        .env("LKIT_TERRITORY", &harness.territory)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

fn wait_for(mut condition: impl FnMut() -> bool, message: &str) {
    let started = Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timeout: {message}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn terminate(daemon: &mut std::process::Child) {
    assert_eq!(
        unsafe { libc::kill(daemon.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    wait_for_clean_exit(daemon);
}

fn wait_for_clean_exit(child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "unclean exit after SIGTERM: {status}");
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process {} did not shut down after SIGTERM", child.id());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// DAE-03: the same daemon must leave the pending takeover alone until expiration.
#[test]
fn daemon_waits_for_unexpired_network_confirmation() {
    if !e2e_enabled() {
        return;
    }
    exercise_takeover_recovery(false);
}

#[test]
fn daemon_rolls_back_rebooted_network_takeover_before_deadline() {
    if !e2e_enabled() {
        return;
    }
    exercise_takeover_recovery(true);
}

fn exercise_takeover_recovery(reboot: bool) {
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("daemon-network-recovery", "healthy", 30_000);
    harness.seed_host_services();
    harness.seed_host_service("systemd-networkd.service");
    harness.seed_host_service("systemd-networkd.socket");
    let output = harness.run_takeover();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut tx = read_only_transaction(&harness.territory);
    assert_eq!(tx["phase"], "awaiting_network_confirmation");
    let id = tx["transaction_id"].as_str().unwrap();
    let file = harness.transactions_dir().join(format!("{id}.json"));
    let point = "recovery-awaiting-confirmation";
    let daemon = if reboot {
        tx["network_takeover"]["boot_id"] = uuid::Uuid::now_v7().to_string().into();
        std::fs::write(&file, serde_json::to_vec_pretty(&tx).unwrap()).unwrap();
        harness.spawn_daemon(&harness.runtime_config)
    } else {
        let original = std::fs::read(&file).unwrap();
        let mut daemon = harness.spawn_daemon_at_checkpoint(&harness.runtime_config, point);
        for cycle in 0..2 {
            wait_for_checkpoint(&harness, point, "daemon");
            std::fs::remove_file(
                harness
                    .run_dir()
                    .join(format!("test-repair-{point}.reached")),
            )
            .unwrap();
            assert!(process_alive(daemon.id()));
            assert_eq!(std::fs::read(&file).unwrap(), original);
            assert!(harness.install_root.join("current").exists());
            assert!(harness.install_root.join("data").is_dir());
            if cycle == 0 {
                // On the same boot a replacement must keep the original deadline.
                daemon.crash();
                daemon = harness.spawn_daemon_at_checkpoint(&harness.runtime_config, point);
            }
        }
        tx["network_takeover"]["confirmation_deadline"] = (chrono::Utc::now()
            - chrono::Duration::seconds(1))
        .to_rfc3339()
        .into();
        // Publish atomically while the daemon is polling the same transaction.
        let expired = file.with_extension("expired");
        std::fs::write(&expired, serde_json::to_vec_pretty(&tx).unwrap()).unwrap();
        std::fs::rename(expired, &file).unwrap();
        daemon
    };
    wait_for(
        || read_only_transaction(&harness.territory)["phase"] == "rolled_back",
        "daemon must finish automatic network rollback",
    );
    drop(daemon);
    super::support::assert_host_services_restored(
        &harness,
        &["systemd-networkd.service", "systemd-networkd.socket"],
    );
    assert!(!harness.install_root.join("data").exists());
    assert!(!harness.install_root.join("current").exists());
}

/// DAE-13: the same supervisor is used by all init backend definitions.
#[test]
fn supervisor_restarts_a_crashed_daemon_and_honors_stop() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("daemon-supervision", "healthy", 30_000);
    let mut supervisor = harness
        .command()
        .args(["daemon", "--supervise", "--test-runtime"])
        .arg(&harness.runtime_config)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let pidfile = harness.run_dir().join("lkit.pid");
    let read_pid = || {
        std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
    };
    wait_for(
        || read_pid().is_some_and(process_alive),
        "supervised daemon must start",
    );
    for expected_delay in [1, 3, 5, 10, 10] {
        let pid = read_pid().unwrap();
        let killed = Instant::now();
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        wait_for(
            || read_pid().is_some_and(|next| next != pid && process_alive(next)),
            "supervisor must replace crashed daemon",
        );
        assert!(killed.elapsed() >= Duration::from_millis(expected_delay * 1000 - 100));
    }
    let last_child = read_pid().unwrap();
    terminate(&mut supervisor);
    assert!(!pidfile.exists(), "stop must wait for daemon shutdown");
    assert!(!process_alive(last_child), "supervisor must reap its child");

    // Stopping during backoff also cancels the next launch.
    let log = harness.world.path("supervisor-backoff.log");
    let mut supervisor = harness
        .command()
        .args(["daemon", "--supervise", "--test-runtime"])
        .arg(&harness.runtime_config)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    wait_for(
        || read_pid().is_some_and(process_alive),
        "explicit restart must launch daemon",
    );
    let pid = read_pid().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    wait_for(
        || {
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("lkit daemon restarting in 1s")
        },
        "supervisor must observe the crash and enter backoff",
    );
    terminate(&mut supervisor);
    assert!(!process_alive(pid));
    assert_eq!(
        read_pid(),
        Some(pid),
        "no replacement after stopping during backoff"
    );
}

#[test]
fn daemon_handles_stop_after_pid_publication_before_startup_finishes() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("daemon-startup-stop", "healthy", 30_000);
    std::fs::create_dir_all(h.run_dir()).unwrap();
    let gate = h.run_dir().join("test-repair-daemon-starting.gate");
    std::fs::write(&gate, b"pause").unwrap();
    let mut daemon = h
        .command()
        .env("LKIT_TEST_REPAIR_CHECKPOINT", "daemon-starting")
        .args(["daemon", "--test-runtime"])
        .arg(&h.runtime_config)
        .spawn()
        .unwrap();
    wait_for(
        || {
            h.run_dir()
                .join("test-repair-daemon-starting.reached")
                .exists()
        },
        "daemon must publish its PID before the startup pause",
    );
    assert!(h.run_dir().join("lkit.pid").exists());
    assert_eq!(unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) }, 0);
    std::thread::sleep(Duration::from_millis(200));
    let still_running = daemon.try_wait().unwrap().is_none();
    std::fs::remove_file(gate).unwrap();
    wait_for_clean_exit(&mut daemon);
    assert!(
        still_running,
        "termination must be handled even during startup"
    );
    assert!(!h.run_dir().join("lkit.pid").exists());
    assert!(!h.run_dir().join("operations-v3.pid").exists());
}

#[test]
fn unexpected_terminal_status_reaps_a_paused_daemon_without_waiting_for_the_gate() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("daemon-failed-wait", "healthy", 30_000);
    let operations = h.run_dir().join("operations");
    std::fs::create_dir_all(&operations).unwrap();
    let gate = h.run_dir().join("test-repair-daemon-starting.gate");
    std::fs::write(&gate, b"pause").unwrap();
    let daemon = h.spawn_daemon_at_checkpoint(&h.daemon_runtime(), "daemon-starting");
    let pid = daemon.id();
    wait_for(
        || {
            h.run_dir()
                .join("test-repair-daemon-starting.reached")
                .is_file()
        },
        "daemon did not pause at startup",
    );

    // A failed operation cannot become successful. Neither the status wait
    // nor unwinding through DaemonGuard should consume the remaining budget.
    let id = uuid::Uuid::now_v7();
    let failed = serde_json::json!({"id": id.to_string(), "status": "failed", "stage": "finished"});
    super::support::write_json(&operations.join(format!("{id}.json")), &failed);
    let started = Instant::now();
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _daemon = daemon;
        h.wait_for_status(&failed, "succeeded", Duration::from_secs(30));
    }))
    .expect_err("an unexpected terminal status must fail the test");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(
        message.contains("ended early") && message.contains(&id.to_string()),
        "{message}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(gate.is_file());
    assert!(!process_alive(pid), "paused daemon was not reaped");
}
