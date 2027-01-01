use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::plan::InstallError;

pub(crate) const RESOLV_CONF: &str = "/etc/resolv.conf";
pub(crate) const MAX_RESOLV_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum FileType {
    Regular,
    Symlink,
    Missing,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct ResolvMetadata {
    pub schema_version: u64,
    pub path: String,
    pub file_type: FileType,
    pub symlink_target: Option<String>,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub content_saved: bool,
    pub captured_at: chrono::DateTime<Utc>,
}

/// 备份 `source` 到 `backup_dir`(形如 `backups/<tx-id>/host/resolv.conf`),
/// 写入 `metadata.json`;普通文件同时保存 `content`。
pub(crate) fn backup(source: &Path, backup_dir: &Path) -> Result<ResolvMetadata, InstallError> {
    let (metadata, content) = capture_with_content(source)?;
    ensure_backup_dir(backup_dir)?;
    if let Some(bytes) = &content {
        write_atomic(&backup_dir.join("content"), bytes, 0o600)?;
    }
    let metadata_json = serde_json::to_vec_pretty(&metadata).map_err(InstallError::StateWrite)?;
    write_atomic(&backup_dir.join("metadata.json"), &metadata_json, 0o600)?;
    if content.is_none() {
        match std::fs::remove_file(backup_dir.join("content")) {
            Ok(()) => sync_dir(backup_dir)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(InstallError::Io(error)),
        }
    }
    Ok(metadata)
}

fn strip_trailing_slash(path: &Path) -> Result<PathBuf, InstallError> {
    match path.file_name() {
        Some(name) => Ok(parent_dir(path)?.join(name)),
        None => Ok(path.to_path_buf()),
    }
}

fn not_directory(path: &Path) -> InstallError {
    resolv_backup(format!("{} is not a directory", path.display()))
}

fn create_private_dir_and_sync_parent(dir: &Path) -> Result<(), InstallError> {
    let parent = parent_dir(dir)?;
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {
            let dir_file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(dir)
                .map_err(|error| {
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        not_directory(dir)
                    } else {
                        InstallError::Io(error)
                    }
                })?;
            dir_file
                .set_permissions(Permissions::from_mode(0o700))
                .map_err(InstallError::Io)?;
            sync_dir(parent)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let stat = std::fs::symlink_metadata(dir).map_err(InstallError::Io)?;
            if stat.file_type().is_dir() {
                Ok(())
            } else {
                Err(not_directory(dir))
            }
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn ensure_backup_dir(backup_dir: &Path) -> Result<(), InstallError> {
    let clean_target = strip_trailing_slash(backup_dir)?;
    let mut missing = Vec::new();
    let mut cursor = clean_target;
    loop {
        match std::fs::symlink_metadata(&cursor) {
            Ok(stat) if stat.file_type().is_dir() => break,
            Ok(stat)
                if !missing.is_empty()
                    && stat.file_type().is_symlink()
                    && std::fs::metadata(&cursor).is_ok_and(|target| target.is_dir()) =>
            {
                break;
            }
            Ok(_) => return Err(not_directory(&cursor)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = parent_dir(&cursor)?.to_path_buf();
                let next = strip_trailing_slash(&parent)?;
                if next == cursor {
                    return Err(InstallError::Io(error));
                }
                missing.push(cursor);
                cursor = next;
            }
            Err(error) => return Err(InstallError::Io(error)),
        }
    }
    for dir in missing.iter().rev() {
        create_private_dir_and_sync_parent(dir)?;
    }
    Ok(())
}

fn unsupported_source_type(path: &Path) -> InstallError {
    resolv_backup(format!(
        "{} is a directory, device, or other unsupported type",
        path.display()
    ))
}

fn not_regular_file(path: &Path) -> InstallError {
    resolv_backup(format!("{} is not a regular file", path.display()))
}

fn capture_with_content(source: &Path) -> Result<(ResolvMetadata, Option<Vec<u8>>), InstallError> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)
    {
        Ok(file) => {
            let (stat, content) = read_opened_regular(source, file, unsupported_source_type)?;
            let metadata = ResolvMetadata {
                schema_version: 1,
                path: source.display().to_string(),
                file_type: FileType::Regular,
                symlink_target: None,
                mode: stat.mode() & 0o7777,
                uid: stat.uid(),
                gid: stat.gid(),
                content_saved: true,
                captured_at: Utc::now(),
            };
            Ok((metadata, Some(content)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
            ResolvMetadata {
                schema_version: 1,
                path: source.display().to_string(),
                file_type: FileType::Missing,
                symlink_target: None,
                mode: 0,
                uid: 0,
                gid: 0,
                content_saved: false,
                captured_at: Utc::now(),
            },
            None,
        )),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            let target = std::fs::read_link(source).map_err(InstallError::Io)?;
            let target_str = target.to_str().ok_or_else(|| {
                resolv_backup(format!(
                    "{} symlink target is not valid UTF-8",
                    source.display()
                ))
            })?;
            Ok((
                ResolvMetadata {
                    schema_version: 1,
                    path: source.display().to_string(),
                    file_type: FileType::Symlink,
                    symlink_target: Some(target_str.to_owned()),
                    mode: 0,
                    uid: 0,
                    gid: 0,
                    content_saved: false,
                    captured_at: Utc::now(),
                },
                None,
            ))
        }
        Err(error) => {
            if let Ok(stat) = std::fs::symlink_metadata(source)
                && !stat.file_type().is_file()
                && !stat.file_type().is_symlink()
            {
                return Err(unsupported_source_type(source));
            }
            Err(InstallError::Io(error))
        }
    }
}

