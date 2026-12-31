//! Socket endpoint ownership, user-copy transactions and readiness.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU8,
    sync::atomic::Ordering,
};

use ax_io::{PollState, prelude::*};
use ax_net::{Backlog, Error, Kind, Options, Outcome, Ready, Request, RequestId, SocketId, Stack};
use ax_operation::{Submission, SubmitError};
use ax_sync::Mutex;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};

use crate::{
    general::GeneralOptions,
    namespace::{Interest, ReadyBatch, UdpRoute, schedule},
    options::*,
    *,
};

// Fresh IP sockets use per-route path MTU discovery. The last defined
// mode is IP_PMTUDISC_OMIT.
const IP_PMTUDISC_WANT: u8 = 1;
const IP_PMTUDISC_MAX: u8 = 5;

/// TCP stream socket.
pub type TcpSocket = Inet<6>;
/// UDP datagram socket.
pub type UdpSocket = Inet<17>;
/// IP protocol socket.
pub type RawSocket = Inet<255>;

/// IP packet version.
#[derive(Clone, Copy)]
pub enum IpVersion {
    Ipv4,
    Ipv6,
}
impl IpVersion {
    fn is_ipv6(self) -> bool {
        matches!(self, Self::Ipv6)
    }
}
impl From<IpAddr> for IpVersion {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self::Ipv4,
            IpAddr::V6(_) => Self::Ipv6,
        }
    }
}
/// IP payload protocol.
#[derive(Clone, Copy)]
pub enum IpProtocol {
    Icmp,
    Icmpv6,
    Other(u8),
}

#[derive(Clone, Copy)]
struct Binding {
    shard: usize,
    id: SocketId,
}

// An empty first write with MSG_MORE still selects the datagram's flow.
struct UdpCork {
    peer: SocketAddr,
    source: IpAddr,
    hop_limit: Option<u8>,
    pages: SendPacket,
    data: smallvec::SmallVec<[u8; 128]>,
}

struct State {
    binding: Option<Binding>,
    connect: Option<RequestId>,
    opts: Options,
    // Only used until the transport owns the ACK clock.
    initial_quickack: bool,
    // Bound TCP sockets have one reservation per shard until active open.
    // Listeners retain all reservations and share one admission budget.
    replicas: Vec<Binding>,
    backlog: Option<Arc<Backlog>>,
    cursor: usize,
    udp_port: Option<u16>,
    datagram_read_closed: bool,
    datagram_write_closed: bool,
    sticky_ipv6: Option<Ipv6PacketInfo>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            binding: None,
            connect: None,
            opts: Options {
                pmtudisc: IP_PMTUDISC_WANT,
                ..Options::default()
            },
            initial_quickack: true,
            replicas: Vec::new(),
            backlog: None,
            cursor: 0,
            udp_port: None,
            datagram_read_closed: false,
            datagram_write_closed: false,
            sticky_ipv6: None,
        }
    }
}

/// Socket-specific state is kept outside the transport lock. A reader owns
/// the head record until copy-out succeeds, so faults cannot consume a record.
pub struct Inet<const PROTO: u8> {
    ns: Arc<NetworkNamespace>,
    interest: Arc<Interest>,
    general: GeneralOptions,
    state: Mutex<State>,
    reader: Mutex<()>,
    // UDP writers take this before state or a shard. Last close discards any
    // unfinished datagram with the socket, without submitting a final write.
    cork: Mutex<Option<Box<UdpCork>>>,
    version: IpVersion,
    kind: Kind,
}

impl TcpSocket {
    /// Skip the final close wait during process teardown. Zero linger still
    /// requests an abortive close, which needs no wait.
    pub fn suppress_linger_wait(&mut self) {
        let policy = &mut self.state.get_mut().opts.socket;
        if policy.linger_secs != 0 {
            policy.linger = false;
        }
    }

    /// Creates a stream endpoint in the initial namespace.
    pub fn new(version: IpVersion) -> Self {
        Self::new_in(NetworkNamespace::root(), version)
    }

    /// The address family is fixed at creation, including for accepted children.
    pub fn new_in(ns: Arc<NetworkNamespace>, version: IpVersion) -> Self {
        Self::create(ns, Kind::Tcp, version)
    }
}
impl UdpSocket {
    /// Creates a datagram endpoint in the initial namespace.
    pub fn new(version: IpVersion) -> Self {
        Self::new_in(NetworkNamespace::root(), version)
    }

    /// Creates an unbound datagram endpoint in the selected namespace.
    pub fn new_in(ns: Arc<NetworkNamespace>, version: IpVersion) -> Self {
        Self::create(ns, Kind::Udp, version)
    }
}
impl RawSocket {
    /// Opens a raw IP socket.
    pub fn new(version: IpVersion, protocol: IpProtocol) -> Self {
        Self::new_in(NetworkNamespace::root(), version, protocol)
    }
    /// Opens a raw IP socket in the selected namespace.
    pub fn new_in(ns: Arc<NetworkNamespace>, version: IpVersion, protocol: IpProtocol) -> Self {
        let proto = match protocol {
            IpProtocol::Icmp => 1,
            IpProtocol::Icmpv6 => 58,
            IpProtocol::Other(n) => n,
        };
        Self::create(ns, Kind::Raw(proto), version)
    }
    /// Opens an ICMP datagram socket.
    pub fn new_ipv4_ping() -> Self {
        Self::new_ipv4_ping_in(NetworkNamespace::root())
    }
    /// Opens an ICMP datagram socket in the selected namespace.
    pub fn new_ipv4_ping_in(ns: Arc<NetworkNamespace>) -> Self {
        Self::new_ping_in(ns, IpVersion::Ipv4)
    }
    /// Opens a datagram ICMP echo endpoint with a transport-owned identifier.
    pub fn new_ping_in(ns: Arc<NetworkNamespace>, version: IpVersion) -> Self {
        Self::create(
            ns,
            Kind::Ping(if version.is_ipv6() { 58 } else { 1 }),
            version,
        )
    }
}
impl From<Error> for NetError {
    fn from(e: Error) -> Self {
        match e {
            Error::Invalid => Self::InvalidInput,
            Error::WouldBlock => Self::WouldBlock,
            Error::InUse => Self::AddrInUse,
            Error::NotConnected => Self::NotConnected,
            Error::Refused => Self::ConnectionRefused,
            Error::MessageTooLong => Self::MessageTooLong,
            Error::Reset => Self::ConnectionReset,
            Error::TimedOut => Self::TimedOut,
            Error::NoBuffer => Self::NoMemory,
            Error::Unsupported => Self::OperationNotSupported,
            Error::Closed => Self::BrokenPipe,
        }
    }
}
fn poll_state(events: IoEvents, readiness_version: u64) -> PollState {
    PollState {
        readable: events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP),
        writable: events.contains(IoEvents::OUT),
        read_readiness_version: readiness_version,
        write_readiness_version: readiness_version,
    }
}

