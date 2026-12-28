//! Persistent Noise identity of this Flare device.
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path};

use crate::deployment::layout;
use landscape_terrain_proto::protocol::v6;
use zeroize::Zeroizing;

fn protected_file(path: &Path, max: u64, owner: u32) -> io::Result<Zeroizing<Vec<u8>>> {
    // A trusted final inode alone is insufficient when a parent can be replaced.
    for parent in path.ancestors().skip(1) {
        let directory = fs::symlink_metadata(parent)?;
        let trusted_owner = directory.uid() == 0 || directory.uid() == owner;
        let protected_entries = directory.mode() & 0o022 == 0 || directory.mode() & 0o1000 != 0;
        if !directory.is_dir() || !trusted_owner || !protected_entries {
            return Err(io::Error::other("untrusted identity directory"));
        }
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("untrusted identity file"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    (&mut file).take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other("identity file too large"));
    }
    Ok(bytes)
}

fn read_identity(path: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
    read_identity_owned(path, 0)
}

fn read_identity_owned(path: &Path, owner: u32) -> io::Result<Zeroizing<[u8; 32]>> {
    let raw = protected_file(path, 32, owner)?;
    Ok(Zeroizing::new(
        raw.as_slice()
            .try_into()
            .map_err(|_| io::Error::other("invalid Flare identity"))?,
    ))
}

fn open_dir_at(parent: Option<&OwnedFd>, name: &CString) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = match parent {
        Some(dir) => unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) },
        None => unsafe { libc::open(name.as_ptr(), flags) },
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_fd(fd: &OwnedFd) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stat.assume_init() })
}

fn check_trusted_dir_fd(fd: &OwnedFd, owner: u32) -> io::Result<()> {
    let st = fstat_fd(fd)?;
    let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let trusted_owner = st.st_uid == 0 || st.st_uid == owner;
    let protected_entries = (st.st_mode & 0o022) == 0 || (st.st_mode & 0o1000) != 0;
    if !is_dir || !trusted_owner || !protected_entries {
        return Err(io::Error::other("untrusted identity directory"));
    }
    Ok(())
}

/// Create `path` (and any missing parents) component-by-component using
/// `O_DIRECTORY | O_NOFOLLOW` descriptors. Newly created directories receive
/// explicit `0700` permissions via `fchmod`; pre-existing directories are
/// validated for trust and never chmodded.
fn ensure_private_dir(path: &Path, owner: u32) -> io::Result<()> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path must be absolute",
        ));
    }
    let root_name = CString::new("/").expect("static slash");
    let mut cur = open_dir_at(None, &root_name)?;
    check_trusted_dir_fd(&cur, owner)?;

    let euid = unsafe { libc::geteuid() };
    for component in components {
        let name = match component {
            Component::Normal(part) => CString::new(part.as_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "interior NUL in directory path",
                )
            })?,
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid component in directory path",
                ));
            }
        };
        let mkdir_rc = unsafe { libc::mkdirat(cur.as_raw_fd(), name.as_ptr(), 0o700) };
        let created = if mkdir_rc == 0 {
            true
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                false
            } else {
                return Err(err);
            }
        };
        let child = open_dir_at(Some(&cur), &name)?;
        if created {
            let st = fstat_fd(&child)?;
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != euid {
                return Err(io::Error::other("untrusted identity directory"));
            }
            if unsafe { libc::fchmod(child.as_raw_fd(), 0o700) } < 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            check_trusted_dir_fd(&child, owner)?;
        }
        cur = child;
    }
    Ok(())
}

fn write_identity_file(
    tmp: &Path,
    key: &[u8; 32],
    publish: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)?;
    let result = (|| {
        out.set_permissions(fs::Permissions::from_mode(0o600))?;
        out.write_all(key)?;
        out.sync_all()?;
        publish(tmp)
    })();
    drop(out);
    match result {
        Ok(()) => fs::remove_file(tmp),
        Err(err) => {
            let _ = fs::remove_file(tmp);
            Err(err)
        }
    }
}

pub(crate) fn fingerprint() -> io::Result<String> {
    let private = read_identity(&layout::lkit_territory().join(layout::FLARE_IDENTITY_FILE))?;
    Ok(v6::fingerprint(&v6::public_key(&private)))
}

pub(super) fn identity() -> io::Result<Zeroizing<[u8; 32]>> {
    identity_in(layout::lkit_territory(), &layout::territory_run_dir(), 0)
}

