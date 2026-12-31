//! TCP sequence space is compared modulo 2^32. Outstanding data never
//! exceeds 2^30 bytes. tx starts at UNA and includes unsent bytes.
#[cfg(feature = "smp")]
use alloc::sync::Arc;

use super::*;

// Keep the estimator and exponential backoff within the same Linux bounds.
const RTO_MIN_MS: u64 = 200;
const RTO_MAX_MS: u64 = 120_000;

const DELACK_MIN_MS: u64 = 40;
const DELACK_MAX_MS: u64 = 200;
const DEFAULT_MSS: usize = 536;
const MIN_RCV_MSS: usize = 88;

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

// A pending ACK with no deadline needs immediate output. If output is
// blocked, the device dequeue will resume it without inflating the ATO.
#[derive(Default)]
struct AckClock {
    deadline: Option<u64>,
    last_recv: u64,
    ato: u64,
    mss: usize,
    smaller: usize,
    window: usize,
    unacked: usize,
    quick: u8,
    pending: bool,
    pushed: bool,
    pushed_twice: bool,
    interactive: bool,
}

impl AckClock {
    fn quickack(&mut self) {
        let count = self.window / (2 * self.mss);
        self.quick = self
            .quick
            .max(if count == 0 { 2 } else { count.min(16) as u8 });
    }

    // The peer's advertised MSS limits our writes. Estimate its actual
    // segment size separately, requiring two samples before lowering it.
    fn measure(&mut self, len: usize, push: bool) {
        let previous = core::mem::take(&mut self.smaller);
        if len >= self.mss {
            self.mss = len;
            self.pushed |= push;
            return;
        } else if len >= DEFAULT_MSS || (len >= MIN_RCV_MSS && !push) {
            self.smaller = len;
            if len == previous {
                self.mss = len;
                return;
            }
        }
        // A short tail counts as PUSHED even without an explicit PSH.
        self.pushed_twice |= self.pushed;
        self.pushed = true;
    }

    fn data(
        &mut self,
        now: u64,
        len: usize,
        push: bool,
        rto: u64,
        srtt: u64,
        window_advances: bool,
    ) -> bool {
        self.measure(len, push);
        let gap = now - self.last_recv;
        self.last_recv = now;
        if self.ato == 0 {
            self.quickack();
            self.ato = DELACK_MIN_MS;
        } else if gap <= DELACK_MIN_MS / 2 {
            self.ato = self.ato / 2 + DELACK_MIN_MS / 2;
        } else if gap < self.ato {
            self.ato = (self.ato / 2 + gap).min(rto).min(DELACK_MAX_MS);
        } else if gap > rto {
            self.quickack();
        }

        self.unacked += len;
        // An ACK waiting for device space must stay immediately eligible.
        let blocked = self.pending && self.deadline.is_none();
        self.pending = true;
        if blocked
            || (self.unacked > self.mss && window_advances)
            || (self.quick != 0 && !self.interactive)
        {
            return true;
        }
        let delay = if srtt == 0 {
            self.ato
        } else {
            self.ato.min(srtt.max(DELACK_MIN_MS))
        };
        let mut deadline = now + delay;
        if let Some(old) = self.deadline {
            if old <= now + delay / 4 {
                return true;
            }
            deadline = deadline.min(old);
        }
        self.deadline = Some(deadline);
        false
    }

    fn sent(&mut self, now: u64, data: bool) {
        if data && now - self.last_recv < self.ato {
            self.interactive = true;
        }
        if self.pending && self.quick != 0 {
            self.quick -= 1;
            if self.quick == 0 {
                self.ato = DELACK_MIN_MS;
            }
        }
        self.unacked = 0;
        self.pending = false;
        self.pushed_twice = false;
        self.pushed = false;
        self.deadline = None;
    }

