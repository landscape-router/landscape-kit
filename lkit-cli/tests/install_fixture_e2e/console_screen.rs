//! termlens 屏幕级 console e2e:在真 PTY 中运行 `lkit`,VT 解码后断言
//! "用户看到的屏幕"而非原始字节流。全角中文在 ratatui 增量 diff 字节流中
//! 不连续的问题在此消失,锚点可以直接使用本地化文本(对比 console.rs 中
//! 只能锚定 ASCII 巧合锚点的旧测试);等待一律用有界 `wait_until`,不用 sleep。

use std::time::Duration;

use super::support::*;
use termlens::Key;

const TIMEOUT: Duration = Duration::from_secs(10);

fn screen_terminal(world_name: &str, cols: u16, rows: u16) -> (termlens::Terminal, TestWorld) {
    let world = TestWorld::new(world_name);
    let terminal = termlens::Terminal::builder()
        .size(cols, rows)
        .env_clear()
        .env("LKIT_TERRITORY", world.path("territory"))
        .timeout(TIMEOUT)
        .spawn(LKIT)
        .unwrap();
    (terminal, world)
}

/// 中文会话:侧栏与底栏可以直接锚定中文文本;`l` 切到英文后底栏显示目标
/// 语言中文,`[ui] language` 写回配置;双 Esc + Enter 退出干净。
#[test]
fn zh_session_anchors_on_localized_screen_text() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let world = TestWorld::new("termlens-zh");
    let config_path = world.path("territory").join("config.toml");
    let mut terminal = termlens::Terminal::builder()
        .size(100, 28)
        .env_clear()
        .env("LKIT_TERRITORY", world.path("territory"))
        .env("LKIT_LANG", "zh")
        .timeout(TIMEOUT)
        .spawn(LKIT)
        .unwrap();

    terminal
        .wait_until(|screen| screen.contains("导航"))
        .unwrap();
    // 中文底栏显示目标语言:"[L] 切换到 English (en)"。
    terminal
        .wait_until(|screen| screen.contains("切换到 English"))
        .unwrap();
    assert!(terminal.screen().alternate_screen());

    terminal.send(Key::Char('l')).unwrap();
    // 中文会话按 `l` 切到英文:底栏变为 "[L] Switch to 中文 (zh)",写回 en。
    terminal
        .wait_until(|screen| screen.contains("Switch to 中文"))
        .unwrap();
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        config.contains("language = \"en\""),
        "config after zh->en toggle: {config}"
    );

    // 再切回中文,验证两个方向的写回都持久化。
    terminal.send(Key::Char('l')).unwrap();
    terminal
        .wait_until(|screen| screen.contains("切换到 English"))
        .unwrap();
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        config.contains("language = \"zh\""),
        "config after en->zh toggle: {config}"
    );

    // 从中文界面退出:退出锚点全部使用中文——这正是旧字节流测试做不到的
    // (全角文本在增量 diff 字节流中不连续,只能靠 ASCII 巧合锚点 + sleep)。
    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("退出已预备"))
        .unwrap();
    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("确认退出"))
        .unwrap();
    terminal.send(Key::Enter).unwrap();
    assert!(terminal.wait_exit().unwrap().success());
    assert!(
        !terminal.screen().alternate_screen(),
        "console must leave the alternate screen on exit"
    );
}

/// 尺寸路径:100x28 正常渲染,收到 SIGWINCH 缩到 60x14 后进入 too-small
/// 提示屏(菜单消失),再放大回 100x28 恢复完整布局,最后正常退出。
#[test]
fn resize_roundtrips_through_the_too_small_screen() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let (mut terminal, _world) = screen_terminal("termlens-resize", 100, 28);
    terminal
        .wait_until(|screen| screen.contains("Navigation"))
        .unwrap();

    terminal.resize(60, 14).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Terminal too small"))
        .unwrap();
    assert!(
        !terminal.screen().contains("Navigation"),
        "the menu must disappear on the too-small screen"
    );

    terminal.resize(100, 28).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Navigation"))
        .unwrap();

    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Exit armed"))
        .unwrap();
    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Confirm exit"))
        .unwrap();
    terminal.send(Key::Enter).unwrap();
    assert!(terminal.wait_exit().unwrap().success());
}

