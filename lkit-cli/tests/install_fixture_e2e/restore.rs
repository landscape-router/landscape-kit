use super::support::*;
use std::path::{Path, PathBuf};
use std::time::Duration;

const RESTORE_TIMEOUT: Duration = Duration::from_secs(50);

struct Observer(std::process::Child);
impl Drop for Observer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn managed_backups(h: &InstallHarness) -> Vec<PathBuf> {
    std::fs::read_dir(h.backups_dir())
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| {
            entry.file_type().unwrap().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "lkb")
        })
        .map(|entry| entry.path())
        .collect()
}

fn backup(h: &InstallHarness) -> PathBuf {
    assert_success(
        &h.command()
            .args(["backup", "create", "--test-runtime"])
            .arg(&h.runtime_config)
            .output()
            .unwrap(),
    );
    managed_backups(h).into_iter().next().unwrap()
}
fn command(h: &InstallHarness, runtime: &Path, backup: &Path) -> std::process::Command {
    let mut command = h.command();
    command.arg("restore");
    if backup.starts_with(h.backups_dir()) {
        command.arg("--backup").arg(backup.file_stem().unwrap());
    } else {
        command.arg("--file").arg(backup);
    }
    command.arg("--test-runtime").arg(runtime);
    command
}
fn record(h: &InstallHarness) -> serde_json::Value {
    let records: Vec<serde_json::Value> = std::fs::read_dir(h.run_dir().join("operations"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|e| e == "json"))
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .filter(|record: &serde_json::Value| record["kind"] == "restore")
        .collect();
    assert_eq!(records.len(), 1);
    records.into_iter().next().unwrap()
}
fn transaction_path(h: &InstallHarness) -> PathBuf {
    h.transactions_dir().join(format!(
        "{}.json",
        record(h)["transaction_id"].as_str().unwrap()
    ))
}
fn transaction(h: &InstallHarness) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(transaction_path(h)).unwrap()).unwrap()
}
fn guarded_runtime(h: &InstallHarness) -> PathBuf {
    let runtime = h.daemon_runtime();
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&runtime).unwrap()).unwrap();
    config["network_confirm_timeout_ms"] = 120_000.into();
    write_json(&runtime, &config);
    runtime
}
fn confirm_command(h: &InstallHarness, runtime: &Path) -> std::process::Command {
    let mut command = h.command();
    command
        .args(["network", "confirm", "--test-runtime"])
        .arg(runtime);
    command
}

#[test]
fn backup_create_retries_after_a_long_remark_and_output_path_mistakes() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("backup-input", "healthy", 30_000);
    assert_success(&h.run());
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let existing = h.host.join("existing.lkb");
    let long = h.host.join("long.lkb");
    std::fs::write(&existing, b"keep this file").unwrap();
    let output = h.host.join("copies/manual.lkb");
    let create = |path: &Path| {
        let mut cmd = h.command();
        cmd.env("LKIT_LANG", "en")
            .args(["backup", "create", "--output"])
            .arg(path)
            .arg("--test-runtime")
            .arg(&runtime);
        cmd
    };
    let unchanged = || {
        assert!(h.operation_records().is_empty());
        assert!(!h.backups_dir().exists() || managed_backups(&h).is_empty());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep this file");
        assert!(!long.exists());
        // Check without the slash so a mistakenly published regular file is visible.
        assert!(!h.host.join("copies").exists());
        assert!(!output.exists());
    };
    let mut cli = Confirmation::start(&mut create(&long));
    cli.answer("remark (optional", &"x".repeat(257));
    cli.expect_message("remark must be at most 256 characters");
    cli.expect_exit(2);
    unchanged();
    for (path, reason) in [
        (&existing, "already exists"),
        (&output, "existing parent directory"),
        (&h.host.join("copies/"), "expected a backup file"),
        (&h.host.join("copies/."), "expected a backup file"),
        (&h.host.join("existing.lkb/"), "expected a backup file"),
    ] {
        let failed = create(path)
            .args(["--remark", "before upgrade", "--non-interactive"])
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(2));
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(error.contains(reason), "{error}");
        unchanged();
    }
    std::fs::create_dir(output.parent().unwrap()).unwrap();
    let mut cli = Confirmation::start(&mut create(&output));
    cli.answer("remark (optional", "before upgrade");
    cli.expect_exit(0);
    let show = h
        .command()
        .args(["backup", "show", "--file"])
        .arg(&output)
        .arg("--test-runtime")
        .arg(&runtime)
        .output()
        .unwrap();
    assert_success(&show);
    assert!(
        String::from_utf8_lossy(&show.stdout)
            .lines()
            .any(|line| line == "remark: before upgrade")
    );
    let backups = managed_backups(&h);
    assert_eq!(backups.len(), 1);
    let id = backups[0].file_stem().unwrap();
    let count = transaction_count(&h.territory);
    let reject_path = |cmd: &mut std::process::Command| {
        let failed = cmd.arg("--non-interactive").output().unwrap();
        assert_eq!(failed.status.code(), Some(2), "{failed:?}");
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(error.contains("expected a backup file"), "{error}");
    };
    reject_path(
        h.command()
            .args(["backup", "export", "--backup"])
            .arg(id)
            .arg("--output")
            .arg(h.host.join("exports/")),
    );
    assert!(!h.host.join("exports").exists());
    let invalid_file = h.host.join("copies/manual.lkb/");
    for action in ["show", "verify"] {
        let mut cmd = h.command();
        reject_path(cmd.args(["backup", action, "--file"]).arg(&invalid_file));
    }
    for config in [&runtime, &h.runtime_config] {
        reject_path(command(&h, config, &invalid_file).arg("--yes"));
    }
    assert_eq!(transaction_count(&h.territory), count);
    assert_eq!(managed_backups(&h), backups);
    assert_eq!(h.operation_records().len(), 1);
}

