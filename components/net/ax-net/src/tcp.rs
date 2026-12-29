//! TCP sequence space is compared modulo 2^32. Outstanding data never
//! exceeds 2^30 bytes. tx starts at UNA and includes unsent bytes.
use super::*;

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Idle,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Dead,
}
use State::*;

struct Flight {
    seq: u32,
    len: usize,
    flags: u8,
    sent: u64,
    retransmitted: bool,
    sacked: bool,
}

impl Flight {
    fn end(&self) -> u32 {
        self.seq
            .wrapping_add(self.len as u32 + u32::from(self.flags & (SYN | FIN) != 0))
    }
}

#[derive(Default)]
pub(super) struct Tcp {
    pub state: State,
    pub rx: VecDeque<u8>,
    pub tx: send::SendQueue,
    pub accepted: VecDeque<SocketId>,
    pub eof: bool,
    pub keep: Option<u64>,
    pub tos: u8,
    pub ttl: u8,
    pub interface: u32,
    children: BTreeSet<SocketId>,
    parent: Option<SocketId>,
    backlog: usize,
    una: u32,
    next: u32,
    rcv: u32,
    flight: VecDeque<Flight>,
    gaps: BTreeMap<u32, Vec<u8>>,
    pending_fin: Option<u32>,
    scale: Option<u8>,
    local_scale: u8,
    sack: bool,
    mss: usize,
    window: usize,
    cwnd: usize,
    threshold: usize,
    epoch: u64,
    previous: usize,
    duplicates: u8,
    recovery: Option<u32>,
    rto: u64,
    srtt: u64,
    variation: u64,
    retries: u8,
    probe: bool,
    expires: Option<u64>,
    retry: Option<u64>,
    ack_pending: bool,
    keep_count: u8,
}

fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl Tcp {
    pub fn active(&self) -> bool {
        matches!(self.state, Established | CloseWait)
    }

    pub fn deadline(&self) -> Option<u64> {
        if matches!(self.state, Idle | Listen | Dead) {
            return None;
        }
        let mut due = self.retry.into_iter().chain(self.expires).min();
        if let Some(f) = self.flight.front() {
            due = due.into_iter().chain(Some(f.sent + self.rto)).min();
            if !self.probe && self.srtt > 0 && self.active() {
                let tlp = self.flight.back().unwrap().sent + (2 * self.srtt).max(20);
                due = due.into_iter().chain(Some(tlp)).min();
            }
        } else if self.active() {
            due = due.into_iter().chain(self.keep).min();
        }
        due
    }

    fn start(state: State, seq: u32, recv_buf: usize, mtu: usize, v6: bool) -> Self {
        let mss = mtu - if v6 { 60 } else { 40 };
        let mut local_scale = 0;
        while (recv_buf >> local_scale) > 65535 && local_scale < 14 {
            local_scale += 1
        }
        Self {
            state,
            una: seq,
            next: seq,
            local_scale,
            mss,
            cwnd: (10 * mss).min(14600).max(2 * mss),
            threshold: 1 << 30,
            rto: 1000,
            window: 65535,
            ..Self::default()
        }
    }

    fn negotiate(&mut self, opts: &PeerOptions) {
        self.mss = self.mss.min(opts.mss.unwrap_or(536).max(64));
        self.scale = opts.scale;
        if self.scale.is_none() {
            self.local_scale = 0
        }
        self.sack = opts.sack;
        self.cwnd = self.cwnd.min(10 * self.mss);
    }

    fn loss(&mut self, algo: Congestion) {
        self.previous = self.cwnd;
        self.threshold = match algo {
            Congestion::Reno => self.cwnd / 2,
            Congestion::Cubic => (self.cwnd as u64 * 7 / 10) as usize,
        }
        .max(self.mss * 2);
        self.cwnd = self.threshold;
        self.epoch = 0;
        self.recovery = Some(self.next);
    }

    fn grow(&mut self, now: u64, n: usize, algo: Congestion) {
        if self.recovery.is_some() || n == 0 {
            return;
        }
        let reno = ((n as u64 * self.mss as u64 / self.cwnd as u64) as usize).max(1);
        let increase = if self.cwnd < self.threshold {
            n.min(self.mss)
        } else if algo == Congestion::Reno {
            reno
        } else {
            // Fixed-point W(t) = C(t-K)^3 + Wmax, with time in ms.
            if self.epoch == 0 {
                self.epoch = now;
            }
            let mut lo = 0i128;
            let mut hi = 1_000_000i128;
            let gap = self.previous.saturating_sub(self.threshold) as i128;
            while hi - lo > 1 {
                let mid = (hi + lo) / 2;
                if 4 * mid.pow(3) * (self.mss as i128) < gap * 10_000_000_000 {
                    lo = mid
                } else {
                    hi = mid
                }
            }
            let t = (now - self.epoch + self.srtt).min(1_000_000) as i128 - lo;
            let target = self.previous as i128 + 4 * t.pow(3) * self.mss as i128 / 10_000_000_000;
            let delta = (target - self.cwnd as i128).clamp(0, self.cwnd as i128);
            reno.max((delta * n as i128 / self.cwnd as i128) as usize)
        };
        self.cwnd = (self.cwnd + increase).min(1 << 30);
    }

    fn acknowledge(&mut self, ack: u32, now: u64, algo: Congestion) {
        let mut bytes = 0;
        while let Some(f) = self.flight.front_mut() {
            if !before(f.seq, ack) {
                break;
            }
            if before(ack, f.end()) {
                let n = ack.wrapping_sub(f.seq) as usize;
                f.seq = ack;
                f.len -= n;
                bytes += n;
                break;
            }
            let f = self.flight.pop_front().unwrap();
            bytes += f.len;
            if !f.retransmitted {
                let r = (now - f.sent).max(1);
                if self.srtt == 0 {
                    self.srtt = r;
                    self.variation = r / 2;
                } else {
                    self.variation = (3 * self.variation + self.srtt.abs_diff(r)) / 4;
                    self.srtt = (7 * self.srtt + r) / 8;
                }
            }
        }
        self.tx.retire(bytes);
        self.una = ack;
        self.duplicates = 0;
        self.probe = false;
        self.retries = 0;
        self.rto = (self.srtt + 4 * self.variation).clamp(200, 60000);
        if self.recovery.is_some_and(|end| !before(ack, end)) {
            self.recovery = None
        }
        self.grow(now, bytes, algo);
    }
}

#[derive(Default)]
struct PeerOptions {
    mss: Option<usize>,
    scale: Option<u8>,
    sack: bool,
    blocks: Vec<(u32, u32)>,
}

impl PeerOptions {
    fn parse(mut b: &[u8]) -> R<Self> {
        let mut o = Self::default();
        while let Some(&tag) = b.first() {
            if tag == 0 {
                break;
            }
            if tag == 1 {
                b = &b[1..];
                continue;
            }
            let n = *b.get(1).ok_or(Error::Invalid)? as usize;
            if n < 2 || n > b.len() {
                return Err(Error::Invalid);
            }
            match (tag, n) {
                (2, 4) => o.mss = Some(word(&b[2..]) as usize),
                (3, 3) => o.scale = Some(b[2].min(14)),
                (4, 2) => o.sack = true,
                (5, _) => {
                    for pair in b[2..n].as_chunks::<8>().0 {
                        o.blocks.push((
                            u32::from_be_bytes(pair[..4].try_into().unwrap()),
                            u32::from_be_bytes(pair[4..].try_into().unwrap()),
                        ));
                    }
                }
                _ => {}
            }
            b = &b[n..];
        }
        Ok(o)
    }
}

