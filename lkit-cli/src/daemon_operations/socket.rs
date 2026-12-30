//! Linux local control endpoint. See docs/service/socks/README.md.
mod download;
#[cfg(feature = "experimental-sse")]
pub(crate) mod events;
mod protocol;
mod upload;

enum Transfer {
    Download(download::Download),
    Upload(upload::Upload),
}

use super::layout;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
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

pub(crate) fn directory() -> PathBuf {
    if layout::lkit_territory() == Path::new(layout::LKIT_TERRITORY) {
        PathBuf::from("/run/lkit")
    } else {
        // Keep fixture daemons independent of the host endpoint.
        layout::territory_run_dir().join("control")
    }
}

fn prepare_directory(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != 0 || meta.gid() != 0 || meta.mode() & 0o7777 != 0o700 {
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
async fn bind(dir: &Path, name: &str) -> io::Result<(UnixListener, BoundPath)> {
    prepare_directory(dir)?;
    let path = dir.join(name);
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_socket() && m.uid() == 0 && m.gid() == 0 => {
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
    if meta.uid() != 0 || meta.gid() != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected root:root socket",
        ));
    }
    fs::set_permissions(&bound.path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, bound))
}

pub(crate) async fn start() -> io::Result<Option<Server>> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(None);
    }
    let uploads = upload::Uploads::default();
    uploads.sweep();
    let (listener, bound) = bind(&directory(), "daemon.sock").await?;
    let (stop, mut stopped) = watch::channel(());
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        let mut cleanup = JoinSet::new();
        let period = Duration::from_secs(60);
        let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            tokio::select! {
                biased;
                _ = stopped.changed() => break,
                _ = sweep.tick(), if cleanup.is_empty() => {
                    let uploads = uploads.clone();
                    cleanup.spawn_blocking(move || uploads.sweep());
                }
                Some(_) = cleanup.join_next(), if !cleanup.is_empty() => {},
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                stream = listener.accept(), if clients.len() < MAX_CONNECTIONS => match stream {
                    Ok((stream, _)) if stream.peer_cred().is_ok_and(|cred| cred.uid() == 0) => {
                        clients.spawn(serve(stream, stopped.clone(), uploads.clone()));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("lkit daemon: control socket accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        drop(bound);
        drop(listener);
        // Finish accepted submissions before releasing the instance lock.
        while clients.join_next().await.is_some() {}
        while cleanup.join_next().await.is_some() {}
    });
    Ok(Some(Server { stop, task }))
}

async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    mut stopped: watch::Receiver<()>,
    uploads: upload::Uploads,
) -> io::Result<()> {
    let mut line = Vec::new();
    // The buffered reader must retain body bytes prefetched alongside the header.
    let mut reader = BufReader::new(stream);
    let mut header_reader = (&mut reader).take(MAX_REQUEST + 1);
    let read = tokio::select! {
        biased;
        _ = stopped.changed() => return Ok(()),
        read = timeout(IO_TIMEOUT, header_reader.read_until(b'\n', &mut line)) => read,
    };
    let response = match read {
        Err(_) => Err("timeout"),
        Ok(Err(e)) => return Err(e),
        Ok(Ok(0)) => return Ok(()),
        Ok(Ok(_)) if line.len() as u64 > MAX_REQUEST => Err("request_too_large"),
        Ok(Ok(_)) if line.last() != Some(&b'\n') => Err("invalid_request"),
        Ok(Ok(_)) => {
            // Queue locks, archive validation and metadata scans are blocking.
            // Never detach a submission that may already hold the queue lock.
            let cancel = stopped.clone();
            tokio::task::spawn_blocking(move || {
                protocol::dispatch_until_stop(&line, cancel, &uploads)
            })
            .await
            .unwrap_or(Err("internal_error"))
        }
    };
    let (header, transfer) = response.unwrap_or_else(|code| (protocol::failure(code), None));
    tokio::select! {
        biased;
        _ = stopped.changed() => return Ok(()),
        sent=write_header(reader.get_mut(),&header)=>sent?,
    }
    match transfer {
        Some(Transfer::Download(download)) => tokio::select! {
            biased;
            _=stopped.changed()=>Ok(()),
            result=download.send(reader.get_mut())=>result,
        },
        Some(Transfer::Upload(upload)) => {
            let received = tokio::select! {
                biased;
                _=stopped.changed()=>return Ok(()),
                result=upload.receive(&mut reader)=>result,
            };
            let verified = match received {
                Ok(sha) => tokio::task::spawn_blocking(move || upload.verify(sha))
                    .await
                    .unwrap_or(Err("internal_error")),
                Err(code) => Err(code),
            };
            let reply = verified
                .map(|value| serde_json::json!({"success":true,"result":value}))
                .unwrap_or_else(protocol::failure);
            tokio::select! {
                biased;
                _=stopped.changed()=>Ok(()),
                sent=write_header(reader.get_mut(),&reply)=>sent,
            }
        }
        None => Ok(()),
    }
}

async fn write_header(
    stream: &mut (impl AsyncWrite + Unpin),
    header: &serde_json::Value,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(header)?;
    bytes.push(b'\n');
    timeout(IO_TIMEOUT, stream.write_all(&bytes)).await?
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use protocol::{dispatch as test_dispatch, restore_decision};
