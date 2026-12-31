//! Single-owner Ethernet neighbor discovery. Use one cache per logical
//! interface. VLAN stacks are preserved on learned destinations, not used
//! as separate routing domains. All deadlines use monotonic milliseconds.
//! One pending probe follows the head of the caller's FIFO, which retains
//! unsent IP packets until resolution completes.
#![cfg(any(feature = "ipv4", feature = "ipv6"))]
use alloc::{collections::BTreeMap, vec, vec::Vec};
use core::net::IpAddr;
#[cfg(feature = "ipv4")]
use core::net::Ipv4Addr;
#[cfg(feature = "ipv6")]
use core::net::Ipv6Addr;

use crate::{addr::Ipv4Cidr, ethernet::Frame, wire::word};
#[cfg(feature = "ipv4")]
const ARP: u16 = 0x0806;
#[cfg(feature = "ipv6")]
const IPV6: u16 = 0x86dd;
const PROBE_INTERVAL_MS: u64 = 1000;
type Mac = [u8; 6];

/// A resolved Ethernet address and up to two VLAN tags in wire order.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Link {
    /// Destination hardware address.
    pub mac: Mac,
    tags: [u8; 8],
    len: u8,
}
impl Link {
    fn untagged(mac: Mac) -> Self {
        Self {
            mac,
            tags: [0; 8],
            len: 0,
        }
    }
    fn source(frame: &Frame<'_>) -> Option<Self> {
        if frame.tags[0].is_none() && frame.tags[1].is_some() {
            return None;
        }
        let mut link = Self::untagged(frame.source);
        for tag in frame.tags.iter().flatten() {
            if !cfg!(feature = "vlan")
                || !matches!(tag.protocol, 0x8100 | 0x88a8)
                || tag.vid() == 4095
            {
                return None;
            }
            let i = usize::from(link.len);
            link.tags[i..i + 2].copy_from_slice(&tag.protocol.to_be_bytes());
            link.tags[i + 2..i + 4].copy_from_slice(&tag.control.to_be_bytes());
            link.len += 4;
        }
        Some(link)
    }
    /// Raw TPID/TCI pairs including priorities, excluding the final EtherType.
    pub fn tags(&self) -> &[u8] {
        &self.tags[..usize::from(self.len)]
    }
}

/// Outcome of resolving the current head of the transmit FIFO.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Resolution {
    /// The caller can submit the packet using this destination.
    Ready(Link),
    /// Retain the packet until a reply arrives or the probe timer expires.
    Pending,
    /// The retry budget for this packet was exhausted.
    Unreachable,
    /// The family is disabled or has no configured source.
    Unconfigured,
}

struct Entry {
    link: Link,
    expires: u64,
}

/// Per-interface cache, probe timer and optional IPv6 autoconfiguration.
pub struct Cache {
    mac: Mac,
    ip: Option<Ipv4Cidr>,
    limit: usize,
    neighbors: BTreeMap<IpAddr, Entry>,
    probe: Option<(IpAddr, Option<u64>, u8)>,
    #[cfg(feature = "ipv6")]
    slaac: crate::Slaac,
}

fn valid_mac(mac: Mac) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

#[cfg(feature = "ipv6")]
fn solicited_node(ip: Ipv6Addr) -> Ipv6Addr {
    let octets = ip.octets();
    Ipv6Addr::from([
        0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, octets[13], octets[14], octets[15],
    ])
}

#[cfg(feature = "ipv6")]
fn multicast_mac(ip: Ipv6Addr) -> Mac {
    let b = ip.octets();
    [0x33, 0x33, b[12], b[13], b[14], b[15]]
}

#[cfg(feature = "ipv4")]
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

#[cfg(feature = "ipv6")]
fn nd_message(mac: Mac, local: Ipv6Addr, dst: Ipv6Addr, target: Ipv6Addr, reply: bool) -> [u8; 72] {
    let mut b = [0; 72];
    b[..8].copy_from_slice(&[0x60, 0, 0, 0, 0, 32, 58, 255]);
    b[8..24].copy_from_slice(&if reply { target } else { local }.octets());
    b[24..40].copy_from_slice(&dst.octets());
    b[40] = if reply { 136 } else { 135 };
    if reply {
        b[44] = if dst.is_multicast() { 0x20 } else { 0x60 };
    }
    b[48..64].copy_from_slice(&target.octets());
    b[64] = if reply { 2 } else { 1 };
    b[65] = 1;
    b[66..].copy_from_slice(&mac);
    let sum = crate::wire::sum(
        if reply { target } else { local }.into(),
        dst.into(),
        58,
        &b[40..],
    );
    b[42..44].copy_from_slice(&sum.to_be_bytes());
    b
}

