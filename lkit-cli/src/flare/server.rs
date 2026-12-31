use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::handshake::{Pending, Ready};
use crate::deployment::config::FlareDevices;
use landscape_terrain_proto::ipstack::{
    CONNECTION_CHANNEL_CAPACITY, INTERNAL_PORT, IpStack, MAX_PENDING_TO_STACK_BYTES, SERVER_ADDR,
    SocketHandle, StackMsg,
};
use landscape_terrain_proto::protocol::{
    TYPE_DATA, TYPE_DISCOVER, TYPE_KEEPALIVE, TYPE_TEARDOWN, frame, v6,
};
use landscape_terrain_proto::relay::{RelayReceiver, RelayWake, wait_for_poll};
use landscape_terrain_proto::transport::{Link, fmt_mac};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const STALE_AFTER: Duration = Duration::from_secs(45);
/// Allow time to compare the fingerprint on the device before confirming.
const PENDING_TIMEOUT: Duration = Duration::from_secs(300);
/// Minimum interval between repeated L2 send failure warnings per interface.
const SEND_WARN_INTERVAL: Duration = Duration::from_secs(5);
/// smoltcp listeners do not have a kernel-style accept backlog: one listener
/// can hold one SYN/connection. Keep a bounded pool so a burst of local
/// connections does not reset all but the first SYN.
const LISTENER_POOL_SIZE: usize = 64;

type ServerConnKey = ([u8; 6], SocketHandle, u64);
type ServerStackMsg = (ServerConnKey, StackMsg);

/// Max discovery and handshake frames per second per source MAC (anti-scanning,
/// session churn). A full token bucket refills at this rate.
const RATE_PER_SEC: f64 = 10.0;

/// Server-wide cap on discovery and handshake processing per second. The per-MAC
/// limiter can be bypassed by forging a fresh MAC per frame, so this global
/// bucket bounds CPU and peer-table growth regardless of spoofing.
const GLOBAL_RATE_PER_SEC: f64 = 200.0;

/// Max failed session-frame opens per second per MAC (DATA / KEEPALIVE /
/// TEARDOWN with a bad tag). Bounds the decrypt work a spoofed-frame flood
/// can force on the event loop; a legitimate session never fails opens.
const SESSION_FAIL_PER_SEC: f64 = 200.0;

/// Hard cap on the peer table. DISCOVER frames from unknown MACs are
/// dropped once it is full (spoofed-MAC floods must not grow memory
/// without bound).
const MAX_PEERS: usize = 4096;

/// Each established stack reserves 64 listener pairs of 64 KiB buffers.
/// Keep this separate from the much cheaper pending handshake limit.
const MAX_SESSIONS: usize = 16;

pub struct ServerConfig<'a> {
    pub devices: &'a FlareDevices,
    pub ethertype: u16,
    pub mac: Option<[u8; 6]>,
    pub psk: Option<&'a str>,
    pub device_name: &'a str,
    /// Ports returned in the encrypted READY and allowed for forwarding.
    pub forward_ports: &'a [u16],
    /// Discovery token: when non-empty, DISCOVER frames without it are
    /// ignored.
    pub discover_token: &'a str,
}

/// Per-peer connection state, keyed by the client's MAC address.
struct Peer {
    sid: Option<u32>,
    pending: Option<Pending>,
    pending_since: Option<Instant>,
    ready: Option<Ready>,
    /// Interface pinned when the handshake completes.
    ifindex: i32,
    stack: Option<IpStack>,
    poll_at: Option<tokio::time::Instant>,
    listeners: Vec<SocketHandle>,
    crypto: Option<v6::Transport>,
    conns: HashMap<SocketHandle, ServerConn>,
    pending_tx: HashMap<SocketHandle, VecDeque<Vec<u8>>>,
    next_generation: u64,
    to_tx: mpsc::Sender<ServerStackMsg>,
    allowed: Arc<[u16]>,
    last_seen: Instant,
}

impl Peer {
    fn has_active_pending(&self, now: Instant) -> bool {
        self.pending.is_some()
            && self
                .pending_since
                .is_some_and(|since| now.saturating_duration_since(since) <= PENDING_TIMEOUT)
    }
}

/// One relayed connection on the server side.
struct ServerConn {
    /// Bytes from the stack to the kernel socket (dialed service).
    from_tx: mpsc::Sender<RelayMsg>,
    generation: u64,
    close_after_flush: bool,
    peer_eof_sent: bool,
    /// Session teardown must also cancel relays blocked on the local service,
    /// including ones that have already consumed the peer's half-close.
    relay: Option<tokio::task::AbortHandle>,
}

impl Drop for ServerConn {
    fn drop(&mut self) {
        if let Some(relay) = &self.relay {
            relay.abort();
        }
    }
}

enum RelayMsg {
    Data(Vec<u8>),
    PeerEof,
}

/// Token bucket for control frames.
struct RateBucket {
    tokens: f64,
    rate: f64,
    last_refill: Instant,
    last_seen: Instant,
}

impl RateBucket {
    fn new(rate: f64) -> Self {
        let now = Instant::now();
        Self {
            tokens: rate,
            rate,
            last_refill: now,
            last_seen: now,
        }
    }

