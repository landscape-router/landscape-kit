use std::io::Write;
use std::process::Command;
use std::time::Duration;

use super::support::*;

#[test]
fn update_interaction_handles_defaults_cancellation_and_non_interactive_mode() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("update-interaction", "healthy", 10_000);
    assert_success(&harness.run());

    // 预置有效配置后,update 渠道选择的首个默认选项是配置中的"当前来源"。
    let config_path = harness.config_path();
    let preset = format!(
        "schema_version = 1\n\n[repository]\nkind = \"http\"\nlocation = \"{}\"\n",
        harness.repository.base_url
    );
    std::fs::write(&config_path, &preset).unwrap();

    let state_path = harness.state_path();
    let original_state = std::fs::read(&state_path).unwrap();
    let original_current = std::fs::read_link(harness.install_root.join("current")).unwrap();
    let original_transaction_count = transaction_count(&harness.territory);

    let mut default_tty = Pty::open();
    default_tty.master.write_all(b"\n").unwrap();
    let default_output = harness
        .update_command()
        .env("LKIT_TEST_TTY", &default_tty.slave_path)
        .output()
        .unwrap();
    assert_success(&default_output);
    let default_stderr = String::from_utf8_lossy(&default_output.stderr);
    assert!(default_stderr.contains("Select the repository source for the update"));
    assert!(default_stderr.contains("Current source (http:"));
    assert!(default_stderr.contains("Official GitHub repository"));
    assert!(default_stderr.contains("Default HTTP mirror"));
    assert!(default_stderr.contains("Custom HTTP repository"));
    assert!(default_stderr.contains("Select an option [1]:"));
    assert!(!default_stderr.contains("interface"));
    assert!(String::from_utf8_lossy(&default_output.stdout).contains("already up to date"));
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        preset.as_bytes(),
        "update must not modify the config file"
    );

    let explicit_tty = Pty::open();
    let explicit_output = harness
        .update_command()
        .env("LKIT_TEST_TTY", &explicit_tty.slave_path)
        .arg("--repository")
        .arg(&harness.repository.base_url)
        .output()
        .unwrap();
    assert_success(&explicit_output);
    assert!(
        !String::from_utf8_lossy(&explicit_output.stderr)
            .contains("Select the repository source for the update")
    );

    let newer_repository = RepositoryServer::start(repository_files_for("1.2.4"));
    let mut cancel_tty = Pty::open();
    cancel_tty.master.write_all(b"no\n").unwrap();
    let cancel_output = harness
        .update_command()
        .env("LKIT_TEST_TTY", &cancel_tty.slave_path)
        .arg("--repository")
        .arg(&newer_repository.base_url)
        .output()
        .unwrap();
    assert_eq!(cancel_output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&cancel_output.stderr).contains("1.2.3 -> 1.2.4"));
    assert!(String::from_utf8_lossy(&cancel_output.stdout).contains("update cancelled"));
    assert_eq!(std::fs::read(&state_path).unwrap(), original_state);
    assert_eq!(
        std::fs::read_link(harness.install_root.join("current")).unwrap(),
        original_current
    );
    assert_eq!(
        transaction_count(&harness.territory),
        original_transaction_count
    );
    let requests = newer_repository.request_paths();
    assert!(
        requests
            .iter()
            .any(|path| path == "/releases/1.2.4/manifest.json")
    );
    assert!(
        !requests
            .iter()
            .any(|path| { path.ends_with(".zst") || path.ends_with("static.zip") }),
        "update downloaded assets before confirmation: {requests:?}"
    );

    let non_interactive_output = harness
        .update_command()
        .arg("--non-interactive")
        .output()
        .unwrap();
    assert_eq!(non_interactive_output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&non_interactive_output.stderr)
            .contains("use `lkit switch --version <VERSION>")
    );

    // A bare flag cannot stand in for the in-memory console confirmation context.
    let console_output = harness
        .update_command()
        .arg("--console-confirmed")
        .arg("--repository")
        .arg(&harness.repository.base_url)
        .output()
        .unwrap();
    assert_eq!(console_output.status.code(), Some(2));
    let console_stderr = String::from_utf8_lossy(&console_output.stderr);
    assert!(
        !console_stderr.contains("Select the repository source for the update"),
        "console-confirmed update must not open the repository prompt: {console_stderr}"
    );
    assert!(console_stderr.contains("missing update confirmation context"));
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        preset.as_bytes(),
        "console-confirmed update must not modify the config file"
    );
}

