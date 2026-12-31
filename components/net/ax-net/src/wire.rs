//! IP framing. Fragment offsets and lengths are in bytes internally.
use super::*;

pub(super) fn word(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}

pub(super) fn sum(src: IpAddr, dst: IpAddr, proto: u8, data: &[u8]) -> u16 {
    let mut checksum = ax_net_buffer::Checksum::default();
    if proto != 0 && proto != 1 {
        match (src, dst) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                checksum.update(&a.octets());
                checksum.update(&b.octets());
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                checksum.update(&a.octets());
                checksum.update(&b.octets());
            }
            _ => unreachable!(),
        }
        checksum.update(&[0, proto]);
        checksum.update(&(data.len() as u16).to_be_bytes());
    }
    checksum.update(data);
    checksum.finish()
}

#[derive(Clone, Copy)]
pub(super) struct Frame<'a> {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub proto: u8,
    /// Offset of the field naming the upper-layer protocol, including extension headers.
    pub protocol_offset: usize,
    pub body: &'a [u8],
    pub packet: &'a [u8],
    pub(super) fragment: Option<(u32, usize, bool, usize)>,
}

pub fn fragmented(packet: &[u8]) -> R<bool> {
    Ok(parse(packet)?.fragment.is_some())
}

impl Frame<'_> {
    pub(super) fn initial_fragment(&self) -> bool {
        self.fragment.is_none_or(|(_, start, ..)| start == 0)
    }

    pub fn ttl(&self) -> u8 {
        self.packet[if self.src.is_ipv4() { 8 } else { 7 }]
    }

    pub fn tos(&self) -> u8 {
        if self.src.is_ipv4() {
            self.packet[1]
        } else {
            (word(self.packet) >> 4) as u8
        }
    }
}

pub(super) fn parse(p: &[u8]) -> R<Frame<'_>> {
    parse_ip(p, false)
}

pub(super) fn parse_quote(p: &[u8]) -> R<Frame<'_>> {
    parse_ip(p, true)
}

fn parse_ip(p: &[u8], quoted: bool) -> R<Frame<'_>> {
    match p.first().ok_or(Error::Invalid)? >> 4 {
        4 if cfg!(feature = "ipv4") => {
            let h = etherparse::Ipv4HeaderSlice::from_slice(p).map_err(|_| Error::Invalid)?;
            let src = IpAddr::from(h.source());
            let dst = IpAddr::from(h.destination());
            let n = h.slice().len();
            let end = h.total_len() as usize;
            let end = if quoted { end.min(p.len()) } else { end };
            if h.ttl() == 0 || sum(src, dst, 0, h.slice()) != 0 || end < n || end > p.len() {
                return Err(Error::Invalid);
            }
            let flags = word(&p[6..]);
            Ok(Frame {
                src,
                dst,
                proto: p[9],
                protocol_offset: 9,
                body: &p[n..end],
                packet: &p[..end],
                fragment: (flags & 0x3fff != 0).then_some((
                    h.identification().into(),
                    usize::from(flags & 8191) * 8,
                    flags & 8192 != 0,
                    9,
                )),
            })
        }
        6 if cfg!(feature = "ipv6") => {
            let h = etherparse::Ipv6HeaderSlice::from_slice(p).map_err(|_| Error::Invalid)?;
            let end = 40 + h.payload_length() as usize;
            let packet = p
                .get(..if quoted { end.min(p.len()) } else { end })
                .ok_or(Error::Invalid)?;
            if h.hop_limit() == 0 {
                return Err(Error::Invalid);
            }
            let mut prev = 6;
            let mut n = 40;
            let mut proto = packet[prev];
            let mut fragment = None;
            while matches!(proto, 0 | 43 | 60 | 44) {
                let ext = packet.get(n..n + 8).ok_or(Error::Invalid)?;
                if proto == 44 {
                    let bits = word(&ext[2..]);
                    fragment = Some((
                        u32::from_be_bytes(ext[4..8].try_into().unwrap()),
                        usize::from(bits & !7),
                        bits & 1 != 0,
                        prev,
                    ));
                    prev = n;
                    proto = ext[0];
                    n += 8;
                    break;
                }
                if proto == 43 && ext[3] != 0 {
                    return Err(Error::Unsupported);
                }
                prev = n;
                proto = ext[0];
                n += (1 + ext[1] as usize) * 8;
            }
            Ok(Frame {
                src: h.source().into(),
                dst: h.destination().into(),
                proto,
                protocol_offset: prev,
                packet,
                body: packet.get(n..).ok_or(Error::Invalid)?,
                fragment,
            })
        }
        _ => Err(Error::Unsupported),
    }
}

