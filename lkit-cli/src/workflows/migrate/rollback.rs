use crate::deployment::transaction::Protocol;
use std::fs::{OpenOptions, Permissions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use super::super::manager::ServiceManager;
use super::super::plan::InstallError;
use super::super::root::InstallRoot;
use super::super::systemd::{self, Systemd};
use super::super::transaction::{HostServiceBefore, Phase, TransactionFile};
use crate::deployment::layout;

/// 迁移失败回滚:恢复旧实例并清理新根,使安装根回到迁移前状态。
/// 顺序固定为:注销并停止新受管 unit → 恢复 `/etc/resolv.conf` → 恢复旧 unit
/// (enabled/active)→ 清理新根内容。旧 unit 为前台进程时无法自动重启,由用户负责。
pub(crate) fn rollback_migrate(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    if transaction.uses(Protocol::Migrate) {
        return super::native::recover(root, transaction, manager);
    }
    super::super::transaction::mark_phase(root, transaction, Phase::RollingBack)?;
    let result = rollback_migrate_inner(root, transaction, manager);
    if result.is_err()
        && let Err(mark_error) =
            super::super::transaction::mark_phase(root, transaction, Phase::Failed)
    {
        eprintln!(
            "migrate: {}",
            crate::tr!(
                crate::keys::MIGRATE_TX_FAILED_MARK_WARNING,
                error = mark_error
            )
        );
    }
    result
}

fn rollback_migrate_inner(
    root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    let systemd = systemd::downcast(manager)?;
    // 注销/停止新受管 unit(事务前为未注册,幂等),恢复 resolv.conf,
    // 移除本次创建的 release、current、初始化文件与状态文件。
    super::super::transaction::cleanup_failed_first_install(root, transaction, systemd)?;
    restore_legacy_unit(root, transaction, systemd)?;
    cleanup_migrated_root(root)?;
    super::super::transaction::mark_phase(root, transaction, Phase::RolledBack)?;
    Ok(())
}

/// 恢复旧 unit:原件被移入事务目录时放回原位并 daemon-reload,再按事务前
/// enabled/active 状态恢复(与原位 mask 场景共用同一恢复入口)。
/// 前台进程场景(`legacy_unit` 为 None)不执行任何操作。
pub(crate) fn restore_legacy_unit(
    _root: &InstallRoot,
    transaction: &TransactionFile,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    let systemd = systemd::downcast(manager)?;
    let Some(before) = &transaction.legacy_unit else {
        return Ok(());
    };
    if before.file_moved {
        let backup_path = before.file_backup.as_deref().ok_or_else(|| {
            InstallError::CorruptedTransaction("moved legacy unit is missing file_backup".into())
        })?;
        let file_path = before.file_path.as_deref().ok_or_else(|| {
            InstallError::CorruptedTransaction("moved legacy unit is missing file_path".into())
        })?;
        restore_unit_file(
            &layout::territory_relative(backup_path),
            Path::new(file_path),
            before.file_sha256.as_deref(),
        )?;
        systemd::daemon_reload(systemd)?;
    }
    systemd::restore_host_service(
        systemd,
        &HostServiceBefore {
            unit: before.unit.clone(),
            installed: true,
            active: before.active,
            enable_state: before.enable_state.clone(),
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathKind {
    RegularFile,
    Other,
    Missing,
}

fn classify_path(path: &Path) -> Result<PathKind, InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() && !metadata.file_type().is_symlink() => {
            Ok(PathKind::RegularFile)
        }
        Ok(_) => Ok(PathKind::Other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PathKind::Missing),
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// A persisted preimage may describe a move that has not happened yet, or a
/// restoration completed before a crash. Both are successful recovery states.
fn restore_unit_file(
    backup: &Path,
    original: &Path,
    digest: Option<&str>,
) -> Result<(), InstallError> {
    let Some(digest) = digest else {
        return match (classify_path(backup)?, classify_path(original)?) {
            (PathKind::RegularFile, PathKind::Missing) => move_file(backup, original),
            (PathKind::Missing, PathKind::RegularFile) => Ok(()),
            (PathKind::RegularFile, PathKind::RegularFile) => {
                if super::hash_file(backup)? == super::hash_file(original)? {
                    std::fs::File::open(original)
                        .and_then(|file| file.sync_all())
                        .map_err(InstallError::Io)?;
                    if let Some(original_dir) = parent_dir(original) {
                        sync_dir(original_dir)?;
                    }
                    std::fs::remove_file(backup).map_err(InstallError::Io)?;
                    if let Some(backup_dir) = parent_dir(backup)
                        && Some(backup_dir) != parent_dir(original)
                    {
                        sync_dir(backup_dir)?;
                    }
                    Ok(())
                } else {
                    Err(InstallError::CorruptedTransaction(
                        "legacy unit destination has changed".into(),
                    ))
                }
            }
            (_, PathKind::Other) => Err(InstallError::CorruptedTransaction(
                "legacy unit destination has changed".into(),
            )),
            (PathKind::Other, PathKind::RegularFile | PathKind::Missing)
            | (PathKind::Missing, PathKind::Missing) => Err(InstallError::CorruptedTransaction(
                "legacy unit preimage is missing or corrupt".into(),
            )),
        };
    };
    let matches = |path: &Path| -> Result<bool, InstallError> {
        match classify_path(path)? {
            PathKind::RegularFile => Ok(super::hash_file(path)?.0 == digest),
            PathKind::Other | PathKind::Missing => Ok(false),
        }
    };
    if matches(original)? {
        return Ok(());
    }
    if classify_path(original)? != PathKind::Missing {
        return Err(InstallError::CorruptedTransaction(
            "legacy unit destination has changed".into(),
        ));
    }
    if !matches(backup)? {
        return Err(InstallError::CorruptedTransaction(
            "legacy unit preimage is missing or corrupt".into(),
        ));
    }
    move_file(backup, original)
}

/// 删除迁移创建但未提交的根目录内容。`backups/`(迁移 `.lkb`)与
/// `transactions/`(事务文件)保留;`run/` 与 `logs/` 保留(锁文件与事务日志)。
pub(crate) fn cleanup_migrated_root(root: &InstallRoot) -> Result<(), InstallError> {
    let _ = std::fs::remove_dir_all(root.canonical.join("data"));
    let _ = std::fs::remove_dir_all(root.canonical.join("service"));
    let _ = std::fs::remove_dir_all(root.canonical.join("state"));
    Ok(())
}

fn ensure_regular_source(source: &Path) -> Result<std::fs::Metadata, InstallError> {
    let metadata = std::fs::symlink_metadata(source).map_err(InstallError::Io)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(InstallError::CorruptedTransaction(format!(
            "refusing to move non-regular file {}",
            source.display()
        )));
    }
    Ok(metadata)
}

fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

fn sync_dir(dir: &Path) -> Result<(), InstallError> {
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(InstallError::Io)
}

/// 跨文件系统安全的文件移动:仅允许普通文件;同文件系统直接原子 rename,
/// `EXDEV` 时在目标同目录写入临时文件、同步并原子替换后再删除源文件。
pub(crate) fn move_file(source: &Path, target: &Path) -> Result<(), InstallError> {
    ensure_regular_source(source)?;
    match std::fs::rename(source, target) {
        Ok(()) => {
            std::fs::File::open(target)
                .and_then(|file| file.sync_all())
                .map_err(InstallError::Io)?;
            let source_parent = parent_dir(source);
            let target_parent = parent_dir(target);
            if let Some(dir) = target_parent {
                sync_dir(dir)?;
            }
            if let Some(dir) = source_parent
                && Some(dir) != target_parent
            {
                sync_dir(dir)?;
            }
            Ok(())
        }
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            move_file_across_fs(source, target)
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

/// 跨文件系统原子落盘移动:先在 `target` 所在目录创建唯一临时文件写入并 `sync_all`,
/// 原子 `rename` 到 `target` 并同步目标目录后,才删除 `source` 并同步源目录。
fn move_file_across_fs(source: &Path, target: &Path) -> Result<(), InstallError> {
    move_file_across_fs_with_hook(source, target, || {})
}

fn move_file_across_fs_with_hook(
    source: &Path,
    target: &Path,
    before_unlink_source: impl FnOnce(),
) -> Result<(), InstallError> {
    ensure_regular_source(source)?;
    if target.file_name().is_none() {
        return Err(InstallError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid move target {}", target.display()),
        )));
    }
    let target_dir = parent_dir(target).ok_or_else(|| {
        InstallError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("move target {} has no parent directory", target.display()),
        ))
    })?;
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)
        .map_err(InstallError::Io)?;
    let source_meta = reader.metadata().map_err(InstallError::Io)?;
    if !source_meta.file_type().is_file() {
        return Err(InstallError::CorruptedTransaction(format!(
            "refusing to move non-regular file {}",
            source.display()
        )));
    }
    let mode = source_meta.permissions().mode() & 0o7777;
    let tmp = target_dir.join(format!(
        ".lkit-move-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    let stage_result = (|| -> Result<(), std::io::Error> {
        std::io::copy(&mut reader, &mut writer)?;
        drop(reader);
        writer.set_permissions(Permissions::from_mode(mode))?;
        writer.sync_all()?;
        drop(writer);
        std::fs::rename(&tmp, target)?;
        Ok(())
    })();
    if let Err(error) = stage_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    sync_dir(target_dir)?;
    before_unlink_source();
    let current_source = std::fs::symlink_metadata(source).map_err(InstallError::Io)?;
    if current_source.dev() != source_meta.dev() || current_source.ino() != source_meta.ino() {
        return Err(InstallError::CorruptedTransaction(format!(
            "source file {} changed during cross-filesystem move",
            source.display()
        )));
    }
    std::fs::remove_file(source).map_err(InstallError::Io)?;
    if let Some(source_dir) = parent_dir(source)
        && source_dir != target_dir
    {
        sync_dir(source_dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use super::*;
    use crate::workflows::migrate::legacy::{
        validate_legacy_unit_facts, validate_managed_slot_available,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lkit-unit-recovery-{label}-{}",
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn join(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn create_fifo(path: &Path) {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    }

    #[test]
    fn unit_file_recovery_is_idempotent_before_and_after_the_move() {
        let temp = TempDir::new("idempotent");
        let original = temp.join("original.service");
        let backup = temp.join("backup.service");
        std::fs::write(&original, b"original unit").unwrap();
        let digest = super::super::hash_file(&original).unwrap().0;
        restore_unit_file(&backup, &original, Some(&digest)).unwrap();
        move_file(&original, &backup).unwrap();
        restore_unit_file(&backup, &original, Some(&digest)).unwrap();
        restore_unit_file(&backup, &original, Some(&digest)).unwrap();
        assert_eq!(std::fs::read(&original).unwrap(), b"original unit");
    }

    #[test]
    fn unit_file_recovery_preserves_foreign_or_corrupt_files() {
        let temp = TempDir::new("foreign-or-corrupt");
        let original = temp.join("original.service");
        let backup = temp.join("backup.service");
        std::fs::write(&backup, b"original unit").unwrap();
        let digest = super::super::hash_file(&backup).unwrap().0;
        std::fs::write(&original, b"foreign unit").unwrap();
        assert!(restore_unit_file(&backup, &original, Some(&digest)).is_err());
        assert_eq!(std::fs::read(&original).unwrap(), b"foreign unit");
        std::fs::remove_file(&original).unwrap();
        std::fs::write(&backup, b"corrupt").unwrap();
        assert!(restore_unit_file(&backup, &original, Some(&digest)).is_err());
        assert!(!original.exists());
    }

    #[test]
    fn unit_file_recovery_without_digest_fails_closed_and_recovers_identical_retry() {
        let temp = TempDir::new("no-digest");
        let original = temp.join("original.service");
        let backup = temp.join("backup.service");
        let external = temp.join("external.service");
        std::fs::write(&external, b"external target").unwrap();
        std::fs::write(&backup, b"backup unit").unwrap();

        // `original` is a symlink: must fail closed without replacing the symlink
        // or touching its referent or consuming `backup`.
        std::os::unix::fs::symlink(&external, &original).unwrap();
        assert!(matches!(
            restore_unit_file(&backup, &original, None),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(
            std::fs::symlink_metadata(&original)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&external).unwrap(), b"external target");
        assert_eq!(std::fs::read(&backup).unwrap(), b"backup unit");
        std::fs::remove_file(&original).unwrap();

        // `original` exists with conflicting contents while `backup` exists: fail closed.
        std::fs::write(&original, b"unexpected existing").unwrap();
        assert!(matches!(
            restore_unit_file(&backup, &original, None),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert_eq!(std::fs::read(&original).unwrap(), b"unexpected existing");
        assert_eq!(std::fs::read(&backup).unwrap(), b"backup unit");

        // Interrupted cross-FS restore where `original` and `backup` are identical regular files:
        // retry removes leftover `backup` and succeeds.
        std::fs::write(&original, b"backup unit").unwrap();
        restore_unit_file(&backup, &original, None).unwrap();
        assert!(!backup.exists());
        assert_eq!(std::fs::read(&original).unwrap(), b"backup unit");
        std::fs::remove_file(&original).unwrap();

        // `backup` is a symlink while `original` is missing: must fail closed.
        std::os::unix::fs::symlink(&external, &backup).unwrap();
        assert!(matches!(
            restore_unit_file(&backup, &original, None),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(std::fs::symlink_metadata(&original).is_err());
        std::fs::remove_file(&backup).unwrap();

        // Both missing: must fail closed.
        assert!(matches!(
            restore_unit_file(&backup, &original, None),
            Err(InstallError::CorruptedTransaction(_))
        ));

        // Valid regular-file `backup` with missing `original` restores and is idempotent.
        std::fs::write(&backup, b"backup unit").unwrap();
        restore_unit_file(&backup, &original, None).unwrap();
        assert!(!backup.exists());
        assert_eq!(std::fs::read(&original).unwrap(), b"backup unit");
        restore_unit_file(&backup, &original, None).unwrap();
        assert_eq!(std::fs::read(&original).unwrap(), b"backup unit");
    }

    #[test]
    fn move_file_and_cross_fs_staging_preserve_mode_detect_conflicts_and_clean_up_temps() {
        let temp = TempDir::new("move-across-fs");
        let src_dir = temp.join("src");
        let dst_dir = temp.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        // Preserves explicit permissions (0o644 and 0o640) via fchmod on the staged temp file,
        // independent of the ambient process umask.
        for (name, expected_mode) in [("legacy-644.service", 0o644), ("legacy-640.service", 0o640)]
        {
            let source = src_dir.join(name);
            let target = dst_dir.join(name);
            std::fs::write(&source, b"[Unit]\nDescription=Legacy\n").unwrap();
            std::fs::set_permissions(&source, Permissions::from_mode(expected_mode)).unwrap();
            move_file_across_fs(&source, &target).unwrap();
            assert!(!source.exists());
            let target_meta = std::fs::symlink_metadata(&target).unwrap();
            assert!(target_meta.file_type().is_file() && !target_meta.file_type().is_symlink());
            assert_eq!(target_meta.permissions().mode() & 0o7777, expected_mode);
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"[Unit]\nDescription=Legacy\n"
            );
        }
        let mut dst_entries: Vec<_> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        dst_entries.sort();
        assert_eq!(
            dst_entries,
            vec!["legacy-640.service", "legacy-644.service"]
        );

        // Rejects symlinks and FIFOs in both `move_file` and `move_file_across_fs`.
        let external = temp.join("external.service");
        std::fs::write(&external, b"external").unwrap();
        let symlink_source = src_dir.join("link.service");
        std::os::unix::fs::symlink(&external, &symlink_source).unwrap();
        let rejected_target = dst_dir.join("rejected.service");
        assert!(matches!(
            move_file(&symlink_source, &rejected_target),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(matches!(
            move_file_across_fs(&symlink_source, &rejected_target),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(!rejected_target.exists());
        assert!(
            std::fs::symlink_metadata(&symlink_source)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&external).unwrap(), b"external");

        let fifo_source = src_dir.join("fifo.service");
        create_fifo(&fifo_source);
        assert!(matches!(
            move_file(&fifo_source, &rejected_target),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(matches!(
            move_file_across_fs(&fifo_source, &rejected_target),
            Err(InstallError::CorruptedTransaction(_))
        ));
        assert!(!rejected_target.exists());

        // Failure at atomic rename (target is an existing directory -> EISDIR) removes the
        // staged `.lkit-move-*.tmp` file and leaves `source` completely intact.
        let fail_dir = temp.join("fail-dst");
        let dir_target = fail_dir.join("conflict.service");
        std::fs::create_dir_all(&dir_target).unwrap();
        let intact_source = src_dir.join("intact.service");
        std::fs::write(&intact_source, b"keep source intact").unwrap();
        assert!(matches!(
            move_file_across_fs(&intact_source, &dir_target),
            Err(InstallError::Io(_))
        ));
        assert_eq!(
            std::fs::read(&intact_source).unwrap(),
            b"keep source intact"
        );
        let remaining: Vec<_> = std::fs::read_dir(&fail_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            remaining,
            vec![std::ffi::OsString::from("conflict.service")],
            "staged .lkit-move-*.tmp file must be cleaned up on failure"
        );

        // Concurrent replacement of `source` before unlinking preserves the replacement
        // and fails closed with a conflict error.
        let replaced_source = src_dir.join("replaced.service");
        let replaced_target = dst_dir.join("replaced.service");
        std::fs::write(&replaced_source, b"original payload").unwrap();
        let result = move_file_across_fs_with_hook(&replaced_source, &replaced_target, || {
            let replacement = src_dir.join("replacement.new");
            std::fs::write(&replacement, b"concurrent replacement").unwrap();
            std::fs::rename(&replacement, &replaced_source).unwrap();
        });
        assert!(matches!(result, Err(InstallError::CorruptedTransaction(_))));
        assert_eq!(
            std::fs::read(&replaced_source).unwrap(),
            b"concurrent replacement",
            "concurrently replaced source file must not be unlinked"
        );
    }

    #[test]
    fn legacy_unit_eligibility_rejects_links_aliases_managed_name_collisions_and_non_regular_files()
    {
        let temp = TempDir::new("eligibility");
        let unit_dir = temp.join("units");
        let vendor_dir = temp.join("vendor");
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::create_dir_all(&vendor_dir).unwrap();

        let managed = "landscape-router.service";
        let custom = "legacy-landscape.service";

        // Valid regular files inside `system_unit_dir` (custom name or managed name).
        let inside_custom = unit_dir.join(custom);
        std::fs::write(&inside_custom, b"[Service]\nExecStart=/bin/true\n").unwrap();
        for state in ["enabled", "enabled-runtime", "disabled", "static"] {
            validate_legacy_unit_facts(custom, managed, &unit_dir, state, &inside_custom).unwrap();
        }
        std::fs::remove_file(&inside_custom).unwrap();

        let inside_managed = unit_dir.join(managed);
        std::fs::write(&inside_managed, b"[Service]\nExecStart=/bin/true\n").unwrap();
        validate_legacy_unit_facts(managed, managed, &unit_dir, "enabled", &inside_managed)
            .unwrap();
        std::fs::remove_file(&inside_managed).unwrap();

        // Valid vendor unit outside `system_unit_dir` with a non-conflicting name.
        let vendor_custom = vendor_dir.join(custom);
        std::fs::write(&vendor_custom, b"[Service]\nExecStart=/bin/true\n").unwrap();
        validate_legacy_unit_facts(custom, managed, &unit_dir, "enabled", &vendor_custom).unwrap();

        // Rejects `linked`, `linked-runtime`, and `alias` enable states regardless of fragment path.
        std::fs::write(&inside_custom, b"[Service]\nExecStart=/bin/true\n").unwrap();
        for state in ["linked", "linked-runtime", "alias"] {
            for fragment in [&vendor_custom, &inside_custom] {
                assert!(matches!(
                    validate_legacy_unit_facts(custom, managed, &unit_dir, state, fragment),
                    Err(InstallError::ParameterUsage(_))
                ));
            }
        }
        std::fs::remove_file(&inside_custom).unwrap();

        // Rejects external fragment sharing the managed unit name (`landscape-router.service`),
        // because masking it would occupy `/etc/systemd/system/landscape-router.service`.
        let vendor_managed = vendor_dir.join(managed);
        std::fs::write(&vendor_managed, b"[Service]\nExecStart=/bin/true\n").unwrap();
        assert!(matches!(
            validate_legacy_unit_facts(managed, managed, &unit_dir, "enabled", &vendor_managed),
            Err(InstallError::ParameterUsage(_))
        ));

        // Rejects alias/manual symlink or non-regular entry at `system_unit_dir.join(unit)`
        // even when `FragmentPath` points outside `system_unit_dir` and enable_state is "enabled".
        std::os::unix::fs::symlink(&vendor_custom, &inside_custom).unwrap();
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "enabled", &vendor_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "enabled", &inside_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        std::fs::remove_file(&inside_custom).unwrap();

        // Dangling symlink, FIFO, directory, and missing fragment inside `system_unit_dir`.
        std::os::unix::fs::symlink(temp.join("missing.service"), &inside_custom).unwrap();
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "disabled", &inside_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        std::fs::remove_file(&inside_custom).unwrap();

        create_fifo(&inside_custom);
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "disabled", &inside_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "disabled", &vendor_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        std::fs::remove_file(&inside_custom).unwrap();

        std::fs::create_dir_all(&inside_custom).unwrap();
        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "disabled", &inside_custom),
            Err(InstallError::ParameterUsage(_))
        ));
        std::fs::remove_dir_all(&inside_custom).unwrap();

        assert!(matches!(
            validate_legacy_unit_facts(custom, managed, &unit_dir, "disabled", &inside_custom),
            Err(InstallError::ParameterUsage(_))
        ));

        // Managed registration slot availability: unoccupied slot is always allowed.
        validate_managed_slot_available(&unit_dir, managed, None).unwrap();
        validate_managed_slot_available(&unit_dir, managed, Some(custom)).unwrap();

        // Masked `landscape-router.service -> /dev/null` (or any symlink) at the managed slot
        // is rejected for foreground sources (`None`), differently-named units, and managed-name units.
        std::os::unix::fs::symlink("/dev/null", &inside_managed).unwrap();
        assert!(matches!(
            validate_managed_slot_available(&unit_dir, managed, None),
            Err(InstallError::ParameterUsage(_))
        ));
        assert!(matches!(
            validate_managed_slot_available(&unit_dir, managed, Some(custom)),
            Err(InstallError::ParameterUsage(_))
        ));
        assert!(matches!(
            validate_managed_slot_available(&unit_dir, managed, Some(managed)),
            Err(InstallError::ParameterUsage(_))
        ));
        std::fs::remove_file(&inside_managed).unwrap();

        // Plain regular file at the managed slot is allowed ONLY when it is the discovered
        // preemptible legacy unit (`Some(managed)`), and rejected for `None` or `Some(custom)`.
        std::fs::write(&inside_managed, b"[Service]\nExecStart=/bin/true\n").unwrap();
        assert!(matches!(
            validate_managed_slot_available(&unit_dir, managed, None),
            Err(InstallError::ParameterUsage(_))
        ));
        assert!(matches!(
            validate_managed_slot_available(&unit_dir, managed, Some(custom)),
            Err(InstallError::ParameterUsage(_))
        ));
        validate_managed_slot_available(&unit_dir, managed, Some(managed)).unwrap();
        std::fs::remove_file(&inside_managed).unwrap();
    }

    #[test]
    fn unit_discovery_skips_fifos_directories_and_dangling_links_without_blocking() {
        let temp = TempDir::new("discovery-fifo");
        let unit_dir = temp.join("units");
        let config_dir = temp.join("legacy-config");
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        create_fifo(&unit_dir.join("fifo.service"));
        std::fs::create_dir_all(unit_dir.join("directory.service")).unwrap();
        std::os::unix::fs::symlink(
            temp.join("missing-target.service"),
            unit_dir.join("dangling.service"),
        )
        .unwrap();

        let unit_body = format!(
            "[Unit]\nDescription=Legacy\n\n[Service]\nExecStart=/opt/landscape-webserver -c {}\n",
            config_dir.display()
        );
        std::fs::write(unit_dir.join("regular-legacy.service"), &unit_body).unwrap();
        let external_unit = temp.join("external-legacy.service");
        std::fs::write(&external_unit, &unit_body).unwrap();
        std::os::unix::fs::symlink(&external_unit, unit_dir.join("symlink-legacy.service"))
            .unwrap();

        let discovered =
            systemd::find_units_serving_config_dir_in(std::slice::from_ref(&unit_dir), &config_dir)
                .unwrap();
        assert_eq!(
            discovered,
            vec!["regular-legacy.service", "symlink-legacy.service"]
        );

        // Discovery still surfaces symlinked units so eligibility validation can reject them
        // explicitly rather than silently misclassifying them as foreground processes.
        assert!(matches!(
            validate_legacy_unit_facts(
                "symlink-legacy.service",
                "landscape-router.service",
                &unit_dir,
                "linked",
                &external_unit,
            ),
            Err(InstallError::ParameterUsage(_))
        ));
        validate_legacy_unit_facts(
            "regular-legacy.service",
            "landscape-router.service",
            &unit_dir,
            "enabled",
            &unit_dir.join("regular-legacy.service"),
        )
        .unwrap();
    }

    #[test]
    fn unit_discovery_respects_higher_precedence_shadowing_and_masks() {
        let temp = TempDir::new("discovery-shadowing");
        let etc_dir = temp.join("etc-units");
        let vendor_dir = temp.join("vendor-units");
        let config_dir = temp.join("legacy-config");
        std::fs::create_dir_all(&etc_dir).unwrap();
        std::fs::create_dir_all(&vendor_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let matching_body = format!(
            "[Unit]\nDescription=Vendor Legacy\n\n[Service]\nExecStart=/opt/landscape-webserver -c {}\n",
            config_dir.display()
        );
        std::fs::write(vendor_dir.join("landscape-router.service"), &matching_body).unwrap();
        let search_dirs = [etc_dir.clone(), vendor_dir.clone()];

        // 1. Unrelated higher-precedence regular file in `etc_dir` shadows matching vendor unit.
        std::fs::write(
            etc_dir.join("landscape-router.service"),
            "[Unit]\nDescription=Unrelated Local Service\n\n[Service]\nExecStart=/usr/bin/unrelated\n",
        )
        .unwrap();
        assert!(
            systemd::find_units_serving_config_dir_in(&search_dirs, &config_dir)
                .unwrap()
                .is_empty()
        );
        std::fs::remove_file(etc_dir.join("landscape-router.service")).unwrap();

        // 2. Masked `landscape-router.service -> /dev/null` in `etc_dir` shadows matching vendor unit.
        std::os::unix::fs::symlink("/dev/null", etc_dir.join("landscape-router.service")).unwrap();
        assert!(
            systemd::find_units_serving_config_dir_in(&search_dirs, &config_dir)
                .unwrap()
                .is_empty()
        );

        // 3. Unshadowed matching `other.service` in `vendor_dir` is still discovered
        // (and a directory named `other.service` in `etc_dir` does not shadow it).
        std::fs::write(vendor_dir.join("other.service"), &matching_body).unwrap();
        std::fs::create_dir_all(etc_dir.join("other.service")).unwrap();
        assert_eq!(
            systemd::find_units_serving_config_dir_in(&search_dirs, &config_dir).unwrap(),
            vec!["other.service"]
        );
    }
}