impl Stack {
    pub fn listen(&mut self, id: SocketId, backlog: usize) -> R<()> {
        let s = self.get_mut(id)?;
        if s.kind != Kind::Tcp || s.local.is_none() || !matches!(s.tcp.state, Idle | Listen) {
            return Err(Error::Invalid);
        }
        s.tcp.state = Listen;
        s.tcp.backlog = backlog.max(1);
        Ok(())
    }

    pub fn accept(&mut self, id: SocketId) -> R<SocketId> {
        let s = self.get_mut(id)?;
        if s.tcp.state != Listen {
            return Err(Error::Invalid);
        }
        let child = s.tcp.accepted.pop_front().ok_or(Error::WouldBlock)?;
        s.tcp.children.remove(&child);
        self.get_mut(child)?.tcp.parent = None;
        Ok(child)
    }

    fn isn(&mut self) -> u32 {
        #[cfg(feature = "tcp")]
        return rand_core::RngCore::next_u32(&mut self.sequences);
        #[cfg(not(feature = "tcp"))]
        unreachable!("TCP sockets are disabled")
    }

    pub fn connect(&mut self, id: SocketId, src: IpAddr, peer: SocketAddr) -> R<()> {
        let s = self.get(id)?;
        let peer = s.canonical(peer)?;
        let src = src.to_canonical();
        if src.is_ipv6() != peer.is_ipv6()
            || (s.kind == Kind::Tcp && (s.tcp.state != Idle || peer.port() == 0))
        {
            return Err(Error::Invalid);
        }
        let local = self.source(id, src)?;
        if self.get(id)?.kind != Kind::Tcp {
            self.get_mut(id)?.peer = Some(peer);
            self.events.insert(id);
            return Ok(());
        }
        if self.flows.contains_key(&(local, peer)) {
            return Err(Error::InUse);
        }
        let t = Tcp::start(
            SynSent,
            self.isn(),
            self.get(id)?.opts.recv_buf,
            self.config.mtu,
            src.is_ipv6(),
        );
        let s = self.get_mut(id)?;
        s.local = Some(local);
        s.peer = Some(peer);
        s.tcp = t;
        self.flows.insert((local, peer), id);
        self.pump(id);
        self.schedule(id);
        Ok(())
    }

    pub(super) fn write_tcp(&mut self, id: SocketId, data: &[u8]) -> R<usize> {
        let s = self.get_mut(id)?;
        if !s.tcp.active() {
            return Err(Error::NotConnected);
        }
        let len = data
            .len()
            .min(s.opts.send_buf.saturating_sub(s.tcp.tx.len()));
        if len == 0 && !data.is_empty() {
            return Err(Error::WouldBlock);
        }
        s.tcp.tx.append(&data[..len]);
        self.pump(id);
        Ok(len)
    }

    pub fn shutdown(&mut self, id: SocketId, read: bool, write: bool) -> R<()> {
        let s = self.get_mut(id)?;
        if read {
            s.read_closed = true;
            s.packets.clear();
            s.bytes = 0;
            s.tcp.rx.clear();
        }
        if write {
            s.write_closed = true
        }
        self.events.insert(id);
        self.pump(id);
        self.schedule(id);
        Ok(())
    }

    fn remove(&mut self, id: SocketId) {
        self.leave_all(id);
        let Some(s) = self.sockets.remove(&id) else {
            return;
        };
        if let Some(old) = s.scheduled {
            self.timers.remove(&(old, id));
        }
        if let Some(addr) = s.local {
            let key = (s.kind, addr.port());
            if let Some(ids) = self.ports.get_mut(&key) {
                ids.remove(&id);
                if ids.is_empty() {
                    self.ports.remove(&key);
                }
            }
        }
        if let Kind::Raw(proto) = s.kind
            && let Some(ids) = self.raw.get_mut(&proto)
        {
            ids.remove(&id);
        }
        if s.kind == Kind::Tcp {
            if let (Some(l), Some(p)) = (s.local, s.peer) {
                self.flows.remove(&(l, p));
            }
            if let Some(parent) = s.tcp.parent.and_then(|p| self.sockets.get_mut(&p)) {
                parent.tcp.children.remove(&id);
                parent.tcp.accepted.retain(|&i| i != id);
            }
        }
        self.events.remove(&id);
    }

