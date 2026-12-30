//! Socket option data structures and dispatch traits.
//!
//! This module defines Linux-compatible option payloads plus the `Configurable`
//! trait used by each socket implementation to handle getsockopt/setsockopt.
//! The goal is to keep the syscall layer protocol-neutral: it builds one option
//! request enum, then the concrete socket decides which values it supports.
//!
//! # Compatibility Boundary
//!
//! Option structs model the Linux ABI. The protocol implementation supplies
//! values and documents defaults for fields it synthesizes.

use alloc::sync::Arc;
use core::{any::Any, fmt, num::NonZeroU8, time::Duration};

use enum_dispatch::enum_dispatch;

use crate::{InterfaceId, NetError, NetResult};

/// IPv4 TTL used by the stack when no per-socket override is configured.
///
/// This matches the IP engine's default for TCP and UDP; raw sockets use the same
/// policy. An unset option remains unset until packet construction.
pub const DEFAULT_IP_TTL: u8 = 64;

/// Initial byte budget for a non-IP socket until an application overrides it.
pub const DEFAULT_SOCKET_BUFFER: usize = 212_992;

// wmem_max and rmem_max limit the user value before Linux doubles it to
// allow room for accounting. Keep the existing 16 MiB ordinary socket limit.
fn buffer_size(request: usize, force: bool, minimum: usize) -> usize {
    let max = if force {
        i32::MAX as usize / 2
    } else {
        8 * 1024 * 1024
    };
    (request.min(max) * 2).max(minimum)
}

/// Converts an SO_SNDBUF request to the byte budget returned by getsockopt.
/// The OS must check CAP_NET_ADMIN before passing a forced request.
pub fn send_buffer_size(request: usize, force: bool) -> usize {
    buffer_size(request, force, 4608)
}

/// Converts an SO_RCVBUF request to the receive budget, including overhead.
/// The OS must check CAP_NET_ADMIN before passing a forced request.
pub fn receive_buffer_size(request: usize, force: bool) -> usize {
    buffer_size(request, force, 2304)
}

/// IPv6 packet address and interface, as selected by a sender or captured
/// from the destination and ingress device on receive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6PacketInfo {
    /// Requested source or observed destination address.
    pub address: core::net::Ipv6Addr,
    /// Explicit output interface or observed ingress interface.
    pub interface: Option<InterfaceId>,
}

/// Metadata accompanying the quoted payload returned by MSG_ERRQUEUE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpExtendedError {
    /// Transport failure translated to a target errno by the ABI adapter.
    pub error: NetError,
    /// Linux SO_EE_ORIGIN_* discriminator.
    pub origin: u8,
    /// ICMP message type.
    pub kind: u8,
    /// ICMP message code.
    pub code: u8,
    /// Additional information such as the discovered path MTU.
    pub info: u32,
    /// Sender of the ICMP error, represented in the socket address family.
    pub offender: core::net::IpAddr,
}

/// Linux-like TCP connection state reported by TCP_INFO.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TcpState {
    /// No active TCP connection.
    #[default]
    Closed,
    /// Passive listener.
    Listen,
    /// SYN sent, waiting for a matching SYN+ACK.
    SynSent,
    /// SYN received, waiting for the final ACK.
    SynReceived,
    /// Fully established connection.
    Established,
    /// Local endpoint has closed and sent FIN.
    FinWait1,
    /// Local FIN has been acknowledged.
    FinWait2,
    /// Remote endpoint has closed first.
    CloseWait,
    /// Both endpoints have closed simultaneously.
    Closing,
    /// Waiting for ACK of the local FIN after remote close.
    LastAck,
    /// Waiting for delayed packets to expire.
    TimeWait,
}

bitflags::bitflags! {
    /// Negotiated TCP options reported by TCP_INFO.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct TcpInfoOptions: u8 {
        /// TCP timestamps are enabled.
        const TIMESTAMPS = 1 << 0;
        /// Selective ACK is enabled.
        const SACK = 1 << 1;
        /// Window scaling is enabled.
        const WSCALE = 1 << 2;
        /// Explicit congestion notification is enabled.
        const ECN = 1 << 3;
        /// ECN has been seen on the connection.
        const ECN_SEEN = 1 << 4;
        /// SYN data was used by the connection.
        const SYN_DATA = 1 << 5;
    }
}

