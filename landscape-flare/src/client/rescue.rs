use super::{
    ClientConfig, ClientEvent, EthLink, FrameLink, LogLevel, SessionEnd, emit_event, session_loop,
};
use landscape_terrain_proto::{
    protocol::{frame, v6},
    transport::{Link, fmt_mac},
};
use std::{collections::BTreeMap, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone)]
pub struct Device {
    pub name: String,
    pub fingerprint: String,
    pub mac: [u8; 6],
    public: [u8; 32],
}

pub async fn discover(
    devs: &[String],
    eth: u16,
    mac: Option<[u8; 6]>,
    gate: &v6::Discovery,
    token: &str,
) -> Result<Vec<Device>> {
    if devs.len() > 1 || devs.iter().any(|d| d == "any") {
        return Err("select one client interface".into());
    }
    let mut link = Link::open(devs, eth, mac)?;
    let id = rand::random::<u64>();
    let mut query = id.to_be_bytes().to_vec();
    query.extend_from_slice(token.as_bytes());
    let request = gate.encode(frame::TYPE_DISCOVER, 0, &query)?;
    let mut devices = BTreeMap::new();
    for _ in 0..2 {
        link.send(&super::BROADCAST, eth, &request)?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(550);
        while let Ok(result) = tokio::time::timeout_at(deadline, link.recv(eth)).await {
            let response = result?;
            let Ok(f) = v6::decode(&response.payload) else {
                continue;
            };
            if f.msg_type != frame::TYPE_RESP || f.session_id != 0 {
                continue;
            }
            let Some(body) = gate.open(&f) else { continue };
            record_device(&mut devices, id, response.src, &body);
        }
    }
    Ok(devices.into_values().collect())
}

fn record_device(devices: &mut BTreeMap<String, Device>, id: u64, mac: [u8; 6], body: &[u8]) {
    if body.get(..8) != Some(id.to_be_bytes().as_slice()) || body.len() > 256 {
        return;
    }
    let Some(public) = body.get(8..40) else {
        return;
    };
    let Ok(name) = std::str::from_utf8(&body[40..]) else {
        return;
    };
    if name.chars().any(char::is_control) {
        return;
    }
    let fingerprint = v6::fingerprint(public);
    if devices.len() < 256 {
        devices
            .entry(fingerprint.clone())
            .or_insert_with(|| Device {
                name: name.to_string(),
                fingerprint,
                mac,
                public: public.try_into().expect("32 bytes"),
            });
    }
}

pub struct Connection {
    link: Link,
    eth: u16,
    device: Device,
    sid: u32,
    channel: v6::Transport,
}

const HANDSHAKE_TIMEOUT_RETRIES: usize = 3;
const MAX_REJECTED_WELCOMES: usize = 5;
const MAX_HANDSHAKE_SENDS: usize = HANDSHAKE_TIMEOUT_RETRIES + MAX_REJECTED_WELCOMES;
const HANDSHAKE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_OVERALL_TIMEOUT: Duration = Duration::from_secs(5);

fn next_sid(prev: u32) -> u32 {
    loop {
        let sid = rand::random::<u32>().max(1);
        if sid != prev {
            return sid;
        }
    }
}

