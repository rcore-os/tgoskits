//! UDP socket implementation.
//!
//! UDP sockets wrap smoltcp datagram sockets with POSIX-style bind/connect,
//! per-address port ownership, connected-peer filtering, route-aware source
//! selection, and MSG_MORE corking for datagram coalescing.
//!
//! # Bind And Routing Semantics
//!
//! Public binds are checked through `SocketSetWrapper` so wildcard and specific
//! address conflicts match Linux expectations. When a socket is connected or
//! sends to a destination, the control plane selects the source address and
//! device binding from the route table unless the socket was explicitly bound
//! to a concrete local address/interface.
//!
//! # Datagram Semantics
//!
//! smoltcp stores UDP payload plus metadata, while the POSIX surface exposes
//! per-call source addresses, `MSG_TRUNC`, `MSG_PEEK`, `MSG_DONTWAIT`, and
//! `MSG_MORE`. This module is responsible for preserving message boundaries and
//! for filtering connected sockets to their expected peer.
//!
//! # Polling
//!
//! UDP send/recv operations request the unique protocol executor after socket
//! state changes. They do not run the interface poll loop directly.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU8,
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

use ax_io::prelude::*;
use ax_sync::{Mutex, RawSpinLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use smoltcp::{
    phy::PacketMeta,
    socket::udp::{self as smol, UdpMetadata},
    storage::PacketMetadata,
    wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol},
};

use crate::{
    ConnectStatus, IpCmsg, Ipv4SendPacketInfo, NetError, NetResult, ReadinessVersion, RecvFlags,
    RecvOptions, SOCKET_SET, SendFlags, SendOptions, Shutdown, SocketAddrEx, SocketDeferPollWake,
    SocketOps,
    addr::allocate_ephemeral_port,
    config::{DeviceBinding, InterfaceId},
    consts::{UDP_RX_BUF_LEN, UDP_TX_BUF_LEN},
    flush_egress,
    general::GeneralOptions,
    get_control, interface_by_id,
    ip_tos::{EgressIpTosKey, clear_egress_ip_tos, set_egress_ip_tos},
    options::{Configurable, GetSocketOption, SetSocketOption},
    request_poll,
    rx_meta::{ReceivedTrafficClass, received_ipv4_ttl, received_traffic_class},
};

pub(crate) mod receive;

use receive::UdpReceiver;

/// Buffered state for MSG_MORE corking: captures the target endpoint
/// and source address at the first MSG_MORE call so the merged datagram
/// is always delivered to the correct peer regardless of subsequent
/// calls' addresses.
struct CorkState {
    buf: Vec<u8>,
    remote: IpEndpoint,
    source: IpAddress,
    interface: Option<InterfaceId>,
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    /// Owns the socket identity and all published receive datagrams.
    receiver: Arc<UdpReceiver>,
    /// Serializes the multi-step public bind transaction.
    bind_lock: Mutex<()>,
    /// Bound local endpoint as exposed by POSIX socket calls.
    local_addr: Mutex<Option<IpEndpoint>>,
    /// Connected remote endpoint plus selected source address.
    peer_addr: Mutex<Option<(IpEndpoint, IpAddress)>>,