#[test]
fn restore_retries_a_bad_copy_then_rolls_back_when_the_user_chose_the_wrong_snapshot() {
    use std::os::unix::fs::PermissionsExt;
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-copy", "healthy", 30_000);
    assert_success(&h.run());
    let source = backup(&h);
    let copy = h.host.join("copied.lkb");
    let marker = h.install_root.join("data/after-backup");
    std::fs::write(&marker, b"later changes").unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let current = std::fs::read_link(h.install_root.join("current")).unwrap();
    let pid = h.running_pid();
    let count = transaction_count(&h.territory);
    let runtime = guarded_runtime(&h);
    let attempt = |input: &Path, yes: bool| {
        let mut cmd = command(&h, &runtime, input);
        if yes {
            cmd.arg("--yes");
        }
        cmd.env_remove("LKIT_LANG")
            .arg("--non-interactive")
            .output()
            .unwrap()
    };
    let reject = |failed: std::process::Output, code, reason: &str| {
        assert_eq!(failed.status.code(), Some(code), "{failed:?}");
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(error.contains(reason), "{error}");
        assert!(h.operation_records().is_empty());
        assert_eq!(transaction_count(&h.territory), count);
        assert_eq!(managed_backups(&h), std::slice::from_ref(&source));
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(
            std::fs::read_link(h.install_root.join("current")).unwrap(),
            current
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"later changes");
        assert_eq!(h.running_pid(), pid);
    };
    // Even the language lookup must stay offline. Check the socket before
    // operation_records() runs its own CLI command.
    let control = h.run_dir().join("control");
    std::fs::create_dir_all(&control).unwrap();
    let socket = control.join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let missing = attempt(&h.host.join("missing/copy.lkb"), false);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(listener);
    std::fs::remove_file(socket).unwrap();
    std::fs::remove_dir(control).unwrap();
    reject(missing, 2, "--yes is required");
    assert!(!h.host.join("missing").exists());

    // A valid managed ID would require a daemon to review the backup.
    let original = sha256(&std::fs::read(&source).unwrap());
    reject(attempt(&source, false), 2, "--yes is required");
    let managed_file = h
        .command()
        .args(["restore", "--non-interactive", "--file"])
        .arg(&source)
        .arg("--test-runtime")
        .arg(&runtime)
        .output()
        .unwrap();
    reject(managed_file, 2, "--yes is required");
    let bare_flag = command(&h, &runtime, &source)
        .args(["--non-interactive", "--console-confirmed"])
        .output()
        .unwrap();
    reject(bare_flag, 2, "missing restore confirmation context");
    assert_eq!(sha256(&std::fs::read(&source).unwrap()), original);

    let _daemon = h.spawn_daemon(&runtime);
    std::fs::copy(&source, &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();
    reject(attempt(&copy, true), 1, "must not be broader than 0600");
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_len(64 * 1024)
        .unwrap();
    reject(attempt(&copy, false), 2, "--yes is required");
    reject(attempt(&copy, true), 1, "backup too short");
    std::fs::copy(&source, &copy).unwrap();
    reject(attempt(&copy, false), 2, "--yes is required");

    assert_success(&attempt(&copy, true));
    let pending = record(&h);
    assert_eq!(pending["status"], "awaiting_confirmation");
    assert!(!marker.exists());
    let id = pending["transaction_id"].as_str().unwrap();
    assert_success(
        &h.command()
            .args(["network", "rollback", "--transaction", id, "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    h.wait_for_status(&pending, "failed", RESTORE_TIMEOUT);
    assert_eq!(record(&h)["exit_code"], 5);
    assert_eq!(transaction(&h)["phase"], "rolled_back");
    assert_eq!(std::fs::read(&marker).unwrap(), b"later changes");
    assert_eq!(
        std::fs::read_link(h.install_root.join("current")).unwrap(),
        current
    );
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(restored["last_transaction_id"], id);
    assert_eq!(restored["active_version"], VERSION);
    h.running_pid();
}

fn retry_restore_and_confirm_network(
    h: &InstallHarness,
    runtime: &Path,
    source: &Path,
) -> serde_json::Value {
    assert_success(
        &command(h, runtime, source)
            .args(["--yes", "--non-interactive"])
            .output()
            .unwrap(),
    );
    // A failed protection attempt has its own receipt and transaction.
    let pending = h
        .operation_records()
        .into_iter()
        .find(|r| r["kind"] == "restore" && r["status"] == "awaiting_confirmation")
        .expect("retry must reach network confirmation");
    let id = pending["transaction_id"].as_str().unwrap();
    assert_success(&confirm_command(h, runtime).output().unwrap());
    h.wait_for_status(&pending, "succeeded", RESTORE_TIMEOUT);
    let path = h.transactions_dir().join(format!("{id}.json"));
    let tx: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(tx["phase"], "committed");
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["last_transaction_id"], id);
    assert_eq!(installed["active_version"], VERSION);
    h.running_pid();
    tx
}

#[test]
fn moved_backup_rejects_filename_and_stale_id_then_restores_by_file() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-moved", "healthy", 30_000);
    assert_success(&h.run());
    let cache = h.install_root.join("data/geo_tmp/geo.dat");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"archived").unwrap();
    let source = backup(&h);
    let filename = source.file_name().unwrap().to_str().unwrap();
    let id = source.file_stem().unwrap().to_str().unwrap();
    let archived = h.host.join(filename);
    std::fs::rename(&source, &archived).unwrap();
    std::fs::write(&cache, b"live").unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let current = std::fs::read_link(h.install_root.join("current")).unwrap();
    let pid = h.running_pid();
    let count = transaction_count(&h.territory);
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    for (input, code, reason) in [
        (filename, 2, "does not match the backup ID format"),
        (id, 1, "Cannot read the local backup or backup directory"),
    ] {
        let failed = h
            .command()
            .env("LKIT_LANG", "en")
            .args(["restore", "--backup", input])
            .args(["--yes", "--non-interactive", "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(code), "{failed:?}");
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(error.contains(reason), "{error}");
        assert!(h.operation_records().is_empty());
        assert_eq!(transaction_count(&h.territory), count);
        assert!(managed_backups(&h).is_empty());
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(
            std::fs::read_link(h.install_root.join("current")).unwrap(),
            current
        );
        assert_eq!(std::fs::read(&cache).unwrap(), b"live");
        assert_eq!(h.running_pid(), pid);
    }

    let tx = retry_restore_and_confirm_network(&h, &runtime, &archived);
    assert_eq!(tx["restore_backup"]["backup_id"], id);
    assert_eq!(std::fs::read(cache).unwrap(), b"archived");
    assert!(archived.is_file());
}

fn assert_no_failed_restore_copies(
    h: &InstallHarness,
    failed_ids: &[String],
    source_bytes: u64,
    stage: &str,
) {
    use std::io::Write;

    // Require immediate removal, including zero-length files, on every attempt.
    let mut sizes = Vec::new();
    for id in failed_ids {
        let path = h.transactions_dir().join(id).join("target-backup.lkb");
        sizes.push(match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                assert!(meta.is_file(), "expected a regular file at {path:?}");
                Some(meta.len())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("cannot inspect {path:?}: {error}"),
        });
    }
    let sample = serde_json::json!({
        "stage": stage,
        "failures": failed_ids.len(),
        "source_bytes": source_bytes,
        "retained_copies": sizes.iter().flatten().count(),
        "retained_bytes": sizes.iter().flatten().sum::<u64>(),
        "bytes_by_attempt": sizes,
    });
    // Direct stderr keeps just these measurements visible in passing libtest runs.
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "restore-protection-copies {sample}").unwrap();
    assert!(sizes.iter().all(Option::is_none), "{sample}");
}

#[test]
fn restore_retries_with_protection_after_fixing_export_token_permissions() {
    use std::os::unix::fs::PermissionsExt;
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-protection", "healthy", 30_000);
    assert_success(&h.run());
    let source = backup(&h);
    let original = sha256(&std::fs::read(&source).unwrap());
    let id = source.file_stem().unwrap().to_str().unwrap();
    let data = h.install_root.join("data");
    let marker = data.join("after-backup");
    std::fs::write(&marker, b"later changes").unwrap();
    let database = data.join(lkit_test_fixture::contract::DATABASE);
    let original_data = std::fs::read(&database).unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let current = std::fs::read_link(h.install_root.join("current")).unwrap();
    let pid = h.running_pid();
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    let token = data.join("landscape_api_token");
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut failed_ids = Vec::new();
    let mut previous = h.operation_records();
    for _ in 0..3 {
        let failed = command(&h, &runtime, &source)
            .args(["--yes", "--non-interactive"])
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        let records = h.operation_records();
        assert_eq!(records.len(), previous.len() + 1);
        let receipt = records
            .iter()
            .find(|r| !previous.iter().any(|old| old["id"] == r["id"]))
            .unwrap();
        assert_eq!(receipt["kind"], "restore");
        assert_eq!(receipt["status"], "failed");
        let message = receipt["message"].as_str().unwrap();
        assert!(
            message.contains("landscape_api_token must not be broader than 0400"),
            "{message}"
        );
        let tx_id = receipt["transaction_id"].as_str().unwrap();
        let path = h.transactions_dir().join(format!("{tx_id}.json"));
        let tx: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(tx["transaction_id"], tx_id);
        assert_eq!(tx["phase"], "failed");
        assert_eq!(tx["restore_backup"]["backup_id"], id);
        assert_eq!(tx["restore_backup"]["sha256"], original.0);
        assert_eq!(
            tx["restore_backup"]["path"],
            format!("transactions/{tx_id}/target-backup.lkb")
        );
        assert!(tx["backup"].is_null());
        assert_eq!(managed_backups(&h), std::slice::from_ref(&source));
        assert_eq!(sha256(&std::fs::read(&source).unwrap()), original);
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(
            std::fs::read_link(h.install_root.join("current")).unwrap(),
            current
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"later changes");
        assert_eq!(std::fs::read(&database).unwrap(), original_data);
        assert_eq!(h.running_pid(), pid);
        assert!(!failed_ids.iter().any(|old| old == tx_id));
        failed_ids.push(tx_id.to_owned());
        assert_no_failed_restore_copies(&h, &failed_ids, original.1, "failed");
        previous = records;
    }

    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o400)).unwrap();
    let tx = retry_restore_and_confirm_network(&h, &runtime, &source);
    let committed_id = tx["transaction_id"].as_str().unwrap();
    assert!(!failed_ids.iter().any(|old| old == committed_id));
    assert_eq!(tx["restore_backup"]["backup_id"], id);
    let copy = format!("transactions/{committed_id}/target-backup.lkb");
    assert_eq!(tx["restore_backup"]["path"], copy);
    assert_eq!(tx["restore_backup"]["sha256"], original.0);
    let copied = std::fs::read(h.territory.join(copy)).unwrap();
    assert_eq!(sha256(&copied), original);
    assert_eq!(tx["no_backup"], false);
    let protection = tx["backup"]["backup_id"].as_str().unwrap();
    assert_ne!(protection, id);
    assert_eq!(managed_backups(&h).len(), 2);
    assert_eq!(sha256(&std::fs::read(&source).unwrap()), original);
    assert_success(
        &h.command()
            .args(["backup", "verify", "--backup", protection])
            .output()
            .unwrap(),
    );
    assert!(!marker.exists());
    assert_no_failed_restore_copies(&h, &failed_ids, original.1, "committed");
}

