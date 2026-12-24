//! Transport layer: shared ethernet frame types + platform link implementations.
//!
//! - Linux: raw AF_PACKET sockets, no libpcap at runtime (`linux.rs`)
//! - others (Windows/macOS): libpcap (`windows.rs`)
//!
//! Each platform file exports a `Link` type with the same API, selected here
//! via conditional compilation.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::Link;

#[cfg(not(target_os = "linux"))]
mod windows;
#[cfg(not(target_os = "linux"))]
pub use windows::Link;

#[cfg(any(not(target_os = "linux"), test))]
pub(super) mod capture_reader {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::Frame;

    const POLL_INTERVAL: Duration = Duration::from_millis(2);
    const MAX_BATCH_PER_ADAPTER: usize = 64;

    pub(in crate::transport) enum NextPacketOutcome {
        Packet(Option<Frame>),
        Empty,
        AdapterFailed,
    }

    pub(in crate::transport) trait PacketSource: Send + 'static {
        fn next_frame(&mut self, local_mac: Option<[u8; 6]>, ethertype: u16) -> NextPacketOutcome;
    }

    pub(in crate::transport) fn parse_captured_frame(
        data: &[u8],
        caplen: u32,
        orig_len: u32,
        local_mac: Option<[u8; 6]>,
        ethertype: u16,
    ) -> Option<Frame> {
        if caplen < orig_len || data.len() < caplen as usize {
            return None;
        }
        let frame = Frame::from_raw(data)?;
        if frame.ethertype != ethertype {
            return None;
        }
        if local_mac.is_some_and(|mac| frame.src == mac) {
            return None;
        }
        Some(frame)
    }

    /// Background thread: round-robin poll non-blocking captures in bounded
    /// batches, release the capture mutex BEFORE `blocking_send` so concurrent
    /// `Link::send_on` callers cannot AB-BA deadlock when the frame channel is
    /// full, isolate individual adapter errors in multi-device mode, and exit
    /// cleanly when `stop` is signaled or all adapters have failed.
    pub(in crate::transport) fn spawn_capture_reader<S: PacketSource>(
        caps: Arc<Mutex<Vec<S>>>,
        local_mac: Option<[u8; 6]>,
        ethertype: u16,
        tx: mpsc::Sender<(Frame, i32)>,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        crate::concurrency::spawn_thread(crate::task_names::TRANSPORT_RX, move || {
            let mut dead: Vec<bool> = Vec::new();
            let mut batch: Vec<(Frame, i32)> = Vec::new();
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                batch.clear();
                let mut idle = true;
                let all_dead = {
                    let Ok(mut caps) = caps.lock() else {
                        return;
                    };
                    if caps.is_empty() {
                        return;
                    }
                    if dead.len() < caps.len() {
                        dead.resize(caps.len(), false);
                    }
                    for (i, cap) in caps.iter_mut().enumerate() {
                        if dead[i] {
                            continue;
                        }
                        for _ in 0..MAX_BATCH_PER_ADAPTER {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            match cap.next_frame(local_mac, ethertype) {
                                NextPacketOutcome::Packet(maybe_frame) => {
                                    idle = false;
                                    if let Some(frame) = maybe_frame {
                                        batch.push((frame, i as i32));
                                    }
                                }
                                NextPacketOutcome::Empty => break,
                                NextPacketOutcome::AdapterFailed => {
                                    dead[i] = true;
                                    break;
                                }
                            }
                        }
                    }
                    dead[..caps.len()].iter().all(|&is_dead| is_dead)
                };

                for item in batch.drain(..) {
                    if stop.load(Ordering::Acquire) || tx.blocking_send(item).is_err() {
                        return;
                    }
                }
                if all_dead {
                    return;
                }
                if idle {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
        })
    }
}

/// A capture interface and its optional human-readable description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub description: Option<String>,
}

impl Interface {
    pub fn display_name(&self) -> String {
        match self.description.as_deref().map(str::trim) {
            Some(description) if !description.is_empty() => description.to_string(),
            _ => self.name.clone(),
        }
    }
}

#[cfg(test)]
mod interface_tests {
    use super::Interface;

    #[test]
    fn display_name_prefers_description() {
        let interface = Interface {
            name: r#"\\Device\\NPF_{ABC}"#.into(),
            description: Some("Ethernet".into()),
        };
        assert_eq!(interface.display_name(), "Ethernet");
    }