/// Transport-independent TCP_INFO snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TcpInfo {
    /// Current TCP state.
    pub state: TcpState,
    /// Congestion-avoidance state. Zero means open.
    pub ca_state: u8,
    /// Number of unacknowledged retransmits.
    pub retransmits: u8,
    /// Number of pending keepalive or zero-window probes.
    pub probes: u8,
    /// Exponential backoff counter.
    pub backoff: u8,
    /// Negotiated TCP options.
    pub options: TcpInfoOptions,
    /// Send window scale.
    pub snd_wscale: u8,
    /// Receive window scale.
    pub rcv_wscale: u8,
    /// Retransmission timeout in microseconds.
    pub rto_micros: u32,
    /// Delayed ACK timeout in microseconds.
    pub ato_micros: u32,
    /// Send maximum segment size.
    pub snd_mss: u32,
    /// Receive maximum segment size.
    pub rcv_mss: u32,
    /// Bytes currently queued for transmit.
    pub notsent_bytes: u32,
    /// Advertised path MTU.
    pub pmtu: u32,
    /// Advertised maximum segment size.
    pub advmss: u32,
    /// Current send congestion window, in segments.
    pub snd_cwnd: u32,
    /// Packet reordering tolerance.
    pub reordering: u32,
    /// Available receive buffer space.
    pub rcv_space: u32,
    /// Current send window estimate.
    pub snd_wnd: u32,
    /// Current receive window estimate.
    pub rcv_wnd: u32,
}

/// TCP congestion-control algorithms exposed by the transport backend.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TcpCongestionControl {
    /// RFC 9438.
    #[default]
    Cubic,
    /// Classic loss-based congestion control.
    Reno,
}