#[test]
fn native_restore_commits_without_repository_downloads() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-native", "healthy", 30_000);
    assert_success(&h.run());
    let backup = backup(&h);
    let old_state = std::fs::read(h.state_path()).unwrap();
    std::fs::write(h.install_root.join("data/after-backup"), b"later data").unwrap();
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    let requests = h.repository.request_paths();
    let rejected = h
        .command()
        .args(["restore", "--file"])
        .arg(&backup)
        .args(["--non-interactive", "--yes", "--test-runtime"])
        .arg(&runtime)
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--backup"));
    assert_success(
        &command(&h, &runtime, &backup)
            .args(["--yes", "--non-interactive"])
            .output()
            .unwrap(),
    );
    let pending = record(&h);
    assert_eq!(pending["status"], "awaiting_confirmation");
    let tx = transaction(&h);
    assert_eq!(tx["schema_version"], 14);
    assert_eq!(tx["phase"], "awaiting_network_confirmation");
    assert!(tx["restore_confirmation"]["boot_id"].is_string());
    assert_eq!(std::fs::read(h.state_path()).unwrap(), old_state);
    assert!(!h.install_root.join("data/after-backup").exists());
    assert!(
        tx["restore_backup"]["path"]
            .as_str()
            .unwrap()
            .starts_with("transactions/")
    );
    let backup_count = std::fs::read_dir(h.backups_dir()).unwrap().count();
    let rejected = h
        .command()
        .args(["backup", "create", "--non-interactive", "--test-runtime"])
        .arg(&runtime)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("lkit daemon"));
    assert_eq!(
        std::fs::read_dir(h.backups_dir()).unwrap().count(),
        backup_count
    );
    assert_eq!(transaction(&h), tx);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), old_state);

    assert_success(&confirm_command(&h, &runtime).output().unwrap());
    h.wait_for_status(&pending, "succeeded", RESTORE_TIMEOUT);
    assert_eq!(transaction(&h)["phase"], "committed");
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["last_transaction_id"], tx["transaction_id"]);
    assert_eq!(h.repository.request_paths(), requests);
}