impl Cache {
    /// Creates a cache with room for at most `limit` learned IP addresses.
    pub fn new(mac: Mac, ip: Option<Ipv4Cidr>, limit: usize) -> Self {
        Self {
            mac,
            ip,
            limit,
            neighbors: BTreeMap::new(),
            probe: None,
            #[cfg(feature = "ipv6")]
            slaac: crate::Slaac::new(mac),
        }
    }

    /// Hardware address used for frames and IPv6 autoconfiguration.
    pub fn mac(&self) -> Mac {
        self.mac
    }

    /// Updates a physical address after link initialization or reassociation.
    /// Returns true when queued frames carrying the old source must be dropped.
    pub fn set_mac(&mut self, mac: Mac) -> bool {
        if self.mac == mac {
            return false;
        }
        *self = Self::new(mac, self.ip, self.limit);
        true
    }

    /// Changes the local subnet and forgets stale IPv4 state only.
    pub fn set_ipv4(&mut self, ip: Option<Ipv4Cidr>) -> bool {
        if self.ip == ip {
            return false;
        }
        self.ip = ip;
        if self.probe.is_some_and(|(target, ..)| target.is_ipv4()) {
            self.probe = None
        }
        self.neighbors.retain(|addr, _| addr.is_ipv6());
        true
    }

