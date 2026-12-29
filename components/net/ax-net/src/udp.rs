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
//! sends to a new destination, the socket checks broadcast permission on the
//! selected route. An explicit local address overrides the route's source
//! without bypassing that check.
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
    CMsgData, ConnectStatus, IpCmsg, NetError, NetResult, ReadinessVersion, RecvFlags, RecvOptions,
    SOCKET_SET, SendFlags, SendOptions, Shutdown, SocketAddrEx, SocketDeferPollWake, SocketOps,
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

use receive::{ReceivedDatagram, UdpReceiver};

/// Later MSG_MORE fragments inherit the first fragment's routing decision.
struct CorkState {
    buf: Vec<u8>,
    metadata: UdpMetadata,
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
    ///
    /// `start_connect` writes this field before updating `UdpReceiver`, so the
    /// only cross-lock order is `peer_addr -> UdpReceiver.state`; the receiver
    /// never acquires `peer_addr`. Receive-path filtering runs on ingress under
    /// the receiver's queue lock, and Linux-style retention keeps already
    /// queued datagrams across connect and reconnect.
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
            bind_lock: Mutex::new_initialized(()),
            local_addr: Mutex::new_initialized(None),
            peer_addr: Mutex::new_initialized(None),

            general,
            recv_ttl: AtomicBool::new(false),
            poll_state,
            readiness_version,
            tos_keys: RawSpinLock::new_initialized(Vec::new()),
            cork: Mutex::new_initialized(None),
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

        self.ensure_bound()?;

        let remote_addr = IpEndpoint::from(remote_addr);
        let source = self.send_source_for_remote(&remote_addr.addr)?;
        *guard = Some((remote_addr, source));
        // Keep the receiver's ingress filter in sync while holding `peer_addr`
        // (lock order: `peer_addr -> UdpReceiver.state`). The receiver only
        // filters new ingress packets; already queued datagrams stay readable
        // across connect/reconnect like Linux `sk_receive_queue`.
        self.receiver.set_connected_peer(Some(remote_addr));

