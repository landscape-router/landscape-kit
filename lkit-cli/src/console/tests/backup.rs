use super::super::backup::BackupVerifyState;
use super::super::widgets::*;
use super::super::*;
use super::support::*;
use crate::i18n::Language;
use ratatui::backend::TestBackend;

#[test]
fn backup_menu_lists_backups_and_opens_details() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = backup_ready_app();

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Backup"));
    assert!(content.contains("Create backup"));
    // 列表只显示 ID 的随机后缀,完整 ID 在详情页。
    assert!(content.contains("ab12cd34"));
    // 时间排第一列,大小按人类可读单位渲染,表头在最上方。
    let expected_time = chrono::DateTime::parse_from_rfc3339("2026-08-07T13:15:00Z")
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    assert!(
        content.contains(&expected_time),
        "the list must show the local creation time, got: {content}"
    );
    assert!(content.contains("1.5 MiB"));
    assert!(content.contains("Created") && content.contains("Size") && content.contains("Remark"));
    assert!(content.contains("before upgrade"));

    let mut app = backup_ready_app();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.backup.details, Some(0));

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let details = terminal_content(&terminal);
    assert!(details.contains("Backup details"));
    assert!(details.contains("x86_64"));
    assert!(details.contains("edge"));
    assert!(
        details.contains("1.5 MiB"),
        "details must show the file size"
    );
    assert!(details.contains("R Restore"));

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.backup.details, None);
}

#[test]
fn backup_list_aligns_rows_with_and_without_remark() {
    let _language = LanguageGuard::set(Language::En);
    // 备注为空的行只是最后一列留空,时间/大小/ID/版本列必须与有备注的行逐列对齐。
    let mut without_remark = sample_backup_entry();
    let metadata = without_remark.metadata.as_mut().unwrap();
    metadata.remark = String::new();
    metadata.backup_id = "20260807-120000-deadbeef".into();
    metadata.created_at = chrono::DateTime::parse_from_rfc3339("2026-08-07T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    without_remark.path =
        std::path::PathBuf::from("/opt/landscape/backups/20260807-120000-deadbeef.lkb");
    without_remark.size = Some(2_097_152);

    let mut app = ConsoleApp::new();
    app.menu_index = 2;
    app.focus = Focus::Panel;
    app.snapshot = installed_snapshot();
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry(), without_remark]);

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);

    let remarked = content
        .lines()
        .find(|line| line.contains("before upgrade"))
        .expect("the remarked row must render");
    let plain = content
        .lines()
        .find(|line| line.contains("deadbeef"))
        .expect("the unremarked row must render");
    let header = content
        .lines()
        .find(|line| line.contains("Created") && line.contains("Remark"))
        .expect("the backup table header must render");
    // 按字符位置比较各列起点:时间/大小/ID/版本列在两行中必须对齐,
    // 备注为空的行只是该列留空。
    let char_column = |line: &str, needle: &str| {
        line.find(needle)
            .map(|byte| line[..byte].chars().count())
            .unwrap_or(usize::MAX)
    };
    for (cell, header_label) in [
        ("2026-08-07", "Created"),
        ("MiB", "Size"),
        ("1.2.3", "Landscape"),
    ] {
        assert_eq!(
            char_column(remarked, cell),
            char_column(plain, cell),
            "the {cell} column must align between rows with and without a remark"
        );
        assert!(
            char_column(header, header_label) <= char_column(remarked, cell),
            "the {header_label} header must sit at or before its column"
        );
    }
}

#[test]
fn backup_menu_without_installation_lists_retained_backups_and_forbids_create_or_delete() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.menu_index = 2;
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    app.backup.state = BackupListState::Complete(backup_rows());

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Landscape is not installed"));
    assert!(content.contains("Retained backups") && content.contains("redeployed"));
    assert!(!content.contains("Create backup"));
    assert!(content.contains("ab12cd34"));
    assert!(content.contains("R Redeploy"));
    assert!(!content.contains("D Delete"));

    // Create and Delete are disabled without an installation.
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(!app.backup.delete_confirming);
    assert!(app.backup.delete_target.is_none());

    // Enter on index 0 opens the first backup's details instead of a create dialog.
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.backup.editing);
    assert_eq!(app.backup.details, Some(0));
    assert!(matches!(app.backup.verify, BackupVerifyState::Running(_)));
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(!app.backup.delete_confirming);

    // Export works from details without an installation.
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(app.backup.export.is_some());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.backup.export.is_none());
}

