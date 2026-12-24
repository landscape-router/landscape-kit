//! Windows/other link layer: libpcap (Npcap).
//!
//! A background reader thread polls the captures and pushes frames into a
//! tokio channel, so `recv`/`recv_with_meta` are async. Multiple devices are
//! supported (one capture each); `any` (all interfaces) is not available on
//! this platform.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use pcap::{Capture, Device, Linktype};
use tokio::sync::mpsc;

use super::capture_reader::{
    NextPacketOutcome, PacketSource, parse_captured_frame, spawn_capture_reader,
};
use super::{Frame, Interface};

const CAPTURE_TIMEOUT_MS: i32 = 500;
const MULTI_TIMEOUT_MS: i32 = 100;
const CAPTURE_SNAPLEN: i32 = 65535;
const FRAME_CHANNEL_CAPACITY: usize = 1024;

/// Non-loopback interfaces available on this host (used by the TUI picker).
pub fn list_interface_details() -> Result<Vec<Interface>, Box<dyn std::error::Error>> {
    Ok(Device::list()?
        .into_iter()
        .filter(|d| !d.flags.is_loopback())
        .map(|d| Interface {
            name: d.name,
            description: d.desc,
        })
        .collect())
}

enum OpenCaptureError {
    NonEthernet(Linktype),
    Pcap(pcap::Error),
}

impl From<pcap::Error> for OpenCaptureError {
    fn from(err: pcap::Error) -> Self {
        Self::Pcap(err)
    }
}

fn open_ethernet_capture(
    dev: Device,
    timeout: i32,
    ethertype: u16,
) -> Result<Capture<pcap::Active>, OpenCaptureError> {
    let cap = Capture::from_device(dev)?
        .snaplen(CAPTURE_SNAPLEN)
        .promisc(true)
        .timeout(timeout)
        .immediate_mode(true)
        .open()?;
    let datalink = cap.get_datalink();
    if datalink != Linktype::ETHERNET {
        return Err(OpenCaptureError::NonEthernet(datalink));
    }
    // Non-blocking captures: `next_packet` never blocks. On Windows a
    // blocking `pcap_next_ex` in immediate mode can wait forever, and
    // doing that while holding the capture lock deadlocks the send
    // path, which needs the same lock.
    let mut cap = cap.setnonblock()?;
    cap.filter(&format!("ether proto {:#x}", ethertype), true)?;
    Ok(cap)
}

fn lookup_local_mac(primary_dev: &str) -> Result<Option<[u8; 6]>, mac_address::MacAddressError> {
    if let Some(mac) = mac_address::mac_address_by_name(primary_dev)?
        .map(|m| m.bytes())
        .filter(|b| *b != [0; 6])
    {
        return Ok(Some(mac));
    }
    if let Some(guid) = primary_dev.strip_prefix(r"\Device\NPF_")
        && let Some(mac) = mac_address::mac_address_by_name(guid)?
            .map(|m| m.bytes())
            .filter(|b| *b != [0; 6])
    {
        return Ok(Some(mac));
    }
    Ok(mac_address::get_mac_address()?
        .map(|m| m.bytes())
        .filter(|b| *b != [0; 6]))
}

impl PacketSource for Capture<pcap::Active> {
    fn next_frame(&mut self, local_mac: Option<[u8; 6]>, ethertype: u16) -> NextPacketOutcome {
        match self.next_packet() {
            Ok(pkt) => NextPacketOutcome::Packet(parse_captured_frame(
                pkt.data,
                pkt.header.caplen,
                pkt.header.len,
                local_mac,
                ethertype,
            )),
            Err(pcap::Error::TimeoutExpired) => NextPacketOutcome::Empty,
            Err(_) => NextPacketOutcome::AdapterFailed,
        }
    }
}

pub struct Link {
    caps: Arc<Mutex<Vec<Capture<pcap::Active>>>>,
    names: Vec<String>,
    local_mac: Option<[u8; 6]>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<(Frame, i32)>,
}