async fn handshake_connect<L: FrameLink>(
    link: &mut L,
    gate: &v6::Discovery,
    device: &mut Device,
    attempt_timeout: Duration,
    overall_timeout: Duration,
) -> Result<(u32, v6::Transport)> {
    let expected_public = device.public;
    let new_attempt = |prev: u32| -> Result<_> {
        let sid = next_sid(prev);
        let mut noise = v6::handshake(sid, None)?;
        let mut hello = expected_public.to_vec();
        hello.extend(v6::write_handshake(&mut noise)?);
        let message = gate.encode(v6::HELLO, sid, &hello)?;
        Ok((sid, noise, message))
    };

    let overall_deadline = tokio::time::Instant::now() + overall_timeout;
    let (mut sid, mut noise, mut message) = new_attempt(0)?;
    let mut rejected = 0usize;
    let mut timeout_retries = 0usize;
    let mut total_sends = 0usize;

    loop {
        let now = tokio::time::Instant::now();
        if now >= overall_deadline || total_sends >= MAX_HANDSHAKE_SENDS {
            break;
        }
        link.send_frame(&device.mac, &message)?;
        total_sends += 1;

        let window_deadline = (now + attempt_timeout).min(overall_deadline);
        let mut timed_out = true;
        while tokio::time::Instant::now() < window_deadline {
            let Ok(result) = tokio::time::timeout_at(window_deadline, link.recv_frame()).await
            else {
                break;
            };
            let reply = result?;
            let Ok(f) = v6::decode(&reply.payload) else {
                continue;
            };
            if f.session_id != sid || f.msg_type != v6::WELCOME || f.seq != 0 {
                continue;
            }
            // `read_handshake` may mutate `noise` on failure and `for_device`
            // consumes it by value. On any invalid or wrong-identity WELCOME,
            // discard the tainted handshake and rotate to a fresh attempt.
            let candidate = noise;
            let verified = (|| {
                let mut hs = candidate;
                v6::read_handshake(&mut hs, f.payload).ok()?;
                v6::Transport::for_device(hs, &expected_public).ok()
            })();
            if let Some(channel) = verified {
                device.mac = reply.src;
                return Ok((sid, channel));
            }
            rejected += 1;
            if rejected >= MAX_REJECTED_WELCOMES || total_sends >= MAX_HANDSHAKE_SENDS {
                return Err("selected device did not complete the Noise handshake".into());
            }
            (sid, noise, message) = new_attempt(sid)?;
            timed_out = false;
            break;
        }
        if timed_out {
            timeout_retries += 1;
            if timeout_retries >= HANDSHAKE_TIMEOUT_RETRIES {
                break;
            }
        }
    }
    Err("selected device did not complete the Noise handshake".into())
}

pub async fn connect(
    devs: &[String],
    eth: u16,
    mac: Option<[u8; 6]>,
    gate: &v6::Discovery,
    mut device: Device,
) -> Result<Connection> {
    let mut link = Link::open(devs, eth, mac)?;
    let (sid, channel) = {
        let mut eth_link = EthLink {
            link: &mut link,
            eth,
        };
        handshake_connect(
            &mut eth_link,
            gate,
            &mut device,
            HANDSHAKE_ATTEMPT_TIMEOUT,
            HANDSHAKE_OVERALL_TIMEOUT,
        )
        .await?
    };
    Ok(Connection {
        link,
        eth,
        device,
        sid,
        channel,
    })
}

async fn request_ports(
    link: &mut impl FrameLink,
    mac: &[u8; 6],
    sid: u32,
    channel: &mut v6::Transport,
) -> Result<Vec<u16>> {
    // Retransmit exactly the same ciphertext so a lost READY can be recovered.
    let request = channel.seal(v6::OPEN, sid, &[])?;
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut retry = tokio::time::interval(Duration::from_secs(2));
        loop {
            let reply = tokio::select! {
                reply = link.recv_frame() => reply?,
                _ = retry.tick() => {
                    link.send_frame(mac, &request)?;
                    continue;
                }
            };
            let Ok(f) = v6::decode(&reply.payload) else {
                continue;
            };
            if reply.src != *mac || f.session_id != sid || f.msg_type != v6::READY {
                continue;
            }
            let Some(data) = channel.open(&f) else {
                continue;
            };
            if data.is_empty()
                || data.len() > v6::MAX_FORWARD_PORTS * 2
                || data.len() % 2 != 0
                || data.chunks_exact(2).any(|p| p == [0, 0])
            {
                return Err("invalid port list".into());
            }
            return Ok::<Vec<u16>, Box<dyn std::error::Error>>(
                data.chunks_exact(2)
                    .map(|p| u16::from_be_bytes([p[0], p[1]]))
                    .collect(),
            );
        }
    })
    .await
    .map_err(|_| "session setup timed out; update lkit and lflare together")?
}