    fn expired(&mut self, rto: u64) {
        self.deadline = None;
        if self.interactive {
            self.interactive = false;
            self.ato = DELACK_MIN_MS;
        } else {
            self.ato = (self.ato * 2).min(rto).min(DELACK_MAX_MS);
        }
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
    #[cfg(not(feature = "smp"))]
    backlog: usize,
    #[cfg(feature = "smp")]
    backlog: Option<Arc<Backlog>>,
    #[cfg(feature = "smp")]
    reservation: Option<backlog::Reservation>,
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
    ack: AckClock,
    retry_seq: Option<u32>,
    keep_count: u8,
    // RACK compares transmit time first, and sequence order for equal ticks.
    latest: Option<(u64, u32)>,
    rack_rtt: u64,
    reorder_at: Option<u64>,
    min_rtt: Option<u64>,
    stalled_since: Option<u64>,
    user_timeout: u32,
    last_window_seq: Option<u32>,
    recent_gap: Option<u32>,
    timestamp: Option<u32>,
    ts_updated: u64,
}

fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl Tcp {
    // IPv4's total length includes the header. The IPv6 payload length
    // excludes it, so a 64 KiB loopback packet fits without a jumbogram.
    fn path_mss(mtu: usize, v6: bool) -> usize {
        if v6 {
            mtu.clamp(1280, 65575) - 60
        } else {
            mtu.clamp(68, u16::MAX as usize) - 40
        }
    }

    pub fn active(&self) -> bool {
        matches!(self.state, Established | CloseWait)
    }

    pub(super) fn ack_on_read(&self, capacity: usize, copied: usize, read_closed: bool) -> bool {
        let free = capacity.saturating_sub(self.rx.len());
        // Compare with the last advertised right edge, so small reads
        // accumulate and reopening a scaled zero window wakes the peer.
        let units = (free >> self.local_scale).min(u16::MAX as usize);
        let remaining = self.ack.window.saturating_sub(self.ack.unacked);
        let reopened =
            !read_closed && !self.eof && units != 0 && (units << self.local_scale) >= 2 * remaining;
        let drained = self.rx.is_empty()
            && self.gaps.is_empty()
            && (self.ack.pushed_twice || (self.ack.pushed && !self.ack.interactive));
        copied != 0
            && (reopened || (self.ack.pending && (self.ack.unacked > self.ack.mss || drained)))
    }

    fn user_deadline(&self) -> Option<u64> {
        self.stalled_since
            .filter(|_| self.user_timeout != 0)
            .map(|start| start + u64::from(self.user_timeout))
    }

    pub fn deadline(&self, blocked: bool) -> Option<u64> {
        if matches!(self.state, Idle | Listen | Dead) {
            return None;
        }
        // WouldBlock always implies a nonempty output queue. Its next
        // dequeue is the wakeup, while connection lifetime limits still run.
        if blocked {
            return self.expires.into_iter().chain(self.user_deadline()).min();
        }
        let mut due = self
            .retry
            .into_iter()
            .chain(self.ack.deadline)
            .chain(self.expires)
            .chain(self.reorder_at)
            .chain(self.user_deadline())
            .min();
        if let Some(f) = self.flight.front() {
            due = due.into_iter().chain(Some(f.sent + self.rto)).min();
            if !self.probe && self.srtt > 0 && self.active() {
                // A lone full segment can still be waiting for a delayed ACK.
                let delay = if self.flight.len() == 1 && f.len == self.mss {
                    RTO_MIN_MS
                } else {
                    0
                };
                let tlp = self.flight.back().unwrap().sent + (2 * self.srtt).max(20) + delay;
                due = due.into_iter().chain(Some(tlp)).min();
            }
        } else if self.active() {
            due = due.into_iter().chain(self.keep).min();
        }
        due
    }

    fn start(
        state: State,
        seq: u32,
        recv_buf: usize,
        mtu: usize,
        v6: bool,
        interactive: bool,
    ) -> Self {
        let mss = Self::path_mss(mtu, v6);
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
            ack: AckClock {
                interactive,
                mss: mss.min(recv_buf / 2).clamp(MIN_RCV_MSS, DEFAULT_MSS),
                ..Default::default()
            },
            window: 65535,
            ..Self::default()
        }
    }