/// 在真 PTY 中走完所有面板,把每步解码后的屏幕文本 dump 到
/// `$LKIT_CONSOLE_GALLERY/real-*.txt`(仅在 `LKIT_CONSOLE_GALLERY` 设置时执行,
/// 由 `scripts/console-layout-gallery.sh` 在 docker 内驱动)。与 gallery 单测的
/// 确定性 Buffer 渲染互补:这里证明真实 crossterm/crossterm-PTY 路径下
/// 用户实际看到的屏幕。
#[test]
fn walks_all_panels_and_dumps_real_screens() {
    if !e2e_enabled() {
        return;
    }
    let Some(out_dir) = std::env::var_os("LKIT_CONSOLE_GALLERY") else {
        return;
    };
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let out_dir = std::path::PathBuf::from(out_dir);
    std::fs::create_dir_all(&out_dir).unwrap();

    let world = TestWorld::new("termlens-walk");
    let mut terminal = termlens::Terminal::builder()
        .size(100, 28)
        .env_clear()
        .env("LKIT_TERRITORY", world.path("territory"))
        .env("LKIT_LANG", "en")
        .timeout(TIMEOUT)
        .spawn(LKIT)
        .unwrap();
    let dump = |terminal: &termlens::Terminal, name: &str| {
        std::fs::write(
            out_dir.join(format!("real-{name}.txt")),
            terminal.screen().text(),
        )
        .unwrap();
    };
    // (菜单标题出现两次 Down 的次数不精确;未安装世界里 Update 需要
    // Snapshot::Installed、Reinit 需要 Installed+systemd,`select_next_menu`
    // 都会跳过,因此只走可达面板。不可达面板的布局由确定性快照
    // (update-panel-en/reinit-panel-en)覆盖。)
    let panels = [
        ("01-overview", "Overview"),
        ("02-install", "Install"),
        ("03-backup", "Backup"),
        ("04-mirror", "Mirror"),
        ("05-software", "Common software"),
    ];
    terminal
        .wait_until(|screen| screen.contains("Navigation"))
        .unwrap();
    dump(&terminal, "00-overview-navigation");
    for (name, title) in panels {
        // Esc 必须单独送达并被消费掉:crossterm 会把紧跟的转义序列并入
        // 同一次解析,因此每一步都以屏幕锚点确认上一个键已被处理:
        // Esc 后等导航 footer("Up/Down Menu" 仅出现在导航态 footer),
        // Down 后等导航光标 `> {title}` 落到目标项,Right 后等 footer
        // 离开导航态(焦点移入面板)。
        if name != "01-overview" {
            terminal.send(Key::Esc).unwrap();
            if terminal
                .wait_until(|screen| screen.contains("Up/Down Menu"))
                .is_err()
            {
                // Install 面板进入时自动运行环境检查,发现错误会自动展开
                // 并聚焦检查列表;该展开层先消费一次 Esc,超时后补发一次。
                terminal.send(Key::Esc).unwrap();
                terminal
                    .wait_until(|screen| screen.contains("Up/Down Menu"))
                    .unwrap_or_else(|error| panic!("{name} esc-to-menu: {error}"));
            }
            terminal.send(Key::Down).unwrap();
            terminal
                .wait_until(|screen| screen.contains(&format!("> {title}")))
                .unwrap_or_else(|error| panic!("{name} cursor-to-menu: {error}"));
        }
        terminal.send(Key::Right).unwrap();
        terminal
            .wait_until(|screen| !screen.contains("Up/Down Menu"))
            .unwrap_or_else(|error| panic!("{name} focus-panel: {error}"));
        dump(&terminal, name);
    }
    terminal.send(Key::Esc).unwrap();
    if terminal
        .wait_until(|screen| screen.contains("Up/Down Menu"))
        .is_err()
    {
        terminal.send(Key::Esc).unwrap();
    }
    terminal
        .wait_until(|screen| screen.contains("Up/Down Menu"))
        .unwrap();
    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Exit armed"))
        .unwrap();
    terminal.send(Key::Esc).unwrap();
    terminal
        .wait_until(|screen| screen.contains("Confirm exit"))
        .unwrap();
    terminal.send(Key::Enter).unwrap();
    assert!(terminal.wait_exit().unwrap().success());
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_preferences() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("dual-preferences", "healthy", 10_000);
    let _daemon = h.spawn_daemon(&h.daemon_runtime());
    let open = || {
        let mut term = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LC_ALL", "C")
            .timeout(Duration::from_secs(20))
            .spawn(LKIT)
            .unwrap();
        term.wait_until(|s| s.contains("Switch to 中文")).unwrap();
        // Uninstalled: Overview, Install, Backup, Mirror, Software, Proxy.
        for key in [
            Key::Down,
            Key::Down,
            Key::Down,
            Key::Down,
            Key::Down,
            Key::Enter,
        ] {
            term.send(key).unwrap();
        }
        term.wait_until(|s| s.contains("Save settings") && s.contains("Environment"))
            .unwrap();
        term
    };
    let mut a = open();
    let mut b = open();
    a.send(Key::Char('l')).unwrap();
    a.wait_until(|s| s.contains("切换到 English")).unwrap();
    let status = h
        .command()
        .env_remove("LKIT_LANG")
        .env("LC_ALL", "C")
        .arg("status")
        .output()
        .unwrap();
    assert_success(&status);
    assert!(String::from_utf8_lossy(&status.stdout).contains("常驻服务已连接"));
    b.send(Key::Left).unwrap();
    b.send(Key::Char('s')).unwrap();
    b.wait_until(|s| s.contains("Proxy saved") && s.contains("Direct"))
        .unwrap();
    for key in [Key::Right, Key::Down, Key::Enter] {
        a.send(key).unwrap();
    }
    for c in "http://localhost:7890".chars() {
        a.send(Key::Char(c)).unwrap();
    }
    a.send(Key::Enter).unwrap();
    a.send(Key::Char('s')).unwrap();
    a.wait_until(|s| s.contains("代理配置已变更") && s.contains("localhost:7890"))
        .unwrap();

    // Losing the socket must not allow a local save in a managed deployment.
    let socket = h.run_dir().join("control/daemon.sock");
    std::fs::rename(&socket, socket.with_extension("away")).unwrap();
    b.send(Key::Right).unwrap();
    b.send(Key::Char('s')).unwrap();
    b.wait_until(|s| s.contains("Cannot reach the lkit configuration service"))
        .unwrap();
    let text = std::fs::read_to_string(h.territory.join("config.toml")).unwrap();
    assert!(text.contains("language = \"zh\"") && text.contains("mode = \"direct\""));
    for mut term in [a, b] {
        term.send(Key::Ctrl('c')).unwrap();
        assert!(term.wait_exit().unwrap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_flare_preferences() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("dual-flare", "healthy", 10_000);
    let _daemon = h.spawn_daemon(&h.daemon_runtime());
    let setup = |args: &[&str]| {
        let output = h
            .command()
            .args(["flare", "setup"])
            .args(args)
            .output()
            .unwrap();
        assert_success(&output);
        String::from_utf8(output.stdout).unwrap()
    };
    let open = || {
        let mut t = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(20))
            .spawn(LKIT)
            .unwrap();
        t.wait_until(|s| s.contains("Navigation")).unwrap();
        t.send(Key::Right).unwrap();
        t.send(Key::Char('f')).unwrap();
        t.wait_until(|s| s.contains("Flare recovery channel") && s.contains("Listening  any"))
            .unwrap();
        t
    };
    let mut a = open();
    let mut b = open();
    a.send(Key::Char('p')).unwrap();
    a.send(Key::Ctrl('u')).unwrap();
    for c in "22,8080-8082".chars() {
        a.send(Key::Char(c)).unwrap();
    }
    a.send(Key::Enter).unwrap();
    a.send(Key::Char('s')).unwrap();
    a.wait_until(|s| s.contains("22,8080,8081,8082") && s.contains("Listening  any"))
        .unwrap();
    b.send(Key::Char('t')).unwrap();
    b.send(Key::Char('s')).unwrap();
    b.wait_until(|s| s.contains("Flare settings changed") && s.contains("[ ] Enable Flare"))
        .unwrap();
    let current = setup(&[]);
    assert!(current.contains("enabled: true") && current.contains("22,8080,8081,8082"));

    a.send(Key::Char('t')).unwrap();
    a.send(Key::Char('s')).unwrap();
    a.wait_until(|s| s.contains("Not listening")).unwrap();
    assert!(setup(&[]).contains("enabled: false"));
    setup(&[
        "--enabled",
        "true",
        "--psk",
        "test-only-discovery-key",
        "--token",
        "test-only-token",
    ]);
    assert!(!setup(&[]).contains("test-only-"));
    a.send(Key::Esc).unwrap();
    a.wait_until(|s| !s.contains("Flare recovery channel"))
        .unwrap();
    a.send(Key::Char('f')).unwrap();
    a.wait_until(|s| s.contains("Listening  any") && !s.contains("test-only-"))
        .unwrap();
    a.send(Key::Esc).unwrap();
    a.wait_until(|s| !s.contains("Flare recovery channel"))
        .unwrap();
    a.send(Key::Enter).unwrap();
    a.wait_until(|s| s.contains("test-only-discovery-key"))
        .unwrap();
    let saved = std::fs::read(h.config_path()).unwrap();
    let socket = h.run_dir().join("control/daemon.sock");
    std::fs::rename(&socket, socket.with_extension("away")).unwrap();
    let offline = setup(&[]);
    assert!(offline.contains("runtime status unavailable") && !offline.contains("test-only-"));
    let write = h
        .command()
        .args(["flare", "setup", "--enabled", "false"])
        .output()
        .unwrap();
    assert!(!write.status.success());
    assert_eq!(std::fs::read(h.config_path()).unwrap(), saved);
    for mut term in [a, b] {
        term.send(Key::Ctrl('c')).unwrap();
        assert!(term.wait_exit().unwrap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_source_preferences() {
    use std::io::Write;
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let other = RepositoryServer::start(repository_files_for("2.0.0"));
    let h = InstallHarness::new("dual-sources", "healthy", 30_000);
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let open = || {
        let mut t = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(20))
            .spawn(LKIT)
            .unwrap();
        t.wait_until(|s| s.contains("Navigation")).unwrap();
        // On an uninstalled host Release source follows Frontend.
        for _ in 0..7 {
            t.send(Key::Down).unwrap();
        }
        t.send(Key::Enter).unwrap();
        t.wait_until(|s| {
            s.contains("ThisSeanZhang/landscape")
                && s.contains("[x] Check against official releases")
        })
        .unwrap();
        t
    };
    let mut a = open();
    let mut b = open();
    for key in [Key::Right, Key::Right, Key::Down, Key::Enter] {
        a.send(key).unwrap();
    }
    for c in h.repository.base_url.trim_end_matches('/').chars() {
        a.send(Key::Char(c)).unwrap();
    }
    a.send(Key::Enter).unwrap();
    a.send(Key::Char('s')).unwrap();
    a.wait_until(|s| s.contains("Source settings saved") && s.contains(&h.repository.base_url))
        .unwrap();

    // A change to the repository does not invalidate B's verification edit.
    for key in [Key::Down, Key::Enter, Key::Char('s')] {
        b.send(key).unwrap();
    }
    b.wait_until(|s| {
        s.contains("Source settings saved")
            && s.contains(&h.repository.base_url)
            && s.contains("[ ] Check against")
    })
    .unwrap();
    for key in [Key::Down, Key::Enter, Key::Char('s')] {
        a.send(key).unwrap();
    }
    a.wait_until(|s| s.contains("Source settings changed") && s.contains("[ ] Check against"))
        .unwrap();
    b.send(Key::Enter).unwrap();
    b.send(Key::Char('s')).unwrap();
    b.wait_until(|s| s.contains("Source settings saved") && s.contains("[x] Check against"))
        .unwrap();
    for mut term in [a, b] {
        term.send(Key::Ctrl('c')).unwrap();
        assert!(term.wait_exit().unwrap().success());
    }
    assert!(h.repository.request_paths().is_empty() && other.request_paths().is_empty());
    let saved = std::fs::read_to_string(h.config_path()).unwrap();
    assert!(saved.contains("auto_probe = true") && saved.contains(&h.repository.base_url));
    let install = h
        .command()
        .args([
            "install",
            "--non-interactive",
            "--version",
            VERSION,
            "--install-dir",
        ])
        .arg(&h.install_root)
        .args(["--admin-user", "admin", "--password-file"])
        .arg(&h.password)
        .arg("--test-runtime")
        .arg(&runtime)
        .output()
        .unwrap();
    assert_success(&install);
    let requests = h.repository.request_paths();
    assert!(requests.iter().any(|p| p.ends_with(".zst")));
    assert!(other.request_paths().is_empty());
    assert_eq!(std::fs::read_to_string(h.config_path()).unwrap(), saved);

    let mut pty = Pty::open();
    pty.master.write_all(b"yes\n").unwrap();
    let mut update = h.command();
    update
        .args([
            "update",
            "--accept-custom-backend",
            "--no-probe",
            "--repository",
            &other.base_url,
            "--test-runtime",
        ])
        .arg(&runtime);
    attach_pty(&mut update, &pty);
    assert!(update.status().unwrap().success(), "{}", h.service_log());
    assert_eq!(h.repository.request_paths(), requests);
    assert!(other.request_paths().iter().any(|p| p.ends_with(".zst")));
    assert_eq!(std::fs::read_to_string(h.config_path()).unwrap(), saved);
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_frontend_preferences() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let first = RepositoryServer::start(frontend_files_for("1.0.0", "<h1>First UI</h1>"));
    let next = RepositoryServer::start(frontend_files_for("1.1.0", "<h1>Next UI</h1>"));
    let h = InstallHarness::new("dual-frontend", "healthy", 30_000);
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let cli = |args: &[&str]| {
        let out = h
            .command()
            .env("LKIT_LANG", "en")
            .arg("frontend")
            .args(args)
            .output()
            .unwrap();
        assert_success(&out);
        String::from_utf8(out.stdout).unwrap()
    };
    let open = |url: &str, id: &str| {
        let mut t = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(20))
            .spawn(LKIT)
            .unwrap();
        t.wait_until(|s| s.contains("Navigation")).unwrap();
        for _ in 0..6 {
            t.send(Key::Down).unwrap();
        }
        t.send(Key::Enter).unwrap();
        t.send(Key::Enter).unwrap();
        t.wait_until(|s| s.contains("F3 Register only")).unwrap();
        for c in url.chars() {
            t.send(Key::Char(c)).unwrap();
        }
        t.send(Key::Tab).unwrap();
        for c in id.chars() {
            t.send(Key::Char(c)).unwrap();
        }
        t
    };
    let mut a = open(&first.base_url, "first-ui");
    let mut b = open(&next.base_url, "next-ui");
    a.send(Key::F(3)).unwrap();
    a.wait_until(|s| s.contains("Settings saved") && s.contains("first-ui"))
        .unwrap();
    assert!(cli(&["list"]).contains("active: official"));
    a.send(Key::Char('s')).unwrap();
    a.wait_until(|s| s.contains("Set default frontend") && s.contains("management API"))
        .unwrap();
    a.send(Key::Enter).unwrap();
    a.wait_until(|s| s.contains("Configured  first-ui"))
        .unwrap();
    b.send(Key::F(3)).unwrap();
    b.wait_until(|s| s.contains("Frontend settings changed") && s.contains("next-ui"))
        .unwrap();
    b.send(Key::F(5)).unwrap();
    b.wait_until(|s| s.contains("next-ui") && !s.contains("Frontend settings changed"))
        .unwrap();
    b.send(Key::F(3)).unwrap();
    b.wait_until(|s| s.contains("Settings saved") && s.contains("Configured  first-ui"))
        .unwrap();
    for mut term in [a, b] {
        term.send(Key::Ctrl('c')).unwrap();
        assert!(term.wait_exit().unwrap().success());
    }
    let list = cli(&["list"]);
    assert!(list.contains("active: first-ui") && list.contains("next-ui"));
    assert!(first.request_paths().is_empty() && next.request_paths().is_empty());
    let install = h
        .command()
        .args([
            "install",
            "--non-interactive",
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
        .arg(&runtime)
        .output()
        .unwrap();
    assert_success(&install);
    let live = h.install_root.join("current/static/index.html");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "<h1>First UI</h1>");
    cli(&["select", "next-ui"]);
    let status = cli(&["status"]);
    assert!(
        status.contains("next-ui") && status.contains("source_id=first-ui"),
        "{status}"
    );
    assert!(next.request_paths().is_empty());
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "<h1>First UI</h1>");
    correct_frontend_choices(&h, &first, &next, &cli);
    cli(&["remove", "first-ui"]);
    cli(&["add", "another", "demo/another", "--tag", "v1"]);
    let saved = std::fs::read(h.config_path()).unwrap();
    let socket = h.run_dir().join("control/daemon.sock");
    std::fs::rename(&socket, socket.with_extension("away")).unwrap();
    assert!(cli(&["list"]).contains("next-ui"));
    assert!(cli(&["status"]).contains("source_id=next-ui"));
    let failed = h
        .command()
        .args(["frontend", "select", "official"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(std::fs::read(h.config_path()).unwrap(), saved);
}

// FE-11 / FE-10 共用已安装的 root fixture。默认源是 next-ui，现场仍是 first-ui。
#[cfg(target_os = "linux")]
fn correct_frontend_choices(
    h: &InstallHarness,
    first: &RepositoryServer,
    next: &RepositoryServer,
    cli: &impl Fn(&[&str]) -> String,
) {
    use std::fs;

    let live = h.install_root.join("current/static");
    let page = || fs::read_to_string(live.join("index.html")).unwrap();
    let config = || fs::read(h.config_path()).unwrap();
    let state = || fs::read(h.state_path()).unwrap();
    let baseline = || fs::read(h.install_root.join("current/static.zip")).unwrap();
    let official = baseline();
    let backend_requests = h.repository.request_paths();
    let first_requests = first.request_paths();
    let pid = h.running_pid();
    let saved = config();
    let installed = state();

    // 源码目录本身也有入口，拒绝原因必须指向源码标记和正确的构建目录。
    let source = h.world.path("web-ui");
    let dist = source.join("dist");
    fs::create_dir_all(dist.join("assets")).unwrap();
    fs::write(source.join("package.json"), "{}").unwrap();
    fs::write(source.join("index.html"), "<h1>Source UI</h1>").unwrap();
    fs::write(dist.join("index.html"), "<h1>Local UI</h1>").unwrap();
    fs::write(dist.join("assets/main.js"), "console.log('local')").unwrap();
    let before_apply = h.operation_records();
    let rejected = h
        .command()
        .args(["frontend", "apply", "--yes"])
        .arg(&source)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert_eq!(rejected.status.code(), Some(1), "{error}");
    assert!(
        error.contains("package.json") && error.contains("dist/"),
        "{error}"
    );
    assert_eq!(page(), "<h1>First UI</h1>");
    assert_eq!(h.operation_records(), before_apply);
    assert_eq!(state(), installed);
    assert_eq!(config(), saved);
    assert_eq!(baseline(), official);

    cli(&["apply", dist.to_str().unwrap(), "--yes"]);
    let local = state();
    let deployed: serde_json::Value = serde_json::from_slice(&local).unwrap();
    assert_eq!(deployed["frontend"]["origin"], "local");
    assert!(deployed["frontend"]["source_id"].is_null());
    let tree = deployed["frontend"]["tree_sha256"].as_str().unwrap();
    assert_eq!(tree.len(), 64);
    let status = cli(&["status"]);
    assert!(status.contains("deployed: origin=local"), "{status}");
    assert!(status.contains("lkit frontend use next-ui"), "{status}");
    let check_local = |expected_config: &[u8]| {
        assert_eq!(page(), "<h1>Local UI</h1>");
        assert_eq!(
            fs::read_to_string(live.join("assets/main.js")).unwrap(),
            "console.log('local')"
        );
        assert!(!live.join("package.json").exists());
        assert_eq!(state(), local);
        assert_eq!(config(), expected_config);
        assert_eq!(baseline(), official);
        assert_eq!(h.running_pid(), pid);
    };
    check_local(&saved);
    assert_eq!(h.repository.request_paths(), backend_requests);
    assert_eq!(first.request_paths(), first_requests);
    assert!(next.request_paths().is_empty());

    // 粘贴了新地址却沿用旧源 ID，不能覆盖已登记的地址或提前下载。
    let wrong = h
        .command()
        .args(["frontend", "use", &next.base_url])
        .args(["--id", "first-ui", "--yes"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&wrong.stderr);
    assert_eq!(wrong.status.code(), Some(2), "{error}");
    assert!(
        error.contains("first-ui") && error.contains("--id"),
        "{error}"
    );
    assert!(next.request_paths().is_empty());
    check_local(&saved);

    // 等 CLI 完成预览再改变条件，确保失败发生在用户确认后的 daemon 操作中。
    let preview = |args: &[&str], url: &str| {
        let mut term = termlens::Terminal::builder()
            .size(160, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .args(["frontend", "use"])
            .args(args)
            .timeout(OPERATION_COMPLETION_TIMEOUT)
            .spawn(LKIT)
            .unwrap();
        term.wait_until(|s| s.contains(url) && s.contains("Type `yes` to trust and apply"))
            .unwrap();
        term
    };
    let confirm_failure = |mut term: termlens::Terminal, reason: &str| {
        let previous = h.operation_records();
        term.send_str("yes").unwrap();
        term.send(Key::Enter).unwrap();
        let code = term.wait_exit().unwrap().code();
        assert_eq!(code, Some(1), "{}", term.screen().text());
        assert!(term.screen().contains(reason), "{}", term.screen().text());
        let records = h.operation_records();
        assert_eq!(records.len(), previous.len() + 1);
        let failed = records
            .iter()
            .find(|r| !previous.iter().any(|old| old["id"] == r["id"]))
            .unwrap();
        assert_eq!(failed["kind"], "frontend");
        assert_eq!(failed["status"], "failed");
        let message = failed["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
    };
    let broken = RepositoryServer::start(frontend_files_for("2.0.0", "<h1>Other UI</h1>"));
    let attempt = preview(&[&broken.base_url, "--id", "other-ui"], &broken.base_url);
    let preview_requests = broken.request_paths().len();
    let archive = "/releases/2.0.0/static.zip";
    broken.truncate_response(Some(archive));
    confirm_failure(attempt, "request failed");
    assert!(
        broken.request_paths()[preview_requests..]
            .iter()
            .any(|p| p == archive)
    );
    check_local(&saved);

    let stale = preview(&["next-ui"], &next.base_url);
    cli(&["select", "first-ui"]);
    let concurrent = config();
    assert_ne!(concurrent, saved);
    confirm_failure(stale, "frontend configuration changed since preview");
    check_local(&concurrent);
    assert!(cli(&["list"]).contains("active: first-ui"));

    cli(&["use", "next-ui", "--yes"]);
    assert_eq!(page(), "<h1>Next UI</h1>");
    assert!(!live.join("assets/main.js").exists());
    let updated: serde_json::Value = serde_json::from_slice(&state()).unwrap();
    assert_eq!(updated["frontend"]["origin"], "http");
    assert_eq!(updated["frontend"]["source_id"], "next-ui");
    assert_eq!(updated["frontend"]["location"], next.base_url);
    let (digest, _) = sha256(&static_zip_for("<h1>Next UI</h1>"));
    assert_eq!(updated["frontend"]["asset_sha256"], digest);
    let next_tree = updated["frontend"]["tree_sha256"].as_str().unwrap();
    assert_eq!(next_tree.len(), 64);
    assert_ne!(next_tree, tree);
    let status = cli(&["status"]);
    assert!(
        status.contains("configured: \"next-ui\"") && status.contains("source_id=next-ui"),
        "{status}"
    );
    assert!(
        !status.contains("differ from the configured source"),
        "{status}"
    );
    assert_eq!(baseline(), official);
    assert_eq!(h.repository.request_paths(), backend_requests);
    assert_eq!(h.running_pid(), pid);
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_backup_survives_console_exit_and_other_terminal_observes_one_result() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("dual-backup", "healthy", 30_000);
    assert_success(&h.run());
    let gate = h.run_dir().join("test-repair-backup-preparing.gate");
    std::fs::write(&gate, "pause").unwrap();
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon_at_checkpoint(&runtime, "backup-preparing");
    let open = || {
        let mut term = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(25))
            .spawn(LKIT)
            .unwrap();
        term.wait_until(|s| s.contains("Navigation") && s.contains("Live"))
            .unwrap();
        term
    };
    let mut a = open();
    a.send(Key::Down).unwrap(); // The installed host skips Install.
    a.send(Key::Enter).unwrap();
    a.wait_until(|s| s.contains("Create backup")).unwrap();
    a.send(Key::Enter).unwrap();
    a.wait_until(|s| s.contains("Remark:")).unwrap();
    for c in "shared".chars() {
        a.send(Key::Char(c)).unwrap();
    }
    a.send(Key::Enter).unwrap();
    wait_for_checkpoint(&h, "backup-preparing", "maintenance");
    a.send(Key::Ctrl('c')).unwrap();
    assert!(a.wait_exit().unwrap().success());
    let cli = |args: &[&str]| {
        let output = h
            .command()
            .env("LKIT_LANG", "en")
            .args(args)
            .output()
            .unwrap();
        assert_success(&output);
        String::from_utf8(output.stdout).unwrap()
    };
    let state: serde_json::Value = serde_json::from_str(&cli(&["status", "--json"])).unwrap();
    let task = &state["active_operation"];
    assert_eq!(task["kind"], "backup_create");
    let id = task["operation_id"].as_str().unwrap();
    let mut b = open();
    b.send(Key::F(4)).unwrap();
    b.wait_until(|s| s.contains(id) && s.contains("Create backup"))
        .unwrap();
    std::fs::remove_file(gate).unwrap();
    b.wait_until(|s| s.contains(id) && s.contains("Operation completed successfully"))
        .unwrap();
    b.send(Key::Ctrl('c')).unwrap();
    assert!(b.wait_exit().unwrap().success());

    let mut browser = open();
    browser.send(Key::Down).unwrap();
    browser.send(Key::Enter).unwrap();
    browser.wait_until(|s| s.contains("shared")).unwrap();
    let list = cli(&["backup", "list"]);
    assert_eq!(list.lines().count(), 1, "{list}");
    assert!(list.contains("remark=shared status=valid"));
    let records: Vec<serde_json::Value> =
        serde_json::from_str(&cli(&["operation", "list"])).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["id"], id);
    let backup = list.split_whitespace().next().unwrap();
    assert_eq!(records[0]["maintenance"]["created_backup_id"], backup);
    assert!(cli(&["backup", "show", "--backup", backup]).contains(&format!("backup_id: {backup}")));
    cli(&["backup", "verify", "--backup", backup]);

    // Interrupt a real copy after its first chunk, then retry by ID from a new CLI.
    let export_dir = h.host.join("exports");
    std::fs::create_dir(&export_dir).unwrap();
    let copy = export_dir.join("retry.lkb");
    let export = [
        "backup",
        "export",
        "--backup",
        backup,
        "--output",
        copy.to_str().unwrap(),
    ];
    let gate = h.run_dir().join("test-repair-backup-export.gate");
    std::fs::write(&gate, "pause").unwrap();
    let mut interrupted = h
        .command()
        .env("LKIT_TEST_REPAIR_CHECKPOINT", "backup-export")
        .args(export)
        .spawn()
        .unwrap();
    wait_for_checkpoint(&h, "backup-export", "backup_export");
    assert!(!copy.exists());
    assert_eq!(std::fs::read_dir(&export_dir).unwrap().count(), 1);
    assert_eq!(
        unsafe { libc::kill(interrupted.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    // The runtime joins the blocking checkpoint worker on exit. Release it
    // only after cancellation has dropped the output and removed the partial file.
    let deadline = std::time::Instant::now() + TIMEOUT;
    while std::fs::read_dir(&export_dir).unwrap().count() != 0
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::remove_file(gate).unwrap();
    assert_eq!(interrupted.wait().unwrap().code(), Some(130));
    assert_eq!(std::fs::read_dir(&export_dir).unwrap().count(), 0);
    assert!(cli(&export).contains(backup));
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        std::fs::read(h.backups_dir().join(format!("{backup}.lkb"))).unwrap()
    );
    assert_eq!(
        h.command().args(export).output().unwrap().status.code(),
        Some(2)
    );
    cli(&["backup", "verify", "--file", copy.to_str().unwrap()]);

    // Try an occupied filename, then edit just the suffix in the same dialog.
    let occupied = export_dir.join("from-tui.lkb");
    std::fs::write(&occupied, b"previous export").unwrap();
    let tui_copy = export_dir.join("from-tui-2.lkb");
    browser.send(Key::Down).unwrap();
    browser.send(Key::Char('e')).unwrap();
    browser
        .wait_until(|s| s.contains("Export backup") && s.contains(backup))
        .unwrap();
    for c in occupied.to_str().unwrap().chars() {
        browser.send(Key::Char(c)).unwrap();
    }
    browser.wait_until(|s| s.contains("from-tui.lkb_")).unwrap();
    browser.send(Key::Enter).unwrap();
    browser
        .wait_until(|s| {
            s.contains("Choose a new path") && s.contains("from-tui.lkb_") && s.contains(backup)
        })
        .unwrap();
    assert_eq!(std::fs::read(&occupied).unwrap(), b"previous export");
    for _ in ".lkb".chars() {
        browser.send(Key::Backspace).unwrap();
    }
    for c in "-2.lkb".chars() {
        browser.send(Key::Char(c)).unwrap();
    }
    browser
        .wait_until(|s| s.contains("from-tui-2.lkb_") && !s.contains("Choose a new path"))
        .unwrap();
    browser.send(Key::Enter).unwrap();
    browser
        .wait_until(|s| s.contains(&format!("exported backup {backup}")) && s.contains("shared"))
        .unwrap();
    assert_eq!(std::fs::read(&occupied).unwrap(), b"previous export");
    assert_eq!(
        std::fs::read(&tui_copy).unwrap(),
        std::fs::read(&copy).unwrap()
    );
    cli(&["backup", "verify", "--file", tui_copy.to_str().unwrap()]);
    assert_eq!(cli(&["backup", "list"]), list);
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(&cli(&["operation", "list"])).unwrap(),
        records
    );

    let delete = ["backup", "delete", "--backup", backup];
    let missing = h
        .command()
        .args(delete)
        .arg("--non-interactive")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--yes"));
    let original = std::fs::read(&copy).unwrap();
    for answer in ["", "y", "no"] {
        let mut prompt = Confirmation::start(h.command().args(delete));
        prompt.answer(&format!("delete backup {backup}?"), answer);
        prompt.expect_exit(1);
        assert_eq!(h.operation_records(), records);
        assert_eq!(
            std::fs::read(h.backups_dir().join(format!("{backup}.lkb"))).unwrap(),
            original
        );
    }
    let mut prompt = Confirmation::start(h.command().args(delete));
    prompt.answer(&format!("delete backup {backup}?"), "yes");
    prompt.expect_exit(0);
    assert!(!h.backups_dir().join(format!("{backup}.lkb")).exists());

    browser
        .wait_until(|s| !s.contains("shared") && s.contains("Create backup"))
        .unwrap();
    let missing = h
        .command()
        .args(["backup", "delete", "--backup", backup, "--yes"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let records: Vec<serde_json::Value> =
        serde_json::from_str(&cli(&["operation", "list"])).unwrap();
    assert!(
        records
            .iter()
            .any(|r| r["maintenance"]["action"]["kind"] == "delete" && r["status"] == "failed")
    );
    let output = h.host.join("copy.lkb");
    cli(&[
        "backup",
        "create",
        "--remark",
        "local",
        "--output",
        output.to_str().unwrap(),
    ]);
    cli(&["backup", "verify", "--file", output.to_str().unwrap()]);
    assert!(cli(&["service", "status"]).contains("Running"));
    browser
        .wait_until(|s| s.contains("local") && !s.contains("shared"))
        .unwrap();
    browser.send(Key::Ctrl('c')).unwrap();
    assert!(browser.wait_exit().unwrap().success());
    let bad = h
        .command()
        .args(["service", "restart", "--confirm-drift", "bad"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    cli(&["service", "restart"]);
    // Replace the fixture with another working build. Restart must be explicit.
    let binary = h.install_root.join("current/landscape-webserver");
    let candidate = h.host.join("modified-webserver");
    std::fs::copy(&binary, &candidate).unwrap();
    let mut contents = std::fs::read(&candidate).unwrap();
    contents.extend_from_slice(b"modified fixture");
    std::fs::write(&candidate, contents).unwrap();
    std::fs::rename(candidate, binary).unwrap();
    let warning = h
        .command()
        .env("LKIT_LANG", "en")
        .args(["--non-interactive", "service", "restart"])
        .output()
        .unwrap();
    assert_eq!(warning.status.code(), Some(2), "{warning:?}");
    let stderr = String::from_utf8(warning.stderr).unwrap();
    assert!(stderr.contains("SHA-256") && !stderr.contains("Type yes"));
    let token = stderr
        .split("--confirm-drift ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    cli(&["service", "restart", "--confirm-drift", token]);
    assert!(cli(&["service", "status"]).contains("Running"));
    let local = cli(&["backup", "list"]);
    let local_id = local.split_whitespace().next().unwrap();
    let managed = h.backups_dir().join(format!("{local_id}.lkb"));
    assert_eq!(
        std::fs::read(&managed).unwrap(),
        std::fs::read(&output).unwrap()
    );
    let socket = h.run_dir().join("control/daemon.sock");
    std::fs::rename(&socket, socket.with_extension("away")).unwrap();
    // A crashed listener can leave its filesystem node behind.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    for mode in ["show", "verify"] {
        cli(&["backup", mode, "--file", output.to_str().unwrap()]);
        for source in [
            ["--backup", local_id],
            ["--file", managed.to_str().unwrap()],
        ] {
            assert!(
                !h.command()
                    .args(["backup", mode])
                    .args(source)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
    }
    assert!(
        !h.command()
            .args(["backup", "list"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let before = cli(&["operation", "list"]);
    for args in [
        &["backup", "create", "--remark", "offline"][..],
        &[
            "repair",
            "service",
            "--test-runtime",
            runtime.to_str().unwrap(),
        ],
    ] {
        assert!(!h.command().args(args).output().unwrap().status.success());
    }
    assert_eq!(cli(&["operation", "list"]), before);
}

#[cfg(target_os = "linux")]
#[test]
fn console_restore_rejects_stale_confirmations_then_retries() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("tui-restore-conflicts", "healthy", 30_000);
    assert_success(&h.run());
    let runtime = h.daemon_runtime();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&runtime).unwrap()).unwrap();
    config["network_confirm_timeout_ms"] = 120_000.into();
    write_json(&runtime, &config);
    let _daemon = h.spawn_daemon(&runtime);
    let cache = h.install_root.join("data/geo_tmp/geo.dat");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let open = || {
        let mut term = termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env(
                lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
                &h.world.systemctl_config,
            )
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_INSTALL_DIR", &h.install_root)
            .env("LKIT_TEST_CONSOLE_RUNTIME", &runtime)
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(30))
            .spawn(LKIT)
            .unwrap();
        term.wait_until(|s| s.contains("Navigation") && s.contains("Live"))
            .unwrap();
        term.send(Key::Down).unwrap();
        term.send(Key::Enter).unwrap();
        term.wait_until(|s| s.contains("> Create backup")).unwrap();
        term
    };
    let backups = || {
        std::fs::read_dir(h.backups_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "lkb"))
            .collect::<Vec<_>>()
    };
    let create = |term: &mut termlens::Terminal, remark: &str| {
        std::fs::write(&cache, remark).unwrap();
        term.send(Key::Enter).unwrap();
        term.wait_until(|s| s.contains("Remark:")).unwrap();
        for c in remark.chars() {
            term.send(Key::Char(c)).unwrap();
        }
        term.send(Key::Enter).unwrap();
        // The input dialog already says "will be created" and echoes the remark.
        // Wait for the exact completion notice and the refreshed catalog row.
        term.wait_until_for(
            |s| {
                s.contains("> Create backup")
                    && s.contains(remark)
                    && backups().iter().any(|path| {
                        let id = path.file_stem().unwrap().to_str().unwrap();
                        s.contains(&format!("backup {id} created"))
                    })
            },
            OPERATION_COMPLETION_TIMEOUT,
        )
        .unwrap();
        let paths = backups();
        assert_eq!(paths.len(), 1);
        std::fs::write(&cache, b"live").unwrap();
        paths.into_iter().next().unwrap()
    };
    let review = |id: &str| {
        let mut term = open();
        term.wait_until(|s| s.contains(id.rsplit_once('-').unwrap().1))
            .unwrap();
        term.send(Key::Down).unwrap();
        term.send(Key::Enter).unwrap();
        term.wait_until(|s| {
            s.contains("Backup details") && s.contains(&format!("backup {id} verified"))
        })
        .unwrap();
        term.send(Key::Char('r')).unwrap();
        term.wait_until(|s| {
            s.contains("Confirm restore")
                && s.contains(id)
                && s.contains("Data created after the backup will be lost")
                && s.contains("[ ] B: Continue if the protection backup fails")
                && s.contains("confirm network access")
        })
        .unwrap();
        term
    };
    let reject = |mut term: termlens::Terminal, id: &str, digest: &str, reason: &str| {
        // Take the baseline after the other terminal has finished its own work.
        let before = h.operation_records();
        let state = std::fs::read(h.state_path()).unwrap();
        let current = std::fs::read_link(h.install_root.join("current")).unwrap();
        let pid = h.running_pid();
        let transactions = transaction_count(&h.territory);
        let files = backups();
        term.send(Key::Enter).unwrap();
        term.wait_until(|s| s.contains("Restore failed") && s.contains(reason))
            .unwrap();
        term.send(Key::Ctrl('c')).unwrap();
        assert_eq!(term.wait_exit().unwrap().code(), Some(1));
        let after = h.operation_records();
        assert_eq!(after.len(), before.len() + 1);
        let failed = after
            .iter()
            .find(|r| !before.iter().any(|old| old["id"] == r["id"]))
            .unwrap();
        assert_eq!(failed["kind"], "restore");
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["restore"]["backup_id"], id);
        assert_eq!(failed["restore"]["backup_sha256"], digest);
        assert!(failed["message"].as_str().unwrap().contains(reason));
        assert!(failed["transaction_id"].is_null());
        assert_eq!(transaction_count(&h.territory), transactions);
        assert_eq!(backups(), files);
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(
            std::fs::read_link(h.install_root.join("current")).unwrap(),
            current
        );
        assert_eq!(std::fs::read(&cache).unwrap(), b"live");
        assert_eq!(h.running_pid(), pid);
        failed["restore"]["state_identity"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // Keep a valid copy to simulate putting the wrong file back later.
    let mut other = open();
    other
        .wait_until(|s| s.contains("No backups found"))
        .unwrap();
    let first = create(&mut other, "earlier");
    let first_id = first.file_stem().unwrap().to_str().unwrap();
    let saved = h.host.join("earlier.lkb");
    std::fs::copy(&first, &saved).unwrap();
    let first_sha = sha256(&std::fs::read(&saved).unwrap()).0;
    let stale = review(first_id);
    other.send(Key::Down).unwrap();
    other.send(Key::Char('d')).unwrap();
    other
        .wait_until(|s| s.contains("Confirm delete") && s.contains(first_id))
        .unwrap();
    other.send(Key::Enter).unwrap();
    other
        .wait_until(|s| {
            s.contains(&format!("backup {first_id} deleted")) && s.contains("No backups found")
        })
        .unwrap();
    assert!(backups().is_empty());

    // The only row now belongs to another backup. The open confirmation
    // must still reference the deleted ID, even after the catalog changes.
    let target = create(&mut other, "selected");
    other.send(Key::Ctrl('c')).unwrap();
    assert!(other.wait_exit().unwrap().success());
    let id = target.file_stem().unwrap().to_str().unwrap();
    let digest = sha256(&std::fs::read(&target).unwrap()).0;
    assert_ne!(id, first_id);
    assert_ne!(digest, first_sha);
    reject(stale, first_id, &first_sha, "os error 2");
    assert_eq!(sha256(&std::fs::read(&target).unwrap()).0, digest);

    let stale = review(id);
    let original = h.host.join("selected.lkb");
    std::fs::rename(&target, &original).unwrap();
    std::fs::copy(&saved, &target).unwrap();
    reject(
        stale,
        id,
        &digest,
        "backup changed since restore confirmation",
    );
    assert_eq!(sha256(&std::fs::read(&target).unwrap()).0, first_sha);
    std::fs::rename(&original, &target).unwrap();

    // A same-version repair commits a new installation identity, even though
    // the reviewed backup, the current symlink and the running PID still match.
    let stale = review(id);
    let old_state = std::fs::read(h.state_path()).unwrap();
    assert_success(
        &h.command()
            .args(["repair", "static", "--repository", &h.repository.base_url])
            .arg("--test-runtime")
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    let repaired = std::fs::read(h.state_path()).unwrap();
    assert_ne!(repaired, old_state);
    let old_identity = reject(
        stale,
        id,
        &digest,
        "installation state changed since restore confirmation",
    );

    // Review afresh and follow the actual restore transaction through the
    // separate network decision, including its automatic protection backup.
    let requests = h.repository.request_paths();
    let mut retry = review(id);
    retry.send(Key::Enter).unwrap();
    retry
        .wait_until_for(
            |s| s.contains("Restore awaiting network confirmation"),
            OPERATION_COMPLETION_TIMEOUT,
        )
        .unwrap();
    let pending = h
        .operation_records()
        .into_iter()
        .find(|r| r["kind"] == "restore" && r["status"] == "awaiting_confirmation")
        .unwrap();
    assert_ne!(pending["restore"]["state_identity"], old_identity);
    assert_eq!(pending["restore"]["allow_no_backup"], false);
    let tx_id = pending["transaction_id"].as_str().unwrap();
    let tx_path = h.transactions_dir().join(format!("{tx_id}.json"));
    let transaction = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&tx_path).unwrap()).unwrap()
    };
    let tx = transaction();
    assert_eq!(tx["phase"], "awaiting_network_confirmation");
    assert_eq!(tx["restore_backup"]["backup_id"], id);
    assert_eq!(tx["restore_backup"]["sha256"], digest);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), repaired);
    assert_eq!(std::fs::read(&cache).unwrap(), b"selected");
    retry.send(Key::Enter).unwrap();
    retry
        .wait_until(|s| s.contains("Confirm network access and commit this operation?"))
        .unwrap();
    retry.send(Key::Enter).unwrap();
    assert!(retry.wait_exit().unwrap().success());
    h.wait_for_status(&pending, "succeeded", OPERATION_COMPLETION_TIMEOUT);
    assert_eq!(transaction()["phase"], "committed");
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["last_transaction_id"], tx_id);
    assert_eq!(installed["active_version"], VERSION);
    assert_eq!(std::fs::read(&cache).unwrap(), b"selected");
    h.running_pid();
    let protection = tx["backup"]["backup_id"].as_str().unwrap();
    assert_ne!(protection, id);
    assert_eq!(backups().len(), 2);
    assert_success(
        &h.command()
            .args(["backup", "verify", "--backup", protection])
            .output()
            .unwrap(),
    );
    assert_eq!(h.repository.request_paths(), requests);
}

#[cfg(target_os = "linux")]
#[test]
fn console_redeploy_from_retained_backup_after_uninstall() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("tui-redeploy-backup", "healthy", 30_000);
    h.seed_host_services();
    assert_success(&h.run_takeover());
    let runtime = h.daemon_runtime();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&runtime).unwrap()).unwrap();
    config["network_confirm_timeout_ms"] = 120_000.into();
    write_json(&runtime, &config);
    let _daemon = h.spawn_daemon(&runtime);
    assert_success(
        &h.command()
            .args(["network", "confirm", "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    assert!(h.state_path().exists());

    // Full uninstall removes state and installation files while retaining the backup.
    assert_success(
        &h.command()
            .args(["uninstall", "--yes", "--non-interactive", "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    assert!(!h.state_path().exists());

    let list_out = h
        .command()
        .env("LKIT_LANG", "en")
        .args(["backup", "list"])
        .output()
        .unwrap();
    assert_success(&list_out);
    let list = String::from_utf8(list_out.stdout).unwrap();
    let backup_id = list.split_whitespace().next().unwrap().to_string();
    let short_id = backup_id.rsplit_once('-').unwrap().1.to_string();
    let requests = h.repository.request_paths();

    let mut term = termlens::Terminal::builder()
        .size(120, 32)
        .env_clear()
        .env(
            lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
            &h.world.systemctl_config,
        )
        .env("LKIT_TERRITORY", &h.territory)
        .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
        .env("LKIT_INSTALL_DIR", &h.install_root)
        .env("LKIT_TEST_CONSOLE_RUNTIME", &runtime)
        .env("LKIT_LANG", "en")
        .timeout(Duration::from_secs(30))
        .spawn(LKIT)
        .unwrap();
    term.wait_until(|s| s.contains("Navigation") && s.contains("Live"))
        .unwrap();
    // Uninstalled menu order: Overview -> Install -> Backup.
    term.send(Key::Down).unwrap();
    term.send(Key::Down).unwrap();
    term.send(Key::Enter).unwrap();
    term.wait_until(|s| {
        s.contains("Landscape is not installed")
            && s.contains(&short_id)
            && !s.contains("Create backup")
    })
    .unwrap();

    // Export the retained backup from the uninstalled TUI.
    let exported = h.host.join("tui-post-uninstall.lkb");
    term.send(Key::Char('e')).unwrap();
    term.wait_until(|s| s.contains("Export backup") && s.contains(&backup_id))
        .unwrap();
    for c in exported.to_str().unwrap().chars() {
        term.send(Key::Char(c)).unwrap();
    }
    term.send(Key::Enter).unwrap();
    term.wait_until(|s| s.contains("exported backup") && s.contains(&backup_id))
        .unwrap();
    assert_eq!(
        std::fs::read(&exported).unwrap(),
        std::fs::read(h.backups_dir().join(format!("{backup_id}.lkb"))).unwrap()
    );

    // A manually copied data directory must survive an attempted redeploy.
    let data = h.install_root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("manual-copy"), b"keep me").unwrap();
    let before = h.operation_records();
    term.send(Key::Enter).unwrap();
    term.wait_until(|s| {
        s.contains("Backup details")
            && s.contains(&backup_id)
            && s.contains("cannot restore here")
            && s.contains("data already exists")
    })
    .unwrap();
    term.send(Key::Char('r')).unwrap();
    term.wait_until(|s| s.contains("Confirm redeploy") && s.contains(&backup_id))
        .unwrap();
    term.send(Key::Enter).unwrap();
    term.wait_until(|s| {
        !s.contains("Confirm redeploy")
            && s.contains("Backup details")
            && s.contains("cannot restore here")
            && s.contains("data already exists")
    })
    .unwrap();
    let assert_not_submitted = || {
        assert_eq!(h.operation_records(), before);
        assert!(!h.state_path().exists());
        assert_eq!(
            std::fs::symlink_metadata(h.install_root.join("current"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    };
    assert_not_submitted();
    assert_eq!(std::fs::read(data.join("manual-copy")).unwrap(), b"keep me");
    let saved = h.host.join("saved-data");
    std::fs::rename(&data, &saved).unwrap();
    term.send(Key::Char('v')).unwrap();
    term.wait_until(|s| s.contains(&format!("backup {backup_id} verified")))
        .unwrap();
    let review_redeploy = |term: &mut termlens::Terminal| {
        term.send(Key::Char('r')).unwrap();
        term.wait_until(|s| {
            s.contains("Confirm redeploy")
                && s.contains(&backup_id)
                && s.contains("52:54:00:12:34:01")
                && s.contains("52:54:00:12:34:02")
                && s.contains("Landscape applies")
        })
        .unwrap();
    };
    // Back out after reviewing the network changes. Esc must leave the same
    // backup open without submitting a bootstrap or starting installation.
    review_redeploy(&mut term);
    term.send(Key::Esc).unwrap();
    term.wait_until(|s| {
        !s.contains("Confirm redeploy") && s.contains("Backup details") && s.contains(&backup_id)
    })
    .unwrap();
    assert_not_submitted();

    review_redeploy(&mut term);
    term.send(Key::Enter).unwrap();

    // Fullscreen restore screen runs bootstrap and waits for network confirmation.
    term.wait_until(|s| s.contains("Restore awaiting network confirmation"))
        .unwrap();
    term.send(Key::Enter).unwrap();
    term.wait_until(|s| s.contains("Confirm network access and commit this operation?"))
        .unwrap();
    term.send(Key::Enter).unwrap();
    assert!(term.wait_exit().unwrap().success());
    assert_eq!(
        std::fs::read(saved.join("manual-copy")).unwrap(),
        b"keep me"
    );

    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["active_version"], VERSION);
    assert_eq!(
        installed["canonical_install_root"],
        h.install_root.display().to_string()
    );
    assert_eq!(h.repository.request_paths(), requests);
}

/// One CLI stages a trial, then a new terminal decides the exact transaction.
#[test]
fn daemon_trial_handoff_confirms_and_rolls_back_by_transaction() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("trial-handoff", "healthy", 30_000);
    assert_success(&h.run());
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let open = || {
        termlens::Terminal::builder()
            .size(120, 32)
            .env_clear()
            .env(
                lkit_test_fixture::SYSTEMCTL_CONFIG_ENV,
                &h.world.systemctl_config,
            )
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_INSTALL_DIR", &h.install_root)
            .env("LKIT_TEST_CONSOLE_RUNTIME", &runtime)
            .env("LKIT_LANG", "en")
            .timeout(Duration::from_secs(45))
            .spawn(LKIT)
            .unwrap()
    };
    let cli = |args: &[&str]| {
        let out = h
            .command()
            .env("LKIT_LANG", "en")
            .args(args)
            .output()
            .unwrap();
        assert_success(&out);
        String::from_utf8(out.stdout).unwrap()
    };
    let live = h.install_root.join("current");
    let package = h.host.join("candidate.lkp");
    let binary = h.host.join("candidate");
    let mut bytes = std::fs::read(live.join("landscape-webserver")).unwrap();
    bytes.extend_from_slice(b"trial build");
    std::fs::write(&binary, bytes).unwrap();
    let package = package.to_str().unwrap();
    cli(&[
        "package",
        "create",
        "--binary",
        binary.to_str().unwrap(),
        "--static",
        live.join("static.zip").to_str().unwrap(),
        "--version",
        VERSION,
        "-o",
        package,
    ]);
    let original = std::fs::read(h.state_path()).unwrap();
    for decision in ["rollback", "confirm"] {
        cli(&[
            "custom",
            package,
            "--trial",
            "5m",
            "--allow-same-version",
            "--no-probe",
            "--yes",
        ]);
        // A cold subscription can see rollback before verification completes.
        let mut term = open();
        term.wait_until(|s| s.contains("Keep trial build")).unwrap();
        let state: serde_json::Value = serde_json::from_str(&cli(&["status", "--json"])).unwrap();
        let pending = &state["pending_confirmation"];
        let id = pending["transaction_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{state}"));
        assert_eq!(pending["kind"], "trial");
        assert_eq!(
            pending["available_actions"],
            serde_json::json!(["confirm", "rollback"])
        );
        let before = h.operation_records();
        assert_invalid_transaction_ids(&h, "custom", decision, id);
        let stale = h
            .command()
            .env("LKIT_LANG", "en")
            .args([
                "custom",
                decision,
                "--transaction",
                "01988520-c202-77ba-bbde-e90de59c6541",
            ])
            .output()
            .unwrap();
        assert_eq!(stale.status.code(), Some(2), "{stale:?}");
        assert!(
            String::from_utf8_lossy(&stale.stderr)
                .contains("The transaction changed or is no longer awaiting confirmation"),
            "{stale:?}"
        );
        assert_eq!(h.operation_records(), before);
        let after: serde_json::Value = serde_json::from_str(&cli(&["status", "--json"])).unwrap();
        assert_eq!(&after["pending_confirmation"], pending);
        assert!(
            !h.command()
                .arg("reconcile")
                .output()
                .unwrap()
                .status
                .success()
        );
        let rollback_only = || {
            let state: serde_json::Value =
                serde_json::from_str(&cli(&["status", "--json"])).unwrap();
            let pending = &state["pending_confirmation"];
            assert_eq!(pending["transaction_id"], id);
            assert_eq!(
                pending["available_actions"],
                serde_json::json!(["rollback"])
            );
            let report = cli(&["status"]);
            assert!(report.contains(&format!("lkit custom rollback --transaction {id}")));
            assert!(!report.contains("lkit custom confirm"), "{report}");
        };
        term.send(Key::F(4)).unwrap();
        term.wait_until(|s| s.contains(id) && s.contains("Keep trial version"))
            .unwrap();
        term.send(Key::Char('c')).unwrap();
        term.wait_until(|s| s.contains("Keep this trial version?"))
            .unwrap();
        if decision == "rollback" {
            // Drift while a confirmation prompt is open, without any queue event.
            let page = live.join("static/index.html");
            let saved = std::fs::read(&page).unwrap();
            std::fs::write(&page, "changed").unwrap();
            term.wait_until(|s| {
                s.contains("Target changed")
                    && s.contains("R Roll back")
                    && !s.contains("Keep this trial")
                    && !s.contains("Keep trial version")
            })
            .unwrap();
            rollback_only();
            term.send(Key::Enter).unwrap();
            term.send(Key::Esc).unwrap();
            term.wait_until(|s| s.contains("Cannot verify trial pages"))
                .unwrap();
            assert!(!term.screen().contains("Keep trial build"));
            // A direct request still has to pass the worker's final inspection.
            let rejected = h
                .command()
                .args(["custom", "confirm", "--transaction", id])
                .output()
                .unwrap();
            assert!(!rejected.status.success());
            assert_eq!(std::fs::read(h.state_path()).unwrap(), original);
            std::fs::write(&page, saved).unwrap();
            term.wait_until(|s| s.contains("Keep trial build")).unwrap();
            // Missing on-disk candidate, but the managed process is still running.
            let executable = live.join("landscape-webserver");
            let saved_binary = live.join("candidate.saved");
            std::fs::rename(&executable, &saved_binary).unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                let state: serde_json::Value =
                    serde_json::from_str(&cli(&["status", "--json"])).unwrap();
                let pending = &state["pending_confirmation"];
                if pending["available_actions"] == serde_json::json!(["rollback"]) {
                    break;
                }
                assert!(std::time::Instant::now() < until, "{state}");
                std::thread::sleep(Duration::from_millis(200));
            }
            assert!(cli(&["service", "status"]).contains("Running"));
            std::fs::rename(&saved_binary, &executable).unwrap();
            term.wait_until(|s| s.contains("Keep trial build")).unwrap();
            assert_success(&systemctl(&h.world, &["stop", "landscape-router.service"]));
            term.wait_until(|s| s.contains("Cannot verify the running trial"))
                .unwrap();
            rollback_only();
            term.send(Key::Esc).unwrap();
            assert!(term.wait_exit().unwrap().success());

            term = open();
            term.wait_until(|s| s.contains("Cannot verify the running trial"))
                .unwrap();
            assert!(!term.screen().contains("Keep trial build"));
            term.send(Key::F(4)).unwrap();
            term.wait_until(|s| s.contains(id) && s.contains("R Roll back"))
                .unwrap();
            assert!(!term.screen().contains("Keep trial version"));
            term.send(Key::Char('c')).unwrap();
            term.send(Key::Char('r')).unwrap();
            term.wait_until(|s| s.contains("Restore the previous version?"))
                .unwrap();
            term.send(Key::Esc).unwrap();
            term.wait_until(|s| s.contains("R Roll back")).unwrap();
            term.send(Key::Esc).unwrap();
            term.wait_until(|s| s.contains("Roll back now")).unwrap();
            term.send(Key::Down).unwrap();
            term.wait_until(|s| s.contains("> Roll back now")).unwrap();
        }
        term.send(Key::Enter).unwrap();
        assert!(
            term.wait_exit().unwrap().success(),
            "{}",
            term.screen().text()
        );
        let records = h.operation_records();
        assert!(
            records.iter().any(|r| r["transaction_id"] == id
                && r["kind"] == format!("trial_{decision}")
                && r["status"] == "succeeded"),
            "{records:?}"
        );
        cli(&["custom", decision, "--transaction", id]);
        assert_eq!(h.operation_records().len(), records.len());
        if decision == "rollback" {
            assert_eq!(std::fs::read(h.state_path()).unwrap(), original);
        } else {
            let state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
            assert_eq!(state["last_transaction_id"], id);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_readiness_recovers_in_the_same_terminal() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("tui-ready", "healthy", 10_000);
    let runtime = h.daemon_runtime();
    let mut daemon = h.spawn_daemon(&runtime);
    let socket = h.run_dir().join("control/daemon.sock");
    let away = socket.with_extension("away");
    std::fs::rename(&socket, &away).unwrap();
    let mut term = termlens::Terminal::builder()
        .size(120, 32)
        .env_clear()
        .env("LKIT_TERRITORY", &h.territory)
        .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
        .env("LC_ALL", "C")
        .timeout(Duration::from_secs(20))
        .spawn(LKIT)
        .unwrap();
    term.wait_until(|s| {
        s.contains("Daemon control socket unavailable") && !s.contains("[ Deploy the lkit daemon ]")
    })
    .unwrap();
    std::fs::rename(&away, &socket).unwrap();
    term.wait_until(|s| s.contains("daemon: running") && s.contains("Live"))
        .unwrap();
    daemon.crash();
    term.wait_until(|s| s.contains("[ Deploy the lkit daemon ]") && !s.contains("daemon: running"))
        .unwrap();
    // SIGKILL leaves the old listener's filesystem node in this fixture.
    std::fs::remove_file(&socket).unwrap();
    // Keep the original TUI running while an incompatible build owns the
    // endpoint. Only the capability probe may be sent to this stand-in.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::time::timeout(TIMEOUT, async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
            }
            assert!(request.starts_with("GET /v1/info "));
            let body = r#"{"protocol_version":2,"capabilities":["events","state","operations"]}"#;
            reader
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        })
        .await
        .expect("TUI did not probe the replacement");
        term.wait_until(|s| {
            s.contains("Incompatible daemon protocol")
                && !s.contains("[ Deploy the lkit daemon ]")
                && !s.contains("daemon: running")
        })
        .unwrap();
    });
    let _replacement = h.spawn_daemon(&runtime);
    term.wait_until(|s| {
        s.contains("daemon: running")
            && s.contains("Live")
            && !s.contains("[ Deploy the lkit daemon ]")
    })
    .unwrap();
    term.send(Key::Ctrl('c')).unwrap();
    assert!(term.wait_exit().unwrap().success());
}

#[cfg(target_os = "linux")]
#[test]
fn auth_reset_password_rejects_invalid_input_and_retries() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    use std::os::unix::fs::PermissionsExt;

    let _guard = E2E_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let h = InstallHarness::new("auth-reset", "healthy", 30_000);
    assert_success(&h.run());
    let data = h.install_root.canonicalize().unwrap().join("data");
    let calls = data.join("fixture-auth.calls");
    std::fs::write(&calls, "").unwrap();
    let expect_calls = |expected: &str| {
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), expected);
        std::fs::write(&calls, "").unwrap();
    };
    let interactive = || {
        termlens::Terminal::builder()
            .size(120, 24)
            .env_clear()
            .env("LKIT_TERRITORY", &h.territory)
            .env("LKIT_GLOBAL_DIR", h.host.join("usr/local"))
            .env("LKIT_LANG", "en")
            .env("LKIT_FIXTURE_AUTH_DATA", &data)
            .args(["auth", "reset-password"])
            .timeout(Duration::from_secs(30))
    };

    // An older backend advertises only --stdin-file. Do not prompt for input.
    let mut legacy = interactive()
        .env("LKIT_FIXTURE_AUTH_LEGACY", "1")
        .spawn(LKIT)
        .unwrap();
    assert_eq!(legacy.wait_exit().unwrap().code(), Some(2));
    assert!(
        legacy
            .screen()
            .contains("This Landscape release does not support auth reset-password --stdin")
    );
    assert!(!legacy.screen().contains("Enter the new password"));
    expect_calls("help\n");

    let non_interactive = |args: &[&str], code, message: Option<&str>| {
        let output = h
            .command()
            .env("LKIT_LANG", "en")
            .env("LKIT_FIXTURE_AUTH_DATA", &data)
            .env_remove("LKIT_FIXTURE_AUTH_LEGACY")
            .args(["--non-interactive", "auth", "reset-password"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("FixtureFile13"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("FixtureFile13"));
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        if let Some(message) = message {
            assert!(stderr.contains(message), "{stderr}");
        }
    };
    non_interactive(&["--user", " fixture-ops"], 1, Some("admin user must not"));
    expect_calls("");
    non_interactive(
        &[],
        2,
        Some("--password-file is required in non-interactive mode"),
    );
    expect_calls("help\n");

    std::fs::write(&h.password, "FixtureFile13\r\n").unwrap();
    let args = [
        "--user",
        "fixture-ops",
        "--password-file",
        h.password.to_str().unwrap(),
    ];
    std::fs::set_permissions(&h.password, std::fs::Permissions::from_mode(0o640)).unwrap();
    non_interactive(&args, 1, Some("must not grant group or other permissions"));
    expect_calls("help\n");
    std::fs::set_permissions(&h.password, std::fs::Permissions::from_mode(0o600)).unwrap();
    non_interactive(&args, 0, None);
    expect_calls("help\nnamed\n");

    // A mismatch ends this invocation. Retry from a fresh prompt without --user.
    for (confirmation, code) in [("FixtureTypo13", 1), ("FixtureTty13", 0)] {
        let mut term = interactive().spawn(LKIT).unwrap();
        term.wait_until(|s| s.contains("Enter the new password:"))
            .unwrap();
        term.send_str("FixtureTty13").unwrap();
        term.send(Key::Enter).unwrap();
        term.wait_until(|s| s.contains("Enter the new password (again):"))
            .unwrap();
        assert!(!term.screen().contains("FixtureTty13"));
        term.send_str(confirmation).unwrap();
        term.send(Key::Enter).unwrap();
        assert_eq!(term.wait_exit().unwrap().code(), Some(code));
        let screen = term.screen();
        assert!(!screen.contains("FixtureTty13"));
        assert!(!screen.contains(confirmation));
        if code == 1 {
            assert!(screen.contains("password confirmation does not match"));
            expect_calls("help\n");
        } else {
            expect_calls("help\ndefault\n");
        }
    }
}