#[derive(Default)]
pub(super) struct Fragments {
    expires: u64,
    header: Vec<u8>,
    parts: BTreeMap<usize, Vec<u8>>,
    total: Option<usize>,
    bytes: usize,
}

impl Stack {
    pub fn ingress(&mut self, packet: &[u8]) -> R<()> {
        self.ingress_on(0, packet)
    }

    /// Process a run of packets from the same interface in wire order. A
    /// malformed packet never prevents subsequent frames from being processed.
    /// Raw observers must always see the individual original packets.
    pub fn ingress_batch(&mut self, interface: u32, mut packets: &[&[u8]]) -> usize {
        let mut accepted = 0;
        while let Some(&first) = packets.first() {
            #[cfg(feature = "offload")]
            if packets.len() > 1
                && !self.has_raw(6)
                && self.gro_candidate(first)
                && let Some((count, merged)) = ax_net_buffer::tcp::coalesce(packets, 65535)
            {
                if self.process_ip(interface, &merged, false).is_ok() {
                    accepted += count;
                } else {
                    #[cfg(feature = "metrics")]
                    {
                        self.metrics.rejected = self.metrics.rejected.saturating_add(count as u64);
                    }
                }
                #[cfg(feature = "metrics")]
                {
                    self.metrics.gro_packets =
                        self.metrics.gro_packets.saturating_add(count as u64);
                    self.metrics.gro_batches = self.metrics.gro_batches.saturating_add(1);
                    self.metrics.rx_packets = self.metrics.rx_packets.saturating_add(count as u64);
                    let bytes = packets[..count].iter().map(|p| p.len() as u64).sum::<u64>();
                    self.metrics.rx_bytes = self.metrics.rx_bytes.saturating_add(bytes);
                }
                packets = &packets[count..];
                continue;
            }
            accepted += usize::from(self.ingress_on(interface, first).is_ok());
            packets = &packets[1..];
        }
        accepted
    }

    #[cfg(feature = "offload")]
    fn gro_candidate(&self, packet: &[u8]) -> bool {
        let Ok(f) = parse(packet) else { return false };
        if f.proto != 6 || f.body.len() < 20 || f.fragment.is_some() {
            return false;
        }
        let local = SocketAddr::new(f.dst, word(&f.body[2..]));
        let peer = SocketAddr::new(f.src, word(f.body));
        self.flows
            .get(&(local, peer))
            .is_some_and(|id| self.sockets[id].tcp.active())
    }

    pub fn ingress_on(&mut self, interface: u32, packet: &[u8]) -> R<()> {
        self.ingress_classified(interface, packet, false)
    }

    /// Deliver a directed IPv4 broadcast identified using the interface mask.
    pub fn ingress_broadcast(&mut self, interface: u32, packet: &[u8]) -> R<()> {
        self.ingress_classified(interface, packet, true)
    }

    fn ingress_classified(&mut self, interface: u32, packet: &[u8], broadcast: bool) -> R<()> {
        let result = self.process_ip(interface, packet, broadcast);
        #[cfg(feature = "metrics")]
        {
            self.metrics.rx_packets = self.metrics.rx_packets.saturating_add(1);
            self.metrics.rx_bytes = self.metrics.rx_bytes.saturating_add(packet.len() as u64);
            if result.is_err() {
                self.metrics.rejected = self.metrics.rejected.saturating_add(1)
            }
        }
        result
    }

    fn process_ip(&mut self, interface: u32, packet: &[u8], broadcast: bool) -> R<()> {
        let f = self.parse_input(packet)?;
        #[cfg(feature = "metrics")]
        if f.src.is_ipv4() {
            self.snmp.ip_in_receives += 1;
        }
        if f.fragment.is_none() {
            return self.deliver(interface, f, broadcast);
        }
        if let Some(p) = self.assemble(f, interface)? {
            self.deliver(interface, parse(&p)?, broadcast)?;
        }
        Ok(())
    }

