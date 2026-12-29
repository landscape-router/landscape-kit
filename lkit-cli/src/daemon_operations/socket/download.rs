//! A download owns its checked file and transfer slot until the stream closes.
use crate::backup::lkb::read_backup_metadata_streamed;
use crate::backup::local::BackupDir;
use std::fs::File;
use std::io::{self, Seek};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
    // The protocol parser has already restricted id to a single backup ID.
    pub(super) fn open(id: &str) -> Result<Self, &'static str> {
        let slot = TRANSFERS.try_acquire().map_err(|_| "busy")?;
        let (file, size) = open_backup(id).ok_or("backup_unavailable")?;
        Ok(Self {
            file,
            size,
            _slot: slot,
        })
    }

    pub(super) async fn send(self, stream: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        let mut source = tokio::fs::File::from_std(self.file).take(self.size);
        let mut buf = vec![0; 64 * 1024];
        while source.limit() > 0 {
            let n = timeout(IDLE_TIMEOUT, source.read(&mut buf)).await??;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            // A slow reader can keep making progress for longer than one timeout.
            let mut pending = &buf[..n];
            while !pending.is_empty() {
                let written = timeout(IDLE_TIMEOUT, stream.write(pending)).await??;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                pending = &pending[written..];
            }
        }
        Ok(())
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