    pub fn close(&mut self, id: SocketId) {
        let Ok(s) = self.get(id) else { return };
        match s.tcp.state {
            Listen => {
                let children = s.tcp.children.clone();
                for child in children {
                    self.remove(child)
                }
                self.remove(id);
            }
            Idle | SynSent | SynReceived | Dead => self.remove(id),
            _ => {
                let now = self.now;
                let s = self.sockets.get_mut(&id).unwrap();
                s.detached = true;
                s.tcp.expires.get_or_insert(now + 120000);
                let _ = self.shutdown(id, true, true);
            }
        }
    }

    pub fn fail(&mut self, id: SocketId, error: Error) {
        if let Some(s) = self.sockets.get_mut(&id) {
            if s.detached || s.tcp.parent.is_some() {
                self.remove(id);
                return;
            }
            s.error = Some(error);
            if s.kind == Kind::Tcp {
                s.tcp.state = Dead;
            }
            self.schedule(id);
            self.events.insert(id);
        }
    }
}

impl Stack {
    fn segment(&mut self, id: SocketId, seq: u32, flags: u8, len: usize) -> R<()> {
        let s = self.get(id)?;
        let t = &s.tcp;
        let (l, p) = (s.local.unwrap(), s.peer.unwrap());
        let mut b = vec![0; 20];
        b[..2].copy_from_slice(&l.port().to_be_bytes());
        b[2..4].copy_from_slice(&p.port().to_be_bytes());
        b[4..8].copy_from_slice(&seq.to_be_bytes());
        b[8..12].copy_from_slice(&t.rcv.to_be_bytes());
        let syn = flags & SYN != 0;
        if syn {
            b.extend([2, 4]);
            b.extend(((self.config.mtu - if l.is_ipv6() { 60 } else { 40 }) as u16).to_be_bytes());
            if t.state == SynSent || t.sack {
                b.extend([4, 2])
            }
            if t.state == SynSent || t.scale.is_some() {
                b.extend([3, 3, t.local_scale])
            }
        } else if t.sack && !t.gaps.is_empty() && len == 0 {
            b.extend([5, 2 + 8 * t.gaps.len().min(4) as u8]);
            for (&start, data) in t.gaps.iter().take(4) {
                b.extend(start.to_be_bytes());
                b.extend(start.wrapping_add(data.len() as u32).to_be_bytes());
            }
        }
        while b.len() % 4 != 0 {
            b.push(1)
        }
        b[12] = (b.len() as u8) << 2;
        b[13] = flags;
        let win = s.opts.recv_buf.saturating_sub(t.rx.len()) >> if syn { 0 } else { t.local_scale };
        b[14..16].copy_from_slice(&(win.min(65535) as u16).to_be_bytes());
        if len != 0 {
            let off = seq.wrapping_sub(t.una) as usize;
            t.tx.copy_to(off, len, &mut b);
        }
        let check = sum(l.ip(), p.ip(), 6, &b);
        b[16..18].copy_from_slice(&check.to_be_bytes());
        self.emit(l.ip(), p.ip(), 6, s.opts, &b)
    }

    pub(super) fn ack(&mut self, id: SocketId) {
        let Ok(s) = self.get(id) else { return };
        if matches!(s.tcp.state, Idle | Dead | Listen | SynSent) {
            return;
        }
        let pending = self.segment(id, s.tcp.next, ACK, 0).is_err();
        let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
        t.ack_pending = pending;
        if pending {
            t.retry = Some(self.now + 1)
        }
    }