    #[test]
    fn display_name_falls_back_to_name_without_description() {
        let interface = Interface {
            name: "eth0".into(),
            description: None,
        };
        assert_eq!(interface.display_name(), "eth0");
    }
}

/// List the interfaces usable by `Link::open`, excluding loopback. Used by
/// interactive frontends (e.g. the lflare TUI device picker).
pub fn list_interfaces() -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(list_interface_details()?
        .into_iter()
        .map(|interface| interface.name)
        .collect())
}

/// List interfaces together with platform-provided human-readable descriptions.
pub fn list_interface_details() -> Result<Vec<Interface>, Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    {
        linux::list_interface_details()
    }
    #[cfg(not(target_os = "linux"))]
    {
        windows::list_interface_details()
    }
}

#[allow(dead_code)]
pub const ETHERTYPE: u16 = 0x88B6;

const MAX_VLAN_TAGS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub dst: [u8; 6],
    pub src: [u8; 6],
    pub vlan_id: Option<u16>,
    pub ethertype: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn from_raw(raw: &[u8]) -> Option<Self> {
        EthernetFrame::parse(raw).map(|f| f.to_owned())
    }
}

pub struct EthernetFrame<'a> {
    pub dst: &'a [u8],
    pub src: &'a [u8],
    pub vlan_id: Option<u16>,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

impl<'a> EthernetFrame<'a> {
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        if raw.len() < 14 {
            return None;
        }
        let dst = &raw[0..6];
        let src = &raw[6..12];
        let mut ethertype = u16::from_be_bytes([raw[12], raw[13]]);
        let mut offset = 14;
        let mut vlan_id = None;
        let mut vlan_tags = 0;
        while matches!(ethertype, 0x8100 | 0x88a8 | 0x9100) {
            if vlan_tags >= MAX_VLAN_TAGS || raw.len() < offset + 4 {
                return None;
            }
            vlan_id = Some(u16::from_be_bytes([raw[offset], raw[offset + 1]]) & 0x0fff);
            ethertype = u16::from_be_bytes([raw[offset + 2], raw[offset + 3]]);
            offset += 4;
            vlan_tags += 1;
        }
        Some(Self {
            dst,
            src,
            vlan_id,
            ethertype,
            payload: &raw[offset..],
        })
    }

    pub fn to_owned(&self) -> Frame {
        let mut dst = [0u8; 6];
        dst.copy_from_slice(self.dst);
        let mut src = [0u8; 6];
        src.copy_from_slice(self.src);
        Frame {
            dst,
            src,
            vlan_id: self.vlan_id,
            ethertype: self.ethertype,
            payload: self.payload.to_vec(),
        }
    }

    #[allow(dead_code)]
    pub fn is_landscape(&self) -> bool {
        self.ethertype == ETHERTYPE
    }
}