#[test]
fn ctrl_c_during_password_restores_terminal_echo() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("password-sigint", "healthy", 10_000);
    let mut pty = Pty::open();
    assert!(pty.echo_enabled());
    let mut child = harness.password_prompt_command(&pty).spawn().unwrap();
    let output = pty.read_until("Enter admin password: ", Duration::from_secs(10));
    assert!(!pty.echo_enabled(), "password input did not disable echo");
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130), "pty output:\n{output}");
    assert!(pty.echo_enabled(), "Ctrl+C did not restore terminal echo");
}

#[test]
fn explicit_non_interactive_mode_ignores_available_tty() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let harness = InstallHarness::new("explicit-non-interactive", "healthy", 10_000);
    let mut pty = Pty::open();
    let mut command = harness.password_prompt_command(&pty);
    command.arg("--non-interactive");
    let mut child = command.spawn().unwrap();
    let output = pty.read_until(
        "--password-file is required in non-interactive mode",
        Duration::from_secs(10),
    );
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(2), "pty output:\n{output}");
    assert!(!output.contains("Enter admin password"));
    assert!(pty.echo_enabled());
}

fn bare_console_command() -> (Command, TestWorld) {
    let world = TestWorld::new("bare-console");
    let mut command = Command::new(LKIT);
    command.env("LKIT_TERRITORY", world.path("territory"));
    (command, world)
}

#[test]
fn bare_lkit_console_restores_terminal_on_exit() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut pty = Pty::open();
    let (mut command, _world) = bare_console_command();
    attach_pty(&mut command, &pty);
    let mut child = command.spawn().unwrap();
    let entered = pty.read_until("Landscape Kit", Duration::from_secs(5));
    assert!(
        entered.contains("\x1b[?1049h"),
        "console did not enter alternate screen: {entered:?}"
    );
    pty.master.write_all(b"\x1b").unwrap();
    let armed = pty.read_until("Exit armed", Duration::from_secs(5));
    assert!(
        child.try_wait().unwrap().is_none(),
        "console exited after one Esc: {armed:?}"
    );
    assert!(!armed.contains("Confirm exit"));
    pty.master.write_all(b"\x1b").unwrap();
    let confirmation = pty.read_until("Confirm exit", Duration::from_secs(5));
    assert!(
        child.try_wait().unwrap().is_none(),
        "console exited while showing confirmation: {confirmation:?}"
    );
    pty.master.write_all(b"\r").unwrap();
    let exited = pty.read_until("\x1b[?1049l", Duration::from_secs(5));
    let status = child.wait().unwrap();
    assert!(status.success(), "console exit failed: {exited:?}");
    assert!(
        pty.echo_enabled(),
        "console exit did not restore terminal echo"
    );
}

#[test]
fn ctrl_c_leaves_bare_lkit_console_and_restores_terminal() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut pty = Pty::open();
    let (mut command, _world) = bare_console_command();
    attach_pty(&mut command, &pty);
    let mut child = command.spawn().unwrap();
    let entered = pty.read_until("Landscape Kit", Duration::from_secs(5));
    assert!(
        entered.contains("\x1b[?1049h"),
        "console did not enter alternate screen: {entered:?}"
    );
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let exited = pty.read_until("\x1b[?1049l", Duration::from_secs(5));
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130), "console output: {exited:?}");
    assert!(
        pty.echo_enabled(),
        "console Ctrl+C did not restore terminal echo"
    );
}

