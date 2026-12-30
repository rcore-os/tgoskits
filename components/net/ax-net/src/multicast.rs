//! Any-source multicast (IGMPv3 and MLDv2). Older queries temporarily
//! switch reports to IGMPv2 / MLDv1 for compatibility.
use super::*;

pub(super) struct Group {
    pub members: BTreeSet<SocketId>,
    src: IpAddr,
    deadline: Option<u64>,
    last_reporter: bool,
    changing: bool,
}

fn all_hosts(group: IpAddr) -> bool {
    group == Ipv4Addr::new(224, 0, 0, 1) || group == Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)
}

impl Stack {
    pub fn join(&mut self, id: SocketId, interface: u32, src: IpAddr, group: IpAddr) -> R<()> {
        if !cfg!(feature = "multicast") {
            return Err(Error::Unsupported);
        }
        let s = self.get(id)?;
        if s.v6 != src.is_ipv6()
            || s.v6 != group.is_ipv6()
            || !group.is_multicast()
            || s.kind == Kind::Tcp
        {
            return Err(Error::Invalid);
        }
        if let Some(g) = self.groups.get_mut(&(interface, group)) {
            return if g.members.insert(id) {
                Ok(())
            } else {
                Err(Error::InUse)
            };
        }
        if self.groups.len() >= self.config.queue {
            return Err(Error::NoBuffer);
        }
        let announce = !all_hosts(group);
        if announce {
            self.report(interface, src, group, 4)?
        }
        let deadline = announce.then_some(self.now + 1000);
        self.groups.insert(
            (interface, group),
            Group {
                src,
                deadline,
                members: BTreeSet::from([id]),
                last_reporter: announce,
                changing: announce,
            },
        );
        Ok(())
    }

    pub fn leave(&mut self, id: SocketId, interface: u32, src: IpAddr, group: IpAddr) -> R<()> {
        let key = (interface, group);
        let g = self.groups.get_mut(&key).ok_or(Error::Invalid)?;
        if src != g.src || !g.members.remove(&id) {
            return Err(Error::Invalid);
        }
        if g.members.is_empty() {
            let g = self.groups.remove(&key).unwrap();
            if g.last_reporter {
                self.report(interface, src, group, 3)?
            }
        }
        Ok(())
    }

    pub(super) fn leave_all(&mut self, id: SocketId) {
        let groups: Vec<_> = self
            .groups
            .iter()
            .filter(|(_, g)| g.members.contains(&id))
            .map(|(&(i, a), g)| (i, g.src, a))
            .collect();
        for (i, s, a) in groups {
            let _ = self.leave(id, i, s, a);
        }
    }