pub fn fmt_mac(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;

    use super::capture_reader::{
        NextPacketOutcome, PacketSource, parse_captured_frame, spawn_capture_reader,
    };
    use super::*;

    #[test]
    fn parse_landscape_frame() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e]); // dst
        raw.extend_from_slice(&[0x00, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]); // src
        raw.extend_from_slice(&[0x88, 0xb6]); // ethertype landscape
        raw.extend_from_slice(&[1, 2, 3]); // payload

        let frame = EthernetFrame::parse(&raw).expect("frame");
        assert!(frame.is_landscape());
        assert_eq!(frame.vlan_id, None);
        assert_eq!(frame.payload, &[1, 2, 3]);

        let owned = frame.to_owned();
        assert_eq!(owned.payload, vec![1, 2, 3]);
        assert_eq!(
            Frame::from_raw(&raw).expect("owned").src,
            [0x00, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]
        );
    }

    #[test]
    fn parse_vlan_frame() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0xff; 6]);
        raw.extend_from_slice(&[0x01; 6]);
        raw.extend_from_slice(&[0x81, 0x00, 0x00, 0x64, 0x88, 0xb6]); // vlan 100 + ethertype
        raw.extend_from_slice(&[0xaa]);

        let frame = EthernetFrame::parse(&raw).expect("frame");
        assert_eq!(frame.vlan_id, Some(100));
        assert!(frame.is_landscape());
        assert_eq!(frame.payload, &[0xaa]);
    }

    #[test]
    fn rejects_short_frames() {
        assert!(EthernetFrame::parse(&[0; 13]).is_none());
    }

    #[test]
    fn parse_qinq_two_vlan_tags() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0xff; 6]);
        raw.extend_from_slice(&[0x02; 6]);
        raw.extend_from_slice(&[0x88, 0xa8, 0x00, 0x0a]); // outer S-TAG 10
        raw.extend_from_slice(&[0x81, 0x00, 0x00, 0x64]); // inner C-TAG 100
        raw.extend_from_slice(&[0x88, 0xb6]); // ethertype landscape
        raw.extend_from_slice(&[0x42]);

        let frame = EthernetFrame::parse(&raw).expect("qinq frame");
        assert_eq!(frame.vlan_id, Some(100));
        assert!(frame.is_landscape());
        assert_eq!(frame.payload, &[0x42]);
    }

    #[test]
    fn rejects_more_than_two_vlan_tags() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0xff; 6]);
        raw.extend_from_slice(&[0x02; 6]);
        raw.extend_from_slice(&[0x88, 0xa8, 0x00, 0x0a]); // tag 1
        raw.extend_from_slice(&[0x91, 0x00, 0x00, 0x14]); // tag 2
        raw.extend_from_slice(&[0x81, 0x00, 0x00, 0x64]); // tag 3 (exceeds depth 2)
        raw.extend_from_slice(&[0x88, 0xb6, 0x99]);

        assert!(EthernetFrame::parse(&raw).is_none());

        // Truncated second VLAN tag is also rejected.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&[0xff; 6]);
        truncated.extend_from_slice(&[0x02; 6]);
        truncated.extend_from_slice(&[0x88, 0xa8, 0x00, 0x0a]);
        truncated.extend_from_slice(&[0x81, 0x00, 0x00]);
        assert!(EthernetFrame::parse(&truncated).is_none());
    }

    enum FakeEvent {
        Raw {
            data: Vec<u8>,
            caplen: u32,
            orig_len: u32,
        },
        Empty,
        Fail,
    }

    struct FakeCapture {
        events: VecDeque<FakeEvent>,
        sent: usize,
    }

    impl FakeCapture {
        fn new(events: Vec<FakeEvent>) -> Self {
            Self {
                events: events.into(),
                sent: 0,
            }
        }
    }

    impl PacketSource for FakeCapture {
        fn next_frame(&mut self, local_mac: Option<[u8; 6]>, ethertype: u16) -> NextPacketOutcome {
            match self.events.pop_front() {
                Some(FakeEvent::Raw {
                    data,
                    caplen,
                    orig_len,
                }) => NextPacketOutcome::Packet(parse_captured_frame(
                    &data, caplen, orig_len, local_mac, ethertype,
                )),
                Some(FakeEvent::Empty) | None => NextPacketOutcome::Empty,
                Some(FakeEvent::Fail) => NextPacketOutcome::AdapterFailed,
            }
        }
    }

    fn raw_eth_frame(src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut raw = Vec::with_capacity(14 + payload.len());
        raw.extend_from_slice(&[0xff; 6]);
        raw.extend_from_slice(&src);
        raw.extend_from_slice(&ethertype.to_be_bytes());
        raw.extend_from_slice(payload);
        raw
    }

    #[test]
    fn capture_reader_releases_lock_before_blocking_send_on_large_burst() {
        const CHANNEL_CAP: usize = 1024;
        const TOTAL_FRAMES: usize = 1100;

        let peer_mac = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x01];
        let local_mac = Some([0x02, 0x00, 0x00, 0x00, 0x00, 0x99]);
        let events: Vec<FakeEvent> = (0..TOTAL_FRAMES)
            .map(|seq| {
                let bytes = (seq as u32).to_be_bytes();
                let data = raw_eth_frame(peer_mac, ETHERTYPE, &bytes);
                let len = data.len() as u32;
                FakeEvent::Raw {
                    data,
                    caplen: len,
                    orig_len: len,
                }
            })
            .collect();

        let caps = Arc::new(Mutex::new(vec![FakeCapture::new(events)]));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(CHANNEL_CAP);
        let reader = spawn_capture_reader(caps.clone(), local_mac, ETHERTYPE, tx, stop.clone());

        // Wait until the 1024-slot channel is completely full so the reader
        // thread is blocked in `tx.blocking_send` for the remaining frames.
        let deadline = Instant::now() + Duration::from_secs(2);
        while rx.len() < CHANNEL_CAP {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for burst to fill channel"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // Give the reader thread a brief moment to enter `blocking_send`.
        std::thread::sleep(Duration::from_millis(10));

        // Simulating `Link::send_on`: acquiring `caps.lock()` while the reader
        // is blocked in `tx.blocking_send` must succeed without AB-BA deadlock.
        {
            let lock_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                if let Ok(mut guard) = caps.try_lock() {
                    guard[0].sent += 1;
                    break;
                }
                assert!(
                    Instant::now() < lock_deadline,
                    "caps mutex remained locked across blocking_send (AB-BA deadlock)"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        for expected in 0..TOTAL_FRAMES {
            let (frame, ifindex) = rx.blocking_recv().expect("frame from burst");
            assert_eq!(ifindex, 0);
            assert_eq!(frame.payload, (expected as u32).to_be_bytes());
        }
        assert_eq!(caps.lock().unwrap()[0].sent, 1);

        stop.store(true, Ordering::Release);
        rx.close();
        reader.join().expect("join capture reader");
    }

    #[test]
    fn capture_reader_skips_truncated_packets_and_isolates_failed_adapter() {
        let own_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let peer_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

        let truncated_data = raw_eth_frame(peer_mac, ETHERTYPE, &[0xde, 0xad, 0xbe, 0xef]);
        let own_echo = raw_eth_frame(own_mac, ETHERTYPE, &[0xee]);
        let valid0 = raw_eth_frame(peer_mac, ETHERTYPE, &[0x0a]);
        let valid1 = raw_eth_frame(peer_mac, ETHERTYPE, &[0x0b]);
        let valid2 = raw_eth_frame(peer_mac, ETHERTYPE, &[0x0c]);

        let cap0 = FakeCapture::new(vec![
            FakeEvent::Raw {
                data: truncated_data,
                caplen: 15,
                orig_len: 64,
            },
            FakeEvent::Raw {
                caplen: own_echo.len() as u32,
                orig_len: own_echo.len() as u32,
                data: own_echo,
            },
            FakeEvent::Raw {
                caplen: valid0.len() as u32,
                orig_len: valid0.len() as u32,
                data: valid0,
            },
            FakeEvent::Fail,
        ]);
        let cap1 = FakeCapture::new(vec![
            FakeEvent::Raw {
                caplen: valid1.len() as u32,
                orig_len: valid1.len() as u32,
                data: valid1,
            },
            FakeEvent::Empty,
            FakeEvent::Raw {
                caplen: valid2.len() as u32,
                orig_len: valid2.len() as u32,
                data: valid2,
            },
            FakeEvent::Fail,
        ]);

        let caps = Arc::new(Mutex::new(vec![cap0, cap1]));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(16);
        let reader = spawn_capture_reader(caps, Some(own_mac), ETHERTYPE, tx, stop);

        let mut received = Vec::new();
        while let Some((frame, ifindex)) = rx.blocking_recv() {
            received.push((frame.payload, ifindex));
        }
        reader.join().expect("reader exits once all adapters fail");

        assert_eq!(
            received,
            vec![(vec![0x0a], 0), (vec![0x0b], 1), (vec![0x0c], 1)]
        );
    }

    #[test]
    fn capture_reader_joins_cleanly_on_drop_when_idle_or_channel_full() {
        let peer_mac = [0x02, 0x10, 0x20, 0x30, 0x40, 0x50];

        // 1. Idle capture reader stops and joins promptly.
        {
            let caps = Arc::new(Mutex::new(vec![FakeCapture::new(vec![])]));
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, mut rx) = mpsc::channel(8);
            let reader = spawn_capture_reader(caps, None, ETHERTYPE, tx, stop.clone());
            std::thread::sleep(Duration::from_millis(6));
            stop.store(true, Ordering::Release);
            rx.close();
            reader.join().expect("join idle capture reader");
        }

        // 2. Capture reader blocked on a full channel unblocks and joins on drop.
        {
            let events: Vec<FakeEvent> = (0..16)
                .map(|i| {
                    let data = raw_eth_frame(peer_mac, ETHERTYPE, &[i]);
                    let len = data.len() as u32;
                    FakeEvent::Raw {
                        data,
                        caplen: len,
                        orig_len: len,
                    }
                })
                .collect();
            let caps = Arc::new(Mutex::new(vec![FakeCapture::new(events)]));
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, mut rx) = mpsc::channel(2);
            let reader = spawn_capture_reader(caps, None, ETHERTYPE, tx, stop.clone());
            let deadline = Instant::now() + Duration::from_secs(1);
            while rx.len() < 2 {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Release);
            rx.close();
            reader.join().expect("join full-channel capture reader");
        }
    }
}
