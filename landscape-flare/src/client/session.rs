use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use landscape_terrain_proto::ipstack::{
    CLIENT_ADDR, CONNECTION_CHANNEL_CAPACITY, INTERNAL_PORT, IpStack, MAX_PENDING_TO_STACK_BYTES,
    SERVER_ADDR, SocketHandle, StackMsg,
};
use landscape_terrain_proto::protocol::session::KEEPALIVE_INTERVAL;
use landscape_terrain_proto::protocol::v6::Channel;
use landscape_terrain_proto::protocol::{TYPE_DATA, TYPE_KEEPALIVE, TYPE_TEARDOWN};
use landscape_terrain_proto::relay::{RelayWake, wait_for_poll};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::forward::{Conn, ConnKey, bridge_task, close_connections, spawn_listener};
use super::{
    ClientConfig, ClientEvent, FailBudget, Forward, ForwardCommand, ForwardRejection, FrameLink,
    LogLevel, emit_event, pump,
};

const FIRST_LOCAL_PORT: u16 = 40000;
const KEEPALIVE_RETRY: Duration = Duration::from_secs(1);
const LINK_SILENCE_TIMEOUT: Duration = KEEPALIVE_INTERVAL.saturating_mul(3);

/// Allocate an internal source port without colliding with a live or
/// TIME-WAIT socket. The old monotonic allocator eventually wrapped and
/// handed a still-used port to smoltcp, making long-running HTTP clients
/// fail after enough short-lived requests.
fn allocate_local_port(next: &mut u16, is_used: impl Fn(u16) -> bool) -> Option<u16> {
    let start = *next;
    loop {
        let candidate = *next;
        *next = if candidate == u16::MAX {
            FIRST_LOCAL_PORT
        } else {
            candidate + 1
        };
        if !is_used(candidate) {
            return Some(candidate);
        }
        if *next == start {
            return None;
        }
    }
}