        debug!(
            "UDP socket {}: connected to {}",
            self.receiver.handle(),
            remote_addr
        );
        Ok(ConnectStatus::Connected)
    }

    /// Buffers MSG_MORE fragments or submits the complete datagram.
    fn try_send(&self, src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }
        self.ensure_bound()?;

        let mut cork = self.cork.lock();
        let metadata = match cork.as_ref() {
            Some(pending) => pending.metadata,
            None => self.send_metadata(options)?,
        };
        let more = options.flags.contains(SendFlags::MORE);
        let prefix = cork
            .as_ref()
            .map_or(&[][..], |pending| pending.buf.as_slice());
        let len = src.remaining();
        if (more || cork.is_some()) && len > UDP_TX_BUF_LEN - prefix.len() {
            return Err(NetError::MessageTooLong);
        }
        if more {
            return CorkState::append(&mut cork, metadata, src, len);
        }

        request_poll();
        let written = self.enqueue_datagram(metadata, prefix, src, len)?;
        *cork = None;
        request_poll();
        Ok(written)
    }

    /// Receives one datagram while honoring peer filters and recv flags.
    fn try_recv(&self, mut dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        request_poll();
        self.with_smol_socket(|_| {
            self.receiver.with_datagram(options.flags, |meta, payload| {
                let sender = meta.transport.endpoint;
                if let Some(from) = options.from.as_deref_mut() {
                    *from = SocketAddrEx::Ip(sender.into());
                }

                let read = dst.write(payload)?;
                if read < payload.len() {
                    trace!("UDP message truncated: {} -> {} bytes", payload.len(), read);
                    if let Some(truncated) = options.truncated.as_deref_mut() {
                        *truncated = true;
                    }
                }
                if let Some(cmsg) = options.cmsg.as_deref_mut() {
                    self.append_control_messages(meta, cmsg);
                }
                Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                    payload.len()
                } else {
                    read
                })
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
        // Linux accepts shutdown() only on a connected UDP socket; a created
        // or bound-only socket fails with ENOTCONN and is left untouched.
        if self.peer_addr.lock().is_none() {
            return Err(NetError::NotConnected);
        }
        request_poll();
        self.close_protocol();
        Ok(())
    }
}

impl UdpSocket {
    fn ensure_bound(&self) -> NetResult {
        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        Ok(())
    }

    fn send_metadata(&self, options: &SendOptions) -> NetResult<UdpMetadata> {
        let (endpoint, cached_source) = if let Some(address) = options.to.clone() {
            (IpEndpoint::from(address.into_ip()?), None)
        } else {
            let (endpoint, source) = self
                .remote_endpoint()
                .map_err(|_| NetError::DestAddrRequired)?;
            (endpoint, Some(source))
        };
        // Destination validation precedes per-message source/interface lookup.
        if endpoint.port == 0 || endpoint.addr.is_unspecified() {
            return Err(NetError::InvalidInput);
        }

        let mut meta = PacketMeta::default();
        let source = if let Some(packet_info) = options.ipv4_packet_info {
            let IpAddress::Ipv4(destination) = endpoint.addr else {
                return Err(NetError::AddressFamilyUnsupported);
            };
            let (source, interface) = get_control().ipv4_datagram_source(
                destination,
                self.general.device_binding(),
                packet_info,
                self.general.broadcast(),
            )?;
            meta.id = interface.get();
            IpAddress::Ipv4(source)
        } else if let Some(source) = cached_source {
            source
        } else {
            self.send_source_for_remote(&endpoint.addr)?
        };
        Ok(UdpMetadata {
            endpoint,
            local_address: Some(source),
            meta,
        })
    }

    fn enqueue_datagram(
        &self,
        metadata: UdpMetadata,
        prefix: &[u8],
        mut src: impl Read,
        len: usize,
    ) -> NetResult<usize> {
        self.with_smol_socket(|socket| {
            if !socket.is_open() {
                return Err(NetError::NotConnected);
            }
            if !socket.can_send() {
                return Err(NetError::WouldBlock);
            }
            self.track_egress_ip_tos(metadata);
            let buf = socket
                .send(prefix.len() + len, metadata)
                .map_err(|err| match err {
                    smol::SendError::BufferFull => NetError::WouldBlock,
                    smol::SendError::Unaddressable => NetError::ConnectionRefused,
                })?;
            let (buffered, current) = buf.split_at_mut(prefix.len());
            buffered.copy_from_slice(prefix);
            // A zero-length datagram still needs a queue entry.
            if current.is_empty() {
                return Ok(0);
            }
            let written = src.read(current)?;
            assert_eq!(written, current.len());
            Ok(written)
        })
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

    /// Closes the protocol socket and its receive queue. Shared by the
    /// connected-socket `shutdown` path and by `Drop`.
    fn close_protocol(&self) {
        self.with_smol_socket(|socket| {
            debug!("UDP socket {}: shutting down", self.receiver.handle());
            socket.close();
            self.receiver.close();
        });
    }

    /// Returns the connected peer and cached source address.
    fn remote_endpoint(&self) -> NetResult<(IpEndpoint, IpAddress)> {
        match self.peer_addr.try_lock() {
            Some(addr) => addr.ok_or(NetError::NotConnected),
            None => Err(NetError::NotConnected),
        }
    }

    fn send_source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        let source = self.general.select_datagram_source(remote)?;
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_unspecified()
        {
            Ok(local_ep.addr)
        } else {
            Ok(source)
        }
    }

    fn track_egress_ip_tos(&self, metadata: UdpMetadata) {
        let tos = self.general.ip_tos();
        if tos == 0 {
            return;
        }
        let Some(local_addr) = metadata.local_address else {
            return;
        };
        let Some(local) = self.local_addr.lock().map(|endpoint| IpEndpoint {
            addr: local_addr,
            port: endpoint.port,
        }) else {
            return;
        };
        let Some(key) = EgressIpTosKey::exact(IpProtocol::Udp, local, metadata.endpoint) else {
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

    fn append_control_messages(&self, meta: ReceivedDatagram, cmsg: &mut Vec<CMsgData>) {
        if self.general.recv_packet_info()
            && let Some(IpAddress::Ipv4(destination)) = meta.transport.local_address
        {
            let (interface, local_address) = meta
                .packet_info
                .map(|(interface, info)| (Some(interface), info.local_address))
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
        if let Some(traffic_class) = received_traffic_class(meta.transport.meta) {
            match traffic_class {
                ReceivedTrafficClass::Ipv4(tos) | ReceivedTrafficClass::Ipv6(tos)
                    if self.general.recv_traffic_class() =>
                {
                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tos)));
                }
                ReceivedTrafficClass::Ipv4(tos) if self.general.recv_tos() => {
                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(tos)));
                }
                _ => {}
            }
        }
    }
}

impl CorkState {
    fn append(
        cork: &mut Option<Self>,
        metadata: UdpMetadata,
        mut src: impl Read,
        len: usize,
    ) -> NetResult<usize> {
        let mut initial = Self {
            buf: Vec::new(),
            metadata,
        };
        let buf = &mut cork.as_mut().unwrap_or(&mut initial).buf;
        let start = buf.len();
        buf.resize(start + len, 0);
        let result = src.read(&mut buf[start..]);
        // Preserve earlier fragments on failure and discard any unused tail.
        buf.truncate(start + result.as_ref().copied().unwrap_or(0));
        let read = result?;
        if cork.is_none() {
            *cork = Some(initial);
        }
        Ok(read)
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
        self.close_protocol();
        self.clear_tracked_egress_ip_tos();
        SOCKET_SET.remove(self.receiver.handle());
    }
}

fn get_ephemeral_port() -> NetResult<u16> {
    allocate_ephemeral_port(|port| {
        SOCKET_SET.udp_port_available(IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED), port)
    })
}