fn read_opened_regular(
    path: &Path,
    file: File,
    non_regular_err: fn(&Path) -> InstallError,
) -> Result<(Metadata, Vec<u8>), InstallError> {
    let opened = file.metadata().map_err(InstallError::Io)?;
    if !opened.file_type().is_file() {
        return Err(non_regular_err(path));
    }
    if opened.len() > MAX_RESOLV_BYTES {
        return Err(resolv_backup(format!(
            "{} exceeds the {} byte limit",
            path.display(),
            MAX_RESOLV_BYTES
        )));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(opened.len()).unwrap_or(0));
    file.take(MAX_RESOLV_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(InstallError::Io)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_RESOLV_BYTES {
        return Err(resolv_backup(format!(
            "{} exceeds the {} byte limit",
            path.display(),
            MAX_RESOLV_BYTES
        )));
    }
    Ok((opened, bytes))
}

fn read_regular_limited(path: &Path) -> Result<(Metadata, Vec<u8>), InstallError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                not_regular_file(path)
            } else {
                InstallError::Io(error)
            }
        })?;
    read_opened_regular(path, file, not_regular_file)
}

fn read_limited(path: &Path) -> Result<Vec<u8>, InstallError> {
    read_regular_limited(path).map(|(_, bytes)| bytes)
}

fn regular_matches_backup(
    source: &Path,
    expected_mode: u32,
    expected_uid: u32,
    expected_gid: u32,
    expected_content: &[u8],
) -> Result<bool, InstallError> {
    match read_regular_limited(source) {
        Ok((stat, existing)) => Ok((stat.mode() & 0o7777) == expected_mode
            && stat.uid() == expected_uid
            && stat.gid() == expected_gid
            && existing == expected_content),
        Err(InstallError::ResolvBackup(_)) => Ok(false),
        Err(InstallError::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::IsADirectory
            ) || matches!(
                error.raw_os_error(),
                Some(libc::ELOOP | libc::ENXIO | libc::EOPNOTSUPP)
            ) =>
        {
            Ok(false)
        }
        Err(other) => Err(other),
    }
}

fn parent_dir(path: &Path) -> Result<&Path, InstallError> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(resolv_backup(format!(
            "{} has no parent directory",
            path.display()
        ))),
    }
}

fn temp_path(target: &Path) -> Result<PathBuf, InstallError> {
    let parent = parent_dir(target)?;
    let file_name = target
        .file_name()
        .ok_or_else(|| resolv_backup(format!("{} has no file name", target.display())))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    Ok(parent.join(tmp_name))
}

