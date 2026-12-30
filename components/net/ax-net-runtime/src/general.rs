//! Shared socket options and protocol wake registration.
//!
//! Protocol-specific sockets embed `GeneralOptions` for common POSIX socket
//! state such as nonblocking mode, reuse-address, timeouts, socket identity, and
//! device binding. Keeping these fields here avoids duplicating subtly
//! different getsockopt/setsockopt behavior in TCP, UDP, raw, Unix, and vsock
//! transports.
//!
//! Datagram protocols apply the same broadcast policy when selecting a route.
//! Blocking, timeout, and signal semantics belong to the consuming OS.

use core::{
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    NetError, NetResult,
    config::{DeviceBinding, InterfaceId},
    options::{
        Configurable, DEFAULT_SOCKET_BUFFER, GetSocketOption, SetSocketOption, receive_buffer_size,
        send_buffer_size,
    },
};

const SO_PRIORITY_UNPRIVILEGED_MAX: i32 = 6;
const IP_TOS_ECN_MASK: u8 = 0x03;

/// Linux IP_PMTUDISC_WANT: use per-route path-MTU discovery. Default for a fresh
/// socket, echoed back by getsockopt(IP_MTU_DISCOVER).
const IP_PMTUDISC_WANT: u8 = 1;
/// Highest valid IP_PMTUDISC_* mode Linux accepts (IP_PMTUDISC_OMIT).
const IP_PMTUDISC_MAX: u8 = 5;

/// General options for all sockets.
pub(crate) struct GeneralOptions {
    /// Whether the socket is non-blocking.
    nonblock: AtomicBool,
    /// Whether the socket should reuse the address.
    reuse_address: AtomicBool,
    /// Whether the socket should reuse the port (SO_REUSEPORT).
    reuse_port: AtomicBool,
    /// Independent socket policy; does not publish other memory or resources.
    broadcast: AtomicBool,

    /// Local and virtual transports publish byte limits independently of
    /// their data queues. IP sockets keep their limits in the protocol state.
    send_buffer: AtomicU32,
    receive_buffer: AtomicU32,

    /// Per-socket send timeout in nanoseconds; zero means no timeout.
    send_timeout_nanos: AtomicU64,
    /// Per-socket receive timeout in nanoseconds; zero means no timeout.
    recv_timeout_nanos: AtomicU64,

    /// Bound interface id encoded as zero for "not bound".
    bound_if: AtomicU32,

    /// IP_TOS value used by protocol sockets when marking outgoing packets.
    ip_tos: AtomicU8,
    /// IP_MTU_DISCOVER mode (IP_PMTUDISC_*). Stored for Linux ABI compatibility;
    /// applied to outgoing IPv4 packets.
    ip_mtu_discover: AtomicU8,
    /// Whether recvmsg should report IPv4 TOS as IP_TOS ancillary data.
    recv_tos: AtomicBool,
    /// Whether IPv4 destination/interface ancillary data is collected and reported.
    recv_packet_info: AtomicBool,
    /// Whether recvmsg should report IPv6 traffic class as IPV6_TCLASS ancillary data.
    recv_traffic_class: AtomicBool,
    /// SO_PRIORITY value. ax-net stores it for Linux compatibility; packet
    /// queue scheduling is not modeled yet.
    priority: AtomicI32,

    /// Socket type: SOCK_STREAM (1), SOCK_DGRAM (2), SOCK_RAW (3).
    socket_type: AtomicI32,
    /// Socket domain: AF_INET (2), AF_UNIX (1), AF_VSOCK (40).
    domain: i32,
    /// IP protocol: IPPROTO_TCP (6), IPPROTO_UDP (17), IPPROTO_ICMP (1), etc.
    protocol: i32,
}
impl GeneralOptions {
    /// Create new GeneralOptions. `socket_type` is the SOCK_* constant
    /// (e.g. SOCK_STREAM=1, SOCK_DGRAM=2, SOCK_RAW=3).
    /// `domain` is the AF_* constant (e.g. AF_INET=2, AF_UNIX=1, AF_VSOCK=40).
    /// `protocol` is the IPPROTO_* constant (e.g. IPPROTO_TCP=6, IPPROTO_UDP=17, IPPROTO_ICMP=1).
    pub fn new(socket_type: i32, domain: i32, protocol: i32) -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            reuse_address: AtomicBool::new(false),
            reuse_port: AtomicBool::new(false),
            broadcast: AtomicBool::new(false),

