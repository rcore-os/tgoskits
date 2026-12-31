//! ICMP errors quote the originating packet. Only the outer packet has to
//! be complete. Match the tuple and TCP sequence before changing a path.
use super::*;

/// Error associated with a specific transmission. Addresses use wire order
/// and family even when the socket presents a mapped address to the caller.
#[derive(Debug)]
pub struct ExtendedError {
    pub error: Error,
    pub origin: u8,
    pub kind: u8,
    pub code: u8,
    pub info: u32,
    pub offender: IpAddr,
    pub destination: SocketAddr,
    pub payload: Vec<u8>,
}

struct Quote {
    proto: u8,
    local: SocketAddr,
    peer: SocketAddr,
    sequence: u32,
    mtu: Option<usize>,
}

fn endpoints(frame: Frame<'_>) -> Option<Quote> {
    let b = frame.body.get(..8)?;
    let mtu = match (frame.proto, frame.dst, b[0], b[1]) {
        (1, IpAddr::V4(_), 3, 3) | (58, IpAddr::V6(_), 1, 4) => None,
        (1, IpAddr::V4(_), 3, 4) => Some(usize::from(word(&b[6..]))),
        (58, IpAddr::V6(_), 2, 0) => Some(u32::from_be_bytes(b[4..8].try_into().ok()?) as usize),
        _ => return None,
    };
    if frame.dst.is_multicast() || frame.dst == Ipv4Addr::BROADCAST {
        return None;
    }
    let quote = wire::parse_quote(&frame.body[8..]).ok()?;
    if quote.src != frame.dst
        || quote.dst.is_multicast()
        || quote.dst == Ipv4Addr::BROADCAST
        || !matches!(quote.proto, 6 | 17)
        || !quote.initial_fragment()
    {
        return None;
    }
    let transport = quote.body.get(..8)?;
    if quote.proto == 17 && word(&transport[4..]) < 8 {
        return None;
    }
    Some(Quote {
        proto: quote.proto,
        local: SocketAddr::new(quote.src, word(transport)),
        peer: SocketAddr::new(quote.dst, word(&transport[2..])),
        sequence: u32::from_be_bytes(transport[4..8].try_into().ok()?),
        mtu,
    })
}

/// Returns the original transport protocol, source and destination, in
/// sending order. Used only for steering. Ingress validates the ICMP checksum.
pub fn quoted_flow(packet: &[u8]) -> Option<(u8, SocketAddr, SocketAddr)> {
    let frame = wire::parse(packet).ok()?;
    if !frame.initial_fragment() {
        return None;
    }
    let q = endpoints(frame)?;
    Some((q.proto, q.local, q.peer))
}

impl Stack {
    /// Fetching SO_ERROR does not drain this queue. Reading the next error
    /// restores the following pending socket error, as required for poll.
    pub fn pop_error(&mut self, id: SocketId) -> R<ExtendedError> {
        let s = self.get_mut(id)?;
        let error = s.errors.pop_front().ok_or(Error::WouldBlock)?;
        s.bytes -= error.payload.len();
        s.error = s.errors.front().map(|next| next.error);
        Ok(error)
    }

    pub(super) fn transport_error(&mut self, frame: Frame<'_>) {
        let Some(q) = endpoints(frame) else { return };
        if q.proto == 6 {
            #[cfg(feature = "tcp")]
            if let Some(&id) = self.flows.get(&(q.local, q.peer))
                && self.outstanding(id, q.sequence)
            {
                if let Some(mtu) = q.mtu {
                    if self.learn_mtu(q.local.ip(), q.peer.ip(), mtu) {
                        self.resegment(id);
                    }
                } else if self.sockets[&id].tcp.state == State::SynSent {
                    self.fail(id, Error::Refused);
                }
            }
            #[cfg(not(feature = "tcp"))]
            let _ = q.sequence;
            return;
        }
        let owner = self
            .ports
            .get(&(Kind::Udp, q.local.port()))
            .into_iter()
            .flatten()
            .filter_map(|&id| {
                let s = &self.sockets[&id];
                let enabled = if q.local.is_ipv6() {
                    s.opts.recv_errors_v6
                } else {
                    s.opts.recv_errors
                };
                (s.matches(q.local, q.peer) && (enabled || s.peer.is_some())).then(|| {
                    (
                        (
                            s.peer.is_some(),
                            !s.local.unwrap().ip().is_unspecified(),
                            s.v6 == q.local.is_ipv6(),
                        ),
                        if s.opts.reuse_port {
                            self.affinity(id, q.local, q.peer)
                        } else {
                            id
                        },
                        id,
                        enabled,
                    )
                })
            })
            .max();
        let Some((_, _, id, enabled)) = owner else {
            return;
        };
        let error = if let Some(mtu) = q.mtu {
            let learned = self.learn_mtu(q.local.ip(), q.peer.ip(), mtu);
            if !enabled && (!learned || self.sockets[&id].opts.pmtudisc != 2) {
                return;
            }
            Error::MessageTooLong
        } else {
            Error::Refused
        };
        if enabled && let Ok(quote) = wire::parse_quote(&frame.body[8..]) {
            let payload = &quote.body[8..];
            let s = self.sockets.get_mut(&id).unwrap();
            if s.errors.len() < self.config.queue
                && payload.len() <= s.opts.recv_buf.saturating_sub(s.bytes)
            {
                s.bytes += payload.len();
                s.errors.push_back(ExtendedError {
                    error,
                    origin: if frame.proto == 1 { 2 } else { 3 },
                    kind: frame.body[0],
                    code: frame.body[1],
                    info: q.mtu.unwrap_or(0) as u32,
                    offender: frame.src,
                    destination: q.peer,
                    payload: payload.to_vec(),
                });
            }
        }
        self.fail(id, error);
    }