pub(crate) fn events(ready: ax_net::R<Ready>) -> IoEvents {
    let Ok(ready) = ready else {
        return IoEvents::ERR | IoEvents::HUP;
    };
    let mut result = IoEvents::empty();
    result.set(IoEvents::IN, ready.readable);
    result.set(IoEvents::OUT, ready.writable);
    result.set(IoEvents::RDHUP, ready.read_closed);
    result.set(IoEvents::HUP, ready.closed);
    result.set(IoEvents::ERR, ready.error.is_some() || ready.error_queue);
    result
}

// IPv6 excludes the fixed header. Mapped peers use the IPv4 limit.
fn ip_payload_limit(peer: SocketAddr) -> usize {
    if peer.ip().to_canonical().is_ipv4() {
        65535 - 20
    } else {
        65535
    }
}

fn buffer(len: usize) -> NetResult<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| NetError::NoMemory)?;
    v.resize(len, 0);
    Ok(v)
}
impl<const P: u8> Inet<P> {
    fn create(ns: Arc<NetworkNamespace>, kind: Kind, version: IpVersion) -> Self {
        let (ty, proto) = match kind {
            Kind::Tcp => (1, 6),
            Kind::Udp => (2, 17),
            Kind::Raw(n) => (3, i32::from(n)),
            Kind::Ping(n) => (2, i32::from(n)),
        };
        Self {
            ns,
            interest: Interest::new(),
            state: Mutex::new_initialized(State::default()),
            reader: Mutex::new_initialized(()),
            cork: Mutex::new_initialized(None),
            general: GeneralOptions::new(ty, if version.is_ipv6() { 10 } else { 2 }, proto),
            kind,
            version,
        }
    }
    /// Sets IPV6_V6ONLY before bind.
    pub fn set_ipv6_only(&self, value: bool) -> NetResult {
        let mut state = self.state.lock();
        if !self.version.is_ipv6() || state.binding.is_some() {
            return Err(NetError::InvalidInput);
        }
        state.opts.v6_only = value;
        Ok(())
    }
    /// Whether the endpoint rejects IPv4-mapped peers.
    pub fn ipv6_only(&self) -> bool {
        self.state.lock().opts.v6_only
    }
    /// Monotonic notification generation for edge consumers.
    pub fn readiness_version(&self) -> u64 {
        self.interest.version.load(Ordering::Acquire)
    }
    /// Samples I/O readiness and the underlying events, including errors and
    /// hangups. Read the generation first so a concurrent edge stays observable.
    pub fn poll_state(&self) -> (PollState, IoEvents) {
        let version = self.readiness_version();
        let events = self.poll();
        (poll_state(events, version), events)
    }
    fn wildcard(&self) -> SocketAddr {
        let ip = if self.version.is_ipv6() {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        SocketAddr::new(ip, 0)
    }
    fn with<R>(
        &self,
        b: Binding,
        op: impl FnOnce(&mut Stack, SocketId) -> ax_net::R<R>,
    ) -> NetResult<R> {
        let mut shard = self.ns.shards[b.shard].lock();
        let result = op(&mut shard.stack, b.id);
        drop(shard);
        schedule(b.shard);
        result.map_err(Into::into)
    }
    fn attach(&self, state: &mut State, mut addr: SocketAddr) -> NetResult<Binding> {
        if state.binding.is_some() {
            return Err(NetError::InvalidInput);
        }
        if addr.is_ipv6() != self.version.is_ipv6() {
            return Err(NetError::AddressFamilyUnsupported);
        }
        if !addr.ip().to_canonical().is_unspecified()
            && !addr.ip().is_multicast()
            && !self.ns.control.owns(addr.ip().to_canonical())
            && addr.ip() != Ipv4Addr::BROADCAST
        {
            return Err(NetError::AddrNotAvailable);
        }
        let auto = addr.port() == 0 && P != 255;
        for _ in 0..if auto { 16384 } else { 1 } {
            if auto {
                addr.set_port(self.ns.port());
            }
            let result = match P {
                6 => self.reserve_tcp(state, addr),
                17 => self.bind_udp(state, addr),
                _ => self.open_on(0, addr, state),
            };
            let binding = match result {
                Err(Error::InUse) if auto => continue,
                other => other?,
            };
            if let Kind::Raw(proto) = self.kind {
                self.ns.raw_listeners[usize::from(proto)].fetch_add(1, Ordering::Release);
            }
            if state.datagram_read_closed || state.datagram_write_closed {
                self.with(binding, |stack, id| {
                    stack.shutdown(id, state.datagram_read_closed, state.datagram_write_closed)
                })?;
            }
            state.binding = Some(binding);
            return Ok(binding);
        }
        Err(NetError::AddrInUse)
    }
    fn open_on(&self, shard: usize, addr: SocketAddr, state: &State) -> ax_net::R<Binding> {
        let mut engine = self.ns.shards[shard].lock();
        let id = engine.stack.open(self.kind, addr.is_ipv6())?;
        if let Err(err) = engine.stack.set_options(id, state.opts).and_then(|_| {
            if P == 6 && !state.initial_quickack {
                engine.stack.set_tcp_quickack(id, 0)?;
            }
            engine.stack.bind(id, addr)
        }) {
            engine.stack.close(id);
            return Err(err);
        }
        engine.interests.insert(id, Arc::downgrade(&self.interest));
        Ok(Binding { shard, id })
    }

    fn release(&self, b: Binding) {
        let mut engine = self.ns.shards[b.shard].lock();
        engine.interests.remove(&b.id);
        engine.stack.close(b.id);
        drop(engine);
        schedule(b.shard);
    }

    fn wait_for_fin(&self, b: Binding, seconds: u32) {
        // Keep the endpoint attached until the FIN is acknowledged. Detached
        // sockets can disappear without a final readiness notification.
        let waiters = self
            .interest
            .closing
            .call_once(|| Box::new(ax_task::sync::WaitQueue::new()));
        let shard = &self.ns.shards[b.shard];
        let deadline = service::now() + u64::from(seconds) * 1000;
        let _ = shard.lock().stack.shutdown(b.id, true, true);
        schedule(b.shard);
        loop {
            let version = self.interest.version.load(Ordering::Acquire);
            if !shard.lock().stack.tcp_close_pending(b.id) {
                return;
            }
            let left = deadline.saturating_sub(service::now());
            if left == 0
                || waiters.wait_timeout_until(Duration::from_millis(left), || {
                    self.interest.version.load(Ordering::Acquire) != version
                })
            {
                return;
            }
        }
    }

    fn reserve_tcp(&self, state: &mut State, addr: SocketAddr) -> ax_net::R<Binding> {
        // Reserve in increasing order, one engine lock at a time. This also
        // checks detached and TIME_WAIT sockets on their original workers.
        for shard in 0..self.ns.shards.len() {
            match self.open_on(shard, addr, state) {
                Ok(b) => state.replicas.push(b),
                Err(err) => {
                    for b in state.replicas.drain(..) {
                        self.release(b);
                    }
                    return Err(err);
                }
            }
        }
        Ok(state.replicas[0])
    }

    fn bind_udp(&self, state: &mut State, addr: SocketAddr) -> ax_net::R<Binding> {
        let port = addr.port();
        let local = SocketAddr::new(addr.ip().to_canonical(), port);
        let mut bucket = self.ns.udp_bucket(port).lock();
        let routes = bucket.get(&port).map_or(&[][..], Vec::as_slice);
        if routes.iter().any(|r| r.conflicts(local, state.opts)) {
            return Err(Error::InUse);
        }
        // Replace a departed reuse-port member on the least loaded worker.
        let count = self.ns.shards.len();
        let first = usize::from(port) % count;
        let shard = if routes.is_empty() {
            first
        } else {
            let mut load = vec![0usize; count];
            for route in routes {
                load[route.shard] += 1;
            }
            (0..count)
                .map(|offset| (first + offset) % count)
                .min_by_key(|&i| load[i])
                .unwrap_or(first)
        };
        let b = self.open_on(shard, addr, state)?;
        bucket.entry(port).or_default().push(UdpRoute {
            local,
            peer: None,
            opts: state.opts,
            shard,
            id: b.id,
        });
        state.udp_port = Some(port);
        Ok(b)
    }

    fn update_udp(
        &self,
        port: u16,
        b: Binding,
        change: impl FnOnce(&mut UdpRoute) -> NetResult,
    ) -> NetResult {
        let mut bucket = self.ns.udp_bucket(port).lock();
        let route = bucket
            .get_mut(&port)
            .and_then(|routes| {
                routes
                    .iter_mut()
                    .find(|r| r.shard == b.shard && r.id == b.id)
            })
            .ok_or(NetError::NotConnected)?;
        change(route)
    }

    fn bound(&self) -> NetResult<Binding> {
        let mut state = self.state.lock();
        match state.binding {
            Some(b) => Ok(b),
            None => self.attach(&mut state, self.wildcard()),
        }
    }
    fn addresses(&self, state: &State) -> NetResult<(Option<SocketAddr>, Option<SocketAddr>)> {
        let Some(b) = state.binding else {
            return Ok((None, None));
        };
        Ok(self.ns.shards[b.shard].lock().stack.addresses(b.id)?)
    }
    fn source(
        &self,
        state: &State,
        peer: SocketAddr,
        info: Option<Ipv4SendPacketInfo>,
    ) -> NetResult<IpAddr> {
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
        let binding = DeviceBinding {
            bound_if: state.opts.socket.bound_interface,
        };
        if let (IpAddr::V4(dst), Some(info)) = (peer.ip(), info) {
            return self
                .ns
                .control
                .ipv4_datagram_source(dst, binding, info, state.opts.socket.broadcast)
                .map(|v| v.0.into());
        }
        let route = self
            .ns
            .control
            .select_route_with_binding(&peer.ip(), binding)?;
        if P != 6
            && !state.opts.socket.broadcast
            && self.ns.control.is_broadcast_destination(&peer.ip(), &route)
        {
            return Err(NetError::PermissionDenied);
        }
        Ok(route.source)
    }
    fn ipv6_source(
        &self,
        state: &State,
        peer: SocketAddr,
        info: Option<Ipv6PacketInfo>,
    ) -> NetResult<IpAddr> {
        let sticky = state.sticky_ipv6;
        let mut binding = DeviceBinding {
            bound_if: state.opts.socket.bound_interface,
        };
        // Linux uses the sticky output device when no device was bound.
        // A per-message source address never changes the bound endpoint.
        binding.bound_if = binding.bound_if.or(sticky.and_then(|pkt| pkt.interface));
        if let Some(id) = info.and_then(|pkt| pkt.interface) {
            if binding.bound_if.is_some_and(|bound| bound != id) {
                return Err(NetError::InvalidInput);
            }
            binding.bound_if = Some(id);
        }
        if let Some(id) = binding.bound_if
            && self.ns.interface_by_id(id).is_none()
        {
            return Err(NetError::NoSuchDevice);
        }
        let explicit = info
            .map(|pkt| pkt.address)
            .filter(|addr| !addr.is_unspecified());
        if let Some(ip) = explicit
            && (ip.is_multicast()
                || !self.ns.control.owns(ip.into())
                || (ip.is_unicast_link_local() && binding.bound_if.is_none()))
        {
            return Err(NetError::InvalidInput);
        }
        let route = self
            .ns
            .control
            .select_route_with_binding(&peer.ip(), binding)?;
        if let Some(ip) = explicit {
            if ip != route.source
                && !self
                    .ns
                    .control
                    .routes
                    .read()
                    .owns_ipv6_on(route.interface_id, ip)
            {
                return Err(NetError::InvalidInput);
            }
            return Ok(ip.into());
        }
        if let Some(local) = self.addresses(state)?.0
            && !local.ip().is_unspecified()
        {
            return Ok(local.ip());
        }
        Ok(route.source)
    }

    fn send_flow(&self, options: &SendOptions) -> NetResult<(SocketAddr, IpAddr)> {
        let state = self.state.lock();
        let peer = match (P, options.to.as_ref()) {
            (6, _) | (_, None) => self.addresses(&state)?.1.ok_or(if P == 6 {
                NetError::NotConnected
            } else {
                NetError::DestAddrRequired
            })?,
            (_, Some(addr)) => addr.clone().into_ip()?,
        };
        if P != 6 && peer.ip().to_canonical().is_ipv6() {
            return Ok((
                peer,
                self.ipv6_source(&state, peer, options.ipv6_packet_info)?,
            ));
        }
        Ok((peer, self.source(&state, peer, options.ipv4_packet_info)?))
    }
    pub(crate) fn try_send_packet(
        &self,
        packet: &SendPacket,
        options: &SendOptions,
    ) -> NetResult<usize> {
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if P == 17 {
            return self.send_udp_parts(packet.len(), options, |cork| {
                // Preserve order when ordinary writes alternate with splice.
                if !cork.data.is_empty() {
                    let len = cork.data.len();
                    cork.pages
                        .append(core::mem::take(&mut cork.data).into_vec().into(), 0..len)
                        .ok_or(NetError::NoMemory)?;
                }
                cork.pages.append_packet(packet).ok_or(NetError::NoMemory)
            });
        }
        let (peer, ip) = self.send_flow(options)?;
        self.with(self.bound()?, |stack, id| {
            stack.send_packet(id, packet, ip, Some(peer))
        })
    }

    fn send_udp(&self, mut src: impl Read + IoBuf, options: &SendOptions) -> NetResult<usize> {
        let len = src.remaining();
        self.send_udp_parts(len, options, |cork| {
            let start = cork.data.len();
            cork.data.try_reserve(len).map_err(|_| NetError::NoMemory)?;
            cork.data.resize(start + len, 0);
            src.read_exact(&mut cork.data[start..])
                .map_err(|error| match error {
                    ax_io::IoError::WouldBlock => NetError::WouldBlock,
                    other => other.into(),
                })
        })
    }

    fn send_udp_parts(
        &self,
        len: usize,
        options: &SendOptions,
        append: impl FnOnce(&mut UdpCork) -> NetResult<()>,
    ) -> NetResult<usize> {
        if len > 65535 {
            return Err(NetError::MessageTooLong);
        }
        let mut pending = self.cork.lock();
        // IPv4 (including mapped) sends go through udp_sendmsg, which
        // cannot append to an IPv6 datagram.
        if let (Some(cork), Some(SocketAddrEx::Ip(addr))) = (&*pending, &options.to)
            && cork.peer.ip().to_canonical().is_ipv6()
            && addr.ip().to_canonical().is_ipv4()
        {
            return Err(NetError::InvalidInput);
        }
        let had_prefix = pending.is_some();
        // Taking ownership makes append errors and terminal send errors flush
        // the entire datagram, as in udp_flush_pending_frames().
        // Only a datagram spanning calls needs persistent storage. Reuse
        // its allocation across retries and keep ordinary sends on the stack.
        let mut saved = pending.take();
        let mut fresh = None;
        let cork = match saved.as_deref_mut() {
            Some(cork) => cork,
            None => {
                let (peer, source) = self.send_flow(options)?;
                fresh.insert(UdpCork {
                    peer,
                    source,
                    hop_limit: if source.is_ipv6() {
                        options.ipv6_hop_limit
                    } else {
                        None
                    },
                    pages: SendPacket::default(),
                    data: smallvec::SmallVec::new(),
                })
            }
        };
        let b = self.bound()?;
        if self.state.lock().datagram_write_closed {
            return Err(NetError::BrokenPipe);
        }
        let prefix = cork.pages.len() + cork.data.len();
        if prefix + len > ip_payload_limit(cork.peer) - 8 {
            return Err(NetError::MessageTooLong);
        }
        let mut wakes = ReadyBatch::default();
        let result = append(cork).and_then(|()| {
            if options.flags.contains(SendFlags::MORE) {
                return Ok(());
            }
            let send = |stack: &mut Stack| {
                stack.send_udp_packet(
                    b.id,
                    &cork.pages,
                    &cork.data,
                    cork.source,
                    Some(cork.peer),
                    cork.hop_limit,
                )
            };
            if cork.source.is_loopback()
                && cork.peer.ip().to_canonical().is_loopback()
                && cork.pages.is_empty()
                && cork.data.len() <= 1024
            {
                self.ns.send_local(b.shard, P, &mut wakes, send)
            } else {
                self.with(b, |stack, _| send(stack))
            }
            .map(|_| ())
        });
        if result == Err(NetError::WouldBlock) && had_prefix {
            // Roll back only this attempt. The previous suffix may have
            // moved into the shared prefix before a splice was rejected.
            cork.pages.truncate(prefix);
            cork.data.truncate(prefix - cork.pages.len());
            *pending = saved;
        } else if result.is_ok() && options.flags.contains(SendFlags::MORE) {
            *pending = saved.or_else(|| fresh.map(Box::new));
        }
        drop(pending);
        wakes.publish();
        result.map(|()| len)
    }
    fn path_mtu(&self, state: &State) -> NetResult<u32> {
        let b = state.binding.ok_or(NetError::NotConnected)?;
        let (local, peer) = self.ns.shards[b.shard].lock().stack.addresses(b.id)?;
        let (local, peer) = local.zip(peer).ok_or(NetError::NotConnected)?;
        let mut src = local.ip().to_canonical();
        if src.is_unspecified() {
            src = self.source(state, peer, None)?.to_canonical();
        }
        Ok(self.ns.shards[b.shard]
            .lock()
            .stack
            .path_mtu(src, peer.ip().to_canonical()) as u32)
    }

    fn recv_error(
        &self,
        mut dst: impl Write + IoBufMut,
        options: &mut RecvOptions<'_>,
    ) -> NetResult<usize> {
        // Linux dequeues even for MSG_PEEK and returns the copied prefix,
        // independent of the input MSG_TRUNC flag. Never bind an idle socket.
        if P != 17 {
            return Err(NetError::WouldBlock);
        }
        let (b, timestamp) = {
            let state = self.state.lock();
            (
                state.binding.ok_or(NetError::WouldBlock)?,
                state.opts.socket.timestamp,
            )
        };
        let record = self.with(b, |stack, id| stack.pop_error(id))?;
        let present = |ip| match ip {
            IpAddr::V4(v4) if self.version.is_ipv6() => IpAddr::V6(v4.to_ipv6_mapped()),
            other => other,
        };
        let bytes = record.payload.len().min(dst.remaining_mut());
        dst.write_all(&record.payload[..bytes])?;
        if let Some(truncated) = options.truncated.as_deref_mut() {
            *truncated = bytes < record.payload.len();
        }
        if let Some(from) = options.from.as_deref_mut() {
            *from = SocketAddrEx::Ip(SocketAddr::new(
                present(record.destination.ip()),
                record.destination.port(),
            ));
        }
        if let Some(cmsg) = options.cmsg.as_deref_mut() {
            if timestamp {
                cmsg.push(Box::new(SocketCmsg::Timestamp(Duration::from_nanos(
                    ax_time::wall_time_nanos(),
                ))));
            }
            cmsg.push(Box::new(IpCmsg::ExtendedError(IpExtendedError {
                error: record.error.into(),
                origin: record.origin,
                kind: record.kind,
                code: record.code,
                info: record.info,
                offender: present(record.offender),
            })));
        }
        Ok(bytes)
    }

    fn tcp_info(&self, state: &State) -> NetResult<TcpInfo> {
        let Some(b) = state.binding else {
            return Ok(TcpInfo::default());
        };
        let engine = self.ns.shards[b.shard].lock();
        let t = engine.stack.tcp_info(b.id)?;
        let (local, peer) = engine.stack.addresses(b.id)?;
        let pmtu = local.zip(peer).map_or(0, |(l, p)| {
            engine
                .stack
                .path_mtu(l.ip().to_canonical(), p.ip().to_canonical()) as u32
        });
        drop(engine);
        use TcpState::*;
        let mut options = TcpInfoOptions::empty();
        options.set(TcpInfoOptions::SACK, t.sack);
        options.set(TcpInfoOptions::WSCALE, t.snd_scale != 0 || t.rcv_scale != 0);
        Ok(TcpInfo {
            state: match t.state {
                1 => Established,
                2 => SynSent,
                3 => SynReceived,
                4 => FinWait1,
                5 => FinWait2,
                6 => TimeWait,
                8 => CloseWait,
                9 => LastAck,
                10 => Listen,
                11 => Closing,
                _ => Closed,
            },
            options,
            snd_wscale: t.snd_scale,
            rcv_wscale: t.rcv_scale,
            retransmits: t.retransmits,
            rto_micros: t.rto_ms.saturating_mul(1000).min(u32::MAX as u64) as u32,
            snd_mss: t.mss as u32,
            rcv_mss: t.mss as u32,
            pmtu,
            advmss: t.mss as u32,
            snd_cwnd: (t.cwnd / t.mss.max(1)) as u32,
            snd_wnd: t.send_window as u32,
            rcv_wnd: t.recv_window as u32,
            rcv_space: t.recv_window as u32,
            notsent_bytes: t.queued as u32,
            ..Default::default()
        })
    }
}

impl<const P: u8> SocketOps for Inet<P> {
    fn bind(&self, addr: SocketAddrEx) -> NetResult {
        let addr = addr.into_ip()?;
        self.attach(&mut self.state.lock(), addr)?;
        Ok(())
    }
    fn start_connect(&self, addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let addr = addr.into_ip()?;
        // Resolve mapped IPv4 destinations before the all-zero shortcut.
        // Bind keeps the original family until the local socket is opened.
        let mut peer = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        if peer.ip().is_unspecified() {
            peer.set_ip(if peer.is_ipv6() {
                Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            });
        }
        let mut state = self.state.lock();
        let src = self.source(&state, peer, None)?;
        let b = match state.binding {
            Some(b) => b,
            None => self.attach(&mut state, self.wildcard())?,
        };
        if P == 6 {
            if state.backlog.is_some() {
                return Err(NetError::InvalidInput);
            }
            if let Some(token) = state.connect {
                let engine = self.ns.shards[b.shard].lock();
                if !engine.connects.contains_key(&token) {
                    return Ok(ConnectStatus::InProgress);
                }
            }
            if state.replicas.is_empty() {
                return Err(NetError::AlreadyConnected);
            }
            let (local, _) = self.ns.shards[b.shard].lock().stack.addresses(b.id)?;
            let local = local.ok_or(NetError::NotConnected)?;
            let ip = if local.ip().to_canonical().is_unspecified() {
                src
            } else {
                local.ip()
            };
            let owner = self.ns.tcp_owner(
                SocketAddr::new(ip.to_canonical(), local.port()),
                SocketAddr::new(peer.ip().to_canonical(), peer.port()),
            );
            let selected = state.replicas[owner];
            let request = Request::Connect {
                id: selected.id,
                src,
                dst: peer,
            };
            let submission = self.ns.shards[owner].lock().stack.submit(request);
            state.connect = match submission {
                Ok(Submission::Pending(token)) => Some(token),
                Ok(Submission::Complete(_)) => None,
                Err(SubmitError::Busy(_)) => return Err(NetError::WouldBlock),
                Err(SubmitError::Rejected { error, .. }) => return Err(error.into()),
            };
            schedule(owner);
            state.binding = Some(selected);
            for other in state.replicas.drain(..) {
                if other.shard != owner {
                    self.release(other);
                }
            }
        } else if let Some(port) = state.udp_port {
            self.update_udp(port, b, |route| {
                self.with(b, |s, id| s.connect(id, src, peer))?;
                route.peer = Some(SocketAddr::new(peer.ip().to_canonical(), peer.port()));
                Ok(())
            })?;
        } else {
            self.with(b, |s, id| s.connect(id, src, peer))?;
        }
        drop(state);
        self.connect_status()
    }
    fn connect_status(&self) -> NetResult<ConnectStatus> {
        let mut state = self.state.lock();
        let b = state.binding.ok_or(NetError::NotConnected)?;
        let mut engine = self.ns.shards[b.shard].lock();
        if let Some(token) = state.connect {
            let Some(result) = engine.connects.remove(&token) else {
                return Ok(ConnectStatus::InProgress);
            };
            state.connect = None;
            result?;
            return Ok(ConnectStatus::Connected);
        }
        let ready = engine.stack.readiness(b.id)?;
        if let Some(error) = ready.error {
            return Err(error.into());
        }
        if ready.connected {
            Ok(ConnectStatus::Connected)
        } else if ready.closed {
            Err(NetError::ConnectionRefused)
        } else {
            Ok(ConnectStatus::InProgress)
        }
    }
    fn listen(&self, backlog: usize) -> NetResult {
        if P != 6 {
            return Err(NetError::OperationNotSupported);
        }
        let mut state = self.state.lock();
        if state.binding.is_none() {
            self.attach(&mut state, self.wildcard())?;
        }
        if state.replicas.is_empty() {
            return Err(NetError::InvalidInput);
        }
        let limit = backlog.clamp(1, 4096);
        if let Some(shared) = &state.backlog {
            shared.set_limit(limit);
            return Ok(());
        }
        let shared = Arc::new(Backlog::new(limit));
        for &b in &state.replicas {
            self.with(b, |s, id| s.listen_shared(id, shared.clone()))?;
        }
        state.backlog = Some(shared);
        Ok(())
    }
    fn is_listening(&self) -> bool {
        self.state.lock().backlog.is_some()
    }