#[test]
fn backup_menu_with_unavailable_state_stays_gated() {
    let _language = LanguageGuard::set(Language::En);
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    let mut app = ConsoleApp::new();
    app.menu_index = 2;
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::Unavailable("corrupted install-state.json".into());
    app.backup.state = BackupListState::Complete(backup_rows());

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("corrupted install-state.json"));
    assert!(!content.contains("ab12cd34"));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.details.is_none());
    assert!(app.backup.export.is_none());
    assert!(!app.backup.restore_confirming);
}

#[test]
fn uninstalled_backup_redeploy_verifies_shows_network_plan_and_builds_bootstrap_command() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.menu_index = 2;
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry()]);
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();

    // Pressing R on an unverified retained backup opens confirmation and starts verification.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);
    assert!(matches!(app.backup.verify, BackupVerifyState::Running(_)));
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none(),
        "Enter must wait until verification finishes and the network plan is shown"
    );

    // B toggle does not apply to uninstalled redeploy.
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(!app.backup.allow_no_backup);

    mock.verify_sender()
        .send(Ok(crate::console::backup::sample_verified_bootstrap()))
        .unwrap();
    app.backup.poll(&mut app.notice, false);

    for (width, height) in [(100, 28), (72, 18)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        let content = terminal_content(&terminal);
        assert!(content.contains("Confirm redeploy"), "{content}");
        assert!(content.contains("/opt/landscape"), "{content}");
        assert!(
            content.contains("eth0") && content.contains("02:01:02:03:04:05"),
            "{content}"
        );
        assert!(content.contains("Landscape applies"), "{content}");
        assert!(content.contains("lkit network confirm"), "{content}");
        assert!(!content.contains("protection backup"), "{content}");
    }

    let action = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    let ConsoleAction::Command {
        command: Commands::Restore(restore),
    } = action
    else {
        panic!("expected bootstrap restore command");
    };
    assert_eq!(restore.backup.as_deref(), Some("20260807-131500-ab12cd34"));
    assert_eq!(
        restore.install_dir.as_deref(),
        Some(std::path::Path::new("/opt/landscape"))
    );
    assert!(restore.accept_network_config);
    assert!(restore.yes);
    assert!(restore.console_confirmed);
    assert!(!restore.allow_no_backup);
    match restore.confirmed.unwrap() {
        crate::commands::restore::ConfirmedRestore::Bootstrap { root, request } => {
            assert_eq!(root, "/opt/landscape");
            assert_eq!(request.version, "1.2.3");
            assert_eq!(request.sha256, "b".repeat(64));
        }
        other => panic!("expected Bootstrap confirmation, got {other:?}"),
    }
}

#[test]
fn redeploy_confirmation_rejects_state_flip_between_verify_and_enter() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.menu_index = 2;
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry()]);
    app.backup.verify =
        BackupVerifyState::Complete(Ok(crate::console::backup::sample_verified_backup()));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
    assert!(!app.backup.restore_confirming);
    assert!(matches!(app.backup.verify, BackupVerifyState::Idle));
    assert!(app.notice.contains("Installation state changed"));
}

#[test]
fn backup_create_runs_in_console_with_progress_dialog() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.backup.ops = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.backup.editing);

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("Create backup"),
        "the backup create dialog must be visible while editing"
    );
    assert!(content.contains("Remark: _"));

    for character in "my-backup".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
    assert_eq!(app.backup.remark, "my-backup");

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.backup.editing);
    assert_eq!(app.backup.remark, "");
    assert!(
        app.backup.create.is_some(),
        "Enter must start the in-console backup create worker"
    );

    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("Creating backup"),
        "the progress dialog must be visible while the backup is created"
    );
    assert!(
        content.contains("Exporting configuration"),
        "the progress dialog must show the export stage"
    );
}

