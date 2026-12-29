//! Ethernet framing and bounded ARP/IPv6 neighbor discovery.
//! The router owns unsent IP packets. This adapter retains only neighbor
//! probes and small control replies across transmit backpressure.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    string::String,
    vec,
    vec::Vec,
};
use core::net::{Ipv4Addr, Ipv6Addr};

use ax_net_buffer::Checksum;
use rd_net::{TxChecksumOffload, TxNetworkProtocol, TxTransportProtocol};

use super::{
    ArpEntry, Device, ETH_ZLEN, EthernetFramePort, NetDeviceError, NetDeviceResult, TxSubmitOptions,
};
use crate::{IpAddress, Ipv4Cidr, config::InterfaceId, namespace::Taps};

const IPV4: u16 = 0x0800;
const IPV6: u16 = 0x86dd;
const ARP: u16 = 0x0806;
const NEIGHBOR_LIMIT: usize = 256;
const REPLY_LIMIT: usize = 32;
const PROBE_INTERVAL_MS: u64 = 1000;
type Mac = [u8; 6];

fn word(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn valid_mac(mac: Mac) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

pub(crate) fn link_local([a, b, c, d, e, f]: Mac) -> Ipv6Addr {
    Ipv6Addr::from([
        0xfe,
        0x80,
        0,
        0,
        0,
        0,
        0,
        0,
        a ^ 2,
        b,
        c,
        0xff,
        0xfe,
        d,
        e,
        f,
    ])
}

fn solicited_node(ip: Ipv6Addr) -> Ipv6Addr {
    let octets = ip.octets();
    Ipv6Addr::from([
        0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, octets[13], octets[14], octets[15],
    ])
}

fn multicast_mac(ip: Ipv6Addr) -> Mac {
    let b = ip.octets();
    [0x33, 0x33, b[12], b[13], b[14], b[15]]
}

fn transport_sum(addresses: &[u8], protocol: u8, body: &[u8]) -> u16 {
    let mut sum = Checksum::default();
    sum.update(addresses);
    sum.update(&(body.len() as u32).to_be_bytes());
    sum.update(&[0, 0, 0, protocol]);
    sum.update(body);
    sum.finish()
}

fn arp_message(op: u16, src: Mac, ip: Ipv4Addr, dst: Mac, target: Ipv4Addr) -> [u8; 28] {
    let mut b = [0; 28];
    b[..6].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
    b[6..8].copy_from_slice(&op.to_be_bytes());
    b[8..14].copy_from_slice(&src);
    b[14..18].copy_from_slice(&ip.octets());
    b[18..24].copy_from_slice(&dst);
    b[24..].copy_from_slice(&target.octets());
    b
}

fn nd_message(mac: Mac, dst: Ipv6Addr, target: Ipv6Addr, reply: bool) -> [u8; 72] {
    let mut b = [0; 72];
    b[..8].copy_from_slice(&[0x60, 0, 0, 0, 0, 32, 58, 255]);
    b[8..24].copy_from_slice(&if reply { target } else { link_local(mac) }.octets());
    b[24..40].copy_from_slice(&dst.octets());
    b[40] = if reply { 136 } else { 135 };
    if reply {
        b[44] = if dst.is_multicast() { 0x20 } else { 0x60 };
    }
    b[48..64].copy_from_slice(&target.octets());
    b[64] = if reply { 2 } else { 1 };
    b[65] = 1;
    b[66..].copy_from_slice(&mac);
    let sum = transport_sum(&b[8..40], 58, &b[40..]);
    b[42..44].copy_from_slice(&sum.to_be_bytes());
    b
}

struct Neighbor {
    mac: Mac,
    expires: u64,
    tags: Vec<u8>,
}

/// Protocol endpoint for a physical or virtual Ethernet interface.
pub struct EthernetDevice {
    interface_id: InterfaceId,
    name: String,
    inner: Box<dyn EthernetFramePort>,
    ip: Option<Ipv4Cidr>,
    slaac: ax_net::Slaac,
    ipv6: super::Ipv6Config,
    neighbors: BTreeMap<IpAddress, Neighbor>,
    probe: Option<(IpAddress, u64, u8)>,
    replies: VecDeque<Vec<u8>>,
    taps: Taps,
    rx_drops: u64,
    tx_drops: u64,
}

impl EthernetDevice {
    /// Wraps one Ethernet frame port in an IP link endpoint.
    pub fn new(
        interface_id: InterfaceId,
        name: String,
        inner: Box<dyn EthernetFramePort>,
        ip: Option<Ipv4Cidr>,
    ) -> Self {
        Self {
            interface_id,
            name,
            slaac: ax_net::Slaac::new(inner.mac_address()),
            ipv6: super::Ipv6Config::default(),
            inner,
            ip,
            neighbors: BTreeMap::new(),
            probe: None,
            replies: VecDeque::new(),
            taps: Taps::default(),
            rx_drops: 0,
            tx_drops: 0,
        }
    }

    fn update_ipv6(&mut self, now: u64) {
        if let Some(packet) = self.slaac.poll(now)
            && packet.len() >= 40
        {
            let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).unwrap());
            self.reply(self.control_frame(multicast_mac(dst), &[], IPV6, &packet));
        }
        self.ipv6.link_local = self
            .slaac
            .link_local_ready()
            .then(|| self.slaac.link_local());
        self.ipv6.router = self.slaac.router();
        self.ipv6.addresses.clear();
        self.ipv6.addresses.extend(self.slaac.addresses());
    }

    fn learn(&mut self, ip: IpAddress, mac: Mac, tags: &[u8], now: u64) {
        if !valid_mac(mac) || ip.is_unspecified() || ip.is_multicast() {
            return;
        }
        if self.neighbors.len() >= NEIGHBOR_LIMIT
            && !self.neighbors.contains_key(&ip)
            && let Some(old) = self
                .neighbors
                .iter()
                .min_by_key(|(_, n)| n.expires)
                .map(|(&ip, _)| ip)
        {
            self.neighbors.remove(&old);
        }
        self.neighbors.insert(
            ip,
            Neighbor {
                mac,
                expires: now.saturating_add(60_000),
                tags: tags.to_vec(),
            },
        );
        if self.probe.is_some_and(|(target, ..)| target == ip) {
            self.probe = None;
        }
    }

    fn control_frame(&self, dst: Mac, tags: &[u8], kind: u16, payload: &[u8]) -> Vec<u8> {
        let header = 14 + tags.len();
        let mut frame = vec![0; (header + payload.len()).max(ETH_ZLEN)];
        frame[..6].copy_from_slice(&dst);
        frame[6..12].copy_from_slice(&self.inner.mac_address());
        frame[12..header - 2].copy_from_slice(tags);
        frame[header - 2..header].copy_from_slice(&kind.to_be_bytes());
        frame[header..header + payload.len()].copy_from_slice(payload);
        frame
    }

    fn reply(&mut self, frame: Vec<u8>) {
        if self.replies.len() >= REPLY_LIMIT {
            self.tx_drops += 1;
            return;
        }
        self.replies.push_back(frame);
        self.flush_replies();
    }

    fn flush_replies(&mut self) {
        while let Some(frame) = self.replies.pop_front() {
            match self.send_frame(&frame) {
                Err(NetDeviceError::Again) => {
                    self.replies.push_front(frame);
                    break;
                }
                Err(_) => self.tx_drops += 1,
                Ok(_) => {}
            }
        }
    }

    fn resolve(&mut self, hop: IpAddress, now: u64) -> NetDeviceResult<Mac> {
        match hop {
            IpAddress::V4(ip)
                if ip.is_broadcast() || self.ip.and_then(Ipv4Cidr::broadcast) == Some(ip) =>
            {
                return Ok([255; 6]);
            }
            IpAddress::V4(ip) if ip.is_multicast() => {
                let b = ip.octets();
                return Ok([1, 0, 0x5e, b[1] & 127, b[2], b[3]]);
            }
            IpAddress::V6(ip) if ip.is_multicast() => return Ok(multicast_mac(ip)),
            _ => {}
        }
        if let Some(n) = self.neighbors.get(&hop)
            && n.expires > now
        {
            return Ok(n.mac);
        }
        let mut tries = 0;
        if let Some((target, deadline, count)) = self.probe
            && target == hop
        {
            if now < deadline {
                return Err(NetDeviceError::Again);
            }
            if count >= 3 {
                self.probe = None;
                return Err(NetDeviceError::Dropped);
            }
            tries = count;
        }
        let mac = self.inner.mac_address();
        let request = match hop {
            IpAddress::V4(ip) => {
                let local = self.ip.ok_or(NetDeviceError::InvalidParam)?.address();
                self.control_frame([255; 6], &[], ARP, &arp_message(1, mac, local, [0; 6], ip))
            }
            IpAddress::V6(ip) => {
                let dst = solicited_node(ip);
                self.control_frame(
                    multicast_mac(dst),
                    &[],
                    IPV6,
                    &nd_message(mac, dst, ip, false),
                )
            }
        };
        self.probe = None;
        self.send_frame(&request)?;
        self.probe = Some((hop, now.saturating_add(PROBE_INTERVAL_MS), tries + 1));
        Err(NetDeviceError::Again)
    }

    fn arp(&mut self, src: Mac, tags: &[u8], p: &[u8], now: u64) {
        let Some(local) = self.ip else { return };
        if p.len() < 28
            || p[..6] != [0, 1, 8, 0, 6, 4]
            || p[8..14] != src
            || !valid_mac(src)
            || p[24..28] != local.address().octets()
        {
            return;
        }
        let op = word(&p[6..]);
        let mac = self.inner.mac_address();
        if op != 1 && !(op == 2 && p[18..24] == mac) {
            return;
        }
        let sender = Ipv4Addr::new(p[14], p[15], p[16], p[17]);
        if sender == local.address() || sender.is_broadcast() || sender.is_multicast() {
            return;
        }
        self.learn(sender.into(), src, tags, now);
        if op == 1 {
            self.reply(self.control_frame(
                src,
                tags,
                ARP,
                &arp_message(2, mac, local.address(), src, sender),
            ));
        }
    }

    fn nd(&mut self, src: Mac, tags: &[u8], p: &[u8], now: u64) {
        if p.len() < 64
            || p[7] != 255
            || p[41] != 0
            || !valid_mac(src)
            || transport_sum(&p[8..40], 58, &p[40..]) != 0
        {
            return;
        }
        let address = |start| Ipv6Addr::from(<[u8; 16]>::try_from(&p[start..start + 16]).unwrap());
        let sender = address(8);
        let dest = address(24);
        let target = address(48);
        let mac = self.inner.mac_address();
        let local = self.slaac.link_local();
        if sender.is_multicast() || target.is_multicast() || target.is_unspecified() {
            return;
        }
        let solicitation = p[40] == 135;
        let mut opts = &p[64..];
        let mut ll = false;
        while !opts.is_empty() {
            if opts.len() < 2 || opts[1] == 0 || opts.len() < usize::from(opts[1]) * 8 {
                return;
            }
            if opts[0] == if solicitation { 1 } else { 2 } {
                if ll || opts[1] != 1 || opts[2..8] != src {
                    return;
                }
                ll = true;
            }
            opts = &opts[usize::from(opts[1]) * 8..];
        }
        if solicitation {
            if !((target == local && self.slaac.link_local_ready())
                || self.slaac.addresses().any(|ip| ip == target))
                || (dest != target && dest != solicited_node(target))
            {
                return;
            }
            let (dst, hw) = if sender.is_unspecified() {
                if ll || dest != solicited_node(target) {
                    return;
                }
                let all = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
                (all, multicast_mac(all))
            } else {
                if ll {
                    self.learn(sender.into(), src, tags, now);
                }
                (sender, src)
            };
            self.reply(self.control_frame(hw, tags, IPV6, &nd_message(mac, dst, target, true)));
        } else if ll
            && !sender.is_unspecified()
            && dest == local
            && self
                .probe
                .is_some_and(|(ip, ..)| ip == IpAddress::V6(target))
        {
            self.learn(target.into(), src, tags, now);
        }
    }

    fn ingress(
        &mut self,
        frame: &[u8],
        checksum: rd_net::RxChecksum,
        now: u64,
        deliver: &mut dyn FnMut(&[u8]),
    ) {
        self.taps.deliver(self.interface_id, frame);
        if let Some(uplink) =
            crate::uplink::runtime().filter(|u| u.matches_interface(self.interface_id))
        {
            uplink.deliver_ingress(frame);
        }
        let Ok(parsed) = ax_net::ethernet::Frame::parse(frame) else {
            self.rx_drops += 1;
            return;
        };
        if parsed.destination[0] & 1 == 0 && parsed.destination != self.inner.mac_address() {
            return;
        }
        // Taps and the uplink see the original wire image. Reject an
        // explicit transport failure locally. Unknown and positive reports
        // both retain normal software IP and transport verification.
        if checksum == rd_net::RxChecksum::Failed && matches!(parsed.protocol, IPV4 | IPV6) {
            self.rx_drops += 1;
            return;
        }
        let src = parsed.source;
        let p = parsed.payload;
        // Preserve the validated tag bytes, including PCP and DEI, in replies.
        let tags = &frame[12..frame.len() - p.len() - 2];
        match parsed.protocol {
            ARP => self.arp(src, tags, p, now),
            IPV4 if p.len() >= 20 && p[0] >> 4 == 4 => {
                let n = usize::from(word(&p[2..]));
                if n >= 20 && n <= p.len() {
                    deliver(&p[..n]);
                } else {
                    self.rx_drops += 1;
                }
            }
            IPV6 if p.len() >= 40 && p[0] >> 4 == 6 => {
                let n = 40 + usize::from(word(&p[4..]));
                if n > p.len() {
                    self.rx_drops += 1;
                    return;
                }
                if p[6] == 58 && n > 40 && matches!(p[40], 134..=136) {
                    if src == self.inner.mac_address() {
                        return;
                    }
                    let _ = self.slaac.ingress(now, &p[..n]);
                    if p[40] != 134 {
                        self.nd(src, tags, &p[..n], now);
                    }
                    self.update_ipv6(now);
                } else {
                    deliver(&p[..n]);
                }
            }
            _ => self.rx_drops += 1,
        }
    }
}

