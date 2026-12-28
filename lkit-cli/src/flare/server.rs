use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::login::{LoginReply, Pending};
use crate::deployment::config::FlareDevices;
use landscape_terrain_proto::ipstack::{
    CONNECTION_CHANNEL_CAPACITY, INTERNAL_PORT, IpStack, MAX_PENDING_TO_STACK_BYTES, SERVER_ADDR,
    SocketHandle, StackMsg,
};
use landscape_terrain_proto::protocol::{
    TYPE_AUTH_REQ, TYPE_DATA, TYPE_DISCOVER, TYPE_KEEPALIVE, TYPE_TEARDOWN, frame, v6,
};
use landscape_terrain_proto::relay::{RelayReceiver, RelayWake, wait_for_poll};
use landscape_terrain_proto::transport::{Link, fmt_mac};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const STALE_AFTER: Duration = Duration::from_secs(45);
/// Lifetime of an unauthenticated handshake (`Pending` or in-flight credential
/// verification), independent of any established session's `last_seen`.
const PENDING_TIMEOUT: Duration = Duration::from_secs(300);
/// Minimum interval between repeated L2 send failure warnings per interface.
const SEND_WARN_INTERVAL: Duration = Duration::from_secs(5);
/// smoltcp listeners do not have a kernel-style accept backlog: one listener
/// can hold one SYN/connection. Keep a bounded pool so a burst of local
/// connections does not reset all but the first SYN.
const LISTENER_POOL_SIZE: usize = 64;

type ServerConnKey = ([u8; 6], SocketHandle, u64);
type ServerStackMsg = (ServerConnKey, StackMsg);

/// Max DISCOVER/AUTH_REQ frames per second per source MAC (anti-scanning,
/// brute force and kick attempts). A full token bucket refills at this rate.
const RATE_PER_SEC: f64 = 10.0;

/// Server-wide cap on DISCOVER/AUTH_REQ processing per second. The per-MAC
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

/// AUTH_REQ failures before the source MAC is locked out, and the lockout
/// window (brute-force protection). Failures only count against MACs
/// WITHOUT an active session, and the server-wide budget bounds how many
/// MACs a spoofing attacker can lock out at all.
const MAX_AUTH_FAILS: u32 = 5;
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const AUTH_LOCKOUT: Duration = Duration::from_secs(60);

pub struct ServerConfig<'a> {
    pub devices: &'a FlareDevices,
    pub ethertype: u16,
    pub mac: Option<[u8; 6]>,
    pub psk: Option<&'a str>,
    pub device_name: &'a str,
    /// Ports returned in the authenticated ACK and allowed for forwarding.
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
    auth_in_flight: bool,
    login_generation: u64,
    login_sid: Option<u32>,
    login_reply: Option<LoginReply>,
    /// Interface used for the established session (pinned on AUTH success).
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
        (self.pending.is_some() || self.auth_in_flight)
            && self
                .pending_since
                .is_some_and(|since| now.saturating_duration_since(since) <= PENDING_TIMEOUT)
    }

    fn has_fresh_login_reply(&self, now: Instant) -> bool {
        self.login_reply.is_some() && now.saturating_duration_since(self.last_seen) <= STALE_AFTER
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

/// Per-MAC auth-failure tracking with lockout.
struct AuthGuard {
    fails: u32,
    window_start: Option<Instant>,
    locked_until: Option<Instant>,
    last_seen: Instant,
}

impl Default for AuthGuard {
    fn default() -> Self {
        Self {
            fails: 0,
            window_start: None,
            locked_until: None,
            last_seen: Instant::now(),
        }
    }
}

impl AuthGuard {
    fn blocked(&mut self) -> bool {
        self.blocked_at(Instant::now())
    }

    fn blocked_at(&mut self, now: Instant) -> bool {
        self.last_seen = now;
        match self.locked_until {
            Some(t) => now < t,
            None => false,
        }
    }

    #[cfg(test)]
    fn record_failure(&mut self) {
        self.record_failure_at(Instant::now());
    }

    fn record_failure_at(&mut self, now: Instant) {
        self.last_seen = now;
        if let Some(t) = self.locked_until {
            if now < t {
                // Already locked out: further failures must not extend the
                // lockout forever (a retrying client would never recover).
                return;
            }
            self.locked_until = None;
        }
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) <= AUTH_WINDOW => {
                self.fails += 1;
                if self.fails >= MAX_AUTH_FAILS {
                    self.locked_until = Some(now + AUTH_LOCKOUT);
                }
            }
            _ => {
                self.window_start = Some(now);
                self.fails = 1;
            }
        }
    }

    #[cfg(test)]
    fn record_success(&mut self) {
        self.record_success_at(Instant::now());
    }

    fn record_success_at(&mut self, now: Instant) {
        self.last_seen = now;
        self.fails = 0;
        self.window_start = None;
        self.locked_until = None;
    }
}

