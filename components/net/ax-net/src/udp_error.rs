//! ICMP port errors quote the original IP header and at least eight bytes.
//! Only the outer packet must be complete. A quote may end mid-datagram.
use super::*;

fn endpoints(frame: Frame<'_>) -> Option<(SocketAddr, SocketAddr)> {
    let b = frame.body;
    let code = match (frame.proto, frame.dst) {
        (1, IpAddr::V4(_)) => [3, 3],
        (58, IpAddr::V6(_)) => [1, 4],
        _ => return None,
    };
    if b.get(..2)? != code || frame.dst.is_multicast() || frame.dst == Ipv4Addr::BROADCAST {
        return None;
    }
    let quote = wire::parse_quote(b.get(8..)?).ok()?;
    if quote.src != frame.dst
        || quote.dst.is_multicast()
        || quote.dst == Ipv4Addr::BROADCAST
        || quote.proto != 17
        || !quote.initial_fragment()
    {
        return None;
    }
    let udp = etherparse::UdpHeaderSlice::from_slice(quote.body).ok()?;
    if udp.length() < 8 {
        return None;
    }
    Some((
        SocketAddr::new(quote.src, udp.source_port()),
        SocketAddr::new(quote.dst, udp.destination_port()),
    ))
}

/// Select the originating UDP socket's shard from a complete ICMP packet.
/// The receiving stack validates the checksum and connected tuple on ingress.
pub fn quoted_udp_port(packet: &[u8]) -> Option<u16> {
    let frame = wire::parse(packet).ok()?;
    if !frame.initial_fragment() {
        return None;
    }
    endpoints(frame).map(|(local, _)| local.port())
}

impl Stack {
    pub(super) fn udp_error(&mut self, frame: Frame<'_>) {
        let Some((local, peer)) = endpoints(frame) else {
            return;
        };
        let owner = self
            .ports
            .get(&(Kind::Udp, local.port()))
            .into_iter()
            .flatten()
            .filter_map(|&id| {
                let s = &self.sockets[&id];
                (s.peer == Some(peer) && s.matches(local, peer))
                    .then(|| (!s.local.unwrap().ip().is_unspecified(), id))
            })
            .max();
        if let Some((_, id)) = owner {
            self.fail(id, Error::Refused);
        }
    }

    pub(super) fn port_unreachable(&mut self, frame: Frame<'_>) -> R<()> {
        if frame.src.is_unspecified() || frame.src == Ipv4Addr::BROADCAST {
            return Ok(());
        }
        let (proto, kind, code, bound) = if frame.src.is_ipv4() {
            (1, 3, 3, 576)
        } else {
            (58, 1, 4, 1280)
        };
        let header = if proto == 1 { 20 } else { 40 };
        let count = frame
            .packet
            .len()
            .min(bound.min(self.config.mtu) - header - 8);
        if count < frame.packet.len() - frame.body.len() + 8 {
            return Ok(());
        }
        let mut body = vec![kind, code, 0, 0, 0, 0, 0, 0];
        body.extend(&frame.packet[..count]);
        let checksum = sum(frame.dst, frame.src, proto, &body);
        body[2..4].copy_from_slice(&checksum.to_be_bytes());
        self.emit(frame.dst, frame.src, proto, Options::default(), &body)
    }
}