fn identity_in(dir: &Path, staging: &Path, owner: u32) -> io::Result<Zeroizing<[u8; 32]>> {
    ensure_private_dir(dir, owner)?;
    let path = dir.join(layout::FLARE_IDENTITY_FILE);
    match read_identity_owned(&path, owner) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure_private_dir(staging, owner)?;
            let meta = fs::symlink_metadata(staging)?;
            if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "untrusted Flare identity staging directory",
                ));
            }
            let tmp = staging.join(format!(".flare-{}.tmp", uuid::Uuid::now_v7()));
            let key = Zeroizing::new(rand::random::<[u8; 32]>());
            write_identity_file(&tmp, &key, |tmp| match fs::hard_link(tmp, &path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                r => r,
            })?;
            fs::File::open(dir)?.sync_all()?;
        }
        Err(e) => return Err(e),
        Ok(key) => return Ok(key),
    }
    read_identity_owned(&path, owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_creates_private_dirs_and_key_without_modifying_parent() {
        let base = std::env::temp_dir().join(format!("flare-identity-id-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

        let dir = base.join("nested").join("territory");
        let staging = dir.join("run");
        let uid = unsafe { libc::geteuid() };

        let first = identity_in(&dir, &staging, uid).unwrap();
        assert_eq!(
            fs::symlink_metadata(&base).unwrap().mode() & 0o777,
            0o755,
            "pre-existing parent directory permissions must not be changed"
        );
        for created in [base.join("nested"), dir.clone(), staging.clone()] {
            assert_eq!(
                fs::symlink_metadata(&created).unwrap().mode() & 0o777,
                0o700
            );
        }
        let key_path = dir.join(layout::FLARE_IDENTITY_FILE);
        assert_eq!(
            fs::symlink_metadata(&key_path).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);

        let second = identity_in(&dir, &staging, uid).unwrap();
        assert_eq!(*first, *second);

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn identity_rejects_untrusted_staging_and_cleans_up_tmp_on_error() {
        let base =
            std::env::temp_dir().join(format!("flare-identity-err-{}", uuid::Uuid::now_v7()));
        let dir = base.join("territory");
        let staging = dir.join("run");
        fs::create_dir_all(&staging).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o777)).unwrap();

        let uid = unsafe { libc::geteuid() };
        let err = identity_in(&dir, &staging, uid).unwrap_err();
        assert!(err.to_string().contains("untrusted"));
        assert_eq!(
            fs::symlink_metadata(&staging).unwrap().mode() & 0o777,
            0o777,
            "pre-existing untrusted staging directory must not be silently chmodded"
        );

        // Even a sticky world-writable staging directory is rejected for staging.
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o1777)).unwrap();
        let err = identity_in(&dir, &staging, uid).unwrap_err();
        assert!(err.to_string().contains("untrusted Flare identity staging"));
        assert_eq!(
            fs::symlink_metadata(&staging).unwrap().mode() & 0o1777,
            0o1777
        );

        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        let tmp = staging.join(".flare-test.tmp");
        let mut observed_mode = None;
        let err = write_identity_file(&tmp, &[9u8; 32], |p| {
            observed_mode = Some(fs::symlink_metadata(p)?.mode() & 0o777);
            Err(io::Error::other("simulated publish failure"))
        })
        .unwrap_err();
        assert_eq!(observed_mode, Some(0o600));
        assert!(err.to_string().contains("simulated publish failure"));
        assert!(!tmp.exists(), "temp file must be removed on publish error");

        // On publish success, cleanup errors propagate rather than being ignored.
        let err = write_identity_file(&tmp, &[9u8; 32], |p| fs::remove_file(p)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ensure_private_dir_rejects_symlinks_and_untrusted_ancestors_before_mkdir() {
        let base =
            std::env::temp_dir().join(format!("flare-identity-dir-{}", uuid::Uuid::now_v7()));
        let target = base.join("target");
        let link = base.join("link");
        let untrusted = base.join("world-writable");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&untrusted).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&untrusted, fs::Permissions::from_mode(0o777)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let uid = unsafe { libc::geteuid() };

        // Symlinked ancestor must fail atomically without creating subdirectories through it.
        assert!(ensure_private_dir(&link.join("sub").join("leaf"), uid).is_err());
        assert!(
            !target.join("sub").exists(),
            "ensure_private_dir must not create subdirectories through a symlinked ancestor"
        );

        // World-writable non-sticky ancestor must fail before creating children or chmodding.
        assert!(ensure_private_dir(&untrusted.join("child"), uid).is_err());
        assert!(!untrusted.join("child").exists());
        assert_eq!(
            fs::symlink_metadata(&untrusted).unwrap().mode() & 0o777,
            0o777
        );

        // Relative and `..` paths must be rejected.
        assert_eq!(
            ensure_private_dir(Path::new("relative/dir"), uid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            ensure_private_dir(&base.join("a").join("..").join("b"), uid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Multi-level newly created directories receive 0700 while pre-existing ancestors keep theirs.
        let deep = base.join("m1").join("m2").join("m3");
        ensure_private_dir(&deep, uid).unwrap();
        assert_eq!(fs::symlink_metadata(&base).unwrap().mode() & 0o777, 0o755);
        for created in [base.join("m1"), base.join("m1").join("m2"), deep] {
            assert_eq!(
                fs::symlink_metadata(&created).unwrap().mode() & 0o777,
                0o700
            );
        }

        fs::remove_dir_all(&base).unwrap();
    }
}
