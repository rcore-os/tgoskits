//! Per-link IPv6 autoconfiguration. The Ethernet owner filters reflected
//! local frames and subscribes to tentative addresses' solicited-node groups.
use super::*;

#[derive(Clone, Copy)]
enum Dad {
    Initial,
    Probing(u64),
    Ready,
    Duplicate,
}

struct Address {
    dad: Dad,
    valid: u64,
    preferred: u64,
}

pub struct Slaac {
    mac: [u8; 6],
    local: Ipv6Addr,
    addresses: BTreeMap<Ipv6Addr, Address>,
    routers: BTreeMap<Ipv6Addr, u64>,
    mtu: Option<u32>,
    dns: Vec<Ipv6Addr>,
    dns_expiry: Vec<u64>,
    solicitations: u8,
    solicit_at: Option<u64>,
    now: u64,
}

fn address(data: &[u8]) -> Ipv6Addr {
    Ipv6Addr::from(<[u8; 16]>::try_from(&data[..16]).unwrap())
}

fn lifetime(now: u64, bytes: &[u8]) -> u64 {
    let seconds = u32::from_be_bytes(bytes[..4].try_into().unwrap());
    if seconds == u32::MAX {
        u64::MAX
    } else {
        now.saturating_add(u64::from(seconds) * 1000)
    }
}

impl Slaac {
    /// Silence interval after a successfully transmitted DAD probe.
    pub const DAD_WAIT_MS: u64 = 1000;
    pub fn new(mac: [u8; 6]) -> Self {
        let [a, b, c, d, e, f] = mac;
        let local = Ipv6Addr::from([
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
        ]);
        let entry = Address {
            dad: Dad::Initial,
            valid: u64::MAX,
            preferred: u64::MAX,
        };
        Self {
            mac,
            local,
            addresses: BTreeMap::from([(local, entry)]),
            routers: BTreeMap::new(),
            mtu: None,
            dns: Vec::new(),
            dns_expiry: Vec::new(),
            solicitations: 0,
            solicit_at: None,
            now: 0,
        }
    }

    pub fn link_local(&self) -> Ipv6Addr {
        self.local
    }

    pub fn link_local_ready(&self) -> bool {
        matches!(self.addresses[&self.local].dad, Dad::Ready)
    }

    /// Preferred addresses precede deprecated but still valid addresses.
    pub fn addresses(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        [true, false].into_iter().flat_map(move |preferred| {
            self.addresses.iter().filter_map(move |(&ip, a)| {
                (ip != self.local
                    && matches!(a.dad, Dad::Ready)
                    && (a.preferred > self.now) == preferred)
                    .then_some(ip)
            })
        })
    }

    pub fn tentative(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        self.addresses
            .iter()
            .filter_map(|(&ip, a)| matches!(a.dad, Dad::Initial | Dad::Probing(_)).then_some(ip))
    }

    pub fn router(&self) -> Option<Ipv6Addr> {
        self.routers
            .iter()
            .max_by_key(|(_, t)| **t)
            .map(|(&ip, _)| ip)
    }

    pub fn mtu(&self) -> Option<u32> {
        self.mtu
    }

    pub fn dns(&self) -> &[Ipv6Addr] {
        &self.dns
    }

    fn elapse(&mut self, now: u64) {
        self.now = self.now.max(now.min(u64::MAX / 16));
        let now = self.now;
        self.addresses.retain(|_, a| a.valid > now);
        let had_router = !self.routers.is_empty();
        self.routers.retain(|_, expiry| *expiry > now);
        if had_router && self.routers.is_empty() {
            self.solicitations = 0;
            self.solicit_at = Some(now);
        }
        for i in (0..self.dns.len()).rev() {
            if self.dns_expiry[i] <= now {
                self.dns.remove(i);
                self.dns_expiry.remove(i);
            }
        }
    }