    fn try_accept(&self) -> NetResult<Socket> {
        if P != 6 {
            return Err(NetError::OperationNotSupported);
        }
        let child = TcpSocket::new_in(self.ns.clone(), self.version);
        let mut listener = self.state.lock();
        if listener.backlog.is_none() {
            return Err(NetError::InvalidInput);
        }
        let mut accepted = None;
        for offset in 0..listener.replicas.len() {
            let index = (listener.cursor + offset) % listener.replicas.len();
            let b = listener.replicas[index];
            let mut engine = self.ns.shards[b.shard].lock();
            let id = match engine.stack.try_submit(Request::Accept { id: b.id }) {
                Ok(Outcome::Accepted(id)) => id,
                Err((_, Error::WouldBlock)) => continue,
                Err((_, err)) => return Err(err.into()),
                _ => unreachable!("accept returned a different operation"),
            };
            engine.interests.insert(id, Arc::downgrade(&child.interest));
            accepted = Some((Binding { shard: b.shard, id }, *engine.stack.options(id)?));
            listener.cursor = (index + 1) % listener.replicas.len();
            break;
        }
        drop(listener);
        let (binding, opts) = accepted.ok_or(NetError::WouldBlock)?;
        let mut state = child.state.lock();
        state.binding = Some(binding);
        state.opts = opts;
        drop(state);
        Ok(child.into())
    }
    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if P == 17 {
            return self.send_udp(src, options);
        }
        let (peer, ip) = self.send_flow(options)?;
        let b = self.bound()?;
        let mut len = src.remaining();
        if P == 6 {
            len = len.min(64 * 1024)
        } else if len > ip_payload_limit(peer) {
            return Err(NetError::MessageTooLong);
        }
        if P == 6 && len <= 1024 && ip.is_loopback() && peer.ip().to_canonical().is_loopback() {
            let mut data = smallvec::SmallVec::<[u8; 128]>::new();
            data.try_reserve_exact(len)
                .map_err(|_| NetError::NoMemory)?;
            data.resize(len, 0);
            let n = src.read(&mut data)?;
            let mut wakes = ReadyBatch::default();
            let result = self.ns.send_local(b.shard, P, &mut wakes, |stack| {
                stack.send(b.id, &data[..n], ip, Some(peer))
            });
            wakes.publish();
            return result;
        }
        let mut data = buffer(len)?;
        let n = src.read(&mut data)?;
        data.truncate(n);
        self.with(b, |stack, id| {
            let hop_limit = if P != 6 && ip.is_ipv6() {
                options.ipv6_hop_limit
            } else {
                None
            };
            match stack.try_submit_with_hop_limit(
                Request::Send {
                    id,
                    data,
                    src: ip,
                    dst: Some(peer),
                },
                hop_limit,
            ) {
                Ok(Outcome::Sent(n)) => Ok(n),
                Err((_, error)) => Err(error),
                _ => unreachable!("send returned a different operation"),
            }
        })
    }
    fn try_recv(
        &self,
        mut dst: impl Write + IoBufMut,
        options: &mut RecvOptions<'_>,
    ) -> NetResult<usize> {
        if options.flags.contains(RecvFlags::ERRQUEUE) {
            return self.recv_error(dst, options);
        }
        if options.flags.contains(RecvFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if P == 6 && dst.remaining_mut() == 0 {
            return Ok(0);
        }
        let _reader = self.reader.lock();
        let nonblocking = self.general.nonblocking() || options.flags.contains(RecvFlags::DONTWAIT);
        let b = if P == 6 {
            let state = self.state.lock();
            if !state.replicas.is_empty() {
                return Err(NetError::NotConnected);
            }
            state.binding.ok_or(NetError::NotConnected)?
        } else {
            let state = self.state.lock();
            if state.binding.is_none() && state.datagram_read_closed {
                return if nonblocking {
                    Err(NetError::WouldBlock)
                } else {
                    Ok(0)
                };
            }
            drop(state);
            self.bound()?
        };
        // Peek, copy and commit remain one reader transaction. Borrowing a
        // short scratch buffer also avoids an allocation on WouldBlock.
        let capacity = dst.remaining_mut().min(65535);
        let mut data = smallvec::SmallVec::<[u8; 128]>::new();
        data.try_reserve_exact(capacity)
            .map_err(|_| NetError::NoMemory)?;
        data.resize(capacity, 0);
        let meta = {
            let mut shard = self.ns.shards[b.shard].lock();
            match shard.stack.peek(b.id, &mut data) {
                Ok(meta) => meta,
                Err(Error::WouldBlock)
                    if P != 6 && !nonblocking && shard.stack.readiness(b.id)?.read_closed =>
                {
                    return Ok(0);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let actual = meta.total;
        let n = dst.write(data.get(..meta.len).ok_or(NetError::InvalidData)?)?;
        if !options.flags.contains(RecvFlags::PEEK) && (P != 6 || n != 0) {
            let mut engine = self.ns.shards[b.shard].lock();
            let deadline = engine.stack.next_deadline();
            engine.stack.consume(b.id, n)?;
            let progress =
                engine.stack.front_packet().is_some() || engine.stack.next_deadline() != deadline;
            drop(engine);
            if progress {
                schedule(b.shard);
            }
        }
        if let Some(from) = options.from.as_deref_mut() {
            *from = SocketAddrEx::Ip(meta.src);
        }
        if let Some(trunc) = options.truncated.as_deref_mut() {
            *trunc = P != 6 && n < actual;
        }
        if let Some(cmsg) = options.cmsg.as_deref_mut() {
            let metadata = self.state.lock().opts.socket;
            if P != 6
                && metadata.ipv6_packet_info
                && let IpAddr::V6(address) = meta.dst.ip()
            {
                cmsg.push(Box::new(IpCmsg::Ipv6PacketInfo(Ipv6PacketInfo {
                    address,
                    interface: InterfaceId::from_linux_ifindex(meta.interface as i32),
                })));
            }
            if let IpAddr::V4(dst) = meta.dst.ip().to_canonical() {
                if metadata.ipv4_packet_info {
                    let interface = InterfaceId::from_linux_ifindex(meta.interface as i32);
                    let local_address = interface
                        .and_then(|id| self.ns.interface_by_id(id))
                        .and_then(|i| i.ipv4)
                        .map_or(dst, |c| {
                            if dst.is_broadcast() || dst.is_multicast() {
                                c.address.address()
                            } else {
                                dst
                            }
                        });
                    cmsg.push(Box::new(IpCmsg::Ipv4PacketInfo {
                        interface,
                        local_address,
                        destination: dst,
                    }));
                }
                if metadata.ipv4_tos {
                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(meta.tos)))
                }
                if metadata.ipv4_ttl {
                    cmsg.push(Box::new(IpCmsg::Ipv4Ttl(meta.ttl)))
                }
            } else {
                if P != 6 && metadata.ipv6_hop_limit {
                    cmsg.push(Box::new(IpCmsg::Ipv6HopLimit(meta.ttl)));
                }
                if metadata.ipv6_traffic_class {
                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(meta.tos)))
                }
            }
            if metadata.timestamp {
                cmsg.push(Box::new(SocketCmsg::Timestamp(Duration::from_nanos(
                    ax_time::wall_time_nanos(),
                ))))
            }
        }
        Ok(if P != 6 && options.flags.contains(RecvFlags::TRUNCATE) {
            actual
        } else {
            n
        })
    }
    fn recv_available(&self) -> NetResult<usize> {
        let state = self.state.lock();
        let Some(b) = state.binding else {
            return Ok(0);
        };
        match self.ns.shards[b.shard].lock().stack.available(b.id) {
            Ok(len) => Ok(len),
            Err(Error::WouldBlock) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }
    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        Ok(SocketAddrEx::Ip(
            self.addresses(&self.state.lock())?
                .0
                .unwrap_or_else(|| self.wildcard()),
        ))
    }
    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        Ok(SocketAddrEx::Ip(
            self.addresses(&self.state.lock())?
                .1
                .ok_or(NetError::NotConnected)?,
        ))
    }
    fn shutdown(&self, how: Shutdown) -> NetResult {
        let mut state = self.state.lock();
        // inet_shutdown applies both bits even when reporting ENOTCONN.
        // Preserve them without implicitly binding an unused UDP socket.
        if P != 6 {
            state.datagram_read_closed |= how.has_read();
            state.datagram_write_closed |= how.has_write();
        }
        let Some(b) = state.binding else {
            if P != 6 {
                drop(state);
                self.interest.publish(self.poll());
            }
            return Err(NetError::NotConnected);
        };
        let unconnected = state.backlog.is_none()
            && self.ns.shards[b.shard]
                .lock()
                .stack
                .addresses(b.id)?
                .1
                .is_none();
        let shutdown = |b| self.with(b, |s, id| s.shutdown(id, how.has_read(), how.has_write()));
        if !state.replicas.is_empty() {
            for &other in &state.replicas {
                shutdown(other)?;
            }
        } else {
            shutdown(b)?;
        }
        if unconnected {
            Err(NetError::NotConnected)
        } else {
            Ok(())
        }
    }
}
impl<const P: u8> Configurable for Inet<P> {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;
        let s = self.state.lock();
        match option {
            O::Error(v) => {
                let e = if let Some(b) = s.binding {
                    self.ns.shards[b.shard].lock().stack.take_error(b.id)?
                } else {
                    None
                };
                **v = match e {
                    None => 0,
                    Some(Error::Refused) => 111,
                    Some(Error::MessageTooLong) => 90,
                    Some(Error::TimedOut) => 110,
                    Some(Error::Reset) => 104,
                    Some(Error::Closed) => 32,
                    Some(_) => 5,
                };
            }
            O::SendBuffer(v) => **v = s.opts.send_buf,
            O::ReceiveBuffer(v) => **v = s.opts.recv_buf,
            O::ReuseAddress(v) => **v = s.opts.reuse_addr,
            O::ReusePort(v) => **v = s.opts.reuse_port,
            O::IpTos(v) => **v = s.opts.tos,
            O::IpMtuDiscover(v) => **v = s.opts.pmtudisc,
            O::RecvTos(v) => **v = s.opts.socket.ipv4_tos,
            O::RecvPacketInfo(v) => **v = s.opts.socket.ipv4_packet_info,
            O::RecvTrafficClass(v) if self.version.is_ipv6() => {
                **v = s.opts.socket.ipv6_traffic_class
            }
            O::Ttl(v) => **v = NonZeroU8::new(s.opts.ttl),
            O::RecvErr(v) => **v = s.opts.recv_errors,
            O::RecvErrV6(v) if self.version.is_ipv6() => **v = s.opts.recv_errors_v6,
            O::PathMtu(v) => **v = self.path_mtu(&s)?,
            O::RecvIpv6PacketInfo(v) if self.version.is_ipv6() => {
                **v = s.opts.socket.ipv6_packet_info
            }
            O::RecvIpv6HopLimit(v) if self.version.is_ipv6() => **v = s.opts.socket.ipv6_hop_limit,
            O::RecvTtl(v) => **v = s.opts.socket.ipv4_ttl,
            O::ReceiveTimestamp(v) => **v = s.opts.socket.timestamp,
            O::NoDelay(v) if P == 6 => **v = s.opts.nodelay,
            O::TcpQuickAck(v) if P == 6 => {
                **v = i32::from(if let Some(b) = s.binding {
                    self.ns.shards[b.shard].lock().stack.tcp_quickack(b.id)?
                } else {
                    s.initial_quickack
                });
            }
            O::BindToDevice(v) => **v = s.opts.socket.bound_interface,
            O::Broadcast(v) => **v = s.opts.socket.broadcast,
            O::SendTimeout(v) => **v = s.opts.socket.send_timeout,
            O::ReceiveTimeout(v) => **v = s.opts.socket.receive_timeout,
            O::Linger(v) => {
                **v = [
                    i32::from(s.opts.socket.linger),
                    s.opts.socket.linger_secs as i32,
                ]
            }
            O::KeepAlive(v) => **v = s.opts.keepalive,
            O::TcpKeepIdle(v) if P == 6 => **v = (s.opts.keep_idle_ms / 1000) as u32,
            O::TcpKeepInterval(v) if P == 6 => **v = (s.opts.keep_interval_ms / 1000) as u32,
            O::TcpKeepCount(v) if P == 6 => **v = u32::from(s.opts.keep_probes),
            O::TcpUserTimeout(v) if P == 6 => **v = s.opts.user_timeout_ms,
            O::MaxSegment(v) if P == 6 => **v = self.tcp_info(&s)?.snd_mss as usize,
            O::TcpInfo(v) if P == 6 => **v = self.tcp_info(&s)?,
            O::TcpCongestionControl(v) if P == 6 => {
                **v = match s.opts.congestion {
                    ax_net::Congestion::Cubic => TcpCongestionControl::Cubic,
                    ax_net::Congestion::Reno => TcpCongestionControl::Reno,
                }
            }
            _ => return self.general.get_option_inner(option),
        }
        Ok(true)
    }
    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;
        let mut s = self.state.lock();
        match option {
            O::BindToDevice(id) => {
                if let Some(id) = *id
                    && self.ns.interface_by_id(id).is_none()
                {
                    return Err(NetError::NoSuchDevice);
                }
                s.opts.socket.bound_interface = *id;
            }
            O::Broadcast(v) => s.opts.socket.broadcast = *v,
            O::SendTimeout(v) => s.opts.socket.send_timeout = *v,
            O::ReceiveTimeout(v) => s.opts.socket.receive_timeout = *v,
            O::SendBuffer(v) | O::SendBufferForce(v) => {
                s.opts.send_buf =
                    crate::options::send_buffer_size(*v, matches!(option, O::SendBufferForce(_)));
            }
            O::ReceiveBuffer(v) | O::ReceiveBufferForce(v) => {
                s.opts.recv_buf = crate::options::receive_buffer_size(
                    *v,
                    matches!(option, O::ReceiveBufferForce(_)),
                );
            }
            O::ReuseAddress(v) => s.opts.reuse_addr = *v,
            O::ReusePort(v) => s.opts.reuse_port = *v,
            O::IpTos(v) => s.opts.tos = *v,
            O::IpMtuDiscover(v) => {
                if *v > IP_PMTUDISC_MAX {
                    return Err(NetError::InvalidInput);
                }
                s.opts.pmtudisc = *v;
            }
            O::RecvTos(v) => s.opts.socket.ipv4_tos = *v,
            O::RecvPacketInfo(v) => s.opts.socket.ipv4_packet_info = *v,
            O::RecvTrafficClass(v) if self.version.is_ipv6() => {
                s.opts.socket.ipv6_traffic_class = *v
            }
            O::Ttl(v) => s.opts.ttl = v.map_or(DEFAULT_IP_TTL, NonZeroU8::get),
            O::RecvErr(v) => s.opts.recv_errors = *v,
            O::RecvErrV6(v) if self.version.is_ipv6() => s.opts.recv_errors_v6 = *v,
            O::RecvIpv6PacketInfo(v) if self.version.is_ipv6() => {
                s.opts.socket.ipv6_packet_info = *v
            }
            O::RecvIpv6HopLimit(v) if self.version.is_ipv6() => s.opts.socket.ipv6_hop_limit = *v,
            O::Ipv6PacketInfo(pkt) if self.version.is_ipv6() => {
                if let (Some(bound), Some(id)) = (s.opts.socket.bound_interface, pkt.interface)
                    && bound != id
                {
                    return Err(NetError::InvalidInput);
                }
                s.sticky_ipv6 = Some(*pkt);
            }
            O::RecvTtl(v) => s.opts.socket.ipv4_ttl = *v,
            O::ReceiveTimestamp(v) => s.opts.socket.timestamp = *v,
            O::NoDelay(v) if P == 6 => s.opts.nodelay = *v,
            O::TcpQuickAck(v) if P == 6 => {
                if s.binding.is_none() {
                    s.initial_quickack = *v != 0;
                }
            }
            O::Linger([enabled, seconds]) => {
                s.opts.socket.linger = *enabled != 0;
                if s.opts.socket.linger {
                    s.opts.socket.linger_secs = *seconds as u32;
                }
            }
            O::KeepAlive(v) => s.opts.keepalive = *v,
            O::TcpKeepIdle(v) if P == 6 => {
                if !(1..=32767).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.opts.keep_idle_ms = u64::from(*v) * 1000;
            }
            O::TcpKeepInterval(v) if P == 6 => {
                if !(1..=32767).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.opts.keep_interval_ms = u64::from(*v) * 1000;
            }
            O::TcpKeepCount(v) if P == 6 => {
                if !(1..=127).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.opts.keep_probes = *v as u8;
            }
            O::TcpUserTimeout(v) if P == 6 => s.opts.user_timeout_ms = *v,
            O::TcpCongestionControl(v) if P == 6 => {
                s.opts.congestion = match v {
                    TcpCongestionControl::Cubic => ax_net::Congestion::Cubic,
                    TcpCongestionControl::Reno => ax_net::Congestion::Reno,
                }
            }
            _ => return self.general.set_option_inner(option),
        }
        if let Some(b) = s.binding {
            let update = |b| {
                self.with(b, |stack, id| match option {
                    O::TcpQuickAck(value) => stack.set_tcp_quickack(id, *value),
                    _ => stack.set_options(id, s.opts),
                })
            };
            if let Some(port) = s.udp_port {
                self.update_udp(port, b, |r| {
                    update(b)?;
                    r.opts = s.opts;
                    Ok(())
                })?;
            } else if !s.replicas.is_empty() {
                for &other in &s.replicas {
                    update(other)?;
                }
            } else {
                update(b)?;
            }
        }
        Ok(true)
    }
}
impl<const P: u8> Pollable for Inet<P> {
    fn poll(&self) -> IoEvents {
        let state = self.state.lock();
        if state.backlog.is_some() {
            return state.replicas.iter().fold(IoEvents::empty(), |ready, b| {
                ready | events(self.ns.shards[b.shard].lock().stack.readiness(b.id))
            });
        }
        let Some(b) = state.binding else {
            let mut ready = IoEvents::OUT;
            ready.set(IoEvents::IN | IoEvents::RDHUP, state.datagram_read_closed);
            ready.set(
                IoEvents::HUP,
                P == 6 || (state.datagram_read_closed && state.datagram_write_closed),
            );
            return ready;
        };
        events(self.ns.shards[b.shard].lock().stack.readiness(b.id))
    }
    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        // SAFETY: the registration sink manages the lifetime and unregistration.
        unsafe { sink.register_shared(&*self.interest.poll, events) }
    }
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        // SAFETY: the registration sink manages the lifetime and unregistration.
        unsafe { sink.register_exclusive(&*self.interest.poll, events) }
    }
}
impl<const P: u8> Drop for Inet<P> {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        let Some(b) = state.binding.take() else {
            return;
        };
        if let Some(token) = state.connect.take() {
            let mut engine = self.ns.shards[b.shard].lock();
            // Polling drains completions under this same lock. A token absent
            // from the result map is therefore still owned by the stack.
            if engine.connects.remove(&token).is_none() {
                let _ = engine.stack.cancel(token);
            }
        }
        if let Kind::Raw(proto) = self.kind {
            self.ns.raw_listeners[usize::from(proto)].fetch_sub(1, Ordering::Release);
        }
        if let Some(port) = state.udp_port {
            let mut bucket = self.ns.udp_bucket(port).lock();
            if let Some(routes) = bucket.get_mut(&port) {
                routes.retain(|r| r.shard != b.shard || r.id != b.id);
                if routes.is_empty() {
                    bucket.remove(&port);
                }
            }
            self.release(b);
        } else if !state.replicas.is_empty() {
            for other in state.replicas.drain(..) {
                self.release(other);
            }
        } else if P == 6 && state.opts.socket.linger {
            let seconds = state.opts.socket.linger_secs;
            drop(state);
            if seconds == 0 {
                let mut engine = self.ns.shards[b.shard].lock();
                engine.interests.remove(&b.id);
                engine.stack.abort_tcp(b.id);
                drop(engine);
                schedule(b.shard);
                return;
            }
            self.wait_for_fin(b, seconds);
            self.release(b);
        } else {
            self.release(b);
        }
    }
}

#[cfg(all(axtest, feature = "axtest"))]
mod tests {
    use super::*;

    #[axtest::axtest]
    fn socket_poll_state_preserves_readiness_generation() {
        let state = poll_state(IoEvents::IN, 7);

        assert!(state.readable);
        assert_eq!(state.read_readiness_version, 7);
        assert_eq!(state.write_readiness_version, 7);
    }
}