    /// Iterates over live entries without exposing stale cache contents.
    pub fn entries(&self, now: u64) -> impl Iterator<Item = (IpAddr, Link)> + '_ {
        self.neighbors
            .iter()
            .filter(move |(_, n)| n.expires > now)
            .map(|(&ip, n)| (ip, n.link))
    }

    /// Earliest probe or autoconfiguration deadline.
    pub fn next_deadline(&self) -> Option<u64> {
        let deadline = self.probe.and_then(|(_, t, _)| t);
        #[cfg(feature = "ipv6")]
        let deadline = deadline.into_iter().chain(self.slaac.next_deadline()).min();
        deadline
    }

    /// Address readiness and router information learned on this link.
    #[cfg(feature = "ipv6")]
    pub fn slaac(&self) -> &crate::Slaac {
        &self.slaac
    }

    /// Builds a DAD solicitation with unspecified source and no link-layer option.
    #[cfg(feature = "ipv6")]
    pub fn dad_probe(mac: Mac, target: Ipv6Addr) -> Vec<u8> {
        let packet = crate::slaac::dad_solicitation(target);
        Self::frame(
            mac,
            multicast_mac(solicited_node(target)),
            &[],
            IPV6,
            &packet,
        )
    }

    /// Produces one due IPv6 autoconfiguration frame, including Ethernet padding.
    #[cfg(feature = "ipv6")]
    pub fn poll_ipv6(&mut self, now: u64) -> Option<Vec<u8>> {
        let packet = self.slaac.poll(now)?;
        let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).ok()?);
        Some(self.control_frame(multicast_mac(dst), &[], IPV6, &packet))
    }
    fn learn(&mut self, ip: IpAddr, link: Link, now: u64) {
        if self.limit == 0 || ip.is_unspecified() || ip.is_multicast() {
            return;
        }
        if self.neighbors.len() >= self.limit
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
            Entry {
                link,
                expires: now.saturating_add(60_000),
            },
        );
        if self.probe.is_some_and(|(target, ..)| target == ip) {
            self.probe = None;
        }
    }

    fn control_frame(&self, dst: Mac, tags: &[u8], kind: u16, payload: &[u8]) -> Vec<u8> {
        Self::frame(self.mac, dst, tags, kind, payload)
    }

    fn frame(mac: Mac, dst: Mac, tags: &[u8], kind: u16, payload: &[u8]) -> Vec<u8> {
        let header = 14 + tags.len();
        let mut frame = vec![0; (header + payload.len()).max(60)];
        frame[..6].copy_from_slice(&dst);
        frame[6..12].copy_from_slice(&mac);
        frame[12..header - 2].copy_from_slice(tags);
        frame[header - 2..header].copy_from_slice(&kind.to_be_bytes());
        frame[header..header + payload.len()].copy_from_slice(payload);
        frame
    }

    /// Resolves one next hop. The callback publishes a complete probe frame.
    /// A failed publication consumes no retry and propagates the original error.
    pub fn resolve<E>(
        &mut self,
        hop: IpAddr,
        now: u64,
        send: impl FnOnce(&[u8]) -> Result<(), E>,
    ) -> Result<Resolution, E> {
        if hop.is_unspecified()
            || (hop.is_ipv4() && !cfg!(feature = "ipv4"))
            || (hop.is_ipv6() && !cfg!(feature = "ipv6"))
        {
            return Ok(Resolution::Unconfigured);
        }
        let ready = |mac| Ok(Resolution::Ready(Link::untagged(mac)));
        match hop {
            IpAddr::V4(ip)
                if ip.is_broadcast() || self.ip.and_then(Ipv4Cidr::broadcast) == Some(ip) =>
            {
                return ready([255; 6]);
            }
            IpAddr::V4(ip) if ip.is_multicast() => {
                let b = ip.octets();
                return ready([1, 0, 0x5e, b[1] & 127, b[2], b[3]]);
            }
            #[cfg(feature = "ipv6")]
            IpAddr::V6(ip) if ip.is_multicast() => return ready(multicast_mac(ip)),
            _ => {}
        }
        if let Some(n) = self.neighbors.get(&hop)
            && n.expires > now
        {
            return Ok(Resolution::Ready(n.link));
        }
        let mut tries = 0;
        if let Some((target, deadline, count)) = self.probe
            && target == hop
        {
            if deadline.is_some_and(|t| now < t) {
                return Ok(Resolution::Pending);
            }
            if count >= 3 {
                self.probe = None;
                return Ok(Resolution::Unreachable);
            }
            tries = count;
        }
        let request = match hop {
            #[cfg(feature = "ipv4")]
            IpAddr::V4(ip) => {
                let Some(local) = self.ip else {
                    return Ok(Resolution::Unconfigured);
                };
                self.control_frame(
                    [255; 6],
                    &[],
                    ARP,
                    &arp_message(1, self.mac, local.address(), [0; 6], ip),
                )
            }
            #[cfg(feature = "ipv6")]
            IpAddr::V6(ip) => {
                let dst = solicited_node(ip);
                self.control_frame(
                    multicast_mac(dst),
                    &[],
                    IPV6,
                    &nd_message(self.mac, self.slaac.link_local(), dst, ip, false),
                )
            }
            #[cfg(not(all(feature = "ipv4", feature = "ipv6")))]
            _ => return Ok(Resolution::Unconfigured),
        };
        // A full device queue wakes us on TX completion. Do not leave
        // an expired deadline armed, and retain the successful probe count.
        self.probe = (tries != 0).then_some((hop, None, tries));
        send(&request)?;
        self.probe = Some((hop, Some(now.saturating_add(PROBE_INTERVAL_MS)), tries + 1));
        Ok(Resolution::Pending)
    }

    /// Processes ARP or an unfragmented RA, NS or NA. Returns a complete
    /// reply frame if required. The owner queues replies under backpressure.
    pub fn ingress(&mut self, frame: &Frame<'_>, now: u64) -> Option<Vec<u8>> {
        self.ingress_with_addresses(frame, now, |_| false)
    }

    /// Also answers NS for statically assigned IPv6 addresses on this link.
    /// The lookup runs only for a validated solicitation outside SLAAC state.
    pub fn ingress_with_addresses(
        &mut self,
        frame: &Frame<'_>,
        now: u64,
        owns: impl FnOnce(core::net::Ipv6Addr) -> bool,
    ) -> Option<Vec<u8>> {
        self.ingress_with_dad(frame, now, owns, |_| {})
    }

    /// Reports conflicts only after link, checksum and NDP option validation.
    pub fn ingress_with_dad(
        &mut self,
        frame: &Frame<'_>,
        now: u64,
        owns: impl FnOnce(core::net::Ipv6Addr) -> bool,
        conflict: impl FnOnce(core::net::Ipv6Addr),
    ) -> Option<Vec<u8>> {
        #[cfg(not(feature = "ipv6"))]
        let _ = (owns, conflict);
        if frame.source == self.mac
            || !valid_mac(frame.source)
            || (frame.destination[0] & 1 == 0 && frame.destination != self.mac)
        {
            return None;
        }
        let link = Link::source(frame)?;
        let p = frame.payload;
        match frame.protocol {
            #[cfg(feature = "ipv4")]
            ARP => self.arp(link, p, now),
            #[cfg(feature = "ipv6")]
            IPV6 if p.len() >= 41 && p[0] >> 4 == 6 && p[6] == 58 && matches!(p[40], 134..=136) => {
                let p = p.get(..40 + usize::from(word(&p[4..])))?;
                if p.len() < 41 {
                    return None;
                }
                if p[40] == 134 {
                    self.slaac.ingress(now, p).ok()?;
                    return None;
                }
                self.nd(link, p, now, owns, conflict)
            }
            _ => None,
        }
    }

    #[cfg(feature = "ipv4")]
    fn arp(&mut self, link: Link, p: &[u8], now: u64) -> Option<Vec<u8>> {
        let src = link.mac;
        let local = self.ip?;
        if p.len() < 28
            || p[..6] != [0, 1, 8, 0, 6, 4]
            || p[8..14] != src
            || p[24..28] != local.address().octets()
        {
            return None;
        }
        let op = word(&p[6..]);
        let mac = self.mac;
        if op != 1 && !(op == 2 && p[18..24] == mac) {
            return None;
        }
        let sender = Ipv4Addr::new(p[14], p[15], p[16], p[17]);
        if sender == local.address() || sender.is_broadcast() || sender.is_multicast() {
            return None;
        }
        self.learn(sender.into(), link, now);
        if op == 1 {
            return Some(self.control_frame(
                src,
                link.tags(),
                ARP,
                &arp_message(2, mac, local.address(), src, sender),
            ));
        }
        None
    }

    #[cfg(feature = "ipv6")]
    fn nd(
        &mut self,
        link: Link,
        p: &[u8],
        now: u64,
        owns: impl FnOnce(Ipv6Addr) -> bool,
        conflict: impl FnOnce(Ipv6Addr),
    ) -> Option<Vec<u8>> {
        let src = link.mac;
        if p.len() < 64 || p[7] != 255 || p[41] != 0 {
            return None;
        }
        let address = |start| Ipv6Addr::from(<[u8; 16]>::try_from(&p[start..start + 16]).unwrap());
        let sender = address(8);
        let dest = address(24);
        let target = address(48);
        let mac = self.mac;
        let local = self.slaac.link_local();
        if sender.is_multicast() || target.is_multicast() || target.is_unspecified() {
            return None;
        }
        let solicitation = p[40] == 135;
        let mut opts = &p[64..];
        let mut ll = false;
        while !opts.is_empty() {
            if opts.len() < 2 || opts[1] == 0 || opts.len() < usize::from(opts[1]) * 8 {
                return None;
            }
            if opts[0] == if solicitation { 1 } else { 2 } {
                if ll || opts[1] != 1 || opts[2..8] != src {
                    return None;
                }
                ll = true;
            }
            opts = &opts[usize::from(opts[1]) * 8..];
        }
        // Validate options before allowing a duplicate-address report to
        // change tentative addresses. SLAAC verifies checksum and hop limit.
        if solicitation && sender.is_unspecified() && (ll || dest != solicited_node(target)) {
            return None;
        }
        if !solicitation && (sender.is_unspecified() || (dest.is_multicast() && p[44] & 0x40 != 0))
        {
            return None;
        }
        self.slaac.ingress(now, p).ok()?;
        if !solicitation || sender.is_unspecified() {
            conflict(target);
        }
        if solicitation {
            if !((target == local && self.slaac.link_local_ready())
                || self.slaac.addresses().any(|ip| ip == target)
                || owns(target))
                || (dest != target && dest != solicited_node(target))
            {
                return None;
            }
            let (dst, hw) = if sender.is_unspecified() {
                let all = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
                (all, multicast_mac(all))
            } else {
                if ll {
                    self.learn(sender.into(), link, now);
                }
                (sender, src)
            };
            return Some(self.control_frame(
                hw,
                link.tags(),
                IPV6,
                &nd_message(mac, local, dst, target, true),
            ));
        } else if ll && dest == local && self.probe.is_some_and(|(ip, ..)| ip == IpAddr::V6(target))
        {
            self.learn(target.into(), link, now);
        }
        None
    }
}