    pub(super) fn pump(&mut self, id: SocketId) {
        for _ in 0..64 {
            let Ok(s) = self.get(id) else { return };
            let t = &s.tcp;
            let seq = t.next;
            let (flags, len) = match t.state {
                SynSent | SynReceived if t.flight.is_empty() => {
                    (if t.state == SynSent { SYN } else { SYN | ACK }, 0)
                }
                Established | CloseWait => {
                    let used = seq.wrapping_sub(t.una) as usize;
                    let left = t.tx.len() - used;
                    let room = t.cwnd.min(t.window).saturating_sub(used);
                    if room == 0 {
                        if t.flight.is_empty() && (left != 0 || s.write_closed) {
                            self.sockets.get_mut(&id).unwrap().tcp.retry = Some(self.now + 1000);
                        }
                        return;
                    }
                    if left == 0 {
                        if !s.write_closed {
                            return;
                        }
                        (FIN | ACK, 0)
                    } else {
                        if !s.opts.nodelay && left < t.mss && used != 0 && !s.write_closed {
                            return;
                        }
                        // PSH marks the end of queued data. A push on every
                        // MSS would prevent the NIC from segmenting a burst.
                        let len = left.min(t.mss).min(room);
                        (if len == left { PSH | ACK } else { ACK }, len)
                    }
                }
                _ => return,
            };
            let result = self.segment(id, seq, flags, len);
            let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
            if result.is_err() {
                t.retry = Some(self.now + 1);
                return;
            }
            let f = Flight {
                seq,
                len,
                flags,
                sent: self.now,
                retransmitted: false,
                sacked: false,
            };
            t.next = f.end();
            t.flight.push_back(f);
            if flags & FIN != 0 {
                t.state = if t.state == CloseWait {
                    LastAck
                } else {
                    FinWait1
                };
            }
        }
        self.sockets.get_mut(&id).unwrap().tcp.retry = Some(self.now + 1);
    }

    fn retransmit(&mut self, id: SocketId, index: usize) {
        let t = &self.sockets[&id].tcp;
        let f = &t.flight[index];
        let result = self.segment(id, f.seq, f.flags, f.len);
        #[cfg(feature = "metrics")]
        if result.is_ok() {
            self.metrics.retransmits = self.metrics.retransmits.saturating_add(1)
        }
        let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
        let f = &mut t.flight[index];
        f.sent = self.now;
        f.retransmitted = true;
        if result.is_err() {
            t.probe = true;
        }
    }

    pub(super) fn tick(&mut self, id: SocketId) {
        let now = self.now;
        let Some(s) = self.sockets.get_mut(&id) else {
            return;
        };
        let t = &mut s.tcp;
        if t.expires.is_some_and(|x| x <= now) {
            if t.state == TimeWait {
                if s.detached {
                    self.remove(id)
                } else {
                    t.state = Dead;
                    self.events.insert(id);
                }
            } else {
                self.fail(id, Error::TimedOut)
            }
            return;
        }
        if t.retry.is_some_and(|x| x <= now) {
            t.retry = None;
            if t.window == 0 && t.active() && t.flight.is_empty() {
                let seq = t.next.wrapping_sub(1);
                let _ = self.segment(id, seq, ACK, 0);
            } else if t.ack_pending {
                self.ack(id)
            }
            self.pump(id);
            return;
        }
        if let Some(f) = t.flight.front() {
            if f.sent + t.rto <= now {
                if t.retries >= 8 {
                    self.fail(id, Error::TimedOut);
                    return;
                }
                t.retries += 1;
                // Linux tcp_init_transfer keeps the initial data window after
                // a single SYN retransmit. Only subsequent losses reduce it.
                if !matches!(t.state, SynSent | SynReceived) || t.retries > 1 {
                    t.loss(s.opts.congestion);
                    t.cwnd = t.mss;
                }
                t.rto = (t.rto * 2).min(60000);
                t.probe = true;
                self.retransmit(id, 0);
            } else {
                t.probe = true;
                let last = t.flight.len() - 1;
                self.retransmit(id, last);
            }
        } else if t.active() && t.keep.is_some_and(|x| x <= now) {
            if t.keep_count >= 9 {
                self.fail(id, Error::TimedOut);
                return;
            }
            t.keep_count += 1;
            t.keep = Some(now + 10000);
            let seq = t.next.wrapping_sub(1);
            let _ = self.segment(id, seq, ACK, 0);
        }
    }

