use std::collections::HashMap;

use landscape_terrain_proto::ipstack::{IpStack, SocketHandle, StackMsg};
use landscape_terrain_proto::relay::RelayReceiver;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::{ClientEvent, Forward, ForwardStatus, LogLevel, LogSink, emit_event};

pub(super) type ConnKey = (SocketHandle, u64);

pub(super) enum BridgeMsg {
    Data(Vec<u8>),
    PeerEof,
}

pub(super) struct Conn {
    pub(super) from_tx: mpsc::Sender<BridgeMsg>,
    pub(super) forward: Forward,
    /// Source port used by the internal TCP connection. It stays reserved
    /// while the smoltcp socket is in TIME-WAIT so a later mapping cannot
    /// reuse the same four-tuple prematurely.
    pub(super) local_port: u16,
    /// Generation prevents a delayed task message from targeting a later
    /// connection that reuses the same smoltcp socket handle.
    pub(super) generation: u64,
    /// EOF may arrive while bytes are still queued for smoltcp. Delay FIN
    /// until the queue is empty so large transfers are not truncated.
    pub(super) close_after_flush: bool,
    pub(super) peer_eof_sent: bool,
    pub(super) close_tx: Option<oneshot::Sender<()>>,
}

pub(super) fn spawn_listener(
    (listen_port, dst_port): Forward,
    accept_tx: mpsc::Sender<(TcpStream, Forward)>,
    log: LogSink,
    events: Option<mpsc::UnboundedSender<ClientEvent>>,
) -> tokio::task::JoinHandle<()> {
    emit_event(
        &events,
        ClientEvent::ForwardStatus {
            forward: (listen_port, dst_port),
            status: ForwardStatus::Starting,
        },
    );
    landscape_terrain_proto::concurrency::spawn_task(crate::task_names::LISTENER, async move {
        run_listener(listen_port, dst_port, accept_tx, log, events).await;
    })
}

pub(super) fn close_connections(
    forward: Forward,
    stack: &mut IpStack,
    conns: &mut HashMap<SocketHandle, Conn>,
) {
    let handles: Vec<SocketHandle> = conns
        .iter()
        .filter_map(|(handle, conn)| (conn.forward == forward).then_some(*handle))
        .collect();
    for handle in handles {
        if let Some(conn) = conns.get_mut(&handle)
            && let Some(close_tx) = conn.close_tx.take()
        {
            let _ = close_tx.send(());
        }
        stack.close_socket(handle);
    }
}

