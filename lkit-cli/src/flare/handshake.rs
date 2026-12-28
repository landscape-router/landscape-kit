use landscape_terrain_proto::protocol::{frame, v6};

pub(super) struct Pending {
    pub sid: u32,
    pub interface: i32,
    pub welcome: Vec<u8>,
    pub channel: v6::Transport,
}

impl Pending {
    pub fn new(sid: u32, interface: i32, hello: &[u8], identity: &[u8; 32]) -> Option<Self> {
        let mut noise = v6::handshake(sid, Some(identity)).ok()?;
        v6::read_handshake(&mut noise, hello).ok()?;
        let welcome = v6::packet(v6::WELCOME, sid, 0, &v6::write_handshake(&mut noise).ok()?);
        Some(Self {
            sid,
            interface,
            welcome,
            channel: v6::Transport::new(noise).ok()?,
        })
    }

    /// Only the holder of this handshake's transport keys can open the session.
    pub fn confirm(&mut self, request: &frame::Frame<'_>, ports: &[u16]) -> Option<Ready> {
        if request.msg_type != v6::OPEN
            || request.session_id != self.sid
            || !self.channel.open(request)?.is_empty()
        {
            return None;
        }
        let body: Vec<_> = ports.iter().flat_map(|p| p.to_be_bytes()).collect();
        Some(Ready {
            seq: request.seq,
            request: request.payload.to_vec(),
            encrypted: self.channel.seal(v6::READY, self.sid, &body).ok()?,
        })
    }
}

/// Recover a lost READY without allocating a second stack or resetting the session.
pub(super) struct Ready {
    seq: u32,
    request: Vec<u8>,
    pub encrypted: Vec<u8>,
}
impl Ready {
    pub fn matches(&self, frame: &frame::Frame<'_>) -> bool {
        frame.msg_type == v6::OPEN && self.seq == frame.seq && self.request == frame.payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_requires_encrypted_empty_open_and_returns_only_allowed_ports() {
        let mut noise = v6::handshake(42, None).unwrap();
        let hello = v6::write_handshake(&mut noise).unwrap();
        let mut pending = Pending::new(42, 3, &hello, &[4; 32]).unwrap();
        v6::read_handshake(&mut noise, v6::decode(&pending.welcome).unwrap().payload).unwrap();
        let mut client = v6::Transport::new(noise).unwrap();
        let ports = [22, 6443];
        for (kind, sid, data) in [
            (
                landscape_terrain_proto::protocol::TYPE_AUTH_REQ,
                42,
                &[][..],
            ),
            (v6::OPEN, 43, &[]),
            (v6::OPEN, 42, &[1]),
        ] {
            let raw = client.seal(kind, sid, data).unwrap();
            assert!(
                pending
                    .confirm(&v6::decode(&raw).unwrap(), &ports)
                    .is_none()
            );
        }
        let open = client.seal(v6::OPEN, 42, &[]).unwrap();
        let mut corrupt = open.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        let bad = v6::decode(&corrupt).unwrap();
        assert!(pending.confirm(&bad, &ports).is_none());
        let request = v6::decode(&open).unwrap();
        let reply = pending.confirm(&request, &ports).unwrap();
        assert!(reply.matches(&request));
        assert!(!reply.matches(&bad));
        assert!(pending.confirm(&request, &ports).is_none());
        let ready = v6::decode(&reply.encrypted).unwrap();
        assert_eq!((ready.msg_type, ready.session_id), (v6::READY, 42));
        assert_eq!(client.open(&ready).unwrap(), [0, 22, 0x19, 0x2b]);
    }
}