    fn reset(
        &mut self,
        l: SocketAddr,
        p: SocketAddr,
        seq: u32,
        ack: u32,
        flags: u8,
        len: usize,
    ) -> R<()> {
        if flags & RST != 0 {
            return Ok(());
        }
        let mut b = [0; 20];
        b[..2].copy_from_slice(&l.port().to_be_bytes());
        b[2..4].copy_from_slice(&p.port().to_be_bytes());
        b[12] = 0x50;
        if flags & ACK != 0 {
            b[4..8].copy_from_slice(&ack.to_be_bytes());
            b[13] = RST;
        } else {
            let count = len as u32 + (flags & (FIN | SYN)).count_ones();
            b[8..12].copy_from_slice(&seq.wrapping_add(count).to_be_bytes());
            b[13] = RST | ACK;
        }
        let check = sum(l.ip(), p.ip(), 6, &b);
        b[16..18].copy_from_slice(&check.to_be_bytes());
        self.emit(l.ip(), p.ip(), 6, Options::default(), &b)
    }

    pub(super) fn input_tcp(&mut self, interface: u32, f: Frame<'_>) -> R<()> {
        let h = etherparse::TcpHeaderSlice::from_slice(f.body).map_err(|_| Error::Invalid)?;
        if sum(f.src, f.dst, 6, f.body) != 0 || f.dst == Ipv4Addr::BROADCAST {
            return Err(Error::Invalid);
        }
        let opts = PeerOptions::parse(&h.slice()[20..])?;
        let data = &f.body[h.slice().len()..];
        let l = SocketAddr::new(f.dst, h.destination_port());
        let p = SocketAddr::new(f.src, h.source_port());
        let seq = h.sequence_number();
        let ack = h.acknowledgment_number();
        let flags = f.body[13];
        let window = h.window_size() as usize;
        let Some(&id) = self.flows.get(&(l, p)) else {
            let listener = self
                .ports
                .get(&(Kind::Tcp, l.port()))
                .into_iter()
                .flatten()
                .map(|id| (id, &self.sockets[id]))
                .filter(|(_, s)| s.tcp.state == Listen && s.matches(l, p))
                .max_by_key(|(_, s)| !s.local.unwrap().ip().is_unspecified())
                .map(|(&id, _)| id);
            let Some(parent) = listener.filter(|_| flags & (ACK | RST | SYN | FIN) == SYN) else {
                return self.reset(l, p, seq, ack, flags, data.len());
            };
            let s = self.get(parent)?;
            if s.tcp.children.len() >= s.tcp.backlog {
                return Err(Error::NoBuffer);
            }
            let options = s.opts;
            let id = self.open(Kind::Tcp, s.v6)?;
            let mut t = Tcp::start(
                SynReceived,
                self.isn(),
                options.recv_buf,
                self.config.mtu,
                l.is_ipv6(),
            );
            t.parent = Some(parent);
            t.rcv = seq.wrapping_add(1);
            t.negotiate(&opts);
            t.window = window;
            let child = self.get_mut(id)?;
            child.local = Some(l);
            child.peer = Some(p);
            child.opts = options;
            child.tcp = t;
            self.get_mut(parent)?.tcp.children.insert(id);
            self.flows.insert((l, p), id);
            self.pump(id);
            return Ok(());
        };
        let now = self.now;
        let s = self.get_mut(id)?;
        let t = &mut s.tcp;
        if t.state == Dead {
            return self.reset(l, p, seq, ack, flags, data.len());
        }
        if flags & RST != 0 {
            if t.state == SynSent {
                if flags & ACK != 0 && ack == t.next {
                    self.fail(id, Error::Refused)
                }
            } else if seq == t.rcv {
                self.fail(id, Error::Reset)
            }
            return Ok(());
        }
        if t.state == SynReceived && flags & SYN != 0 && seq.wrapping_add(1) == t.rcv {
            if !t.flight.is_empty() {
                self.retransmit(id, 0)
            }
            return Ok(());
        }
        let active_open = t.state == SynSent;
        if active_open {
            if flags & (SYN | ACK) != SYN | ACK || ack != t.next || t.flight.is_empty() {
                return Err(Error::Invalid);
            }
            t.negotiate(&opts);
            t.rcv = seq.wrapping_add(1);
        } else if flags & SYN != 0
            || (seq != t.rcv
                && (seq.wrapping_sub(t.rcv) as usize >= s.opts.recv_buf.saturating_sub(t.rx.len())
                    && t.rcv.wrapping_sub(seq) as usize
                        >= data.len() + usize::from(flags & FIN != 0)))
        {
            self.ack(id);
            return Ok(());
        }
        if flags & ACK == 0 || before(t.next, ack) {
            self.ack(id);
            return Ok(());
        }
        if t.state == SynReceived && (ack != t.next || t.flight.is_empty() || seq != t.rcv) {
            return Ok(());
        }
        let previous = t.window;
        if !before(ack, t.una) {
            t.window = window << if active_open { 0 } else { t.scale.unwrap_or(0) };
        }
        t.keep = s.opts.keepalive_ms.map(|ms| now.saturating_add(ms));
        t.keep_count = 0;
        let mut accepted = None;
        let mut fast = None;
        if before(t.una, ack) {
            t.acknowledge(ack, now, s.opts.congestion);
            match t.state {
                SynSent | SynReceived => {
                    t.state = Established;
                    accepted = t.parent;
                }
                FinWait1 if ack == t.next => {
                    t.state = FinWait2;
                    t.expires = Some(now + 60000);
                }
                Closing if ack == t.next => {
                    t.state = TimeWait;
                    t.expires = Some(now + 60000);
                }
                LastAck if ack == t.next => {
                    if s.detached {
                        self.remove(id);
                        return Ok(());
                    }
                    t.state = Dead;
                }
                _ => {}
            }
        } else if ack == t.una && !t.flight.is_empty() && data.is_empty() && previous == t.window {
            t.duplicates = t.duplicates.saturating_add(1);
            if t.duplicates == 3 {
                fast = Some(0)
            }
        }
        if t.sack && !opts.blocks.is_empty() {
            let mut latest = None;
            for seg in &mut t.flight {
                if opts
                    .blocks
                    .iter()
                    .any(|&(a, b)| !before(seg.seq, a) && !before(b, seg.end()))
                {
                    seg.sacked = true;
                    latest = latest.max(Some(seg.sent));
                }
            }
            if let Some(sent) = latest {
                fast = fast.or_else(|| {
                    t.flight
                        .iter()
                        .position(|f| !f.sacked && f.sent + (t.srtt / 4).max(1) < sent)
                });
            }
        }
        if fast.is_some() && t.recovery.is_none() {
            t.loss(s.opts.congestion)
        }
        if !t.eof && (!data.is_empty() || flags & FIN != 0) {
            t.tos = f.tos();
            t.interface = interface;
            t.ttl = f.ttl();
            t.receive(
                seq.wrapping_add(u32::from(active_open)),
                data,
                flags & FIN != 0,
                s.opts.recv_buf,
                s.read_closed,
                now,
            );
        }
        if let Some(parent) = accepted {
            self.get_mut(parent)?.tcp.accepted.push_back(id);
            self.events.insert(parent);
        }
        if let Some(index) = fast {
            self.retransmit(id, index)
        }
        if active_open || !data.is_empty() || flags & FIN != 0 {
            self.ack(id)
        }
        self.events.insert(id);
        self.pump(id);
        Ok(())
    }
}