#[test]
fn backup_restore_flow_builds_restore_command() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.backup.selected, 1);
    // 恢复 Enter 前必须校验通过:注入校验结果。
    app.backup.verify =
        BackupVerifyState::Complete(Ok(crate::console::backup::sample_verified_backup()));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm restore"));
    assert!(content.contains("version 1.2.3"));
    assert!(content.contains("Ctrl+C Exit  Enter Restore  Esc Cancel"));
    assert!(
        content.contains("SQLite data file"),
        "the restore confirmation must warn about the minimal scope"
    );

    let action = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    let ConsoleAction::Command { command } = action else {
        panic!("expected restore command");
    };
    let Commands::Restore(restore) = command else {
        panic!("expected restore request");
    };
    assert_eq!(restore.backup.as_deref(), Some("20260807-131500-ab12cd34"));
    assert!(restore.yes);
    assert!(!restore.allow_no_backup);
    assert!(
        restore.console_confirmed,
        "the console must mark the restore as confirmed so no TTY prompt appears"
    );
    let crate::commands::restore::ConfirmedRestore::Installed(context) = restore.confirmed.unwrap()
    else {
        panic!("expected installed restore confirmation");
    };
    assert_eq!(context.request.backup_sha256, "b".repeat(64));
    assert_eq!(context.request.state_identity, "a".repeat(64));
    assert!(!context.request.allow_no_backup);
}

#[test]
fn restore_without_protection_requires_an_explicit_non_sticky_opt_in() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.backup.verify =
        BackupVerifyState::Complete(Ok(crate::console::backup::sample_verified_backup()));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(!app.backup.allow_no_backup);
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(app.backup.allow_no_backup);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(
        !app.backup.allow_no_backup,
        "a new confirmation must start protected"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("[x] B:"));
    assert!(content.contains("protection backup fails"));
    assert!(content.contains("reconnect and confirm"));
    let Some(ConsoleAction::Command {
        command: Commands::Restore(restore),
    }) = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    else {
        panic!("expected explicitly confirmed restore");
    };
    assert!(restore.allow_no_backup);
    let crate::commands::restore::ConfirmedRestore::Installed(context) = restore.confirmed.unwrap()
    else {
        panic!("expected installed restore confirmation");
    };
    assert!(context.request.allow_no_backup);
}

#[test]
fn valid_foreign_architecture_backup_is_not_reported_as_corrupt() {
    let _language = LanguageGuard::set(Language::En);
    let dir = std::env::temp_dir().join(format!("lkit-console-foreign-{}", uuid::Uuid::now_v7()));
    let _territory = crate::deployment::layout::test_territory(&dir);
    let install = dir.join("install");
    std::fs::create_dir_all(install.join("static")).unwrap();
    std::fs::create_dir_all(install.join("geo_tmp")).unwrap();
    std::fs::create_dir_all(install.join("releases/1.2.3")).unwrap();
    std::os::unix::fs::symlink("releases/1.2.3", install.join("current")).unwrap();
    std::fs::write(
        install.join("webserver"),
        crate::package::tests::foreign_elf(),
    )
    .unwrap();
    std::fs::write(install.join("static/index.html"), b"fixture frontend").unwrap();
    let state: crate::deployment::state::InstallState = serde_json::from_value(serde_json::json!({
        "schema_version": 1, "layout_version": 2,
        "install_root": install, "canonical_install_root": install,
        "active_version": "1.2.3",
        "assets": {
            "webserver": {"architecture": "x86_64", "sha256": "a".repeat(64), "size": 1},
            "static_archive": {"sha256": "b".repeat(64), "size": 1}
        },
        "initialization": {"status": "complete", "lock_present": true, "initialized_at": chrono::Utc::now()},
        "service": {"manager": "systemd", "registered": true, "enabled": true, "verified": true,
            "definition_path": "service/landscape-router.service", "definition_sha256": "c".repeat(64)},
        "last_transaction_id": null, "committed_at": chrono::Utc::now()
    })).unwrap();
    crate::deployment::state::write_state(
        &crate::deployment::root::InstallRoot {
            install_root: install.clone(),
            canonical: install.clone(),
        },
        &state,
    )
    .unwrap();
    let foreign_arch = if std::env::consts::ARCH != "x86_64" {
        "x86_64"
    } else {
        "aarch64"
    };
    let reference = crate::backup::lkb::create_backup(
        &dir.join("backups"),
        &semver::Version::new(1, 2, 3),
        foreign_arch,
        &install.join("webserver"),
        "version = \"1.2.3\"\n",
        &install.join("static"),
        &install.join("geo_tmp"),
        "foreign architecture",
        false,
        None,
    )
    .unwrap();
    let verified = crate::console::backup::VerifiedBackup::from(
        crate::commands::backup::inspect::review_managed(&reference.backup_id).unwrap(),
    );
    assert!(
        verified
            .confirmation
            .as_ref()
            .unwrap_err()
            .contains("architecture")
    );
    let mut app = backup_ready_app();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.backup.verify = BackupVerifyState::Complete(Ok(verified));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
    assert!(!app.backup.corrupt_dialog);
    assert!(!app.backup.restore_confirming);
    assert!(
        matches!(&app.notice, Notice::Error(message) if message.contains("integrity verified") && message.contains("architecture"))
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restore_confirmation_wraps_the_minimal_scope_note_on_narrow_terminals() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);

    let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("will be lost"),
        "the minimal scope note must wrap inside the restore dialog instead of truncating"
    );
}