#[test]
fn language_toggle_persists_across_console_sessions() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (mut command, world) = bare_console_command();
    let config_path = world.path("territory").join("config.toml");
    assert!(
        !config_path.exists(),
        "the world must start without a config"
    );

    let mut pty = Pty::open();
    command.env("LKIT_LANG", "en");
    attach_pty(&mut command, &pty);
    let mut child = command.spawn().unwrap();
    // 底栏显示目标语言;只锚定纯 ASCII 前缀,全角字符在 ratatui 增量 diff 的
    // pty 字节流中可能不连续(见下方 "English" 锚点说明)。
    pty.read_until("[L] Switch to", Duration::from_secs(10));
    pty.master.write_all(b"l").unwrap();
    // 切换后的中文底栏是 "[L] 切换到 English (en)";目标语言名是切换后唯一
    // 新出现的连续 ASCII 锚点(中文 UI 不再包含 "zh" 字样,全角文本在增量
    // diff 字节流中不连续)。
    pty.read_until("English", Duration::from_secs(5));
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains("[ui]"), "config: {config}");
    assert!(config.contains("language = \"zh\""), "config: {config}");
    // Esc 需要独立送达:连续写入的 ESC ESC 只触发一次 armed(与
    // bare_lkit_console_restores_terminal_on_exit 相同的输入时序约束)。
    // 本会话已切换为中文,武装提示是本地化文本且不含纯 ASCII 的独特锚点
    // (唯一的 ASCII 片段 "Esc" 在武装前的导航提示里也出现),改用固定间隔
    // 送达第一次 Esc,并以确认层的 "Enter"(按 Enter 退出,中文导航提示
    // 不含该词)确认第二段武装生效。
    pty.master.write_all(b"\x1b").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    pty.master.write_all(b"\x1b").unwrap();
    pty.read_until("Enter", Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(200));
    pty.master.write_all(b"\r").unwrap();
    let exited = pty.read_until("\x1b[?1049l", Duration::from_secs(5));
    let status = child.wait().unwrap();
    assert!(status.success(), "console exit failed: {exited:?}");

    // 第二个会话没有 --lang/LKIT_LANG 与中文 locale,配置预设决定语言。
    let mut command = Command::new(LKIT);
    command.env("LKIT_TERRITORY", world.path("territory"));
    command.env_remove("LKIT_LANG");
    command.env("LC_ALL", "C");
    let mut pty = Pty::open();
    attach_pty(&mut command, &pty);
    let mut child = command.spawn().unwrap();
    // 中文底栏 "[L] 切换到 English (en)" 含连续 ASCII 的目标语言名;
    // 英文底栏不含 "English",可区分两种语言态。
    pty.read_until("English", Duration::from_secs(10));
    pty.master.write_all(b"l").unwrap();
    // 英文态底栏 "[L] Switch to 中文 (zh)" 不含稳定的 ASCII 锚点(全角文本
    // 在增量 diff 字节流中不连续),这里以 config 写回为切换完成的稳定信号
    // (第一会话已用 "English" 验证过切换生效的 UI 反馈)。
    for _ in 0..50 {
        if std::fs::read_to_string(&config_path)
            .map(|config| config.contains("language = \"en\""))
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains("language = \"en\""), "config: {config}");
    pty.master.write_all(b"\x1b").unwrap();
    pty.read_until("Exit armed", Duration::from_secs(5));
    pty.master.write_all(b"\x1b").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    pty.master.write_all(b"\r").unwrap();
    let exited = pty.read_until("\x1b[?1049l", Duration::from_secs(5));
    let status = child.wait().unwrap();
    assert!(status.success(), "console exit failed: {exited:?}");
}