    /// Cached paths expire after ten minutes. A quote can only reduce a
    /// validated path, and the per-shard table is bounded by socket capacity.
    fn learn_mtu(&mut self, src: IpAddr, dst: IpAddr, mtu: usize) -> bool {
        let minimum = if dst.is_ipv6() { 1280 } else { 68 };
        if mtu == 0 || mtu.max(minimum) >= self.path_mtu(src, dst) {
            return false;
        }
        if self.paths.len() >= self.config.sockets && !self.paths.contains_key(&(src, dst)) {
            let Some((&key, _)) = self.paths.iter().min_by_key(|(_, (_, until))| *until) else {
                return false;
            };
            self.paths.remove(&key);
        }
        self.paths
            .insert((src, dst), (mtu.max(minimum), self.now + 600_000));
        true
    }

    /// Set the local interface limit independently of the physical links.
    /// A standalone stack starts with the configured link MTU for both.
    pub fn set_loopback_mtu(&mut self, mtu: usize) -> R<()> {
        if mtu > i32::MAX as usize {
            return Err(Error::Invalid);
        }
        let previous = core::mem::replace(&mut self.loopback_mtu, mtu);
        if mtu != previous {
            self.paths.retain(|(_, dst), _| !dst.is_loopback());
        }
        #[cfg(feature = "tcp")]
        if mtu < previous && mtu >= 68 {
            let local: Vec<_> = self
                .flows
                .iter()
                .filter_map(|((_, peer), &id)| peer.ip().is_loopback().then_some(id))
                .collect();
            for id in local {
                self.resegment(id);
            }
        }
        Ok(())
    }

    pub(super) fn link_mtu(&self, dst: IpAddr) -> usize {
        if dst.is_loopback() {
            self.loopback_mtu
        } else {
            self.config.mtu
        }
    }

    /// The device MTU can exceed the IP length field. IPv6 counts the payload
    /// after the fixed header, while IPv4 includes its header in the length.
    pub fn path_mtu(&self, src: IpAddr, dst: IpAddr) -> usize {
        let max_mtu = u16::MAX as usize + if dst.is_ipv6() { 40 } else { 0 };
        self.paths
            .get(&(src, dst))
            .filter(|(_, until)| *until > self.now)
            .map_or_else(|| self.link_mtu(dst), |&(mtu, _)| mtu)
            .min(max_mtu)
    }

    pub(super) fn port_unreachable(&mut self, frame: Frame<'_>) -> R<()> {
        if frame.src.is_ipv4() {
            self.emit_icmp_error(frame, 3, 3, 0)
        } else {
            self.emit_icmp_error(frame, 1, 4, 0)
        }
    }

    pub(super) fn unknown_protocol(&mut self, frame: Frame<'_>) -> R<()> {
        if frame.src.is_ipv4() {
            self.emit_icmp_error(frame, 3, 2, 0)
        } else {
            self.emit_icmp_error(frame, 4, 1, frame.protocol_offset as u32)
        }
    }

    fn emit_icmp_error(&mut self, frame: Frame<'_>, kind: u8, code: u8, info: u32) -> R<()> {
        if frame.src.is_unspecified()
            || frame.src.is_multicast()
            || frame.src == Ipv4Addr::BROADCAST
        {
            return Ok(());
        }
        let (proto, bound) = if frame.src.is_ipv4() {
            (1, 576)
        } else {
            (58, 1280)
        };
        let header = if proto == 1 { 20 } else { 40 };
        let count = frame.packet.len().min(
            bound
                .min(self.link_mtu(frame.src))
                .saturating_sub(header + 8),
        );
        let ip_header_len = frame.packet.len() - frame.body.len();
        if count < ip_header_len + frame.body.len().min(8) {
            return Ok(());
        }
        let mut body = Vec::with_capacity(8 + count);
        body.extend([kind, code, 0, 0]);
        body.extend(info.to_be_bytes());
        body.extend(&frame.packet[..count]);
        let checksum = sum(frame.dst, frame.src, proto, &body);
        body[2..4].copy_from_slice(&checksum.to_be_bytes());
        self.emit(frame.dst, frame.src, proto, Options::default(), &body)
    }
}