#[test]
fn backup_delete_waits_for_daemon_and_does_not_resubmit_on_enter() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();
    app.backup.state =
        BackupListState::Complete(vec![sample_backup_entry(), sample_backup_entry()]);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(app.backup.delete_confirming);
    assert_eq!(
        app.backup.delete_target.as_deref(),
        Some("20260807-131500-ab12cd34")
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(content.contains("Confirm delete"));
    assert!(content.contains("Confirm delete"));
    assert!(content.contains("version 1.2.3"));
    assert!(content.contains("Ctrl+C Exit  Enter Delete  Esc Cancel"));

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.backup.delete_confirming);
    assert!(app.backup.delete_target.is_none());
    assert!(app.backup.deleting.is_some());
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.backup.state, BackupListState::Complete(_)));
    mock.finish_delete("20260807-131500-ab12cd34");
    app.backup.poll(&mut app.notice, true);
    assert!(app.notice.contains("deleted"));
    assert!(matches!(app.backup.state, BackupListState::NotRun));
}

#[test]
fn backup_delete_esc_cancels_confirmation() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry()]);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(app.backup.delete_confirming);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.backup.delete_confirming);
    assert!(app.backup.delete_target.is_none());
    assert_eq!(app.exit_state, ExitState::Idle);
}

#[test]
fn opening_details_starts_automatic_verify() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.backup.details, Some(0));
    assert!(
        matches!(app.backup.verify, BackupVerifyState::Running(_)),
        "entering details must start the full verification automatically"
    );

    mock.verify_sender()
        .send(Err("daemon unavailable".into()))
        .unwrap();
    app.backup.poll(&mut app.notice, true);
    assert!(
        matches!(app.backup.verify, BackupVerifyState::Complete(Err(_))),
        "a failed daemon request cannot authorize a restore"
    );
}

#[test]
fn restore_enter_verifies_before_submitting() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);

    // 未校验(Idle)时 Enter 先启动校验,不提交。
    let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(action.is_none());
    assert!(app.backup.restore_confirming);
    assert!(matches!(app.backup.verify, BackupVerifyState::Running(_)));

    // 校验失败后再次 Enter:弹损坏框,不提交。
    mock.verify_sender()
        .send(Err("daemon unavailable".into()))
        .unwrap();
    app.backup.poll(&mut app.notice, true);
    let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(action.is_none());
    assert!(!app.backup.restore_confirming);
    assert!(
        app.backup.corrupt_dialog,
        "corrupt backups must show the dialog"
    );
}

#[test]
fn restore_enter_rejects_when_verify_failed_and_dialog_closes() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.backup.verify = BackupVerifyState::Complete(Err("backup is corrupt".into()));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(
        !app.backup.restore_confirming,
        "corrupt backups must not open the restore layer"
    );
    assert!(app.backup.corrupt_dialog);

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let content = terminal_content(&terminal);
    assert!(
        content.contains("Verification failed"),
        "the corrupt dialog must render"
    );

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        !app.backup.corrupt_dialog,
        "Enter must close the corrupt dialog"
    );
    // 弹框关闭后 Esc 回到面板级语义:返回主菜单选择,不再进入退出等待态。
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Navigation);
    assert_eq!(app.exit_state, ExitState::Idle);
}