impl Connection {
    pub async fn run(mut self, mut cfg: ClientConfig<'_>) -> Result<()> {
        let ports = request_ports(
            &mut EthLink {
                link: &mut self.link,
                eth: self.eth,
            },
            &self.device.mac,
            self.sid,
            &mut self.channel,
        )
        .await?;
        cfg.log.emit(
            LogLevel::Info,
            format!(
                "session {} established with {}",
                self.sid, self.device.fingerprint
            ),
        );
        emit_event(
            &cfg.events,
            ClientEvent::SessionReady {
                session_id: self.sid,
                server_mac: fmt_mac(&self.device.mac),
                advertised_ports: ports.clone(),
            },
        );
        let notify = cfg.shutdown.clone().unwrap_or_default();
        let signal = tokio::spawn({
            let notify = notify.clone();
            async move {
                super::wait_for_shutdown().await;
                notify.notify_one();
            }
        });
        let mut controls = cfg.forward_control.take();
        let mut forwards = cfg.forwards.to_vec();
        let end = session_loop(
            &mut EthLink {
                link: &mut self.link,
                eth: self.eth,
            },
            &self.device.mac,
            self.sid,
            v6::Channel::Noise(self.channel),
            &cfg,
            notify,
            &mut controls,
            &mut forwards,
            &ports,
        )
        .await;
        signal.abort();
        match end? {
            SessionEnd::Shutdown => Ok(()),
            _ => Err("selected device disconnected; confirm the device to reconnect".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use landscape_terrain_proto::transport::Frame;
    use std::collections::VecDeque;

    fn frame(src: [u8; 6], payload: Vec<u8>) -> Frame {
        Frame {
            dst: [0x02; 6],
            src,
            vlan_id: None,
            ethertype: 0x88b6,
            payload,
        }
    }

    fn responder_welcome(
        gate: &v6::Discovery,
        hello_raw: &[u8],
        responder_private: &[u8; 32],
    ) -> (u32, Vec<u8>, v6::Transport) {
        let f = v6::decode(hello_raw).unwrap();
        assert_eq!(f.msg_type, v6::HELLO);
        let body = gate.open(&f).unwrap();
        let mut noise = v6::handshake(f.session_id, Some(responder_private)).unwrap();
        v6::read_handshake(&mut noise, &body[32..]).unwrap();
        let welcome = v6::packet(
            v6::WELCOME,
            f.session_id,
            0,
            &v6::write_handshake(&mut noise).unwrap(),
        );
        let transport = v6::Transport::new(noise).unwrap();
        (f.session_id, welcome, transport)
    }

    struct ScriptedLink<F> {
        on_send: F,
        inbound: VecDeque<Frame>,
        sent_sids: Vec<u32>,
    }

    impl<F> ScriptedLink<F>
    where
        F: FnMut(usize, &[u8], &mut VecDeque<Frame>),
    {
        fn new(on_send: F) -> Self {
            Self {
                on_send,
                inbound: VecDeque::new(),
                sent_sids: Vec::new(),
            }
        }
    }

    impl<F> FrameLink for ScriptedLink<F>
    where
        F: FnMut(usize, &[u8], &mut VecDeque<Frame>),
    {
        fn send_frame(&mut self, _dst: &[u8; 6], payload: &[u8]) -> Result<()> {
            let f = v6::decode(payload).unwrap();
            let attempt = self.sent_sids.len();
            self.sent_sids.push(f.session_id);
            (self.on_send)(attempt, payload, &mut self.inbound);
            Ok(())
        }

        async fn recv_frame(&mut self) -> Result<Frame> {
            match self.inbound.pop_front() {
                Some(f) => Ok(f),
                None => std::future::pending().await,
            }
        }
    }

    fn test_device(private: &[u8; 32], mac: [u8; 6]) -> Device {
        let public = v6::public_key(private);
        Device {
            name: "router".into(),
            fingerprint: v6::fingerprint(&public),
            mac,
            public,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lost_ready_retries_the_same_open_after_device_confirmation() {
        let gate = v6::Discovery::new(None);
        let key = [7; 32];
        let mut device = test_device(&key, [0xaa; 6]);
        let mac = device.mac;
        let mut peer = None;
        let mut cached = None;
        let mut link = ScriptedLink::new(|attempt, raw, inbound| {
            let f = v6::decode(raw).unwrap();
            match attempt {
                0 => {
                    let (_, welcome, transport) = responder_welcome(&gate, raw, &key);
                    peer = Some(transport);
                    inbound.push_back(frame(mac, welcome));
                }
                1 => {
                    assert_eq!(f.msg_type, v6::OPEN);
                    let peer = peer.as_mut().unwrap();
                    assert!(peer.open(&f).unwrap().is_empty());
                    let ready = peer
                        .seal(v6::READY, f.session_id, &[0, 22, 0x19, 0x2b])
                        .unwrap();
                    cached = Some((raw.to_vec(), ready));
                }
                2 => {
                    let (open, ready) = cached.take().unwrap();
                    assert_eq!(raw, open);
                    inbound.push_back(frame(mac, ready));
                }
                _ => panic!("unexpected extra retry"),
            }
        });
        let (sid, mut channel) = handshake_connect(
            &mut link,
            &gate,
            &mut device,
            HANDSHAKE_ATTEMPT_TIMEOUT,
            HANDSHAKE_OVERALL_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(link.sent_sids, [sid]);
        let ports = request_ports(&mut link, &mac, sid, &mut channel)
            .await
            .unwrap();
        assert_eq!(ports, [22, 6443]);
        assert_eq!(link.sent_sids, [sid, sid, sid]);
    }

    // Exercise the session loop with a real Noise peer, no interfaces or listeners.
    async fn keepalive_session(
        mut reply: impl FnMut(usize, u32, &mut v6::Transport) -> Option<Vec<u8>>,
    ) -> (SessionEnd, Vec<Duration>, Duration) {
        let gate = v6::Discovery::new(None);
        let key = [7; 32];
        let mut device = test_device(&key, [0xaa; 6]);
        let mac = device.mac;
        let start = tokio::time::Instant::now();
        let mut probes = Vec::new();
        let mut peer = None;
        let mut link = ScriptedLink::new(|_, raw, inbound| {
            let f = v6::decode(raw).unwrap();
            let response = match f.msg_type {
                v6::HELLO => {
                    let (_, welcome, transport) = responder_welcome(&gate, raw, &key);
                    peer = Some(transport);
                    Some(welcome)
                }
                frame::TYPE_KEEPALIVE => {
                    let peer = peer.as_mut().unwrap();
                    assert!(peer.open(&f).unwrap().is_empty());
                    probes.push(start.elapsed());
                    reply(probes.len(), f.session_id, peer)
                }
                frame::TYPE_TEARDOWN => None,
                other => panic!("unexpected client frame {other}"),
            };
            if let Some(payload) = response {
                inbound.push_back(frame(mac, payload));
            }
        });
        let (sid, channel) = handshake_connect(
            &mut link,
            &gate,
            &mut device,
            HANDSHAKE_ATTEMPT_TIMEOUT,
            HANDSHAKE_OVERALL_TIMEOUT,
        )
        .await
        .unwrap();
        let cfg = ClientConfig {
            devs: &[],
            ethertype: 0x88b6,
            mac: None,
            user: "",
            psk: "",
            client_name: "",
            forwards: &[],
            token: "",
            log: crate::client::LogSink::Stdio,
            shutdown: None,
            forward_control: None,
            events: None,
        };
        let end = tokio::time::timeout(
            Duration::from_secs(30),
            session_loop(
                &mut link,
                &mac,
                sid,
                v6::Channel::Noise(channel),
                &cfg,
                Default::default(),
                &mut None,
                &mut Vec::new(),
                &[],
            ),
        )
        .await
        .expect("session must detect a silent peer")
        .unwrap();
        (end, probes, start.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_recovers_when_the_first_two_replies_are_lost() {
        for reply_type in [frame::TYPE_KEEPALIVE, frame::TYPE_DATA] {
            let (end, probes, _) = keepalive_session(|n, sid, peer| {
                let kind = match n {
                    1 | 2 => return None,
                    3 => reply_type,
                    4 => frame::TYPE_KEEPALIVE,
                    _ => frame::TYPE_TEARDOWN,
                };
                Some(peer.seal(kind, sid, &[]).unwrap())
            })
            .await;
            assert!(matches!(end, SessionEnd::PeerClosed), "probes: {probes:?}");
            assert_eq!(probes, [5, 6, 7, 12, 17].map(Duration::from_secs));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_silent_peer_expires_without_a_final_probe() {
        let (end, probes, elapsed) = keepalive_session(|_, _, _| None).await;
        assert!(matches!(end, SessionEnd::LinkLost));
        assert_eq!(elapsed, Duration::from_secs(15));
        assert_eq!(probes, (5..15).map(Duration::from_secs).collect::<Vec<_>>());
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_retries_and_invalid_replies_do_not_extend_the_deadline() {
        let mut replay = None;
        let (end, probes, elapsed) = keepalive_session(|n, sid, peer| {
            match n {
                1 => replay = Some(peer.seal(frame::TYPE_KEEPALIVE, sid, &[]).unwrap()),
                2 => return Some(peer.seal(frame::TYPE_KEEPALIVE, sid ^ 1, &[]).unwrap()),
                3 => {
                    let mut corrupt = peer.seal(frame::TYPE_KEEPALIVE, sid, &[]).unwrap();
                    *corrupt.last_mut().unwrap() ^= 1;
                    return Some(corrupt);
                }
                _ => {}
            }
            replay.clone()
        })
        .await;
        assert!(matches!(end, SessionEnd::LinkLost));
        assert_eq!(elapsed - probes[0], Duration::from_secs(15));
        assert_eq!(probes[1] - probes[0], Duration::from_secs(5));
    }

    #[test]
    fn same_names_are_distinct_and_duplicate_paths_are_deduplicated() {
        let mut devices = BTreeMap::new();
        let reply =
            |id: u64, key: u8| [id.to_be_bytes().as_slice(), &[key; 32], b"router"].concat();
        record_device(&mut devices, 12, [1; 6], &reply(11, 1));
        assert!(devices.is_empty());
        record_device(&mut devices, 12, [1; 6], &reply(12, 1));
        record_device(&mut devices, 12, [2; 6], &reply(12, 1));
        record_device(&mut devices, 12, [3; 6], &reply(12, 2));
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[&v6::fingerprint(&[1; 32])].mac, [1; 6]);
        assert_eq!(devices[&v6::fingerprint(&[2; 32])].mac, [3; 6]);
    }

    #[tokio::test]
    async fn connect_recovers_from_corrupted_welcome_and_ignores_unrelated_frames() {
        let gate = v6::Discovery::new(None);
        let real_key = [7u8; 32];
        let real_mac = [0xaa; 6];
        let mut device = test_device(&real_key, [0x11; 6]);
        let mut server_transport = None;

        let mut link = ScriptedLink::new(|attempt, hello_raw, inbound| {
            let f = v6::decode(hello_raw).unwrap();
            if attempt == 0 {
                // Unrelated frames must not taint the handshake or trigger a retry.
                inbound.push_back(frame([0xee; 6], b"not a terrain frame".to_vec()));
                inbound.push_back(frame(
                    [0xee; 6],
                    v6::packet(
                        v6::WELCOME,
                        f.session_id.wrapping_add(1).max(1),
                        0,
                        &[0; 96],
                    ),
                ));
                inbound.push_back(frame(
                    [0xee; 6],
                    v6::packet(v6::WELCOME, f.session_id, 1, &[0; 96]),
                ));
                // Corrupted WELCOME carrying the active sid forces a clean retry.
                inbound.push_back(frame(
                    [0xde; 6],
                    v6::packet(v6::WELCOME, f.session_id, 0, &[0x55; 96]),
                ));
            } else {
                let (_, welcome, transport) = responder_welcome(&gate, hello_raw, &real_key);
                server_transport = Some(transport);
                inbound.push_back(frame(real_mac, welcome));
            }
        });

        let (sid, mut client_transport) = handshake_connect(
            &mut link,
            &gate,
            &mut device,
            Duration::from_millis(200),
            Duration::from_secs(2),
        )
        .await
        .expect("handshake should succeed after corrupted WELCOME");

        assert_eq!(link.sent_sids.len(), 2);
        assert_ne!(link.sent_sids[0], link.sent_sids[1]);
        assert_eq!(sid, link.sent_sids[1]);
        assert_eq!(device.mac, real_mac);

        let mut server_transport = server_transport.expect("authentic responder transport");
        let ping = client_transport
            .seal(frame::TYPE_DATA, sid, b"ping")
            .unwrap();
        assert_eq!(
            server_transport.open(&v6::decode(&ping).unwrap()).unwrap(),
            b"ping"
        );
        let pong = server_transport
            .seal(frame::TYPE_DATA, sid, b"pong")
            .unwrap();
        assert_eq!(
            client_transport.open(&v6::decode(&pong).unwrap()).unwrap(),
            b"pong"
        );
    }

    #[tokio::test]
    async fn connect_rejects_wrong_responder_key_and_completes_with_authentic_device() {
        let gate = v6::Discovery::new(None);
        let real_key = [9u8; 32];
        let wrong_key = [42u8; 32];
        let real_mac = [0xbb; 6];
        let impostor_mac = [0xde; 6];
        let mut device = test_device(&real_key, [0x22; 6]);
        let mut server_transport = None;

        let mut link = ScriptedLink::new(|attempt, hello_raw, inbound| {
            if attempt == 0 {
                // Valid Noise_NX WELCOME from a different static identity.
                let (_, impostor_welcome, _) = responder_welcome(&gate, hello_raw, &wrong_key);
                inbound.push_back(frame(impostor_mac, impostor_welcome));
            } else {
                let (_, real_welcome, transport) = responder_welcome(&gate, hello_raw, &real_key);
                server_transport = Some(transport);
                inbound.push_back(frame(real_mac, real_welcome));
            }
        });

        let (sid, mut client_transport) = handshake_connect(
            &mut link,
            &gate,
            &mut device,
            Duration::from_millis(200),
            Duration::from_secs(2),
        )
        .await
        .expect("handshake should ignore wrong responder identity and retry");

        assert_eq!(link.sent_sids.len(), 2);
        assert_ne!(link.sent_sids[0], link.sent_sids[1]);
        assert_eq!(sid, link.sent_sids[1]);
        assert_eq!(device.mac, real_mac);

        let mut server_transport = server_transport.expect("authentic responder transport");
        let msg = client_transport
            .seal(frame::TYPE_DATA, sid, b"authentic")
            .unwrap();
        assert_eq!(
            server_transport.open(&v6::decode(&msg).unwrap()).unwrap(),
            b"authentic"
        );
    }

    #[tokio::test]
    async fn connect_bounds_retries_under_spoofed_welcome_flood() {
        let gate = v6::Discovery::new(None);
        let real_key = [13u8; 32];
        let wrong_key = [99u8; 32];
        let mut device = test_device(&real_key, [0x33; 6]);

        let mut link = ScriptedLink::new(|_attempt, hello_raw, inbound| {
            let (_, impostor_welcome, _) = responder_welcome(&gate, hello_raw, &wrong_key);
            inbound.push_back(frame([0xde; 6], impostor_welcome));
        });

        let err = handshake_connect(
            &mut link,
            &gate,
            &mut device,
            Duration::from_millis(200),
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("continuous spoofed WELCOMEs must fail within bounded attempts");
        assert!(err.to_string().contains("Noise handshake"));
        assert_eq!(link.sent_sids.len(), MAX_REJECTED_WELCOMES);
    }
}