fn sync_dir(dir: &Path) -> Result<(), InstallError> {
    File::open(dir)
        .and_then(|directory| directory.sync_all())
        .map_err(InstallError::Io)
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InstallError> {
    write_atomic_owned(path, bytes, mode, None)
}

fn write_atomic_owned(
    target: &Path,
    bytes: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> Result<(), InstallError> {
    let mode = mode & 0o7777;
    let parent = parent_dir(target)?;
    let tmp = temp_path(target)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    let write_and_rename = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        if let Some((uid, gid)) = owner {
            // SAFETY: `file` holds a valid open file descriptor for the duration of this call.
            let rc = unsafe { libc::fchown(file.as_raw_fd(), uid, gid) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if mode & 0o6000 != 0 {
                file.set_permissions(Permissions::from_mode(mode))?;
            }
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, target)
    })();
    if let Err(error) = write_and_rename {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    sync_dir(parent)
}

fn atomic_symlink(target: &Path, dest: &Path) -> Result<(), InstallError> {
    let parent = parent_dir(dest)?;
    let tmp = temp_path(dest)?;
    std::os::unix::fs::symlink(target, &tmp).map_err(InstallError::Io)?;
    if let Err(error) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    sync_dir(parent)
}

/// 按 `metadata.json` 恢复 `source` 的原始状态:若当前状态已与备份一致则跳过修改;
/// 否则普通文件恢复内容/权限/所有者,软链接恢复目标,原本不存在时删除本次产生的文件,
/// 全部使用原子替换并同步父目录。
pub(crate) fn restore(source: &Path, backup_dir: &Path) -> Result<(), InstallError> {
    restore_inner(source, backup_dir, true)
}

pub(crate) fn validate_restore(source: &Path, backup_dir: &Path) -> Result<(), InstallError> {
    restore_inner(source, backup_dir, false)
}

fn restore_inner(source: &Path, backup_dir: &Path, apply: bool) -> Result<(), InstallError> {
    let dir_stat = std::fs::symlink_metadata(backup_dir).map_err(InstallError::Io)?;
    if !dir_stat.file_type().is_dir() {
        return Err(resolv_backup(format!(
            "{} is not a backup directory",
            backup_dir.display()
        )));
    }
    let bytes = read_limited(&backup_dir.join("metadata.json"))?;
    let metadata: ResolvMetadata = serde_json::from_slice(&bytes).map_err(|error| {
        InstallError::ResolvBackup(format!(
            "{} is not valid backup metadata: {error}",
            backup_dir.display()
        ))
    })?;
    if metadata.schema_version != 1 {
        return Err(resolv_backup(format!(
            "unsupported metadata schema version {}",
            metadata.schema_version
        )));
    }
    match metadata.file_type {
        FileType::Missing => {
            let stat = match std::fs::symlink_metadata(source) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(InstallError::Io(error)),
            };
            if stat.file_type().is_dir() {
                return Err(resolv_backup(format!(
                    "refusing to remove directory {}",
                    source.display()
                )));
            }
            if !apply {
                return Ok(());
            }
            let parent = parent_dir(source)?;
            match std::fs::remove_file(source) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(InstallError::Io(error)),
            }
            sync_dir(parent)?;
        }
        FileType::Symlink => {
            let target = metadata
                .symlink_target
                .as_deref()
                .filter(|target| !target.is_empty())
                .ok_or_else(|| resolv_backup("symlink backup is missing symlink_target".into()))?;
            match std::fs::symlink_metadata(source) {
                Ok(stat) if stat.file_type().is_symlink() => {
                    if std::fs::read_link(source)
                        .map_err(InstallError::Io)?
                        .as_os_str()
                        == OsStr::new(target)
                    {
                        return Ok(());
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(InstallError::Io(error)),
            }
            if apply {
                atomic_symlink(Path::new(target), source)?;
            }
        }
        FileType::Regular => {
            let content = match metadata.content_saved {
                true => read_limited(&backup_dir.join("content")).map_err(|error| match error {
                    InstallError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
                        resolv_backup(format!(
                            "{} is missing backed-up content",
                            backup_dir.display()
                        ))
                    }
                    other => other,
                })?,
                false => Vec::new(),
            };
            if !apply {
                return Ok(());
            }
            let expected_mode = metadata.mode & 0o7777;
            if regular_matches_backup(source, expected_mode, metadata.uid, metadata.gid, &content)?
            {
                return Ok(());
            }
            write_atomic_owned(
                source,
                &content,
                expected_mode,
                Some((metadata.uid, metadata.gid)),
            )?;
        }
    }
    Ok(())
}

fn resolv_backup(reason: String) -> InstallError {
    InstallError::ResolvBackup(reason)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("lkit-resolv-test-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ReadOnlyDirGuard<'a>(&'a Path);

    impl<'a> ReadOnlyDirGuard<'a> {
        fn new(dir: &'a Path) -> Self {
            std::fs::set_permissions(dir, Permissions::from_mode(0o555)).unwrap();
            Self(dir)
        }
    }

    impl Drop for ReadOnlyDirGuard<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn round_trips_regular_file() {
        let dir = TempDir::new("regular");
        let source = dir.path().join("resolv.conf");
        std::fs::write(&source, b"nameserver 127.0.0.1\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o644)).unwrap();
        let backup_dir = dir.path().join("backup");
        let metadata = backup(&source, &backup_dir).unwrap();
        assert_eq!(metadata.file_type, FileType::Regular);
        assert!(metadata.content_saved);
        assert!(backup_dir.join("content").is_file());
        assert_eq!(
            std::fs::symlink_metadata(&backup_dir).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(backup_dir.join("metadata.json"))
                .unwrap()
                .mode()
                & 0o7777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(backup_dir.join("content"))
                .unwrap()
                .mode()
                & 0o7777,
            0o600
        );

        std::fs::write(&source, b"nameserver 8.8.8.8\n").unwrap();
        validate_restore(&source, &backup_dir).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 8.8.8.8\n");
        restore(&source, &backup_dir).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 127.0.0.1\n");
        let mode = std::fs::metadata(&source).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o644);
    }

    #[test]
    fn round_trips_symlink() {
        let dir = TempDir::new("symlink");
        let source = dir.path().join("resolv.conf");
        std::os::unix::fs::symlink("../run/systemd/resolve/stub-resolv.conf", &source).unwrap();
        let backup_dir = dir.path().join("backup");
        let metadata = backup(&source, &backup_dir).unwrap();
        assert_eq!(metadata.file_type, FileType::Symlink);
        assert_eq!(
            metadata.symlink_target.as_deref(),
            Some("../run/systemd/resolve/stub-resolv.conf")
        );

        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, b"changed\n").unwrap();
        restore(&source, &backup_dir).unwrap();
        assert_eq!(
            std::fs::read_link(&source).unwrap().as_os_str(),
            OsStr::new("../run/systemd/resolve/stub-resolv.conf")
        );
    }

    #[test]
    fn round_trips_missing() {
        let dir = TempDir::new("missing");
        let source = dir.path().join("resolv.conf");
        let backup_dir = dir.path().join("backup");
        let metadata = backup(&source, &backup_dir).unwrap();
        assert_eq!(metadata.file_type, FileType::Missing);

        std::fs::write(&source, b"created later\n").unwrap();
        restore(&source, &backup_dir).unwrap();
        assert!(!source.exists());
    }

    #[test]
    fn rejects_directories_and_oversize() {
        let dir = TempDir::new("invalid");
        let source = dir.path().join("resolv.conf");
        std::fs::create_dir_all(&source).unwrap();
        assert!(backup(&source, &dir.path().join("b1")).is_err());

        std::fs::remove_dir_all(&source).unwrap();
        std::fs::write(&source, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(backup(&source, &dir.path().join("b2")).is_err());
    }

    #[test]
    fn restore_rejects_corrupted_metadata() {
        let dir = TempDir::new("corrupt");
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("metadata.json"), b"not json").unwrap();
        assert!(validate_restore(&dir.path().join("resolv.conf"), &backup_dir).is_err());
        assert!(matches!(
            restore(&dir.path().join("resolv.conf"), &backup_dir),
            Err(InstallError::ResolvBackup(_))
        ));
    }

    #[test]
    fn restore_skips_unchanged_regular_file_preserving_inode() {
        let dir = TempDir::new("unchanged-regular");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let source = etc.join("resolv.conf");
        std::fs::write(&source, b"nameserver 1.1.1.1\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o644)).unwrap();

        let backup_dir = dir.path().join("backup");
        backup(&source, &backup_dir).unwrap();
        let ino_before = std::fs::symlink_metadata(&source).unwrap().ino();

        {
            let _ro = ReadOnlyDirGuard::new(&etc);
            restore(&source, &backup_dir).unwrap();
        }

        let stat_after = std::fs::symlink_metadata(&source).unwrap();
        assert_eq!(stat_after.ino(), ino_before);
        assert_eq!(stat_after.mode() & 0o7777, 0o644);
    }

    #[test]
    fn restore_skips_unchanged_symlink_preserving_inode() {
        let dir = TempDir::new("unchanged-symlink");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let source = etc.join("resolv.conf");
        std::os::unix::fs::symlink("../run/systemd/resolve/stub-resolv.conf", &source).unwrap();

        let backup_dir = dir.path().join("backup");
        backup(&source, &backup_dir).unwrap();
        let ino_before = std::fs::symlink_metadata(&source).unwrap().ino();

        {
            let _ro = ReadOnlyDirGuard::new(&etc);
            restore(&source, &backup_dir).unwrap();
        }

        let stat_after = std::fs::symlink_metadata(&source).unwrap();
        assert!(stat_after.file_type().is_symlink());
        assert_eq!(stat_after.ino(), ino_before);

        // A changed symlink target is still atomically replaced.
        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink("../run/resolvconf/resolv.conf", &source).unwrap();
        restore(&source, &backup_dir).unwrap();
        assert_eq!(
            std::fs::read_link(&source).unwrap().as_os_str(),
            OsStr::new("../run/systemd/resolve/stub-resolv.conf")
        );
    }

    #[test]
    fn restore_replaces_symlink_differing_only_by_trailing_slash() {
        let dir = TempDir::new("symlink-trailing-slash");
        let source = dir.path().join("resolv.conf");
        std::os::unix::fs::symlink("../run/resolv.conf", &source).unwrap();

        let backup_dir = dir.path().join("backup");
        backup(&source, &backup_dir).unwrap();

        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink("../run/resolv.conf/", &source).unwrap();
        let trailing_ino = std::fs::symlink_metadata(&source).unwrap().ino();

        restore(&source, &backup_dir).unwrap();
        let restored_stat = std::fs::symlink_metadata(&source).unwrap();
        assert!(restored_stat.file_type().is_symlink());
        assert_ne!(restored_stat.ino(), trailing_ino);
        assert_eq!(
            std::fs::read_link(&source).unwrap().as_os_str(),
            OsStr::new("../run/resolv.conf")
        );
    }

    #[test]
    fn restore_skips_unchanged_missing_and_refuses_directory_removal() {
        let dir = TempDir::new("unchanged-missing");
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let source = etc.join("resolv.conf");

        let backup_dir = dir.path().join("backup");
        backup(&source, &backup_dir).unwrap();

        {
            let _ro = ReadOnlyDirGuard::new(&etc);
            restore(&source, &backup_dir).unwrap();
        }
        assert_eq!(
            std::fs::symlink_metadata(&source).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );

        // If a directory now occupies `source`, restore fails closed without removing it.
        std::fs::create_dir(&source).unwrap();
        assert!(matches!(
            restore(&source, &backup_dir),
            Err(InstallError::ResolvBackup(_))
        ));
        assert!(std::fs::symlink_metadata(&source).unwrap().is_dir());
    }

    #[test]
    fn restore_replaces_changed_regular_content_mode_or_type_with_exact_mode() {
        let dir = TempDir::new("changed-regular");
        let source = dir.path().join("resolv.conf");
        std::fs::write(&source, b"nameserver 9.9.9.9\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o644)).unwrap();

        let backup_dir = dir.path().join("backup");
        let metadata = backup(&source, &backup_dir).unwrap();
        assert_eq!(metadata.mode, 0o644);

        // Mode-only drift triggers atomic replacement and restores exact 0o644 regardless of umask.
        let ino_before_mode_fix = std::fs::symlink_metadata(&source).unwrap().ino();
        std::fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
        restore(&source, &backup_dir).unwrap();
        let stat_after_mode_fix = std::fs::symlink_metadata(&source).unwrap();
        assert_ne!(stat_after_mode_fix.ino(), ino_before_mode_fix);
        assert_eq!(stat_after_mode_fix.mode() & 0o7777, 0o644);
        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 9.9.9.9\n");

        // Content drift with narrower mode restores both exact bytes and 0o644 mode.
        std::fs::write(&source, b"nameserver 8.8.4.4\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
        restore(&source, &backup_dir).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 9.9.9.9\n");
        assert_eq!(
            std::fs::symlink_metadata(&source).unwrap().mode() & 0o7777,
            0o644
        );

        // Oversize `source` is cleanly replaced rather than aborting restore.
        std::fs::write(&source, vec![b'x'; MAX_RESOLV_BYTES as usize + 1]).unwrap();
        restore(&source, &backup_dir).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 9.9.9.9\n");

        // Symlink pointing to identical content is still replaced with a real regular file.
        let decoy = dir.path().join("decoy");
        std::fs::write(&decoy, b"nameserver 9.9.9.9\n").unwrap();
        std::fs::set_permissions(&decoy, Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink(&decoy, &source).unwrap();
        restore(&source, &backup_dir).unwrap();
        assert!(
            std::fs::symlink_metadata(&source)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(std::fs::read(&decoy).unwrap(), b"nameserver 9.9.9.9\n");
    }

    #[test]
    fn backup_creates_nested_dirs_with_0700_and_preserves_prior_backup_on_write_failure() {
        let dir = TempDir::new("nested-backup-dirs");
        let existing_root = dir.path().join("existing");
        std::fs::create_dir_all(&existing_root).unwrap();
        std::fs::set_permissions(&existing_root, Permissions::from_mode(0o755)).unwrap();

        let source = dir.path().join("resolv.conf");
        std::fs::write(&source, b"nameserver 1.1.1.1\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o644)).unwrap();

        let backup_dir = existing_root.join("backups/tx-01/host/resolv.conf");
        backup(&source, &backup_dir).unwrap();

        assert_eq!(
            std::fs::symlink_metadata(&existing_root).unwrap().mode() & 0o7777,
            0o755
        );
        for created in [
            existing_root.join("backups"),
            existing_root.join("backups/tx-01"),
            existing_root.join("backups/tx-01/host"),
            backup_dir.clone(),
        ] {
            assert_eq!(
                std::fs::symlink_metadata(&created).unwrap().mode() & 0o7777,
                0o700,
                "expected 0o700 on {}",
                created.display()
            );
        }

        // If publishing new non-regular `metadata.json` fails, prior `content` is not removed early.
        std::fs::remove_file(&source).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            {
                let _ro = ReadOnlyDirGuard::new(&backup_dir);
                assert!(backup(&source, &backup_dir).is_err());
            }
            std::fs::set_permissions(&backup_dir, Permissions::from_mode(0o700)).unwrap();
            assert!(backup_dir.join("content").is_file());
            restore(&source, &backup_dir).unwrap();
            assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 1.1.1.1\n");
            std::fs::remove_file(&source).unwrap();
        }

        // Once new non-regular `metadata.json` succeeds, stale `content` is removed afterward.
        let missing_meta = backup(&source, &backup_dir).unwrap();
        assert_eq!(missing_meta.file_type, FileType::Missing);
        assert!(!backup_dir.join("content").exists());
    }

    #[test]
    fn preexisting_legacy_tmp_symlinks_are_never_followed_or_clobbered() {
        let dir = TempDir::new("legacy-tmp-symlink");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"do-not-clobber\n").unwrap();

        let etc = dir.path().join("etc");
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&backup_dir).unwrap();

        let source = etc.join("resolv.conf");
        std::fs::write(&source, b"nameserver 1.0.0.1\n").unwrap();
        std::fs::set_permissions(&source, Permissions::from_mode(0o644)).unwrap();

        let pid = std::process::id();
        let legacy_paths = [
            source.with_extension(format!("{pid}.tmp")),
            source.with_extension(format!("tmp.{pid}")),
            backup_dir
                .join("metadata.json")
                .with_extension(format!("{pid}.tmp")),
            backup_dir
                .join("content")
                .with_extension(format!("{pid}.tmp")),
        ];
        for legacy in &legacy_paths {
            std::os::unix::fs::symlink(&victim, legacy).unwrap();
        }

        backup(&source, &backup_dir).unwrap();
        std::fs::write(&source, b"mutated\n").unwrap();
        restore(&source, &backup_dir).unwrap();

        assert_eq!(std::fs::read(&source).unwrap(), b"nameserver 1.0.0.1\n");
        assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-clobber\n");

        // Symlink restore also leaves legacy `.tmp` paths untouched instead of unlinking them.
        std::fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink("../run/systemd/resolve/stub-resolv.conf", &source).unwrap();
        let symlink_backup = dir.path().join("backup-symlink");
        backup(&source, &symlink_backup).unwrap();
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, b"regular-again\n").unwrap();
        restore(&source, &symlink_backup).unwrap();
        assert_eq!(
            std::fs::read_link(&source).unwrap().as_os_str(),
            OsStr::new("../run/systemd/resolve/stub-resolv.conf")
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-clobber\n");
        for legacy in &legacy_paths {
            assert!(
                std::fs::symlink_metadata(legacy)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    fn failed_restore_cleans_up_temp_files() {
        let dir = TempDir::new("cleanup-on-error");

        // Regular file backup failing on rename onto an existing directory (`EISDIR`).
        let etc_regular = dir.path().join("etc-regular");
        std::fs::create_dir_all(&etc_regular).unwrap();
        let regular_source = etc_regular.join("resolv.conf");
        std::fs::write(&regular_source, b"nameserver 127.0.0.53\n").unwrap();
        let regular_backup = dir.path().join("backup-regular");
        backup(&regular_source, &regular_backup).unwrap();

        std::fs::remove_file(&regular_source).unwrap();
        std::fs::create_dir(&regular_source).unwrap();
        assert!(restore(&regular_source, &regular_backup).is_err());
        let remaining_regular: Vec<_> = std::fs::read_dir(&etc_regular)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(remaining_regular, vec![OsString::from("resolv.conf")]);

        // Symlink backup failing on rename onto an existing directory (`EISDIR`).
        let etc_symlink = dir.path().join("etc-symlink");
        std::fs::create_dir_all(&etc_symlink).unwrap();
        let symlink_source = etc_symlink.join("resolv.conf");
        std::os::unix::fs::symlink("../run/systemd/resolve/stub-resolv.conf", &symlink_source)
            .unwrap();
        let symlink_backup = dir.path().join("backup-symlink");
        backup(&symlink_source, &symlink_backup).unwrap();

        std::fs::remove_file(&symlink_source).unwrap();
        std::fs::create_dir(&symlink_source).unwrap();
        assert!(restore(&symlink_source, &symlink_backup).is_err());
        let remaining_symlink: Vec<_> = std::fs::read_dir(&etc_symlink)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(remaining_symlink, vec![OsString::from("resolv.conf")]);
    }

    #[test]
    fn read_limited_and_restore_enforce_regular_file_and_size_bounds() {
        let dir = TempDir::new("limits-and-symlinks");

        let exact = dir.path().join("exact");
        std::fs::write(&exact, vec![b'a'; MAX_RESOLV_BYTES as usize]).unwrap();
        assert_eq!(
            read_limited(&exact).unwrap().len(),
            MAX_RESOLV_BYTES as usize
        );

        let oversize = dir.path().join("oversize");
        std::fs::write(&oversize, vec![b'a'; MAX_RESOLV_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            read_limited(&oversize),
            Err(InstallError::ResolvBackup(_))
        ));

        let target = dir.path().join("target");
        std::fs::write(&target, b"nameserver 127.0.0.1\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            read_limited(&link),
            Err(InstallError::ResolvBackup(_))
        ));

        // Corrupting `backup_dir/content` into a symlink or deleting it fails closed.
        let source = dir.path().join("resolv.conf");
        std::fs::write(&source, b"nameserver 127.0.0.1\n").unwrap();
        let backup_dir = dir.path().join("backup");
        backup(&source, &backup_dir).unwrap();

        let content_path = backup_dir.join("content");
        std::fs::remove_file(&content_path).unwrap();
        assert!(matches!(
            restore(&source, &backup_dir),
            Err(InstallError::ResolvBackup(_))
        ));

        std::os::unix::fs::symlink(&target, &content_path).unwrap();
        assert!(matches!(
            restore(&source, &backup_dir),
            Err(InstallError::ResolvBackup(_))
        ));
    }
}