#[test]
fn backup_esc_cancels_restore_confirmation_and_details() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.backup.restore_confirming);
    assert_eq!(app.exit_state, ExitState::Idle);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.backup.details, Some(0));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.backup.details, None);
    assert_eq!(app.exit_state, ExitState::Idle);
}

#[test]
fn exit_confirmation_takes_precedence_over_backup_panel_keys() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

    // 面板内第一次 Esc 返回导航层,导航层连续两次 Esc 才进入退出确认。
    app.handle_key(escape);
    assert_eq!(app.focus, Focus::Navigation);
    app.handle_key(escape);
    app.handle_key(escape);
    assert_eq!(app.exit_state, ExitState::Confirming);

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.backup.selected, 0,
        "panel keys must not leak into the backup list"
    );
    assert_eq!(app.exit_state, ExitState::Confirming);

    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(ConsoleAction::Quit)
    ));
    assert_eq!(app.backup.details, None);

    app.handle_key(escape);
    assert_eq!(app.exit_state, ExitState::Idle);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Panel);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.backup.details, Some(0));
}

#[test]
fn restore_confirmation_rejects_verification_for_another_selected_backup() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let mut verified = crate::console::backup::sample_verified_backup();
    let crate::commands::restore::ConfirmedRestore::Installed(confirmation) =
        verified.confirmation.as_mut().unwrap()
    else {
        panic!("expected installed confirmation");
    };
    confirmation.request.target_version = "9.0.0".into();
    app.backup.verify = BackupVerifyState::Complete(Ok(verified));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(app.backup.restore_confirming);
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
    assert!(!app.backup.restore_confirming);
    assert!(matches!(app.backup.verify, BackupVerifyState::Idle));
}

#[test]
fn another_terminals_backup_refresh_waits_for_the_open_draft() {
    let work = crate::package::Work::new().unwrap();
    let _guard = crate::deployment::layout::test_territory(&work.0);
    let mut app = backup_ready_app();
    app.backup.stale = true;
    app.backup.editing = true;
    app.backup.remark = "not finished".into();
    app.backup.poll(&mut app.notice, true);
    assert_eq!(app.backup.remark, "not finished");
    assert!(matches!(app.backup.state, BackupListState::Complete(_)));
    app.backup.editing = false;
    app.backup.poll(&mut app.notice, true);
    assert!(matches!(app.backup.state, BackupListState::NotRun));
}

#[test]
fn export_pins_the_id_preserves_failed_path_and_retries_without_mutation() {
    use super::super::backup::{ExportOutcome, MockBackupOps};
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(MockBackupOps::manual());
    app.backup.ops = mock.clone();
    app.backup.state = BackupListState::Complete(backup_rows());
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    for invalid in [0, 3] {
        app.backup.selected = invalid;
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.backup.export.is_none());
        assert!(app.notice.contains("Select a valid backup"));
    }

    app.backup.selected = 2;
    app.handle_key(key(KeyCode::Char('E')));
    app.handle_key(key(KeyCode::Enter));
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let screen = terminal_content(&terminal);
    assert!(screen.contains("Export backup") && screen.contains("single-line"));
    assert!(screen.contains("20260901-090000-feedface"));
    app.handle_paste("bad\npath");
    app.handle_key(key(KeyCode::Char('l')));
    app.handle_paste("ocal backup.lkb\r\n");
    app.backup.stale = true;
    app.backup.poll(&mut app.notice, true);
    assert!(matches!(app.backup.state, BackupListState::Complete(_)));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('d')));
    app.handle_key(key(KeyCode::Down));
    app.handle_paste("ignored");
    assert!(!app.backup.delete_confirming);
    assert_eq!(app.backup.selected, 2);
    let (id, path, _stop, tx) = mock.export_request();
    assert_eq!(id, "20260901-090000-feedface");
    assert_eq!(path, std::path::Path::new("local backup.lkb"));
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    assert!(terminal_content(&terminal).contains("Downloading and checking"));
    tx.send(Err("already exists".into())).unwrap();
    app.backup.poll(&mut app.notice, true);
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let screen = terminal_content(&terminal);
    assert!(screen.contains("already exists") && screen.contains("local backup.lkb_"));

    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.handle_paste("./副本.lkb");
    app.handle_key(key(KeyCode::Enter));
    let (retry_id, retry_path, _stop, tx) = mock.export_request();
    assert_eq!(id, retry_id);
    assert_eq!(retry_path, std::path::Path::new("./副本.lkb"));
    tx.send(Ok(ExportOutcome::Saved)).unwrap();
    app.backup.poll(&mut app.notice, true);
    assert!(app.backup.export.is_none());
    assert!(app.notice.contains(&id) && app.notice.contains("副本.lkb"));
    assert!(app.backup.last_mutation.is_none());
    app.backup.poll(&mut app.notice, true);
    assert!(matches!(app.backup.state, BackupListState::NotRun));
}