    fn negotiate(&mut self, opts: &PeerOptions) {
        self.mss = self.mss.min(opts.mss.unwrap_or(DEFAULT_MSS).max(64));
        self.scale = opts.scale;
        if self.scale.is_none() {
            self.local_scale = 0
        }
        self.sack = opts.sack;
        self.timestamp = opts.timestamp;
        if self.timestamp.is_some() {
            self.mss = self.mss.saturating_sub(12).max(1);
        }
        self.ack.mss = self.ack.mss.min(self.mss).max(MIN_RCV_MSS);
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

    fn rack_deadline(&self, flight: &Flight) -> Option<u64> {
        let (sent, end) = self.latest?;
        if flight.sacked
            || flight.len == 0
            || flight.sent > sent
            || (flight.sent == sent && !before(flight.end(), end))
        {
            return None;
        }
        let reorder = if self.duplicates >= 3 {
            0
        } else {
            (self.min_rtt.unwrap_or(self.srtt) / 4).max(1)
        };
        Some(flight.sent + self.rack_rtt + reorder)
    }

    fn update_sack(&mut self, blocks: &[(u32, u32)], now: u64) {
        for f in &mut self.flight {
            if f.sacked
                || !blocks.iter().any(|&(a, b)| {
                    before(a, b)
                        && !before(a, self.una)
                        && !before(self.next, b)
                        && !before(f.seq, a)
                        && !before(b, f.end())
                })
            {
                continue;
            }
            f.sacked = true;
            if self
                .latest
                .is_none_or(|(time, end)| f.sent > time || (time == f.sent && before(end, f.end())))
            {
                self.latest = Some((f.sent, f.end()));
                self.rack_rtt = now.saturating_sub(f.sent).max(1);
            }
        }
        self.reorder_at = self
            .flight
            .iter()
            .filter_map(|f| self.rack_deadline(f))
            .min();
    }

    pub(super) fn timeout(&mut self, value: u32) {
        self.user_timeout = value;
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
                self.min_rtt = Some(self.min_rtt.map_or(r, |old| old.min(r)));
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
        self.stalled_since = (!self.flight.is_empty()).then_some(now);
        if self.latest.is_some_and(|(_, end)| !before(ack, end)) {
            self.latest = None;
            self.reorder_at = None;
        }
        self.duplicates = 0;
        self.probe = false;
        self.retries = 0;
        self.rto = (self.srtt + 4 * self.variation).clamp(RTO_MIN_MS, RTO_MAX_MS);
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
    timestamp: Option<u32>,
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
                (8, 10) => o.timestamp = Some(u32::from_be_bytes(b[2..6].try_into().unwrap())),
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
    /// Linux TCP_QUICKACK reads the live ping-pong mode, not the ACK budget.
    pub fn tcp_quickack(&self, id: SocketId) -> R<bool> {
        let s = self.get(id)?;
        if s.kind != Kind::Tcp {
            return Err(Error::Invalid);
        }
        Ok(!s.tcp.ack.interactive)
    }

    /// Apply TCP_QUICKACK to a scheduled ACK using the same receive-window
    /// and queue-drain checks as a successful read, without consuming bytes.
    pub fn set_tcp_quickack(&mut self, id: SocketId, value: i32) -> R<()> {
        let s = self.get_mut(id)?;
        if s.kind != Kind::Tcp {
            return Err(Error::Invalid);
        }
        let t = &mut s.tcp;
        t.ack.interactive = value == 0;
        if value != 0 && t.active() && t.ack.pending {
            t.ack.pushed = true;
            let send = t.ack_on_read(s.opts.recv_buf, 1, s.read_closed);
            // An even request restores ping-pong only for a scheduled ACK.
            t.ack.interactive = value & 1 == 0;
            if send {
                self.ack(id);
                self.schedule(id);
            }
        }
        Ok(())
    }

    fn start_listener(&mut self, id: SocketId) -> R<u16> {
        let s = self.get(id)?;
        let local = s.local.ok_or(Error::Invalid)?;
        if s.kind != Kind::Tcp || !matches!(s.tcp.state, Idle | Listen) {
            return Err(Error::Invalid);
        }
        let dual = local.ip() == Ipv6Addr::UNSPECIFIED && s.accepts(false);
        for &other in self.listeners.get(&local.port()).into_iter().flatten() {
            let o = &self.sockets[&other];
            if other != id && o.overlaps(local, dual) && !(s.opts.reuse_port && o.opts.reuse_port) {
                return Err(Error::InUse);
            }
        }
        let tcp = &mut self.get_mut(id)?.tcp;
        if tcp.state == Idle {
            tcp.ack.interactive = false;
            tcp.state = Listen;
        }
        Ok(local.port())
    }

    #[cfg(not(feature = "smp"))]
    pub fn listen(&mut self, id: SocketId, backlog: usize) -> R<()> {
        let port = self.start_listener(id)?;
        let s = self.get_mut(id)?;
        s.tcp.backlog = backlog.max(1);
        self.listeners.entry(port).or_default().insert(id);
        Ok(())
    }

    #[cfg(feature = "smp")]
    pub fn listen(&mut self, id: SocketId, backlog: usize) -> R<()> {
        if let Some(existing) = &self.get(id)?.tcp.backlog {
            existing.set_limit(backlog);
            return Ok(());
        }
        self.listen_shared(id, Arc::new(Backlog::new(backlog)))
    }

    /// Install a listener replica without multiplying the accept capacity.
    #[cfg(feature = "smp")]
    pub fn listen_shared(&mut self, id: SocketId, backlog: Arc<Backlog>) -> R<()> {
        let port = self.start_listener(id)?;
        let s = self.get_mut(id)?;
        if s.tcp
            .backlog
            .as_ref()
            .is_some_and(|old| !Arc::ptr_eq(old, &backlog))
        {
            return Err(Error::InUse);
        }
        s.tcp.backlog = Some(backlog);
        self.listeners.entry(port).or_default().insert(id);
        Ok(())
    }

    pub fn accept(&mut self, id: SocketId) -> R<SocketId> {
        let s = self.get_mut(id)?;
        if s.tcp.state != Listen {
            return Err(Error::Invalid);
        }
        let child = s.tcp.accepted.pop_front().ok_or(Error::WouldBlock)?;
        s.tcp.children.remove(&child);
        let child_state = &mut self.get_mut(child)?.tcp;
        child_state.parent = None;
        #[cfg(feature = "smp")]
        {
            child_state.reservation = None;
        }
        Ok(child)
    }

    fn isn(&mut self) -> u32 {
        rand_core::RngCore::next_u32(&mut self.sequences)
    }

    pub(super) fn connect_tcp(&mut self, id: SocketId, src: IpAddr, peer: SocketAddr) -> R<()> {
        let tcp = &self.get(id)?.tcp;
        if tcp.state != Idle || peer.port() == 0 {
            return Err(Error::Invalid);
        }
        let interactive = tcp.ack.interactive;
        let local = self.source(id, src)?;
        if self.flows.contains_key(&(local, peer)) {
            return Err(Error::InUse);
        }
        let t = Tcp::start(
            SynSent,
            self.isn(),
            self.config.socket_buffer_bytes.saturating_sub(1),
            self.path_mtu(local.ip(), peer.ip()),
            src.is_ipv6(),
            interactive,
        );
        let s = self.get_mut(id)?;
        s.local = Some(local);
        s.peer = Some(peer);
        s.tcp = t;
        s.tcp.timeout(s.opts.user_timeout_ms);
        self.flows.insert((local, peer), id);
        #[cfg(feature = "metrics")]
        {
            self.snmp.tcp_active_opens += 1;
        }
        self.pump(id);
        self.schedule(id);
        self.get(id)?.error.map_or(Ok(()), Err)
    }

    pub(super) fn abort_open(&mut self, id: SocketId) {
        if let Some(s) = self.sockets.get_mut(&id)
            && s.tcp.state == SynSent
        {
            if let (Some(local), Some(peer)) = (s.local, s.peer.take()) {
                self.flows.remove(&(local, peer));
            }
            #[cfg(feature = "metrics")]
            {
                self.snmp.tcp_attempt_fails += 1;
            }
            self.blocked_tcp.remove(&id);
            s.tcp = Tcp::default();
            self.schedule(id);
            self.events.insert(id);
        }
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
        self.get(id)?.error.map_or(Ok(len), Err)
    }

    pub(super) fn unlink_tcp(&mut self, id: SocketId, s: &Socket) {
        if s.kind == Kind::Tcp {
            #[cfg(feature = "metrics")]
            self.snmp.closed(s.tcp.state);
            if let Some(local) = s.local
                && let Some(ids) = self.listeners.get_mut(&local.port())
            {
                ids.remove(&id);
                if ids.is_empty() {
                    self.listeners.remove(&local.port());
                }
            }
            if let (Some(l), Some(p)) = (s.local, s.peer) {
                self.flows.remove(&(l, p));
            }
            if let Some(parent) = s.tcp.parent.and_then(|p| self.sockets.get_mut(&p)) {
                parent.tcp.children.remove(&id);
                parent.tcp.accepted.retain(|&i| i != id);
            }
        }
    }

    /// Returns whether a write shutdown still has data or a FIN to acknowledge.
    pub fn tcp_close_pending(&self, id: SocketId) -> bool {
        self.get(id).is_ok_and(|s| {
            s.write_closed
                && matches!(
                    s.tcp.state,
                    Established | CloseWait | FinWait1 | Closing | LastAck
                )
        })
    }

    /// Aborts a connected TCP stream on final close with zero linger.
    /// An explicit write shutdown has already committed to orderly close.
    pub fn abort_tcp(&mut self, id: SocketId) {
        if let Ok(s) = self.get(id)
            && !s.write_closed
            && matches!(s.tcp.state, Established | CloseWait)
            && let (Some(local), Some(peer)) = (s.local, s.peer)
        {
            let _ = self.reset(local, peer, 0, s.tcp.next, ACK, 0);
            self.remove(id);
        } else {
            self.close(id);
        }
    }

    pub(super) fn close_tcp(&mut self, id: SocketId) {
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

    pub(super) fn fail_tcp(&mut self, id: SocketId, error: Error) {
        if let Some(s) = self.sockets.get_mut(&id) {
            if s.detached || s.tcp.parent.is_some() {
                self.remove(id);
                return;
            }
            self.blocked_tcp.remove(&id);
            s.error = Some(error);
            #[cfg(feature = "metrics")]
            self.snmp.closed(s.tcp.state);
            s.tcp.state = Dead;
            // Keep readable in-order bytes, but release all references to
            // shared writes and out-of-order data before waking waiters.
            s.tcp.tx = Default::default();
            s.tcp.flight = VecDeque::new();
            s.tcp.gaps.clear();
            self.schedule(id);
            self.requests.notify(id);
            self.events.insert(id);
        }
    }
}

impl Stack {
    pub(super) fn resume_tcp(&mut self, id: SocketId) {
        self.sockets.get_mut(&id).unwrap().tcp.retry = Some(self.now);
        self.schedule(id);
    }

    fn segment(&mut self, id: SocketId, seq: u32, flags: u8, len: usize) -> bool {
        let s = &self.sockets[&id];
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
            let mss = Tcp::path_mss(self.path_mtu(l.ip(), p.ip()), l.is_ipv6());
            b.extend((mss as u16).to_be_bytes());
            let ts = t.state == SynSent || t.timestamp.is_some();
            if t.state == SynSent || t.sack {
                if !ts {
                    b.extend([1, 1]);
                }
                b.extend([4, 2])
            } else if ts {
                b.extend([1, 1]);
            }
            if ts {
                b.extend([8, 10]);
                b.extend((self.now as u32).to_be_bytes());
                b.extend(t.timestamp.unwrap_or_default().to_be_bytes());
            }
            if t.state == SynSent || t.scale.is_some() {
                b.extend([1, 3, 3, t.local_scale])
            }
        } else if let Some(echo) = t.timestamp {
            b.extend([1, 1, 8, 10]);
            b.extend((self.now as u32).to_be_bytes());
            b.extend(echo.to_be_bytes());
        }
        if !syn && t.sack && !t.gaps.is_empty() && len == 0 {
            let count = t.gaps.len().min((60 - b.len() - 4) / 8);
            b.extend([1, 1, 5, 2 + 8 * count as u8]);
            let recent = t.recent_gap.and_then(|key| t.gaps.get_key_value(&key));
            for (&start, data) in recent
                .into_iter()
                .chain(t.gaps.iter().filter(|(key, _)| Some(**key) != t.recent_gap))
                .take(count)
            {
                b.extend(start.to_be_bytes());
                b.extend(start.wrapping_add(data.len() as u32).to_be_bytes());
            }
        }
        while b.len() % 4 != 0 {
            b.push(1)
        }
        b[12] = (b.len() as u8) << 2;
        b[13] = flags;
        let scale = if syn { 0 } else { t.local_scale };
        let win = (s.opts.recv_buf.saturating_sub(t.rx.len()) >> scale).min(u16::MAX as usize);
        b[14..16].copy_from_slice(&(win as u16).to_be_bytes());
        if len != 0 {
            let off = seq.wrapping_sub(t.una) as usize;
            t.tx.copy_to(off, len, &mut b);
        }
        let check = sum(l.ip(), p.ip(), 6, &b);
        b[16..18].copy_from_slice(&check.to_be_bytes());
        let new_segment = seq == t.next || (len == 0 && flags & (FIN | SYN) == 0);
        match self.emit(l.ip(), p.ip(), 6, s.opts, &b) {
            Ok(()) => {
                if flags & ACK != 0 {
                    let ack = &mut self.sockets.get_mut(&id).unwrap().tcp.ack;
                    ack.window = win << scale;
                    ack.sent(self.now, len != 0 && new_segment);
                }
            }
            Err(Error::WouldBlock) => {
                self.blocked_tcp.insert(id);
                return false;
            }
            // NoBuffer means the whole packet exceeds the configured queue
            // even when empty. Draining the device cannot fix that.
            Err(error) => {
                self.fail_tcp(id, error);
                return false;
            }
        }
        #[cfg(feature = "metrics")]
        if new_segment {
            self.snmp.tcp_out_segs += 1;
        }
        true
    }

    pub(super) fn ack(&mut self, id: SocketId) {
        let Ok(s) = self.get(id) else { return };
        if matches!(s.tcp.state, Idle | Dead | Listen | SynSent) {
            return;
        }
        let seq = s.tcp.next;
        let ack = &mut self.sockets.get_mut(&id).unwrap().tcp.ack;
        ack.pending = true;
        ack.deadline = None;
        self.segment(id, seq, ACK, 0);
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
                            let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
                            t.stalled_since.get_or_insert(self.now);
                            t.retry = Some(self.now + 1000);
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
            if self.blocked_tcp.contains(&id) || !self.segment(id, seq, flags, len) {
                if self.blocked_tcp.contains(&id) {
                    self.sockets
                        .get_mut(&id)
                        .unwrap()
                        .tcp
                        .stalled_since
                        .get_or_insert(self.now);
                }
                return;
            }
            let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
            let f = Flight {
                seq,
                len,
                flags,
                sent: self.now,
                retransmitted: false,
                sacked: false,
            };
            t.stalled_since.get_or_insert(self.now);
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
        self.sockets.get_mut(&id).unwrap().tcp.retry = Some(self.now);
    }

    pub(super) fn outstanding(&self, id: SocketId, seq: u32) -> bool {
        let t = &self.sockets[&id].tcp;
        !before(seq, t.una) && before(seq, t.next)
    }

    /// A smaller path MTU changes segment boundaries, never sequence space
    /// or ownership of queued bytes. Rebuild flight metadata from the retained
    /// data and push the first outstanding range immediately.
    pub(super) fn resegment(&mut self, id: SocketId) {
        let s = &self.sockets[&id];
        let local = s.local.unwrap().ip();
        let mtu = self.path_mtu(local, s.peer.unwrap().ip());
        let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
        let mss = Tcp::path_mss(mtu, local.is_ipv6())
            .saturating_sub(if t.timestamp.is_some() { 12 } else { 0 })
            .max(1);
        if mss >= t.mss {
            return;
        }
        t.mss = mss;
        let mut flight = VecDeque::new();
        for mut f in t.flight.drain(..) {
            while f.len > mss {
                flight.push_back(Flight {
                    seq: f.seq,
                    len: mss,
                    flags: f.flags & !(FIN | PSH),
                    sent: f.sent,
                    retransmitted: f.retransmitted,
                    sacked: f.sacked,
                });
                f.seq = f.seq.wrapping_add(mss as u32);
                f.len -= mss;
            }
            flight.push_back(f);
        }
        t.flight = flight;
        if let Some(index) = t.flight.iter().position(|f| !f.sacked) {
            self.retransmit(id, index);
        }
        self.schedule(id);
    }

    fn retransmit(&mut self, id: SocketId, index: usize) -> bool {
        let t = &self.sockets[&id].tcp;
        let f = &t.flight[index];
        let seq = f.seq;
        if !self.segment(id, seq, f.flags, f.len) {
            if self.blocked_tcp.contains(&id) {
                self.sockets.get_mut(&id).unwrap().tcp.retry_seq = Some(seq);
            }
            return false;
        }
        #[cfg(feature = "metrics")]
        {
            self.metrics.retransmits = self.metrics.retransmits.saturating_add(1)
        }
        let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
        let f = &mut t.flight[index];
        f.sent = self.now;
        f.retransmitted = true;
        t.retry_seq = None;
        true
    }

    pub(super) fn tick(&mut self, id: SocketId) {
        let now = self.now;
        let Some(s) = self.sockets.get_mut(&id) else {
            return;
        };
        let t = &mut s.tcp;
        if t.user_deadline().is_some_and(|at| at <= now) {
            self.fail(id, Error::TimedOut);
            return;
        }
        if t.expires.is_some_and(|x| x <= now) {
            if t.state == TimeWait {
                if s.detached {
                    self.remove(id)
                } else {
                    t.state = Dead;
                    self.requests.notify(id);
                    self.events.insert(id);
                }
            } else {
                self.fail(id, Error::TimedOut)
            }
            return;
        }
        if t.ack.deadline.is_some_and(|at| at <= now) {
            t.ack.expired(t.rto);
        }
        if t.ack.pending && t.ack.deadline.is_none() {
            self.ack(id);
            return;
        }
        if t.reorder_at.is_some_and(|at| at <= now) {
            let index = t
                .flight
                .iter()
                .position(|f| t.rack_deadline(f).is_some_and(|at| at <= now));
            t.reorder_at = None;
            if let Some(index) = index {
                if t.recovery.is_none() {
                    t.loss(s.opts.congestion);
                }
                if !self.retransmit(id, index) {
                    return;
                }
                let t = &mut self.sockets.get_mut(&id).unwrap().tcp;
                t.reorder_at = t.flight.iter().filter_map(|f| t.rack_deadline(f)).min();
            }
            return;
        }
        // An RTO that ran into a full queue is still due. Commit its
        // backoff exactly once, when the retransmission actually leaves.
        if t.flight.front().is_some_and(|f| f.sent + t.rto <= now) {
            if t.retries >= 8 {
                self.fail(id, Error::TimedOut);
                return;
            }
            if !self.retransmit(id, 0) {
                return;
            }
            let s = self.sockets.get_mut(&id).unwrap();
            let t = &mut s.tcp;
            t.retries += 1;
            // Linux tcp_init_transfer keeps the initial data window after
            // a single SYN retransmit. Only subsequent losses reduce it.
            if !matches!(t.state, SynSent | SynReceived) || t.retries > 1 {
                t.loss(s.opts.congestion);
                t.cwnd = t.mss;
            }
            t.rto = (t.rto * 2).min(RTO_MAX_MS);
            t.probe = true;
            return;
        }
        if t.retry.is_some_and(|x| x <= now) {
            t.retry = None;
            if let Some(seq) = t.retry_seq.take()
                && let Some(index) = t.flight.iter().position(|f| f.seq == seq && !f.sacked)
            {
                self.retransmit(id, index);
            } else if t.window == 0 && t.active() && t.flight.is_empty() {
                let seq = t.next.wrapping_sub(1);
                self.segment(id, seq, ACK, 0);
            }
            self.pump(id);
            return;
        }
        if !t.flight.is_empty() {
            t.probe = true;
            let last = t.flight.len() - 1;
            self.retransmit(id, last);
        } else if t.active() && t.keep.is_some_and(|x| x <= now) {
            if t.keep_count >= s.opts.keep_probes {
                self.fail(id, Error::TimedOut);
                return;
            }
            t.stalled_since.get_or_insert(now);
            let seq = t.next.wrapping_sub(1);
            if !self.segment(id, seq, ACK, 0) {
                return;
            }
            let s = self.sockets.get_mut(&id).unwrap();
            let t = &mut s.tcp;
            t.keep_count += 1;
            t.keep = Some(now.saturating_add(s.opts.keep_interval_ms));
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
        self.emit(l.ip(), p.ip(), 6, Options::default(), &b)?;
        #[cfg(feature = "metrics")]
        {
            self.snmp.tcp_out_segs += 1;
            self.snmp.tcp_out_rsts += 1;
        }
        Ok(())
    }

    pub(super) fn input_tcp(&mut self, interface: u32, f: Frame<'_>) -> R<()> {
        let h = etherparse::TcpHeaderSlice::from_slice(f.body).map_err(|_| Error::Invalid)?;
        if sum(f.src, f.dst, 6, f.body) != 0 {
            #[cfg(feature = "metrics")]
            {
                self.snmp.tcp_in_csum_errors += 1;
            }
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
                .listeners
                .get(&l.port())
                .into_iter()
                .flatten()
                .map(|id| (id, &self.sockets[id]))
                .filter(|(_, s)| s.tcp.state == Listen && s.matches(l, p))
                .max_by_key(|(id, s)| {
                    (
                        !s.local.unwrap().ip().is_unspecified(),
                        s.v6 == l.is_ipv6(),
                        self.affinity(**id, l, p),
                    )
                })
                .map(|(&id, _)| id);
            let Some(parent) = listener.filter(|_| flags & (ACK | RST | SYN | FIN) == SYN) else {
                return self.reset(l, p, seq, ack, flags, data.len());
            };
            let s = self.get(parent)?;
            #[cfg(not(feature = "smp"))]
            if s.tcp.children.len() >= s.tcp.backlog {
                return Err(Error::NoBuffer);
            }
            #[cfg(feature = "smp")]
            let reservation = s.tcp.backlog.as_ref().ok_or(Error::Invalid)?.reserve()?;
            let options = s.opts;
            let interactive = s.tcp.ack.interactive;
            let id = self.open(Kind::Tcp, s.v6)?;
            let mut t = Tcp::start(
                SynReceived,
                self.isn(),
                self.config.socket_buffer_bytes.saturating_sub(1),
                self.path_mtu(l.ip(), p.ip()),
                l.is_ipv6(),
                interactive,
            );
            t.parent = Some(parent);
            #[cfg(feature = "smp")]
            {
                t.reservation = Some(reservation);
            }
            t.rcv = seq.wrapping_add(1);
            t.negotiate(&opts);
            t.ts_updated = self.now;
            t.window = window;
            let child = self.get_mut(id)?;
            child.local = Some(l);
            child.peer = Some(p);
            child.opts = options;
            child.tcp = t;
            child.tcp.timeout(options.user_timeout_ms);
            self.get_mut(parent)?.tcp.children.insert(id);
            self.flows.insert((l, p), id);
            self.ports
                .entry((Kind::Tcp, l.port()))
                .or_default()
                .insert(id);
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
            } else if t.state != TimeWait {
                if seq == t.rcv {
                    self.fail(id, Error::Reset)
                } else if (seq.wrapping_sub(t.rcv) as usize)
                    < s.opts.recv_buf.saturating_sub(t.rx.len())
                {
                    self.ack(id);
                }
            }
            return Ok(());
        }
        if t.state == SynReceived && flags & SYN != 0 && seq.wrapping_add(1) == t.rcv {
            if !t.flight.is_empty() {
                self.retransmit(id, 0);
            }
            return Ok(());
        }
        let active_open = t.state == SynSent;
        if active_open {
            if flags & (SYN | ACK) != SYN | ACK || ack != t.next || t.flight.is_empty() {
                return Err(Error::Invalid);
            }
            t.negotiate(&opts);
            t.ts_updated = now;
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
        if let (Some(recent), Some(ts)) = (t.timestamp, opts.timestamp) {
            // RFC 7323 PAWS. A stale timestamp cannot advance the receive
            // window, but cached values expire after 24 idle days.
            if before(ts, recent) && now.saturating_sub(t.ts_updated) < 24 * 86_400_000 {
                self.ack(id);
                return Ok(());
            }
            if !before(t.rcv, seq) {
                t.timestamp = Some(ts);
                t.ts_updated = now;
            }
        }
        // A half-open flow uses the listener's SYN settings for negotiation.
        // Freeze its independent options on the final, validated ACK, before
        // processing any data carried on that segment.
        let s = if t.state == SynReceived {
            let parent = t.parent.ok_or(Error::Invalid)?;
            let inherited = self.get(parent)?.opts;
            let child = self.get_mut(id)?;
            // The ingress device was selected by the original request.
            #[cfg(feature = "socket")]
            let interface = child.opts.socket.bound_interface;
            child.opts = inherited;
            #[cfg(feature = "socket")]
            {
                child.opts.socket.bound_interface = interface;
            }
            child.tcp.timeout(inherited.user_timeout_ms);
            child
        } else {
            s
        };
        let t = &mut s.tcp;
        let previous = t.window;
        let advertised = window << if active_open { 0 } else { t.scale.unwrap_or(0) };
        if !before(ack, t.una)
            && (before(t.una, ack)
                || t.last_window_seq.is_none_or(|last| {
                    before(last, seq) || (last == seq && advertised >= t.window)
                }))
        {
            t.window = advertised;
            t.last_window_seq = Some(seq);
        }
        if t.flight.is_empty() && t.window != 0 {
            t.stalled_since = None;
        }
        t.keep = s
            .opts
            .keepalive
            .then(|| now.saturating_add(s.opts.keep_idle_ms));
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
        if t.sack && (!opts.blocks.is_empty() || t.latest.is_some()) {
            t.update_sack(&opts.blocks, now);
            if fast.is_some() {
                fast = t.flight.iter().position(|seg| !seg.sacked);
            }
        }
        if fast.is_some() && t.recovery.is_none() {
            t.loss(s.opts.congestion)
        }
        let mut ack_now = active_open || !data.is_empty() || flags & FIN != 0;
        // A pre-connect ping-pong hint lets the first write carry the
        // handshake ACK (tcp_rcv_synsent_state_process).
        if active_open && t.ack.interactive && data.is_empty() && flags & FIN == 0 {
            t.ack.interactive = false;
            t.ack.quickack();
            t.ack.ato = DELACK_MIN_MS;
            t.ack.last_recv = now;
            t.ack.pending = true;
            t.ack.deadline = Some(now + DELACK_MAX_MS);
            ack_now = false;
        }
        if !t.eof && (!data.is_empty() || flags & FIN != 0) {
            let in_order = seq == t.rcv && t.gaps.is_empty();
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
            let free = s.opts.recv_buf.saturating_sub(t.rx.len());
            if !in_order {
                t.ack.quickack();
                t.ack.interactive = false;
                t.ack.ato = DELACK_MIN_MS;
            } else if !active_open
                && flags & FIN == 0
                && !data.is_empty()
                && t.rcv == seq.wrapping_add(data.len() as u32)
            {
                let units = (free >> t.local_scale).min(u16::MAX as usize);
                let advances = t.rx.is_empty() || (units << t.local_scale) >= t.ack.window;
                ack_now = t
                    .ack
                    .data(now, data.len(), flags & PSH != 0, t.rto, t.srtt, advances);
            }
        }
        if let Some(parent) = accepted {
            #[cfg(feature = "metrics")]
            {
                self.snmp.tcp_passive_opens += 1;
            }
            self.get_mut(parent)?.tcp.accepted.push_back(id);
            self.requests.notify(parent);
            self.events.insert(parent);
        }
        if let Some(index) = fast {
            self.retransmit(id, index);
        }
        if ack_now {
            self.ack(id)
        }
        self.requests.notify(id);
        self.events.insert(id);
        self.pump(id);
        Ok(())
    }
}

impl Tcp {
    // All offsets are measured from RCV.NXT so that a range crossing the
    // u32 wrap point is ordered like any other range. Preserve the bytes from
    // the first arrival and merge adjacent SACK ranges on both sides.
    fn insert_gap(&mut self, start: u32, data: &[u8]) {
        let at = start.wrapping_sub(self.rcv) as usize;
        let end = at + data.len();
        let mut left = at;
        let mut right = end;
        let mut overlaps = Vec::new();
        for (&key, old) in &self.gaps {
            let a = key.wrapping_sub(self.rcv) as usize;
            let b = a + old.len();
            if b < at || a > end {
                continue;
            }
            if a <= at && b >= end {
                self.recent_gap = Some(key);
                return;
            }
            overlaps.push(key);
            left = left.min(a);
            right = right.max(b);
        }
        if overlaps.is_empty() && self.gaps.len() >= 1024 {
            return;
        }
        let mut merged = vec![0; right - left];
        merged[at - left..end - left].copy_from_slice(data);
        for key in overlaps {
            let old = self.gaps.remove(&key).unwrap();
            let begin = key.wrapping_sub(self.rcv) as usize - left;
            merged[begin..begin + old.len()].copy_from_slice(&old);
        }
        let key = self.rcv.wrapping_add(left as u32);
        self.gaps.insert(key, merged);
        self.recent_gap = Some(key);
    }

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
            } else {
                self.insert_gap(start, bytes);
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
