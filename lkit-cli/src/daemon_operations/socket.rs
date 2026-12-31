//! Linux local control endpoint. See docs/service/socks/README.md.
mod api;
mod download;
pub(crate) mod events;
mod protocol;
mod server;
mod upload;

pub(crate) use server::start;

use crate::daemon_protocol::socket_path;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const MAX_REQUEST: u64 = 16 * 1024;
const MAX_CONNECTIONS: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Server {
    stop: watch::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    pub(crate) async fn shutdown(self) {
        drop(self.stop);
        let _ = self.task.await;
    }
}

fn prepare_directory(dir: &Path, owner: (u32, u32)) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    use std::os::unix::fs::OpenOptionsExt;
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let meta = handle.metadata()?;
    let mode = meta.mode() & 0o7777;
    if (meta.uid(), meta.gid()) == owner && matches!(mode, 0o750 | 0o755) {
        // Older workers created /run/lkit/operations with create_dir_all
        // and made only operations private. Never modify an unrelated tree.
        let mut entries = fs::read_dir(dir)?;
        if let Some(entry) = entries.next().transpose()?
            && entry.file_name() == "operations"
            && entries.next().is_none()
            && let child = entry.metadata()?
            && child.is_dir()
            && (child.uid(), child.gid()) == owner
            && child.mode() & 0o7777 == 0o700
        {
            return handle.set_permissions(fs::Permissions::from_mode(0o700));
        }
    }
    if (meta.uid(), meta.gid()) != owner || mode != 0o700 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected a private root:root directory (0700)",
        ));
    }
    Ok(())
}

// Do not unlink an endpoint that was replaced while we were running.
struct BoundPath {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl Drop for BoundPath {
    fn drop(&mut self) {
        if let Ok(m) = fs::symlink_metadata(&self.path)
            && (m.dev(), m.ino()) == (self.dev, self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

// The caller holds daemon.lock, including during stale socket cleanup.
async fn bind(owner: (u32, u32)) -> io::Result<(UnixListener, BoundPath)> {
    let path = socket_path();
    prepare_directory(path.parent().unwrap(), owner)?;
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_socket() && (m.uid(), m.gid()) == owner => {
            match timeout(Duration::from_secs(1), UnixStream::connect(&path)).await {
                Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::AddrInUse,
                        "existing socket may be active",
                    ));
                }
            }
        }
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "unexpected control socket file",
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(&path)?;
    let meta = fs::symlink_metadata(&path)?;
    let bound = BoundPath {
        path,
        dev: meta.dev(),
        ino: meta.ino(),
    };
    if (meta.uid(), meta.gid()) != owner {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected root:root socket",
        ));
    }
    fs::set_permissions(&bound.path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, bound))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use protocol::{restore_decision, status as test_status};