    /// Shared socket options and blocking helpers.
    general: Arc<GeneralOptions>,
    /// Standalone receive switch; packet publication uses the socket-set lock.
    recv_ttl: AtomicBool,
    /// Multiplexes protocol and timer wakeups to owned poll registrations.
    poll_state: Arc<PollSet>,
    /// Generation published for each socket readiness wake.
    readiness_version: ReadinessVersion,
    /// Egress IP_TOS policies registered for recently used UDP destinations.
    tos_keys: RawSpinLock<Vec<EgressIpTosKey>>,
    /// MSG_MORE corking state: captures endpoint at first MSG_MORE
    /// so the merged datagram always goes to the correct peer.
    // Linux serializes UDP corking with the process-context socket lock. This
    // state may remain held while the global protocol socket is contended, so
    // it must be sleepable rather than an IRQ-disabling raw spin lock.
    cork: Mutex<Option<CorkState>>,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    pub fn new() -> Self {
        let general = Arc::new(GeneralOptions::new(2, 2, 17));
        let poll_state = Arc::new(PollSet::new());
        let readiness_version = ReadinessVersion::new();
        let handle = SOCKET_SET.add(smol::Socket::new(
            // Every ingress call transfers this one staging slot immediately.
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 1], vec![0; UDP_RX_BUF_LEN]),
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN]),
        ));
        let receiver = UdpReceiver::new(
            handle,
            SOCKET_SET.udp_ingress.clone(),
            general.clone(),
            poll_state.clone(),
            readiness_version.clone(),
        );
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(handle, |socket| receiver.arm(socket));
        Self {
            receiver,
            bind_lock: Mutex::new(()),
            local_addr: Mutex::new(None),
            peer_addr: Mutex::new(None),

            general,
            recv_ttl: AtomicBool::new(false),
            poll_state,
            readiness_version,
            tos_keys: RawSpinLock::new(Vec::new()),
            cork: Mutex::new(None),
        }
    }

    /// Returns the latest readiness wake generation for edge-triggered pollers.
    pub fn readiness_version(&self) -> u64 {
        self.readiness_version.current()
    }

    /// Restricts this socket to one interface for route selection.
    pub fn bind_device(&self, interface_id: InterfaceId) -> NetResult {
        if interface_by_id(interface_id).is_none() {
            return Err(NetError::NoSuchDevice);
        }
        self.general.set_device_binding(DeviceBinding {
            bound_if: Some(interface_id),
        });
        Ok(())
    }

    /// Borrows the underlying smoltcp UDP socket by handle.
    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.receiver.handle(), |socket| {
            let result = f(socket);
            // bind/close also consume the one-shot private receive registration.
            self.receiver.arm(socket);
            result
        })
    }

    fn send_route_for_remote(
        &self,
        remote: IpAddress,
        packet_info: Option<Ipv4SendPacketInfo>,
    ) -> NetResult<(IpAddress, Option<InterfaceId>)> {
        if let Some(packet_info) = packet_info {
            let IpAddress::Ipv4(destination) = remote else {
                return Err(NetError::AddressFamilyUnsupported);
            };
            let (source, interface) = get_control().ipv4_datagram_source(
                destination,
                self.general.device_binding(),
                packet_info,
            )?;
            Ok((source.into(), Some(interface)))
        } else {
            Ok((self.send_source_for_remote(&remote)?, None))
        }
    }

    fn send_destination(
        &self,
        options: &SendOptions,
    ) -> NetResult<(IpEndpoint, IpAddress, Option<InterfaceId>)> {
        if let Some(address) = options.to.clone() {
            let endpoint = IpEndpoint::from(address.into_ip()?);
            let (source, interface) =
                self.send_route_for_remote(endpoint.addr, options.ipv4_packet_info)?;
            Ok((endpoint, source, interface))
        } else {
            let (endpoint, cached_source) = self
                .remote_endpoint()
                .map_err(|_| NetError::DestAddrRequired)?;
            if options.ipv4_packet_info.is_some() {
                let (source, interface) =
                    self.send_route_for_remote(endpoint.addr, options.ipv4_packet_info)?;
                Ok((endpoint, source, interface))
            } else {
                Ok((endpoint, cached_source, None))
            }
        }
    }

    /// Returns the connected peer and cached source address.
    fn remote_endpoint(&self) -> NetResult<(IpEndpoint, IpAddress)> {
        match self.peer_addr.try_lock() {
            Some(addr) => addr.ok_or(NetError::NotConnected),
            None => Err(NetError::NotConnected),
        }
    }

    /// Selects the source address used to reach `remote`.
    fn source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        Ok(get_control()
            .select_route_with_binding(remote, self.general.device_binding())?
            .source)
    }

    fn send_source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_unspecified()
        {
            Ok(local_ep.addr)
        } else {
            self.source_for_remote(remote)
        }
    }

    fn track_egress_ip_tos(&self, local_addr: Option<IpAddress>, remote: IpEndpoint) {
        let tos = self.general.ip_tos();
        if tos == 0 {
            return;
        }
        let Some(local_addr) = local_addr else {
            return;
        };
        let Some(local) = self.local_addr.lock().map(|endpoint| IpEndpoint {
            addr: local_addr,
            port: endpoint.port,
        }) else {
            return;
        };
        let Some(key) = EgressIpTosKey::exact(IpProtocol::Udp, local, remote) else {
            return;
        };

        let mut keys = self.tos_keys.lock();
        if !keys.contains(&key) {
            keys.push(key);
        }
        set_egress_ip_tos(key, tos);
    }

    fn sync_tracked_egress_ip_tos(&self) {
        let tos = self.general.ip_tos();
        for key in self.tos_keys.lock().iter().copied() {
            set_egress_ip_tos(key, tos);
        }
    }

    fn clear_tracked_egress_ip_tos(&self) {
        for key in self.tos_keys.lock().drain(..) {
            clear_egress_ip_tos(key);
        }
    }
}

