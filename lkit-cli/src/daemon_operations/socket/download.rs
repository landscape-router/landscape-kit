//! A download owns its checked file and transfer slot until the stream closes.
use crate::backup::lkb::read_backup_metadata_streamed;
use crate::backup::local::BackupDir;
use axum::{body::Body, response::Response};
use std::fs::File;
use std::io::{self, Seek};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;

pub(super) static TRANSFERS: Semaphore = Semaphore::const_new(2);
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Download {
    file: File,
    pub(super) size: u64,
    _slot: SemaphorePermit<'static>,
}

impl Download {
    pub(super) fn open(id: &str) -> Result<Self, &'static str> {
        if !crate::backup::lkb::backup_id_format_ok(id) {
            return Err("invalid_params");
        }
        let slot = TRANSFERS.try_acquire().map_err(|_| "busy")?;
        let (file, size) = open_backup(id).ok_or("backup_unavailable")?;
        Ok(Self {
            file,
            size,
            _slot: slot,
        })
    }

    pub(super) fn response(self, id: &str) -> Response {
        let source = tokio::fs::File::from_std(self.file).take(self.size);
        let stream = futures_util::stream::try_unfold(
            (source, self._slot),
            |(mut source, slot)| async move {
                if source.limit() == 0 {
                    return Ok::<_, io::Error>(None);
                }
                let mut buf = vec![0; 64 * 1024];
                let n = timeout(IDLE_TIMEOUT, source.read(&mut buf)).await??;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                buf.truncate(n);
                Ok(Some((buf, (source, slot))))
            },
        );
        Response::builder()
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", self.size)
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{id}.lkb\""),
            )
            .header("Cache-Control", "no-store")
            .body(Body::from_stream(stream))
            .expect("validated backup id")
    }
}

fn open_backup(id: &str) -> Option<(File, u64)> {
    let (mut file, size) = BackupDir::open().ok()?.open_id(id).ok()?;
    let backup = read_backup_metadata_streamed(&mut file, size).ok()?;
    if backup.backup_id != id {
        return None;
    }
    file.rewind().ok()?;
    Some((file, size))
}
