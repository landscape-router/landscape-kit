//! All local ID lookups are relative to the same opened backups directory.
use super::lkb::backup_id_format_ok;
use crate::deployment::{layout, plan::InstallError};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(crate) struct BackupDir(File);

impl BackupDir {
    pub(crate) fn open() -> io::Result<Self> {
        let fd = fs::open(
            layout::territory_backups_dir(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(fd.into()))
    }

    pub(crate) fn entries(&self) -> io::Result<Dir> {
        Ok(Dir::read_from(&self.0)?)
    }

    pub(crate) fn open_id(&self, id: &str) -> Result<(File, u64), InstallError> {
        if !backup_id_format_ok(id) {
            return Err(InstallError::InvalidBackup("invalid backup ID".into()));
        }
        let name = format!("{id}.lkb");
        let path = layout::territory_backups_dir().join(&name);
        // Skip special files before opening. Check the opened file again so
        // permissions, length and contents all refer to the same inode.
        let stat =
            fs::statat(&self.0, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        validate(
            &path,
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile,
            stat.st_uid,
            stat.st_mode,
        )?;
        let fd = fs::openat(
            &self.0,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let file = File::from(fd);
        let meta = file.metadata()?;
        validate_metadata(&path, &meta)?;
        Ok((file, meta.len()))
    }

    pub(crate) fn remove_id(&self, id: &str) -> Result<(), InstallError> {
        self.open_id(id)?;
        fs::unlinkat(&self.0, format!("{id}.lkb"), AtFlags::empty()).map_err(io::Error::from)?;
        Ok(())
    }
}

/// Resolve parent aliases while keeping the final component for O_NOFOLLOW.
pub(crate) fn external_path(path: &Path) -> Result<std::path::PathBuf, InstallError> {
    // Path::file_name ignores trailing separators and "/.", both of which
    // require a directory. Reject them before rebuilding the file path.
    let raw = path.as_os_str().as_encoded_bytes();
    let name = path
        .file_name()
        .filter(|_| !raw.ends_with(b"/") && !raw.ends_with(b"/."))
        .ok_or_else(|| InstallError::ParameterUsage("expected a backup file".into()))?;
    let absolute = std::path::absolute(path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| InstallError::ParameterUsage("expected a backup file".into()))?
        .canonicalize()?;
    let managed = layout::territory_backups_dir();
    if parent.starts_with(&managed)
        || managed
            .canonicalize()
            .is_ok_and(|dir| parent.starts_with(dir))
    {
        return Err(InstallError::ParameterUsage("managed backups require --backup <ID>, use a separate file outside the backup directory".into()));
    }
    Ok(parent.join(name))
}

pub(crate) fn validate_metadata(
    path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<(), InstallError> {
    validate(path, metadata.is_file(), metadata.uid(), metadata.mode())
}

fn validate(path: &Path, regular: bool, owner: u32, mode: u32) -> Result<(), InstallError> {
    if !regular {
        return Err(InstallError::InvalidBackup(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let uid = unsafe { libc::geteuid() };
    if owner != uid {
        return Err(InstallError::InvalidBackup(format!(
            "{} must be owned by uid {uid}",
            path.display()
        )));
    }
    let mode = mode & 0o777;
    if mode & !0o600 != 0 {
        return Err(InstallError::InvalidBackup(format!(
            "{} must not be broader than 0600",
            path.display()
        )));
    }
    Ok(())
}