fn flow_hash(p: &[u8]) -> Option<u32> {
    let (addresses, protocol, start, fragmented) = match p.first()? >> 4 {
        4 if p.len() >= 20 => (
            &p[12..20],
            p[9],
            usize::from(p[0] & 15) * 4,
            word(&p[6..]) & 0x3fff != 0,
        ),
        6 if p.len() >= 40 => (&p[8..40], p[6], 40, p[6] == 44),
        _ => return None,
    };
    let ports = if !fragmented && matches!(protocol, 6 | 17) {
        p.get(start..start + 4)?
    } else {
        &[]
    };
    Some(
        addresses
            .iter()
            .chain(ports)
            .fold(u32::from(protocol), |hash, &b| {
                hash.rotate_left(5)
                    .wrapping_add(u32::from(b))
                    .wrapping_mul(0x9e3779b1)
            }),
    )
}

// Preserve arbitrary raw packets, including deliberate checksum values.
// Only a complete datagram with a verified checksum can be rewritten.
fn checked_transport(p: &[u8], header: usize) -> Option<(TxChecksumOffload, usize)> {
    let (network, addresses, protocol, offset) = match p.first()? >> 4 {
        4 if p.len() >= 20
            && p[0] == 0x45
            && usize::from(word(&p[2..])) == p.len()
            && word(&p[6..]) & 0x3fff == 0 =>
        {
            let mut sum = Checksum::default();
            sum.update(&p[..20]);
            if sum.finish() != 0 {
                return None;
            }
            (TxNetworkProtocol::Ipv4, &p[12..20], p[9], 20)
        }
        6 if p.len() >= 40 && usize::from(word(&p[4..])) + 40 == p.len() => {
            (TxNetworkProtocol::Ipv6, &p[8..40], p[6], 40)
        }
        _ => return None,
    };
    let body = &p[offset..];
    let (transport, field) = match protocol {
        6 if body.len() >= 20
            && body[12] >> 4 >= 5
            && usize::from(body[12] >> 4) * 4 <= body.len() =>
        {
            (TxTransportProtocol::Tcp, 16)
        }
        17 if body.len() >= 8
            && usize::from(word(&body[4..])) == body.len()
            && word(&body[6..]) != 0 =>
        {
            (TxTransportProtocol::Udp, 6)
        }
        _ => return None,
    };
    if transport_sum(addresses, protocol, body) != 0 {
        return None;
    }
    Some((
        TxChecksumOffload {
            network,
            transport,
            transport_offset: (header + offset) as u16,
        },
        offset + field,
    ))
}