/// Record an authentication outcome. Per the brute-force lockout invariant,
/// failures only count against MACs without an active session so an L2
/// spoofer cannot lock out a live client's MAC.
fn record_auth_result(
    guards: &mut HashMap<[u8; 6], AuthGuard>,
    mac: [u8; 6],
    has_active_session: bool,
    ok: bool,
    now: Instant,
) {
    if ok {
        guards.entry(mac).or_default().record_success_at(now);
    } else if !has_active_session {
        guards.entry(mac).or_default().record_failure_at(now);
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
    } else if peer.has_active_pending(now) || peer.has_fresh_login_reply(now) {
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
        if (peer.pending.is_some() || peer.auth_in_flight) && !peer.has_active_pending(now) {
            peer.pending = None;
            peer.auth_in_flight = false;
            peer.pending_since = None;
            peer.login_sid = None;
            // Spawned login attempts always use generation >= 1, so resetting
            // to 0 invalidates any late completion for this expired handshake.
            peer.login_generation = 0;
        }
    }
    actions
}

fn accept_in_flight_auth(
    peers: &mut HashMap<[u8; 6], Peer>,
    mac: [u8; 6],
    attempt: u64,
    now: Instant,
) -> Option<&mut Peer> {
    let peer = peers.get_mut(&mac)?;
    if !peer.auth_in_flight || peer.login_generation != attempt {
        return None;
    }
    let fresh = peer
        .pending_since
        .is_some_and(|since| now.saturating_duration_since(since) <= PENDING_TIMEOUT);
    peer.auth_in_flight = false;
    peer.pending_since = None;
    if !fresh {
        peer.login_sid = None;
        peer.login_generation = 0;
        return None;
    }
    Some(peer)
}

fn clear_failed_auth_task(
    peers: &mut HashMap<[u8; 6], Peer>,
    in_flight_tasks: &mut HashMap<tokio::task::Id, ([u8; 6], u64)>,
    task_id: tokio::task::Id,
) {
    let Some((mac, attempt)) = in_flight_tasks.remove(&task_id) else {
        return;
    };
    if let Some(peer) = peers.get_mut(&mac)
        && peer.login_generation == attempt
    {
        peer.auth_in_flight = false;
        peer.pending_since = None;
        peer.login_sid = None;
        peer.login_generation = 0;
    }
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

// Never pass an empty list to Link::open: that API chooses a default interface.
// Keep the index too so replacing a device under the same name triggers a rebind.
fn bindings(devices: &FlareDevices) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    if *devices == FlareDevices::All {
        return Ok(vec![("any".into(), 0)]);
    }
    let interfaces = landscape_terrain_proto::transport::list_interfaces()?
        .into_iter()
        .filter_map(|name| {
            let c_name = std::ffi::CString::new(name.as_str()).ok()?;
            let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
            Some((name, index))
        });
    select_bindings(devices, interfaces)
}

