//! Single-owner IP engine. The caller supplies monotonic milliseconds and
//! delivers only locally addressed packets. Events are coalesced hints.
#![no_std]
extern crate alloc;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    vec,
    vec::Vec,
};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub mod addr;
#[cfg(feature = "dhcpv4")]
pub mod dhcpv4;
#[cfg(feature = "dns")]
pub mod dns;
#[cfg(feature = "ethernet")]
pub mod ethernet;
mod multicast;
#[cfg(feature = "ethernet")]
pub mod neighbor;
pub mod route;
#[cfg(feature = "ipv6")]
mod slaac;
#[cfg(feature = "ipv6")]
pub use slaac::Slaac;
#[cfg(feature = "smp")]
mod backlog;
#[cfg(feature = "smp")]
pub use backlog::Backlog;
mod icmp_error;
mod request;
#[cfg(feature = "metrics")]
mod snmp;
#[cfg(feature = "metrics")]
pub use snmp::{SnmpStats, UdpFanout};
#[cfg(feature = "tcp")]
mod send;
#[cfg(feature = "tcp")]
mod tcp;
mod wire;
pub use icmp_error::{ExtendedError, quoted_flow};
pub use request::*;
#[cfg(feature = "tcp")]
pub use tcp::TcpInfo;
#[cfg(feature = "tcp")]
use tcp::{State, Tcp};
pub use wire::fragmented;
use wire::{Frame, sum, word};

pub type SocketId = u64;
pub type R<T> = Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    MessageTooLong,
    WouldBlock,
    InUse,
    NotConnected,
    Refused,
    Reset,
    TimedOut,
    NoBuffer,
    Unsupported,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Kind {
    Tcp,
    Udp,
    Raw(u8),
    /// Echo datagram. The local port is the kernel-owned identifier.
    Ping(u8),
}

#[derive(Debug, Clone)]
pub struct Config {
    pub mtu: usize,
    pub seed: u64,
    pub sockets: usize,
    pub queue: usize,
    pub reassemblies: usize,
    /// Maximum payload bytes held by incomplete IP datagrams.
    pub fragment_bytes: usize,
    /// Per-socket send/receive ceiling. This also limits the advertised scale.
    pub socket_buffer_bytes: usize,
    /// Maximum bytes retained in outgoing IP packets.
    pub output_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mtu: 1500,
            seed: 1,
            sockets: 4096,
            queue: 1024,
            reassemblies: 32,
            fragment_bytes: 2 * 1024 * 1024,
            socket_buffer_bytes: 16 * 1024 * 1024,
            output_bytes: 4 * 1024 * 1024,
        }
    }
}

#[cfg(feature = "tcp")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Congestion {
    Reno,
    Cubic,
}

/// Additional endpoint policy for hosts with a sockets API. These values
/// travel with a passive open, without requiring a waiter or an OS clock.
#[cfg(feature = "socket")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketPolicy {
    pub send_timeout: core::time::Duration,
    pub receive_timeout: core::time::Duration,
    pub bound_interface: Option<route::InterfaceId>,
    pub broadcast: bool,
    pub linger: bool,
    pub linger_secs: u32,
    pub ipv4_packet_info: bool,
    pub ipv4_ttl: bool,
    pub ipv4_tos: bool,
    pub ipv6_packet_info: bool,
    pub ipv6_hop_limit: bool,
    pub ipv6_traffic_class: bool,
    pub timestamp: bool,
}