// Coalesce only contiguous segments whose IP identification, TCP sequence,
// flags, options and advertised receive window can be reproduced exactly.
fn tcp_batch(packets: &[&[u8]], header: usize) -> (usize, usize, usize) {
    let first = packets[0];
    let tcp_end = 20 + usize::from(first[32] >> 4) * 4;
    let mss = first.len() - tcp_end;
    if !(64..=2047).contains(&mss) || first[33] != 0x10 {
        return (1, first.len(), 0);
    }
    let seq = u32::from_be_bytes(first[24..28].try_into().unwrap());
    let mut len = first.len();
    let mut count = 1;
    for &next in &packets[1..] {
        if next.len() <= tcp_end
            || next.len() > first.len()
            || header + len + next.len() - tcp_end > 8192
            || next[..2] != first[..2]
            || next[6..10] != first[6..10]
            || next[12..24] != first[12..24]
            || next[28..33] != first[28..33]
            || !matches!(next[33], 0x10 | 0x18)
            || next[34..36] != first[34..36]
            || next[38..tcp_end] != first[38..tcp_end]
            || word(&next[4..]) != word(&first[4..]).wrapping_add(count as u16)
            || next[24..28] != seq.wrapping_add((len - tcp_end) as u32).to_be_bytes()
            || checked_transport(next, header).is_none()
        {
            break;
        }
        len += next.len() - tcp_end;
        count += 1;
        if next.len() < first.len() || next[33] != 0x10 {
            break;
        }
    }
    (count, len, tcp_end)
}

