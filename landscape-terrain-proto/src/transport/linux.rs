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
        let raw_fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();

        let (frame_tx, frame_rx) = mpsc::channel(FRAME_CHANNEL_CAPACITY);
        let reader = spawn_reader(
            raw_fds,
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

/// Background thread: poll all sockets alongside the wakeup pipe and push
/// matching frames into the channel. Exits cleanly when signaled via `stop` +
/// `wake_fd`, when the channel closes, or when all bound interfaces are gone.
fn spawn_reader(
    fds: Vec<RawFd>,
    wake_fd: RawFd,
    stop: Arc<AtomicBool>,
    macs: Arc<Mutex<HashMap<i32, [u8; 6]>>>,
    ethertype: u16,
    tx: mpsc::Sender<(Frame, i32)>,
) -> JoinHandle<()> {
    spawn_reader_with(
        fds,
        wake_fd,
        stop,
        POLL_INTERVAL_MS,
        ERR_BACKOFF_MS,
        tx,
        move |fd| recv_one(fd, &macs, ethertype),
        inspect_poll_error,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_reader_with<R, E>(
    mut data_fds: Vec<RawFd>,
    wake_fd: RawFd,
    stop: Arc<AtomicBool>,
    poll_interval_ms: i32,
    err_backoff_ms: i32,
    tx: mpsc::Sender<(Frame, i32)>,
    mut recv_fn: R,
    mut err_fn: E,
) -> JoinHandle<()>
where
    R: FnMut(RawFd) -> RecvOutcome + Send + 'static,
    E: FnMut(RawFd, libc::c_short) -> PollErrorAction + Send + 'static,
{
    crate::concurrency::spawn_thread(crate::task_names::TRANSPORT_RX, move || {
        let mut pfds = Vec::with_capacity(1 + data_fds.len());
        loop {
            if stop.load(Ordering::Acquire) || data_fds.is_empty() {
                return;
            }
            pfds.clear();
            pfds.push(libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            for &fd in &data_fds {
                pfds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            let n = unsafe {
                libc::poll(
                    pfds.as_mut_ptr(),
                    pfds.len() as libc::nfds_t,
                    poll_interval_ms,
                )
            };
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
                continue;
            }

            let mut need_backoff = false;
            let mut keep = vec![true; data_fds.len()];
            for (i, &fd) in data_fds.iter().enumerate() {
                let revents = pfds[1 + i].revents;
                if revents == 0 {
                    continue;
                }
                if revents & libc::POLLNVAL != 0 {
                    keep[i] = false;
                    continue;
                }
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
                                keep[i] = false;
                                break;
                            }
                            RecvOutcome::TransientError => {
                                need_backoff = true;
                                break;
                            }
                        }
                    }
                }
                if keep[i] && revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    match err_fn(fd, revents) {
                        PollErrorAction::RemoveFd => keep[i] = false,
                        PollErrorAction::Backoff => need_backoff = true,
                    }
                }
            }

            let mut idx = 0;
            data_fds.retain(|_| {
                let retain = keep[idx];
                idx += 1;
                retain
            });
            if data_fds.is_empty() {
                return;
            }

            if need_backoff && !stop.load(Ordering::Acquire) {
                let mut wake_pfd = libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut wake_pfd, 1, err_backoff_ms) };
                if rc > 0 && wake_pfd.revents & libc::POLLIN != 0 {
                    drain_wake_pipe(wake_fd);
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
            }
        }
    })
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
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::{Duration, Instant};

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
            vec![old_data_raw_fd],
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
            vec![data_rx.as_raw_fd()],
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
            vec![data_rx.as_raw_fd()],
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
                vec![err_tx.as_raw_fd(), healthy_rx.as_raw_fd()],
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
                vec![err_tx.as_raw_fd(), healthy_rx.as_raw_fd()],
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
}