impl Link {
    pub fn open(
        devs: &[String],
        ethertype: u16,
        mac_override: Option<[u8; 6]>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if devs.iter().any(|d| d == "any") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "'any' (all interfaces) is not supported on this platform, list the devices explicitly",
            )
            .into());
        }

        let list = Device::list()?;
        let (names, caps) = if devs.is_empty() {
            let mut first_pcap_err: Option<pcap::Error> = None;
            let mut selected: Option<(String, Capture<pcap::Active>)> = None;
            for dev in list.into_iter().filter(|d| !d.flags.is_loopback()) {
                let name = dev.name.clone();
                match open_ethernet_capture(dev, CAPTURE_TIMEOUT_MS, ethertype) {
                    Ok(cap) => {
                        selected = Some((name, cap));
                        break;
                    }
                    Err(OpenCaptureError::NonEthernet(_)) => continue,
                    Err(OpenCaptureError::Pcap(err)) => {
                        if first_pcap_err.is_none() {
                            first_pcap_err = Some(err);
                        }
                    }
                }
            }
            match selected {
                Some((name, cap)) => (vec![name], vec![cap]),
                None => {
                    if let Some(err) = first_pcap_err {
                        return Err(err.into());
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "no non-loopback Ethernet device",
                    )
                    .into());
                }
            }
        } else {
            let names = devs.to_vec();
            let timeout = if names.len() == 1 {
                CAPTURE_TIMEOUT_MS
            } else {
                MULTI_TIMEOUT_MS
            };
            let mut caps = Vec::with_capacity(names.len());
            for name in &names {
                let dev = list
                    .iter()
                    .find(|d| d.name == *name)
                    .cloned()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "device not found: {name} (run --list to see available devices)"
                            ),
                        )
                    })?;
                let cap = match open_ethernet_capture(dev, timeout, ethertype) {
                    Ok(cap) => cap,
                    Err(OpenCaptureError::NonEthernet(datalink)) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "device {name} uses non-Ethernet datalink ({datalink:?}); select an Ethernet adapter"
                            ),
                        )
                        .into());
                    }
                    Err(OpenCaptureError::Pcap(err)) => return Err(err.into()),
                };
                caps.push(cap);
            }
            (names, caps)
        };

        let local_mac = match mac_override {
            Some(m) => Some(m),
            None => lookup_local_mac(&names[0])?,
        };
        let caps = Arc::new(Mutex::new(caps));
        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, frame_rx) = mpsc::channel(FRAME_CHANNEL_CAPACITY);
        let reader =
            spawn_capture_reader(caps.clone(), local_mac, ethertype, frame_tx, stop.clone());
        Ok(Self {
            caps,
            names,
            local_mac,
            stop,
            reader: Some(reader),
            rx: frame_rx,
        })
    }

    pub fn local_mac(&self) -> Option<[u8; 6]> {
        self.local_mac
    }

    /// The device names as given on the command line.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Name of the device a received frame came from (index within `names`).
    pub fn ifname(&self, ifindex: i32) -> String {
        self.names
            .get(ifindex as usize)
            .cloned()
            .unwrap_or_else(|| format!("#{ifindex}"))
    }

    pub fn send(
        &mut self,
        dst: &[u8; 6],
        ethertype: u16,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.send_on(0, dst, ethertype, payload)
    }

    /// Send on the capture at position `ifindex` in the device list.
    pub fn send_on(
        &mut self,
        ifindex: i32,
        dst: &[u8; 6],
        ethertype: u16,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut caps = self.caps.lock().unwrap();
        let cap = caps.get_mut(ifindex as usize).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown interface index {ifindex}"),
            )
        })?;
        let src = self.local_mac.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "cannot determine local MAC address, use --mac",
            )
        })?;
        let mut buf = Vec::with_capacity(14 + payload.len());
        buf.extend_from_slice(dst);
        buf.extend_from_slice(&src);
        buf.extend_from_slice(&ethertype.to_be_bytes());
        buf.extend_from_slice(payload);
        Ok(cap.sendpacket(buf)?)
    }

    /// Wait for a frame with the given ethertype.
    pub async fn recv(&mut self, ethertype: u16) -> Result<Frame, Box<dyn std::error::Error>> {
        let (f, _) = self.recv_with_meta(ethertype).await?;
        Ok(f)
    }

    /// Like `recv`, but also returns the index of the device the frame came
    /// from within the device list.
    pub async fn recv_with_meta(
        &mut self,
        ethertype: u16,
    ) -> Result<(Frame, i32), Box<dyn std::error::Error>> {
        loop {
            match self.rx.recv().await {
                Some((f, ifindex)) if f.ethertype == ethertype => return Ok((f, ifindex)),
                Some(_) => {}
                None => {
                    return Err(io::Error::new(io::ErrorKind::NotConnected, "link closed").into());
                }
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.rx.close();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Ok(mut caps) = self.caps.lock() {
            caps.clear();
        }
    }
}