    fn report(&mut self, interface: u32, src: IpAddr, group: IpAddr, record: u8) -> R<()> {
        let legacy = self
            .legacy
            .get(&(interface, src.is_ipv6()))
            .is_some_and(|&t| t > self.now);
        let leave = record == 3;
        if self.out.len() >= self.config.queue {
            return Err(Error::WouldBlock);
        }
        let mut p = match (src, group) {
            (IpAddr::V4(s), IpAddr::V4(g)) => {
                let dst = if !legacy {
                    Ipv4Addr::new(224, 0, 0, 22)
                } else if leave {
                    Ipv4Addr::new(224, 0, 0, 2)
                } else {
                    g
                };
                let mut p = vec![0; if legacy { 32 } else { 40 }];
                p[0] = 0x46;
                p[3] = p.len() as u8;
                p[8] = 1;
                p[9] = 2;
                p[12..16].copy_from_slice(&s.octets());
                p[16..20].copy_from_slice(&dst.octets());
                p[20..24].copy_from_slice(&[148, 4, 0, 0]);
                if legacy {
                    p[24] = if leave { 0x17 } else { 0x16 };
                    p[28..].copy_from_slice(&g.octets());
                } else {
                    p[24] = 0x22;
                    p[31] = 1;
                    p[32] = record;
                    p[36..].copy_from_slice(&g.octets());
                }
                let check = sum(src, dst.into(), 0, &p[24..]);
                p[26..28].copy_from_slice(&check.to_be_bytes());
                p
            }
            (IpAddr::V6(s), IpAddr::V6(g)) => {
                let dst = if !legacy {
                    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x16)
                } else if leave {
                    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2)
                } else {
                    g
                };
                let mut p = vec![0; if legacy { 72 } else { 76 }];
                p[0] = 0x60;
                p[5] = (p.len() - 40) as u8;
                p[7] = 1;
                p[8..24].copy_from_slice(&s.octets());
                p[24..40].copy_from_slice(&dst.octets());
                p[40..48].copy_from_slice(&[58, 0, 5, 2, 0, 0, 1, 0]);
                if legacy {
                    p[48] = if leave { 132 } else { 131 };
                    p[56..].copy_from_slice(&g.octets());
                } else {
                    p[48] = 143;
                    p[55] = 1;
                    p[56] = record;
                    p[60..].copy_from_slice(&g.octets());
                }
                let check = sum(src, dst.into(), 58, &p[48..]);
                p[50..52].copy_from_slice(&check.to_be_bytes());
                p
            }
            _ => return Err(Error::Invalid),
        };
        if src.is_ipv4() {
            let check = sum(src, group, 0, &p[..24]);
            p[10..12].copy_from_slice(&check.to_be_bytes());
        }
        if p.len() > self.config.output_bytes.saturating_sub(self.output_bytes) {
            return Err(Error::WouldBlock);
        }
        #[cfg(feature = "metrics")]
        if src.is_ipv4() {
            self.snmp.ip_out_requests += 1;
            self.snmp.ip_out_transmits += 1;
        }
        self.output_bytes += p.len();
        self.out.push_back(p);
        Ok(())
    }

    pub(super) fn group_input(&mut self, interface: u32, f: Frame<'_>) -> R<()> {
        let b = f.body;
        if f.ttl() != 1 {
            return Err(Error::Invalid);
        }
        let (group, query, delay): (IpAddr, bool, u64) = match (f.src, f.proto) {
            (IpAddr::V4(_), 2) if b.len() >= 8 && sum(f.src, f.dst, 0, b) == 0 => {
                if !matches!(b[0], 0x11 | 0x12 | 0x16) {
                    return Ok(());
                }
                (
                    Ipv4Addr::new(b[4], b[5], b[6], b[7]).into(),
                    b[0] == 0x11,
                    match b[1] {
                        0 if b.len() == 8 => 10000,
                        n if n >= 128 && b.len() >= 12 => {
                            (u64::from(n & 15 | 16) << (3 + ((n >> 4) & 7))) * 100
                        }
                        n => u64::from(n) * 100,
                    },
                )
            }
            (IpAddr::V6(_), 58) if b.len() >= 24 && sum(f.src, f.dst, 58, b) == 0 => {
                if b[0] == 132 {
                    return Ok(());
                }
                (
                    Ipv6Addr::from(<[u8; 16]>::try_from(&b[8..24]).unwrap()).into(),
                    b[0] == 130,
                    match word(&b[4..]) {
                        n if n >= 32768 && b.len() >= 28 => {
                            u64::from(n & 4095 | 4096) << (3 + ((n >> 12) & 7))
                        }
                        n => u64::from(n),
                    },
                )
            }
            _ => return Err(Error::Invalid),
        };
        if query {
            let legacy = if f.src.is_ipv4() {
                b.len() == 8
            } else {
                b.len() == 24
            };
            if legacy {
                self.legacy.retain(|_, t| *t > self.now);
                if self.legacy.len() < 64 {
                    self.legacy
                        .insert((interface, f.src.is_ipv6()), self.now + 260000);
                }
            } else {
                let base = if f.src.is_ipv4() { 12 } else { 28 };
                let width = if f.src.is_ipv4() { 4 } else { 16 };
                if b.len() < base || b.len() != base + width * usize::from(word(&b[base - 2..])) {
                    return Err(Error::Invalid);
                }
            }
        }
        let mut seed = self.config.seed ^ self.now;
        for (&(i, a), g) in &mut self.groups {
            if i != interface
                || a.is_ipv6() != group.is_ipv6()
                || all_hosts(a)
                || (a != group && (!query || !group.is_unspecified()))
            {
                continue;
            }
            if query {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let due = self.now + seed % (delay + 1);
                g.deadline = Some(g.deadline.unwrap_or(due).min(due));
            } else if f.src != g.src
                && self
                    .legacy
                    .get(&(i, a.is_ipv6()))
                    .is_some_and(|&t| t > self.now)
            {
                g.deadline = None;
                g.last_reporter = false;
            }
        }
        Ok(())
    }

    pub(super) fn group_deadline(&self) -> Option<u64> {
        self.groups.values().filter_map(|g| g.deadline).min()
    }

    pub(super) fn group_tick(&mut self, budget: usize) -> usize {
        let due: Vec<_> = self
            .groups
            .iter()
            .filter(|(_, g)| g.deadline.is_some_and(|d| d <= self.now))
            .take(budget)
            .map(|(&key, g)| (key, g.src))
            .collect();
        for &(key, src) in &due {
            let record = if self.groups[&key].changing { 4 } else { 2 };
            let sent = self.report(key.0, src, key.1, record).is_ok();
            let g = self.groups.get_mut(&key).unwrap();
            g.deadline = if sent { None } else { Some(self.now + 10) };
            g.last_reporter |= sent;
            if sent {
                g.changing = false
            }
        }
        due.len()
    }
}