#[test]
fn restore_declined_or_replaced_by_another_valid_backup_leaves_data_intact() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-another-backup", "healthy", 30_000);
    assert_success(&h.run());
    let selected = backup(&h);
    assert_success(
        &h.command()
            .args([
                "backup",
                "create",
                "--remark",
                "second snapshot",
                "--test-runtime",
            ])
            .arg(&h.runtime_config)
            .output()
            .unwrap(),
    );
    let other = std::fs::read_dir(h.backups_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| *p != selected && p.extension().is_some_and(|ext| ext == "lkb"))
        .unwrap();
    let marker = h.install_root.join("data/since-backup");
    std::fs::write(&marker, b"keep").unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let pid = h.running_pid();
    let count = transaction_count(&h.territory);
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let review = || {
        let mut cli = Confirmation::start(&mut command(&h, &runtime, &selected));
        cli.answer(
            &format!(
                "restore backup {}",
                selected.file_stem().unwrap().to_str().unwrap()
            ),
            "yes",
        );
        cli
    };
    let unchanged = || {
        assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
        assert_eq!(transaction_count(&h.territory), count);
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
        assert_eq!(h.running_pid(), pid);
    };
    let mut cli = review();
    cli.answer("does not contain the SQLite data file", "no");
    cli.expect_exit(1);
    assert!(h.operation_records().is_empty());
    unchanged();

    let mut cli = review();
    std::fs::copy(other, &selected).unwrap();
    cli.answer("does not contain the SQLite data file", "yes");
    cli.expect_exit(1);
    let result = record(&h);
    assert_eq!(result["status"], "failed");
    assert!(result["transaction_id"].is_null());
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("backup changed since restore confirmation"),
        "{result}"
    );
    unchanged();
}