impl Device for EthernetDevice {
    fn name(&self) -> &str {
        &self.name
    }
    fn set_taps(&mut self, taps: Taps) {
        self.taps = taps;
    }

    fn receive(&mut self, now: u64, deliver: &mut dyn FnMut(&[u8])) -> usize {
        self.flush_replies();
        if self
            .slaac
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.update_ipv6(now);
        }
        if let Some(uplink) =
            crate::uplink::runtime().filter(|u| u.matches_interface(self.interface_id))
        {
            uplink.drain_egress(crate::uplink::EGRESS_DRAIN_BUDGET, &mut |frame| match self
                .send_frame(frame)
            {
                Err(NetDeviceError::Again) => false,
                Err(_) => {
                    self.tx_drops += 1;
                    true
                }
                Ok(_) => true,
            });
        }
        match self.inner.receive_owned() {
            Ok(Some(frame)) => frame.read_with(|p| {
                self.ingress(p, frame.metadata().checksum, now, deliver);
                p.len()
            }),
            Ok(None) => match self.inner.receive() {
                Ok(frame) => {
                    self.ingress(frame.packet(), rd_net::RxChecksum::Unknown, now, deliver);
                    frame.packet_len()
                }
                Err(NetDeviceError::Again) => 0,
                Err(_) => {
                    self.rx_drops += 1;
                    0
                }
            },
            Err(NetDeviceError::Again) => 0,
            Err(_) => {
                self.rx_drops += 1;
                0
            }
        }
    }

    fn send_frame(&mut self, frame: &[u8]) -> NetDeviceResult<usize> {
        if frame.len() < 14 || frame.len() > super::ETHERNET_FRAME_CAPACITY {
            return Err(NetDeviceError::InvalidParam);
        }
        let len = frame.len().max(ETH_ZLEN);
        self.inner
            .transmit_frame_with_options(len, TxSubmitOptions::default(), &mut |target| {
                target[..frame.len()].copy_from_slice(frame);
                target[frame.len()..].fill(0);
            })?;
        Ok(len)
    }

    fn send(&mut self, hop: IpAddress, packet: &[u8], now: u64) -> NetDeviceResult<usize> {
        self.send_batch(hop, &[packet], now).map(|(_, bytes)| bytes)
    }

    fn send_batch(
        &mut self,
        hop: IpAddress,
        packets: &[&[u8]],
        now: u64,
    ) -> NetDeviceResult<(usize, usize)> {
        let &first = packets.first().ok_or(NetDeviceError::InvalidParam)?;
        let kind = match first.first().map(|v| v >> 4) {
            Some(4) => IPV4,
            Some(6) => IPV6,
            _ => return Err(NetDeviceError::InvalidParam),
        };
        self.flush_replies();
        if !self.replies.is_empty() {
            return Err(NetDeviceError::Again);
        }
        let dst = self.resolve(hop, now)?;
        let src = self.inner.mac_address();
        let tags = self
            .neighbors
            .get(&hop)
            .map_or(&[][..], |n| n.tags.as_slice());
        let header = 14 + tags.len();
        if header + first.len() > super::ETHERNET_FRAME_CAPACITY {
            return Err(NetDeviceError::InvalidParam);
        }
        let caps = self.inner.checksum_capabilities();
        let checked = if caps == rd_net::TxChecksumCapabilities::NONE
            || header + first.len() < ETH_ZLEN
        {
            None
        } else {
            checked_transport(first, header).filter(|(c, _)| caps.supports(c.network, c.transport))
        };
        let mut options = TxSubmitOptions::deferred(checked.map(|(c, _)| c));
        options.flow_hash = flow_hash(first);
        let (count, len, skip) = if let Some((c, _)) = checked
            && c.transport == TxTransportProtocol::Tcp
            && caps.supports_tso(c.network)
            && packets.len() > 1
        {
            tcp_batch(packets, header)
        } else {
            (1, first.len(), 0)
        };
        if count > 1 {
            options.tso_mss = Some((first.len() - skip) as u16);
        }
        self.inner.transmit_frame_with_options(
            (header + len).max(ETH_ZLEN),
            options,
            &mut |target| {
                target[..6].copy_from_slice(&dst);
                target[6..12].copy_from_slice(&src);
                target[12..header - 2].copy_from_slice(tags);
                target[header - 2..header].copy_from_slice(&kind.to_be_bytes());
                let p = &mut target[header..];
                p[..first.len()].copy_from_slice(first);
                p[len..].fill(0);
                if let Some((c, field)) = checked {
                    p[field..field + 2].fill(0);
                    if c.network == TxNetworkProtocol::Ipv4 {
                        p[10..12].fill(0);
                    }
                }
                if count > 1 {
                    let mut cursor = first.len();
                    for segment in &packets[1..count] {
                        let end = cursor + segment.len() - skip;
                        p[cursor..end].copy_from_slice(&segment[skip..]);
                        cursor = end;
                    }
                    p[2..4].copy_from_slice(&(len as u16).to_be_bytes());
                    p[33] = packets[count - 1][33];
                }
            },
        )?;
        Ok((
            count,
            packets[..count]
                .iter()
                .map(|p| (header + p.len()).max(ETH_ZLEN))
                .sum(),
        ))
    }

    fn ipv6_config(&self) -> Option<&super::Ipv6Config> {
        Some(&self.ipv6)
    }

    fn deadline(&self) -> Option<u64> {
        self.probe
            .map(|(_, deadline, _)| deadline)
            .into_iter()
            .chain(self.slaac.next_deadline())
            .min()
    }

    fn set_ipv4_addr(&mut self, addr: Option<Ipv4Cidr>) {
        if self.ip != addr {
            self.ip = addr;
            self.probe = None;
            self.neighbors.retain(|ip, _| ip.is_ipv6());
            self.replies.clear();
        }
    }

    fn arp_entries(&self, now: u64) -> Vec<ArpEntry> {
        self.neighbors
            .iter()
            .filter_map(|(ip, n)| {
                let IpAddress::V4(ip) = ip else { return None };
                (n.expires > now).then(|| ArpEntry {
                    ip_addr: ip.octets(),
                    hw_type: 1,
                    flags: 2,
                    hw_addr: n.mac,
                    device: self.name.clone(),
                })
            })
            .collect()
    }

    fn drops(&mut self) -> (u64, u64) {
        (
            core::mem::take(&mut self.rx_drops) + self.inner.drain_rx_drops(),
            core::mem::take(&mut self.tx_drops),
        )
    }
}