impl Configurable for UdpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::RecvTtl(enabled) => {
                **enabled = self.recv_ttl.load(Ordering::Relaxed);
            }
            O::Ttl(ttl) => {
                **ttl = self.with_smol_socket(|socket| {
                    socket
                        .hop_limit()
                        .map(|value| NonZeroU8::new(value).ok_or(NetError::InvalidInput))
                        .transpose()
                })?;
            }
            O::SendBuffer(size) => {
                **size = UDP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = UDP_RX_BUF_LEN;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        if let O::IpTos(tos) = option {
            self.general.set_ip_tos(*tos);
            self.sync_tracked_egress_ip_tos();
            return Ok(true);
        }

        if self.general.set_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::RecvTtl(enabled) => {
                self.recv_ttl.store(*enabled, Ordering::Relaxed);
            }
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    socket.set_hop_limit(ttl.map(NonZeroU8::get));
                });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for UdpSocket {
    /// Binds the UDP socket and records public port ownership.
    fn bind(&self, local_addr: SocketAddrEx) -> NetResult {
        let mut local_addr = local_addr.into_ip()?;
        let _bind_guard = self.bind_lock.lock();

        if self.local_addr.lock().is_some() {
            return Err(NetError::InvalidInput);
        }
        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port()?);
        }

        let local_endpoint = IpEndpoint::from(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };
        // Address ownership is validation, not an SO_BINDTODEVICE request.
        get_control().local_binding_for(&endpoint)?;

        self.with_smol_socket(|socket| {
            socket.bind(endpoint).map_err(|e| match e {
                smol::BindError::InvalidState => NetError::InvalidInput,
                smol::BindError::Unaddressable => NetError::ConnectionRefused,
            })
        })?;
        if let Err(err) = SOCKET_SET.udp_bind(
            self.receiver.handle(),
            local_endpoint.addr,
            local_endpoint.port,
            self.general.reuse_port(),
        ) {
            self.with_smol_socket(|socket| {
                socket.close();
                self.receiver.clear();
            });
            return Err(err);
        }

        *self.local_addr.lock() = Some(local_endpoint);
        info!(
            "UDP socket {}: bound on {}",
            self.receiver.handle(),
            endpoint
        );
        Ok(())
    }

    /// Stores a default peer and source address for connected UDP semantics.
    fn start_connect(&self, remote_addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let remote_addr = remote_addr.into_ip()?;
        let mut guard = self.peer_addr.lock();

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }

        let remote_addr = IpEndpoint::from(remote_addr);
        let source = self.send_source_for_remote(&remote_addr.addr)?;
        *guard = Some((remote_addr, source));

        debug!(
            "UDP socket {}: connected to {}",
            self.receiver.handle(),
            remote_addr
        );
        Ok(ConnectStatus::Connected)
    }

    /// Sends one datagram, or appends to/flushed a MSG_MORE corked datagram.
    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        // MSG_OOB is only valid on stream sockets (SOCK_STREAM), not DGRAM.
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        // MSG_MORE corking: buffer data instead of sending immediately.
        // Cap corked data to the UDP TX buffer size to prevent
        // unbounded kernel memory allocation from user input.
        const CORK_MAX: usize = UDP_TX_BUF_LEN;
        let more = options.flags.contains(SendFlags::MORE);

        let mut cork_guard = self.cork.lock();
        if more {
            // A pending cork owns the first message's routing decision. Later
            // fragments cannot replace its source or output interface.
            let route = if cork_guard.is_none() {
                Some(self.send_destination(options)?)
            } else {
                None
            };
            if let Some((remote, ..)) = route
                && (remote.port == 0 || remote.addr.is_unspecified())
            {
                return Err(NetError::InvalidInput);
            }
            let len = src.remaining();
            let existing = cork_guard.as_ref().map_or(0, |cork| cork.buf.len());
            if existing.checked_add(len).ok_or(NetError::MessageTooLong)? > CORK_MAX {
                return Err(NetError::MessageTooLong);
            }
            let mut bytes = vec![0; len];
            let read = src.read(&mut bytes)?;
            if let Some(cork) = cork_guard.as_mut() {
                cork.buf.extend_from_slice(&bytes[..read]);
            } else if let Some((remote, source, interface)) = route {
                *cork_guard = Some(CorkState {
                    buf: bytes[..read].to_vec(),
                    remote,
                    source,
                    interface,
                });
            }
            return Ok(read);
        }
        let (endpoint, local_addr, output_interface, payload_len) =
            if let Some(cork) = cork_guard.as_ref() {
                let total = cork
                    .buf
                    .len()
                    .checked_add(src.remaining())
                    .ok_or(NetError::MessageTooLong)?;
                if total > CORK_MAX {
                    return Err(NetError::MessageTooLong);
                }
                (cork.remote, Some(cork.source), cork.interface, total)
            } else {
                let (remote, source, interface) = self.send_destination(options)?;
                if remote.port == 0 || remote.addr.is_unspecified() {
                    return Err(NetError::InvalidInput);
                }
                (remote, Some(source), interface, src.remaining())
            };
        let mut packet_meta = PacketMeta::default();
        packet_meta.id = output_interface.map_or(0, InterfaceId::get);
        request_poll();
        let result = self.with_smol_socket(|socket| {
            if !socket.is_open() {
                // not connected
                Err(NetError::NotConnected)
            } else if !socket.can_send() {
                Err(NetError::WouldBlock)
            } else {
                self.track_egress_ip_tos(local_addr, endpoint);
                // UDP allows zero-length payloads (IP header + UDP header only).
                if payload_len == 0 {
                    socket
                        .send(
                            0,
                            UdpMetadata {
                                endpoint,
                                local_address: local_addr,
                                meta: packet_meta,
                            },
                        )
                        .map_err(|e| match e {
                            smol::SendError::BufferFull => NetError::WouldBlock,
                            smol::SendError::Unaddressable => NetError::ConnectionRefused,
                        })?;
                    *cork_guard = None;
                    return Ok(0);
                }
                let buf = socket
                    .send(
                        payload_len,
                        UdpMetadata {
                            endpoint,
                            local_address: local_addr,
                            meta: packet_meta,
                        },
                    )
                    .map_err(|e| match e {
                        smol::SendError::BufferFull => NetError::WouldBlock,
                        smol::SendError::Unaddressable => NetError::ConnectionRefused,
                    })?;
                let mut total_written = 0;
                let mut cur_read = 0;
                if let Some(ref c) = *cork_guard {
                    let n = c.buf.len().min(buf.len());
                    buf[..n].copy_from_slice(&c.buf[..n]);
                    total_written += n;
                }
                if total_written < buf.len() {
                    cur_read = src.read(&mut buf[total_written..])?;
                    total_written += cur_read;
                }
                assert_eq!(total_written, buf.len());
                // Success — clear cork state.
                *cork_guard = None;
                // Return only bytes consumed from the *current* user buffer.
                Ok(cur_read)
            }
        })?;
        request_poll();
        Ok(result)
    }

    /// Receives one datagram while honoring peer filters and recv flags.
    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        enum ExpectedRemote<'a> {
            Any(&'a mut SocketAddrEx),
            AnyDiscard,
            Expecting(IpEndpoint),
        }
        let mut expected_remote = match options.from.as_deref_mut() {
            Some(addr) => ExpectedRemote::Any(addr),
            None => match self.remote_endpoint() {
                Ok((endpoint, _)) => ExpectedRemote::Expecting(endpoint),
                Err(_) => ExpectedRemote::AnyDiscard,
            },
        };

        request_poll();
        self.with_smol_socket(|_| {
            self.receiver.with_queue(|queue| {
                if queue.is_empty() {
                    Err(NetError::WouldBlock)
                } else {
                    let result = if options.flags.contains(RecvFlags::PEEK) {
                        queue.peek().map(|(meta, data)| (data, *meta))
                    } else {
                        queue.dequeue().map(|(meta, data)| (&*data, meta))
                    };
                    match result {
                        Ok((src, meta)) => {
                            match &mut expected_remote {
                                ExpectedRemote::Any(remote_addr) => {
                                    **remote_addr =
                                        SocketAddrEx::Ip(meta.transport.endpoint.into());
                                }
                                ExpectedRemote::AnyDiscard => {
                                    // recv() with no addr buffer and no peer — accept from any
                                }
                                ExpectedRemote::Expecting(expected) => {
                                    if (!expected.addr.is_unspecified()
                                        && expected.addr != meta.transport.endpoint.addr)
                                        || (expected.port != 0
                                            && expected.port != meta.transport.endpoint.port)
                                    {
                                        return Err(NetError::WouldBlock);
                                    }
                                }
                            }

                            let read = dst.write(src)?;
                            if read < src.len() {
                                warn!("UDP message truncated: {} -> {} bytes", src.len(), read);
                                if let Some(ref mut truncated) = options.truncated {
                                    **truncated = true;
                                }
                            }

                            if let Some(cmsg) = options.cmsg.as_deref_mut() {
                                if self.general.recv_packet_info()
                                    && let Some(IpAddress::Ipv4(destination)) =
                                        meta.transport.local_address
                                {
                                    let (interface, local_address) = meta
                                        .packet_info
                                        .map(|(interface, info)| {
                                            (Some(interface), info.local_address)
                                        })
                                        .unwrap_or((None, Ipv4Addr::UNSPECIFIED));
                                    cmsg.push(Box::new(IpCmsg::Ipv4PacketInfo {
                                        interface,
                                        local_address,
                                        destination,
                                    }));
                                }
                                if self.recv_ttl.load(Ordering::Relaxed)
                                    && let Some(ttl) = received_ipv4_ttl(meta.transport.meta)
                                {
                                    cmsg.push(Box::new(IpCmsg::Ipv4Ttl(ttl)));
                                }
                                if let Some(traffic_class) =
                                    received_traffic_class(meta.transport.meta)
                                {
                                    match traffic_class {
                                        ReceivedTrafficClass::Ipv4(tos)
                                            if self.general.recv_traffic_class() =>
                                        {
                                            cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tos)));
                                        }
                                        ReceivedTrafficClass::Ipv4(tos)
                                            if self.general.recv_tos() =>
                                        {
                                            cmsg.push(Box::new(IpCmsg::Ipv4Tos(tos)));
                                        }
                                        ReceivedTrafficClass::Ipv6(tclass)
                                            if self.general.recv_traffic_class() =>
                                        {
                                            cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tclass)));
                                        }
                                        _ => {}
                                    }
                                }
                            }

                            Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                                src.len()
                            } else {
                                read
                            })
                        }
                        Err(_) => Err(NetError::WouldBlock),
                    }
                }
            })
        })
    }

    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        let endpoint = *self.local_addr.lock();
        // A name query must not bind the socket or allocate an ephemeral port.
        let addr = endpoint
            .map(Into::into)
            .unwrap_or_else(|| SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0));
        Ok(SocketAddrEx::Ip(addr))
    }

    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        self.remote_endpoint()
            .map(|it| it.0.into())
            .map(SocketAddrEx::Ip)
    }

    fn shutdown(&self, _how: Shutdown) -> NetResult {
        // TODO(mivik): shutdown
        request_poll();

        self.with_smol_socket(|socket| {
            debug!("UDP socket {}: shutting down", self.receiver.handle());
            socket.close();
            self.receiver.close();
        });
        Ok(())
    }
}

