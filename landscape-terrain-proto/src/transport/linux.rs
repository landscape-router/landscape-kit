//! Linux link layer: AF_PACKET raw sockets, no libpcap at runtime.
//!
//! A `Link` can cover:
//! - one device (default), one socket bound to that interface;
//! - a set of devices (`--dev eth0,eth1`), one socket per interface, polled
//!   together;
//! - `any`, one socket bound to ifindex 0 which receives from every interface.
//!
//! A background reader thread polls the sockets and pushes frames into a tokio
//! channel, so `recv`/`recv_with_meta` are async. Sending stays synchronous
//! (fast syscalls) and can route replies out a specific interface (`send_on`).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io::{self, ErrorKind};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::{Frame, Interface};

const POLL_INTERVAL_MS: i32 = 200;
const ERR_BACKOFF_MS: i32 = 20;
const MAX_DRAIN_PER_POLL: usize = 256;
const FRAME_CHANNEL_CAPACITY: usize = 8192;

struct WakePipe {
    rx: OwnedFd,
    tx: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [-1, -1];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            rx: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            tx: unsafe { OwnedFd::from_raw_fd(fds[1]) },
        })
    }

    fn rx_fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    fn wake(&self) {
        let byte = [1u8];
        let _ = unsafe {
            libc::write(
                self.tx.as_raw_fd(),
                byte.as_ptr() as *const libc::c_void,
                byte.len(),
            )
        };
    }
}

fn drain_wake_pipe(fd: RawFd) {
    let mut scratch = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, scratch.as_mut_ptr() as *mut libc::c_void, scratch.len()) };
        if n <= 0 {
            break;
        }
    }
}

pub struct Link {
    fds: Vec<OwnedFd>,
    ifindexes: Vec<i32>,
    names: Vec<String>,
    macs: Arc<Mutex<HashMap<i32, [u8; 6]>>>,
    mac_override: Option<[u8; 6]>,
    stop: Arc<AtomicBool>,
    wake: WakePipe,
    reader: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<(Frame, i32)>,
}

impl Link {
    pub fn open(
        devs: &[String],
        ethertype: u16,
        mac_override: Option<[u8; 6]>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let devs = if devs.is_empty() {
            vec![default_interface()?]
        } else {
            devs.to_vec()
        };
        if devs.iter().any(|d| d == "any") && devs.len() != 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "'any' cannot be combined with other devices",
            )
            .into());
        }

        let (fds, ifindexes) = collect_device_sockets(&devs, open_packet_socket)?;
        let wake = WakePipe::new()?;

        let mut macs = HashMap::new();
        if let Some(m) = mac_override {
            for idx in &ifindexes {
                macs.insert(*idx, m);
            }
        }
        for idx in &ifindexes {
            if *idx != 0
                && !macs.contains_key(idx)
                && let Ok(m) = read_mac_from_ifindex(*idx)
            {
                macs.insert(*idx, m);
            }
        }
        let macs = Arc::new(Mutex::new(macs));
        let stop = Arc::new(AtomicBool::new(false));
        let socket_specs: Vec<(RawFd, i32)> = fds
            .iter()
            .zip(&ifindexes)
            .map(|(fd, &ifindex)| (fd.as_raw_fd(), ifindex))
            .collect();

        let (frame_tx, frame_rx) = mpsc::channel(FRAME_CHANNEL_CAPACITY);
        let reader = spawn_reader(
            socket_specs,
            wake.rx_fd(),
            stop.clone(),
            macs.clone(),
            ethertype,
            frame_tx,
        );

        Ok(Self {
            fds,
            ifindexes,
            names: devs,
            macs,
            mac_override,
            stop,
            wake,
            reader: Some(reader),
            rx: frame_rx,
        })
    }

    pub fn local_mac(&self) -> Option<[u8; 6]> {
        self.macs.lock().unwrap().get(&self.ifindexes[0]).copied()
    }

    /// The device names as given on the command line (`any`, `eth0`, ...).
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Name of the interface a received frame came from.
    pub fn ifname(&self, ifindex: i32) -> String {
        if let Ok(name) = ifname_from_ifindex(ifindex) {
            return name;
        }
        self.names
            .get(
                self.ifindexes
                    .iter()
                    .position(|&i| i == ifindex)
                    .unwrap_or(0),
            )
            .cloned()
            .unwrap_or_else(|| format!("#{ifindex}"))
    }

    /// Send on the primary device (ifindex 0 = `any` is rejected).
    pub fn send(
        &mut self,
        dst: &[u8; 6],
        ethertype: u16,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.send_on(self.ifindexes[0], dst, ethertype, payload)
    }

    /// Send a frame out the given interface. Used to reply on the interface a
    /// request arrived on (`any` mode and multi-device mode).
    pub fn send_on(
        &mut self,
        ifindex: i32,
        dst: &[u8; 6],
        ethertype: u16,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pos = self
            .ifindexes
            .iter()
            .position(|&i| i == ifindex)
            .or_else(|| if self.ifindexes == [0] { Some(0) } else { None })
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("unknown interface index {ifindex}"),
                )
            })?;
        if ifindex == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "cannot send without a source interface (use a concrete device)",
            )
            .into());
        }
        let src = {
            let mut macs = self.macs.lock().unwrap();
            match macs.get(&ifindex).copied() {
                Some(m) => m,
                None => {
                    let m = self
                        .mac_override
                        .or_else(|| read_mac_from_ifindex(ifindex).ok())
                        .ok_or_else(|| {
                            io::Error::new(
                                ErrorKind::NotFound,
                                format!(
                                    "cannot determine local MAC of {}, use --mac",
                                    self.ifname(ifindex)
                                ),
                            )
                        })?;
                    macs.insert(ifindex, m);
                    m
                }
            }
        };
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.extend_from_slice(dst);
        frame.extend_from_slice(&src);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        let sockaddr = libc::sockaddr_ll {
            sll_family: libc::AF_PACKET as u16,
            sll_protocol: ethertype.to_be(),
            sll_ifindex: ifindex,
            sll_hatype: 0,
            sll_pkttype: 0,
            sll_halen: 6,
            sll_addr: {
                let mut a = [0u8; 8];
                a[..6].copy_from_slice(dst);
                a
            },
        };
        let n = unsafe {
            libc::sendto(
                self.fds[pos].as_raw_fd(),
                frame.as_ptr() as *const libc::c_void,
                frame.len(),
                0,
                &sockaddr as *const libc::sockaddr_ll as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Wait for a frame with the given ethertype.
    pub async fn recv(&mut self, ethertype: u16) -> Result<Frame, Box<dyn std::error::Error>> {
        let (f, _) = self.recv_with_meta(ethertype).await?;
        Ok(f)
    }

    /// Like `recv`, but also returns the ifindex of the interface the frame
    /// arrived on. Self-sent frames are skipped by the reader thread.
    pub async fn recv_with_meta(
        &mut self,
        ethertype: u16,
    ) -> Result<(Frame, i32), Box<dyn std::error::Error>> {
        loop {
            match self.rx.recv().await {
                Some((f, ifindex)) if f.ethertype == ethertype => return Ok((f, ifindex)),
                Some(_) => {}
                None => {
                    return Err(io::Error::new(ErrorKind::NotConnected, "link closed").into());
                }
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Stop and join the reader thread BEFORE closing the socket FDs so the
        // reader can never poll or consume packets from a recycled FD number.
        self.stop.store(true, Ordering::Release);
        self.rx.close();
        self.wake.wake();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.fds.clear();
    }
}

fn collect_device_sockets<F>(
    devs: &[String],
    mut open_one: F,
) -> Result<(Vec<OwnedFd>, Vec<i32>), Box<dyn std::error::Error>>
where
    F: FnMut(&str) -> Result<(OwnedFd, i32), Box<dyn std::error::Error>>,
{
    let mut fds = Vec::with_capacity(devs.len());
    let mut ifindexes = Vec::with_capacity(devs.len());
    for dev in devs {
        let (fd, ifindex) = open_one(dev)?;
        fds.push(fd);
        ifindexes.push(ifindex);
    }
    Ok((fds, ifindexes))
}

fn open_packet_socket(dev: &str) -> Result<(OwnedFd, i32), Box<dyn std::error::Error>> {
    let sys_net = Path::new("/sys/class/net");
    let ifindex = if dev == "any" {
        0
    } else {
        let cname = CString::new(dev)?;
        let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
        if idx == 0 {
            return Err(
                io::Error::new(ErrorKind::NotFound, format!("interface not found: {dev}")).into(),
            );
        }
        if sys_net.exists() && !is_ethernet_interface(sys_net, dev) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("interface is not Ethernet: {dev}"),
            )
            .into());
        }
        idx as i32
    };

    let raw_fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            (libc::ETH_P_ALL as u16).to_be() as libc::c_int,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let sockaddr = libc::sockaddr_ll {
        sll_family: libc::AF_PACKET as u16,
        sll_protocol: (libc::ETH_P_ALL as u16).to_be(),
        sll_ifindex: ifindex,
        sll_hatype: 0,
        sll_pkttype: 0,
        sll_halen: 0,
        sll_addr: [0; 8],
    };
    let res = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            &sockaddr as *const libc::sockaddr_ll as *const libc::sockaddr,
            mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    if res != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 500_000,
    };
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    Ok((fd, ifindex))
}