/// Why a session loop ended.
pub(super) enum SessionEnd {
    /// Keepalives went unanswered: the link is gone.
    LinkLost,
    /// The server sent a teardown.
    PeerClosed,
    /// SIGINT/SIGTERM: graceful shutdown (TEARDOWN is sent first).
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn session_loop(
    tx: &mut impl FrameLink,
    server_mac: &[u8; 6],
    sid: u32,
    mut crypto: Channel,
    cfg: &ClientConfig<'_>,
    notify: std::sync::Arc<tokio::sync::Notify>,
    forward_control: &mut Option<tokio::sync::mpsc::UnboundedReceiver<ForwardCommand>>,
    active_forwards: &mut Vec<Forward>,
    advertised_ports: &[u16],
) -> Result<SessionEnd, Box<dyn std::error::Error>> {
    let mut stack = IpStack::new(CLIENT_ADDR);
    let (to_tx, mut to_rx) = mpsc::channel::<(ConnKey, StackMsg)>(512);
    let (accept_tx, mut accept_rx) = mpsc::channel::<(TcpStream, Forward)>(16);
    let mut conns: HashMap<SocketHandle, Conn> = HashMap::new();
    let mut pending_tx: HashMap<SocketHandle, VecDeque<Vec<u8>>> = HashMap::new();
    let mut pending_tx_bytes = 0usize;

    let mut listeners = HashMap::new();
    for &forward in active_forwards.iter() {
        listeners.insert(
            forward,
            spawn_listener(
                forward,
                accept_tx.clone(),
                cfg.log.clone(),
                cfg.events.clone(),
            ),
        );
    }

    let relay_wake = RelayWake::<ConnKey>::default();
    let mut last_authenticated = Instant::now();
    let mut last_keepalive = last_authenticated;
    let mut next_local_port = FIRST_LOCAL_PORT;
    let mut next_generation = 1u64;
    let mut fail_budget = FailBudget::default();

    let result: Result<SessionEnd, Box<dyn std::error::Error>> = 'session: loop {
        let deadline = stack.poll_delay().map(|delay| Instant::now() + delay);
        // A sent probe is still awaiting a reply. Retry within the same silence
        // budget without counting sends as misses or extending the deadline.
        let expires = last_authenticated + LINK_SILENCE_TIMEOUT;
        let interval = if last_keepalive > last_authenticated {
            KEEPALIVE_RETRY
        } else {
            KEEPALIVE_INTERVAL
        };
        let probe_at = last_keepalive + interval;
        tokio::select! {
            r = tx.recv_frame() => {
                let f = match r {
                    Ok(frame) => frame,
                    Err(error) => break 'session Err(error),
                };
                if let Ok(l) = crypto.decode(&f.payload) {
                    if l.session_id != sid {
                        continue;
                    }
                    match l.msg_type {
                        TYPE_TEARDOWN => {
                            if crypto.open(&l).is_some() {
                                cfg.log.emit(LogLevel::Info, "  teardown from server, closing session".into());
                                break 'session Ok(SessionEnd::PeerClosed);
                            } else if !fail_budget.allow() {
                                continue;
                            }
                        }
                        TYPE_KEEPALIVE | TYPE_DATA => {
                            let Some(plain) = crypto.open(&l) else {
                                if !fail_budget.allow() {
                                    continue;
                                }
                                continue;
                            };
                            // Any authenticated frame proves the peer and link
                            // are alive. Under heavy forwarding traffic a
                            // keepalive echo may be delayed or dropped even
                            // while DATA is still arriving.
                            last_authenticated = Instant::now();
                            if l.msg_type == TYPE_DATA {
                                stack.push_packet(&plain);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some((stream, forward)) = accept_rx.recv() => {
                let Some(local_port) = allocate_local_port(
                    &mut next_local_port,
                    |port| conns.values().any(|conn| conn.local_port == port),
                ) else {
                    cfg.log.emit(
                        LogLevel::Warn,
                        "  all internal forwarding ports are busy; dropping local connection".into(),
                    );
                    drop(stream);
                    continue;
                };
                let h = stack.connect(SERVER_ADDR, INTERNAL_PORT, local_port);
                let generation = next_generation;
                next_generation = next_generation.wrapping_add(1).max(1);
                let (from_tx, from_rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
                let (close_tx, close_rx) = oneshot::channel();
                conns.insert(
                    h,
                    Conn {
                        from_tx,
                        forward,
                        local_port,
                        generation,
                        close_after_flush: false,
                        peer_eof_sent: false,
                        close_tx: Some(close_tx),
                    },
                );
                landscape_terrain_proto::concurrency::spawn_task(crate::task_names::CONNECTION, bridge_task(
                    stream,
                    (h, generation),
                    to_tx.clone(),
                    relay_wake.watch((h, generation), from_rx),
                    close_rx,
                ));
                pending_tx
                    .entry(h)
                    .or_default()
                    .push_back(forward.1.to_be_bytes().to_vec());
                pending_tx_bytes += std::mem::size_of::<u16>();
            }
            Some(((h, generation), msg)) = to_rx.recv(), if pending_tx_bytes < MAX_PENDING_TO_STACK_BYTES => {
                if conns.get(&h).is_none_or(|conn| conn.generation != generation) {
                    continue;
                }
                match msg {
                    StackMsg::Data(b) => {
                        pending_tx_bytes += b.len();
                        pending_tx.entry(h).or_default().push_back(b);
                    }
                    StackMsg::Close => {
                        if pending_tx.contains_key(&h) {
                            conns.get_mut(&h).unwrap().close_after_flush = true;
                        } else {
                            stack.close_socket(h);
                        }
                    }
                }
            }
            command = recv_forward_command(forward_control) => {
                match command {
                    Some(ForwardCommand::Add(forward)) => {
                        if active_forwards.contains(&forward) {
                            emit_event(
                                &cfg.events,
                                ClientEvent::ForwardRejected {
                                    forward,
                                    reason: ForwardRejection::Duplicate,
                                },
                            );
                        } else if !advertised_ports.contains(&forward.1) {
                            cfg.log.emit(
                                LogLevel::Warn,
                                format!(
                                    "  forward rejected: server does not advertise destination port {}",
                                    forward.1
                                ),
                            );
                            emit_event(
                                &cfg.events,
                                ClientEvent::ForwardRejected {
                                    forward,
                                    reason: ForwardRejection::DestinationNotAdvertised {
                                        port: forward.1,
                                    },
                                },
                            );
                        } else {
                            active_forwards.push(forward);
                            if let std::collections::hash_map::Entry::Vacant(entry) = listeners.entry(forward) {
                                entry.insert(spawn_listener(
                                    forward,
                                    accept_tx.clone(),
                                    cfg.log.clone(),
                                    cfg.events.clone(),
                                ));
                            }
                        }
                    }
                    Some(ForwardCommand::Remove(forward)) => {
                        if let Some(pos) = active_forwards.iter().position(|item| *item == forward) {
                            active_forwards.remove(pos);
                        }
                        if let Some(task) = listeners.remove(&forward) {
                            task.abort();
                        }
                        close_connections(forward, &mut stack, &mut conns);
                    }
                    None => *forward_control = None,
                }
            }
            _ = relay_wake.recv() => {}
            _ = wait_for_poll(deadline) => {}
            _ = tokio::time::sleep_until(probe_at.min(expires)) => {
                if Instant::now() >= expires {
                    cfg.log.emit(
                        LogLevel::Info,
                        format!(
                            "  no authenticated traffic for {}s, link assumed lost",
                            LINK_SILENCE_TIMEOUT.as_secs(),
                        ),
                    );
                    break 'session Ok(SessionEnd::LinkLost);
                }
                let raw = match crypto.seal(TYPE_KEEPALIVE, sid, &[]) {
                    Ok(raw) => raw,
                    Err(e) => break 'session Err(e.into()),
                };
                if let Err(error) = tx.send_frame(server_mac, &raw) {
                    break 'session Err(error);
                }
                last_keepalive = Instant::now();
            }
            _ = notify.notified() => {
                cfg.log.emit(LogLevel::Info, "  shutdown requested, sending teardown".into());
                break 'session Ok(SessionEnd::Shutdown);
            }
        }
        if let Err(error) = pump(
            &mut stack,
            tx,
            server_mac,
            sid,
            &mut crypto,
            &mut conns,
            &mut pending_tx,
            &mut pending_tx_bytes,
        ) {
            break 'session Err(error);
        }
    };

    // Best-effort teardown so the server drops us immediately instead of
    // waiting for the stale timeout.
    if let Ok(raw) = crypto.seal(TYPE_TEARDOWN, sid, &[]) {
        let _ = tx.send_frame(server_mac, &raw);
    }
    for task in listeners.into_values() {
        task.abort();
    }
    result
}

async fn recv_forward_command(
    receiver: &mut Option<tokio::sync::mpsc::UnboundedReceiver<ForwardCommand>>,
) -> Option<ForwardCommand> {
    match receiver.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_port_allocator_skips_ports_in_use() {
        let mut next = FIRST_LOCAL_PORT;
        let used = [FIRST_LOCAL_PORT, FIRST_LOCAL_PORT + 1];
        assert_eq!(
            allocate_local_port(&mut next, |port| used.contains(&port)),
            Some(FIRST_LOCAL_PORT + 2)
        );
        assert_eq!(next, FIRST_LOCAL_PORT + 3);
    }

    #[test]
    fn local_port_allocator_wraps_without_reusing_busy_ports() {
        let mut next = u16::MAX;
        assert_eq!(
            allocate_local_port(&mut next, |port| port == u16::MAX),
            Some(FIRST_LOCAL_PORT)
        );
        assert_eq!(next, FIRST_LOCAL_PORT + 1);
    }

    #[test]
    fn local_port_allocator_reports_exhaustion() {
        let mut next = FIRST_LOCAL_PORT;
        assert_eq!(allocate_local_port(&mut next, |_| true), None);
        assert_eq!(next, FIRST_LOCAL_PORT);
    }
}
