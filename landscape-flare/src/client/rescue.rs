use super::{ClientConfig, ClientEvent, LogLevel, SessionEnd, emit_event, session_loop};
use landscape_terrain_proto::{
    protocol::{frame, v6},
    transport::{Frame, Link, fmt_mac},
};
use std::{collections::BTreeMap, io, time::Duration};
use zeroize::Zeroizing;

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

trait HandshakeLink {
    fn send_frame(&mut self, dst: &[u8; 6], payload: &[u8]) -> Result<()>;
    async fn recv_frame(&mut self) -> Result<Frame>;
}

struct EthHandshakeLink<'a> {
    link: &'a mut Link,
    eth: u16,
}

impl HandshakeLink for EthHandshakeLink<'_> {
    fn send_frame(&mut self, dst: &[u8; 6], payload: &[u8]) -> Result<()> {
        self.link.send(dst, self.eth, payload)
    }

    async fn recv_frame(&mut self) -> Result<Frame> {
        self.link.recv(self.eth).await
    }
}

fn next_sid(prev: u32) -> u32 {
    loop {
        let sid = rand::random::<u32>().max(1);
        if sid != prev {
            return sid;
        }
    }
}

async fn handshake_connect<L: HandshakeLink>(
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
        let mut eth_link = EthHandshakeLink {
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

impl Connection {
    pub async fn run(
        mut self,
        mut cfg: ClientConfig<'_>,
        method: u8,
        password: Zeroizing<String>,
    ) -> Result<()> {
        if cfg.user.is_empty()
            || cfg.user.contains('\0')
            || password.is_empty()
            || password.contains('\0')
        {
            return Err("invalid credentials".into());
        }
        let mut credentials = Zeroizing::new(vec![method]);
        credentials.extend(cfg.user.as_bytes());
        credentials.push(0);
        credentials.extend(password.as_bytes());
        drop(password);
        if credentials.len() > v6::MAX_CREDENTIAL_BYTES {
            return Err("credentials too long".into());
        }
        let count = credentials.len().div_ceil(v6::AUTH_CHUNK) as u8;
        let mut requests = Vec::with_capacity(count.into());
        for (i, part) in credentials.chunks(v6::AUTH_CHUNK).enumerate() {
            let mut data = Zeroizing::new(vec![i as u8, count]);
            data.extend(part);
            let raw = self.channel.seal(frame::TYPE_AUTH_REQ, self.sid, &data)?;
            requests.push(raw);
        }
        drop(credentials);
        let ports = tokio::time::timeout(Duration::from_secs(12), async {
            let mut retry = tokio::time::interval(Duration::from_secs(2));
            loop {
                let reply = tokio::select! {
                    reply = self.link.recv(self.eth) => reply?,
                    _ = retry.tick() => {
                        for packet in &requests {
                            self.link.send(&self.device.mac, self.eth, packet)?;
                        }
                        continue;
                    }
                };
                let Ok(f) = v6::decode(&reply.payload) else {
                    continue;
                };
                if reply.src != self.device.mac
                    || f.session_id != self.sid
                    || !matches!(f.msg_type, frame::TYPE_AUTH_ACK | frame::TYPE_AUTH_NACK)
                {
                    continue;
                }
                let Some(data) = self.channel.open(&f) else {
                    continue;
                };
                if f.msg_type == frame::TYPE_AUTH_NACK {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "authentication failed",
                    )
                    .into());
                }
                if data.len() % 2 != 0 {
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
        .map_err(|_| "authentication timed out")??;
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
            &mut self.link,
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

    impl<F> HandshakeLink for ScriptedLink<F>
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