fn update_operation(h: &InstallHarness) -> serde_json::Value {
    let paths: Vec<_> = std::fs::read_dir(h.run_dir().join("operations"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(paths.len(), 1, "console must submit exactly one operation");
    serde_json::from_slice(&std::fs::read(paths[0].path()).unwrap()).unwrap()
}

#[track_caller]
fn wait_for_console_update(
    h: &InstallHarness,
    id: &str,
    expected: &str,
    timeout: Duration,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let record = update_operation(h);
        assert_eq!(record["id"], id, "console submitted a different operation");
        if ready(&record) {
            return record;
        }
        if operation_is_terminal(&record) || std::time::Instant::now() >= deadline {
            print_operation_diagnostics(h);
            panic!(
                "console update {id} did not reach {expected}: status={} stage={}",
                record["status"], record["stage"]
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// UP-08/UP-11: exercise the actual console, its in-memory command dispatch,
/// and the durable observer's keyboard handling using a controlling terminal.
#[test]
fn console_update_submits_once_and_obeys_detach_and_cancellation_boundaries() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for mode in ["detach", "cancel", "activating"] {
        let h = InstallHarness::new(&format!("console-update-{mode}"), "healthy", 30_000);
        assert_success(&h.run());
        let old_state = std::fs::read(h.state_path()).unwrap();
        let download_gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let next = RepositoryServer::start_gated(
            repository_files_for("2.0.0"),
            (mode != "activating").then(|| (".zst".into(), download_gate.clone())),
        );
        std::fs::write(
            h.config_path(),
            format!(
                "schema_version = 1\n[repository]\nkind = \"http\"\nlocation = \"{}\"\n[verification]\nauto_probe = false\n",
                next.base_url
            ),
        )
        .unwrap();
        let runtime = h.daemon_runtime();
        let activation_gate = h.run_dir().join("test-repair-switch-activated.gate");
        let _daemon = if mode == "activating" {
            std::fs::write(&activation_gate, b"pause").unwrap();
            h.spawn_daemon_at_checkpoint(&runtime, "switch-activated")
        } else {
            h.spawn_daemon(&runtime)
        };
        use termlens::Key;
        let mut terminal = termlens::Terminal::builder()
            .size(100, 28)
            .env("LKIT_LANG", "en")
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_TEST_CONSOLE_RUNTIME", &runtime)
            .env(
                lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
                &h.world.systemctl_config,
            )
            .timeout(Duration::from_secs(15))
            .spawn(LKIT)
            .unwrap();
        terminal
            .wait_until(|screen| screen.contains("Landscape Kit"))
            .unwrap();
        // Installed instances skip Install: Overview -> Backup -> Update.
        for key in [Key::Down, Key::Down, Key::Right] {
            terminal.send(key).unwrap();
        }
        terminal
            .wait_until(|screen| screen.contains("Start update"))
            .unwrap();
        for key in [Key::Down, Key::Down, Key::Enter] {
            terminal.send(key).unwrap();
        }
        terminal
            .wait_until(|screen| screen.contains("Confirm update") && screen.contains("2.0.0"))
            .unwrap();
        next.replace_file(
            "/channels/stable.json",
            br#"{"protocol_version":1,"version":"3.0.0"}"#.to_vec(),
        );
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|screen| screen.contains("stop watching"))
            .unwrap();
        let operation = update_operation(&h);
        let id = operation["id"].as_str().unwrap();
        assert_eq!(operation["switch"]["target"], "2.0.0");
        assert_eq!(operation["switch"]["repository"]["http"], next.base_url);
        if mode == "activating" {
            wait_for_checkpoint(&h, "switch-activated", "switch");
            terminal
                .wait_until(|screen| screen.contains("Activating"))
                .unwrap();
            terminal.send(Key::Esc).unwrap();
            terminal
                .wait_until(|screen| screen.contains("stopping is no longer available"))
                .unwrap();
        } else {
            wait_for_console_update(&h, id, "binary download", Duration::from_secs(45), |_| {
                next.request_paths().iter().any(|p| p.ends_with(".zst"))
            });
            terminal
                .wait_until(|screen| {
                    screen.contains("Downloading and verifying the backend binary")
                })
                .unwrap();
        }
        if mode == "cancel" {
            terminal.send(Key::Esc).unwrap();
            terminal
                .wait_until(|screen| screen.contains("Confirm stop"))
                .unwrap();
            terminal.send(Key::Enter).unwrap();
            terminal
                .wait_until(|screen| screen.contains("Update cancelled"))
                .unwrap();
        }
        terminal.send(Key::Ctrl('c')).unwrap();
        assert_eq!(terminal.wait_exit().unwrap().code(), Some(130));
        assert!(
            !terminal.screen().alternate_screen(),
            "observer must leave alternate screen"
        );
        if mode == "cancel" {
            let result = update_operation(&h);
            assert_eq!(result["id"], id);
            assert_eq!(result["status"], "cancelled");
            assert_eq!(result["cancel_cleaned"], true);
            assert_eq!(std::fs::read(h.state_path()).unwrap(), old_state);
        } else {
            assert_eq!(update_operation(&h)["cancel_requested"], false);
            if mode == "activating" {
                std::fs::remove_file(&activation_gate).unwrap();
            }
            download_gate.store(true, std::sync::atomic::Ordering::SeqCst);
            let result = wait_for_console_update(
                &h,
                id,
                "successful completion",
                OPERATION_COMPLETION_TIMEOUT,
                |record| record["status"] == "succeeded",
            );
            assert_eq!(result["exit_code"], 0);
            assert_eq!(result["cancel_requested"], false);
            let tx = transaction_of_operation(&h.territory, "switch");
            assert_eq!(tx["transaction_id"], result["transaction_id"]);
            assert_eq!(tx["phase"], "committed");
            assert_eq!(tx["target_version"], operation["switch"]["target"]);
            assert_success(
                &h.command()
                    .args(["operation", "status", id])
                    .output()
                    .unwrap(),
            );
        }
        download_gate.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Keep the real observer open while another session resolves the network
/// transaction, including an already-open confirmation dialog.
#[test]
fn console_reinit_refreshes_external_confirmation_and_automatic_rollback() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for rollback in [false, true] {
        let h = InstallHarness::new("console-reinit-resolution", "healthy", 10_000);
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&h.runtime_config).unwrap()).unwrap();
        config["network_confirm_timeout_ms"] = 180_000.into();
        write_json(&h.runtime_config, &config);
        h.seed_host_services();
        assert_success(&h.run_takeover());
        assert_success(&h.network_command(&["confirm"]));
        let runtime = h.daemon_runtime();
        let _daemon = h.spawn_daemon(&runtime);
        use termlens::Key;
        let mut terminal = termlens::Terminal::builder()
            .size(100, 32)
            .env("LKIT_LANG", "en")
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_TEST_CONSOLE_RUNTIME", &runtime)
            .env(
                lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
                &h.world.systemctl_config,
            )
            .timeout(Duration::from_secs(40))
            .spawn(LKIT)
            .unwrap();
        terminal
            .wait_until(|s| s.contains("Landscape Kit"))
            .unwrap();
        // Overview -> Backup -> Update -> Mirror -> Software -> Reinit.
        for _ in 0..5 {
            terminal.send(Key::Down).unwrap();
        }
        terminal.send(Key::Right).unwrap();
        terminal.wait_until(|s| s.contains("Begin reinit")).unwrap();
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("Select the WAN interface"))
            .unwrap();
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("WAN IPv4 mode"))
            .unwrap();
        // Preserve the discovered WAN mode and advance to the Continue row.
        for _ in 0..3 {
            terminal.send(Key::Down).unwrap();
        }
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("Select LAN interfaces"))
            .unwrap();
        terminal.send(Key::Enter).unwrap();
        terminal.send(Key::Enter).unwrap();
        // Credentials: retain admin, enter matching passwords, submit.
        for _ in 0..2 {
            terminal.send(Key::Down).unwrap();
            terminal.send(Key::Enter).unwrap();
            terminal.send_str("Secret123").unwrap();
            terminal.send(Key::Enter).unwrap();
        }
        terminal.send(Key::Down).unwrap();
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("Confirm reinit"))
            .unwrap();
        // Cancel, change the committed state from another session, and reopen.
        // Reusing the cancelled confirmation's identity would reject submission.
        terminal.send(Key::Esc).unwrap();
        terminal
            .wait_until(|s| !s.contains("Confirm reinit"))
            .unwrap();
        let mut installed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
        installed["committed_at"] = "2020-01-01T00:00:00Z".into();
        write_json(&h.state_path(), &installed);
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("Confirm reinit"))
            .unwrap();
        terminal.send(Key::Enter).unwrap();
        terminal
            .wait_until(|s| s.contains("Network access awaiting confirmation"))
            .unwrap();
        terminal.send(Key::Enter).unwrap();
        let records = || {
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
        let before = records();
        assert_eq!(before["status"], "awaiting_confirmation");
        if rollback {
            // Expire the real transaction; daemon's recovery cycle performs rollback.
            let tx = h.transactions_dir().join(format!(
                "{}.json",
                before["transaction_id"].as_str().unwrap()
            ));
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&tx).unwrap()).unwrap();
            value["network_takeover"]["confirmation_deadline"] = (chrono::Utc::now()
                - chrono::Duration::seconds(1))
            .to_rfc3339()
            .into();
            let staged = tx.with_extension("staged");
            write_json(&staged, &value);
            std::fs::rename(staged, tx).unwrap();
        } else {
            assert_success(
                &h.command()
                    .args(["network", "confirm", "--test-runtime"])
                    .arg(&runtime)
                    .output()
                    .unwrap(),
            );
        }
        terminal
            .wait_until(|s| {
                s.contains(if rollback {
                    "Reinit failed"
                } else {
                    "Reinit complete"
                })
            })
            .unwrap();
        assert!(
            !terminal
                .screen()
                .contains("Network access awaiting confirmation")
        );
        let after = records();
        assert_eq!(after["id"], before["id"]);
        assert_eq!(after["transaction_id"], before["transaction_id"]);
        assert_eq!(
            after["status"],
            if rollback { "failed" } else { "succeeded" }
        );
        terminal.send(Key::Ctrl('c')).unwrap();
        assert_eq!(
            terminal.wait_exit().unwrap().code(),
            Some(if rollback { 5 } else { 0 })
        );
        assert!(!terminal.screen().alternate_screen());
    }
}
