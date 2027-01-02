use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, fstat, statat, unlinkat};

use super::super::backup as lkb;
use super::super::backup::{BackupArchitecture, BackupMetadata};
use super::super::plan::InstallError;
use super::super::root::InstallRoot;
use super::super::state::{InstallState, StateArchitecture};
use super::super::transaction::{self, Phase, TransactionFile};
use super::RestoreArgs;

pub(super) const TARGET_COPY: &str = "target-backup.lkb";

/// Protection failed before stopping the service. Keep the target reference
/// for diagnosis and the file itself if recovery may still see a live transaction.
pub(super) fn fail_protection(
    root: &InstallRoot,
    tx: &TransactionFile,
    private_copy: Option<&File>,
    cause: InstallError,
) -> InstallError {
    let id = &tx.transaction_id;
    if let Err(error) = transaction::mark_phase(root, tx, Phase::Failed) {
        return InstallError::RecoveryRequired(format!(
            "{cause}; could not record failed restore transaction {id}: {error}"
        ));
    }
    if let Some(copy) = private_copy
        && let Err(error) = remove_target_copy(id, copy)
    {
        return InstallError::Preflight(format!(
            "{cause}; could not clean up transactions/{id}/{TARGET_COPY}: {error}"
        ));
    }
    cause
}

fn remove_target_copy(id: &str, copy: &File) -> Result<(), InstallError> {
    // Never resolve a path from a backup reference.
    let path = super::rollback_util::validate_transaction_dir(id)?;
    match unlink_target_copy(&path, copy) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(InstallError::Io),
    }
}

fn unlink_target_copy(path: &Path, copy: &File) -> io::Result<()> {
    // Under the install lock, pin the private directory and compare the entry
    // with the verified file kept open across the export.
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let expected = fstat(copy)?;
    let entry = statat(&dir, TARGET_COPY, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile
        || (entry.st_dev, entry.st_ino) != (expected.st_dev, expected.st_ino)
        || entry.st_nlink != 1
    {
        return Err(io::Error::other(
            "restore target copy was replaced or is no longer private",
        ));
    }
    unlinkat(&dir, TARGET_COPY, AtFlags::empty())?;
    dir.sync_all()
}

/// 解析目标备份:ID 只解析 lkit 地盘 `backups/`,外部文件必须 root 所有、
/// 权限不宽于 `0600` 的普通文件。持有已验证的文件句柄。
pub(super) fn resolve_target_backup(args: &RestoreArgs) -> Result<File, InstallError> {
    match (&args.backup_id, &args.file_path) {
        (Some(id), None) => {
            if !lkb::backup_id_format_ok(id) {
                return Err(InstallError::ParameterUsage(format!(
                    "--backup {id} does not match the backup ID format YYYYMMDD-HHMMSS-<8 lowercase hex>"
                )));
            }
            Ok(crate::backup::local::BackupDir::open()?.open_id(id)?.0)
        }
        (None, Some(path)) => open_backup_file(path),
        _ => Err(InstallError::ParameterUsage(
            "--backup and --file cannot be combined; one of them is required".into(),
        )),
    }
}

// The console and queued restore worker retain a path between selection and
// execution. Reopen local backups by ID even when the caller only has a path.
pub(crate) fn open_backup_file(path: &Path) -> Result<File, InstallError> {
    if path.parent() == Some(crate::deployment::layout::territory_backups_dir().as_path())
        && let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".lkb"))
            .filter(|id| lkb::backup_id_format_ok(id))
    {
        return Ok(crate::backup::local::BackupDir::open()?.open_id(id)?.0);
    }
    validate_backup_file(path)?;
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    crate::backup::local::validate_metadata(path, &file.metadata()?)?;
    Ok(file)
}

#[cfg(test)]
pub(crate) fn read_backup_file(path: &Path) -> Result<Vec<u8>, InstallError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open_backup_file(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `.lkb` 文件:必须是 root 所有、权限不宽于 `0600` 的普通文件,
/// 不跟随符号链接。用于外部文件与安装根目录内的备份。
pub(crate) fn validate_backup_file(path: &Path) -> Result<(), InstallError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        InstallError::InvalidBackup(format!(
            "{} is not a readable regular file: {error}",
            path.display()
        ))
    })?;
    crate::backup::local::validate_metadata(path, &metadata)
}