enum RecvOutcome {
    Frame(Frame, i32),
    Skipped,
    Empty,
    FatalDeviceGone,
    TransientError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollErrorAction {
    RemoveFd,
    Backoff,
}

struct ReaderSocket {
    fd: RawFd,
    expected_ifindex: i32,
    backoff_until: Option<Instant>,
}

fn duration_to_poll_timeout_ms(d: Duration, max_ms: i32) -> i32 {
    if max_ms <= 0 {
        return max_ms;
    }
    if d.is_zero() {
        return 1.min(max_ms);
    }
    let ms = d.as_millis();
    let rounded = if !d.subsec_nanos().is_multiple_of(1_000_000) {
        ms.saturating_add(1)
    } else {
        ms
    };
    let clamped = rounded.min(max_ms as u128);
    (clamped as i32).max(1)
}

/// Background thread: poll all sockets alongside the wakeup pipe and push
/// matching frames into the channel. Exits cleanly when signaled via `stop` +
/// `wake_fd`, when the channel closes, or when all bound interfaces are gone.
fn spawn_reader(
    sockets: Vec<(RawFd, i32)>,
    wake_fd: RawFd,
    stop: Arc<AtomicBool>,
    macs: Arc<Mutex<HashMap<i32, [u8; 6]>>>,
    ethertype: u16,
    tx: mpsc::Sender<(Frame, i32)>,
) -> JoinHandle<()> {
    spawn_reader_with(
        sockets,
        wake_fd,
        stop,
        POLL_INTERVAL_MS,
        ERR_BACKOFF_MS,
        tx,
        move |fd| recv_one(fd, &macs, ethertype),
        inspect_poll_error,
        is_socket_detached,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_reader_with<R, E, D>(
    socket_specs: Vec<(RawFd, i32)>,
    wake_fd: RawFd,
    stop: Arc<AtomicBool>,
    poll_interval_ms: i32,
    err_backoff_ms: i32,
    tx: mpsc::Sender<(Frame, i32)>,
    mut recv_fn: R,
    mut err_fn: E,
    mut detach_fn: D,
) -> JoinHandle<()>
where
    R: FnMut(RawFd) -> RecvOutcome + Send + 'static,
    E: FnMut(RawFd, libc::c_short) -> PollErrorAction + Send + 'static,
    D: FnMut(RawFd, i32) -> bool + Send + 'static,
{
    crate::concurrency::spawn_thread(crate::task_names::TRANSPORT_RX, move || {
        let mut sockets: Vec<ReaderSocket> = socket_specs
            .into_iter()
            .map(|(fd, expected_ifindex)| ReaderSocket {
                fd,
                expected_ifindex,
                backoff_until: None,
            })
            .collect();
        let poll_interval = Duration::from_millis(poll_interval_ms.max(0) as u64);
        let err_backoff = Duration::from_millis(err_backoff_ms.max(0) as u64);
        let mut next_detach_check = Instant::now() + poll_interval;
        let mut force_detach_check = false;

        let mut pfds = Vec::with_capacity(1 + sockets.len());
        let mut polled_indices = Vec::with_capacity(sockets.len());

        loop {
            if stop.load(Ordering::Acquire) || sockets.is_empty() {
                return;
            }

            let now = Instant::now();
            let periodic_due = force_detach_check || now >= next_detach_check;
            force_detach_check = false;
            sockets.retain_mut(|sock| {
                let backoff_expired = sock.backoff_until.is_some_and(|until| now >= until);
                if backoff_expired {
                    sock.backoff_until = None;
                }
                if (periodic_due || backoff_expired)
                    && sock.expected_ifindex > 0
                    && detach_fn(sock.fd, sock.expected_ifindex)
                {
                    return false;
                }
                true
            });
            if periodic_due {
                next_detach_check = now + poll_interval;
            }
            if sockets.is_empty() {
                return;
            }

            pfds.clear();
            polled_indices.clear();
            pfds.push(libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            let mut earliest_deadline: Option<Instant> = None;
            let mut has_explicit_binding = false;
            for (i, sock) in sockets.iter().enumerate() {
                if sock.expected_ifindex > 0 {
                    has_explicit_binding = true;
                }
                if let Some(until) = sock.backoff_until {
                    earliest_deadline = Some(match earliest_deadline {
                        Some(cur) => cur.min(until),
                        None => until,
                    });
                } else {
                    pfds.push(libc::pollfd {
                        fd: sock.fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    polled_indices.push(i);
                }
            }
            if has_explicit_binding {
                earliest_deadline = Some(match earliest_deadline {
                    Some(cur) => cur.min(next_detach_check),
                    None => next_detach_check,
                });
            }

            let timeout_ms = match earliest_deadline {
                Some(deadline) => duration_to_poll_timeout_ms(
                    deadline.saturating_duration_since(now),
                    poll_interval_ms,
                ),
                None => poll_interval_ms,
            };

            let n =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
            if n < 0 {
                if io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            let wake_revents = pfds[0].revents;
            if wake_revents != 0 {
                if wake_revents & libc::POLLIN != 0 {
                    drain_wake_pipe(wake_fd);
                }
                if stop.load(Ordering::Acquire)
                    || wake_revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
                {
                    return;
                }
            }
            if n == 0 {
                force_detach_check = true;
                continue;
            }

            let event_now = Instant::now();
            let mut keep = vec![true; sockets.len()];
            for (pfd_idx, &sock_idx) in polled_indices.iter().enumerate() {
                let revents = pfds[1 + pfd_idx].revents;
                if revents == 0 {
                    continue;
                }
                if revents & libc::POLLNVAL != 0 {
                    keep[sock_idx] = false;
                    continue;
                }
                let fd = sockets[sock_idx].fd;
                let expected_ifindex = sockets[sock_idx].expected_ifindex;
                if revents & libc::POLLIN != 0 {
                    // Drain up to a bounded per-poll batch, continuing past
                    // skipped non-matching frames until the socket buffer is
                    // empty (`WouldBlock`) or the batch cap is reached.
                    for _ in 0..MAX_DRAIN_PER_POLL {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        match recv_fn(fd) {
                            RecvOutcome::Frame(frame, ifindex) => {
                                if tx.blocking_send((frame, ifindex)).is_err() {
                                    return;
                                }
                            }
                            RecvOutcome::Skipped => continue,
                            RecvOutcome::Empty => break,
                            RecvOutcome::FatalDeviceGone => {
                                keep[sock_idx] = false;
                                break;
                            }
                            RecvOutcome::TransientError => {
                                if expected_ifindex > 0 && detach_fn(fd, expected_ifindex) {
                                    keep[sock_idx] = false;
                                } else if !err_backoff.is_zero() {
                                    sockets[sock_idx].backoff_until = Some(event_now + err_backoff);
                                }
                                break;
                            }
                        }
                    }
                }
                if keep[sock_idx] && revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    match err_fn(fd, revents) {
                        PollErrorAction::RemoveFd => keep[sock_idx] = false,
                        PollErrorAction::Backoff => {
                            if expected_ifindex > 0 && detach_fn(fd, expected_ifindex) {
                                keep[sock_idx] = false;
                            } else if !err_backoff.is_zero() {
                                sockets[sock_idx].backoff_until = Some(event_now + err_backoff);
                            }
                        }
                    }
                }
            }

            let mut idx = 0;
            sockets.retain(|_| {
                let retain = keep[idx];
                idx += 1;
                retain
            });
            if sockets.is_empty() {
                return;
            }
        }
    })
}

fn bound_ifindex(fd: RawFd) -> io::Result<i32> {
    let mut sa: libc::sockaddr_ll = unsafe { mem::zeroed() };
    let mut slen = mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockname(
            fd,
            &mut sa as *mut libc::sockaddr_ll as *mut libc::sockaddr,
            &mut slen,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // `packet_getname` returns `offsetof(sockaddr_ll, sll_addr) + sll_halen`,
    // which is only 12 bytes when detached (`po->ifindex == -1`, `sll_halen == 0`).
    let min_len = mem::offset_of!(libc::sockaddr_ll, sll_ifindex) + mem::size_of::<libc::c_int>();
    if (slen as usize) < min_len || sa.sll_family != libc::AF_PACKET as u16 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unexpected sockaddr from getsockname",
        ));
    }
    Ok(sa.sll_ifindex)
}

fn is_bound_ifindex_detached(expected_ifindex: i32, current: io::Result<i32>) -> bool {
    if expected_ifindex <= 0 {
        // `any` sockets bind to ifindex 0 and are not tied to one interface.
        return false;
    }
    match current {
        Ok(ifindex) => ifindex < 0,
        Err(err) => matches!(
            err.raw_os_error(),
            Some(libc::ENODEV | libc::ENXIO | libc::EBADF)
        ),
    }
}

fn is_socket_detached(fd: RawFd, expected_ifindex: i32) -> bool {
    if expected_ifindex <= 0 {
        return false;
    }
    is_bound_ifindex_detached(expected_ifindex, bound_ifindex(fd))
}

fn take_socket_error(fd: RawFd) -> io::Result<i32> {
    let mut err: libc::c_int = 0;
    let mut len = mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            &mut err as *mut libc::c_int as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(err)
}

fn classify_socket_error(so_error: io::Result<i32>, revents: libc::c_short) -> PollErrorAction {
    match so_error {
        Ok(libc::ENODEV | libc::ENXIO) => PollErrorAction::RemoveFd,
        Ok(_) if revents & libc::POLLHUP != 0 => PollErrorAction::RemoveFd,
        Ok(_) => PollErrorAction::Backoff,
        Err(err) if err.raw_os_error() == Some(libc::EBADF) => PollErrorAction::RemoveFd,
        Err(_) if revents & libc::POLLHUP != 0 => PollErrorAction::RemoveFd,
        Err(_) => PollErrorAction::Backoff,
    }
}

fn inspect_poll_error(fd: RawFd, revents: libc::c_short) -> PollErrorAction {
    classify_socket_error(take_socket_error(fd), revents)
}

/// Receive one frame from `fd`, skipping non-Ethernet link headers, wrong
/// ethertypes, self-sent frames (`PACKET_OUTGOING`), and frames whose src MAC
/// is one of our own interfaces (re-entrant copies, e.g. via a veth peer or
/// switch port).
fn recv_one(fd: RawFd, own_macs: &Mutex<HashMap<i32, [u8; 6]>>, ethertype: u16) -> RecvOutcome {
    let mut buf = [0u8; 65536];
    loop {
        let mut sa: libc::sockaddr_ll = unsafe { mem::zeroed() };
        let mut slen = mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t;
        let n = unsafe {
            libc::recvfrom(
                fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT,
                &mut sa as *mut libc::sockaddr_ll as *mut libc::sockaddr,
                &mut slen,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                return RecvOutcome::Empty;
            }
            return match err.raw_os_error() {
                Some(libc::ENODEV | libc::ENXIO | libc::EBADF) => RecvOutcome::FatalDeviceGone,
                _ => RecvOutcome::TransientError,
            };
        }
        return match classify_packet(&buf[..n as usize], &sa, own_macs, ethertype) {
            Some((frame, ifindex)) => RecvOutcome::Frame(frame, ifindex),
            None => RecvOutcome::Skipped,
        };
    }
}

fn classify_packet(
    raw: &[u8],
    sa: &libc::sockaddr_ll,
    own_macs: &Mutex<HashMap<i32, [u8; 6]>>,
    ethertype: u16,
) -> Option<(Frame, i32)> {
    if sa.sll_pkttype == libc::PACKET_OUTGOING {
        return None;
    }
    if sa.sll_hatype != libc::ARPHRD_ETHER || sa.sll_halen != 6 {
        return None;
    }
    let f = Frame::from_raw(raw)?;
    if f.ethertype != ethertype {
        return None;
    }
    if own_macs.lock().unwrap().values().any(|m| *m == f.src) {
        return None;
    }
    Some((f, sa.sll_ifindex))
}

fn is_ethernet_interface(sys_net: &Path, dev: &str) -> bool {
    if dev.is_empty() || dev == "lo" || dev == "." || dev == ".." || dev.contains('/') {
        return false;
    }
    let Ok(raw_type) = std::fs::read_to_string(sys_net.join(dev).join("type")) else {
        return false;
    };
    raw_type.trim().parse::<u16>() == Ok(libc::ARPHRD_ETHER)
}

/// Non-loopback Ethernet interfaces available on this host (used by the TUI picker).
pub fn list_interface_details() -> Result<Vec<Interface>, Box<dyn std::error::Error>> {
    Ok(list_interface_details_from(Path::new("/sys/class/net"))?)
}

fn list_interface_details_from(sys_net: &Path) -> io::Result<Vec<Interface>> {
    let mut interfaces = Vec::new();
    for entry in std::fs::read_dir(sys_net)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_ethernet_interface(sys_net, &name) {
            interfaces.push(Interface {
                name,
                description: None,
            });
        }
    }
    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(interfaces)
}

/// First Ethernet interface with a default route, else the first Ethernet one.
fn default_interface() -> io::Result<String> {
    default_interface_from(Path::new("/proc/net/route"), Path::new("/sys/class/net"))
}

fn default_interface_from(route_path: &Path, sys_net: &Path) -> io::Result<String> {
    if let Ok(route) = std::fs::read_to_string(route_path) {
        for line in route.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let name = fields.next().unwrap_or("");
            let dest = fields.next().unwrap_or("");
            if dest == "00000000" && is_ethernet_interface(sys_net, name) {
                return Ok(name.to_string());
            }
        }
    }
    if let Some(first) = list_interface_details_from(sys_net)?.into_iter().next() {
        return Ok(first.name);
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "no network interface found",
    ))
}

fn ifname_from_ifindex(ifindex: i32) -> io::Result<String> {
    let mut buf = [0u8; libc::IFNAMSIZ];
    let p = buf.as_mut_ptr() as *mut libc::c_char;
    if unsafe { libc::if_indextoname(ifindex as libc::c_uint, p) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

fn read_mac_from_ifindex(ifindex: i32) -> io::Result<[u8; 6]> {
    read_mac_from_sysfs(&ifname_from_ifindex(ifindex)?)
}

fn read_mac_from_sysfs(dev: &str) -> io::Result<[u8; 6]> {
    let raw = std::fs::read_to_string(format!("/sys/class/net/{dev}/address"))?;
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() != 6 {
        return Err(io::Error::new(ErrorKind::InvalidData, "bad mac in sysfs"));
    }
    let mut mac = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(p, 16)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "bad mac in sysfs"))?;
    }
    Ok(mac)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::ETHERTYPE;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "terrain-proto-transport-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1, -1];
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn write_pipe_byte(tx: &OwnedFd, val: u8) {
        let buf = [val];
        let n = unsafe {
            libc::write(
                tx.as_raw_fd(),
                buf.as_ptr() as *const libc::c_void,
                buf.len(),
            )
        };
        assert_eq!(n, 1);
    }