impl Pollable for UdpSocket {
    fn poll(&self) -> IoEvents {
        request_poll();
        // A first send can bind implicitly; writability only needs TX space.
        let mut events = IoEvents::empty();
        self.with_smol_socket(|socket| {
            events.set(IoEvents::IN, self.receiver.can_recv());
            events.set(IoEvents::OUT, socket.can_send());
        });
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { sink.register_exclusive(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }
}

impl UdpSocket {
    fn arm_poll_sources(&self, events: IoEvents) {
        self.with_smol_socket(|socket| {
            if events.contains(IoEvents::OUT) {
                socket.register_send_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    IoEvents::OUT,
                    self.readiness_version.clone(),
                ))));
            }
        });
        if events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.general
                .register_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    events,
                    self.readiness_version.clone(),
                ))));
        }
    }
}

impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        // Dispatch any datagram still queued in the TX buffer to its destination
        // while the socket is still open, so a send immediately followed by close
        // is not lost (Linux keeps the datagram in the peer's receive buffer).
        // smoltcp's `close()` drops the send buffer, so this must run before it.
        flush_egress();
        self.shutdown(Shutdown::Both).ok();
        self.clear_tracked_egress_ip_tos();
        SOCKET_SET.remove(self.receiver.handle());
    }
}

fn get_ephemeral_port() -> NetResult<u16> {
    allocate_ephemeral_port(|port| {
        SOCKET_SET.udp_port_available(IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED), port)
    })
}