#[derive(Clone, Debug, Copy)]
pub struct Options {
    pub v6_only: bool,
    pub reuse_addr: bool,
    pub reuse_port: bool,
    #[cfg(feature = "tcp")]
    pub nodelay: bool,
    pub ttl: u8,
    pub tos: u8,
    pub pmtudisc: u8,
    pub recv_errors: bool,
    pub recv_errors_v6: bool,
    #[cfg(feature = "socket")]
    pub socket: SocketPolicy,
    pub recv_buf: usize,
    pub send_buf: usize,
    #[cfg(feature = "tcp")]
    pub keepalive: bool,
    #[cfg(feature = "tcp")]
    pub keep_idle_ms: u64,
    #[cfg(feature = "tcp")]
    pub congestion: Congestion,
    #[cfg(feature = "tcp")]
    pub keep_interval_ms: u64,
    #[cfg(feature = "tcp")]
    pub keep_probes: u8,
    #[cfg(feature = "tcp")]
    pub user_timeout_ms: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            v6_only: !cfg!(feature = "ipv4"),
            reuse_addr: false,
            reuse_port: false,
            #[cfg(feature = "tcp")]
            nodelay: false,
            ttl: 64,
            tos: 0,
            pmtudisc: 0,
            recv_errors: false,
            recv_errors_v6: false,
            #[cfg(feature = "socket")]
            socket: SocketPolicy::default(),
            recv_buf: 262144,
            send_buf: 262144,
            #[cfg(feature = "tcp")]
            keepalive: false,
            #[cfg(feature = "tcp")]
            keep_idle_ms: 7_200_000,
            #[cfg(feature = "tcp")]
            congestion: Congestion::Cubic,
            #[cfg(feature = "tcp")]
            keep_interval_ms: 75_000,
            #[cfg(feature = "tcp")]
            keep_probes: 9,
            #[cfg(feature = "tcp")]
            user_timeout_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Received {
    pub len: usize,
    pub interface: u32,
    pub ttl: u8,
    pub tos: u8,
    pub total: usize,
    pub src: SocketAddr,
    pub dst: SocketAddr,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Ready {
    pub readable: bool,
    pub writable: bool,
    pub connected: bool,
    /// The local receive side was shut down or has seen the peer's FIN.
    pub read_closed: bool,
    /// Both directions have shut down, or the transport has terminated.
    pub closed: bool,
    pub error: Option<Error>,
    pub error_queue: bool,
}

struct Socket {
    kind: Kind,
    v6: bool,
    local: Option<SocketAddr>,
    peer: Option<SocketAddr>,
    opts: Options,
    error: Option<Error>,
    errors: VecDeque<ExtendedError>,
    read_closed: bool,
    write_closed: bool,
    #[cfg(feature = "tcp")]
    detached: bool,
    #[cfg(feature = "tcp")]
    scheduled: Option<u64>,
    packets: VecDeque<(Received, Vec<u8>)>,
    bytes: usize,
    #[cfg(feature = "tcp")]
    tcp: Tcp,
}

impl Socket {
    fn can_reuse_addr(&self) -> bool {
        #[cfg(feature = "tcp")]
        if self.kind == Kind::Tcp && self.tcp.state != State::Listen {
            return true;
        }
        self.kind == Kind::Udp
    }

    fn new(kind: Kind, v6: bool) -> Self {
        Self {
            kind,
            v6,
            local: None,
            peer: None,
            opts: Options::default(),
            error: None,
            errors: VecDeque::new(),
            read_closed: false,
            write_closed: false,
            #[cfg(feature = "tcp")]
            detached: false,
            #[cfg(feature = "tcp")]
            scheduled: None,
            packets: VecDeque::new(),
            bytes: 0,
            #[cfg(feature = "tcp")]
            tcp: Tcp::default(),
        }
    }

    // Keep wire tuples canonical for flow lookup. Only the socket-facing
    // boundary converts IPv4 to IPv4-mapped IPv6.
    fn present(&self, addr: SocketAddr) -> SocketAddr {
        match addr {
            SocketAddr::V4(a) if self.v6 => {
                SocketAddr::new(a.ip().to_ipv6_mapped().into(), a.port())
            }
            _ => addr,
        }
    }

    fn accepts(&self, v6: bool) -> bool {
        self.v6 == v6
            || (self.v6
                && !self.opts.v6_only
                && cfg!(feature = "ipv4")
                && !matches!(self.kind, Kind::Raw(_) | Kind::Ping(_)))
    }

    fn canonical(&self, addr: SocketAddr) -> R<SocketAddr> {
        let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        if !self.accepts(addr.is_ipv6()) {
            return Err(Error::Invalid);
        }
        Ok(addr)
    }

    fn overlaps(&self, addr: SocketAddr, dual: bool) -> bool {
        self.local.is_some_and(|a| {
            let overlap = addr.is_ipv6() == a.is_ipv6()
                || dual
                || (a.ip() == Ipv6Addr::UNSPECIFIED && self.accepts(false));
            overlap
                && (a.ip() == addr.ip() || a.ip().is_unspecified() || addr.ip().is_unspecified())
        })
    }

    fn matches(&self, dst: SocketAddr, src: SocketAddr) -> bool {
        self.accepts(dst.is_ipv6())
            && self.local.is_some_and(|l| {
                l.port() == dst.port() && (l.ip().is_unspecified() || l.ip() == dst.ip())
            })
            && self.peer.is_none_or(|p| p == src)
    }
}

/// Per-stack counters. No cross-core synchronization is required.
#[cfg(feature = "metrics")]
#[derive(Clone, Copy, Default, Debug)]
pub struct Metrics {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rejected: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub retransmits: u64,
    pub tx_backpressure: u64,
    pub gro_packets: u64,
    pub gro_batches: u64,
}

pub struct Stack {
    #[cfg(feature = "metrics")]
    snmp: SnmpStats,
    #[cfg(feature = "tcp")]
    sequences: rand_chacha::ChaCha20Rng,
    #[cfg(feature = "metrics")]
    metrics: Metrics,
    config: Config,
    next: SocketId,
    now: u64,
    ip_id: u32,
    loopback_mtu: usize,
    paths: BTreeMap<(IpAddr, IpAddr), (usize, u64)>,
    port: u16,
    // Keep leaf nodes small even when only one socket exists. A new map
    // otherwise allocates space for a full node of transport control blocks.
    sockets: BTreeMap<SocketId, Box<Socket>>,
    ports: BTreeMap<(Kind, u16), BTreeSet<SocketId>>,
    legacy: BTreeMap<(u32, bool), u64>,
    groups: BTreeMap<(u32, IpAddr), multicast::Group>,
    raw: BTreeMap<u8, BTreeSet<SocketId>>,
    #[cfg(feature = "tcp")]
    flows: BTreeMap<(SocketAddr, SocketAddr), SocketId>,
    #[cfg(feature = "tcp")]
    listeners: BTreeMap<u16, BTreeSet<SocketId>>,
    out: VecDeque<Vec<u8>>,
    output_bytes: usize,
    blocked_writers: BTreeSet<SocketId>,
    events: BTreeSet<SocketId>,
    fragments: BTreeMap<(u32, IpAddr, IpAddr, u8, u32), wire::Fragments>,
    requests: request::Queue,
    #[cfg(feature = "tcp")]
    timers: BTreeSet<(u64, SocketId)>,
    #[cfg(feature = "tcp")]
    blocked_tcp: BTreeSet<SocketId>,
    prefer_requests: bool,
}

impl Stack {
    pub fn new(mut config: Config) -> Self {
        config.mtu = config.mtu.clamp(128, 65535);
        config.socket_buffer_bytes = config.socket_buffer_bytes.clamp(1, 1 << 30);
        Self {
            #[cfg(feature = "tcp")]
            sequences: rand_core::SeedableRng::seed_from_u64(config.seed),
            #[cfg(feature = "metrics")]
            metrics: Metrics::default(),
            #[cfg(feature = "metrics")]
            snmp: SnmpStats::default(),
            next: 0,
            now: 0,
            ip_id: config.seed as u32,
            loopback_mtu: config.mtu,
            paths: BTreeMap::new(),
            port: 49152 + (config.seed as u16 & 16383),
            config,
            legacy: BTreeMap::new(),
            groups: BTreeMap::new(),
            ports: BTreeMap::new(),
            raw: BTreeMap::new(),
            sockets: BTreeMap::new(),
            #[cfg(feature = "tcp")]
            flows: BTreeMap::new(),
            #[cfg(feature = "tcp")]
            listeners: BTreeMap::new(),
            out: VecDeque::new(),
            output_bytes: 0,
            blocked_writers: BTreeSet::new(),
            events: BTreeSet::new(),
            fragments: BTreeMap::new(),
            requests: Default::default(),
            #[cfg(feature = "tcp")]
            timers: BTreeSet::new(),
            #[cfg(feature = "tcp")]
            blocked_tcp: BTreeSet::new(),
            prefer_requests: false,
        }
    }

    /// Supply independent entropy for initial TCP sequence numbers before
    /// opening connections. Deterministic simulations can keep the config seed.
    #[cfg(feature = "tcp")]
    pub fn seed_tcp(&mut self, entropy: [u8; 32]) {
        self.sequences = rand_core::SeedableRng::from_seed(entropy);
    }

    fn get(&self, id: SocketId) -> R<&Socket> {
        self.sockets.get(&id).map(Box::as_ref).ok_or(Error::Closed)
    }

    fn get_mut(&mut self, id: SocketId) -> R<&mut Socket> {
        self.sockets
            .get_mut(&id)
            .map(Box::as_mut)
            .ok_or(Error::Closed)
    }

    pub fn open(&mut self, kind: Kind, v6: bool) -> R<SocketId> {
        let enabled = match kind {
            Kind::Tcp => cfg!(feature = "tcp"),
            Kind::Udp => cfg!(feature = "udp"),
            Kind::Raw(_) => cfg!(feature = "raw"),
            Kind::Ping(protocol) => cfg!(feature = "icmp") && protocol == if v6 { 58 } else { 1 },
        };
        if !enabled || (v6 && !cfg!(feature = "ipv6")) || (!v6 && !cfg!(feature = "ipv4")) {
            return Err(Error::Unsupported);
        }
        if self.sockets.len() >= self.config.sockets {
            return Err(Error::NoBuffer);
        }
        self.next = self.next.checked_add(1).ok_or(Error::NoBuffer)?;
        let mut socket = Socket::new(kind, v6);
        socket.opts.send_buf = socket.opts.send_buf.min(self.config.socket_buffer_bytes);
        socket.opts.recv_buf = socket.opts.recv_buf.min(self.config.socket_buffer_bytes);
        self.sockets.insert(self.next, Box::new(socket));
        if let Kind::Raw(proto) = kind {
            self.raw.entry(proto).or_default().insert(self.next);
        }
        Ok(self.next)
    }

    pub fn bind(&mut self, id: SocketId, mut addr: SocketAddr) -> R<SocketAddr> {
        let s = self.get(id)?;
        addr = s.canonical(addr)?;
        if let Kind::Raw(protocol) = s.kind {
            if s.peer.is_some() {
                return Err(Error::Invalid);
            }
            // Raw sockets are indexed by IP protocol and never reserve a port.
            addr.set_port(u16::from(protocol));
            self.get_mut(id)?.local = Some(addr);
            return Ok(addr);
        }
        if s.local.is_some() {
            return Err(Error::Invalid);
        }
        let (opts, kind) = (s.opts, s.kind);
        let dual = addr.ip() == Ipv6Addr::UNSPECIFIED && s.accepts(false);
        let auto = addr.port() == 0;
        for _ in 0..16384 {
            if auto {
                addr.set_port(self.port);
                self.port = self.port.wrapping_add(1).max(49152);
            }
            if !self
                .ports
                .get(&(kind, addr.port()))
                .into_iter()
                .flatten()
                .any(|other| {
                    let o = &self.sockets[other];
                    o.overlaps(addr, dual)
                        && !(opts.reuse_port && o.opts.reuse_port)
                        && !(opts.reuse_addr && o.opts.reuse_addr && o.can_reuse_addr())
                })
            {
                self.get_mut(id)?.local = Some(addr);
                self.ports
                    .entry((kind, addr.port()))
                    .or_default()
                    .insert(id);
                return Ok(self.get(id)?.present(addr));
            }
            if !auto {
                break;
            }
        }
        Err(Error::InUse)
    }

    fn source(&mut self, id: SocketId, src: IpAddr) -> R<SocketAddr> {
        let s = self.get(id)?;
        if !s.accepts(src.is_ipv6()) {
            return Err(Error::Invalid);
        }
        match s.local {
            Some(mut a) => {
                if a.ip().is_unspecified() {
                    a.set_ip(src)
                }
                if a.is_ipv6() != src.is_ipv6() {
                    return Err(Error::Invalid);
                }
                Ok(a)
            }
            None => {
                self.bind(id, SocketAddr::new(src, 0))?;
                Ok(self.get(id)?.local.unwrap())
            }
        }
    }

    /// TCP retains accepted ranges, including their backing allocations,
    /// until acknowledgement. Datagram output is copied into IP packets.
    pub fn send_packet(
        &mut self,
        id: SocketId,
        packet: &ax_net_buffer::Packet,
        src: IpAddr,
        dst: Option<SocketAddr>,
    ) -> R<usize> {
        #[cfg(not(feature = "tcp"))]
        self.get(id)?;
        #[cfg(feature = "tcp")]
        if self.get(id)?.kind == Kind::Tcp {
            return self.send_tcp_packet(id, packet);
        }
        if self.get(id)?.kind == Kind::Udp {
            return self.send_udp_packet(id, packet, &[], src, dst, None);
        }
        if packet.len() > 65535 {
            return Err(Error::MessageTooLong);
        }
        if let Some(data) = packet.chunks().next().filter(|b| b.len() == packet.len()) {
            return self.send(id, data, src, dst);
        }
        let mut data = Vec::with_capacity(packet.len());
        for chunk in packet.chunks() {
            data.extend(chunk)
        }
        self.send(id, &data, src, dst)
    }

    pub fn connect(&mut self, id: SocketId, src: IpAddr, peer: SocketAddr) -> R<()> {
        let s = self.get(id)?;
        let peer = s.canonical(peer)?;
        let src = src.to_canonical();
        if src.is_ipv6() != peer.is_ipv6() {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            return self.connect_tcp(id, src, peer);
        }
        self.source(id, src)?;
        self.get_mut(id)?.peer = Some(peer);
        self.requests.notify(id);
        self.events.insert(id);
        Ok(())
    }

    pub fn shutdown(&mut self, id: SocketId, read: bool, write: bool) -> R<()> {
        let s = self.get_mut(id)?;
        if read {
            s.read_closed = true;
            // Datagram shutdown changes readiness without discarding queued
            // packets or excluding future arrivals from demultiplexing.
            #[cfg(feature = "tcp")]
            s.tcp.rx.clear();
        }
        if write {
            s.write_closed = true
        }
        self.requests.notify(id);
        self.events.insert(id);
        #[cfg(feature = "tcp")]
        {
            self.pump(id);
            self.schedule(id);
        }
        Ok(())
    }

    fn remove(&mut self, id: SocketId) {
        self.leave_all(id);
        let Some(s) = self.sockets.remove(&id) else {
            return;
        };
        #[cfg(feature = "tcp")]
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
        #[cfg(feature = "tcp")]
        self.unlink_tcp(id, &s);
        self.requests.notify(id);
        self.events.remove(&id);
        self.blocked_writers.remove(&id);
        #[cfg(feature = "tcp")]
        self.blocked_tcp.remove(&id);
    }

    pub fn close(&mut self, id: SocketId) {
        #[cfg(feature = "tcp")]
        if self.get(id).is_ok_and(|s| s.kind == Kind::Tcp) {
            return self.close_tcp(id);
        }
        self.remove(id);
    }

    pub fn fail(&mut self, id: SocketId, error: Error) {
        if let Some(s) = self.sockets.get_mut(&id) {
            #[cfg(feature = "tcp")]
            if s.kind == Kind::Tcp {
                return self.fail_tcp(id, error);
            }
            s.error = Some(error);
            self.requests.notify(id);
            self.events.insert(id);
        }
    }

    pub fn addresses(&self, id: SocketId) -> R<(Option<SocketAddr>, Option<SocketAddr>)> {
        let s = self.get(id)?;
        Ok((s.local.map(|a| s.present(a)), s.peer.map(|a| s.present(a))))
    }

    pub fn take_error(&mut self, id: SocketId) -> R<Option<Error>> {
        Ok(self.get_mut(id)?.error.take())
    }

    pub fn options(&self, id: SocketId) -> R<&Options> {
        Ok(&self.get(id)?.opts)
    }

    pub fn set_options(&mut self, id: SocketId, opts: Options) -> R<()> {
        if opts.ttl == 0
            || opts.recv_buf == 0
            || opts.send_buf == 0
            || opts.recv_buf > self.config.socket_buffer_bytes
            || opts.send_buf > self.config.socket_buffer_bytes
        {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "tcp")]
        if opts.keep_idle_ms == 0 || opts.keep_interval_ms == 0 || opts.keep_probes == 0 {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "tcp")]
        let now = self.now;
        let s = self.get_mut(id)?;
        if s.local.is_some() && s.opts.v6_only != opts.v6_only {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "tcp")]
        if opts.keepalive != s.opts.keepalive || opts.keep_idle_ms != s.opts.keep_idle_ms {
            s.tcp.keep = opts
                .keepalive
                .then(|| now.saturating_add(opts.keep_idle_ms));
        }
        #[cfg(feature = "tcp")]
        s.tcp.timeout(opts.user_timeout_ms);
        if (s.opts.recv_errors && !opts.recv_errors)
            || (s.opts.recv_errors_v6 && !opts.recv_errors_v6)
        {
            s.errors.clear();
            s.bytes = s.packets.iter().map(|(_, data)| data.len()).sum();
        }
        s.opts = opts;
        #[cfg(feature = "tcp")]
        self.schedule(id);
        self.requests.notify(id);
        self.events.insert(id);
        Ok(())
    }

    pub fn readiness(&self, id: SocketId) -> R<Ready> {
        let s = self.get(id)?;
        let ready = Ready {
            readable: s.read_closed || s.error.is_some() || !s.packets.is_empty(),
            writable: s.error.is_some() || s.write_closed || self.out.len() < self.config.queue,
            connected: s.peer.is_some(),
            read_closed: s.read_closed,
            closed: s.read_closed && s.write_closed,
            error: s.error,
            error_queue: !s.errors.is_empty(),
        };
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            let dead = s.tcp.state == State::Dead;
            let read_closed = s.read_closed || s.tcp.eof || dead;
            return Ok(Ready {
                readable: read_closed
                    || s.error.is_some()
                    || !s.tcp.rx.is_empty()
                    || !s.tcp.accepted.is_empty(),
                // A write after SHUT_WR returns immediately with an error.
                // Conversely, a full send buffer is not a hangup.
                writable: dead
                    || s.error.is_some()
                    || s.write_closed
                    || (s.tcp.active() && s.tcp.tx.len() < s.opts.send_buf),
                connected: ready.connected && s.tcp.active(),
                read_closed,
                closed: dead || (read_closed && s.write_closed),
                error: s.error,
                error_queue: !s.errors.is_empty(),
            });
        }
        Ok(ready)
    }

    pub fn send(
        &mut self,
        id: SocketId,
        data: &[u8],
        src: IpAddr,
        dst: Option<SocketAddr>,
    ) -> R<usize> {
        self.send_with_hop_limit(id, data, src, dst, None)
    }

    fn send_with_hop_limit(
        &mut self,
        id: SocketId,
        data: &[u8],
        src: IpAddr,
        dst: Option<SocketAddr>,
        hop_limit: Option<u8>,
    ) -> R<usize> {
        self.send_payload(id, (None, data), src, dst, hop_limit)
    }

    /// Emit a UDP datagram from shared pages followed by ordinary send bytes.
    /// No intermediate contiguous payload is allocated.
    pub fn send_udp_packet(
        &mut self,
        id: SocketId,
        packet: &ax_net_buffer::Packet,
        suffix: &[u8],
        src: IpAddr,
        dst: Option<SocketAddr>,
        hop_limit: Option<u8>,
    ) -> R<usize> {
        if self.get(id)?.kind != Kind::Udp {
            return Err(Error::Invalid);
        }
        self.send_payload(id, (Some(packet), suffix), src, dst, hop_limit)
    }

    fn send_payload(
        &mut self,
        id: SocketId,
        (prefix, data): (Option<&ax_net_buffer::Packet>, &[u8]),
        src: IpAddr,
        dst: Option<SocketAddr>,
        hop_limit: Option<u8>,
    ) -> R<usize> {
        let len = data
            .len()
            .checked_add(prefix.map_or(0, ax_net_buffer::Packet::len))
            .ok_or(Error::MessageTooLong)?;
        let s = self.get_mut(id)?;
        #[cfg(feature = "tcp")]
        if s.detached {
            return Err(Error::Closed);
        }
        if let Some(e) = s.error {
            if s.kind == Kind::Udp {
                s.error = None;
            }
            return Err(e);
        }
        if s.write_closed {
            return Err(Error::Closed);
        }
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            let result = self.write_tcp(id, data);
            self.schedule(id);
            return result;
        }
        let dst = s.canonical(dst.or(s.peer).ok_or(Error::NotConnected)?)?;
        let src = src.to_canonical();
        if dst.is_ipv6() != src.is_ipv6() {
            return Err(Error::Invalid);
        }
        let (kind, mut opts) = (s.kind, s.opts);
        if let Some(limit) = hop_limit {
            opts.ttl = limit;
        }
        let max_payload = if src.is_ipv4() { 65515 } else { 65535 };
        let transport = if kind == Kind::Udp { 8 } else { 0 };
        if len > max_payload - transport {
            return Err(Error::MessageTooLong);
        }
        if len > opts.send_buf {
            #[cfg(feature = "metrics")]
            if kind == Kind::Udp && dst.is_ipv4() {
                self.snmp.udp_sndbuf_errors += 1;
            }
            return Err(Error::NoBuffer);
        }
        let mut local = self.source(id, src)?;
        // The embedding namespace validates packet-info source selection.
        // Retain the bound port without changing the socket's local address.
        if kind == Kind::Udp && src.is_ipv6() && !src.is_unspecified() {
            local.set_ip(src);
        }
        let result = if let Kind::Raw(proto) = kind {
            self.emit(local.ip(), dst.ip(), proto, opts, data)
        } else if let Kind::Ping(proto) = kind {
            if len < 8 || data[0] != if proto == 1 { 8 } else { 128 } || data[1] != 0 {
                return Err(Error::Invalid);
            }
            let mut echo = data.to_vec();
            echo[2..4].fill(0);
            echo[4..6].copy_from_slice(&local.port().to_be_bytes());
            let checksum = sum(local.ip(), dst.ip(), proto, &echo);
            echo[2..4].copy_from_slice(&checksum.to_be_bytes());
            self.emit(local.ip(), dst.ip(), proto, opts, &echo)
        } else {
            let n = u16::try_from(8 + len).map_err(|_| Error::Invalid)?;
            let mut b = Vec::with_capacity(n.into());
            b.extend(local.port().to_be_bytes());
            b.extend(dst.port().to_be_bytes());
            b.extend(n.to_be_bytes());
            b.extend([0, 0]);
            if let Some(packet) = prefix {
                for chunk in packet.chunks() {
                    b.extend_from_slice(chunk);
                }
            }
            b.extend_from_slice(data);
            let check = sum(local.ip(), dst.ip(), 17, &b);
            b[6..8].copy_from_slice(&if check == 0 { 65535 } else { check }.to_be_bytes());
            self.emit(local.ip(), dst.ip(), 17, opts, &b)
        };
        #[cfg(feature = "metrics")]
        if kind == Kind::Udp && dst.is_ipv4() {
            match result {
                Ok(()) => self.snmp.udp_out_datagrams += 1,
                Err(Error::NoBuffer | Error::WouldBlock) => self.snmp.udp_sndbuf_errors += 1,
                _ => {}
            }
        }
        if result == Err(Error::WouldBlock) {
            self.blocked_writers.insert(id);
        } else if result == Err(Error::MessageTooLong)
            && if dst.is_ipv6() {
                opts.recv_errors_v6
            } else {
                opts.recv_errors
            }
        {
            let mtu = self.path_mtu(local.ip(), dst.ip());
            let s = self.sockets.get_mut(&id).unwrap();
            if s.errors.len() < self.config.queue {
                s.errors.push_back(ExtendedError {
                    error: Error::MessageTooLong,
                    origin: 1,
                    kind: 0,
                    code: 0,
                    info: mtu as u32,
                    offender: if dst.is_ipv6() {
                        Ipv6Addr::UNSPECIFIED.into()
                    } else {
                        Ipv4Addr::UNSPECIFIED.into()
                    },
                    destination: dst,
                    payload: Vec::new(),
                });
                self.requests.notify(id);
                self.events.insert(id);
            }
        }
        result.map(|()| len)
    }

    pub fn available(&self, id: SocketId) -> R<usize> {
        let s = self.get(id)?;
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            return Ok(s.tcp.rx.len());
        }
        Ok(s.packets.front().map_or(0, |(meta, _)| meta.total))
    }

    /// Peeking keeps data queued. A pending UDP error is consumed even with MSG_PEEK.
    pub fn peek(&mut self, id: SocketId, out: &mut [u8]) -> R<Received> {
        let s = self.get_mut(id)?;
        #[cfg(feature = "tcp")]
        if s.detached {
            return Err(Error::Closed);
        }
        if s.kind == Kind::Udp
            && let Some(e) = s.error.take()
        {
            return Err(e);
        }
        if let Some((meta, b)) = s.packets.front() {
            let len = out.len().min(b.len());
            out[..len].copy_from_slice(&b[..len]);
            return Ok(Received {
                len,
                src: s.present(meta.src),
                dst: s.present(meta.dst),
                ..*meta
            });
        }
        #[cfg(feature = "tcp")]
        let empty = SocketAddr::new(
            if s.v6 {
                Ipv6Addr::UNSPECIFIED.into()
            } else {
                Ipv4Addr::UNSPECIFIED.into()
            },
            0,
        );
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            if s.tcp.rx.is_empty() {
                if let Some(e) = s.error {
                    return Err(e);
                }
                if s.tcp.state == State::Dead {
                    return Err(Error::Closed);
                }
                if !s.read_closed && !s.tcp.eof {
                    return Err(if s.peer.is_none() {
                        Error::NotConnected
                    } else {
                        Error::WouldBlock
                    });
                }
            }
            let len = out.len().min(s.tcp.rx.len());
            for (d, b) in out.iter_mut().zip(&s.tcp.rx) {
                *d = *b
            }
            return Ok(Received {
                len,
                interface: s.tcp.interface,
                ttl: s.tcp.ttl,
                tos: s.tcp.tos,
                total: s.tcp.rx.len(),
                src: s.present(s.peer.unwrap_or(empty)),
                dst: s.present(s.local.unwrap_or(empty)),
            });
        }
        if let Some(error) = s.error {
            return Err(error);
        }
        // A nonblocking datagram lookup only reports actual records.
        // The blocking ABI resolves a closed, empty queue to EOF.
        Err(Error::WouldBlock)
    }

    /// Consume a stream prefix or one complete datagram, even after a truncated read.
    pub fn consume(&mut self, id: SocketId, len: usize) -> R<()> {
        #[cfg(not(feature = "tcp"))]
        let _ = len;
        let s = self.get_mut(id)?;
        #[cfg(feature = "tcp")]
        if s.kind == Kind::Tcp {
            if len > s.tcp.rx.len() {
                return Err(Error::Invalid);
            }
            s.tcp.rx.drain(..len);
            if s.tcp.ack_on_read(s.opts.recv_buf, len, s.read_closed) {
                self.ack(id);
                self.schedule(id)
            }
            return Ok(());
        }
        if let Some((meta, b)) = s.packets.pop_front() {
            s.bytes -= b.len();
            #[cfg(feature = "metrics")]
            if s.kind == Kind::Udp && meta.dst.is_ipv4() {
                self.snmp.udp_in_datagrams += 1;
            }
            #[cfg(not(feature = "metrics"))]
            let _ = meta;
        } else {
            return Err(Error::WouldBlock);
        }
        Ok(())
    }

    // Rendezvous hashing keeps one peer on a single reuse-port member.
    // Adding/removing a member only moves the flows it wins.
    fn affinity(&self, id: SocketId, local: SocketAddr, remote: SocketAddr) -> u64 {
        let mut x = self.config.seed ^ id.wrapping_mul(0x9e3779b97f4a7c15);
        for addr in [local, remote] {
            let bits = match addr.ip() {
                IpAddr::V4(v) => u128::from(v.to_bits()),
                IpAddr::V6(v) => v.to_bits(),
            };
            for word in [bits as u64, (bits >> 64) as u64, u64::from(addr.port())] {
                x = (x ^ word).wrapping_mul(0x9e3779b97f4a7c15);
                x ^= x >> 32;
            }
        }
        x
    }

    pub fn has_raw(&self, proto: u8) -> bool {
        self.raw.get(&proto).is_some_and(|ids| !ids.is_empty())
    }

    /// Mirror an already reassembled packet to raw observers only.
    pub fn ingress_raw(&mut self, interface: u32, packet: &[u8]) -> R<()> {
        let f = wire::parse(packet)?;
        self.notify_raw(interface, f);
        Ok(())
    }

    fn notify_raw(&mut self, interface: u32, f: Frame<'_>) -> bool {
        let mut raw = false;
        for &id in self.raw.get(&f.proto).into_iter().flatten() {
            let s = self.sockets.get_mut(&id).unwrap();
            if s.kind == Kind::Raw(f.proto)
                && s.v6 == f.src.is_ipv6()
                && s.local
                    .is_none_or(|a| a.ip().is_unspecified() || a.ip() == f.dst)
                && s.peer.is_none_or(|a| a.ip() == f.src)
            {
                raw = true;
                if s.enqueue(
                    interface,
                    f,
                    SocketAddr::new(f.src, 0),
                    SocketAddr::new(f.dst, 0),
                    if s.v6 { f.body } else { f.packet },
                )
                .is_ok()
                {
                    self.requests.notify(id);
                    self.events.insert(id);
                }
            }
        }
        raw
    }

    fn input_udp(
        &mut self,
        interface: u32,
        f: Frame<'_>,
        broadcast: bool,
        raw: bool,
        _account: bool,
    ) -> R<bool> {
        let b = f.body;
        let Ok(h) = etherparse::UdpHeaderSlice::from_slice(b) else {
            #[cfg(feature = "metrics")]
            if _account && f.src.is_ipv4() {
                self.snmp.udp_in_errors += 1;
            }
            return Err(Error::Invalid);
        };
        let n = h.length() as usize;
        if n < 8 || n > b.len() {
            #[cfg(feature = "metrics")]
            if _account && f.src.is_ipv4() {
                self.snmp.udp_in_errors += 1;
            }
            return Err(Error::Invalid);
        }
        if (h.checksum() == 0 && f.src.is_ipv6())
            || (h.checksum() != 0 && sum(f.src, f.dst, 17, &b[..n]) != 0)
        {
            #[cfg(feature = "metrics")]
            if _account && f.src.is_ipv4() {
                self.snmp.udp_in_errors += 1;
                self.snmp.udp_in_csum_errors += 1;
            }
            return Err(Error::Invalid);
        }
        let src = SocketAddr::new(f.src, h.source_port());
        let dst = SocketAddr::new(f.dst, h.destination_port());
        let members = self.groups.get(&(interface, f.dst));
        let all = f.dst.is_multicast() || broadcast;
        let mut matched = false;
        let mut best = None;
        for &id in self
            .ports
            .get(&(Kind::Udp, dst.port()))
            .into_iter()
            .flatten()
        {
            let s = self.sockets.get_mut(&id).unwrap();
            if s.kind != Kind::Udp || !s.matches(dst, src) {
                continue;
            }
            if f.dst.is_multicast() && !members.is_some_and(|g| g.members.contains(&id)) {
                continue;
            }
            if all {
                matched = true;
                match s.enqueue(interface, f, src, dst, &b[8..n]) {
                    Ok(()) => {
                        self.requests.notify(id);
                        self.events.insert(id);
                    }
                    Err(_error) =>
                    {
                        #[cfg(feature = "metrics")]
                        if f.dst.is_ipv4() {
                            self.snmp.udp_drop(_error);
                        }
                    }
                }
            } else {
                let rank = (
                    s.peer.is_some(),
                    !s.local.unwrap().ip().is_unspecified(),
                    s.v6 == dst.is_ipv6(),
                );
                let score = if s.opts.reuse_port {
                    self.affinity(id, dst, src)
                } else {
                    id
                };
                best = best.max(Some((rank, score, id)));
            }
        }
        if let Some((_, _, id)) = best {
            match self.get_mut(id)?.enqueue(interface, f, src, dst, &b[8..n]) {
                Ok(()) => {
                    self.requests.notify(id);
                    self.events.insert(id);
                }
                Err(_error) =>
                {
                    #[cfg(feature = "metrics")]
                    if f.dst.is_ipv4() {
                        self.snmp.udp_drop(_error);
                    }
                }
            }
        } else if !all {
            #[cfg(feature = "metrics")]
            if f.dst.is_ipv4() {
                self.snmp.udp_no_ports += 1;
            }
            if cfg!(feature = "icmp") {
                self.port_unreachable(f)?;
            }
            if !raw {
                return Err(Error::Refused);
            }
        }

        Ok(matched)
    }

    fn deliver(&mut self, interface: u32, f: Frame<'_>, broadcast: bool) -> R<()> {
        let raw = self.notify_raw(interface, f);
        #[cfg(feature = "metrics")]
        if f.src.is_ipv4() {
            let known = (f.proto == 1 && cfg!(feature = "icmp"))
                || (f.proto == 2 && cfg!(feature = "multicast"))
                || (f.proto == 6 && cfg!(feature = "tcp"))
                || (f.proto == 17 && cfg!(feature = "udp"));
            if known || raw {
                self.snmp.ip_in_delivers += 1;
            } else {
                self.snmp.ip_in_unknown_protos += 1;
            }
        }
        let broadcast = broadcast || f.dst == Ipv4Addr::BROADCAST;
        if cfg!(feature = "multicast")
            && (f.proto == 2 || (f.proto == 58 && matches!(f.body.first(), Some(130..=132))))
        {
            return self.group_input(interface, f);
        }
        let b = f.body;
        match f.proto {
            #[cfg(feature = "tcp")]
            6 if !broadcast && !f.dst.is_multicast() => {
                let result = self.input_tcp(interface, f);
                #[cfg(feature = "metrics")]
                {
                    self.snmp.tcp_in_segs += 1;
                    if result == Err(Error::Invalid) {
                        self.snmp.tcp_in_errs += 1;
                    }
                }
                if f.body.len() >= 4 {
                    let local = SocketAddr::new(f.dst, word(&f.body[2..]));
                    let remote = SocketAddr::new(f.src, word(f.body));
                    if let Some(&id) = self.flows.get(&(local, remote)) {
                        self.schedule(id)
                    }
                }
                result
            }
            17 if cfg!(feature = "udp") => {
                let _matched = self.input_udp(interface, f, broadcast, raw, true)?;
                #[cfg(feature = "metrics")]
                if (broadcast || f.dst.is_multicast()) && !_matched && f.dst.is_ipv4() {
                    self.snmp.udp_ignored_multi += 1;
                }
                Ok(())
            }
            1 | 58 if cfg!(feature = "icmp") && (f.proto == 1) == f.src.is_ipv4() => {
                let bad_sum = sum(f.src, f.dst, f.proto, b) != 0;
                #[cfg(feature = "metrics")]
                if f.proto == 1 {
                    self.snmp.icmp_in_msgs += 1;
                    if bad_sum || b.len() < 8 {
                        self.snmp.icmp_in_errors += 1;
                        self.snmp.icmp_in_csum_errors += u64::from(bad_sum);
                    } else {
                        *self.snmp.icmp_types.entry(u16::from(b[0])).or_default() += 1;
                        if (b[0] > 18 && !matches!(b[0], 42 | 43))
                            || ((broadcast || f.dst.is_multicast())
                                && !matches!(b[0], 17 | 18 | 42))
                        {
                            self.snmp.icmp_in_errors += 1;
                        }
                    }
                }
                if b.len() < 8 || bad_sum {
                    return Err(Error::Invalid);
                }
                if !broadcast {
                    self.transport_error(f);
                    if b[0] == if f.proto == 1 { 0 } else { 129 } && b[1] == 0 {
                        let id = word(&b[4..]);
                        let dst = SocketAddr::new(f.dst, id);
                        let src = SocketAddr::new(f.src, 0);
                        for &socket in self
                            .ports
                            .get(&(Kind::Ping(f.proto), id))
                            .into_iter()
                            .flatten()
                        {
                            let s = self.sockets.get_mut(&socket).unwrap();
                            if s.peer.is_none_or(|a| a.ip() == f.src)
                                && s.local
                                    .is_some_and(|a| a.ip().is_unspecified() || a.ip() == f.dst)
                                && s.enqueue(interface, f, src, dst, b).is_ok()
                            {
                                self.requests.notify(socket);
                                self.events.insert(socket);
                            }
                        }
                    }
                }
                if b[0] == if f.proto == 1 { 8 } else { 128 }
                    && b[1] == 0
                    && !f.dst.is_multicast()
                    && !broadcast
                {
                    let mut reply = b.to_vec();
                    reply[0] = if f.proto == 1 { 0 } else { 129 };
                    reply[2..4].fill(0);
                    let check = sum(f.dst, f.src, f.proto, &reply);
                    reply[2..4].copy_from_slice(&check.to_be_bytes());
                    self.emit(f.dst, f.src, f.proto, Options::default(), &reply)?;
                }
                Ok(())
            }
            59 if f.src.is_ipv6() => Ok(()), // No Next Header
            _ if raw => Ok(()),
            _ => {
                if cfg!(feature = "icmp") && !broadcast && !f.dst.is_multicast() {
                    self.unknown_protocol(f)?;
                }
                Err(Error::Unsupported)
            }
        }
    }

    #[cfg(feature = "metrics")]
    pub fn metrics(&self) -> Metrics {
        self.metrics
    }

    /// Inspect the next IP packet without transferring it or releasing
    /// blocked writers. A caller can choose a bounded local delivery path
    /// without taking ownership of a packet intended for a device.
    pub fn front_packet(&self) -> Option<&[u8]> {
        self.out.front().map(Vec::as_slice)
    }

    pub fn pop_packet(&mut self) -> Option<Vec<u8>> {
        let p = self.out.pop_front()?;
        self.output_bytes -= p.len();
        #[cfg(feature = "metrics")]
        {
            self.metrics.tx_packets = self.metrics.tx_packets.saturating_add(1);
            self.metrics.tx_bytes = self.metrics.tx_bytes.saturating_add(p.len() as u64);
        }
        for id in core::mem::take(&mut self.blocked_writers) {
            self.requests.notify(id);
            self.events.insert(id);
        }
        // Resume TCP under the advance budget, never recursively in the driver.
        #[cfg(feature = "tcp")]
        for id in core::mem::take(&mut self.blocked_tcp) {
            self.resume_tcp(id);
        }
        Some(p)
    }

    pub fn pop_event(&mut self) -> Option<SocketId> {
        self.events.pop_first()
    }

    #[cfg(feature = "tcp")]
    fn schedule(&mut self, id: SocketId) {
        let Some(s) = self.sockets.get_mut(&id) else {
            return;
        };
        let deadline = s.tcp.deadline(self.blocked_tcp.contains(&id));
        if s.scheduled == deadline {
            return;
        }
        if let Some(old) = s.scheduled {
            self.timers.remove(&(old, id));
        }
        if let Some(new) = deadline {
            self.timers.insert((new, id));
        }
        s.scheduled = deadline;
    }

    /// Service at most budget requests and expired TCP timers. A request
    /// waiting for capacity cannot starve retransmissions even at budget one.
    pub fn advance(&mut self, now_ms: u64, budget: usize) -> usize {
        self.now = self.now.max(now_ms.min(u64::MAX / 16));
        self.expire_fragments();
        self.prefer_requests = !self.prefer_requests;
        let limit = budget / 2 + usize::from(self.prefer_requests && budget % 2 == 1);
        let mut used = self.service_requests(limit);
        used += self.group_tick(budget - used);
        #[cfg(feature = "tcp")]
        while used < budget {
            let Some(&(deadline, id)) = self.timers.first() else {
                break;
            };
            if deadline > self.now {
                break;
            }
            self.timers.pop_first();
            self.sockets.get_mut(&id).unwrap().scheduled = None;
            self.tick(id);
            self.schedule(id);
            used += 1;
        }
        if used == 0 && budget > 0 {
            return self.service_requests(budget);
        }
        used
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let deadlines = self
            .fragment_deadline()
            .into_iter()
            .chain(self.request_deadline())
            .chain(self.group_deadline());
        #[cfg(feature = "tcp")]
        let deadlines = deadlines.chain(self.timers.first().map(|&(t, _)| t));
        deadlines.min()
    }
}

enum EnqueueError {
    Full,
    Memory,
}

impl Socket {
    fn reserve_datagram(&mut self, length: usize) -> Result<Vec<u8>, EnqueueError> {
        self.packets
            .try_reserve(1)
            .map_err(|_| EnqueueError::Memory)?;
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(length)
            .map_err(|_| EnqueueError::Memory)?;

        Ok(payload)
    }

    fn enqueue(
        &mut self,
        interface: u32,
        f: Frame<'_>,
        src: SocketAddr,
        dst: SocketAddr,
        b: &[u8],
    ) -> Result<(), EnqueueError> {
        if b.len() > self.opts.recv_buf.saturating_sub(self.bytes) || self.packets.len() >= 1024 {
            return Err(EnqueueError::Full);
        }
        let mut payload = self.reserve_datagram(b.len())?;
        payload.extend_from_slice(b);
        self.bytes += b.len();
        self.packets.push_back((
            Received {
                interface,
                ttl: f.ttl(),
                tos: f.tos(),
                len: b.len(),
                total: b.len(),
                src,
                dst,
            },
            payload,
        ));
        Ok(())
    }
}