    fn parse_input<'a>(&mut self, packet: &'a [u8]) -> R<Frame<'a>> {
        let f = match parse(packet) {
            Ok(frame) => frame,
            Err(error) => {
                #[cfg(feature = "metrics")]
                if packet.first().is_some_and(|b| b >> 4 == 4) {
                    self.record_ipv4_rejection(true);
                }
                return Err(error);
            }
        };
        if f.src.is_multicast() || f.dst.is_unspecified() {
            #[cfg(feature = "metrics")]
            if f.src.is_ipv4() {
                self.record_ipv4_rejection(false);
            }
            return Err(Error::Invalid);
        }
        Ok(f)
    }

    /// Reassemble before selecting a port shard. None means more fragments
    /// are needed. Non-fragmented inputs are returned as a trimmed IP packet.
    pub fn reassemble(&mut self, packet: &[u8], interface: u32) -> R<Option<Vec<u8>>> {
        let frame = self.parse_input(packet)?;
        let result = self.assemble(frame, interface);
        // The destination shard counts the completed datagram on admission.
        // Count only fragments that do not proceed to that shard here.
        #[cfg(feature = "metrics")]
        if frame.src.is_ipv4() && !matches!(result, Ok(Some(_))) {
            self.snmp.ip_in_receives += 1;
        }
        result
    }

    fn assemble(&mut self, f: Frame<'_>, interface: u32) -> R<Option<Vec<u8>>> {
        let result = self.insert_fragment(f, interface);
        #[cfg(feature = "metrics")]
        if f.src.is_ipv4() && f.fragment.is_some() {
            self.snmp.ip_reasm_reqds += 1;
            match result {
                Ok(Some(_)) => self.snmp.ip_reasm_oks += 1,
                Err(_) => self.snmp.ip_reasm_fails += 1,
                Ok(None) => {}
            }
        }
        result
    }

    fn insert_fragment(&mut self, f: Frame<'_>, interface: u32) -> R<Option<Vec<u8>>> {
        let packet = f.packet;
        let Some((id, start, more, prev)) = f.fragment else {
            return Ok(Some(packet.to_vec()));
        };
        let end = start + f.body.len();
        if !cfg!(feature = "fragmentation")
            || end > 65535
            || f.body.is_empty()
            || (more && end % 8 != 0)
        {
            return Err(Error::Invalid);
        }
        let key = (interface, f.src, f.dst, f.proto, id);
        if self.fragments.len() >= self.config.reassemblies && !self.fragments.contains_key(&key) {
            return Err(Error::NoBuffer);
        }
        let retained: usize = self
            .fragments
            .values()
            .map(|r| r.bytes + r.header.len())
            .sum();
        let added = f.body.len()
            + if start == 0 {
                packet.len() - f.body.len()
            } else {
                0
            };
        if added > self.config.fragment_bytes.saturating_sub(retained) {
            return Err(Error::NoBuffer);
        }
        let r = self.fragments.entry(key).or_insert_with(|| Fragments {
            expires: self.now + 30000,
            ..Default::default()
        });
        if r.parts
            .range(..end)
            .next_back()
            .is_some_and(|(i, b)| *i + b.len() > start)
            || r.total.is_some_and(|t| end > t || !more)
            || (!more && r.parts.range(end..).next().is_some())
        {
            self.fragments.remove(&key);
            return Err(Error::Invalid);
        }
        if start == 0 {
            let n = f.packet.len() - f.body.len();
            r.header = packet[..if f.src.is_ipv4() { n } else { n - 8 }].to_vec();
            r.header[prev] = f.proto;
        }
        r.bytes += f.body.len();
        r.parts.insert(start, f.body.to_vec());
        if !more {
            r.total = Some(end)
        }
        if r.total != Some(r.bytes) {
            return Ok(None);
        }
        let r = self.fragments.remove(&key).unwrap();
        let mut p = r.header;
        let n = p.len();
        for b in r.parts.into_values() {
            p.extend(b)
        }
        if f.src.is_ipv4() {
            let len = u16::try_from(p.len()).map_err(|_| Error::Invalid)?;
            p[2..4].copy_from_slice(&len.to_be_bytes());
            p[6..8].fill(0);
            p[10..12].fill(0);
            let check = sum(f.src, f.dst, 0, &p[..n]);
            p[10..12].copy_from_slice(&check.to_be_bytes());
        } else {
            let len = u16::try_from(p.len() - 40).map_err(|_| Error::Invalid)?;
            p[4..6].copy_from_slice(&len.to_be_bytes());
        }
        let f = parse(&p)?;
        if f.fragment.is_some() {
            return Err(Error::Invalid);
        }
        Ok(Some(p))
    }

    pub(super) fn emit(
        &mut self,
        src: IpAddr,
        dst: IpAddr,
        proto: u8,
        opts: Options,
        b: &[u8],
    ) -> R<()> {
        let v4 = src.is_ipv4();
        if v4 != dst.is_ipv4() {
            return Err(Error::Invalid);
        }
        if b.len() > if v4 { 65515 } else { 65535 } {
            return Err(Error::MessageTooLong);
        }
        let mtu = if opts.pmtudisc == 3 {
            self.link_mtu(dst)
        } else {
            self.path_mtu(src, dst)
        };
        let result = self.emit_packet(src, dst, proto, opts, b, mtu);
        #[cfg(feature = "metrics")]
        if v4 {
            let frag = b.len() + 20 > mtu;
            self.snmp.ip_out_requests += 1;
            match result {
                Ok(count) => {
                    self.snmp.ip_out_transmits += count as u64;
                    if frag {
                        self.snmp.ip_frag_oks += 1;
                        self.snmp.ip_frag_creates += count as u64;
                    }
                    if proto == 1
                        && let Some(&kind) = b.first()
                    {
                        self.snmp.icmp_out_msgs += 1;
                        *self
                            .snmp
                            .icmp_types
                            .entry(256 + u16::from(kind))
                            .or_default() += 1;
                    }
                }
                Err(_) => {
                    self.snmp.ip_out_discards += 1;
                    self.snmp.ip_frag_fails += u64::from(frag);
                    self.snmp.icmp_out_errors += u64::from(proto == 1);
                }
            }
        }
        result.map(|_| ())
    }

    fn emit_packet(
        &mut self,
        src: IpAddr,
        dst: IpAddr,
        proto: u8,
        opts: Options,
        b: &[u8],
        mtu: usize,
    ) -> R<usize> {
        let v4 = src.is_ipv4();
        let header = if v4 { 20 } else { 40 };
        let frag = b.len() + header > mtu;
        if frag && matches!(opts.pmtudisc, 2 | 3) {
            return Err(Error::MessageTooLong);
        }
        if frag && !cfg!(feature = "fragmentation") {
            return Err(Error::Unsupported);
        }
        let step = if frag {
            let step = mtu.saturating_sub(header + if v4 { 0 } else { 8 }) & !7;
            if step == 0 {
                return Err(Error::MessageTooLong);
            }
            step
        } else {
            mtu
        };
        let count = b.len().div_ceil(step).max(1);
        let bytes = b.len() + count * (header + if frag && !v4 { 8 } else { 0 });
        if count > self.config.queue || bytes > self.config.output_bytes {
            return Err(Error::NoBuffer);
        }
        if self.out.len() + count > self.config.queue
            || bytes > self.config.output_bytes.saturating_sub(self.output_bytes)
        {
            #[cfg(feature = "metrics")]
            {
                self.metrics.tx_backpressure = self.metrics.tx_backpressure.saturating_add(1)
            }
            return Err(Error::WouldBlock);
        }
        self.output_bytes += bytes;
        self.ip_id = self.ip_id.wrapping_add(1);
        for start in (0..b.len().max(1)).step_by(step) {
            let end = b.len().min(start + step);
            let more = end < b.len();
            let mut p = vec![0; header];
            if let (IpAddr::V4(a), IpAddr::V4(d)) = (src, dst) {
                p[0] = 0x45;
                p[2..4].copy_from_slice(&((header + end - start) as u16).to_be_bytes());
                p[4..6].copy_from_slice(&(self.ip_id as u16).to_be_bytes());
                p[6..8]
                    .copy_from_slice(&((start as u16 / 8) | ((more as u16) << 13)).to_be_bytes());
                p[1] = opts.tos;
                p[8] = opts.ttl;
                if matches!(opts.pmtudisc, 2 | 3) {
                    p[6] |= 64;
                }
                p[9] = proto;
                p[12..16].copy_from_slice(&a.octets());
                p[16..20].copy_from_slice(&d.octets());
                let check = sum(src, dst, 0, &p);
                p[10..12].copy_from_slice(&check.to_be_bytes());
            } else if let (IpAddr::V6(a), IpAddr::V6(d)) = (src, dst) {
                p[0] = 0x60;
                p[4..6].copy_from_slice(
                    &((end - start + if frag { 8 } else { 0 }) as u16).to_be_bytes(),
                );
                p[6] = if frag { 44 } else { proto };
                p[0] |= opts.tos >> 4;
                p[1] = opts.tos << 4;
                p[7] = opts.ttl;
                p[8..24].copy_from_slice(&a.octets());
                p[24..40].copy_from_slice(&d.octets());
                if frag {
                    p.extend([proto, 0]);
                    p.extend(((start as u16) | more as u16).to_be_bytes());
                    p.extend(self.ip_id.to_be_bytes());
                }
            }
            p.extend(&b[start..end]);
            self.out.push_back(p);
        }
        Ok(count)
    }

    pub(super) fn fragment_deadline(&self) -> Option<u64> {
        self.fragments.values().map(|r| r.expires).min()
    }
    pub(super) fn expire_fragments(&mut self) {
        self.fragments.retain(|_key, r| {
            let expired = r.expires <= self.now;
            #[cfg(feature = "metrics")]
            if expired && _key.1.is_ipv4() {
                self.snmp.ip_reasm_timeout += 1;
                self.snmp.ip_reasm_fails += 1;
            }
            !expired
        });
    }
}
