//! Serve HTTP/1.1 only on the private Unix listener.
use super::{
    IO_TIMEOUT, MAX_CONNECTIONS, Server,
    api::{Api, router},
    bind,
    events::{MAX_STREAMS, state::Hub},
};
use crate::deployment::runtime::InstallRuntime;
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    task::JoinSet,
};
pub(super) const HTTP_CONNECTIONS: usize = MAX_CONNECTIONS + MAX_STREAMS;

// Limit only time blocked on writes. An idle SSE reader may stay connected
// indefinitely, but an abandoned socket must eventually release its permit.
struct TimedIo<T> {
    inner: T,
    blocked: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<T: AsyncRead + Unpin> AsyncRead for TimedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TimedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if result.is_ready() {
            self.blocked = None;
        } else {
            let timer = self
                .blocked
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(super::download::IDLE_TIMEOUT)));
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// Reserve capacity for short requests independently of the SSE limit. Own the HTTP
// connection tasks so shutdown also drops stalled clients and open streams.
pub(super) async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    app: Router,
) {
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(IO_TIMEOUT)
        .keep_alive(false)
        .serve_connection(
            TokioIo::new(TimedIo {
                inner: stream,
                blocked: None,
            }),
            TowerToHyperService::new(app),
        )
        .await;
}

pub(crate) async fn start(runtime: Arc<InstallRuntime>) -> io::Result<Option<Server>> {
    let owner = (0, 0);
    #[cfg(feature = "test-support")]
    let owner = if runtime.allow_non_root
        && crate::deployment::layout::lkit_territory()
            != std::path::Path::new(crate::deployment::layout::LKIT_TERRITORY)
    {
        (unsafe { libc::geteuid() }, unsafe { libc::getegid() })
    } else {
        owner
    };
    if unsafe { libc::geteuid() } != owner.0 {
        return Ok(None);
    }
    let (listener, bound) = bind(owner).await?;
    let (stop, mut stopped) = watch::channel(());
    let task = tokio::spawn(async move {
        let api = Api::new(stopped.clone());
        api.files.uploads.sweep();
        let mut cleanup = JoinSet::new();
        let mut expire = tokio::time::interval(Duration::from_secs(1));
        let period = Duration::from_secs(60);
        let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        let hub = Arc::new(Hub::new(Some(runtime)));
        let app = router(api.clone(), hub.clone());
        let publisher = hub.publish();
        tokio::pin!(publisher);
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stopped.changed() => break,
                _ = &mut publisher => break,
                _ = expire.tick(), if cleanup.len() < 4 => {
                    let expired = api.files.drain_expired();
                    if !expired.is_empty() {
                        cleanup.spawn_blocking(move || drop(expired));
                    }
                }
                _ = sweep.tick(), if cleanup.is_empty() => {
                    let uploads = api.files.uploads.clone();
                    cleanup.spawn_blocking(move || uploads.sweep());
                }
                Some(_) = cleanup.join_next(), if !cleanup.is_empty() => {},
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                stream = listener.accept(), if clients.len() < HTTP_CONNECTIONS => match stream {
                    Ok((stream, _)) if stream.peer_cred().is_ok_and(|cred| cred.uid() == owner.0) => {
                        clients.spawn(serve(stream, app.clone()));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("lkit daemon: control socket accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        drop(listener);
        drop(bound);
        clients.shutdown().await;
        while cleanup.join_next().await.is_some() {}
        let _finished = api.work.acquire_many(HTTP_CONNECTIONS as u32).await;
    });
    Ok(Some(Server { stop, task }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test(start_paused = true)]
    async fn slow_writer_times_out_only_under_backpressure() {
        let (inner, mut reader) = tokio::io::duplex(1);
        let mut writer = TimedIo {
            inner,
            blocked: None,
        };
        tokio::time::sleep(IO_TIMEOUT * 2).await;
        writer.write_all(b"a").await.unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), b'a');
        assert_eq!(
            writer.write_all(b"bc").await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
