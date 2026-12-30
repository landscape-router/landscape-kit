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
    if !e2e_enabled() || unsafe { libc::geteuid() } != 0 {
        return;
    }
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
    if !e2e_enabled() || unsafe { libc::geteuid() } != 0 {
        return;
    }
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
    for mut term in [a, b] {
        term.send(Key::Ctrl('c')).unwrap();
        assert!(term.wait_exit().unwrap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_source_preferences() {
    use std::io::Write;
    if !e2e_enabled() || unsafe { libc::geteuid() } != 0 {
        return;
    }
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
    if !e2e_enabled() || unsafe { libc::geteuid() } != 0 {
        return;
    }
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
    cli(&["use", "next-ui", "--yes"]);
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "<h1>Next UI</h1>");
    assert!(cli(&["status"]).contains("source_id=next-ui"));
    cli(&["remove", "first-ui"]);
    cli(&["add", "another", "demo/another", "--tag", "v1"]);
    let saved = std::fs::read(h.config_path()).unwrap();
    let socket = h.run_dir().join("control/daemon.sock");
    std::fs::rename(&socket, socket.with_extension("away")).unwrap();
    let failed = h
        .command()
        .args(["frontend", "select", "official"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(std::fs::read(h.config_path()).unwrap(), saved);
}
