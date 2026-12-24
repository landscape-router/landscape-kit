use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{MirrorError, paths};

/// URL 主机/路径段之后的字符是否是边界（非字母数字、`.`、`-`）。
pub(crate) fn is_boundary(character: char) -> bool {
    !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
}

fn normalized_parent(path: &Path) -> Option<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Some(Path::new(".")),
        Some(parent) => Some(parent),
        None => None,
    }
}

/// 原子写入：同目录唯一临时文件 + 显式权限设置 + fsync + rename + 父目录 fsync。
pub(crate) fn write_atomic(path: &Path, content: &str) -> Result<(), MirrorError> {
    #[cfg(all(test, feature = "test-support"))]
    if let Some(parent) = normalized_parent(path)
        && parent
            .join(format!(".lkit-mirror-{}.tmp", std::process::id()))
            .exists()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "test write blocker present",
        )
        .into());
    }
    let mode = fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    write_atomic_bytes(path, content.as_bytes(), mode)
}

/// 按指定权限位原子写入字节内容；任何失败都会清理刚创建的临时文件。
pub(crate) fn write_atomic_bytes(
    path: &Path,
    content: &[u8],
    mode: u32,
) -> Result<(), MirrorError> {
    use std::io::Write;

    let mode = mode & 0o7777;
    let parent = normalized_parent(path).ok_or_else(|| {
        MirrorError::Message(format!("no parent directory for {}", path.display()))
    })?;
    let temp = parent.join(format!(
        ".lkit-mirror-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(&temp)?;
    let write_and_rename = (|| -> Result<(), MirrorError> {
        file.write_all(content)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if let Err(error) = write_and_rename {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// 把备份目录中的文件按相对路径原子写回 `target_root`，保留原文件权限位与存活符号链接。
pub(crate) fn restore_files(dir: &Path, target_root: &Path) -> Result<(), MirrorError> {
    for entry in walk_files(dir)? {
        let relative = entry.strip_prefix(dir).unwrap_or(&entry);
        let target = target_root.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mode = fs::metadata(&entry)?.permissions().mode() & 0o7777;
        let bytes = fs::read(&entry)?;
        match fs::symlink_metadata(&target) {
            Ok(link_meta) if link_meta.file_type().is_symlink() => match fs::metadata(&target) {
                Ok(resolved_meta) if resolved_meta.is_file() => {
                    if (resolved_meta.permissions().mode() & 0o7777) == mode
                        && fs::read(&target).is_ok_and(|current| current == bytes)
                    {
                        continue;
                    }
                    let resolved_path = fs::canonicalize(&target)?;
                    write_atomic_bytes(&resolved_path, &bytes, mode)?;
                }
                Ok(_) => {
                    return Err(MirrorError::Message(format!(
                        "refusing to overwrite symlink targeting non-regular file: {}",
                        target.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    write_atomic_bytes(&target, &bytes, mode)?;
                }
                Err(error) => return Err(error.into()),
            },
            Ok(meta) if meta.is_file() => {
                if (meta.permissions().mode() & 0o7777) == mode
                    && fs::read(&target).is_ok_and(|current| current == bytes)
                {
                    continue;
                }
                write_atomic_bytes(&target, &bytes, mode)?;
            }
            Ok(_) => {
                return Err(MirrorError::Message(format!(
                    "refusing to overwrite non-regular file: {}",
                    target.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_atomic_bytes(&target, &bytes, mode)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// 把备份文件写回根目录（apply 失败时回滚），成功后删除备份。
pub(crate) fn rollback(backup_path: &Path) -> Result<(), MirrorError> {
    restore_files(backup_path, &paths().restore_root)?;
    fs::remove_dir_all(backup_path)?;
    Ok(())
}

/// 递归收集目录下全部文件（排序，保持确定性）。
pub(crate) fn walk_files(dir: &Path) -> Result<Vec<PathBuf>, MirrorError> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_url_boundary_characters() {
        for boundary in ['/', ' ', '\t', '\n', '?', '#'] {
            assert!(is_boundary(boundary));
        }
        for non_boundary in ['a', 'Z', '9', '.', '-'] {
            assert!(!is_boundary(non_boundary));
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lkit-mirror-common-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn has_mirror_temp_files(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(".lkit-mirror-") && name.ends_with(".tmp")
            })
    }

    #[test]
    fn write_atomic_preserves_exact_permissions_and_defaults_new_files_to_0644() {
        let dir = temp_dir("write-atomic-perms");
        let new_file = dir.join("created.repo");
        write_atomic(&new_file, "initial\n").unwrap();
        assert_eq!(fs::read_to_string(&new_file).unwrap(), "initial\n");
        assert_eq!(
            fs::metadata(&new_file).unwrap().permissions().mode() & 0o7777,
            0o644
        );

        // Exercises modes that would otherwise be masked by common umasks (0022, 0002, 0077)
        // as well as read-only target replacement, without mutating process-wide umask.
        for mode in [0o600, 0o640, 0o644, 0o664, 0o666, 0o444] {
            let file = dir.join(format!("mode-{mode:04o}.list"));
            fs::write(&file, "before\n").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            write_atomic(&file, "after\n").unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
                mode,
                "expected exact mode {mode:04o}"
            );
        }
        assert!(!has_mirror_temp_files(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_cleans_up_temp_file_on_failure() {
        let dir = temp_dir("write-atomic-cleanup");
        let missing_parent = dir.join("missing/sources.list");
        assert!(write_atomic(&missing_parent, "content\n").is_err());

        // Renaming a regular temp file onto an existing directory fails with EISDIR
        // regardless of uid (root or non-root), verifying temp file removal on error.
        let directory_target = dir.join("existing-dir");
        fs::create_dir_all(&directory_target).unwrap();
        assert!(write_atomic(&directory_target, "content\n").is_err());
        assert!(directory_target.is_dir());
        assert!(
            !has_mirror_temp_files(&dir),
            "failed write_atomic must not leak .lkit-mirror-*.tmp files"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_writes_files_back_atomically_and_preserves_permissions() {
        let backup = temp_dir("restore-backup");
        let target = temp_dir("restore-target");
        fs::create_dir_all(backup.join("etc/apt/sources.list.d")).unwrap();
        let backup_main = backup.join("etc/apt/sources.list");
        let backup_local = backup.join("etc/apt/sources.list.d/local.list");
        fs::write(&backup_main, "official\n").unwrap();
        fs::set_permissions(&backup_main, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(&backup_local, "local\n").unwrap();
        fs::set_permissions(&backup_local, fs::Permissions::from_mode(0o664)).unwrap();

        // Pre-populate a read-only modified target file to verify atomic rename replacement.
        let target_main = target.join("etc/apt/sources.list");
        fs::create_dir_all(target_main.parent().unwrap()).unwrap();
        fs::write(&target_main, "modified\n").unwrap();
        fs::set_permissions(&target_main, fs::Permissions::from_mode(0o444)).unwrap();

        restore_files(&backup, &target).unwrap();
        assert_eq!(fs::read_to_string(&target_main).unwrap(), "official\n");
        assert_eq!(
            fs::metadata(&target_main).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        let target_local = target.join("etc/apt/sources.list.d/local.list");
        assert_eq!(fs::read_to_string(&target_local).unwrap(), "local\n");
        assert_eq!(
            fs::metadata(&target_local).unwrap().permissions().mode() & 0o7777,
            0o664
        );
        assert!(!has_mirror_temp_files(target_main.parent().unwrap()));
        assert!(!has_mirror_temp_files(target_local.parent().unwrap()));
        let _ = fs::remove_dir_all(&backup);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn restore_files_preserves_surviving_symlinks_and_replaces_dangling_ones() {
        use std::os::unix::fs::symlink;

        let backup = temp_dir("restore-symlink-backup");
        let target = temp_dir("restore-symlink-target");
        let external = temp_dir("restore-symlink-external");

        fs::create_dir_all(backup.join("etc/yum.repos.d")).unwrap();
        fs::create_dir_all(target.join("etc/yum.repos.d")).unwrap();

        // 1. Untouched symlink whose target already matches backup bytes and mode.
        let untouched_real = external.join("untouched.repo");
        fs::write(&untouched_real, "[custom]\nbaseurl=https://example.com/\n").unwrap();
        fs::set_permissions(&untouched_real, fs::Permissions::from_mode(0o640)).unwrap();
        let untouched_backup = backup.join("etc/yum.repos.d/untouched.repo");
        fs::copy(&untouched_real, &untouched_backup).unwrap();
        let untouched_link = target.join("etc/yum.repos.d/untouched.repo");
        symlink(&untouched_real, &untouched_link).unwrap();

        // 2. Surviving symlink whose resolved file was modified (content & mode).
        let modified_real = external.join("modified.repo");
        fs::write(&modified_real, "[fedora]\nbaseurl=https://original/\n").unwrap();
        fs::set_permissions(&modified_real, fs::Permissions::from_mode(0o640)).unwrap();
        let modified_backup = backup.join("etc/yum.repos.d/modified.repo");
        fs::copy(&modified_real, &modified_backup).unwrap();
        fs::write(&modified_real, "[fedora]\nbaseurl=https://changed/\n").unwrap();
        fs::set_permissions(&modified_real, fs::Permissions::from_mode(0o600)).unwrap();
        let modified_link = target.join("etc/yum.repos.d/modified.repo");
        symlink(&modified_real, &modified_link).unwrap();

        // 3. Dangling symlink whose target was removed.
        let dangling_backup = backup.join("etc/yum.repos.d/dangling.repo");
        fs::write(&dangling_backup, "[dangling]\nbaseurl=https://restored/\n").unwrap();
        let dangling_link = target.join("etc/yum.repos.d/dangling.repo");
        symlink(external.join("nonexistent.repo"), &dangling_link).unwrap();

        restore_files(&backup, &target).unwrap();

        assert!(
            fs::symlink_metadata(&untouched_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&untouched_link).unwrap(),
            "[custom]\nbaseurl=https://example.com/\n"
        );
        assert_eq!(
            fs::metadata(&untouched_real).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        assert!(
            fs::symlink_metadata(&modified_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&modified_real).unwrap(),
            "[fedora]\nbaseurl=https://original/\n"
        );
        assert_eq!(
            fs::metadata(&modified_real).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        assert!(
            fs::symlink_metadata(&dangling_link)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(&dangling_link).unwrap(),
            "[dangling]\nbaseurl=https://restored/\n"
        );

        // 4. Symlink pointing to a directory must fail closed without replacing the symlink
        // or deleting the backup directory.
        let dir_backup = temp_dir("restore-dir-symlink-backup");
        let dir_target = temp_dir("restore-dir-symlink-target");
        fs::create_dir_all(dir_backup.join("etc/yum.repos.d")).unwrap();
        fs::create_dir_all(dir_target.join("etc/yum.repos.d")).unwrap();
        let dir_backup_entry = dir_backup.join("etc/yum.repos.d/dir-link.repo");
        fs::write(&dir_backup_entry, "[repo]\nbaseurl=https://example.com/\n").unwrap();
        let real_directory = external.join("target-subdir");
        fs::create_dir_all(&real_directory).unwrap();
        let dir_link = dir_target.join("etc/yum.repos.d/dir-link.repo");
        symlink(&real_directory, &dir_link).unwrap();

        assert!(restore_files(&dir_backup, &dir_target).is_err());
        assert!(
            fs::symlink_metadata(&dir_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink to directory must remain intact on error"
        );
        assert!(real_directory.is_dir());
        assert!(
            dir_backup_entry.is_file(),
            "backup entry must remain intact when restore fails"
        );

        let _ = fs::remove_dir_all(&dir_backup);
        let _ = fs::remove_dir_all(&dir_target);
        let _ = fs::remove_dir_all(&backup);
        let _ = fs::remove_dir_all(&target);
        let _ = fs::remove_dir_all(&external);
    }
}