    fn read_pipe_byte(fd: RawFd) -> io::Result<u8> {
        let mut buf = [0u8; 1];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, 1) };
        if n == 1 {
            Ok(buf[0])
        } else if n == 0 {
            Err(io::Error::new(ErrorKind::UnexpectedEof, "pipe eof"))
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn write_fake_netdev(sys_net: &Path, name: &str, arphrd_type: Option<u16>) {
        let dev_dir = sys_net.join(name);
        std::fs::create_dir_all(&dev_dir).expect("create netdev dir");
        if let Some(kind) = arphrd_type {
            std::fs::write(dev_dir.join("type"), format!("{kind}\n")).expect("write sysfs type");
        }
    }

    fn sample_landscape_raw(src: [u8; 6], payload: &[u8]) -> Vec<u8> {
        let mut raw = Vec::with_capacity(14 + payload.len());
        raw.extend_from_slice(&[0xff; 6]);
        raw.extend_from_slice(&src);
        raw.extend_from_slice(&ETHERTYPE.to_be_bytes());
        raw.extend_from_slice(payload);
        raw
    }

    fn dummy_frame(tag: u8) -> Frame {
        Frame {
            dst: [0xff; 6],
            src: [0x02, 0x00, 0x00, 0x00, 0x00, tag],
            vlan_id: None,
            ethertype: ETHERTYPE,
            payload: vec![tag],
        }
    }

    #[test]
    fn classify_packet_rejects_non_ethernet_l3_tunnels_and_echoes() {
        let peer_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let own_mac = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
        let raw = sample_landscape_raw(peer_mac, &[1, 2, 3, 4]);
        let own = Mutex::new(HashMap::from([(2, own_mac)]));

        // WireGuard / TUN (`ARPHRD_NONE = 65534`, `sll_halen = 0`)
        let mut sa_wg: libc::sockaddr_ll = unsafe { mem::zeroed() };
        sa_wg.sll_family = libc::AF_PACKET as u16;
        sa_wg.sll_ifindex = 4;
        sa_wg.sll_hatype = libc::ARPHRD_NONE;
        sa_wg.sll_halen = 0;
        assert!(classify_packet(&raw, &sa_wg, &own, ETHERTYPE).is_none());

        // PPP (`ARPHRD_PPP = 512`, `sll_halen = 0`)
        let mut sa_ppp = sa_wg;
        sa_ppp.sll_hatype = libc::ARPHRD_PPP;
        assert!(classify_packet(&raw, &sa_ppp, &own, ETHERTYPE).is_none());

        // Loopback (`ARPHRD_LOOPBACK = 772`, `sll_halen = 6`)
        let mut sa_lo = sa_wg;
        sa_lo.sll_hatype = libc::ARPHRD_LOOPBACK;
        sa_lo.sll_halen = 6;
        assert!(classify_packet(&raw, &sa_lo, &own, ETHERTYPE).is_none());

        // Malformed halen (`ARPHRD_ETHER`, `sll_halen = 0`)
        let mut sa_bad_len = sa_wg;
        sa_bad_len.sll_hatype = libc::ARPHRD_ETHER;
        sa_bad_len.sll_halen = 0;
        assert!(classify_packet(&raw, &sa_bad_len, &own, ETHERTYPE).is_none());

        // Outgoing packet copy (`PACKET_OUTGOING`)
        let mut sa_out = sa_wg;
        sa_out.sll_hatype = libc::ARPHRD_ETHER;
        sa_out.sll_halen = 6;
        sa_out.sll_pkttype = libc::PACKET_OUTGOING;
        assert!(classify_packet(&raw, &sa_out, &own, ETHERTYPE).is_none());

        // Re-entrant copy from our own MAC
        let mut sa_eth = sa_wg;
        sa_eth.sll_hatype = libc::ARPHRD_ETHER;
        sa_eth.sll_halen = 6;
        let own_raw = sample_landscape_raw(own_mac, &[9]);
        assert!(classify_packet(&own_raw, &sa_eth, &own, ETHERTYPE).is_none());

        // Real incoming Ethernet frame
        let (frame, ifindex) =
            classify_packet(&raw, &sa_eth, &own, ETHERTYPE).expect("valid ethernet frame");
        assert_eq!(ifindex, 4);
        assert_eq!(frame.payload, vec![1, 2, 3, 4]);
    }

    #[test]
    fn list_interfaces_filters_out_l3_tunnels_and_loopback() {
        let tmp = TestTempDir::new("sysfs-list");
        let sys_net = tmp.path().join("sys_net");
        std::fs::create_dir_all(&sys_net).unwrap();

        write_fake_netdev(&sys_net, "lo", Some(libc::ARPHRD_LOOPBACK));
        write_fake_netdev(&sys_net, "wg0", Some(libc::ARPHRD_NONE));
        write_fake_netdev(&sys_net, "tun0", Some(libc::ARPHRD_NONE));
        write_fake_netdev(&sys_net, "ppp0", Some(libc::ARPHRD_PPP));
        write_fake_netdev(&sys_net, "vanished0", None);
        write_fake_netdev(&sys_net, "wlan0", Some(libc::ARPHRD_ETHER));
        write_fake_netdev(&sys_net, "eth0", Some(libc::ARPHRD_ETHER));

        let listed: Vec<String> = list_interface_details_from(&sys_net)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(listed, vec!["eth0".to_string(), "wlan0".to_string()]);
    }

    #[test]
    fn default_interface_skips_vpn_routes_and_selects_ethernet() {
        let tmp = TestTempDir::new("route-select");
        let sys_net = tmp.path().join("sys_net");
        std::fs::create_dir_all(&sys_net).unwrap();
        write_fake_netdev(&sys_net, "lo", Some(libc::ARPHRD_LOOPBACK));
        write_fake_netdev(&sys_net, "tun0", Some(libc::ARPHRD_NONE));
        write_fake_netdev(&sys_net, "wg0", Some(libc::ARPHRD_NONE));
        write_fake_netdev(&sys_net, "eth0", Some(libc::ARPHRD_ETHER));
        write_fake_netdev(&sys_net, "eth1", Some(libc::ARPHRD_ETHER));

        // 1. tun0 has default route first, eth1 has lower-priority default route -> picks eth1
        let route_path = tmp.path().join("route1");
        std::fs::write(
            &route_path,
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             tun0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n\
             eth1\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n",
        )
        .unwrap();
        assert_eq!(
            default_interface_from(&route_path, &sys_net).unwrap(),
            "eth1"
        );

        // 2. Only wg0 has a default route -> falls back to first Ethernet device in sysfs (eth0)
        let route_only_vpn = tmp.path().join("route2");
        std::fs::write(
            &route_only_vpn,
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n\
             eth1\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n",
        )
        .unwrap();
        assert_eq!(
            default_interface_from(&route_only_vpn, &sys_net).unwrap(),
            "eth0"
        );

        // 3. Missing route table still falls back to first Ethernet device in sysfs
        let missing_route = tmp.path().join("no_such_route");
        assert_eq!(
            default_interface_from(&missing_route, &sys_net).unwrap(),
            "eth0"
        );

        // 4. Only loopback and L3 tunnels exist -> NotFound
        let sys_only_vpn = tmp.path().join("sys_only_vpn");
        std::fs::create_dir_all(&sys_only_vpn).unwrap();
        write_fake_netdev(&sys_only_vpn, "lo", Some(libc::ARPHRD_LOOPBACK));
        write_fake_netdev(&sys_only_vpn, "wg0", Some(libc::ARPHRD_NONE));
        let err = default_interface_from(&route_only_vpn, &sys_only_vpn).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn partial_open_failure_closes_earlier_fds() {
        let devs = vec!["eth0".to_string(), "eth1".to_string()];
        let mut held_tx: Option<OwnedFd> = None;

        let res = collect_device_sockets(&devs, |dev| {
            if dev == "eth0" {
                let (rx, tx) = make_pipe();
                held_tx = Some(tx);
                Ok((rx, 2))
            } else {
                // While `eth0`'s `OwnedFd` is still alive inside `collect_device_sockets`,
                // its peer write-end must NOT observe `POLLERR` yet.
                let tx_fd = held_tx.as_ref().expect("held tx").as_raw_fd();
                let mut pfd = libc::pollfd {
                    fd: tx_fd,
                    events: 0,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
                assert_eq!(pfd.revents & libc::POLLERR, 0);
                Err(io::Error::new(ErrorKind::NotFound, "eth1 missing").into())
            }
        });
        assert!(res.is_err());

        // Inspecting `POLLERR` on the private peer write-end proves the kernel
        // pipe read-end `OwnedFd` was closed on error, immune to parallel tests
        // recycling the integer FD number.
        let tx = held_tx.expect("held tx");
        let mut pfd = libc::pollfd {
            fd: tx.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 1);
        assert_ne!(
            pfd.revents & libc::POLLERR,
            0,
            "first device FD must be closed when opening a subsequent device fails"
        );
    }

    #[test]
    fn wakeup_shutdown_joins_before_fd_close_preventing_fd_reuse_race() {
        let (data_rx, data_tx) = make_pipe();
        let old_data_raw_fd = data_rx.as_raw_fd();
        let wake = WakePipe::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, mut frame_rx) = mpsc::channel(16);

        // Use a long 5-second poll timeout so shutdown proves `WakePipe` wakes
        // `libc::poll` immediately rather than waiting for timeout expiry.
        let reader = spawn_reader_with(
            vec![(old_data_raw_fd, 2)],
            wake.rx_fd(),
            stop.clone(),
            5_000,
            ERR_BACKOFF_MS,
            frame_tx,
            move |fd| match read_pipe_byte(fd) {
                Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 2),
                Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                Err(_) => RecvOutcome::FatalDeviceGone,
            },
            inspect_poll_error,
            |_, _| false,
        );

        // Confirm reader is actively polling `old_data_raw_fd`.
        write_pipe_byte(&data_tx, 0x11);
        let (first, ifindex) = frame_rx.blocking_recv().expect("initial frame");
        assert_eq!(ifindex, 2);
        assert_eq!(first.payload, vec![0x11]);

        // Execute the exact `Link::drop` shutdown order: signal + close rx +
        // wake + join reader BEFORE closing the data FD.
        let shutdown_start = Instant::now();
        stop.store(true, Ordering::Release);
        frame_rx.close();
        wake.wake();
        reader.join().expect("reader thread joined cleanly");
        assert!(
            shutdown_start.elapsed() < Duration::from_millis(500),
            "wakeup pipe should interrupt 5000ms poll immediately"
        );
        // The FD must still be valid right up until `join()` completes.
        assert_ne!(unsafe { libc::fcntl(old_data_raw_fd, libc::F_GETFD) }, -1);

        // Atomically recycle `old_data_raw_fd` onto a brand-new pipe via `dup3`
        // (deterministic under parallel test execution, simulating `connect()`
        // receiving the exact same integer FD just closed by `discover()`).
        let (fresh_rx, reused_tx) = make_pipe();
        assert_eq!(
            unsafe { libc::dup3(fresh_rx.as_raw_fd(), old_data_raw_fd, libc::O_CLOEXEC) },
            old_data_raw_fd
        );
        drop(fresh_rx);
        drop(data_tx);

        // Write a `WELCOME` byte into the reused FD and verify nothing steals it.
        write_pipe_byte(&reused_tx, 0x77);
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(
            read_pipe_byte(data_rx.as_raw_fd()).expect("WELCOME intact on reused FD"),
            0x77
        );
    }

    #[test]
    fn drop_unblocks_reader_stuck_on_full_channel() {
        let (data_rx, data_tx) = make_pipe();
        let wake = WakePipe::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, mut frame_rx) = mpsc::channel(2);

        for tag in 0..8u8 {
            write_pipe_byte(&data_tx, tag);
        }

        let reader = spawn_reader_with(
            vec![(data_rx.as_raw_fd(), 1)],
            wake.rx_fd(),
            stop.clone(),
            POLL_INTERVAL_MS,
            ERR_BACKOFF_MS,
            frame_tx,
            move |fd| match read_pipe_byte(fd) {
                Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 1),
                Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                Err(_) => RecvOutcome::FatalDeviceGone,
            },
            inspect_poll_error,
            |_, _| false,
        );

        let deadline = Instant::now() + Duration::from_secs(1);
        while frame_rx.len() < 2 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }

        stop.store(true, Ordering::Release);
        frame_rx.close();
        wake.wake();
        reader.join().expect("join full-channel Linux reader");
        drop((data_rx, data_tx));
    }

    #[test]
    fn burst_drain_continues_past_skipped_frames() {
        let (data_rx, data_tx) = make_pipe();
        let wake = WakePipe::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, mut frame_rx) = mpsc::channel(16);

        let scripted = Mutex::new(VecDeque::from([
            Some(None),       // non-matching frame -> Skipped
            Some(Some(0xa1)), // matching frame #1
            Some(None),       // outgoing echo -> Skipped
            Some(None),       // IPv4 packet -> Skipped
            Some(Some(0xa2)), // matching frame #2
            None,             // socket buffer drained -> Empty
        ]));

        // Single byte in `data_tx` triggers `POLLIN`; `recv_fn` only consumes
        // that pipe byte once the scripted burst reaches `Empty`.
        write_pipe_byte(&data_tx, 1);

        let reader = spawn_reader_with(
            vec![(data_rx.as_raw_fd(), 3)],
            wake.rx_fd(),
            stop.clone(),
            5_000,
            ERR_BACKOFF_MS,
            frame_tx,
            move |fd| match scripted.lock().unwrap().pop_front().flatten() {
                Some(Some(tag)) => RecvOutcome::Frame(dummy_frame(tag), 3),
                Some(None) => RecvOutcome::Skipped,
                None => {
                    let _ = read_pipe_byte(fd);
                    RecvOutcome::Empty
                }
            },
            inspect_poll_error,
            |_, _| false,
        );

        let (f1, idx1) = frame_rx.blocking_recv().expect("burst frame 1");
        let (f2, idx2) = frame_rx.blocking_recv().expect("burst frame 2");
        assert_eq!((f1.payload, idx1), (vec![0xa1], 3));
        assert_eq!((f2.payload, idx2), (vec![0xa2], 3));

        stop.store(true, Ordering::Release);
        frame_rx.close();
        wake.wake();
        reader.join().unwrap();
        drop((data_rx, data_tx));
    }

    #[test]
    fn classify_socket_error_distinguishes_deleted_and_transient_devices() {
        assert_eq!(
            classify_socket_error(Ok(libc::ENODEV), libc::POLLERR),
            PollErrorAction::RemoveFd
        );
        assert_eq!(
            classify_socket_error(Ok(libc::ENXIO), libc::POLLERR),
            PollErrorAction::RemoveFd
        );
        assert_eq!(
            classify_socket_error(Ok(0), libc::POLLHUP),
            PollErrorAction::RemoveFd
        );
        assert_eq!(
            classify_socket_error(
                Err(io::Error::from_raw_os_error(libc::EBADF)),
                libc::POLLERR
            ),
            PollErrorAction::RemoveFd
        );
        assert_eq!(
            classify_socket_error(Ok(libc::ENETDOWN), libc::POLLERR),
            PollErrorAction::Backoff
        );
        assert_eq!(
            classify_socket_error(Ok(0), libc::POLLERR),
            PollErrorAction::Backoff
        );
    }

    #[test]
    fn pollerr_removes_dead_fd_and_backs_off_transient_errors_without_busy_spin() {
        // Polling a pipe write-end whose read-end has been closed causes Linux
        // `pipe_poll` to return `POLLERR` immediately on every `libc::poll`.

        // 1. Permanent device removal (`RemoveFd` / `ENODEV`): dead FD is
        //    pruned while the sibling healthy FD continues delivering frames.
        {
            let (closed_rx, err_tx) = make_pipe();
            drop(closed_rx); // `err_tx` now permanently triggers `POLLERR`
            let (healthy_rx, healthy_tx) = make_pipe();

            let wake = WakePipe::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (frame_tx, mut frame_rx) = mpsc::channel(16);
            let err_calls = Arc::new(AtomicUsize::new(0));
            let err_calls_cl = err_calls.clone();

            let reader = spawn_reader_with(
                vec![(err_tx.as_raw_fd(), 6), (healthy_rx.as_raw_fd(), 7)],
                wake.rx_fd(),
                stop.clone(),
                POLL_INTERVAL_MS,
                ERR_BACKOFF_MS,
                frame_tx,
                move |fd| match read_pipe_byte(fd) {
                    Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 7),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                    Err(_) => RecvOutcome::FatalDeviceGone,
                },
                move |_fd, _revents| {
                    err_calls_cl.fetch_add(1, Ordering::Relaxed);
                    PollErrorAction::RemoveFd
                },
                |_, _| false,
            );

            write_pipe_byte(&healthy_tx, 0x55);
            let (frame, ifindex) = frame_rx.blocking_recv().expect("frame from surviving fd");
            assert_eq!((frame.payload, ifindex), (vec![0x55], 7));
            assert_eq!(
                err_calls.load(Ordering::Relaxed),
                1,
                "removed dead FD must never be polled again"
            );

            // Closing the remaining healthy writer triggers `POLLHUP` -> reader
            // prunes the last FD and exits cleanly so `recv()` sees EOF.
            drop(healthy_tx);
            assert!(frame_rx.blocking_recv().is_none());
            reader.join().expect("reader exits when all FDs are gone");
            drop((err_tx, healthy_rx));
        }

        // 2. Transient `POLLERR` (`Backoff` / `ENETDOWN`): backoff bounds poll
        //    rate (no 100% CPU busy spin), sibling FD still receives frames,
        //    and `WakePipe` still interrupts backoff immediately on shutdown.
        {
            let (closed_rx, err_tx) = make_pipe();
            drop(closed_rx); // `err_tx` continuously asserts `POLLERR`
            let (healthy_rx, healthy_tx) = make_pipe();

            let wake = WakePipe::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (frame_tx, mut frame_rx) = mpsc::channel(16);
            let err_calls = Arc::new(AtomicUsize::new(0));
            let err_calls_cl = err_calls.clone();

            let reader = spawn_reader_with(
                vec![(err_tx.as_raw_fd(), 6), (healthy_rx.as_raw_fd(), 8)],
                wake.rx_fd(),
                stop.clone(),
                POLL_INTERVAL_MS,
                25, // 25ms backoff
                frame_tx,
                move |fd| match read_pipe_byte(fd) {
                    Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 8),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                    Err(_) => RecvOutcome::FatalDeviceGone,
                },
                move |_fd, _revents| {
                    err_calls_cl.fetch_add(1, Ordering::Relaxed);
                    PollErrorAction::Backoff
                },
                |_, _| false,
            );

            write_pipe_byte(&healthy_tx, 0x66);
            let (frame, ifindex) = frame_rx
                .blocking_recv()
                .expect("healthy fd still receives during transient POLLERR");
            assert_eq!((frame.payload, ifindex), (vec![0x66], 8));

            std::thread::sleep(Duration::from_millis(75));
            let polls = err_calls.load(Ordering::Relaxed);
            assert!(
                (1..=12).contains(&polls),
                "expected bounded backoff poll count, got {polls} (busy spin!)"
            );

            let shutdown_start = Instant::now();
            stop.store(true, Ordering::Release);
            frame_rx.close();
            wake.wake();
            reader.join().expect("join backoff reader");
            assert!(shutdown_start.elapsed() < Duration::from_millis(200));
            drop((err_tx, healthy_rx, healthy_tx));
        }
    }

    #[test]
    fn is_bound_ifindex_detached_checks_explicit_bindings_only() {
        // `any` sockets (`expected_ifindex == 0`) are never pruned by detachment probes.
        assert!(!is_bound_ifindex_detached(0, Ok(0)));
        assert!(!is_bound_ifindex_detached(0, Ok(-1)));
        assert!(!is_bound_ifindex_detached(
            0,
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        ));
        assert!(!is_bound_ifindex_detached(
            0,
            Err(io::Error::from_raw_os_error(libc::ENXIO))
        ));

        // Temporarily-down explicitly bound sockets retain `sll_ifindex > 0`.
        assert!(!is_bound_ifindex_detached(4, Ok(4)));
        assert!(!is_bound_ifindex_detached(4, Ok(0)));
        assert!(!is_bound_ifindex_detached(
            4,
            Err(io::Error::from_raw_os_error(libc::EINTR))
        ));

        // `NETDEV_UNREGISTER` sets `po->ifindex = -1`; `ENODEV`/`ENXIO`/`EBADF` also detach.
        assert!(is_bound_ifindex_detached(4, Ok(-1)));
        assert!(is_bound_ifindex_detached(
            4,
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        ));
        assert!(is_bound_ifindex_detached(
            4,
            Err(io::Error::from_raw_os_error(libc::ENXIO))
        ));
        assert!(is_bound_ifindex_detached(
            4,
            Err(io::Error::from_raw_os_error(libc::EBADF))
        ));
    }

    #[test]
    fn duration_to_poll_timeout_ms_rounds_up_and_clamps() {
        assert_eq!(
            duration_to_poll_timeout_ms(Duration::from_micros(250), 200),
            1
        );
        assert_eq!(duration_to_poll_timeout_ms(Duration::ZERO, 200), 1);
        assert_eq!(
            duration_to_poll_timeout_ms(Duration::from_millis(20), 200),
            20
        );
        assert_eq!(
            duration_to_poll_timeout_ms(Duration::from_micros(20_100), 200),
            21
        );
        assert_eq!(
            duration_to_poll_timeout_ms(Duration::from_secs(5), 200),
            200
        );
    }

    #[test]
    fn enetdown_then_permanent_detachment_without_second_poll_error_prunes_and_closes_link() {
        // Case 1: `ENETDOWN` is classified as transient (`sll_ifindex > 0`),
        // then the interface is unregistered (`sll_ifindex == -1`) while idle
        // with NO second poll error. Periodic poll-timeout detachment probing
        // must prune the detached socket and terminate the reader cleanly.
        {
            let (data_rx, data_tx) = make_pipe();
            let wake = WakePipe::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (frame_tx, mut frame_rx) = mpsc::channel(16);

            let current_ifindex = Arc::new(AtomicI32::new(4));
            let current_ifindex_cl = current_ifindex.clone();
            let detach_probes = Arc::new(AtomicUsize::new(0));
            let detach_probes_cl = detach_probes.clone();
            let recv_calls = Arc::new(AtomicUsize::new(0));
            let recv_calls_cl = recv_calls.clone();

            // Trigger a single transient `ENETDOWN`-like error by writing one
            // byte; `recv_fn` consumes the byte so `data_rx` produces zero
            // further poll events afterward.
            write_pipe_byte(&data_tx, 1);

            let reader = spawn_reader_with(
                vec![(data_rx.as_raw_fd(), 4)],
                wake.rx_fd(),
                stop.clone(),
                30, // poll timeout interval
                15, // per-socket backoff
                frame_tx,
                move |fd| {
                    let _ = read_pipe_byte(fd);
                    recv_calls_cl.fetch_add(1, Ordering::SeqCst);
                    RecvOutcome::TransientError
                },
                inspect_poll_error,
                move |_fd, expected_ifindex| {
                    detach_probes_cl.fetch_add(1, Ordering::SeqCst);
                    is_bound_ifindex_detached(
                        expected_ifindex,
                        Ok(current_ifindex_cl.load(Ordering::SeqCst)),
                    )
                },
            );

            // Wait until the initial ENETDOWN check AND at least one post-backoff
            // check have run while `sll_ifindex` is still `4` (temporarily down).
            let deadline = Instant::now() + Duration::from_secs(2);
            while detach_probes.load(Ordering::SeqCst) < 2 {
                assert!(
                    Instant::now() < deadline,
                    "expected detach probe after backoff"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(recv_calls.load(Ordering::SeqCst), 1);

            // Now simulate `NETDEV_UNREGISTER` setting `po->ifindex = -1` with
            // NO second `POLLERR` or `recv` error ever arriving.
            current_ifindex.store(-1, Ordering::SeqCst);

            // Reader must prune the detached socket on the next poll timeout
            // and exit so `frame_rx` observes EOF (`Link` closed).
            assert!(
                frame_rx.blocking_recv().is_none(),
                "Link channel must close once the sole detached socket is pruned"
            );
            reader
                .join()
                .expect("reader exits cleanly after pruning detached socket");
            assert_eq!(
                recv_calls.load(Ordering::SeqCst),
                1,
                "no second poll or recv error should be needed to prune detached socket"
            );
            drop((data_rx, data_tx));
        }

        // Case 2: `POLLERR` reports `ENETDOWN` (`Backoff`) while `sll_ifindex`
        // is already `-1` (immediate `NETDEV_UNREGISTER`) -> pruned immediately
        // without waiting or re-polling.
        {
            let (closed_rx, err_tx) = make_pipe();
            drop(closed_rx);
            let wake = WakePipe::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (frame_tx, mut frame_rx) = mpsc::channel(16);
            let err_calls = Arc::new(AtomicUsize::new(0));
            let err_calls_cl = err_calls.clone();

            let reader = spawn_reader_with(
                vec![(err_tx.as_raw_fd(), 9)],
                wake.rx_fd(),
                stop.clone(),
                5_000,
                500,
                frame_tx,
                |_| RecvOutcome::Empty,
                move |_fd, _revents| {
                    err_calls_cl.fetch_add(1, Ordering::SeqCst);
                    classify_socket_error(Ok(libc::ENETDOWN), libc::POLLERR)
                },
                |_fd, expected_ifindex| is_bound_ifindex_detached(expected_ifindex, Ok(-1)),
            );

            assert!(frame_rx.blocking_recv().is_none());
            reader
                .join()
                .expect("reader exits immediately on detached ENETDOWN");
            assert_eq!(err_calls.load(Ordering::SeqCst), 1);
            drop(err_tx);
        }

        // Case 3: `any` socket (`expected_ifindex == 0`) skips detachment
        // probing across poll timeouts and stays alive.
        {
            let (data_rx, data_tx) = make_pipe();
            let wake = WakePipe::new().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (frame_tx, mut frame_rx) = mpsc::channel(16);
            let detach_probes = Arc::new(AtomicUsize::new(0));
            let detach_probes_cl = detach_probes.clone();

            let reader = spawn_reader_with(
                vec![(data_rx.as_raw_fd(), 0)],
                wake.rx_fd(),
                stop.clone(),
                15,
                10,
                frame_tx,
                move |fd| match read_pipe_byte(fd) {
                    Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 5),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                    Err(_) => RecvOutcome::FatalDeviceGone,
                },
                inspect_poll_error,
                move |_fd, _expected| {
                    detach_probes_cl.fetch_add(1, Ordering::SeqCst);
                    true
                },
            );

            std::thread::sleep(Duration::from_millis(45));
            write_pipe_byte(&data_tx, 0x42);
            let (frame, ifindex) = frame_rx
                .blocking_recv()
                .expect("any socket remains alive across poll timeouts");
            assert_eq!((frame.payload, ifindex), (vec![0x42], 5));
            assert_eq!(detach_probes.load(Ordering::SeqCst), 0);

            stop.store(true, Ordering::Release);
            frame_rx.close();
            wake.wake();
            reader.join().unwrap();
            drop((data_rx, data_tx));
        }
    }

    #[test]
    fn per_socket_backoff_does_not_delay_healthy_sibling_interfaces() {
        let (closed_rx, err_tx) = make_pipe();
        drop(closed_rx); // continuously asserts `POLLERR`
        let (healthy_rx, healthy_tx) = make_pipe();

        let wake = WakePipe::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, mut frame_rx) = mpsc::channel(16);
        let err_calls = Arc::new(AtomicUsize::new(0));
        let err_calls_cl = err_calls.clone();

        // Give the faulty socket a long 400ms backoff so any shared sleep
        // would immediately blow past our delivery latency assertion.
        let reader = spawn_reader_with(
            vec![(err_tx.as_raw_fd(), 6), (healthy_rx.as_raw_fd(), 8)],
            wake.rx_fd(),
            stop.clone(),
            1_000,
            400,
            frame_tx,
            move |fd| match read_pipe_byte(fd) {
                Ok(tag) => RecvOutcome::Frame(dummy_frame(tag), 8),
                Err(e) if e.kind() == ErrorKind::WouldBlock => RecvOutcome::Empty,
                Err(_) => RecvOutcome::FatalDeviceGone,
            },
            move |_fd, _revents| {
                err_calls_cl.fetch_add(1, Ordering::SeqCst);
                PollErrorAction::Backoff
            },
            |_, _| false,
        );

        let deadline = Instant::now() + Duration::from_secs(1);
        while err_calls.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "expected faulty fd to enter backoff"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let start = Instant::now();
        for tag in 1..=5u8 {
            write_pipe_byte(&healthy_tx, tag);
            let (frame, ifindex) = frame_rx.blocking_recv().expect("healthy sibling frame");
            assert_eq!((frame.payload, ifindex), (vec![tag], 8));
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "healthy sibling delivery was delayed by faulty socket backoff: {elapsed:?}"
        );
        assert_eq!(
            err_calls.load(Ordering::SeqCst),
            1,
            "faulty fd must stay omitted from pollfds during its 400ms backoff"
        );

        stop.store(true, Ordering::Release);
        frame_rx.close();
        wake.wake();
        reader.join().unwrap();
        drop((err_tx, healthy_rx, healthy_tx));
    }
}