    /// Consume a complete unfragmented IPv6 RA, NS or NA.
    pub fn ingress(&mut self, now: u64, ip_packet: &[u8]) -> R<()> {
        let f = wire::parse(ip_packet)?;
        let IpAddr::V6(src) = f.src else {
            return Err(Error::Invalid);
        };
        let b = f.body;
        if f.proto != 58
            || f.ttl() != 255
            || src.is_multicast()
            || b.len() < 8
            || b[1] != 0
            || sum(f.src, f.dst, 58, b) != 0
            || wire::fragmented(ip_packet)?
        {
            return Err(Error::Invalid);
        }
        self.elapse(now);
        let now = self.now;
        match b[0] {
            135 | 136 if b.len() >= 24 => {
                if (b[0] == 135 && src.is_unspecified()) || (b[0] == 136 && !src.is_unspecified()) {
                    let target = address(&b[8..]);
                    if let Some(a) = self.addresses.get_mut(&target)
                        && matches!(a.dad, Dad::Initial | Dad::Probing(_))
                    {
                        a.dad = Dad::Duplicate;
                        if target == self.local {
                            self.solicit_at = None
                        }
                    }
                }
                return Ok(());
            }
            134 if src.is_unicast_link_local() && b.len() >= 16 => {}
            _ => return Err(Error::Invalid),
        }
        let mut options = &b[16..];
        while !options.is_empty() {
            let size = usize::from(*options.get(1).ok_or(Error::Invalid)?) * 8;
            if size == 0 || size > options.len() {
                return Err(Error::Invalid);
            }
            options = &options[size..];
        }
        let seconds = word(&b[6..]);
        if seconds == 0 {
            self.routers.remove(&src);
        } else if self.routers.len() < 8 || self.routers.contains_key(&src) {
            self.routers.insert(src, now + u64::from(seconds) * 1000);
            self.solicit_at = None;
        }
        options = &b[16..];
        while !options.is_empty() {
            let size = usize::from(options[1]) * 8;
            let opt = &options[..size];
            options = &options[size..];
            match (opt[0], size) {
                (3, 32) if opt[2] == 64 && opt[3] & 64 != 0 => self.prefix(opt),
                (5, 8) => {
                    let mtu = u32::from_be_bytes(opt[4..8].try_into().unwrap());
                    if mtu >= 1280 {
                        self.mtu = Some(mtu)
                    }
                }
                (25, n) if n >= 24 && n % 16 == 8 => {
                    let expiry = lifetime(now, &opt[4..]);
                    for server in opt[8..].as_chunks::<16>().0.iter().map(|ip| address(ip)) {
                        if server.is_multicast() || server.is_unspecified() {
                            continue;
                        }
                        if let Some(i) = self.dns.iter().position(|&ip| ip == server) {
                            self.dns_expiry[i] = expiry;
                        } else if self.dns.len() < 8 && expiry > now {
                            self.dns.push(server);
                            self.dns_expiry.push(expiry);
                        }
                    }
                }
                _ => {}
            }
        }
        self.elapse(now);
        Ok(())
    }

    fn prefix(&mut self, opt: &[u8]) {
        let mut bytes = self.local.octets();
        bytes[..8].copy_from_slice(&opt[16..24]);
        let ip = Ipv6Addr::from(bytes);
        let valid = lifetime(self.now, &opt[4..]);
        let preferred = lifetime(self.now, &opt[8..]);
        if ip.is_unicast_link_local() || ip.is_multicast() || preferred > valid {
            return;
        }
        if let Some(a) = self.addresses.get_mut(&ip) {
            // RFC 4862 section 5.5.3: clamp unsolicited lifetime reductions.
            let floor = self.now + 7200000;
            a.valid = if valid > floor || valid > a.valid {
                valid
            } else {
                a.valid.min(floor)
            };
            a.preferred = preferred;
        } else if valid > self.now && self.addresses.len() < 17 {
            self.addresses.insert(
                ip,
                Address {
                    dad: Dad::Initial,
                    valid,
                    preferred,
                },
            );
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.addresses
            .values()
            .filter_map(|a| {
                let dad = match a.dad {
                    Dad::Initial => Some(0),
                    Dad::Probing(t) => Some(t),
                    _ => None,
                };
                dad.into_iter()
                    .chain(Some(a.valid))
                    .chain((a.preferred > self.now).then_some(a.preferred))
                    .min()
            })
            .chain(self.solicit_at)
            .chain(self.routers.values().copied())
            .chain(self.dns_expiry.iter().copied())
            .filter(|&t| t != u64::MAX)
            .min()
    }

    /// Emit one IPv6 packet. Poll again until no more packets are ready.
    pub fn poll(&mut self, now: u64) -> Option<Vec<u8>> {
        self.elapse(now);
        for (&ip, a) in &mut self.addresses {
            match a.dad {
                Dad::Initial => {
                    a.dad = Dad::Probing(self.now + Self::DAD_WAIT_MS);
                    return Some(dad_solicitation(ip));
                }
                Dad::Probing(t) if t <= self.now => {
                    a.dad = Dad::Ready;
                    if ip == self.local && self.routers.is_empty() {
                        self.solicit_at = Some(self.now)
                    }
                }
                _ => {}
            }
        }
        if !self.link_local_ready() || self.solicit_at.is_none_or(|t| t > self.now) {
            return None;
        }
        self.solicitations += 1;
        self.solicit_at = (self.solicitations < 3).then_some(self.now + 4000);
        let mut b = vec![0; 16];
        b[0] = 133;
        b[8..10].copy_from_slice(&[1, 1]);
        b[10..].copy_from_slice(&self.mac);
        Some(packet(
            self.local,
            Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2),
            b,
        ))
    }
}

pub(crate) fn dad_solicitation(ip: Ipv6Addr) -> Vec<u8> {
    let mut b = vec![0; 24];
    b[0] = 135;
    b[8..].copy_from_slice(&ip.octets());
    let dst = Ipv6Addr::from((0xff02u128 << 112) | 0x1ff000000 | (u128::from(ip) & 0xffffff));
    packet(Ipv6Addr::UNSPECIFIED, dst, b)
}

fn packet(src: Ipv6Addr, dst: Ipv6Addr, mut body: Vec<u8>) -> Vec<u8> {
    let mut p = vec![0; 40];
    p[0] = 0x60;
    p[4..6].copy_from_slice(&(body.len() as u16).to_be_bytes());
    p[6] = 58;
    p[7] = 255;
    p[8..24].copy_from_slice(&src.octets());
    p[24..40].copy_from_slice(&dst.octets());
    let check = sum(src.into(), dst.into(), 58, &body);
    body[2..4].copy_from_slice(&check.to_be_bytes());
    p.extend(body);
    p
}