#[test]
fn native_restore_rejects_backup_replacement_after_confirmation() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-replaced", "healthy", 30_000);
    assert_success(&h.run());
    let managed = backup(&h);
    let id = managed.file_stem().unwrap().to_str().unwrap();
    let copy = h.host.canonicalize().unwrap().join("external.lkb");
    std::fs::copy(&managed, &copy).unwrap();
    let replacement = h.host.join("replacement.lkb");
    std::fs::write(&replacement, b"replaced backup").unwrap();
    let permissions = std::fs::metadata(&copy).unwrap().permissions();
    std::fs::set_permissions(&replacement, permissions).unwrap();
    let state = std::fs::read(h.state_path()).unwrap();
    let count = transaction_count(&h.territory);
    let runtime = h.daemon_runtime();
    let _daemon = h.spawn_daemon(&runtime);
    let mut cli = Confirmation::start(&mut command(&h, &runtime, &copy));
    cli.answer(&format!("restore backup {id}"), "yes");
    std::fs::rename(&replacement, &copy).unwrap();
    cli.answer("does not contain the SQLite data file", "yes");
    cli.expect_exit(1);
    let result = record(&h);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["restore"]["source"], copy.to_str().unwrap());
    assert_eq!(result["restore"]["backup_id"], id);
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("backup too short"),
        "{result}"
    );
    assert!(result["transaction_id"].is_null());
    assert_eq!(transaction_count(&h.territory), count);
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
}

#[test]
fn native_restore_recovers_after_activation_and_pending_result_loss() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for point in ["restore-activated", "before-result"] {
        let (h, _territory) =
            InstallHarness::new("restore-crash", "healthy", 30_000).with_tmpfs_territory();
        assert_success(&h.run());
        let backup = backup(&h);
        // Same-version recovery must restore the exact original data, not re-import the target.
        std::fs::write(h.install_root.join("data/original-marker"), b"original").unwrap();
        let runtime = guarded_runtime(&h);
        let gate = h.run_dir().join(format!("test-repair-{point}.gate"));
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, point);
        let observer = Observer(
            command(&h, &runtime, &backup)
                .args(["--yes", "--non-interactive"])
                .spawn()
                .unwrap(),
        );
        wait_for_checkpoint(&h, point, "restore");
        let active = record(&h);
        assert_eq!(active["status"], "running");
        assert_eq!(active["cancellable"], false);
        assert!(
            !h.command()
                .args(["operation", "cancel", active["id"].as_str().unwrap()])
                .output()
                .unwrap()
                .status
                .success()
        );
        drop(observer);
        daemon.crash();
        // An expired gate must not turn an ordinary rollback into a passing crash test.
        let interrupted = transaction(&h);
        assert!(!h.install_root.join("data/original-marker").exists());
        let expected = if point == "before-result" {
            assert_eq!(interrupted["phase"], "awaiting_network_confirmation");
            assert!(interrupted["restore_confirmation"]["confirmation_deadline"].is_string());
            "awaiting_confirmation"
        } else {
            assert_eq!(interrupted["phase"], "activating");
            "failed"
        };
        std::fs::remove_file(gate).unwrap();
        let _daemon = h.spawn_daemon(&runtime);
        h.wait_for_status(&active, expected, RESTORE_TIMEOUT);
        let result = record(&h);
        assert_eq!(result["transaction_id"], active["transaction_id"]);
        if point == "restore-activated" {
            assert_eq!(result["exit_code"], 5);
            assert_eq!(transaction(&h)["phase"], "rolled_back");
            assert_eq!(
                std::fs::read(h.install_root.join("data/original-marker")).unwrap(),
                b"original"
            );
        } else {
            // The interrupted executor never saved a result. Recovery discovers a
            // pending transaction, so the receipt has no terminal exit code yet.
            assert!(result["exit_code"].is_null());
            assert_eq!(transaction(&h)["phase"], "awaiting_network_confirmation");
            assert_eq!(
                transaction(&h)["restore_confirmation"]["confirmation_deadline"],
                interrupted["restore_confirmation"]["confirmation_deadline"]
            );
            assert_success(&confirm_command(&h, &runtime).output().unwrap());
            h.wait_for_status(&active, "succeeded", RESTORE_TIMEOUT);
            assert_eq!(record(&h)["exit_code"], 0);
        }
    }
}

fn assert_restore_recovery_files(h: &InstallHarness, tx: &serde_json::Value, state: &[u8]) {
    let id = tx["transaction_id"].as_str().unwrap();
    let snapshot = h.backups_dir().join(id).join("previous-state.json");
    assert_eq!(std::fs::read(snapshot).unwrap(), state);
    let relative = tx["install_workspace"].as_str().unwrap();
    let workspace = h.install_root.join(relative);
    assert!(!workspace.join("previous-data").exists());
    let progress = h.transactions_dir().join(id).join("data-recovery.json");
    let bytes = std::fs::read(progress).unwrap();
    let stage: String = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stage, "restoring");
    for reference in [&tx["restore_backup"], &tx["backup"]] {
        let path = h.territory.join(reference["path"].as_str().unwrap());
        let (digest, _) = sha256(&std::fs::read(path).unwrap());
        assert_eq!(reference["sha256"], digest);
    }
}

