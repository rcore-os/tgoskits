//! Ethernet framing and bounded ARP/IPv6 neighbor discovery.
//! The router owns unsent IP packets. This adapter retains only neighbor
//! probes and small control replies across transmit backpressure.

use alloc::{collections::VecDeque, string::String, vec, vec::Vec};
use core::net::IpAddr;

use ax_net::neighbor::{Cache, Resolution};
use ax_net_buffer::Checksum;
use rd_net::{TxChecksumOffload, TxNetworkProtocol, TxSubmitOptions, TxTransportProtocol};

use super::{ArpEntry, Device, ETH_ZLEN, NetDeviceError, NetDeviceResult, tun::TunDevice};
use crate::{Ipv4Cidr, config::InterfaceId, namespace::Taps, queue_runtime::QueueFramePort};

const IPV4: u16 = 0x0800;
const IPV6: u16 = 0x86dd;
const ARP: u16 = 0x0806;
const NEIGHBOR_LIMIT: usize = 256;
const REPLY_LIMIT: usize = 32;

fn word(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn transport_sum(addresses: &[u8], protocol: u8, body: &[u8]) -> u16 {
    let mut sum = Checksum::pseudo_header(addresses, protocol, body.len() as u32);
    sum.update(body);
    sum.finish()
}

/// Ownership of the wire stays with the link. DMA and TAP each provide
/// their own storage without an intermediate fixed-size frame.
pub(crate) enum EthernetPort {
    Nic(QueueFramePort),
    Tap(TunDevice),
}

impl EthernetPort {
    fn transmit(
        &mut self,
        len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        match self {
            Self::Nic(port) => port.transmit(len, options, fill),
            Self::Tap(tap) => {
                let mut bytes = vec![0; len].into_boxed_slice();
                fill(&mut bytes);
                tap.push_tx(bytes)
                    .then_some(())
                    .ok_or(NetDeviceError::Dropped)
            }
        }
    }

    fn receive(
        &mut self,
        consume: impl FnOnce(&[u8], rd_net::RxChecksum),
    ) -> NetDeviceResult<usize> {
        match self {
            Self::Nic(port) => port.receive(consume),
            Self::Tap(tap) => {
                let bytes = tap.pop_rx().ok_or(NetDeviceError::Again)?;
                consume(&bytes, rd_net::RxChecksum::Unknown);
                Ok(bytes.len())
            }
        }
    }
}

pub(crate) struct EthernetDevice {
    name: String,
    port: EthernetPort,
    link: Link,
}

impl EthernetDevice {
    pub(crate) fn new(
        interface_id: InterfaceId,
        name: String,
        mac: [u8; 6],
        port: EthernetPort,
        ip: Option<Ipv4Cidr>,
        routes: crate::router::SharedRouteTable,
    ) -> Self {
        Self {
            name,
            port,
            link: Link {
                interface_id,
                routes,
                neighbors: Cache::new(mac, ip, NEIGHBOR_LIMIT),
                ipv6: super::Ipv6Config::default(),
                replies: VecDeque::new(),
                rx_drops: 0,
                tx_drops: 0,
            },
        }
    }

    fn flush_replies(&mut self) {
        while let Some(frame) = self.link.replies.pop_front() {
            match self.send_frame(&frame) {
                Err(NetDeviceError::Again) => {
                    self.link.replies.push_front(frame);
                    break;
                }
                Err(_) => self.link.tx_drops += 1,
                Ok(_) => {}
            }
        }
    }

    fn transmit(port: &mut EthernetPort, frame: &[u8]) -> NetDeviceResult<usize> {
        if frame.len() < 14 || frame.len() > super::ETHERNET_FRAME_CAPACITY {
            return Err(NetDeviceError::InvalidParam);
        }
        let len = frame.len().max(ETH_ZLEN);
        port.transmit(len, TxSubmitOptions::default(), &mut |target| {
            target[..frame.len()].copy_from_slice(frame);
            target[frame.len()..].fill(0);
        })?;
        Ok(len)
    }
}

// Ingress can queue control replies while a DMA token is borrowed. The
// device submits those replies only after returning the receive token.
struct Link {
    interface_id: InterfaceId,
    routes: crate::router::SharedRouteTable,
    ipv6: super::Ipv6Config,
    neighbors: Cache,
    replies: VecDeque<Vec<u8>>,
    rx_drops: u64,
    tx_drops: u64,
}

impl Link {
    fn update_ipv6(&mut self, now: u64) {
        if let Some(frame) = self.neighbors.poll_ipv6(now) {
            self.reply(frame)
        }
        let slaac = self.neighbors.slaac();
        self.ipv6.link_local = slaac.link_local_ready().then(|| slaac.link_local());
        self.ipv6.router = slaac.router();
        self.ipv6.addresses.clear();
        self.ipv6.addresses.extend(slaac.addresses());
    }

    fn reply(&mut self, frame: Vec<u8>) {
        if self.replies.len() >= REPLY_LIMIT {
            self.tx_drops += 1;
            return;
        }
        self.replies.push_back(frame);
    }

    fn ingress(
        &mut self,
        frame: &[u8],
        checksum: rd_net::RxChecksum,
        now: u64,
        taps: &mut Taps,
        deliver: &mut dyn FnMut(&[u8]),
    ) {
        taps.deliver(self.interface_id, frame);
        if let Some(uplink) =
            crate::uplink::runtime().filter(|u| u.matches_interface(self.interface_id))
        {
            uplink.deliver_ingress(frame);
        }
        let Ok(parsed) = ax_net::ethernet::Frame::parse(frame) else {
            self.rx_drops += 1;
            return;
        };
        if parsed.destination[0] & 1 == 0 && parsed.destination != self.neighbors.mac() {
            return;
        }
        // Taps and the uplink see the original wire image. Reject an
        // explicit transport failure locally. Unknown and positive reports
        // both retain normal software IP and transport verification.
        if checksum == rd_net::RxChecksum::Failed && matches!(parsed.protocol, IPV4 | IPV6) {
            self.rx_drops += 1;
            return;
        }
        let p = parsed.payload;
        match parsed.protocol {
            ARP => {
                if let Some(frame) = self.neighbors.ingress(&parsed, now) {
                    self.reply(frame)
                }
            }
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
                    if let Some(frame) = self.neighbors.ingress_with_dad(
                        &parsed,
                        now,
                        |address| self.routes.read().owns_ipv6_on(self.interface_id, address),
                        |target| {
                            self.routes
                                .write()
                                .finish_dad(self.interface_id, target, true);
                        },
                    ) {
                        self.reply(frame)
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

impl Device for EthernetDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn receive(&mut self, now: u64, taps: &mut Taps, deliver: &mut dyn FnMut(&[u8])) -> usize {
        self.flush_replies();
        if self
            .link
            .neighbors
            .slaac()
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.link.update_ipv6(now);
            self.flush_replies();
        }
        if let Some(uplink) =
            crate::uplink::runtime().filter(|u| u.matches_interface(self.link.interface_id))
        {
            uplink.drain_egress(crate::uplink::EGRESS_DRAIN_BUDGET, &mut |frame| match self
                .send_frame(frame)
            {
                Err(NetDeviceError::Again) => false,
                Err(_) => {
                    self.link.tx_drops += 1;
                    true
                }
                Ok(_) => true,
            });
        }
        let result = self.port.receive(|bytes, checksum| {
            self.link.ingress(bytes, checksum, now, taps, deliver);
        });
        if !self.link.replies.is_empty() {
            self.flush_replies();
        }
        match result {
            Ok(len) => len,
            Err(NetDeviceError::Again) => 0,
            Err(_) => {
                self.link.rx_drops += 1;
                0
            }
        }
    }

    fn send_frame(&mut self, frame: &[u8]) -> NetDeviceResult<usize> {
        Self::transmit(&mut self.port, frame)
    }

    fn send(&mut self, hop: IpAddr, packet: &[u8], now: u64) -> NetDeviceResult<usize> {
        self.send_batch(hop, &[packet], now).map(|(_, bytes)| bytes)
    }

    fn send_batch(
        &mut self,
        hop: IpAddr,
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
        if !self.link.replies.is_empty() {
            return Err(NetDeviceError::Again);
        }
        let link = match self.link.neighbors.resolve(hop, now, |frame| {
            Self::transmit(&mut self.port, frame).map(|_| ())
        })? {
            Resolution::Ready(link) => link,
            Resolution::Pending => return Err(NetDeviceError::Again),
            Resolution::Unreachable => return Err(NetDeviceError::Dropped),
            Resolution::Unconfigured => return Err(NetDeviceError::InvalidParam),
        };
        let dst = link.mac;
        let src = self.link.neighbors.mac();
        let tags = link.tags();
        let header = 14 + tags.len();
        if header + first.len() > super::ETHERNET_FRAME_CAPACITY {
            return Err(NetDeviceError::InvalidParam);
        }
        let caps = match &self.port {
            EthernetPort::Nic(port) => port.checksum_capabilities,
            EthernetPort::Tap(_) => rd_net::TxChecksumCapabilities::NONE,
        };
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
            ax_net_buffer::tcp::batch(packets, 8192 - header)
                .filter(|b| (64..=2047).contains(&(first.len() - b.header)))
                .map_or((1, first.len(), 0), |b| (b.count, b.bytes, b.header))
        } else {
            (1, first.len(), 0)
        };
        if count > 1 {
            options.tso_mss = Some((first.len() - skip) as u16);
        }
        let result = self
            .port
            .transmit((header + len).max(ETH_ZLEN), options, &mut |target| {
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
                    let flags = if kind == IPV4 {
                        p[2..4].copy_from_slice(&(len as u16).to_be_bytes());
                        33
                    } else {
                        p[4..6].copy_from_slice(&((len - 40) as u16).to_be_bytes());
                        53
                    };
                    p[flags] = packets[count - 1][flags];
                }
            });
        // Original MSS-sized segments remain owned by the router until
        // publication succeeds. Retry one on the ordinary path when the
        // larger DMA token is unavailable, without replaying an accepted TX.
        if count > 1
            && matches!(
                result,
                Err(NetDeviceError::InvalidParam | NetDeviceError::Again)
            )
        {
            return self.send_batch(hop, &packets[..1], now);
        }
        result?;
        Ok((
            count,
            packets[..count]
                .iter()
                .map(|p| (header + p.len()).max(ETH_ZLEN))
                .sum(),
        ))
    }

    fn ipv6_config(&self) -> Option<&super::Ipv6Config> {
        Some(&self.link.ipv6)
    }

    fn deadline(&self) -> Option<u64> {
        self.link.neighbors.next_deadline()
    }

    fn set_ipv4_addr(&mut self, addr: Option<Ipv4Cidr>) {
        if self.link.neighbors.set_ipv4(addr) {
            self.link.replies.clear()
        }
    }

    fn arp_entries(&self, now: u64) -> Vec<ArpEntry> {
        self.link
            .neighbors
            .entries(now)
            .filter_map(|(ip, link)| {
                let IpAddr::V4(ip) = ip else { return None };
                Some(ArpEntry {
                    ip_addr: ip.octets(),
                    hw_type: 1,
                    flags: 2,
                    hw_addr: link.mac,
                    device: self.name.clone(),
                })
            })
            .collect()
    }

    fn drops(&mut self) -> (u64, u64) {
        (
            core::mem::take(&mut self.link.rx_drops)
                + match &mut self.port {
                    EthernetPort::Nic(port) => port.drain_rx_drops(),
                    EthernetPort::Tap(_) => 0,
                },
            core::mem::take(&mut self.link.tx_drops),
        )
    }
}