macro_rules! define_options {
    ($($(#[$meta:meta])* $name:ident($value:ty),)*) => {
        /// Operation to get a socket option.
        ///
        /// See [`Configurable::get_option`].
        #[allow(missing_docs)]
        pub enum GetSocketOption<'a> {
            $(
                $(#[$meta])*
                $name(&'a mut $value),
            )*
        }

        /// Operation to set a socket option.
        ///
        /// See [`Configurable::set_option`].
        #[allow(missing_docs)]
        #[derive(Clone, Copy)]
        pub enum SetSocketOption<'a> {
            $(
                $(#[$meta])*
                $name(&'a $value),
            )*
        }
    };
}

/// Transport-owned Unix credentials plus an optional OS identity generation.
///
/// `pid`, `uid`, and `gid` are ABI-compatible fallback values. OS layers with
/// PID namespaces can attach their generation object opaquely so queued
/// messages and peer sockets do not depend on a reusable numeric PID.
#[derive(Default, Clone)]
pub struct UnixCredentials {
    /// Process ID.
    pub pid: u32,
    /// User ID.
    pub uid: u32,
    /// Group ID.
    pub gid: u32,
    identity: Option<Arc<dyn Any + Send + Sync>>,
}
impl UnixCredentials {
    /// Create a new `UnixCredentials` with the given PID and default UID/GID.
    pub fn new(pid: u32) -> Self {
        UnixCredentials {
            pid,
            uid: 0,
            gid: 0,
            identity: None,
        }
    }

    /// Creates credentials with explicit numeric fallback values.
    pub fn from_parts(pid: u32, uid: u32, gid: u32) -> Self {
        Self {
            pid,
            uid,
            gid,
            identity: None,
        }
    }

    /// Attaches an OS-specific stable process generation.
    pub fn with_identity<T>(mut self, identity: Arc<T>) -> Self
    where
        T: Any + Send + Sync,
    {
        self.identity = Some(identity);
        self
    }

    /// Borrows the attached process generation when it has the requested type.
    pub fn identity<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.identity.as_deref()?.downcast_ref()
    }
}

impl fmt::Debug for UnixCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnixCredentials")
            .field("pid", &self.pid)
            .field("uid", &self.uid)
            .field("gid", &self.gid)
            .field("has_identity", &self.identity.is_some())
            .finish()
    }
}

impl PartialEq for UnixCredentials {
    fn eq(&self, other: &Self) -> bool {
        self.pid == other.pid && self.uid == other.uid && self.gid == other.gid
    }
}

impl Eq for UnixCredentials {}

impl From<u32> for UnixCredentials {
    fn from(pid: u32) -> Self {
        Self::new(pid)
    }
}

define_options! {
    // ---- Socket level options (SO_*) ----
    /// Enables or disables local-address reuse for bind operations.
    ReuseAddress(bool),
    /// Enables or disables shared binding of the same port (`SO_REUSEPORT`).
    ReusePort(bool),
    /// Permits sending datagrams to IPv4 broadcast destinations.
    Broadcast(bool),
    /// Reads and clears the pending socket error (`SO_ERROR`).
    Error(i32),
    /// Controls bypassing normal outgoing route selection (`SO_DONTROUTE`).
    DontRoute(bool),
    /// Queries or requests the send-buffer capacity in bytes (`SO_SNDBUF`).
    SendBuffer(usize),
    /// Queries or requests the receive-buffer capacity in bytes (`SO_RCVBUF`).
    ReceiveBuffer(usize),
    /// Enables transport keepalive probes on connected sockets (`SO_KEEPALIVE`).
    KeepAlive(bool),
    /// Enables linger at final close and sets its duration in seconds (SO_LINGER).
    Linger([i32; 2]),
    /// Sets the timeout applied while waiting for send progress (`SO_SNDTIMEO`).
    SendTimeout(Duration),
    /// Sets the timeout applied while waiting for receive data (`SO_RCVTIMEO`).
    ReceiveTimeout(Duration),
    /// Requests a send-buffer capacity in bytes without policy clamping.
    SendBufferForce(usize),
    /// Requests receive capacity above the ordinary limit after a privilege check.
    ReceiveBufferForce(usize),
    /// Enables passing sender credentials with Unix-domain socket traffic.
    PassCredentials(bool),
    /// Enables receive timestamps on Unix-domain datagram messages.
    ReceiveTimestamp(bool),
    /// Carries or reads Unix peer credentials for credential-aware transports.
    PeerCredentials(UnixCredentials),
    /// Reads the Linux socket type, such as stream or datagram.
    SocketType(i32),
    /// Reads the protocol number selected when the socket was created.
    SocketProtocol(i32),
    /// Reads the socket address family such as IPv4, IPv6, or Unix.
    SocketDomain(i32),
    /// Binds traffic to an interface, or clears the binding with `None`.
    BindToDevice(Option<InterfaceId>),
    /// Reads or sets the socket priority (`SO_PRIORITY`).
    Priority(i32),

    // --- TCP level options (TCP_*) ----
    /// Enables `TCP_NODELAY` to disable Nagle's algorithm.
    NoDelay(bool),
    /// Reads the live TCP_QUICKACK mode or requests an ACK policy change.
    TcpQuickAck(i32),
    /// Reads the TCP maximum segment size in bytes.
    MaxSegment(usize),
    /// Sets the TCP keepalive idle time in seconds (`TCP_KEEPIDLE`).
    TcpKeepIdle(u32),
    /// Sets the interval in seconds between TCP keepalive probes.
    TcpKeepInterval(u32),
    /// Sets the number of failed TCP keepalive probes before closing.
    TcpKeepCount(u32),
    /// Sets the TCP user timeout in milliseconds (`TCP_USER_TIMEOUT`).
    TcpUserTimeout(u32),
    /// Reads a transport-independent `TCP_INFO` snapshot.
    TcpInfo(TcpInfo),
    /// Reads or selects the TCP congestion-control algorithm.
    TcpCongestionControl(TcpCongestionControl),

    // ---- IP level options (IP_*) ----
    /// None uses the stack default; Some always contains a valid wire TTL.
    Ttl(Option<NonZeroU8>),
    /// Reads or sets the IPv4 type-of-service byte.
    IpTos(u8),
    /// Enables reporting the received IPv4 TTL in control messages.
    RecvTtl(bool),
    /// Reports IPv4 packet information on receive.
    RecvPacketInfo(bool),
    /// Enables reporting the received IPv4 TOS byte in control messages.
    RecvTos(bool),
    /// Enables reporting the received IPv6 traffic class in control messages.
    RecvTrafficClass(bool),
    /// Request IPV6_PKTINFO ancillary data on receive.
    RecvIpv6PacketInfo(bool),
    /// Request IPV6_HOPLIMIT ancillary data on receive.
    RecvIpv6HopLimit(bool),
    /// Sticky IPv6 output packet information (set only).
    Ipv6PacketInfo(Ipv6PacketInfo),
    /// Controls reporting of attached ICMP errors (`IP_RECVERR`).
    RecvErr(bool),
    /// Controls reporting of IPv6 errors independently of IPv4.
    RecvErrV6(bool),
    /// Reads the cached path MTU of the connected route.
    PathMtu(u32),
    /// Reads or sets the Linux `IP_MTU_DISCOVER` mode.
    IpMtuDiscover(u8),

    // ---- Extra options ----
    /// Toggles non-blocking behavior independently of `MSG_DONTWAIT`.
    NonBlocking(bool),
}

/// Trait for configurable socket-like objects.
#[enum_dispatch]
pub trait Configurable {
    /// Get a socket option, returns `true` if the socket supports the option.
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool>;
    /// Set a socket option, returns `true` if the socket supports the option.
    fn set_option_inner(&self, opt: SetSocketOption) -> NetResult<bool>;

    /// Get a socket option. Dispatches to [`Configurable::get_option_inner`].
    fn get_option(&self, mut opt: GetSocketOption) -> NetResult {
        self.get_option_inner(&mut opt).and_then(|supported| {
            if !supported {
                Err(NetError::ProtocolOptionUnsupported)
            } else {
                Ok(())
            }
        })
    }
    /// Set a socket option. Dispatches to [`Configurable::set_option_inner`].
    fn set_option(&self, opt: SetSocketOption) -> NetResult {
        self.set_option_inner(opt).and_then(|supported| {
            if !supported {
                Err(NetError::ProtocolOptionUnsupported)
            } else {
                Ok(())
            }
        })
    }
}