#[test]
fn native_restore_retries_rollback_after_service_start_failure() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-rollback", "healthy", 30_000);
    assert_success(&h.run());
    let source = backup(&h);
    let state = std::fs::read(h.state_path()).unwrap();
    let current = std::fs::read_link(h.install_root.join("current")).unwrap();
    // Neither snapshot contains the database. Only moving the original data back
    // and keeping it through every retry can preserve these writes.
    let data = h.install_root.join("data");
    let database = data.join(lkit_test_fixture::contract::DATABASE);
    std::fs::write(&database, b"changes since backup").unwrap();
    let assert_original = || {
        assert_eq!(std::fs::read(&database).unwrap(), b"changes since backup");
        assert_eq!(
            std::fs::read_link(h.install_root.join("current")).unwrap(),
            current
        );
    };

    // A bad log destination prevents the fake manager from spawning either
    // service, even as root. The running instance can still export its config.
    let log = h.world.path("landscape.log");
    std::fs::rename(&log, h.world.path("landscape-install.log")).unwrap();
    std::fs::create_dir(&log).unwrap();
    let starts = || {
        std::fs::read_to_string(h.world.path("systemctl-calls.jsonl"))
            .unwrap()
            .matches(r#"["start","landscape-router.service"]"#)
            .count()
    };
    let before = starts();
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon_at_checkpoint(&runtime, "recovery-blocked");
    let mut cli = Observer(
        command(&h, &runtime, &source)
            .args(["--yes", "--non-interactive"])
            .spawn()
            .unwrap(),
    );
    assert_eq!(wait_for_cli(&mut cli.0).code(), Some(6));
    let recovering = record(&h);
    assert_eq!(recovering["status"], "recovering");
    assert_eq!(recovering["exit_code"], 6);
    let reason = recovering["message"].as_str().unwrap();
    assert!(reason.contains("open fixture log"), "{reason}");
    let attempts = starts();
    assert!(
        attempts >= before + 2,
        "expected target and rollback starts"
    );
    let inactive = systemctl(&h.world, &["is-active", "landscape-router.service"]);
    assert_eq!(inactive.status.code(), Some(3));
    let id = recovering["transaction_id"].as_str().unwrap();
    let tx = transaction(&h);
    assert_eq!(tx["transaction_id"], id);
    assert_eq!(tx["phase"], "rolling_back");
    let source_id = source.file_stem().unwrap().to_str().unwrap();
    assert_eq!(tx["restore_backup"]["backup_id"], source_id);
    assert_original();

    let protection = tx["backup"]["backup_id"].as_str().unwrap();
    assert_ne!(protection, source_id);
    assert_eq!(managed_backups(&h).len(), 2);
    let mut delete = Observer(
        h.command()
            .args(["backup", "delete", "--backup", protection, "--yes"])
            .spawn()
            .unwrap(),
    );
    let operation = recovering["id"].as_str().unwrap();
    let queued = h.wait_for_blocked_request(operation, "maintenance");
    assert!(starts() > attempts, "daemon did not retry the failed start");
    assert_eq!(transaction(&h)["phase"], "rolling_back");
    assert_eq!(std::fs::read(h.state_path()).unwrap(), state);
    assert_restore_recovery_files(&h, &tx, &state);
    assert_original();
    assert_success(
        &h.command()
            .args(["operation", "cancel", &queued])
            .output()
            .unwrap(),
    );
    assert!(!wait_for_cli(&mut delete.0).success());

    std::fs::remove_dir(log).unwrap();
    h.wait_for_status(&recovering, "failed", RESTORE_TIMEOUT);
    let result = record(&h);
    assert_eq!(result["id"], operation);
    assert_eq!(result["transaction_id"], id);
    assert_eq!(result["exit_code"], 5);
    let finished = transaction(&h);
    assert_eq!(finished["transaction_id"], id);
    assert_eq!(finished["phase"], "rolled_back");
    assert_eq!(finished["backup"], tx["backup"]);
    assert_eq!(finished["restore_backup"], tx["restore_backup"]);
    assert_eq!(managed_backups(&h).len(), 2);
    assert!(source.is_file());
    assert!(h.backups_dir().join(format!("{protection}.lkb")).is_file());
    assert_original();
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["last_transaction_id"], id);
    assert_eq!(installed["active_version"], VERSION);
    h.running_pid();
    let mut create = Observer(
        h.command()
            .args(["backup", "create", "--non-interactive", "--test-runtime"])
            .arg(&runtime)
            .spawn()
            .unwrap(),
    );
    assert!(wait_for_cli(&mut create.0).success());
    assert_eq!(managed_backups(&h).len(), 3);
}

#[test]
fn unconfirmed_restore_timeout_restores_original_data_and_committed_state() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (h, _territory) =
        InstallHarness::new("restore-timeout", "healthy", 30_000).with_tmpfs_territory();
    assert_success(&h.run());
    let managed = backup(&h);
    let backup = h.host.join("external.lkb");
    std::fs::copy(managed, &backup).unwrap();
    std::fs::write(h.install_root.join("data/original-marker"), b"original").unwrap();
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    assert_success(
        &command(&h, &runtime, &backup)
            .args(["--yes", "--non-interactive"])
            .output()
            .unwrap(),
    );
    let pending = record(&h);
    assert_eq!(pending["status"], "awaiting_confirmation");
    assert!(!h.install_root.join("data/original-marker").exists());
    let mut tx = transaction(&h);
    tx["restore_confirmation"]["confirmation_deadline"] = "2000-01-01T00:00:00Z".into();
    let path = transaction_path(&h);
    let temporary = path.with_extension("expired.tmp");
    write_json(&temporary, &tx);
    std::fs::rename(temporary, path).unwrap();
    h.wait_for_status(&pending, "failed", RESTORE_TIMEOUT);
    assert_eq!(record(&h)["exit_code"], 5);
    assert_eq!(transaction(&h)["phase"], "rolled_back");
    assert_eq!(
        std::fs::read(h.install_root.join("data/original-marker")).unwrap(),
        b"original"
    );
    assert_success(
        &h.command()
            .args(["backup", "create", "--test-runtime"])
            .arg(&h.runtime_config)
            .output()
            .unwrap(),
    );
}