#[test]
fn export_from_details_cancels_only_the_copy_and_keeps_the_selection() {
    use super::super::backup::{ExportOutcome, MockBackupOps};
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(MockBackupOps::manual());
    app.backup.ops = mock.clone();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.backup.selected = 1;
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('e')));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.backup.export.is_none());
    assert_eq!(app.backup.details, Some(0));
    app.handle_key(key(KeyCode::Char('e')));
    app.handle_paste(&format!("{}测试.lkb", "长目录/".repeat(32)));
    let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let screen = terminal_content(&terminal);
    assert!(screen.contains("测试.lkb_"), "{screen}");
    app.handle_key(key(KeyCode::Enter));
    let (id, _, mut stop, done) = mock.export_request();
    assert_eq!(id, "20260807-131500-ab12cd34");
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(stop.try_recv(), Ok(()));
    done.send(Ok(ExportOutcome::Cancelled)).unwrap();
    app.backup.poll(&mut app.notice, true);
    assert!(app.notice.contains("cancelled"));
    assert!(app.backup.export.is_none());
    assert_eq!(app.backup.details, Some(0));
    assert!(matches!(app.backup.verify, BackupVerifyState::Running(_)));
}

#[test]
fn quitting_the_tui_signals_a_running_export_to_stop() {
    let mut app = backup_ready_app();
    let mock = std::sync::Arc::new(super::super::backup::MockBackupOps::manual());
    app.backup.ops = mock.clone();
    app.backup.selected = 1;
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    app.handle_paste("copy.lkb");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let (_, _, mut stop, done) = mock.export_request();
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(ConsoleAction::Quit)
    ));
    drop(done);
    drop(app);
    assert_eq!(stop.try_recv(), Ok(()));
}

#[test]
fn switching_backup_rows_clears_stale_verify_state() {
    let _language = LanguageGuard::set(Language::En);
    let mut second = sample_backup_entry();
    second.path = PathBuf::from("/root/.lkit/backups/20260808-100000-ef56ab78.lkb");
    second.metadata.as_mut().unwrap().backup_id = "20260808-100000-ef56ab78".into();

    let mut app = backup_ready_app();
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry(), second]);
    app.backup.selected = 1;
    app.backup.verify_target = Some("20260807-131500-ab12cd34".into());
    app.backup.verify = BackupVerifyState::Complete(Err("backup A is corrupt".into()));

    // Moving to Backup B must clear Backup A's failed verification so R does not
    // falsely open the corrupt dialog for Backup B.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.backup.selected, 2);
    assert!(matches!(app.backup.verify, BackupVerifyState::Idle));
    assert!(app.backup.verify_target.is_none());

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(!app.backup.corrupt_dialog);
    assert!(app.backup.restore_confirming);
}

#[test]
fn paste_works_in_backup_remark_update_and_reinit_inputs() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.backup.editing = true;
    app.handle_paste("pasted-remark\nline2");
    assert_eq!(app.backup.remark, "pasted-remarkline2");

    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Update).unwrap();
    app.focus = Focus::Panel;
    app.update.editing = true;
    app.update.version.clear();
    app.handle_paste("1.5.0");
    assert_eq!(app.update.version, "1.5.0");

    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Reinit).unwrap();
    app.reinit.editing = true;
    app.reinit.admin_user.clear();
    app.handle_paste("ops-admin");
    assert_eq!(app.reinit.admin_user, "ops-admin");
}