impl Tcp {
    fn receive(
        &mut self,
        seq: u32,
        data: &[u8],
        fin: bool,
        capacity: usize,
        discard: bool,
        now: u64,
    ) {
        let win = capacity.saturating_sub(self.rx.len());
        let end = seq.wrapping_add(data.len() as u32);
        if fin && (end.wrapping_sub(self.rcv) as usize) < win {
            self.pending_fin = Some(end)
        }
        let skip = if before(seq, self.rcv) {
            self.rcv.wrapping_sub(seq) as usize
        } else {
            0
        };
        let start = seq.wrapping_add(skip as u32);
        let offset = start.wrapping_sub(self.rcv) as usize;
        if skip < data.len() && offset < win {
            let bytes = &data[skip..data.len().min(skip + win - offset)];
            if offset == 0 {
                if !discard {
                    self.rx.extend(bytes)
                }
                self.rcv = self.rcv.wrapping_add(bytes.len() as u32);
                while let Some((&key, _)) = self.gaps.iter().find(|(k, _)| !before(self.rcv, **k)) {
                    let b = self.gaps.remove(&key).unwrap();
                    let n = self.rcv.wrapping_sub(key) as usize;
                    if n < b.len() {
                        if !discard {
                            self.rx.extend(&b[n..])
                        }
                        self.rcv = self.rcv.wrapping_add((b.len() - n) as u32);
                    }
                }
            } else if self.gaps.len() < 1024
                && self.gaps.values().map(Vec::len).sum::<usize>() + bytes.len() <= win
            {
                self.gaps.insert(start, bytes.to_vec());
            }
        }
        if self.pending_fin == Some(self.rcv) {
            self.eof = true;
            self.rcv = self.rcv.wrapping_add(1);
            self.state = match self.state {
                Established => CloseWait,
                FinWait1 => Closing,
                FinWait2 => {
                    self.expires = Some(now + 60000);
                    TimeWait
                }
                state => state,
            };
        }
    }
}