            send_buffer: AtomicU32::new(DEFAULT_SOCKET_BUFFER as u32),
            receive_buffer: AtomicU32::new(DEFAULT_SOCKET_BUFFER as u32),
            send_timeout_nanos: AtomicU64::new(0),
            recv_timeout_nanos: AtomicU64::new(0),

            bound_if: AtomicU32::new(0),

            ip_tos: AtomicU8::new(0),
            ip_mtu_discover: AtomicU8::new(IP_PMTUDISC_WANT),
            recv_tos: AtomicBool::new(false),
            recv_packet_info: AtomicBool::new(false),
            recv_traffic_class: AtomicBool::new(false),
            priority: AtomicI32::new(0),

            socket_type: AtomicI32::new(socket_type),
            domain,
            protocol,
        }
    }

    /// Returns whether this socket is in non-blocking mode.
    pub fn nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Relaxed)
    }

    /// Returns whether SO_REUSEADDR-style bind reuse is enabled.
    pub fn reuse_address(&self) -> bool {
        self.reuse_address.load(Ordering::Relaxed)
    }

    /// Returns whether IPv4 broadcast destinations are permitted.
    pub(crate) fn broadcast(&self) -> bool {
        self.broadcast.load(Ordering::Relaxed)
    }

    /// Whether this socket participates in a reuse group.
    pub fn reuse_port(&self) -> bool {
        self.reuse_port.load(Ordering::Relaxed)
    }

    /// Updates the interface binding used by route selection.
    pub fn set_device_binding(&self, binding: DeviceBinding) {
        self.bound_if.store(
            binding.bound_if.map_or(0, InterfaceId::get),
            Ordering::Release,
        );
    }

    /// Returns the current interface binding.
    pub fn device_binding(&self) -> DeviceBinding {
        let raw = self.bound_if.load(Ordering::Acquire);
        DeviceBinding {
            bound_if: (raw != 0).then_some(InterfaceId::new(raw)),
        }
    }

    /// Returns the IPv4 TOS / IPv6 traffic-class byte configured on this socket.
    pub fn ip_tos(&self) -> u8 {
        self.ip_tos.load(Ordering::Relaxed)
    }

    /// Updates the IPv4 TOS / IPv6 traffic-class byte configured on this socket.
    pub fn set_ip_tos(&self, tos: u8) {
        self.ip_tos.store(tos & !IP_TOS_ECN_MASK, Ordering::Relaxed);
    }

    /// Returns the IP_MTU_DISCOVER (IP_PMTUDISC_*) mode configured on this socket.
    pub fn ip_mtu_discover(&self) -> u8 {
        self.ip_mtu_discover.load(Ordering::Relaxed)
    }

    /// Updates the IP_MTU_DISCOVER mode. Rejects modes Linux does not define so a
    /// probing client sees the same EINVAL, then stores the mode for readback.
    pub fn set_ip_mtu_discover(&self, mode: u8) -> NetResult<()> {
        if mode > IP_PMTUDISC_MAX {
            return Err(NetError::InvalidInput);
        }
        self.ip_mtu_discover.store(mode, Ordering::Relaxed);
        Ok(())
    }

    /// Returns whether IPv4 TOS ancillary data is enabled for receive calls.
    pub fn recv_tos(&self) -> bool {
        self.recv_tos.load(Ordering::Relaxed)
    }

    /// Updates whether IPv4 TOS ancillary data is enabled for receive calls.
    pub fn set_recv_tos(&self, enabled: bool) {
        self.recv_tos.store(enabled, Ordering::Relaxed);
    }

    /// Returns whether IPv4 packet-information ancillary data is enabled.
    pub fn recv_packet_info(&self) -> bool {
        self.recv_packet_info.load(Ordering::Relaxed)
    }

    /// Updates the socket's IPv4 packet-information receive policy.
    pub fn set_recv_packet_info(&self, enabled: bool) {
        self.recv_packet_info.store(enabled, Ordering::Relaxed);
    }

    /// Returns whether IPv6 traffic-class ancillary data is enabled for receive calls.
    pub fn recv_traffic_class(&self) -> bool {
        self.recv_traffic_class.load(Ordering::Relaxed)
    }

    /// Updates whether IPv6 traffic-class ancillary data is enabled for receive calls.
    pub fn set_recv_traffic_class(&self, enabled: bool) {
        self.recv_traffic_class.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn send_buffer(&self) -> usize {
        self.send_buffer.load(Ordering::Relaxed) as usize
    }

    /// Returns the Linux SO_PRIORITY value configured on this socket.
    pub fn priority(&self) -> i32 {
        self.priority.load(Ordering::Relaxed)
    }

    /// Updates SO_PRIORITY using Linux's ordinary unprivileged range.
    pub fn set_priority(&self, priority: i32) -> NetResult<()> {
        if !(0..=SO_PRIORITY_UNPRIVILEGED_MAX).contains(&priority) {
            return Err(NetError::OperationNotPermitted);
        }
        self.priority.store(priority, Ordering::Relaxed);
        Ok(())
    }
}
impl Configurable for GeneralOptions {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;
        match option {
            O::SendBuffer(size) => **size = self.send_buffer(),
            O::ReceiveBuffer(size) => **size = self.receive_buffer.load(Ordering::Relaxed) as usize,
            O::NonBlocking(nonblock) => {
                **nonblock = self.nonblocking();
            }
            O::ReuseAddress(reuse) => {
                **reuse = self.reuse_address();
            }
            O::ReusePort(reuse) => {
                **reuse = self.reuse_port();
            }
            O::Broadcast(enabled) => {
                **enabled = self.broadcast();
            }
            O::SendTimeout(timeout) => {
                **timeout = Duration::from_nanos(self.send_timeout_nanos.load(Ordering::Relaxed));
            }
            O::ReceiveTimeout(timeout) => {
                **timeout = Duration::from_nanos(self.recv_timeout_nanos.load(Ordering::Relaxed));
            }
            O::IpTos(tos) => {
                **tos = self.ip_tos.load(Ordering::Relaxed);
            }
            O::IpMtuDiscover(mode) => {
                **mode = self.ip_mtu_discover();
            }
            O::RecvTos(enabled) => {
                **enabled = self.recv_tos();
            }
            O::RecvPacketInfo(enabled) => {
                **enabled = self.recv_packet_info();
            }
            O::RecvTrafficClass(enabled) => {
                **enabled = self.recv_traffic_class();
            }
            O::Priority(priority) => {
                **priority = self.priority();
            }
            O::SocketType(t) => {
                **t = self.socket_type.load(Ordering::Relaxed);
            }
            O::SocketProtocol(proto) => {
                **proto = self.protocol;
            }
            O::SocketDomain(domain) => {
                **domain = self.domain;
            }
            O::BindToDevice(binding) => {
                **binding = self.device_binding().bound_if;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        match option {
            O::NonBlocking(nonblock) => {
                self.nonblock.store(*nonblock, Ordering::Relaxed);
            }
            O::ReuseAddress(reuse) => {
                self.reuse_address.store(*reuse, Ordering::Relaxed);
            }
            O::ReusePort(reuse) => {
                self.reuse_port.store(*reuse, Ordering::Relaxed);
            }
            O::Broadcast(enabled) => {
                self.broadcast.store(*enabled, Ordering::Relaxed);
            }
            O::SendTimeout(timeout) => {
                self.send_timeout_nanos
                    .store(timeout.as_nanos() as u64, Ordering::Relaxed);
            }
            O::ReceiveTimeout(timeout) => {
                self.recv_timeout_nanos
                    .store(timeout.as_nanos() as u64, Ordering::Relaxed);
            }
            O::SendBuffer(size) | O::SendBufferForce(size) => {
                let bytes = send_buffer_size(*size, matches!(option, O::SendBufferForce(_)));
                self.send_buffer.store(bytes as u32, Ordering::Relaxed);
            }
            O::ReceiveBuffer(size) | O::ReceiveBufferForce(size) => {
                let bytes = receive_buffer_size(*size, matches!(option, O::ReceiveBufferForce(_)));
                self.receive_buffer.store(bytes as u32, Ordering::Relaxed);
            }
            O::BindToDevice(interface_id) => {
                if let Some(id) = *interface_id
                    && crate::root().interface_by_id(id).is_none()
                {
                    return Err(NetError::NoSuchDevice);
                }
                self.set_device_binding(DeviceBinding {
                    bound_if: *interface_id,
                });
            }
            O::IpTos(tos) => {
                self.set_ip_tos(*tos);
            }
            O::IpMtuDiscover(mode) => {
                self.set_ip_mtu_discover(*mode)?;
            }
            O::RecvTos(enabled) => {
                self.set_recv_tos(*enabled);
            }
            O::RecvPacketInfo(enabled) => {
                self.set_recv_packet_info(*enabled);
            }
            O::RecvTrafficClass(enabled) => {
                self.set_recv_traffic_class(*enabled);
            }
            O::Priority(priority) => {
                self.set_priority(*priority)?;
            }
            O::SocketType(_) | O::SocketProtocol(_) | O::SocketDomain(_) => {
                // Read-only options
                return Err(NetError::ProtocolOptionUnsupported);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