#[test]
fn snapshot_flip_dismisses_restore_modal_and_preserves_backup_selection() {
    let _language = LanguageGuard::set(Language::En);
    let mut second = sample_backup_entry();
    second.path = PathBuf::from("/root/.lkit/backups/20260808-100000-ef56ab78.lkb");
    second.metadata.as_mut().unwrap().backup_id = "20260808-100000-ef56ab78".into();

    let mut app = backup_ready_app();
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry(), second]);
    app.backup.selected = 1; // Backup A (index 0 in rows, offset +1 when installed)
    app.backup.restore_confirming = true;

    app.replace_snapshot(Snapshot::NotInstalled);
    assert!(!app.backup.restore_confirming);
    assert_eq!(app.backup.selected, 0);
    assert_eq!(
        app.backup
            .selected_entry(false)
            .and_then(|e| e.metadata.as_ref())
            .map(|m| m.backup_id.as_str()),
        Some("20260807-131500-ab12cd34")
    );
    assert!(app.notice.contains("Installation state changed"));
}

#[test]
fn redeploy_confirm_dialog_shows_verify_error_instead_of_loading() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Backup).unwrap();
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry()]);
    app.backup.restore_confirming = true;
    app.backup.verify = BackupVerifyState::Complete(Err("checksum mismatch".into()));

    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal.draw(|frame| render(frame, &mut app)).unwrap();
    let screen = terminal_content(&terminal);
    assert!(screen.contains("checksum mismatch"), "{screen}");
    assert!(
        !screen.contains("Verifying backup and reading network plan"),
        "{screen}"
    );
}

#[test]
fn paste_is_ignored_when_fullscreen_blocking_or_exit_confirm_is_active() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = backup_ready_app();
    app.backup.editing = true;
    app.exit_state = ExitState::Confirming;
    app.handle_paste("blocked");
    assert!(app.backup.remark.is_empty());

    app.exit_state = ExitState::Idle;
    app.snapshot = Snapshot::Switching {
        phase: crate::deployment::transaction::Phase::Activating,
        from: "1.0.0".into(),
        target: "2.0.0".into(),
    };
    app.handle_paste("blocked-by-switching");
    assert!(app.backup.remark.is_empty());
}

#[test]
fn not_installed_to_unavailable_dismisses_redeploy_modal_and_details() {
    let _language = LanguageGuard::set(Language::En);
    let mut app = ConsoleApp::new();
    app.menu_index = Menu::ALL.iter().position(|m| *m == Menu::Backup).unwrap();
    app.focus = Focus::Panel;
    app.snapshot = Snapshot::NotInstalled;
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry()]);
    app.backup.details = Some(0);
    app.backup.restore_confirming = true;
    app.backup.verify =
        BackupVerifyState::Complete(Ok(crate::console::backup::sample_verified_bootstrap()));

    app.replace_snapshot(Snapshot::Unavailable("corrupt state".into()));
    assert!(!app.backup.restore_confirming);
    assert!(app.backup.details.is_none());
    assert!(matches!(app.backup.verify, BackupVerifyState::Idle));
    assert!(app.notice.contains("Installation state changed"));
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
}

#[test]
fn installed_unavailable_installed_roundtrip_preserves_backup_selection() {
    let _language = LanguageGuard::set(Language::En);
    let mut second = sample_backup_entry();
    second.path = PathBuf::from("/root/.lkit/backups/20260808-100000-ef56ab78.lkb");
    second.metadata.as_mut().unwrap().backup_id = "20260808-100000-ef56ab78".into();

    let mut app = backup_ready_app();
    app.backup.state = BackupListState::Complete(vec![sample_backup_entry(), second]);
    app.backup.selected = 1; // Backup A

    app.replace_snapshot(Snapshot::Unavailable("transient error".into()));
    assert_eq!(app.backup.selected, 0);
    assert_eq!(
        app.backup.restore_selection.as_deref(),
        Some(sample_backup_entry().path.as_path())
    );

    app.replace_snapshot(Snapshot::Installed {
        version: "1.2.3".into(),
        manager: "systemd",
        initialized: true,
    });
    assert_eq!(app.backup.selected, 1);
    assert_eq!(
        app.backup
            .selected_entry(true)
            .and_then(|e| e.metadata.as_ref())
            .map(|m| m.backup_id.as_str()),
        Some("20260807-131500-ab12cd34")
    );
}