#[test]
fn accepted_restore_confirmation_finishes_after_daemon_crash() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for checkpoint in ["restore-finalizing", "restore-state-written"] {
        let h = InstallHarness::new("restore-confirm-crash", "healthy", 30_000);
        assert_success(&h.run());
        let backup = backup(&h);
        std::fs::write(h.install_root.join("data/original-marker"), b"original").unwrap();
        let runtime = guarded_runtime(&h);
        let gate = h.run_dir().join(format!("test-repair-{checkpoint}.gate"));
        std::fs::write(&gate, b"pause").unwrap();
        let mut daemon = h.spawn_daemon_at_checkpoint(&runtime, checkpoint);
        assert_success(
            &command(&h, &runtime, &backup)
                .args(["--yes", "--non-interactive"])
                .output()
                .unwrap(),
        );
        let before = record(&h);
        let backups_before = std::fs::read_dir(h.backups_dir()).unwrap().count();
        let observer = Observer(confirm_command(&h, &runtime).spawn().unwrap());
        wait_for_checkpoint(&h, checkpoint, "network_confirm");
        drop(observer);
        daemon.crash();
        std::fs::remove_file(gate).unwrap();
        // Accepted confirmation wins over a deadline crossed while daemon was down.
        let mut tx = transaction(&h);
        assert_eq!(tx["phase"], "finalizing");
        tx["restore_confirmation"]["confirmation_deadline"] = "2000-01-01T00:00:00Z".into();
        write_json(&transaction_path(&h), &tx);
        let _daemon = h.spawn_daemon(&runtime);
        h.wait_for_status(&before, "succeeded", RESTORE_TIMEOUT);
        assert_eq!(record(&h)["transaction_id"], before["transaction_id"]);
        assert_eq!(record(&h)["exit_code"], 0);
        assert_eq!(transaction(&h)["phase"], "committed");
        assert_eq!(
            std::fs::read_dir(h.backups_dir()).unwrap().count(),
            backups_before
        );
        assert!(!h.install_root.join("data/original-marker").exists());
        let installed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
        assert_eq!(installed["last_transaction_id"], before["transaction_id"]);
    }
}