/// Snapshot. State numbers follow TCP_INFO. Windows and queue sizes are bytes.
#[derive(Debug, Clone, Copy)]
pub struct TcpInfo {
    pub state: u8,
    pub rto_ms: u64,
    pub srtt_ms: u64,
    pub rttvar_ms: u64,
    pub mss: usize,
    pub cwnd: usize,
    pub ssthresh: usize,
    pub unacked: usize,
    pub retransmits: u8,
    pub send_window: usize,
    pub recv_window: usize,
    pub snd_scale: u8,
    pub rcv_scale: u8,
    pub sack: bool,
    pub queued: usize,
}

impl Stack {
    pub fn tcp_info(&self, id: SocketId) -> R<TcpInfo> {
        let s = self.get(id)?;
        if s.kind != Kind::Tcp {
            return Err(Error::Invalid);
        }
        let t = &s.tcp;
        let state = match t.state {
            Established => 1,
            SynSent => 2,
            SynReceived => 3,
            FinWait1 => 4,
            FinWait2 => 5,
            TimeWait => 6,
            Idle | Dead => 7,
            CloseWait => 8,
            LastAck => 9,
            Listen => 10,
            Closing => 11,
        };
        Ok(TcpInfo {
            state,
            rto_ms: t.rto,
            srtt_ms: t.srtt,
            rttvar_ms: t.variation,
            mss: t.mss,
            cwnd: t.cwnd,
            ssthresh: t.threshold,
            unacked: t.flight.len(),
            retransmits: t.retries,
            send_window: t.window,
            recv_window: s.opts.recv_buf.saturating_sub(t.rx.len()),
            snd_scale: t.scale.unwrap_or(0),
            rcv_scale: t.local_scale,
            sack: t.sack,
            queued: t.tx.len(),
        })
    }
}