pub(crate) fn check_architecture(
    state: &InstallState,
    metadata: &BackupMetadata,
) -> Result<(), InstallError> {
    let host_arch = std::env::consts::ARCH;
    let backup_arch = match metadata.architecture {
        BackupArchitecture::X86_64 => "x86_64",
        BackupArchitecture::Aarch64 => "aarch64",
        BackupArchitecture::Riscv64 => "riscv64",
        BackupArchitecture::Loongarch64 => "loongarch64",
    };
    if host_arch != backup_arch {
        return Err(InstallError::InvalidBackup(format!(
            "backup architecture {backup_arch} does not match the host {host_arch}"
        )));
    }
    let state_arch = match state.assets.webserver.architecture {
        StateArchitecture::X86_64 => "x86_64",
        StateArchitecture::Aarch64 => "aarch64",
        StateArchitecture::Riscv64 => "riscv64",
        StateArchitecture::Loongarch64 => "loongarch64",
    };
    if state_arch != backup_arch {
        return Err(InstallError::InvalidBackup(format!(
            "backup architecture {backup_arch} does not match the installation {state_arch}"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    // 交互模式测试通过 std::sync::Mutex 串行化,锁故意跨 await 持有。
    use super::*;

    use super::super::tests::{
        PAYLOAD_1_3_0, TOKEN, YES, ZIP_1_3_0, activate_version, create_target_backup,
        export_server, install_state, interactive_guard, none_health, setup_current, temp_root,
    };
    use super::super::{RestoreArgs, RestoreOptions, restore_version};
    use crate::deployment::layout;
    use crate::deployment::state::write_state;
    use crate::deployment::transaction::find_unfinished;

    #[test]
    fn protection_failure_keeps_copy_until_failed_is_durable_and_reports_replacement() {
        use std::fs;

        let temp = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&temp.0.join("territory"));
        let root = InstallRoot {
            install_root: temp.0.clone(),
            canonical: temp.0.clone(),
        };
        let version = semver::Version::new(1, 2, 3);
        let mut tx = TransactionFile::new_restore(&root, &version, &version).unwrap();
        let id = &tx.transaction_id;
        tx.restore_backup = Some(transaction::BackupRef {
            backup_id: "20260801-163000-1234abcd".into(),
            path: format!("transactions/{id}/{TARGET_COPY}"),
            sha256: "a".repeat(64),
        });
        transaction::begin(&root, &tx).unwrap();
        let path = super::super::rollback_util::ensure_transaction_dir(id)
            .unwrap()
            .join(TARGET_COPY);
        fs::write(&path, b"verified copy").unwrap();
        let copy = File::open(&path).unwrap();
        let fail = || {
            let cause = InstallError::ExportFailed("export unavailable".into());
            fail_protection(&root, &tx, Some(&copy), cause)
        };
        // A missing log prevents mark_phase from publishing the failed record.
        let log = layout::territory_relative(&tx.log_path);
        let saved = temp.0.join("saved.log");
        fs::rename(&log, &saved).unwrap();
        let error = fail();
        assert!(matches!(error, InstallError::RecoveryRequired(_)));
        assert!(error.to_string().contains("export unavailable"));
        let pending = find_unfinished(&root).unwrap().unwrap();
        assert_eq!(pending.phase, Phase::Preparing);
        assert_eq!(fs::read(&path).unwrap(), b"verified copy");

        fs::rename(saved, log).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"unrelated file").unwrap();
        let message = fail().to_string();
        assert!(message.contains("export unavailable"), "{message}");
        assert!(message.contains(TARGET_COPY), "{message}");
        assert_eq!(fs::read(&path).unwrap(), b"unrelated file");
        let record = layout::territory_transactions_dir().join(format!("{id}.json"));
        let failed = transaction::read_record(&record).unwrap();
        assert_eq!(failed.phase, Phase::Failed);
        assert_eq!(failed.restore_backup, tx.restore_backup);
    }

    #[test]
    fn target_cleanup_rejects_links_and_only_removes_the_open_copy() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let temp = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&temp.0.join("territory"));
        let id = "restore-copy";
        let dir = super::super::rollback_util::ensure_transaction_dir(id).unwrap();
        let path = dir.join(TARGET_COPY);
        let source = temp.0.join("source.lkb");
        fs::write(&source, b"original").unwrap();
        fs::copy(&source, &path).unwrap();
        let copy = File::open(&path).unwrap();
        let other = dir.join("other.lkb");
        fs::hard_link(&path, &other).unwrap();
        assert!(remove_target_copy(id, &copy).is_err());
        fs::remove_file(&other).unwrap();
        fs::rename(&path, &other).unwrap();
        symlink(&source, &path).unwrap();
        assert!(remove_target_copy(id, &copy).is_err());
        assert_eq!(fs::read_link(&path).unwrap(), source);
        fs::rename(other, &path).unwrap();
        let moved = temp.0.join("moved");
        fs::rename(&dir, &moved).unwrap();
        symlink(&moved, &dir).unwrap();
        assert!(remove_target_copy(id, &copy).is_err());
        assert!(moved.join(TARGET_COPY).is_file());
        fs::remove_file(&dir).unwrap();
        fs::rename(moved, dir).unwrap();
        remove_target_copy(id, &copy).unwrap();
        remove_target_copy(id, &copy).unwrap();
        assert!(!path.try_exists().unwrap());
        assert_eq!(fs::read(source).unwrap(), b"original");
    }

    #[tokio::test]
    async fn rejects_malformed_backup_ids_before_creating_a_transaction() {
        let _guard = interactive_guard().await;
        crate::interaction::interactive::configure(false);
        let root = temp_root("bad-id");
        let territory = root.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _territory_guard = crate::deployment::layout::test_territory(&territory);
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        activate_version(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        setup_current(&install_root);
        let state = install_state(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        write_state(&install_root, &state).unwrap();
        let server = export_server("1.3.0".into());
        let options = RestoreOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            confirm: &YES,
            health: &none_health(),
        };
        let systemd = crate::service::systemd::workflow_fixture::new(&root.join("fake-systemd"));
        for id in [
            "../escape",
            "20260801-163000",
            "20260801-163000-A1B2C3D4",
            "notevenclose",
        ] {
            let args = RestoreArgs {
                backup_id: Some(id.into()),
                file_path: None,
                allow_no_backup: false,
                yes: true,
                console_confirmed: false,
            };
            assert!(
                matches!(
                    restore_version(&install_root, &state, &systemd, &args, &options).await,
                    Err(InstallError::ParameterUsage(_))
                ),
                "backup id {id:?} must be rejected"
            );
        }
        assert!(find_unfinished(&install_root).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