    fn has_token(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.last_seen = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.rate);
        self.tokens >= 1.0
    }

    fn allow(&mut self) -> bool {
        if self.has_token() {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl Default for RateBucket {
    fn default() -> Self {
        Self::new(RATE_PER_SEC)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepAction {
    Keep,
    TeardownSession,
    RemovePeer,
}

fn sweep_action(peer: &Peer, now: Instant) -> SweepAction {
    if peer.sid.is_some() {
        if now.saturating_duration_since(peer.last_seen) > STALE_AFTER {
            if peer.has_active_pending(now) {
                SweepAction::TeardownSession
            } else {
                SweepAction::RemovePeer
            }
        } else {
            SweepAction::Keep
        }
    } else if peer.has_active_pending(now) {
        SweepAction::Keep
    } else {
        SweepAction::RemovePeer
    }
}

fn sweep_peers(
    peers: &mut HashMap<[u8; 6], Peer>,
    pending_tx_bytes: &mut usize,
    now: Instant,
    mut on_teardown: impl FnMut([u8; 6], &mut Peer),
) -> Vec<([u8; 6], SweepAction)> {
    let actions: Vec<([u8; 6], SweepAction)> = peers
        .iter()
        .filter_map(|(mac, peer)| {
            let action = sweep_action(peer, now);
            (action != SweepAction::Keep).then_some((*mac, action))
        })
        .collect();
    for &(mac, action) in &actions {
        match action {
            SweepAction::Keep => {}
            SweepAction::TeardownSession => {
                if let Some(peer) = peers.get_mut(&mac) {
                    on_teardown(mac, peer);
                    teardown_peer(peer, pending_tx_bytes);
                }
            }
            SweepAction::RemovePeer => {
                if let Some(mut peer) = peers.remove(&mac) {
                    on_teardown(mac, &mut peer);
                    teardown_peer(&mut peer, pending_tx_bytes);
                }
            }
        }
    }
    for peer in peers.values_mut() {
        if peer.pending.is_some() && !peer.has_active_pending(now) {
            peer.pending = None;
            peer.pending_since = None;
        }
    }
    actions
}

struct SendWarnState {
    last_logged: Instant,
    suppressed: u64,
}

#[derive(Default)]
struct SendWarnLimiter {
    per_ifindex: HashMap<i32, SendWarnState>,
}

impl SendWarnLimiter {
    fn record(&mut self, ifindex: i32, now: Instant) -> Option<u64> {
        match self.per_ifindex.get_mut(&ifindex) {
            Some(state)
                if now.saturating_duration_since(state.last_logged) < SEND_WARN_INTERVAL =>
            {
                state.suppressed = state.suppressed.saturating_add(1);
                None
            }
            Some(state) => {
                let suppressed = state.suppressed;
                state.last_logged = now;
                state.suppressed = 0;
                Some(suppressed)
            }
            None => {
                self.per_ifindex.insert(
                    ifindex,
                    SendWarnState {
                        last_logged: now,
                        suppressed: 0,
                    },
                );
                Some(0)
            }
        }
    }

    fn retain_recent(&mut self, now: Instant) {
        self.per_ifindex
            .retain(|_, s| now.saturating_duration_since(s.last_logged) <= STALE_AFTER);
    }
}

fn send_frame(
    tx: &mut Link,
    warn_limiter: &mut SendWarnLimiter,
    ifindex: i32,
    mac: &[u8; 6],
    ethertype: u16,
    data: &[u8],
) {
    if let Err(e) = tx.send_on(ifindex, mac, ethertype, data)
        && let Some(suppressed) = warn_limiter.record(ifindex, Instant::now())
    {
        if suppressed > 0 {
            eprintln!(
                "  [server] send to {} on {} failed ({suppressed} suppressed): {e}",
                fmt_mac(mac),
                tx.ifname(ifindex)
            );
        } else {
            eprintln!(
                "  [server] send to {} on {} failed: {e}",
                fmt_mac(mac),
                tx.ifname(ifindex)
            );
        }
    }
}

fn listens_all(devices: &FlareDevices) -> bool {
    matches!(devices, FlareDevices::All)
        || matches!(devices, FlareDevices::Exclude { names } if names.is_empty())
}

// Never pass an empty list to Link::open: that API chooses a default interface.
// Keep the index too so replacing a device under the same name triggers a rebind.
fn matching_bindings(
    devices: &FlareDevices,
) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    if listens_all(devices) {
        return Ok(vec![("any".into(), 0)]);
    }
    let interfaces = landscape_terrain_proto::transport::list_interfaces()?
        .into_iter()
        .filter_map(|name| {
            let c_name = std::ffi::CString::new(name.as_str()).ok()?;
            let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
            Some((name, index))
        });
    Ok(filter_bindings(devices, interfaces))
}

fn bindings(devices: &FlareDevices) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    let selected = matching_bindings(devices)?;
    if selected.is_empty() {
        return Err("no Ethernet interface matches the Flare device selection".into());
    }
    Ok(selected)
}

fn filter_bindings(
    devices: &FlareDevices,
    interfaces: impl IntoIterator<Item = (String, u32)>,
) -> Vec<(String, u32)> {
    interfaces
        .into_iter()
        .filter(|(name, index)| *index != 0 && name != "any" && devices.matches(name))
        .collect()
}

#[cfg(test)]
fn select_bindings(
    devices: &FlareDevices,
    interfaces: impl IntoIterator<Item = (String, u32)>,
) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    let selected = filter_bindings(devices, interfaces);
    if selected.is_empty() {
        return Err("no Ethernet interface matches the Flare device selection".into());
    }
    Ok(selected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RescanOutcome {
    Unchanged,
    Rebound,
    Stop,
}

fn apply_rescan<L, E: std::fmt::Display>(
    next: Result<Vec<(String, u32)>, E>,
    bound: &mut Vec<(String, u32)>,
    tx: &mut L,
    open: impl FnOnce(&[(String, u32)]) -> Result<L, E>,
) -> RescanOutcome {
    match next {
        Ok(next) if next.is_empty() => {
            eprintln!(
                "  [server] no Ethernet interface matches the Flare device selection; stopping listener"
            );
            RescanOutcome::Stop
        }
        Ok(next) if next != *bound => match open(&next) {
            Ok(link) => {
                *tx = link;
                *bound = next;
                RescanOutcome::Rebound
            }
            Err(err) => {
                if bound.iter().all(|entry| next.contains(entry)) {
                    eprintln!("  [server] interface rescan failed, keeping current sockets: {err}");
                    RescanOutcome::Unchanged
                } else {
                    eprintln!(
                        "  [server] interface rescan failed after bound device left policy; stopping listener: {err}"
                    );
                    RescanOutcome::Stop
                }
            }
        },
        Ok(_) => RescanOutcome::Unchanged,
        Err(err) => {
            eprintln!("  [server] interface rescan failed, keeping current sockets: {err}");
            RescanOutcome::Unchanged
        }
    }
}

fn reconcile_peers_after_rebind(
    peers: &mut HashMap<[u8; 6], Peer>,
    bound: &[(String, u32)],
    pending_tx_bytes: &mut usize,
) {
    let active: std::collections::HashSet<i32> =
        bound.iter().map(|(_, index)| *index as i32).collect();
    peers.retain(|_, peer| {
        if peer.sid.is_some() && !active.contains(&peer.ifindex) {
            teardown_peer(peer, pending_tx_bytes);
        }
        if peer
            .pending
            .as_ref()
            .is_some_and(|pending| !active.contains(&pending.interface))
        {
            peer.pending = None;
            peer.pending_since = None;
        }
        peer.sid.is_some() || peer.pending.is_some()
    });
}

fn confirm_open(
    peer: &mut Peer,
    packet: &landscape_terrain_proto::protocol::frame::Frame<'_>,
    forward_ports: &[u16],
    open_rate: &mut RateBucket,
    now: Instant,
    has_session_slot: bool,
) -> Option<(Pending, Ready)> {
    if !peer.has_active_pending(now)
        || peer
            .pending
            .as_ref()
            .is_none_or(|p| p.sid != packet.session_id)
        || (peer.sid.is_none() && !has_session_slot)
        || !open_rate.has_token()
    {
        return None;
    }
    let reply = peer
        .pending
        .as_mut()
        .and_then(|p| p.confirm(packet, forward_ports))?;
    open_rate.tokens -= 1.0;
    let pending = peer.pending.take().expect("confirmed handshake");
    Some((pending, reply))
}

fn open_link(
    cfg: &ServerConfig<'_>,
    bound: &[(String, u32)],
) -> Result<Link, Box<dyn std::error::Error>> {
    let names: Vec<_> = bound.iter().map(|(name, _)| name.clone()).collect();
    Link::open(&names, cfg.ethertype, cfg.mac)
}

pub async fn run(
    cfg: &ServerConfig<'_>,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    report: Option<tokio::sync::watch::Sender<Vec<String>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut bound = bindings(cfg.devices)?;
    let mut tx = open_link(cfg, &bound)?;
    let mut rescan = tokio::time::interval(Duration::from_secs(2));
    rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    rescan.reset();
    let private = super::identity::identity()?;
    let public = v6::public_key(&private);
    let gate = v6::Discovery::new(cfg.psk);
    let mut open_rate = RateBucket::new(4.);
    let mut peers: HashMap<[u8; 6], Peer> = HashMap::new();
    let mut rate: HashMap<[u8; 6], RateBucket> = HashMap::new();
    let mut fail_rate: HashMap<[u8; 6], RateBucket> = HashMap::new();
    let mut global_rate = RateBucket::new(GLOBAL_RATE_PER_SEC);
    let mut send_warn = SendWarnLimiter::default();

    if let Some(tx_status) = &report {
        tx_status.send_replace(tx.names().to_vec());
    }
    let allowed: Arc<[u16]> = Arc::from(cfg.forward_ports);
    let (to_tx, mut to_rx) = mpsc::channel::<ServerStackMsg>(512);
    let mut pending_tx_bytes = 0usize;
    println!(
        "server '{}' ready on {} (ethertype 0x{:04x}, forward ports: {})",
        cfg.device_name,
        devs_display(tx.names()),
        cfg.ethertype,
        cfg.forward_ports
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );

    let relay_wake = RelayWake::<ServerConnKey>::default();
    let mut sweep_timer = tokio::time::interval(SWEEP_INTERVAL);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    let sig = match shutdown {
        Some(rx) => landscape_terrain_proto::concurrency::spawn_task(
            crate::task_names::FLARE_SHUTDOWN,
            async move {
                let _ = rx.await;
                let _ = shutdown_tx.send(());
            },
        ),
        None => landscape_terrain_proto::concurrency::spawn_task(
            crate::task_names::FLARE_SHUTDOWN,
            async move {
                wait_for_shutdown().await;
                let _ = shutdown_tx.send(());
            },
        ),
    };
    let mut rescan_stopped = false;
    loop {
        let deadline = peers.values().filter_map(|peer| peer.poll_at).min();
        tokio::select! {
            _ = &mut shutdown_rx => break,
            _ = rescan.tick(), if !listens_all(cfg.devices) => {
                match apply_rescan(matching_bindings(cfg.devices), &mut bound, &mut tx, |next| {
                    open_link(cfg, next)
                }) {
                    RescanOutcome::Unchanged => {}
                    RescanOutcome::Rebound => {
                        reconcile_peers_after_rebind(&mut peers, &bound, &mut pending_tx_bytes);
                        if let Some(tx_status) = &report {
                            tx_status.send_replace(tx.names().to_vec());
                        }
                        println!("  [server] listening on {}", devs_display(tx.names()));
                    }
                    RescanOutcome::Stop => {
                        rescan_stopped = true;
                        break;
                    }
                }
            }
            r = tx.recv_with_meta(cfg.ethertype) => {
                let (f, ifindex) = r?;
                let Ok(l) = v6::decode(&f.payload) else {
                    continue;
                };
                let mac = f.src;
                match l.msg_type {
                    TYPE_DISCOVER | v6::HELLO => {
                        if !global_rate.allow()
                            || (rate.len() >= MAX_PEERS && !rate.contains_key(&mac))
                            || !rate_allow(&mut rate, &mac)
                        {
                            continue;
                        }
                        let Some(body) = gate.open(&l) else { continue };
                        if l.msg_type == TYPE_DISCOVER {
                            if body.len() < 8 || body[8..] != *cfg.discover_token.as_bytes() {
                                continue;
                            }
                            println!(
                                "discover {} via interface {}",
                                u64::from_be_bytes(body[..8].try_into().expect("8 bytes")),
                                ifindex
                            );
                            let mut answer = body[..8].to_vec();
                            answer.extend_from_slice(&public);
                            answer.extend_from_slice(cfg.device_name.as_bytes());
                            match gate.encode(frame::TYPE_RESP, 0, &answer) {
                                Ok(raw) => send_frame(
                                    &mut tx,
                                    &mut send_warn,
                                    ifindex,
                                    &mac,
                                    cfg.ethertype,
                                    &raw,
                                ),
                                Err(e) => eprintln!(
                                    "  [server] failed to encode discovery response for {}: {e}",
                                    fmt_mac(&mac)
                                ),
                            }
                        } else {
                            if l.session_id == 0
                                || body.get(..32) != Some(public.as_slice())
                                || (peers.len() >= MAX_PEERS && !peers.contains_key(&mac))
                            {
                                continue;
                            }
                            let needs_new = peers
                                .get(&mac)
                                .and_then(|peer| peer.pending.as_ref())
                                .is_none_or(|p| p.sid != l.session_id);
                            if needs_new {
                                let Some(p) = Pending::new(l.session_id, ifindex, &body[32..], &private)
                                else {
                                    continue;
                                };
                                let now = Instant::now();
                                let peer = peers
                                    .entry(mac)
                                    .or_insert_with(|| new_peer(to_tx.clone(), allowed.clone()));
                                peer.pending = Some(p);
                                peer.pending_since = Some(now);
                                if peer.sid.is_none() {
                                    peer.last_seen = now;
                                }
                            }
                            if let Some(p) = peers.get(&mac).and_then(|peer| peer.pending.as_ref()) {
                                send_frame(
                                    &mut tx,
                                    &mut send_warn,
                                    p.interface,
                                    &mac,
                                    cfg.ethertype,
                                    &p.welcome,
                                );
                            }
                        }
                    }
                    v6::OPEN => {
                        let Some(peer) = peers.get(&mac) else { continue };
                        if !global_rate.allow() || !rate_allow(&mut rate, &mac) {
                            continue;
                        }
                        if peer.sid == Some(l.session_id)
                            && let Some(reply) = peer.ready.as_ref().filter(|r| r.matches(&l)) {
                            send_frame(&mut tx, &mut send_warn, peer.ifindex, &mac, cfg.ethertype, &reply.encrypted);
                            continue;
                        }
                        let now = Instant::now();
                        let has_session_slot =
                            peers.values().filter(|p| p.sid.is_some()).count() < MAX_SESSIONS;
                        let peer = peers.get_mut(&mac).expect("peer checked above");
                        let Some((pending, reply)) = confirm_open(
                            peer,
                            &l,
                            cfg.forward_ports,
                            &mut open_rate,
                            now,
                            has_session_slot,
                        ) else {
                            continue;
                        };
                        peer.pending_since = None;
                        teardown_peer(peer, &mut pending_tx_bytes);
                        let mut stack = IpStack::new(SERVER_ADDR);
                        peer.listeners = (0..LISTENER_POOL_SIZE)
                            .map(|_| stack.add_listener(INTERNAL_PORT))
                            .collect();
                        peer.stack = Some(stack);
                        peer.poll_at = Some(tokio::time::Instant::now());
                        peer.sid = Some(pending.sid);
                        peer.crypto = Some(pending.channel);
                        peer.ifindex = pending.interface;
                        peer.last_seen = now;
                        send_frame(&mut tx, &mut send_warn, peer.ifindex, &mac, cfg.ethertype, &reply.encrypted);
                        peer.ready = Some(reply);
                        println!("client {} connected, session {}", fmt_mac(&mac), pending.sid);
                    }
                    TYPE_KEEPALIVE => {
                        let Some(peer) = peers.get_mut(&mac) else {
                            continue;
                        };
                        if peer.sid != Some(l.session_id) {
                            continue;
                        }
                        let Some(crypto) = peer.crypto.as_mut() else {
                            continue;
                        };
                        if open_session(crypto, &l, &mut fail_rate, mac).is_none() {
                            continue;
                        }
                        peer.last_seen = Instant::now();
                        match crypto.seal(TYPE_KEEPALIVE, l.session_id, &[]) {
                            Ok(echo) => {
                                send_frame(
                                    &mut tx,
                                    &mut send_warn,
                                    peer.ifindex,
                                    &mac,
                                    cfg.ethertype,
                                    &echo,
                                );
                            }
                            Err(e) => {
                                eprintln!(
                                    "  [server] session {} for {} failed to seal keepalive, tearing down: {e}",
                                    l.session_id,
                                    fmt_mac(&mac)
                                );
                                teardown_peer(peer, &mut pending_tx_bytes);
                            }
                        }
                    }
                    TYPE_DATA => {
                        let Some(peer) = peers.get_mut(&mac) else {
                            continue;
                        };
                        if peer.sid != Some(l.session_id) {
                            continue;
                        }
                        let Some(crypto) = peer.crypto.as_mut() else {
                            continue;
                        };
                        let Some(plain) = open_session(crypto, &l, &mut fail_rate, mac) else {
                            continue;
                        };
                        peer.last_seen = Instant::now();
                        if let Some(stack) = peer.stack.as_mut() {
                            stack.push_packet(&plain);
                            pump_peer(
                                peer,
                                &mac,
                                &mut tx,
                                &mut send_warn,
                                cfg.ethertype,
                                l.session_id,
                                &mut pending_tx_bytes,
                                &relay_wake,
                            );
                        }
                    }
                    TYPE_TEARDOWN => {
                        let mut drop_peer = false;
                        if let Some(peer) = peers.get_mut(&mac)
                            && peer.sid == Some(l.session_id)
                            && let Some(crypto) = peer.crypto.as_mut()
                        {
                            drop_peer = open_session(crypto, &l, &mut fail_rate, mac).is_some();
                        }
                        if drop_peer {
                            println!("client {} sent teardown, dropping session", fmt_mac(&mac));
                            let now = Instant::now();
                            if let Some(peer) = peers.get_mut(&mac) {
                                teardown_peer(peer, &mut pending_tx_bytes);
                                if !peer.has_active_pending(now) {
                                    peers.remove(&mac);
                                }
                            }
                        }
                    }
                    t => println!(
                        "  [server] {} from {} ignored",
                        frame::type_name(t),
                        fmt_mac(&mac)
                    ),
                }
            }
            Some(((mac, h, generation), msg)) = to_rx.recv(), if pending_tx_bytes < MAX_PENDING_TO_STACK_BYTES => {
                if let Some(peer) = peers.get_mut(&mac)
                    && peer
                        .conns
                        .get(&h)
                        .is_some_and(|conn| conn.generation == generation) {
                        match msg {
                            StackMsg::Data(b) => {
                                pending_tx_bytes += b.len();
                                peer.pending_tx.entry(h).or_default().push_back(b);
                            }
                            StackMsg::Close => {
                                if let Some(stack) = peer.stack.as_mut() {
                                    if peer.pending_tx.contains_key(&h) {
                                        peer.conns.get_mut(&h).unwrap().close_after_flush = true;
                                    } else {
                                        stack.close_socket(h);
                                    }
                                }
                            }
                        }
                        if let Some(sid) = peer.sid {
                            pump_peer(
                                peer,
                                &mac,
                                &mut tx,
                                &mut send_warn,
                                cfg.ethertype,
                                sid,
                                &mut pending_tx_bytes,
                                &relay_wake,
                            );
                        }
                    }
            }
            keys = relay_wake.recv() => {
                let ready = ready_peers(&peers, keys);
                for mac in ready {
                    if let Some(peer) = peers.get_mut(&mac)
                        && let Some(sid) = peer.sid {
                        pump_peer(
                            peer,
                            &mac,
                            &mut tx,
                            &mut send_warn,
                            cfg.ethertype,
                            sid,
                            &mut pending_tx_bytes,
                            &relay_wake,
                        );
                    }
                }
            }
            _ = wait_for_poll(deadline) => {
                let now = tokio::time::Instant::now();
                let due = due_peers(&peers, now);
                for mac in due {
                    if let Some(peer) = peers.get_mut(&mac)
                        && let Some(sid) = peer.sid {
                        pump_peer(
                            peer,
                            &mac,
                            &mut tx,
                            &mut send_warn,
                            cfg.ethertype,
                            sid,
                            &mut pending_tx_bytes,
                            &relay_wake,
                        );
                    }
                }
            }
            _ = sweep_timer.tick() => {
                let now = Instant::now();
                rate.retain(|_, b| now.saturating_duration_since(b.last_seen) <= STALE_AFTER);
                fail_rate.retain(|_, b| now.saturating_duration_since(b.last_seen) <= STALE_AFTER);
                send_warn.retain_recent(now);
                let actions = sweep_peers(&mut peers, &mut pending_tx_bytes, now, |mac, peer| {
                    if let (Some(sid), Some(crypto)) = (peer.sid, peer.crypto.as_mut())
                        && let Ok(raw) = crypto.seal(TYPE_TEARDOWN, sid, &[])
                    {
                        send_frame(&mut tx, &mut send_warn, peer.ifindex, &mac, cfg.ethertype, &raw);
                    }
                });
                for (mac, action) in actions {
                    match action {
                        SweepAction::TeardownSession => {
                            println!(
                                "  peer {} session timed out, keeping pending handshake",
                                fmt_mac(&mac)
                            );
                        }
                        SweepAction::RemovePeer => {
                            println!("  peer {} timed out, dropped", fmt_mac(&mac));
                        }
                        SweepAction::Keep => {}
                    }
                }
            }
        }
    }
    sig.abort();

    // Graceful shutdown: tell every live peer before we disappear so the
    // clients can reconnect immediately instead of timing out on keepalives.
    // The loop is synchronous (fast sendto syscalls), but bound it anyway:
    // a wedged driver must not hold the exit hostage.
    let peers_left = peers.len();
    let notified = tokio::time::timeout(Duration::from_secs(2), async {
        let mut n = 0;
        for (mac, peer) in peers.iter_mut() {
            if let (Some(sid), Some(crypto)) = (peer.sid, peer.crypto.as_mut()) {
                let Ok(raw) = crypto.seal(TYPE_TEARDOWN, sid, &[]) else {
                    continue;
                };
                if tx.send_on(peer.ifindex, mac, cfg.ethertype, &raw).is_ok() {
                    n += 1;
                }
            }
        }
        n
    })
    .await
    .unwrap_or(0);
    println!("server shutdown, {notified}/{peers_left} peer(s) notified");
    if rescan_stopped {
        return Err("Flare listener stopped after bound interface left device policy".into());
    }
    Ok(())
}

/// Resolves once SIGINT or SIGTERM arrives.
async fn wait_for_shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("installing SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

fn ready_peers(
    peers: &HashMap<[u8; 6], Peer>,
    keys: Vec<ServerConnKey>,
) -> std::collections::HashSet<[u8; 6]> {
    keys.into_iter()
        .filter_map(|(mac, h, generation)| {
            peers
                .get(&mac)?
                .conns
                .get(&h)
                .is_some_and(|conn| conn.generation == generation)
                .then_some(mac)
        })
        .collect()
}

fn due_peers(peers: &HashMap<[u8; 6], Peer>, now: tokio::time::Instant) -> Vec<[u8; 6]> {
    peers
        .iter()
        .filter_map(|(mac, peer)| peer.poll_at.filter(|at| *at <= now).map(|_| *mac))
        .collect()
}

fn rate_allow(map: &mut HashMap<[u8; 6], RateBucket>, mac: &[u8; 6]) -> bool {
    map.entry(*mac).or_default().allow()
}

/// Charge only failed decryptions. Authenticated data is limited by the relay, not this bucket.
fn open_session(
    crypto: &mut v6::Transport,
    frame: &frame::Frame<'_>,
    failures: &mut HashMap<[u8; 6], RateBucket>,
    mac: [u8; 6],
) -> Option<Vec<u8>> {
    let budget = failures
        .entry(mac)
        .or_insert_with(|| RateBucket::new(SESSION_FAIL_PER_SEC));
    if !budget.has_token() {
        return None;
    }
    let plaintext = crypto.open(frame);
    if plaintext.is_none() {
        budget.tokens -= 1.0;
    }
    plaintext
}

fn new_peer(to_tx: mpsc::Sender<ServerStackMsg>, allowed: Arc<[u16]>) -> Peer {
    Peer {
        sid: None,
        pending: None,
        pending_since: None,
        ready: None,
        ifindex: 0,

        stack: None,
        poll_at: None,
        listeners: Vec::new(),
        crypto: None,
        conns: HashMap::new(),
        pending_tx: HashMap::new(),
        next_generation: 1,
        to_tx,
        allowed,
        last_seen: Instant::now(),
    }
}

/// Drop the peer's stack, session crypto and connections (kernel sockets
/// close via the channels; their tasks exit).
fn teardown_peer(peer: &mut Peer, pending_tx_bytes: &mut usize) {
    let dropped = peer
        .pending_tx
        .values()
        .flatten()
        .map(Vec::len)
        .sum::<usize>();
    *pending_tx_bytes = pending_tx_bytes.saturating_sub(dropped);
    peer.sid = None;
    peer.ready = None;
    peer.stack = None;
    peer.poll_at = None;
    peer.listeners.clear();
    peer.crypto = None;
    peer.conns.clear();
    peer.pending_tx.clear();
}

/// Poll the peer's stack, seal outbound IP packets, and send them over the link.
/// Transient `send_on` failures are logged and ignored (L2/TCP recover); a
/// per-peer `seal` failure tears down only that peer and returns `false`.
fn flush_outbound(
    peer: &mut Peer,
    peer_mac: &[u8; 6],
    tx: &mut Link,
    warn_limiter: &mut SendWarnLimiter,
    ethertype: u16,
    sid: u32,
    pending_tx_bytes: &mut usize,
) -> bool {
    let packets = match peer.stack.as_mut() {
        Some(stack) => stack.poll(),
        None => return false,
    };
    let Some(crypto) = peer.crypto.as_mut() else {
        return false;
    };
    let mut seal_err = None;
    for pkt in packets {
        match crypto.seal(TYPE_DATA, sid, &pkt) {
            Ok(raw) => send_frame(tx, warn_limiter, peer.ifindex, peer_mac, ethertype, &raw),
            Err(e) => {
                seal_err = Some(e);
                break;
            }
        }
    }
    if let Some(e) = seal_err {
        eprintln!(
            "  [server] session {sid} for {} failed to seal data, tearing down: {e}",
            fmt_mac(peer_mac)
        );
        teardown_peer(peer, pending_tx_bytes);
        return false;
    }
    true
}

/// Pump one peer's stack: accept new internal connections, send outbound IP
/// packets back to the peer (sealed), and move bytes between the stack and
/// the dialed kernel sockets.
#[allow(clippy::too_many_arguments)]
fn pump_peer(
    peer: &mut Peer,
    peer_mac: &[u8; 6],
    tx: &mut Link,
    warn_limiter: &mut SendWarnLimiter,
    ethertype: u16,
    sid: u32,
    pending_tx_bytes: &mut usize,
    relay_wake: &RelayWake<ServerConnKey>,
) {
    if peer.stack.is_none() || peer.crypto.is_none() {
        return;
    }

    // Process ingress before accepting sockets or draining their buffers.
    if !flush_outbound(
        peer,
        peer_mac,
        tx,
        warn_limiter,
        ethertype,
        sid,
        pending_tx_bytes,
    ) {
        return;
    }

    let Some(stack) = peer.stack.as_mut() else {
        return;
    };

    for listener in &mut peer.listeners {
        if let Some((h, new_listener)) = stack.accept(*listener, INTERNAL_PORT) {
            *listener = new_listener;
            let (from_tx, from_rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
            let generation = peer.next_generation;
            peer.next_generation = peer.next_generation.wrapping_add(1).max(1);
            let relay = landscape_terrain_proto::concurrency::spawn_task(
                crate::task_names::FLARE_CONNECTION,
                server_conn_task(
                    *peer_mac,
                    h,
                    generation,
                    peer.to_tx.clone(),
                    relay_wake.watch((*peer_mac, h, generation), from_rx),
                    peer.allowed.clone(),
                ),
            );
            peer.conns.insert(
                h,
                ServerConn {
                    from_tx,
                    generation,
                    close_after_flush: false,
                    peer_eof_sent: false,
                    relay: Some(relay.abort_handle()),
                },
            );
        }
    }

    let handles: Vec<SocketHandle> = peer.conns.keys().copied().collect();
    let mut reap: Vec<SocketHandle> = Vec::new();
    for h in handles {
        if let Some(q) = peer.pending_tx.get_mut(&h) {
            while let Some(front) = q.front_mut() {
                let n = stack.send_bytes(h, front);
                if n == 0 {
                    break;
                }
                *pending_tx_bytes = pending_tx_bytes.saturating_sub(n);
                front.drain(..n);
                if front.is_empty() {
                    q.pop_front();
                }
            }
            if q.is_empty() {
                peer.pending_tx.remove(&h);
            }
        }
        if !peer.pending_tx.contains_key(&h) && peer.conns[&h].close_after_flush {
            stack.close_socket(h);
            peer.conns.get_mut(&h).unwrap().close_after_flush = false;
        }

        let mut buf = [0u8; 4096];
        loop {
            let Ok(permit) = peer.conns[&h].from_tx.try_reserve() else {
                break;
            };
            let n = stack.recv_bytes(h, &mut buf);
            if n == 0 {
                break;
            }
            permit.send(RelayMsg::Data(buf[..n].to_vec()));
        }

        let from_drained = peer.conns[&h].from_tx.is_closed()
            || peer.conns[&h].from_tx.capacity() == peer.conns[&h].from_tx.max_capacity();
        if stack.socket_closed(h) && from_drained {
            reap.push(h);
        } else if stack.peer_eof(h) && !peer.conns[&h].peer_eof_sent {
            match peer.conns[&h].from_tx.try_send(RelayMsg::PeerEof) {
                Ok(()) => peer.conns.get_mut(&h).unwrap().peer_eof_sent = true,
                Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => stack.close_socket(h),
            }
        }
    }
    for h in reap {
        stack.remove_socket(h);
        if let Some(q) = peer.pending_tx.remove(&h) {
            let dropped = q.iter().map(Vec::len).sum::<usize>();
            *pending_tx_bytes = pending_tx_bytes.saturating_sub(dropped);
        }
        peer.conns.remove(&h);
    }
    // Flush writes, FINs and receive-window updates in this turn, rather
    // than relying on a later periodic tick to advance the stack.
    if !flush_outbound(
        peer,
        peer_mac,
        tx,
        warn_limiter,
        ethertype,
        sid,
        pending_tx_bytes,
    ) {
        return;
    }
    if let Some(stack) = peer.stack.as_mut() {
        peer.poll_at = stack
            .poll_delay()
            .map(|delay| tokio::time::Instant::now() + delay);
    }
}

/// Server side of one relayed connection: read the 2-byte target port from
/// the stream, dial 127.0.0.1:<port>, then bridge both directions.
async fn server_conn_task(
    peer_mac: [u8; 6],
    handle: SocketHandle,
    generation: u64,
    to_tx: mpsc::Sender<ServerStackMsg>,
    mut from_rx: RelayReceiver<RelayMsg, ServerConnKey>,
    allowed: Arc<[u16]>,
) {
    let mut header = Vec::new();
    while header.len() < 2 {
        match from_rx.recv().await {
            Some(RelayMsg::Data(b)) => header.extend_from_slice(&b),
            Some(RelayMsg::PeerEof) | None => {
                signal_close(&to_tx, peer_mac, handle, generation).await;
                return;
            }
        }
    }
    let dst = u16::from_be_bytes([header[0], header[1]]);
    if !allowed.contains(&dst) {
        println!("  [server] forward to 127.0.0.1:{dst} not allowed, closing");
        let _ = to_tx
            .send(((peer_mac, handle, generation), StackMsg::Close))
            .await;
        return;
    }
    let remote = match TcpStream::connect(("127.0.0.1", dst)).await {
        Ok(s) => s,
        Err(e) => {
            println!("  [server] dial 127.0.0.1:{dst} failed: {e}");
            signal_close(&to_tx, peer_mac, handle, generation).await;
            return;
        }
    };
    let (mut remote_read, mut remote_write) = remote.into_split();
    let extra = &header[2..];
    if !extra.is_empty() && remote_write.write_all(extra).await.is_err() {
        signal_close(&to_tx, peer_mac, handle, generation).await;
        return;
    }

    let mut buf = vec![0u8; 8192];
    let mut writer_done = false;
    let mut reader_done = false;
    let writer = relay_remote_writer(from_rx, remote_write);
    tokio::pin!(writer);
    loop {
        tokio::select! {
            result = &mut writer, if !writer_done => {
                writer_done = true;
                if result.is_err() {
                    if !reader_done {
                        signal_close(&to_tx, peer_mac, handle, generation).await;
                    }
                    return;
                }
                if reader_done {
                    return;
                }
            },
            r = remote_read.read(&mut buf), if !reader_done => match r {
                Ok(0) => {
                    signal_close(&to_tx, peer_mac, handle, generation).await;
                    reader_done = true;
                    if writer_done {
                        return;
                    }
                }
                Ok(n) => {
                    if to_tx
                        .send(((peer_mac, handle, generation), StackMsg::Data(buf[..n].to_vec())))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => {
                    signal_close(&to_tx, peer_mac, handle, generation).await;
                    return;
                }
            },
        }
    }
}

async fn relay_remote_writer(
    mut from_rx: RelayReceiver<RelayMsg, ServerConnKey>,
    mut remote_write: tokio::net::tcp::OwnedWriteHalf,
) -> Result<(), ()> {
    while let Some(message) = from_rx.recv().await {
        match message {
            RelayMsg::Data(bytes) => remote_write.write_all(&bytes).await.map_err(|_| ())?,
            RelayMsg::PeerEof => {
                remote_write.shutdown().await.map_err(|_| ())?;
                return Ok(());
            }
        }
    }
    // A missing producer means the session/connection disappeared, not a TCP
    // half-close. Only the explicit PeerEof message permits waiting for replies.
    Err(())
}

async fn signal_close(
    to_tx: &mpsc::Sender<ServerStackMsg>,
    peer_mac: [u8; 6],
    handle: SocketHandle,
    generation: u64,
) {
    let _ = to_tx
        .send(((peer_mac, handle, generation), StackMsg::Close))
        .await;
}

fn devs_display(names: &[String]) -> String {
    if names.len() == 1 && names[0] == "any" {
        "all interfaces".to_string()
    } else {
        names.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_bindings_follow_available_names_and_recreated_interfaces() {
        let include: FlareDevices = "eth0,eth1".parse().unwrap();
        let exclude = FlareDevices::exclude("wan0").unwrap();
        let select = |policy: &FlareDevices, rows: &[(&str, u32)]| {
            select_bindings(
                policy,
                rows.iter().map(|(name, idx)| (name.to_string(), *idx)),
            )
        };
        let initial = [("wan0", 1), ("eth0", 2), ("eth1", 0), ("any", 3)];
        assert_eq!(select(&include, &initial).unwrap(), [("eth0".into(), 2)]);
        assert_eq!(select(&exclude, &initial).unwrap(), [("eth0".into(), 2)]);
        for policy in [&include, &exclude] {
            assert!(select(policy, &[("wan0", 1)]).is_err());
            assert_eq!(
                select(policy, &[("eth0", 4), ("eth1", 5)]).unwrap(),
                [("eth0".into(), 4), ("eth1".into(), 5)]
            );
        }
        assert_eq!(bindings(&FlareDevices::All).unwrap(), [("any".into(), 0)]);
    }

    struct RelayFixture {
        from_tx: mpsc::Sender<RelayMsg>,
        task: tokio::task::JoinHandle<()>,
        remote: TcpStream,
        to_rx: mpsc::Receiver<ServerStackMsg>,
        handle: SocketHandle,
    }

    async fn relay_fixture() -> RelayFixture {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = IpStack::new(SERVER_ADDR).add_listener(INTERNAL_PORT);
        let (from_tx, from_rx) = mpsc::channel(4);
        let (to_tx, to_rx) = mpsc::channel(4);
        from_tx
            .send(RelayMsg::Data(port.to_be_bytes().to_vec()))
            .await
            .unwrap();
        let task = tokio::spawn(server_conn_task(
            [1; 6],
            handle,
            1,
            to_tx,
            RelayWake::default().watch(([1; 6], handle, 1), from_rx),
            Arc::from([port]),
        ));
        let (remote, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("relay must connect to the ephemeral local service")
            .unwrap();
        RelayFixture {
            from_tx,
            task,
            remote,
            to_rx,
            handle,
        }
    }

    #[tokio::test]
    async fn disappearing_relay_channel_closes_the_local_socket() {
        let RelayFixture {
            from_tx,
            task,
            mut remote,
            mut to_rx,
            ..
        } = relay_fixture().await;
        drop(from_tx);
        // Keep the local service open and silent: its EOF must not be needed
        // for the relay to terminate after losing the session's channel.
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("a vanished session must terminate its relay")
            .unwrap();
        assert!(matches!(to_rx.recv().await, Some((_, StackMsg::Close))));
        assert_eq!(remote.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn session_teardown_cancels_half_closed_relays() {
        // Explicit peer teardown and dropping the entire server both own the
        // lifetime of the relay, including after a successful TCP half-close.
        for drop_server in [false, true] {
            tokio::time::timeout(Duration::from_secs(2), async {
                let RelayFixture {
                    from_tx,
                    task,
                    mut remote,
                    mut to_rx,
                    handle,
                } = relay_fixture().await;
                let (to_tx, _) = mpsc::channel(1);
                let mut peer = new_peer(to_tx, Arc::from([]));
                peer.conns.insert(
                    handle,
                    ServerConn {
                        from_tx,
                        generation: 1,
                        close_after_flush: false,
                        peer_eof_sent: false,
                        relay: Some(task.abort_handle()),
                    },
                );
                peer.conns[&handle]
                    .from_tx
                    .send(RelayMsg::PeerEof)
                    .await
                    .unwrap();
                assert_eq!(remote.read(&mut [0]).await.unwrap(), 0);
                assert!(!task.is_finished(), "half-close must preserve replies");
                remote.write_all(b"reply after EOF").await.unwrap();
                let mut reply = Vec::new();
                while reply.len() < b"reply after EOF".len() {
                    let (_, StackMsg::Data(bytes)) = to_rx.recv().await.unwrap() else {
                        panic!("half-close must forward the local service's reply");
                    };
                    reply.extend(bytes);
                }
                assert_eq!(reply, b"reply after EOF");
                if drop_server {
                    drop(HashMap::from([([1; 6], peer)]));
                } else {
                    teardown_peer(&mut peer, &mut 0);
                }
                assert!(task.await.unwrap_err().is_cancelled());
                // The remote service remains open until after the cancelled
                // relay is joined, so service cooperation cannot hide leaks.
                drop(remote);
            })
            .await
            .expect("session teardown must release half-closed relays");
        }
    }

    #[test]
    fn deadlines_select_only_due_peers_and_teardown_clears_them() {
        let (tx, _) = mpsc::channel(1);
        let mut peers = HashMap::new();
        let now = tokio::time::Instant::now();
        for (mac, deadline) in [
            (1, None),
            (2, Some(now)),
            (3, Some(now + Duration::from_secs(30))),
        ] {
            let mut peer = new_peer(tx.clone(), Arc::from([]));
            peer.poll_at = deadline;
            peers.insert([mac; 6], peer);
        }
        assert_eq!(due_peers(&peers, now), vec![[2; 6]]);
        let mut pending_bytes = 0;
        teardown_peer(peers.get_mut(&[2; 6]).unwrap(), &mut pending_bytes);
        assert!(due_peers(&peers, now).is_empty());
    }

    #[test]
    fn capacity_wakes_ignore_stale_connections_and_coalesce_peers() {
        let (tx, _) = mpsc::channel(1);
        let mut peer = new_peer(tx, Arc::from([]));
        let mut stack = IpStack::new(SERVER_ADDR);
        let h = stack.add_listener(INTERNAL_PORT);
        let (from_tx, _) = mpsc::channel(1);
        peer.conns.insert(
            h,
            ServerConn {
                from_tx,
                generation: 2,
                close_after_flush: false,
                peer_eof_sent: false,
                relay: None,
            },
        );
        let peers = HashMap::from([([1; 6], peer)]);
        assert!(ready_peers(&peers, vec![([1; 6], h, 1), ([2; 6], h, 2)]).is_empty());
        assert_eq!(
            ready_peers(&peers, vec![([1; 6], h, 2), ([1; 6], h, 2)]),
            std::collections::HashSet::from([[1; 6]])
        );
    }

    #[test]
    fn rate_bucket_allows_burst_then_limits() {
        let mut b = RateBucket::new(RATE_PER_SEC);
        for _ in 0..10 {
            assert!(b.allow(), "initial tokens must be spendable");
        }
        assert!(!b.allow(), "drained bucket must refuse");
        std::thread::sleep(Duration::from_millis(300));
        assert!(b.allow(), "bucket must refill over time");
    }

    fn make_pending(sid: u32) -> Pending {
        let mut client = v6::handshake(sid, None).unwrap();
        let hello = v6::write_handshake(&mut client).unwrap();
        Pending::new(sid, 1, &hello, &[7; 32]).unwrap()
    }

    #[test]
    fn pending_handshake_and_established_session_expire_independently() {
        let (tx, _) = mpsc::channel(1);
        let mut peer = new_peer(tx, Arc::from([22]));
        let now = Instant::now();
        peer.sid = Some(1);
        peer.last_seen = now - STALE_AFTER - Duration::from_secs(1);
        peer.pending = Some(make_pending(2));
        peer.pending_since = Some(now);
        let mac = [1; 6];
        let mut peers = HashMap::from([(mac, peer)]);
        let mut bytes = 0;
        sweep_peers(&mut peers, &mut bytes, now, |_, _| {});
        assert!(peers[&mac].sid.is_none());
        assert_eq!(peers[&mac].pending.as_ref().unwrap().sid, 2);
        sweep_peers(
            &mut peers,
            &mut bytes,
            now + PENDING_TIMEOUT + Duration::from_secs(1),
            |_, _| {},
        );
        assert!(peers.is_empty());
    }

    #[tokio::test]
    async fn server_first_half_close_delivers_remaining_client_data_until_peer_eof() {
        let RelayFixture {
            from_tx,
            task,
            mut remote,
            mut to_rx,
            ..
        } = relay_fixture().await;

        remote.shutdown().await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), to_rx.recv())
            .await
            .expect("local service EOF must signal Close")
            .unwrap();
        assert!(matches!(msg, (_, StackMsg::Close)));
        assert!(
            !task.is_finished(),
            "server-first half-close must keep forwarding client writes"
        );

        from_tx
            .send(RelayMsg::Data(b"upload after server eof".to_vec()))
            .await
            .unwrap();
        from_tx.send(RelayMsg::PeerEof).await.unwrap();

        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), remote.read_to_end(&mut received))
            .await
            .expect("remaining client data and EOF must reach local service")
            .unwrap();
        assert_eq!(received, b"upload after server eof");

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("relay must exit cleanly once both halves close")
            .unwrap();
        assert!(
            to_rx.try_recv().is_err(),
            "PeerEof after server EOF must not send a duplicate StackMsg::Close"
        );
    }

    #[test]
    fn send_warn_limiter_coalesces_per_interface() {
        let mut limiter = SendWarnLimiter::default();
        let t0 = Instant::now();
        assert_eq!(limiter.record(2, t0), Some(0));
        assert_eq!(limiter.record(2, t0 + Duration::from_secs(1)), None);
        assert_eq!(limiter.record(2, t0 + Duration::from_secs(2)), None);
        assert_eq!(limiter.record(3, t0 + Duration::from_secs(2)), Some(0));
        assert_eq!(limiter.record(2, t0 + SEND_WARN_INTERVAL), Some(2));
        assert_eq!(
            limiter.record(2, t0 + SEND_WARN_INTERVAL + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn empty_exclude_list_uses_all_fast_path() {
        assert!(listens_all(&FlareDevices::All));
        assert!(listens_all(&FlareDevices::Exclude { names: vec![] }));
        assert!(!listens_all(&FlareDevices::Exclude {
            names: vec!["wan0".into()]
        }));
        assert!(!listens_all(&FlareDevices::Include {
            names: vec!["eth0".into()]
        }));
    }

    #[test]
    fn bogus_open_does_not_spend_open_rate_before_confirm() {
        let server_key = [7u8; 32];
        let mut client = v6::handshake(42, None).unwrap();
        let hello = v6::write_handshake(&mut client).unwrap();
        let pending = Pending::new(42, 1, &hello, &server_key).unwrap();
        let welcome = v6::decode(&pending.welcome).unwrap();
        v6::read_handshake(&mut client, welcome.payload).unwrap();
        let mut client_chan = v6::Transport::new(client).unwrap();

        let (tx, _) = mpsc::channel(1);
        let mut peer = new_peer(tx, Arc::from([22]));
        let now = Instant::now();
        peer.pending = Some(pending);
        peer.pending_since = Some(now);

        let mut open_rate = RateBucket::new(1.0);
        let bogus = landscape_terrain_proto::protocol::frame::Frame {
            version: v6::VERSION,
            msg_type: v6::OPEN,
            session_id: 42,
            seq: 0,
            len: 32,
            payload: &[0u8; 32],
        };
        for _ in 0..10 {
            assert!(confirm_open(&mut peer, &bogus, &[22], &mut open_rate, now, true).is_none());
        }
        assert!(
            open_rate.has_token(),
            "unauthenticated OPEN frames must not drain open_rate"
        );

        let valid_raw = client_chan.seal(v6::OPEN, 42, &[]).unwrap();
        let valid = v6::decode(&valid_raw).unwrap();
        assert!(confirm_open(&mut peer, &valid, &[22], &mut open_rate, now, true).is_some());
        assert!(
            !open_rate.has_token(),
            "authenticated OPEN must spend one open_rate token"
        );
    }

    #[test]
    fn rescan_failure_preserves_active_link_and_bindings() {
        let mut bound = vec![("eth0".to_string(), 2)];
        let mut active = "link-eth0";

        // Transient OS enumeration error keeps active link untouched.
        assert_eq!(
            apply_rescan(
                Err::<_, &str>("transient sysfs error"),
                &mut bound,
                &mut active,
                |_| Ok("should-not-open"),
            ),
            RescanOutcome::Unchanged
        );
        assert_eq!(bound, vec![("eth0".to_string(), 2)]);
        assert_eq!(active, "link-eth0");

        // Transient open_link() error when existing bound devices are still allowed
        // (e.g. a new veth9 vanished mid-rescan) keeps active link untouched.
        assert_eq!(
            apply_rescan(
                Ok(vec![("eth0".to_string(), 2), ("veth9".to_string(), 9)]),
                &mut bound,
                &mut active,
                |_| Err("ENODEV"),
            ),
            RescanOutcome::Unchanged
        );
        assert_eq!(bound, vec![("eth0".to_string(), 2)]);
        assert_eq!(active, "link-eth0");

        // Zero matching interfaces (e.g. eth0 renamed to excluded wan0) must stop
        // the listener rather than keeping the old socket bound to the excluded NIC.
        assert_eq!(
            apply_rescan(Ok::<_, &str>(vec![]), &mut bound, &mut active, |_| Ok(
                "should-not-open"
            ),),
            RescanOutcome::Stop
        );

        // If a currently bound device left policy and rebinding to the remaining
        // allowed devices fails, stop rather than staying bound to the excluded NIC.
        assert_eq!(
            apply_rescan(
                Ok(vec![("eth1".to_string(), 3)]),
                &mut bound,
                &mut active,
                |_| Err("ENODEV"),
            ),
            RescanOutcome::Stop
        );

        // Subsequent clean rescan updates both link and bindings.
        assert_eq!(
            apply_rescan(
                Ok::<_, &str>(vec![("eth0".to_string(), 2), ("eth1".to_string(), 3)]),
                &mut bound,
                &mut active,
                |_| Ok("link-eth0-eth1"),
            ),
            RescanOutcome::Rebound
        );
        assert_eq!(
            bound,
            vec![("eth0".to_string(), 2), ("eth1".to_string(), 3)]
        );
        assert_eq!(active, "link-eth0-eth1");
    }

    #[test]
    fn reconcile_peers_after_rebind_cleans_removed_ifindex_sessions_and_handshakes() {
        let (tx, _) = mpsc::channel(1);
        let mut removed_session = new_peer(tx.clone(), Arc::from([22]));
        removed_session.sid = Some(10);
        removed_session.ifindex = 3;
        removed_session.pending = Some(make_pending(11)); // interface = 1 (not in bound)
        removed_session.pending_since = Some(Instant::now());

        let mut kept_session = new_peer(tx.clone(), Arc::from([22]));
        kept_session.sid = Some(20);
        kept_session.ifindex = 2;
        kept_session.pending = Some(make_pending(21)); // interface = 1 (removed)
        kept_session.pending_since = Some(Instant::now());

        let mut peers = HashMap::from([([1; 6], removed_session), ([2; 6], kept_session)]);
        let mut pending_tx_bytes = 0;
        reconcile_peers_after_rebind(
            &mut peers,
            &[("eth0".to_string(), 2)],
            &mut pending_tx_bytes,
        );

        assert!(!peers.contains_key(&[1; 6]));
        let kept = peers
            .get(&[2; 6])
            .expect("session on still-bound eth0 must remain");
        assert_eq!(kept.sid, Some(20));
        assert!(
            kept.pending.is_none(),
            "pending handshake on removed ifindex must be cleared"
        );
    }
}