#[test]
fn post_uninstall_retained_backup_can_be_inspected_exported_and_redeployed_by_id() {
    if !e2e_enabled() {
        return;
    }
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-after-uninstall", "healthy", 30_000);
    h.seed_host_services();
    assert_success(&h.run_takeover());
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    assert_success(&confirm_command(&h, &runtime).output().unwrap());
    assert!(h.state_path().exists());

    // Export the UUID-based DHCP binding, without a legacy DHCP iface_name.
    let config = h.install_root.join("data/landscape.toml");
    let mut exported: toml::Table = std::fs::read_to_string(&config).unwrap().parse().unwrap();
    let dhcp = exported
        .get_mut("dhcpv4_services")
        .unwrap()
        .as_array_mut()
        .unwrap()[0]
        .as_table_mut()
        .unwrap();
    assert!(dhcp.remove("iface_name").is_some());
    dhcp.insert(
        "lan_network_id".into(),
        "1060256b-8a16-45bb-8b93-ca854d8ce7b2".into(),
    );
    let original_init = toml::to_string(&exported).unwrap();
    std::fs::write(config, &original_init).unwrap();

    // Uninstall with --keep-data: state is removed, protection backup is retained,
    // and data/ remains in the original root.
    assert_success(
        &h.command()
            .args([
                "uninstall",
                "--yes",
                "--non-interactive",
                "--keep-data",
                "--test-runtime",
            ])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    assert!(!h.state_path().exists());
    assert!(h.install_root.join("data").is_dir());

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

    // Managed backup inspection and export continue to work via the daemon after uninstall.
    let list = cli(&["backup", "list"]);
    assert_eq!(list.lines().count(), 1, "{list}");
    assert!(list.contains("status=valid"), "{list}");
    let backup_id = list.split_whitespace().next().unwrap();
    let managed = h.backups_dir().join(format!("{backup_id}.lkb"));
    assert!(
        cli(&["backup", "show", "--backup", backup_id])
            .contains(&format!("backup_id: {backup_id}"))
    );
    cli(&["backup", "verify", "--backup", backup_id]);
    let exported = h.host.join("after-uninstall.lkb");
    cli(&[
        "backup",
        "export",
        "--backup",
        backup_id,
        "--output",
        exported.to_str().unwrap(),
    ]);
    assert_eq!(
        std::fs::read(&exported).unwrap(),
        std::fs::read(&managed).unwrap()
    );
    cli(&["backup", "verify", "--file", exported.to_str().unwrap()]);

    // Managed backup path via --file is still rejected.
    let file_rejected = h
        .command()
        .args(["restore", "--file"])
        .arg(&managed)
        .args([
            "--install-dir",
            h.world.path("redeployed").to_str().unwrap(),
            "--accept-network-config",
            "--yes",
            "--non-interactive",
            "--test-runtime",
        ])
        .arg(&runtime)
        .output()
        .unwrap();
    assert_eq!(file_rejected.status.code(), Some(2));

    // Redeploy into the --keep-data root is rejected because data/ still exists.
    let keep_data_rejected = h
        .command()
        .args(["restore", "--backup", backup_id, "--install-dir"])
        .arg(&h.install_root)
        .args([
            "--accept-network-config",
            "--yes",
            "--non-interactive",
            "--test-runtime",
        ])
        .arg(&runtime)
        .output()
        .unwrap();
    assert!(!keep_data_rejected.status.success());
    assert!(
        String::from_utf8_lossy(&keep_data_rejected.stderr).contains("data already exists"),
        "{}",
        String::from_utf8_lossy(&keep_data_rejected.stderr)
    );

    let redeploy_root = h.world.path("redeployed");
    // Uninstalled restore rejects --allow-no-backup and names both confirmations.
    let required = "--yes and --accept-network-config";
    for (extra, reason) in [
        (
            &["--allow-no-backup", "--accept-network-config", "--yes"][..],
            "--allow-no-backup",
        ),
        (&["--yes"][..], required),
        (&[][..], required),
        (&["--accept-network-config"][..], required),
    ] {
        let out = h
            .command()
            .args(["restore", "--backup", backup_id, "--install-dir"])
            .arg(&redeploy_root)
            .args(extra)
            .args(["--non-interactive", "--test-runtime"])
            .arg(&runtime)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(reason), "{error}");
    }

    // Redeploy by backup ID into a clean root without touching the repository.
    let requests = h.repository.request_paths();
    assert_success(
        &h.command()
            .args(["restore", "--backup", backup_id, "--install-dir"])
            .arg(&redeploy_root)
            .args([
                "--accept-network-config",
                "--yes",
                "--non-interactive",
                "--test-runtime",
            ])
            .arg(&runtime)
            .output()
            .unwrap(),
    );
    let bootstrap_records: Vec<serde_json::Value> =
        std::fs::read_dir(h.run_dir().join("operations"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|e| e == "json"))
            .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
            .filter(|record: &serde_json::Value| record["kind"] == "bootstrap")
            .collect();
    assert_eq!(bootstrap_records.len(), 1);
    let pending = &bootstrap_records[0];
    assert_eq!(pending["status"], "awaiting_confirmation");
    assert!(!h.state_path().exists());
    assert!(redeploy_root.join("current").exists());
    assert_eq!(pending["bootstrap"]["network"]["mode"]["mode"], "backup");
    assert_eq!(
        std::fs::read_to_string(redeploy_root.join("data/landscape_init.toml")).unwrap(),
        original_init
    );

    assert_success(&confirm_command(&h, &runtime).output().unwrap());
    h.wait_for_status(pending, "succeeded", RESTORE_TIMEOUT);
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(h.state_path()).unwrap()).unwrap();
    assert_eq!(installed["active_version"], VERSION);
    assert_eq!(
        installed["canonical_install_root"],
        redeploy_root.display().to_string()
    );
    assert_eq!(h.repository.request_paths(), requests);
}

#[test]
fn cancel_queued_protection_backup_deletion_during_restore_confirmation() {
    if !e2e_enabled() {
        return;
    }
    require_fixture_root();
    let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = InstallHarness::new("restore-cancel-delete", "healthy", 30_000);
    assert_success(&h.run());
    let source = backup(&h);
    let runtime = guarded_runtime(&h);
    let _daemon = h.spawn_daemon(&runtime);
    assert_success(
        &command(&h, &runtime, &source)
            .args(["--yes", "--non-interactive"])
            .output()
            .unwrap(),
    );
    let pending = record(&h);
    assert_eq!(pending["status"], "awaiting_confirmation");
    let tx = transaction(&h);
    let id = tx["backup"]["backup_id"].as_str().unwrap();
    let protection = h.backups_dir().join(format!("{id}.lkb"));
    let bytes = std::fs::read(&protection).unwrap();
    let mut cli = Observer(
        h.command()
            .args(["backup", "delete", "--backup", id, "--yes"])
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + RESTORE_TIMEOUT;
    let deletion = loop {
        if let Some(r) = h
            .operation_records()
            .into_iter()
            .find(|r| r["maintenance"]["action"]["kind"] == "delete")
        {
            break r;
        }
        assert!(
            cli.0.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline,
            "delete was not queued"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(deletion["status"], "queued");
    assert_eq!(deletion["maintenance"]["action"]["backup_id"], id);
    assert_eq!(transaction(&h), tx);
    assert_success(
        &h.command()
            .args(["operation", "cancel", deletion["id"].as_str().unwrap()])
            .output()
            .unwrap(),
    );
    h.wait_for_status(&deletion, "cancelled", RESTORE_TIMEOUT);
    assert_eq!(wait_for_cli(&mut cli.0).code(), Some(130));
    assert_success(&confirm_command(&h, &runtime).output().unwrap());
    h.wait_for_status(&pending, "succeeded", RESTORE_TIMEOUT);
    assert_eq!(std::fs::read(&protection).unwrap(), bytes);
    assert_success(
        &h.command()
            .args(["backup", "delete", "--backup", id, "--yes"])
            .output()
            .unwrap(),
    );
    assert!(!protection.exists());
    assert!(source.is_file());
}