fn select_bindings(
    devices: &FlareDevices,
    interfaces: impl IntoIterator<Item = (String, u32)>,
) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    let selected: Vec<_> = interfaces
        .into_iter()
        .filter(|(name, index)| *index != 0 && name != "any" && devices.matches(name))
        .collect();
    if selected.is_empty() {
        return Err("no Ethernet interface matches the Flare device selection".into());
    }
    Ok(selected)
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
) -> Result<(), Box<dyn std::error::Error>> {
    let mut bound = bindings(cfg.devices)?;
    let mut tx = open_link(cfg, &bound)?;
    let mut rescan = tokio::time::interval(Duration::from_secs(2));
    rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    rescan.reset();
    let private = super::auth::identity()?;
    let public = v6::public_key(&private);
    let gate = v6::Discovery::new(cfg.psk);
    let mut checks = tokio::task::JoinSet::<([u8; 6], u64, Pending, bool)>::new();
    let mut in_flight_tasks: HashMap<tokio::task::Id, ([u8; 6], u64)> = HashMap::new();
    let mut generation = 0u64;
    let mut login_rate = RateBucket::new(4.);
    let mut peers: HashMap<[u8; 6], Peer> = HashMap::new();
    let mut rate: HashMap<[u8; 6], RateBucket> = HashMap::new();
    let mut fail_rate: HashMap<[u8; 6], RateBucket> = HashMap::new();
    let mut guards: HashMap<[u8; 6], AuthGuard> = HashMap::new();
    let mut global_rate = RateBucket::new(GLOBAL_RATE_PER_SEC);
    let mut send_warn = SendWarnLimiter::default();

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
    loop {
        let deadline = peers.values().filter_map(|peer| peer.poll_at).min();
        tokio::select! {
            _ = &mut shutdown_rx => break,
            _ = rescan.tick(), if *cfg.devices != FlareDevices::All => {
                let next = bindings(cfg.devices)?;
                if next != bound {
                    tx = open_link(cfg, &next)?;
                    bound = next;
                    println!("  [server] listening on {}", devs_display(tx.names()));
                }
            }
            Some(result) = checks.join_next_with_id(), if !checks.is_empty() => {
                let (mac, attempt, mut pending, ok) = match result {
                    Ok((id, output)) => {
                        in_flight_tasks.remove(&id);
                        output
                    }
                    Err(join_err) => {
                        clear_failed_auth_task(&mut peers, &mut in_flight_tasks, join_err.id());
                        continue;
                    }
                };
                let now = Instant::now();
                let Some(peer) = accept_in_flight_auth(&mut peers, mac, attempt, now) else {
                    continue;
                };
                record_auth_result(&mut guards, mac, peer.sid.is_some(), ok, now);
                let (kind, ports) = if ok {
                    (
                        frame::TYPE_AUTH_ACK,
                        cfg.forward_ports
                            .iter()
                            .flat_map(|p| p.to_be_bytes())
                            .collect::<Vec<_>>(),
                    )
                } else {
                    (frame::TYPE_AUTH_NACK, Vec::new())
                };
                let encrypted = match pending.channel.seal(kind, pending.sid, &ports) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        eprintln!(
                            "  [server] failed to seal login reply for {}: {e}",
                            fmt_mac(&mac)
                        );
                        continue;
                    }
                };
                pending.reply.encrypted = encrypted;
                pending.reply.sid = pending.sid;
                pending.reply.interface = pending.interface;
                send_frame(
                    &mut tx,
                    &mut send_warn,
                    pending.interface,
                    &mac,
                    cfg.ethertype,
                    &pending.reply.encrypted,
                );
                peer.login_reply = Some(pending.reply);
                if !ok {
                    if peer.sid.is_none() {
                        peer.last_seen = now;
                    }
                    continue;
                }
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
                println!(
                    "client {} authenticated, session {}",
                    fmt_mac(&mac),
                    pending.sid
                );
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
                                .is_none_or(|p| p.login_sid != Some(l.session_id));
                            if needs_new {
                                let Some(p) = Pending::new(l.session_id, ifindex, &body[32..], &private)
                                else {
                                    continue;
                                };
                                let now = Instant::now();
                                let peer = peers
                                    .entry(mac)
                                    .or_insert_with(|| new_peer(to_tx.clone(), allowed.clone()));
                                generation += 1;
                                peer.login_generation = generation;
                                peer.login_sid = Some(l.session_id);
                                peer.pending = Some(p);
                                peer.pending_since = Some(now);
                                peer.auth_in_flight = false;
                                peer.login_reply = None;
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
                    TYPE_AUTH_REQ => {
                        let Some(peer) = peers.get_mut(&mac) else {
                            continue;
                        };
                        if let Some(reply) = peer.login_reply.as_ref().filter(|r| r.matches(&l)) {
                            if global_rate.allow() && rate_allow(&mut rate, &mac) {
                                send_frame(
                                    &mut tx,
                                    &mut send_warn,
                                    reply.interface,
                                    &mac,
                                    cfg.ethertype,
                                    &reply.encrypted,
                                );
                            }
                            continue;
                        }
                        let Some(p) = peer.pending.as_mut().filter(|p| p.sid == l.session_id) else {
                            continue;
                        };
                        let Some(credentials) = p.credentials(&l) else {
                            continue;
                        };
                        let mut pending = peer.pending.take().expect("just checked");
                        let now = Instant::now();
                        if checks.len() >= 4
                            || !login_rate.allow()
                            || guards.get_mut(&mac).is_some_and(AuthGuard::blocked)
                        {
                            peer.pending_since = None;
                            peer.auth_in_flight = false;
                            match pending.channel.seal(frame::TYPE_AUTH_NACK, pending.sid, &[]) {
                                Ok(encrypted) => {
                                    pending.reply.encrypted = encrypted;
                                    pending.reply.sid = pending.sid;
                                    pending.reply.interface = pending.interface;
                                    send_frame(
                                        &mut tx,
                                        &mut send_warn,
                                        pending.interface,
                                        &mac,
                                        cfg.ethertype,
                                        &pending.reply.encrypted,
                                    );
                                    peer.login_reply = Some(pending.reply);
                                    if peer.sid.is_none() {
                                        peer.last_seen = now;
                                    }
                                }
                                Err(e) => eprintln!(
                                    "  [server] failed to seal auth rejection for {}: {e}",
                                    fmt_mac(&mac)
                                ),
                            }
                            continue;
                        }
                        peer.auth_in_flight = true;
                        peer.pending_since = Some(now);
                        let attempt = peer.login_generation;
                        let handle = checks.spawn_blocking(move || {
                            (mac, attempt, pending, super::auth::verify(credentials))
                        });
                        in_flight_tasks.insert(handle.id(), (mac, attempt));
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
                guards.retain(|_, g| now.saturating_duration_since(g.last_seen) <= AUTH_WINDOW.max(AUTH_LOCKOUT));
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
                                "  peer {} session timed out, keeping pending login",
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
        auth_in_flight: false,
        login_generation: 0,
        login_sid: None,
        login_reply: None,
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

    #[test]
    fn auth_guard_locks_after_threshold() {
        let mut g = AuthGuard::default();
        for _ in 0..MAX_AUTH_FAILS {
            g.record_failure();
        }
        assert!(g.blocked());
        assert!(g.locked_until.is_some());
        // Once unlocked, everything is clean again.
        g.record_success();
        assert!(!g.blocked());
        assert!(g.locked_until.is_none());
    }

    #[test]
    fn auth_guard_window_resets_stale_failures() {
        // Failures older than the window must not accumulate.
        let mut g = AuthGuard {
            window_start: Some(Instant::now() - AUTH_WINDOW - Duration::from_secs(1)),
            fails: MAX_AUTH_FAILS - 1,
            ..AuthGuard::default()
        };
        g.record_failure();
        assert_eq!(g.fails, 1);
        assert!(!g.blocked());
    }

    #[test]
    fn auth_guard_does_not_relock_while_locked() {
        let mut g = AuthGuard::default();
        for _ in 0..MAX_AUTH_FAILS {
            g.record_failure();
        }
        let first = g.locked_until;
        // Further failures while locked must not extend the lockout forever.
        for _ in 0..10 {
            g.record_failure();
        }
        assert_eq!(g.locked_until, first);
    }

    fn make_pending(sid: u32) -> Pending {
        let mut client = v6::handshake(sid, None).unwrap();
        let hello = v6::write_handshake(&mut client).unwrap();
        Pending::new(sid, 1, &hello, &[7; 32]).unwrap()
    }

    #[test]
    fn sweep_keeps_in_flight_auth_after_stale_threshold() {
        let (tx, _) = mpsc::channel(1);
        let mac = [0x11; 6];
        let t0 = Instant::now();
        let mut peer = new_peer(tx, Arc::from([]));
        // User received HELLO at t0, took 60s (> STALE_AFTER) typing password,
        // then AUTH_REQ took `pending` and spawned the blocking check at t0 + 60s.
        peer.last_seen = t0;
        peer.pending = None;
        peer.auth_in_flight = true;
        peer.pending_since = Some(t0 + Duration::from_secs(60));
        peer.login_generation = 1;

        let check_now = t0 + Duration::from_secs(61);
        assert_eq!(sweep_action(&peer, check_now), SweepAction::Keep);

        let mut peers = HashMap::from([(mac, peer)]);
        let mut pending_tx_bytes = 0;
        let actions = sweep_peers(&mut peers, &mut pending_tx_bytes, check_now, |_, _| {});
        assert!(actions.is_empty());
        assert!(peers.contains_key(&mac));

        // Once verification fails with AUTH_NACK, login_reply is cached and
        // last_seen is refreshed so retransmissions survive for STALE_AFTER.
        let p = peers.get_mut(&mac).unwrap();
        p.auth_in_flight = false;
        p.pending_since = None;
        p.login_reply = Some(LoginReply::default());
        p.last_seen = check_now;
        assert_eq!(
            sweep_action(p, check_now + Duration::from_secs(10)),
            SweepAction::Keep
        );
        assert_eq!(
            sweep_action(p, check_now + STALE_AFTER + Duration::from_secs(1)),
            SweepAction::RemovePeer
        );

        // An abandoned in-flight check past PENDING_TIMEOUT is eventually swept.
        p.login_reply = None;
        p.auth_in_flight = true;
        p.pending_since = Some(check_now);
        assert_eq!(
            sweep_action(p, check_now + PENDING_TIMEOUT + Duration::from_secs(1)),
            SweepAction::RemovePeer
        );
    }

    #[test]
    fn sweep_stale_session_with_fresh_pending_tears_down_session_only() {
        let (tx, _) = mpsc::channel(1);
        let mac_pending = [0x22; 6];
        let mac_inflight = [0x33; 6];
        let mac_stale_only = [0x44; 6];
        let t0 = Instant::now();
        let now = t0 + STALE_AFTER + Duration::from_secs(1);

        let mut peer_pending = new_peer(tx.clone(), Arc::from([]));
        let mut stack = IpStack::new(SERVER_ADDR);
        let h = stack.add_listener(INTERNAL_PORT);
        peer_pending.sid = Some(10);
        peer_pending.stack = Some(stack);
        peer_pending.last_seen = t0;
        peer_pending
            .pending_tx
            .insert(h, VecDeque::from([vec![1, 2, 3, 4]]));
        peer_pending.pending = Some(make_pending(20));
        peer_pending.login_sid = Some(20);
        peer_pending.pending_since = Some(now - Duration::from_secs(2));

        let mut peer_inflight = new_peer(tx.clone(), Arc::from([]));
        peer_inflight.sid = Some(11);
        peer_inflight.stack = Some(IpStack::new(SERVER_ADDR));
        peer_inflight.last_seen = t0;
        peer_inflight.auth_in_flight = true;
        peer_inflight.login_generation = 42;
        peer_inflight.pending_since = Some(now - Duration::from_secs(1));

        let mut peer_stale = new_peer(tx, Arc::from([]));
        peer_stale.sid = Some(12);
        peer_stale.stack = Some(IpStack::new(SERVER_ADDR));
        peer_stale.last_seen = t0;

        assert_eq!(
            sweep_action(&peer_pending, now),
            SweepAction::TeardownSession
        );
        assert_eq!(
            sweep_action(&peer_inflight, now),
            SweepAction::TeardownSession
        );
        assert_eq!(sweep_action(&peer_stale, now), SweepAction::RemovePeer);

        let mut peers = HashMap::from([
            (mac_pending, peer_pending),
            (mac_inflight, peer_inflight),
            (mac_stale_only, peer_stale),
        ]);
        let mut pending_tx_bytes = 4usize;
        let mut torn_down_sids = Vec::new();
        sweep_peers(&mut peers, &mut pending_tx_bytes, now, |mac, peer| {
            torn_down_sids.push((mac, peer.sid));
        });

        assert_eq!(pending_tx_bytes, 0);
        assert!(torn_down_sids.contains(&(mac_pending, Some(10))));
        assert!(torn_down_sids.contains(&(mac_inflight, Some(11))));
        assert!(torn_down_sids.contains(&(mac_stale_only, Some(12))));

        // Stale session with fresh pending keeps the peer & handshake, tears down old session.
        let kept_pending = peers
            .get(&mac_pending)
            .expect("peer with fresh pending must be kept");
        assert!(kept_pending.sid.is_none());
        assert!(kept_pending.stack.is_none());
        assert!(kept_pending.pending.is_some());
        assert_eq!(kept_pending.login_sid, Some(20));

        // Stale session with in-flight auth keeps the peer & in-flight state.
        let kept_inflight = peers
            .get(&mac_inflight)
            .expect("peer with in-flight auth must be kept");
        assert!(kept_inflight.sid.is_none());
        assert!(kept_inflight.stack.is_none());
        assert!(kept_inflight.auth_in_flight);
        assert_eq!(kept_inflight.login_generation, 42);

        // Stale session with no pending handshake is removed completely.
        assert!(!peers.contains_key(&mac_stale_only));
    }

    #[test]
    fn auth_failure_against_active_session_does_not_record_guard_failure() {
        let mac = [0xaa; 6];
        let now = Instant::now();
        let mut guards: HashMap<[u8; 6], AuthGuard> = HashMap::new();

        for _ in 0..(MAX_AUTH_FAILS + 3) {
            record_auth_result(&mut guards, mac, true, false, now);
        }
        assert!(
            !guards.get_mut(&mac).is_some_and(|g| g.blocked_at(now)),
            "failed auth against a MAC with an active session must not lock out the client"
        );
        assert!(!guards.contains_key(&mac));

        // Without an active session, failures accumulate and lock out as expected.
        for _ in 0..MAX_AUTH_FAILS {
            record_auth_result(&mut guards, mac, false, false, now);
        }
        assert!(guards.get_mut(&mac).unwrap().blocked_at(now));

        // A successful login clears the guard.
        record_auth_result(&mut guards, mac, false, true, now);
        assert!(!guards.get_mut(&mac).unwrap().blocked_at(now));
    }

    #[test]
    fn landscape_auth_discovers_root_from_unfinished_transaction() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "flare-server-unfinished-tx-{}",
            uuid::Uuid::now_v7()
        ));
        let territory = base.join("territory");
        let root_dir = base.join("landscape");
        let data_dir = root_dir.join("data");
        let tx_dir = territory.join("transactions");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&tx_dir).unwrap();
        for dir in [&base, &territory, &root_dir, &data_dir, &tx_dir] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _territory_guard = crate::deployment::layout::test_territory(&territory);

        let root = crate::deployment::root::normalize_install_root(&root_dir).unwrap();
        let mut tx = crate::deployment::transaction::TransactionFile::new_install(
            &root,
            &semver::Version::new(0, 19, 2),
        )
        .unwrap();
        tx.phase = crate::deployment::transaction::Phase::AwaitingNetworkConfirmation;
        std::fs::write(
            tx_dir.join(format!("{}.json", tx.transaction_id)),
            serde_json::to_vec_pretty(&tx).unwrap(),
        )
        .unwrap();
        let config_path = data_dir.join("landscape.toml");
        std::fs::write(
            &config_path,
            "[auth]\nadmin_user = 'operator'\nadmin_pass = 'rescue-pass'\n",
        )
        .unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let uid = unsafe { libc::geteuid() };
        let discovered = crate::flare::auth::discover_landscape_root()
            .expect("unfinished transaction root must be discovered when install state is absent");
        assert_eq!(discovered.canonical, root.canonical);
        assert_eq!(
            crate::flare::auth::landscape_with_owner("operator", b"rescue-pass", uid),
            Some(true)
        );
        assert_eq!(
            crate::flare::auth::landscape_with_owner("operator", b"wrong", uid),
            Some(false)
        );

        let _ = std::fs::remove_dir_all(&base);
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
    fn expired_in_flight_auth_alongside_live_session_is_invalidated() {
        let (tx, _) = mpsc::channel(1);
        let mac = [0x55; 6];
        let t0 = Instant::now();
        let now = t0 + PENDING_TIMEOUT + Duration::from_secs(1);

        let mut peer = new_peer(tx, Arc::from([]));
        peer.sid = Some(77);
        peer.stack = Some(IpStack::new(SERVER_ADDR));
        peer.last_seen = now - Duration::from_secs(5);
        peer.auth_in_flight = true;
        peer.pending_since = Some(t0);
        peer.login_generation = 9;
        peer.login_sid = Some(88);

        let mut peers = HashMap::from([(mac, peer)]);
        let mut pending_tx_bytes = 0;

        // Even before sweep runs, a completion past PENDING_TIMEOUT is rejected.
        assert!(accept_in_flight_auth(&mut peers, mac, 9, now).is_none());
        let p = peers.get_mut(&mac).unwrap();
        assert!(!p.auth_in_flight);
        assert!(p.pending_since.is_none());
        assert_eq!(p.sid, Some(77));

        // Reset to expired in-flight state and verify sweep invalidates it while
        // preserving the live session.
        p.auth_in_flight = true;
        p.pending_since = Some(t0);
        p.login_generation = 10;
        p.login_sid = Some(89);

        let actions = sweep_peers(&mut peers, &mut pending_tx_bytes, now, |_, _| {});
        assert!(actions.is_empty());
        let p = peers.get(&mac).expect("live session must stay in table");
        assert_eq!(p.sid, Some(77));
        assert!(!p.auth_in_flight);
        assert!(p.pending_since.is_none());
        assert!(p.login_sid.is_none());
        assert_eq!(p.login_generation, 0);

        // Late completion for the invalidated attempt must be rejected.
        assert!(accept_in_flight_auth(&mut peers, mac, 10, now).is_none());
    }

    #[tokio::test]
    async fn failed_or_cancelled_auth_task_clears_in_flight_flag() {
        let (tx, _) = mpsc::channel(1);
        let mac = [0x66; 6];
        let now = Instant::now();

        let mut peer = new_peer(tx, Arc::from([]));
        peer.auth_in_flight = true;
        peer.pending_since = Some(now);
        peer.login_generation = 15;
        peer.login_sid = Some(150);

        let mut peers = HashMap::from([(mac, peer)]);
        let mut checks = tokio::task::JoinSet::<()>::new();
        let mut in_flight_tasks = HashMap::new();
        let handle = checks.spawn(std::future::pending());
        in_flight_tasks.insert(handle.id(), (mac, 15));
        handle.abort();

        let join_err = checks
            .join_next_with_id()
            .await
            .expect("aborted task result")
            .unwrap_err();
        clear_failed_auth_task(&mut peers, &mut in_flight_tasks, join_err.id());

        assert!(in_flight_tasks.is_empty());
        let p = peers.get(&mac).unwrap();
        assert!(!p.auth_in_flight);
        assert!(p.pending_since.is_none());
        assert!(p.login_sid.is_none());
        assert_eq!(p.login_generation, 0);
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
}