pub(super) async fn bridge_task(
    stream: TcpStream,
    key: ConnKey,
    to_tx: mpsc::Sender<(ConnKey, StackMsg)>,
    mut from_rx: RelayReceiver<BridgeMsg, ConnKey>,
    close_rx: oneshot::Receiver<()>,
) {
    let (mut read_half, mut write_half) = stream.into_split();
    let mut cancel = CancelState {
        close_rx: Some(close_rx),
        conn_reaped: false,
    };
    let mut buf = vec![0u8; 8192];
    let mut local_eof = false;
    let mut peer_eof = false;
    loop {
        tokio::select! {
            read = read_half.read(&mut buf), if !local_eof && !cancel.conn_reaped => {
                match read {
                    Ok(0) => {
                        match cancel.send_to_stack(&to_tx, key, StackMsg::Close).await {
                            StackSendOutcome::Cancelled => {
                                let _ = write_half.shutdown().await;
                                return;
                            }
                            StackSendOutcome::Sent | StackSendOutcome::Reaped => {
                                local_eof = true;
                                if peer_eof {
                                    return;
                                }
                            }
                        }
                    }
                    Ok(count) => {
                        match cancel
                            .send_to_stack(&to_tx, key, StackMsg::Data(buf[..count].to_vec()))
                            .await
                        {
                            StackSendOutcome::Sent => {}
                            StackSendOutcome::Reaped => {
                                local_eof = true;
                                if peer_eof {
                                    return;
                                }
                            }
                            StackSendOutcome::Cancelled => {
                                let _ = write_half.shutdown().await;
                                return;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = cancel.send_to_stack(&to_tx, key, StackMsg::Close).await;
                        return;
                    }
                }
            }
            message = from_rx.recv() => {
                match message {
                    Some(BridgeMsg::Data(bytes)) => {
                        if peer_eof {
                            continue;
                        }
                        let written = tokio::select! {
                            biased;
                            _ = cancel.wait_for_cancel(&to_tx) => {
                                let _ = to_tx.try_send((key, StackMsg::Close));
                                return;
                            }
                            res = write_half.write_all(&bytes) => res,
                        };
                        if written.is_err() {
                            let _ = cancel.send_to_stack(&to_tx, key, StackMsg::Close).await;
                            return;
                        }
                    }
                    Some(BridgeMsg::PeerEof) => {
                        if !peer_eof {
                            peer_eof = true;
                            tokio::select! {
                                biased;
                                _ = cancel.wait_for_cancel(&to_tx) => {
                                    let _ = to_tx.try_send((key, StackMsg::Close));
                                    return;
                                }
                                _ = write_half.shutdown() => {}
                            }
                        }
                        if local_eof {
                            return;
                        }
                    }
                    None => {
                        let _ = to_tx.try_send((key, StackMsg::Close));
                        return;
                    }
                }
            }
            _ = cancel.wait_for_cancel(&to_tx) => {
                let _ = write_half.shutdown().await;
                let _ = to_tx.try_send((key, StackMsg::Close));
                return;
            }
        }
    }
}

struct CancelState {
    close_rx: Option<oneshot::Receiver<()>>,
    conn_reaped: bool,
}

enum StackSendOutcome {
    Sent,
    Reaped,
    Cancelled,
}

impl CancelState {
    /// Resolves only on explicit forwarding removal (`Ok(())` on `close_rx`) or
    /// session termination (`to_tx.closed()`). Dropping `close_tx` during ordinary
    /// `Conn` reaping (`Err(_)` while `to_tx` remains open) marks `conn_reaped`
    /// and disables `close_rx` without cancelling in-flight local writes.
    async fn wait_for_cancel(&mut self, to_tx: &mpsc::Sender<(ConnKey, StackMsg)>) {
        loop {
            match self.close_rx.as_mut() {
                Some(rx) => {
                    tokio::select! {
                        res = rx => {
                            self.close_rx = None;
                            if res.is_ok() {
                                return;
                            }
                            self.conn_reaped = true;
                        }
                        _ = to_tx.closed() => return,
                    }
                }
                None => {
                    to_tx.closed().await;
                    return;
                }
            }
        }
    }

    /// Forward a stack-bound message while watching `close_rx`: if `Conn` is
    /// reaped (`Err(_)`), abandon the obsolete stack send without aborting
    /// `bridge_task` so remaining `from_rx` chunks still drain to the local peer.
    async fn send_to_stack(
        &mut self,
        to_tx: &mpsc::Sender<(ConnKey, StackMsg)>,
        key: ConnKey,
        msg: StackMsg,
    ) -> StackSendOutcome {
        if self.conn_reaped {
            return StackSendOutcome::Reaped;
        }
        let Some(rx) = self.close_rx.as_mut() else {
            return StackSendOutcome::Reaped;
        };
        tokio::select! {
            biased;
            res = rx => {
                self.close_rx = None;
                if res.is_ok() {
                    let _ = to_tx.try_send((key, StackMsg::Close));
                    StackSendOutcome::Cancelled
                } else {
                    self.conn_reaped = true;
                    StackSendOutcome::Reaped
                }
            }
            res = to_tx.send((key, msg)) => {
                if res.is_ok() {
                    StackSendOutcome::Sent
                } else {
                    StackSendOutcome::Cancelled
                }
            }
        }
    }
}

async fn run_listener(
    listen_port: u16,
    dst_port: u16,
    accept_tx: mpsc::Sender<(TcpStream, Forward)>,
    log: LogSink,
    events: Option<mpsc::UnboundedSender<ClientEvent>>,
) {
    let listener = match TcpListener::bind(("127.0.0.1", listen_port)).await {
        Ok(listener) => listener,
        Err(error) => {
            emit_event(
                &events,
                ClientEvent::ForwardStatus {
                    forward: (listen_port, dst_port),
                    status: ForwardStatus::Failed,
                },
            );
            log.emit(
                LogLevel::Warn,
                format!("  cannot listen on 127.0.0.1:{listen_port}: {error}"),
            );
            return;
        }
    };
    emit_event(
        &events,
        ClientEvent::ForwardStatus {
            forward: (listen_port, dst_port),
            status: ForwardStatus::Listening,
        },
    );
    log.emit(
        LogLevel::Info,
        format!("  forward: 127.0.0.1:{listen_port} -> router 127.0.0.1:{dst_port}"),
    );
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                if accept_tx
                    .send((stream, (listen_port, dst_port)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(error) => log.emit(
                LogLevel::Warn,
                format!("  accept error on {listen_port}: {error}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use landscape_terrain_proto::ipstack::{CLIENT_ADDR, INTERNAL_PORT};
    use landscape_terrain_proto::relay::RelayWake;

    struct BridgeFixture {
        local: TcpStream,
        from_tx: mpsc::Sender<BridgeMsg>,
        to_rx: mpsc::Receiver<(ConnKey, StackMsg)>,
        _close_tx: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn bridge_fixture() -> BridgeFixture {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (local, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let local = local.unwrap();
        let (bridge_stream, _) = accepted.unwrap();

        let handle = IpStack::new(CLIENT_ADDR).add_listener(INTERNAL_PORT);
        let key = (handle, 1);
        let (to_tx, to_rx) = mpsc::channel(8);
        let (from_tx, from_rx) = mpsc::channel(8);
        let (close_tx, close_rx) = oneshot::channel();
        let task = tokio::spawn(bridge_task(
            bridge_stream,
            key,
            to_tx,
            RelayWake::default().watch(key, from_rx),
            close_rx,
        ));
        BridgeFixture {
            local,
            from_tx,
            to_rx,
            _close_tx: close_tx,
            task,
        }
    }

    #[tokio::test]
    async fn server_first_half_close_forwards_remaining_local_data_until_local_eof() {
        let BridgeFixture {
            mut local,
            from_tx,
            mut to_rx,
            _close_tx,
            task,
        } = bridge_fixture().await;

        from_tx
            .send(BridgeMsg::Data(b"banner".to_vec()))
            .await
            .unwrap();
        from_tx.send(BridgeMsg::PeerEof).await.unwrap();

        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), local.read_to_end(&mut received))
            .await
            .expect("local must observe EOF after PeerEof")
            .unwrap();
        assert_eq!(received, b"banner");
        assert!(
            to_rx.try_recv().is_err(),
            "PeerEof must not send StackMsg::Close while local side is still writing"
        );
        assert!(!task.is_finished());

        // Unexpected duplicate PeerEof or trailing data after PeerEof must be harmless.
        from_tx.send(BridgeMsg::PeerEof).await.unwrap();
        from_tx
            .send(BridgeMsg::Data(b"ignored".to_vec()))
            .await
            .unwrap();

        local.write_all(b"client upload after eof").await.unwrap();
        let mut uploaded = Vec::new();
        while uploaded.len() < b"client upload after eof".len() {
            let (_, StackMsg::Data(chunk)) =
                tokio::time::timeout(Duration::from_secs(2), to_rx.recv())
                    .await
                    .expect("local writes must keep forwarding after PeerEof")
                    .unwrap()
            else {
                panic!("expected Data before local EOF");
            };
            uploaded.extend_from_slice(&chunk);
        }
        assert_eq!(uploaded, b"client upload after eof");

        local.shutdown().await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), to_rx.recv())
            .await
            .expect("local EOF must signal Close")
            .unwrap();
        assert!(matches!(msg, (_, StackMsg::Close)));
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("bridge task must exit cleanly once both halves close")
            .unwrap();
    }

    #[tokio::test]
    async fn local_first_half_close_forwards_remote_data_until_peer_eof() {
        let BridgeFixture {
            mut local,
            from_tx,
            mut to_rx,
            _close_tx,
            task,
        } = bridge_fixture().await;

        local.write_all(b"request").await.unwrap();
        local.shutdown().await.unwrap();

        let mut sent = Vec::new();
        let mut saw_close = false;
        while !saw_close {
            let (_, msg) = tokio::time::timeout(Duration::from_secs(2), to_rx.recv())
                .await
                .expect("bridge must forward request and Close")
                .unwrap();
            match msg {
                StackMsg::Data(chunk) => sent.extend_from_slice(&chunk),
                StackMsg::Close => saw_close = true,
            }
        }
        assert_eq!(sent, b"request");
        assert!(!task.is_finished());

        from_tx
            .send(BridgeMsg::Data(b"response after local eof".to_vec()))
            .await
            .unwrap();
        from_tx.send(BridgeMsg::PeerEof).await.unwrap();

        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), local.read_to_end(&mut reply))
            .await
            .expect("local must receive response and EOF")
            .unwrap();
        assert_eq!(reply, b"response after local eof");

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("bridge task must exit cleanly on PeerEof after local EOF")
            .unwrap();
        assert!(
            to_rx.try_recv().is_err(),
            "PeerEof after local EOF must not emit a duplicate StackMsg::Close"
        );
    }

    #[tokio::test]
    async fn session_teardown_after_peer_eof_terminates_bridge_promptly() {
        let BridgeFixture {
            mut local,
            from_tx,
            mut to_rx,
            _close_tx,
            task,
        } = bridge_fixture().await;

        from_tx.send(BridgeMsg::PeerEof).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), local.read(&mut [0]))
                .await
                .expect("local must observe PeerEof")
                .unwrap(),
            0
        );
        assert!(!task.is_finished());

        // Drop only `from_tx` (keeping `_close_tx` and `local` open) to prove
        // `from_rx.recv()` is still polled after `PeerEof`.
        drop(from_tx);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("bridge task must terminate when session drops from_tx after PeerEof")
            .unwrap();
        assert!(matches!(to_rx.recv().await, Some((_, StackMsg::Close))));
        drop(local);
    }

    #[tokio::test]
    async fn blocked_local_write_terminates_promptly_on_close_signal() {
        for explicit_remove in [true, false] {
            let BridgeFixture {
                local,
                from_tx,
                mut to_rx,
                _close_tx: close_tx,
                task,
            } = bridge_fixture().await;

            // Keep `local` open without reading until TCP buffers and the
            // bounded `from_tx` channel fill, proving `bridge_task` is blocked
            // inside `write_half.write_all`.
            let chunk = vec![0xab; 64 * 1024];
            let mut backpressured = false;
            for _ in 0..512 {
                if tokio::time::timeout(
                    Duration::from_millis(200),
                    from_tx.send(BridgeMsg::Data(chunk.clone())),
                )
                .await
                .is_err()
                {
                    backpressured = true;
                    break;
                }
            }
            assert!(
                backpressured,
                "expected local TCP send buffer to backpressure bridge_task"
            );
            assert!(!task.is_finished());

            if explicit_remove {
                // Explicit `ForwardCommand::Remove`: `close_tx.send(())`.
                let _ = close_tx.send(());
                tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .expect("explicit close signal must cancel a blocked local write promptly")
                    .unwrap();
                assert!(matches!(to_rx.recv().await, Some((_, StackMsg::Close))));
            } else {
                // Session termination: `session_loop` drops `to_rx`, resolving `to_tx.closed()`.
                drop(to_rx);
                tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .expect("session termination must cancel a blocked local write promptly")
                    .unwrap();
                drop(close_tx);
            }
            // Keep `local` and `from_tx` alive until after `task` completes so
            // peer closure cannot mask a blocked write.
            drop(from_tx);
            drop(local);
        }
    }

    #[tokio::test]
    async fn reaping_conn_does_not_truncate_final_buffered_write() {
        let BridgeFixture {
            mut local,
            from_tx,
            mut to_rx,
            _close_tx: close_tx,
            task,
        } = bridge_fixture().await;

        // Fill TCP send buffers and the bounded channel so `bridge_task` is
        // actively suspended inside `write_half.write_all`, then simulate
        // `pump()` reaping `Conn` (dropping `close_tx` and `from_tx`) while
        // the session (`to_rx`) stays alive.
        let mut expected = Vec::new();
        let mut backpressured = false;
        for i in 0..512u16 {
            let chunk = vec![(i % 251) as u8; 64 * 1024];
            if tokio::time::timeout(
                Duration::from_millis(200),
                from_tx.send(BridgeMsg::Data(chunk.clone())),
            )
            .await
            .is_ok()
            {
                expected.extend_from_slice(&chunk);
            } else {
                backpressured = true;
                break;
            }
        }
        assert!(
            backpressured,
            "expected local TCP send buffer to backpressure bridge_task"
        );

        drop(close_tx);
        drop(from_tx);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !task.is_finished(),
            "dropping close_tx on normal Conn reap must not cancel an in-flight write"
        );

        let mut received = Vec::with_capacity(expected.len());
        tokio::time::timeout(Duration::from_secs(5), local.read_to_end(&mut received))
            .await
            .expect("local peer must receive all buffered bytes and EOF")
            .unwrap();
        assert_eq!(
            received.len(),
            expected.len(),
            "reaping Conn must not truncate buffered writes"
        );
        assert_eq!(received, expected);

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("bridge task must exit cleanly after draining buffered writes")
            .unwrap();
        assert!(matches!(to_rx.recv().await, Some((_, StackMsg::Close))));
    }

    #[tokio::test]
    async fn reaped_bridge_finishes_final_write_and_exits_when_to_tx_is_full() {
        for block_stack_send in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (local, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
            let mut local = local.unwrap();
            let (bridge_stream, _) = accepted.unwrap();

            let handle = IpStack::new(CLIENT_ADDR).add_listener(INTERNAL_PORT);
            let key = (handle, 1);
            // Pre-fill a capacity-1 `to_tx` and keep `_to_rx` alive without draining
            // it, simulating `session_loop` paused at `MAX_PENDING_TO_STACK_BYTES`.
            let (to_tx, _to_rx) = mpsc::channel(1);
            to_tx
                .send(((handle, 99), StackMsg::Data(vec![0u8; 1])))
                .await
                .unwrap();

            let (from_tx, from_rx) = mpsc::channel(8);
            let (close_tx, close_rx) = oneshot::channel();
            let task = tokio::spawn(bridge_task(
                bridge_stream,
                key,
                to_tx,
                RelayWake::default().watch(key, from_rx),
                close_rx,
            ));

            if block_stack_send {
                // Force `bridge_task` into `send_to_stack` awaiting the full `to_tx`.
                local.write_all(b"blocked upload").await.unwrap();
                tokio::time::sleep(Duration::from_millis(25)).await;
                assert!(!task.is_finished());
            }

            from_tx
                .send(BridgeMsg::Data(b"final response with full to_tx".to_vec()))
                .await
                .unwrap();
            drop(close_tx);
            drop(from_tx);

            let mut received = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), local.read_to_end(&mut received))
                .await
                .expect("local peer must receive final data and EOF even with full to_tx")
                .unwrap();
            assert_eq!(received, b"final response with full to_tx");

            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("reaped bridge must exit promptly without draining to_rx")
                .unwrap();
            drop(_to_rx);
        }
    }
}
