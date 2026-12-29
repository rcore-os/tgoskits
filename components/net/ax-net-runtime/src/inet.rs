//! Socket endpoint ownership, user-copy transactions and readiness.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU8,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_io::prelude::*;
use ax_net::{Error, Kind, Options, Outcome, Ready, Request, SocketId, Stack};
use ax_operation::{Submission, SubmitError};
use ax_sync::Mutex;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};

use crate::{
    general::GeneralOptions,
    namespace::{Interest, schedule},
    options::*,
    *,
};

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
    data: Vec<u8>,
}

struct State {
    binding: Option<Binding>,
    opts: Options,
    listening: bool,
    ttl: bool,
    timestamp: bool,
    keep_idle: u32,
    keep_interval: u32,
    keep_count: u32,
    user_timeout: u32,
}
impl Default for State {
    fn default() -> Self {
        Self {
            binding: None,
            opts: Options::default(),
            listening: false,
            ttl: false,
            timestamp: false,
            keep_idle: 7200,
            keep_interval: 75,
            keep_count: 9,
            user_timeout: 0,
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
    cork: Mutex<Option<UdpCork>>,
    v6: AtomicBool,
    kind: Kind,
    ping: bool,
}

impl TcpSocket {
    /// Allocates a stream endpoint in the initial namespace.
    pub fn new() -> NetResult<Self> {
        Self::new_in(NetworkNamespace::root())
    }
    /// Allocates a stream endpoint in the selected namespace.
    pub fn new_in(ns: Arc<NetworkNamespace>) -> NetResult<Self> {
        Ok(Self::create(ns, Kind::Tcp, false, false))
    }
}
impl UdpSocket {
    /// Allocates an unbound datagram endpoint.
    pub fn new() -> Self {
        Self::new_in(NetworkNamespace::root())
    }
    /// Allocates a datagram endpoint in the selected namespace.
    pub fn new_in(ns: Arc<NetworkNamespace>) -> Self {
        Self::create(ns, Kind::Udp, false, false)
    }
}
impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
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
        Self::create(
            ns,
            Kind::Raw(proto),
            matches!(version, IpVersion::Ipv6),
            false,
        )
    }
    /// Opens an ICMP datagram socket.
    pub fn new_ipv4_ping() -> Self {
        Self::new_ipv4_ping_in(NetworkNamespace::root())
    }
    /// Opens an ICMP datagram socket in the selected namespace.
    pub fn new_ipv4_ping_in(ns: Arc<NetworkNamespace>) -> Self {
        Self::create(ns, Kind::Raw(1), false, true)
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
pub(crate) fn events(ready: ax_net::R<Ready>) -> IoEvents {
    let Ok(ready) = ready else {
        return IoEvents::ERR | IoEvents::HUP;
    };
    let mut result = IoEvents::empty();
    result.set(IoEvents::IN, ready.readable);
    result.set(IoEvents::OUT, ready.writable);
    result.set(IoEvents::RDHUP, ready.closed);
    result.set(IoEvents::HUP, ready.closed && !ready.writable);
    result.set(IoEvents::ERR, ready.error.is_some());
    result
}

fn immediate(stack: &mut Stack, req: Request) -> NetResult<Outcome> {
    submit_now(stack, req).map_err(|(error, _)| error)
}

fn submit_now(stack: &mut Stack, req: Request) -> Result<Outcome, (NetError, Request)> {
    match stack.submit(req) {
        Ok(Submission::Complete(value)) => Ok(value),
        Ok(Submission::Pending(id)) => {
            // The shard is still exclusively borrowed. No completion can race this
            // cancellation. Blocking and async callers arm their PollSet and retry.
            let req = stack
                .cancel(id)
                .expect("pending request is still owned by this shard");
            Err((NetError::WouldBlock, req))
        }
        Err(SubmitError::Busy(req)) => Err((NetError::WouldBlock, req)),
        Err(SubmitError::Rejected { error, request }) => Err((error.into(), request)),
    }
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
    fn create(ns: Arc<NetworkNamespace>, kind: Kind, v6: bool, ping: bool) -> Self {
        let (ty, proto) = match kind {
            Kind::Tcp => (1, 6),
            Kind::Udp => (2, 17),
            Kind::Raw(n) => (if ping { 2 } else { 3 }, i32::from(n)),
        };
        Self {
            ns,
            interest: Interest::new(),
            state: Mutex::new_initialized(State::default()),
            reader: Mutex::new_initialized(()),
            cork: Mutex::new_initialized(None),
            general: GeneralOptions::new(ty, if v6 { 10 } else { 2 }, proto),
            kind,
            v6: AtomicBool::new(v6),
            ping,
        }
    }
    /// Selects the address family before binding.
    pub fn set_ipv6(&self, v6: bool) {
        if self.state.lock().binding.is_none() {
            self.v6.store(v6, Ordering::Release);
        }
    }
    /// Sets IPV6_V6ONLY before bind.
    pub fn set_ipv6_only(&self, value: bool) -> NetResult {
        let mut state = self.state.lock();
        if !self.v6.load(Ordering::Acquire) || state.binding.is_some() {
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
    /// Restricts route lookup to one interface in this namespace.
    pub fn bind_device(&self, id: InterfaceId) -> NetResult {
        if self.ns.interface_by_id(id).is_none() {
            return Err(NetError::NoSuchDevice);
        }
        self.general
            .set_device_binding(DeviceBinding { bound_if: Some(id) });
        Ok(())
    }
    fn wildcard(&self) -> SocketAddr {
        let ip = if self.v6.load(Ordering::Acquire) {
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
        if addr.is_ipv6() != self.v6.load(Ordering::Acquire) {
            return Err(NetError::AddressFamilyUnsupported);
        }
        if !addr.ip().is_unspecified()
            && !addr.ip().is_multicast()
            && !self.ns.control.owns(addr.ip().to_canonical())
            && addr.ip() != Ipv4Addr::BROADCAST
        {
            return Err(NetError::NoSuchDeviceOrAddress);
        }
        let auto = addr.port() == 0 && P != 255;
        for _ in 0..if auto { 16384 } else { 1 } {
            if auto {
                addr.set_port(self.ns.port());
            }
            let shard = if P == 255 {
                0
            } else {
                self.ns.owner(addr.port())
            };
            let mut engine = self.ns.shards[shard].lock();
            let id = engine.stack.open(self.kind, addr.is_ipv6())?;
            let bind = engine
                .stack
                .set_options(id, state.opts)
                .and_then(|_| engine.stack.bind(id, addr));
            if let Err(e) = bind {
                engine.stack.close(id);
                if auto && e == Error::InUse {
                    continue;
                }
                return Err(e.into());
            }
            let binding = Binding { shard, id };
            engine.interests.insert(id, Arc::downgrade(&self.interest));
            if let Kind::Raw(proto) = self.kind {
                self.ns.raw_listeners[usize::from(proto)].fetch_add(1, Ordering::Release);
            }
            state.binding = Some(binding);
            return Ok(binding);
        }
        Err(NetError::AddrInUse)
    }
    fn bound(&self) -> NetResult<Binding> {
        let mut state = self.state.lock();
        match state.binding {
            Some(b) => Ok(b),
            None => self.attach(&mut state, self.wildcard()),
        }
    }
    fn addresses(&self) -> NetResult<(Option<SocketAddr>, Option<SocketAddr>)> {
        let Some(b) = self.state.lock().binding else {
            return Ok((None, None));
        };
        Ok(self.ns.shards[b.shard].lock().stack.addresses(b.id)?)
    }
    fn source(&self, peer: SocketAddr, info: Option<Ipv4SendPacketInfo>) -> NetResult<IpAddr> {
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
        let binding = self.general.device_binding();
        if let (IpAddr::V4(dst), Some(info)) = (peer.ip(), info) {
            return self
                .ns
                .control
                .ipv4_datagram_source(dst, binding, info, self.general.broadcast())
                .map(|v| v.0.into());
        }
        let route = self
            .ns
            .control
            .select_route_with_binding(&peer.ip(), binding)?;
        if P != 6
            && !self.general.broadcast()
            && self.ns.control.is_broadcast_destination(&peer.ip(), &route)
        {
            return Err(NetError::PermissionDenied);
        }
        Ok(route.source)
    }
    fn send_flow(&self, options: &SendOptions) -> NetResult<(SocketAddr, IpAddr)> {
        let peer = match (P, options.to.as_ref()) {
            (6, _) | (_, None) => self.addresses()?.1.ok_or(if P == 6 {
                NetError::NotConnected
            } else {
                NetError::DestAddrRequired
            })?,
            (_, Some(addr)) => addr.clone().into_ip()?,
        };
        Ok((peer, self.source(peer, options.ipv4_packet_info)?))
    }
    fn send_udp(&self, mut src: impl Read + IoBuf, options: &SendOptions) -> NetResult<usize> {
        let len = src.remaining();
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
        let mut cork = match pending.take() {
            Some(cork) => cork,
            None => {
                let (peer, source) = self.send_flow(options)?;
                UdpCork {
                    peer,
                    source,
                    data: Vec::new(),
                }
            }
        };
        let b = self.bound()?;
        let prefix = cork.data.len();
        if prefix + len > ip_payload_limit(cork.peer) - 8 {
            return Err(NetError::MessageTooLong);
        }
        cork.data.try_reserve(len).map_err(|_| NetError::NoMemory)?;
        cork.data.resize(prefix + len, 0);
        if let Err(error) = src.read_exact(&mut cork.data[prefix..]) {
            let error = match error {
                ax_io::IoError::WouldBlock => NetError::WouldBlock,
                other => other.into(),
            };
            if had_prefix && error == NetError::WouldBlock {
                cork.data.truncate(prefix);
                *pending = Some(cork);
            }
            return Err(error);
        }
        if options.flags.contains(SendFlags::MORE) {
            *pending = Some(cork);
            return Ok(len);
        }
        let result = submit_now(
            &mut self.ns.shards[b.shard].lock().stack,
            Request::Send {
                id: b.id,
                data: cork.data,
                src: cork.source,
                dst: Some(cork.peer),
            },
        );
        match result {
            Ok(Outcome::Sent(_)) => {
                drop(pending);
                schedule(b.shard);
                Ok(len)
            }
            Ok(_) => unreachable!(),
            Err((error, Request::Send { mut data, .. }))
                if had_prefix && error == NetError::WouldBlock =>
            {
                // The caller retries only this write. Retain exactly the
                // already acknowledged prefix, including an empty one.
                data.truncate(prefix);
                cork.data = data;
                *pending = Some(cork);
                Err(error)
            }
            Err((error, _)) => Err(error),
        }
    }
    fn tcp_info(&self, state: &State) -> NetResult<TcpInfo> {
        let Some(b) = state.binding else {
            return Ok(TcpInfo::default());
        };
        let t = self.ns.shards[b.shard].lock().stack.tcp_info(b.id)?;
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
            pmtu: consts::STANDARD_MTU as u32,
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
        let mut peer = addr.into_ip()?;
        if peer.ip().is_unspecified() {
            peer.set_ip(if peer.is_ipv6() {
                Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            });
        }
        let src = self.source(peer, None)?;
        if P == 6 && self.addresses()?.1.is_some() {
            return Err(NetError::AlreadyConnected);
        }
        let b = self.bound()?;
        self.with(b, |s, id| s.connect(id, src, peer))?;
        self.connect_status()
    }
    fn connect_status(&self) -> NetResult<ConnectStatus> {
        let b = self.state.lock().binding.ok_or(NetError::NotConnected)?;
        let ready = self.ns.shards[b.shard].lock().stack.readiness(b.id)?;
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
        let b = self.bound()?;
        self.with(b, |s, id| s.listen(id, backlog.min(4096)))?;
        self.state.lock().listening = true;
        Ok(())
    }
    fn is_listening(&self) -> bool {
        self.state.lock().listening
    }
    fn try_accept(&self) -> NetResult<Socket> {
        if P != 6 {
            return Err(NetError::OperationNotSupported);
        }
        let b = self.state.lock().binding.ok_or(NetError::InvalidInput)?;
        let child = TcpSocket::new_in(self.ns.clone())?;
        child.set_ipv6(self.v6.load(Ordering::Acquire));
        let (id, opts) = {
            let mut engine = self.ns.shards[b.shard].lock();
            let Outcome::Accepted(id) = immediate(&mut engine.stack, Request::Accept { id: b.id })?
            else {
                unreachable!()
            };
            engine.interests.insert(id, Arc::downgrade(&child.interest));
            (id, *engine.stack.options(id)?)
        };
        child
            .general
            .set_device_binding(self.general.device_binding());
        let mut state = child.state.lock();
        state.binding = Some(Binding { shard: b.shard, id });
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
        let mut data = buffer(len)?;
        let n = src.read(&mut data)?;
        data.truncate(n);
        if self.ping && (data.len() < 8 || data[0] != 8 || data[1] != 0) {
            return Err(NetError::InvalidInput);
        }
        let mut shard = self.ns.shards[b.shard].lock();
        let Outcome::Sent(sent) = immediate(
            &mut shard.stack,
            Request::Send {
                id: b.id,
                data,
                src: ip,
                dst: Some(peer),
            },
        )?
        else {
            unreachable!()
        };
        drop(shard);
        schedule(b.shard);
        Ok(sent)
    }
    fn try_recv(
        &self,
        mut dst: impl Write + IoBufMut,
        options: &mut RecvOptions<'_>,
    ) -> NetResult<usize> {
        if options.flags.contains(RecvFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        if P == 6 && dst.remaining_mut() == 0 {
            return Ok(0);
        }
        let _reader = self.reader.lock();
        let b = if P == 6 {
            self.state.lock().binding.ok_or(NetError::NotConnected)?
        } else {
            self.bound()?
        };
        let mut data = buffer(dst.remaining_mut().min(65535) + if self.ping { 60 } else { 0 })?;
        let meta = {
            let mut shard = self.ns.shards[b.shard].lock();
            let Outcome::Received(meta, bytes) = immediate(
                &mut shard.stack,
                Request::Receive {
                    id: b.id,
                    buffer: data,
                    peek: true,
                },
            )?
            else {
                unreachable!()
            };
            data = bytes;
            meta
        };
        let skip = if self.ping && meta.len > 0 {
            usize::from(data[0] & 15) * 4
        } else {
            0
        };
        let view = data.get(skip..meta.len).ok_or(NetError::InvalidData)?;
        let actual = meta.total.saturating_sub(skip);
        let n = dst.write(&view[..view.len().min(dst.remaining_mut())])?;
        if !options.flags.contains(RecvFlags::PEEK) && (P != 6 || n != 0) {
            self.with(b, |s, id| s.consume(id, n))?;
        }
        if let Some(from) = options.from.as_deref_mut() {
            *from = SocketAddrEx::Ip(meta.src);
        }
        if let Some(trunc) = options.truncated.as_deref_mut() {
            *trunc = P != 6 && n < actual;
        }
        if let Some(cmsg) = options.cmsg.as_deref_mut() {
            let state = self.state.lock();
            if let IpAddr::V4(dst) = meta.dst.ip() {
                if self.general.recv_packet_info() {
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
                if self.general.recv_tos() {
                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(meta.tos)))
                }
                if state.ttl {
                    cmsg.push(Box::new(IpCmsg::Ipv4Ttl(meta.ttl)))
                }
            } else if self.general.recv_traffic_class() {
                cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(meta.tos)))
            }
            if state.timestamp {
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
        let Some(b) = self.state.lock().binding else {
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
            self.addresses()?.0.unwrap_or_else(|| self.wildcard()),
        ))
    }
    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        Ok(SocketAddrEx::Ip(
            self.addresses()?.1.ok_or(NetError::NotConnected)?,
        ))
    }
    fn shutdown(&self, how: Shutdown) -> NetResult {
        let b = self.state.lock().binding.ok_or(NetError::NotConnected)?;
        let unconnected = self.addresses()?.1.is_none() && !self.is_listening();
        self.with(b, |s, id| s.shutdown(id, how.has_read(), how.has_write()))?;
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
            O::SocketDomain(v) => {
                **v = if self.v6.load(Ordering::Acquire) {
                    10
                } else {
                    2
                }
            }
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
            O::Ttl(v) => **v = NonZeroU8::new(s.opts.ttl),
            O::RecvTtl(v) => **v = s.ttl,
            O::ReceiveTimestamp(v) => **v = s.timestamp,
            O::NoDelay(v) if P == 6 => **v = s.opts.nodelay,
            O::KeepAlive(v) => **v = s.opts.keepalive_ms.is_some(),
            O::TcpKeepIdle(v) if P == 6 => **v = s.keep_idle,
            O::TcpKeepInterval(v) if P == 6 => **v = s.keep_interval,
            O::TcpKeepCount(v) if P == 6 => **v = s.keep_count,
            O::TcpUserTimeout(v) if P == 6 => **v = s.user_timeout,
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
                if let Some(id) = *id {
                    self.bind_device(id)?
                } else {
                    self.general.set_device_binding(DeviceBinding::default());
                }
            }
            O::SendBuffer(v) | O::SendBufferForce(v) => {
                s.opts.send_buf = v.saturating_mul(2).clamp(4608, 16 * 1024 * 1024)
            }
            O::ReceiveBuffer(v) => {
                s.opts.recv_buf = v.saturating_mul(2).clamp(2304, 16 * 1024 * 1024)
            }
            O::Ttl(v) => s.opts.ttl = v.map_or(DEFAULT_IP_TTL, NonZeroU8::get),
            O::RecvTtl(v) => s.ttl = *v,
            O::ReceiveTimestamp(v) => s.timestamp = *v,
            O::NoDelay(v) if P == 6 => s.opts.nodelay = *v,
            O::KeepAlive(v) => s.opts.keepalive_ms = v.then_some(u64::from(s.keep_idle) * 1000),
            O::TcpKeepIdle(v) if P == 6 => {
                if !(1..=32767).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.keep_idle = *v;
                if s.opts.keepalive_ms.is_some() {
                    s.opts.keepalive_ms = Some(u64::from(*v) * 1000)
                }
            }
            O::TcpKeepInterval(v) if P == 6 => {
                if !(1..=32767).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.keep_interval = *v;
            }
            O::TcpKeepCount(v) if P == 6 => {
                if !(1..=127).contains(v) {
                    return Err(NetError::InvalidInput);
                }
                s.keep_count = *v;
            }
            O::TcpUserTimeout(v) if P == 6 => s.user_timeout = *v,
            O::TcpCongestionControl(v) if P == 6 => {
                s.opts.congestion = match v {
                    TcpCongestionControl::Cubic => ax_net::Congestion::Cubic,
                    TcpCongestionControl::Reno => ax_net::Congestion::Reno,
                }
            }
            _ => {
                if !self.general.set_option_inner(option)? {
                    return Ok(false);
                }
            }
        }
        s.opts.reuse_addr = self.general.reuse_address();
        s.opts.reuse_port = self.general.reuse_port();
        s.opts.tos = self.general.ip_tos();
        s.opts.pmtudisc = self.general.ip_mtu_discover();
        if let Some(b) = s.binding {
            self.with(b, |stack, id| stack.set_options(id, s.opts))?
        }
        Ok(true)
    }
}
impl<const P: u8> Pollable for Inet<P> {
    fn poll(&self) -> IoEvents {
        let Some(b) = self.state.lock().binding else {
            return if P == 6 {
                IoEvents::OUT | IoEvents::HUP
            } else {
                IoEvents::OUT
            };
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
        if let Some(b) = self.state.lock().binding.take() {
            let mut e = self.ns.shards[b.shard].lock();
            if let Kind::Raw(proto) = self.kind {
                self.ns.raw_listeners[usize::from(proto)].fetch_sub(1, Ordering::Release);
            }
            e.interests.remove(&b.id);
            e.stack.close(b.id);
            drop(e);
            schedule(b.shard);
        }
    }
}
