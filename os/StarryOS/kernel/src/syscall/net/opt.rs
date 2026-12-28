use alloc::{sync::Arc, vec};
use core::num::NonZeroU8;

use ax_net::{
    InterfaceId, SocketOps,
    options::{
        Configurable, DEFAULT_IP_TTL, GetSocketOption, SetSocketOption, TcpCongestionControl,
        TcpInfo, TcpInfoOptions, TcpState,
    },
};
use bytemuck::AnyBitPattern;
use linux_raw_sys::net::{
    AF_INET, AF_INET6, IP_RECVTTL, IP_TOS, IP_TTL, IPPROTO_IPV6, IPV6_RECVTCLASS, IPV6_TCLASS,
    IPV6_V6ONLY, SOL_SOCKET, TCP_CONGESTION, TCP_INFO, TCPI_OPT_ECN, TCPI_OPT_ECN_SEEN,
    TCPI_OPT_SACK, TCPI_OPT_SYN_DATA, TCPI_OPT_TIMESTAMPS, TCPI_OPT_WSCALE, socklen_t, tcp_info,
};

use crate::{
    Errno, StarryError, StarryResult,
    file::{PacketSocket, Socket, get_file_like, netlink::NetlinkSocket},
    mm::{UserConstPtr, UserPtr, vm_write_slice},
};

const PROTO_TCP: u32 = linux_raw_sys::net::IPPROTO_TCP as u32;

const PROTO_IP: u32 = linux_raw_sys::net::IPPROTO_IP as u32;

const IP_TOS_ECN_MASK: u8 = 0x03;
const IFNAMSIZ: usize = 16;

// Linux stores congestion-control names in a fixed 16-byte field.
const TCP_CA_NAME_MAX: usize = 16;

/// Pins the socket object before importing any option arguments from userspace.
enum SockOptSocket {
    Network(Arc<Socket>),
    Netlink(Arc<NetlinkSocket>),
    Packet(Arc<PacketSocket>),
}

impl SockOptSocket {
    fn from_fd(fd: i32) -> StarryResult<Self> {
        let file = get_file_like(fd)?;
        let file = match file.downcast_arc::<Socket>() {
            Ok(socket) => return Ok(Self::Network(socket)),
            Err(file) => file,
        };
        let file = match file.downcast_arc::<NetlinkSocket>() {
            Ok(socket) => return Ok(Self::Netlink(socket)),
            Err(file) => file,
        };
        file.downcast_arc::<PacketSocket>()
            .map(Self::Packet)
            .map_err(|_| StarryError::NotASocket)
    }

    fn broadcast(&self) -> StarryResult<bool> {
        match self {
            Self::Network(socket) => {
                let mut enabled = false;
                socket.get_option(GetSocketOption::Broadcast(&mut enabled))?;
                Ok(enabled)
            }
            Self::Netlink(socket) => Ok(socket.broadcast()),
            Self::Packet(socket) => Ok(socket.broadcast()),
        }
    }

    fn set_broadcast(&self, enabled: bool) -> StarryResult<()> {
        match self {
            Self::Network(socket) => {
                socket.set_option(SetSocketOption::Broadcast(&enabled))?;
            }
            Self::Netlink(socket) => socket.set_broadcast(enabled),
            Self::Packet(socket) => socket.set_broadcast(enabled),
        }
        Ok(())
    }

    fn into_network(self) -> StarryResult<Arc<Socket>> {
        match self {
            Self::Network(socket) => Ok(socket),
            _ => Err(StarryError::NotASocket),
        }
    }
}

fn read_int_sockopt(
    current: &crate::task::UserTaskRef,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> crate::StarryResult<i32> {
    if (optlen as usize) < size_of::<i32>() {
        return Err(StarryError::InvalidInput);
    }
    optval.cast::<i32>().read(current)
}

fn read_ip_ttl(
    current: &crate::task::UserTaskRef,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> StarryResult<Option<NonZeroU8>> {
    if (optlen as i32) <= 0 {
        return Err(StarryError::InvalidInput);
    }
    let value = if optlen as usize >= size_of::<i32>() {
        optval.cast::<i32>().read(current)?
    } else {
        i32::from(optval.read(current)?)
    };
    if value == -1 {
        return Ok(None);
    }
    u8::try_from(value)
        .ok()
        .and_then(NonZeroU8::new)
        .map(Some)
        .ok_or(StarryError::InvalidInput)
}

fn write_ip_ttl(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    optval: UserPtr<u8>,
    optlen: UserPtr<socklen_t>,
) -> StarryResult<()> {
    let length = optlen.read(current)? as i32;
    if length < 0 {
        return Err(StarryError::InvalidInput);
    }
    let mut configured = None;
    socket.get_option(GetSocketOption::Ttl(&mut configured))?;
    let value = configured.map_or(DEFAULT_IP_TTL, NonZeroU8::get);
    write_ip_byte_option(current, optval, optlen, length, value)
}

fn write_ip_byte_option(
    current: &crate::task::UserTaskRef,
    optval: UserPtr<u8>,
    optlen: UserPtr<socklen_t>,
    length: i32,
    value: u8,
) -> StarryResult<()> {
    if length < 0 {
        return Err(StarryError::InvalidInput);
    }
    let written = match length {
        0 => 0,
        1..=3 => 1,
        _ => size_of::<i32>() as socklen_t,
    };
    // Linux commits the output length before the value, including overlapping
    // buffers and a value copy that faults after the length has been written.
    optlen.write(current, written)?;
    match written {
        0 => Ok(()),
        1 => optval.write(current, value),
        _ => vm_write_slice(current, optval.as_ptr(), &i32::from(value).to_ne_bytes())
            .map_err(Into::into),
    }
}

fn read_ip_bool_sockopt(
    current: &crate::task::UserTaskRef,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> StarryResult<bool> {
    if (optlen as i32) < 0 {
        return Err(StarryError::InvalidInput);
    }
    // Linux reads no value for zero length, one byte for a short integer,
    // and only the first native integer when trailing bytes are supplied.
    if optlen == 0 {
        Ok(false)
    } else if (optlen as usize) < size_of::<i32>() {
        Ok(optval.read(current)? != 0)
    } else {
        Ok(optval.cast::<i32>().read(current)? != 0)
    }
}

fn write_ip_bool_sockopt(
    current: &crate::task::UserTaskRef,
    optval: UserPtr<u8>,
    optlen: UserPtr<socklen_t>,
    requested_len: socklen_t,
    enabled: bool,
) -> StarryResult<()> {
    if (requested_len as i32) < 0 {
        return Err(StarryError::InvalidInput);
    }
    let copy_len = if requested_len == 0 {
        0
    } else if (requested_len as usize) < size_of::<i32>() {
        1
    } else {
        size_of::<i32>() as socklen_t
    };
    // Linux publishes the copied length even if the following value copy faults.
    optlen.write(current, copy_len)?;
    match copy_len {
        0 => Ok(()),
        1 => optval.write(current, u8::from(enabled)),
        _ => optval.cast::<i32>().write(current, i32::from(enabled)),
    }
}

fn normalize_ip_tos(value: i32) -> u8 {
    (value as u8) & !IP_TOS_ECN_MASK
}

fn normalize_ipv6_tclass(value: i32) -> StarryResult<u8> {
    if value == -1 {
        return Ok(0);
    }
    if !(0..=u8::MAX as i32).contains(&value) {
        return Err(StarryError::InvalidInput);
    }
    Ok(normalize_ip_tos(value))
}

fn read_bind_to_device(
    socket: &Socket,
    current: &crate::task::UserTaskRef,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> StarryResult<Option<InterfaceId>> {
    if optlen == 0 {
        return Ok(None);
    }
    // Linux copies at most IFNAMSIZ - 1 input bytes and supplies its own NUL.
    // Bound the user-controlled length before allocating kernel storage.
    let copy_len = (optlen as usize).min(IFNAMSIZ - 1);
    let buf = optval.read_slice(current, copy_len)?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    if end == 0 {
        return Ok(None);
    }
    let name = core::str::from_utf8(&buf[..end]).map_err(|_| StarryError::InvalidInput)?;
    socket
        .network()
        .interface_by_name(name)
        .map(|info| Some(info.id))
        .ok_or(StarryError::NoSuchDevice)
}

fn write_bind_to_device(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    optval: UserPtr<u8>,
    optlen: &mut socklen_t,
) -> StarryResult<()> {
    let mut binding = None;
    socket.get_option(GetSocketOption::BindToDevice(&mut binding))?;
    let name = binding
        .and_then(|id| socket.network().interface_by_id(id))
        .map(|info| info.name)
        .unwrap_or_default();
    let bytes = name.as_bytes();
    let write_len = (*optlen as usize).min(bytes.len() + 1);
    *optlen = write_len as socklen_t;
    if write_len == 0 {
        return Ok(());
    }
    let mut out = vec![0u8; write_len];
    let name_len = write_len.saturating_sub(1).min(bytes.len());
    out[..name_len].copy_from_slice(&bytes[..name_len]);
    Ok(vm_write_slice(current, optval.as_ptr(), &out)?)
}

fn tcp_state_to_linux(state: TcpState) -> u8 {
    match state {
        TcpState::Established => 1,
        TcpState::SynSent => 2,
        TcpState::SynReceived => 3,
        TcpState::FinWait1 => 4,
        TcpState::FinWait2 => 5,
        TcpState::TimeWait => 6,
        TcpState::Closed => 7,
        TcpState::CloseWait => 8,
        TcpState::LastAck => 9,
        TcpState::Listen => 10,
        TcpState::Closing => 11,
    }
}

fn tcp_options_to_linux(options: TcpInfoOptions) -> u8 {
    let mut raw = 0u8;
    if options.contains(TcpInfoOptions::TIMESTAMPS) {
        raw |= TCPI_OPT_TIMESTAMPS as u8;
    }
    if options.contains(TcpInfoOptions::SACK) {
        raw |= TCPI_OPT_SACK as u8;
    }
    if options.contains(TcpInfoOptions::WSCALE) {
        raw |= TCPI_OPT_WSCALE as u8;
    }
    if options.contains(TcpInfoOptions::ECN) {
        raw |= TCPI_OPT_ECN as u8;
    }
    if options.contains(TcpInfoOptions::ECN_SEEN) {
        raw |= TCPI_OPT_ECN_SEEN as u8;
    }
    if options.contains(TcpInfoOptions::SYN_DATA) {
        raw |= TCPI_OPT_SYN_DATA as u8;
    }
    raw
}

fn to_linux_tcp_info(info: TcpInfo) -> tcp_info {
    // SAFETY: linux-raw-sys tcp_info is a plain C data record. An all-zero
    // value is a valid baseline before the supported fields are filled below.
    let mut raw = unsafe { core::mem::zeroed::<tcp_info>() };
    raw.tcpi_state = tcp_state_to_linux(info.state);
    raw.tcpi_ca_state = info.ca_state;
    raw.tcpi_retransmits = info.retransmits;
    raw.tcpi_probes = info.probes;
    raw.tcpi_backoff = info.backoff;
    raw.tcpi_options = tcp_options_to_linux(info.options);
    raw.set_tcpi_snd_wscale(info.snd_wscale);
    raw.set_tcpi_rcv_wscale(info.rcv_wscale);
    raw.tcpi_rto = info.rto_micros;
    raw.tcpi_ato = info.ato_micros;
    raw.tcpi_snd_mss = info.snd_mss;
    raw.tcpi_rcv_mss = info.rcv_mss;
    raw.tcpi_notsent_bytes = info.notsent_bytes;
    raw.tcpi_pmtu = info.pmtu;
    raw.tcpi_advmss = info.advmss;
    raw.tcpi_snd_cwnd = info.snd_cwnd;
    raw.tcpi_reordering = info.reordering;
    raw.tcpi_rcv_space = info.rcv_space;
    raw.tcpi_snd_wnd = info.snd_wnd;
    raw.tcpi_rcv_wnd = info.rcv_wnd;
    raw
}

fn write_tcp_info(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    optval: UserPtr<u8>,
    optlen: &mut socklen_t,
) -> crate::StarryResult<()> {
    let mut info = TcpInfo::default();
    socket.get_option(GetSocketOption::TcpInfo(&mut info))?;

    let write_len = (*optlen as usize).min(size_of::<tcp_info>());
    *optlen = write_len as socklen_t;
    if write_len == 0 {
        return Ok(());
    }

    let raw = to_linux_tcp_info(info);
    // SAFETY: raw lives for the whole copy and is viewed as its C byte layout.
    let raw_bytes = unsafe {
        core::slice::from_raw_parts(
            (&raw as *const tcp_info).cast::<u8>(),
            size_of::<tcp_info>(),
        )
    };
    Ok(vm_write_slice(
        current,
        optval.as_ptr(),
        &raw_bytes[..write_len],
    )?)
}

fn tcp_congestion_name(congestion_control: TcpCongestionControl) -> &'static [u8] {
    match congestion_control {
        TcpCongestionControl::None => b"none",
    }
}

fn write_tcp_congestion(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    optval: UserPtr<u8>,
    optlen: &mut socklen_t,
) -> StarryResult<()> {
    let mut congestion_control = TcpCongestionControl::default();
    socket.get_option(GetSocketOption::TcpCongestionControl(
        &mut congestion_control,
    ))?;

    let mut value = [0u8; TCP_CA_NAME_MAX];
    let name = tcp_congestion_name(congestion_control);
    value[..name.len()].copy_from_slice(name);

    let write_len = (*optlen as usize).min(value.len());
    *optlen = write_len as socklen_t;
    if write_len != 0 {
        vm_write_slice(current, optval.as_ptr(), &value[..write_len])?;
    }
    Ok(())
}

fn read_tcp_congestion(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> StarryResult<TcpCongestionControl> {
    if optlen == 0 {
        return Err(StarryError::InvalidInput);
    }

    // Linux reads at most TCP_CA_NAME_MAX - 1 bytes and appends a private
    // terminator before looking up the requested algorithm.
    let read_len = (optlen as usize).min(TCP_CA_NAME_MAX - 1);
    let value = optval.read_slice(current, read_len)?;
    let name_len = value.iter().position(|byte| *byte == 0).unwrap_or(read_len);
    let requested_name = &value[..name_len];

    let mut active = TcpCongestionControl::default();
    socket.get_option(GetSocketOption::TcpCongestionControl(&mut active))?;
    if requested_name == tcp_congestion_name(active) {
        Ok(active)
    } else {
        Err(StarryError::from(Errno::ENOENT))
    }
}

fn ensure_ipv6_socket(socket: &Socket) -> StarryResult<()> {
    if socket.ip_domain() == AF_INET6 {
        Ok(())
    } else {
        Err(StarryError::from(Errno::ENOPROTOOPT))
    }
}

mod conv {
    use core::mem::{align_of, size_of};

    use ax_net::options::UnixCredentials;
    use linux_raw_sys::{general::timeval, net::ucred};

    use crate::{StarryError, StarryResult, time::TimeValueLike};

    #[repr(C)]
    #[derive(Clone, Copy, bytemuck::NoUninit)]
    pub struct TimevalOutput {
        #[cfg(target_pointer_width = "64")]
        tv_sec: i64,
        #[cfg(target_pointer_width = "64")]
        tv_usec: i64,
        #[cfg(target_pointer_width = "32")]
        tv_sec: i32,
        #[cfg(target_pointer_width = "32")]
        tv_usec: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, bytemuck::NoUninit)]
    pub struct UcredOutput {
        pid: u32,
        uid: u32,
        gid: u32,
    }

    const _: () = {
        assert!(size_of::<TimevalOutput>() == size_of::<timeval>());
        assert!(align_of::<TimevalOutput>() == align_of::<timeval>());
        assert!(
            size_of::<Timeval64Output>()
                == size_of::<linux_raw_sys::general::__kernel_sock_timeval>()
        );
        assert!(size_of::<UcredOutput>() == size_of::<ucred>());
        assert!(align_of::<UcredOutput>() == align_of::<ucred>());
    };

    pub struct Int<T>(T);

    impl<T: TryFrom<i32> + TryInto<i32>> Int<T> {
        pub fn sys_to_rust(val: i32) -> StarryResult<T> {
            T::try_from(val).map_err(|_| StarryError::InvalidInput)
        }

        pub fn rust_to_sys(val: T) -> StarryResult<i32> {
            val.try_into().map_err(|_| StarryError::InvalidInput)
        }
    }

    pub struct IntBool;

    impl IntBool {
        pub fn sys_to_rust(val: i32) -> StarryResult<bool> {
            Ok(val != 0)
        }

        pub fn rust_to_sys(val: bool) -> StarryResult<i32> {
            Ok(val as _)
        }
    }

    pub struct Duration;

    impl Duration {
        pub fn sys_to_rust(val: timeval) -> StarryResult<core::time::Duration> {
            val.try_into_time_value()
        }

        pub fn rust_to_sys(val: core::time::Duration) -> crate::StarryResult<TimevalOutput> {
            let value = timeval::from_time_value(val);
            Ok(TimevalOutput {
                tv_sec: value.tv_sec as _,
                tv_usec: value.tv_usec as _,
            })
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, bytemuck::NoUninit)]
    pub struct Timeval64Output {
        tv_sec: i64,
        tv_usec: i64,
    }

    pub struct Duration64;

    impl Duration64 {
        pub fn sys_to_rust(val: linux_raw_sys::general::__kernel_sock_timeval) -> StarryResult<core::time::Duration> {
            if val.tv_sec < 0 || val.tv_usec < 0 || val.tv_usec >= 1_000_000 {
                return Err(StarryError::InvalidInput);
            }
            Ok(core::time::Duration::new(val.tv_sec as u64, val.tv_usec as u32 * 1000))
        }

        pub fn rust_to_sys(val: core::time::Duration) -> crate::StarryResult<Timeval64Output> {
            Ok(Timeval64Output {
                tv_sec: val.as_secs() as i64,
                tv_usec: val.subsec_micros() as i64,
            })
        }
    }

    pub struct Ucred;

    impl Ucred {
        pub fn sys_to_rust(val: ucred) -> StarryResult<UnixCredentials> {
            Ok(UnixCredentials::from_parts(val.pid, val.uid, val.gid))
        }

        pub fn rust_to_sys(val: UnixCredentials) -> StarryResult<UcredOutput> {
            let val = crate::file::Socket::project_unix_credentials(&val);
            Ok(UcredOutput {
                pid: val.pid,
                uid: val.uid,
                gid: val.gid,
            })
        }
    }
}

// Raw UAPI socket-option numbers shared by the 32-bit and 64-bit ABI; the
// legacy and time64 forms must both be accepted on every target.
const ABI_SO_RCVTIMEO_OLD: u32 = 20;
const ABI_SO_RCVTIMEO_NEW: u32 = 66;
const ABI_SO_SNDTIMEO_OLD: u32 = 21;
const ABI_SO_SNDTIMEO_NEW: u32 = 67;
const ABI_SO_TIMESTAMP_OLD: u32 = 29;
const ABI_SO_TIMESTAMP_NEW: u32 = 63;

fn timestamp_option_enabled(enabled: bool, new: bool, optname: u32) -> bool {
    enabled && new == (optname == ABI_SO_TIMESTAMP_NEW)
}

macro_rules! call_dispatch {
    ($dispatch:ident, $pat:expr) => {{
        use conv::*;
        use linux_raw_sys::net::*;

        call_dispatch! {
            $dispatch, $pat,
            // ---- Implemented socket options ----
            (SOL_SOCKET, SO_REUSEADDR) => ReuseAddress as IntBool,
            (SOL_SOCKET, SO_REUSEPORT) => ReusePort as IntBool,
            (SOL_SOCKET, SO_ERROR) => Error,
            (SOL_SOCKET, SO_DONTROUTE) => DontRoute as IntBool,   // stored but routing logic ignores it
            (SOL_SOCKET, SO_SNDBUF) => SendBuffer as Int<usize>,  // TODO: set is no-op, smoltcp uses fixed buffer
            (SOL_SOCKET, SO_RCVBUF) => ReceiveBuffer as Int<usize>,// TODO: set is no-op, smoltcp uses fixed buffer
            (SOL_SOCKET, SO_KEEPALIVE) => KeepAlive as IntBool,
            (SOL_SOCKET, ABI_SO_RCVTIMEO_OLD) => ReceiveTimeout as Duration,
            (SOL_SOCKET, ABI_SO_RCVTIMEO_NEW) => ReceiveTimeout as Duration64,
            (SOL_SOCKET, ABI_SO_SNDTIMEO_OLD) => SendTimeout as Duration,
            (SOL_SOCKET, ABI_SO_SNDTIMEO_NEW) => SendTimeout as Duration64,
            (SOL_SOCKET, SO_PASSCRED) => PassCredentials as IntBool, // TODO: set accepted but no-op for non-unix
            (SOL_SOCKET, SO_PEERCRED) => PeerCredentials as Ucred,
            (SOL_SOCKET, SO_TYPE) => SocketType as Int<i32>,       // read-only
            (SOL_SOCKET, SO_PROTOCOL) => SocketProtocol as Int<i32>,// read-only
            (SOL_SOCKET, SO_DOMAIN) => SocketDomain as Int<i32>,   // read-only
            (SOL_SOCKET, SO_PRIORITY) => Priority as Int<i32>,      // stored; qdisc/device priority is not modeled

            (PROTO_TCP, TCP_NODELAY) => NoDelay as IntBool,
            (PROTO_TCP, TCP_MAXSEG) => MaxSegment as Int<usize>,  // TODO: hardcoded 1460, get actual MSS
            (PROTO_TCP, TCP_KEEPIDLE) => TcpKeepIdle as Int<u32>,
            (PROTO_TCP, TCP_KEEPINTVL) => TcpKeepInterval as Int<u32>,
            (PROTO_TCP, TCP_KEEPCNT) => TcpKeepCount as Int<u32>,
            (PROTO_TCP, TCP_USER_TIMEOUT) => TcpUserTimeout as Int<u32>,

            (PROTO_IP, linux_raw_sys::net::IP_RECVTOS) => RecvTos as IntBool,
            (PROTO_IP, IP_RECVERR) => RecvErr as IntBool,  // TODO: hardcoded false, no errqueue support
            // Path-MTU discovery mode is stored for ABI compatibility (dnsmasq TFTP sets
            // IP_PMTUDISC_DONT on its transfer socket and aborts the transfer if the call fails);
            // smoltcp does not model path-MTU discovery, so it has no wire effect.
            (PROTO_IP, linux_raw_sys::net::IP_MTU_DISCOVER) => IpMtuDiscover as Int<u8>,
            // ---- Not yet implemented (add as needed) ----
            // (SOL_SOCKET, SO_LINGER) => ...,         // TODO: needs close() linger semantics
            // (SOL_SOCKET, SO_RCVLOWAT) => ...,       // TODO: needs kernel support
            // (SOL_SOCKET, SO_SNDLOWAT) => ...,       // TODO: needs kernel support
            // (PROTO_TCP, TCP_CORK) => ...,           // TODO: needs smoltcp support
            // (PROTO_TCP, TCP_DEFER_ACCEPT) => ...,   // TODO: needs kernel support
            // (PROTO_TCP, TCP_QUICKACK) => ...,       // TODO: needs kernel support
            // (PROTO_TCP, TCP_SYNCNT) => ...,         // TODO: needs kernel support
            // (PROTO_TCP, TCP_WINDOW_CLAMP) => ...,   // TODO: needs kernel support
            // (PROTO_IP, IP_OPTIONS) => ...,          // TODO: needs kernel support
            // (IPPROTO_IPV6, IPV6_V6ONLY) => ...,     // TODO: currently hardcoded inline
        }
    }};
    ($dispatch:ident, $in:expr, $($pat:pat => $which:ident $(as $conv:ty)?),* $(,)?) => {
        match $in {
            $(
                $pat => {
                    dispatch!($which $(as $conv)?);
                }
            )*
            unsupported => {
                debug!("unsupported sockopt (level, optname) = {:?}", unsupported);
                return Err(StarryError::from(Errno::ENOPROTOOPT));
            }
        }
    }
}

pub fn sys_getsockopt(
    current: &crate::task::UserTaskRef,
    fd: i32,
    level: u32,
    optname: u32,
    optval: UserPtr<u8>,
    optlen: UserPtr<socklen_t>,
) -> crate::StarryResult<isize> {
    let socket_file = SockOptSocket::from_fd(fd)?;
    if level == PROTO_IP && optname == IP_TTL {
        let socket = socket_file.into_network()?;
        write_ip_ttl(current, &socket, optval, optlen)?;
        return Ok(0);
    }
    let optlen_ptr = optlen;
    let initial_optlen = optlen_ptr.read(current)?;
    let mut optlen = initial_optlen;
    debug!(
        "sys_getsockopt <= fd: {}, level: {}, optname: {}, optval: {:?}, optlen: {}",
        fd,
        level,
        optname,
        optval.address(),
        initial_optlen,
    );

    fn write_fixed<T: bytemuck::NoUninit>(
        current: &crate::task::UserTaskRef,
        val: UserPtr<u8>,
        len_ptr: UserPtr<socklen_t>,
        len: socklen_t,
        value: T,
    ) -> StarryResult<()> {
        if (len as usize) < size_of::<T>() {
            return Err(StarryError::InvalidInput);
        }
        val.cast().write(current, value)?;
        len_ptr.write(current, size_of::<T>() as socklen_t)
    }

    if (level, optname)
        == (
            linux_raw_sys::net::SOL_SOCKET,
            linux_raw_sys::net::SO_BROADCAST,
        )
    {
        if (optlen as i32) < 0 {
            return Err(StarryError::InvalidInput);
        }
        let value = i32::from(socket_file.broadcast()?).to_ne_bytes();
        let write_len = (optlen as usize).min(value.len());
        if write_len != 0 {
            optval.write_slice(current, &value[..write_len])?;
        }
        optlen_ptr.write(current, write_len as socklen_t)?;
        return Ok(0);
    }

    if let SockOptSocket::Netlink(ref socket) = socket_file {
        use linux_raw_sys::{
            net::{
                AF_NETLINK, SO_DOMAIN, SO_PASSCRED, SO_PROTOCOL, SO_REUSEADDR, SO_TYPE,
                SOL_NETLINK, SOL_SOCKET,
            },
            netlink::{NETLINK_LIST_MEMBERSHIPS, NETLINK_PKTINFO},
        };

        if (level, optname) == (SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS) {
            let (words, count) = socket.membership_words();
            let copied = count.min(optlen as usize / size_of::<u32>());
            if copied != 0 {
                vm_write_slice(
                    current,
                    optval.as_ptr(),
                    bytemuck::cast_slice(&words[..copied]),
                )?;
            }
            optlen_ptr.write(current, (count * size_of::<u32>()) as socklen_t)?;
            return Ok(0);
        }

        let value = match (level, optname) {
            (SOL_NETLINK, NETLINK_PKTINFO) => Some(i32::from(socket.pktinfo())),
            (SOL_SOCKET, SO_REUSEADDR) => Some(i32::from(socket.reuse_address())),
            (SOL_SOCKET, SO_PASSCRED) => Some(i32::from(socket.passcred())),
            (SOL_SOCKET, SO_TYPE) => Some(socket.socket_type() as i32),
            (SOL_SOCKET, SO_DOMAIN) => Some(AF_NETLINK as i32),
            (SOL_SOCKET, SO_PROTOCOL) => Some(socket.protocol() as i32),
            _ => None,
        };
        if let Some(value) = value {
            if (optlen as i32) < 0 {
                return Err(StarryError::InvalidInput);
            }
            let copied = (optlen as usize).min(size_of::<i32>());
            if copied != 0 {
                vm_write_slice(current, optval.as_ptr(), &value.to_ne_bytes()[..copied])?;
            }
            optlen_ptr.write(current, copied as socklen_t)?;
            return Ok(0);
        }
    }
    let socket = socket_file.into_network()?;

    if level == SOL_SOCKET && matches!(optname, ABI_SO_TIMESTAMP_OLD | ABI_SO_TIMESTAMP_NEW) {
        let mut enabled = false;
        socket.get_option(GetSocketOption::ReceiveTimestamp(&mut enabled))?;
        let value = timestamp_option_enabled(enabled, socket.receive_timestamp_new(), optname);
        write_fixed(current, optval, optlen_ptr, optlen, i32::from(value))?;
        return Ok(0);
    }

    if level == PROTO_IP && optname == IP_RECVTTL {
        let mut enabled = false;
        socket.get_option(GetSocketOption::RecvTtl(&mut enabled))?;
        write_ip_bool_sockopt(current, optval, optlen_ptr, optlen, enabled)?;
        return Ok(0);
    }

    // SO_TYPE is normally implied by the kernel socket variant. Raw and Unix
    // transports have multiple Linux-visible socket types, so query their
    // per-socket options instead.
    {
        use ax_net::Socket as SocketInner;
        use linux_raw_sys::net::{
            SO_ACCEPTCONN, SO_BINDTODEVICE, SO_TYPE, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET,
        };

        if level == SOL_SOCKET && optname == SO_ACCEPTCONN {
            write_fixed(
                current,
                optval,
                optlen_ptr,
                optlen,
                socket.is_listening() as i32,
            )?;
            return Ok(0);
        }
        if level == SOL_SOCKET && optname == SO_TYPE {
            if optlen == 0 {
                return Ok(0);
            }
            let so_type: i32 = match &**socket {
                SocketInner::Tcp(_) => SOCK_STREAM as i32,
                SocketInner::Udp(_) => SOCK_DGRAM as i32,
                SocketInner::Raw(_) | SocketInner::Unix(_) => {
                    let mut t = 0i32;
                    socket.get_option(GetSocketOption::SocketType(&mut t))?;
                    t
                }
                SocketInner::Vsock(_) => SOCK_STREAM as i32,
            };
            write_fixed(current, optval, optlen_ptr, optlen, so_type)?;
            return Ok(0);
        }
        if level == SOL_SOCKET && optname == SO_BINDTODEVICE {
            write_bind_to_device(current, &socket, optval, &mut optlen)?;
            optlen_ptr.write(current, optlen)?;
            return Ok(0);
        }
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_V6ONLY {
        // TODO: Store and enforce IPV6_V6ONLY once native IPv6 sockets exist.
        write_fixed(current, optval, optlen_ptr, optlen, 0_i32)?;
        return Ok(0);
    }

    if level == PROTO_IP && optname == IP_TOS {
        let mut tos = 0;
        socket.get_option(GetSocketOption::IpTos(&mut tos))?;
        write_fixed(current, optval, optlen_ptr, optlen, i32::from(tos))?;
        return Ok(0);
    }

    if level == PROTO_IP && optname == linux_raw_sys::net::IP_PKTINFO {
        if !socket.is_inet() {
            return Err(StarryError::OperationNotSupported);
        }
        let mut enabled = false;
        socket.get_option(GetSocketOption::RecvPacketInfo(&mut enabled))?;
        write_ip_byte_option(
            current,
            optval,
            optlen_ptr,
            optlen as i32,
            u8::from(enabled),
        )?;
        return Ok(0);
    }

    // Native IPv6 packet-info delivery is not implemented. Keep its existing
    // option handling separate from the implemented IPv4 receive flag.
    {
        use linux_raw_sys::net::{IPV6_PKTINFO, IPV6_RECVPKTINFO};
        if level == IPPROTO_IPV6 as u32 && (optname == IPV6_RECVPKTINFO || optname == IPV6_PKTINFO)
        {
            ensure_ipv6_socket(&socket)?;
            write_fixed(current, optval, optlen_ptr, optlen, 0_i32)?;
            return Ok(0);
        }
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_TCLASS {
        ensure_ipv6_socket(&socket)?;
        let mut tclass = 0;
        socket.get_option(GetSocketOption::IpTos(&mut tclass))?;
        write_fixed(current, optval, optlen_ptr, optlen, i32::from(tclass))?;
        return Ok(0);
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_RECVTCLASS {
        ensure_ipv6_socket(&socket)?;
        let mut enabled = false;
        socket.get_option(GetSocketOption::RecvTrafficClass(&mut enabled))?;
        write_fixed(current, optval, optlen_ptr, optlen, enabled as i32)?;
        return Ok(0);
    }

    {
        use ax_net::Socket as SocketInner;
        if level == PROTO_TCP && optname == TCP_INFO {
            if socket.ip_domain() == AF_INET && matches!(&**socket, SocketInner::Udp(_)) {
                return Err(StarryError::from(Errno::EOPNOTSUPP));
            } else {
                write_tcp_info(current, &socket, optval, &mut optlen)?;
                optlen_ptr.write(current, optlen)?;
                return Ok(0);
            }
        }
    }

    if level == PROTO_TCP && optname == TCP_CONGESTION {
        write_tcp_congestion(current, &socket, optval, &mut optlen)?;
        optlen_ptr.write(current, optlen)?;
        return Ok(0);
    }

    macro_rules! dispatch {
        ($which:ident) => {
            let mut val = Default::default();
            socket.get_option(GetSocketOption::$which(&mut val))?;
            write_fixed(current, optval, optlen_ptr, optlen, val)?;
        };
        ($which:ident as $conv:ty) => {
            let mut val = Default::default();
            socket.get_option(GetSocketOption::$which(&mut val))?;
            write_fixed(
                current,
                optval,
                optlen_ptr,
                optlen,
                <$conv>::rust_to_sys(val)?,
            )?;
        };
    }
    call_dispatch!(dispatch, (level, optname));

    Ok(0)
}

pub fn sys_setsockopt(
    current: &crate::task::UserTaskRef,
    fd: i32,
    level: u32,
    optname: u32,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> StarryResult<isize> {
    let socket_file = SockOptSocket::from_fd(fd)?;
    debug!(
        "sys_setsockopt <= fd: {}, level: {}, optname: {}, optval: {:?}, optlen: {}",
        fd,
        level,
        optname,
        optval.address(),
        optlen
    );

    if (level, optname)
        == (
            linux_raw_sys::net::SOL_SOCKET,
            linux_raw_sys::net::SO_BROADCAST,
        )
    {
        if (optlen as i32) < 0 {
            return Err(StarryError::InvalidInput);
        }
        let enabled = read_int_sockopt(current, optval, optlen)? != 0;
        socket_file.set_broadcast(enabled)?;
        return Ok(0);
    }

    if let SockOptSocket::Netlink(ref socket) = socket_file {
        use linux_raw_sys::{
            net::{
                SO_ATTACH_FILTER, SO_LOCK_FILTER, SO_PASSCRED, SO_RCVBUF, SO_RCVBUFFORCE,
                SO_REUSEADDR, SO_SNDBUF, SO_SNDBUFFORCE, SOL_NETLINK, SOL_SOCKET,
            },
            netlink::{NETLINK_ADD_MEMBERSHIP, NETLINK_DROP_MEMBERSHIP, NETLINK_PKTINFO},
        };

        match (level, optname) {
            (SOL_NETLINK, NETLINK_PKTINFO) => {
                let enabled = optlen as usize >= size_of::<i32>()
                    && read_int_sockopt(current, optval, optlen)? != 0;
                socket.set_pktinfo(enabled);
                return Ok(0);
            }
            (SOL_NETLINK, NETLINK_ADD_MEMBERSHIP | NETLINK_DROP_MEMBERSHIP) => {
                let group = read_int_sockopt(current, optval, optlen)? as u32;
                socket.set_membership(group, optname == NETLINK_ADD_MEMBERSHIP)?;
                return Ok(0);
            }
            (SOL_SOCKET, SO_ATTACH_FILTER | SO_LOCK_FILTER) => {
                return Ok(0);
            }
            (SOL_SOCKET, SO_RCVBUF | SO_RCVBUFFORCE) => {
                let value = read_int_sockopt(current, optval, optlen)?;
                socket.set_receive_buffer_size(value.max(0) as usize);
                return Ok(0);
            }
            (SOL_SOCKET, SO_SNDBUF | SO_SNDBUFFORCE) => {
                // Starry netlink handles send requests synchronously and does
                // not have a byte-counted send queue yet. Accept the option so
                // iproute2 can finish socket setup; the receive side is also
                // only partially modeled and still uses a fixed message limit.
                let _ = read_int_sockopt(current, optval, optlen)?;
                return Ok(0);
            }
            (SOL_SOCKET, SO_PASSCRED) => {
                let value = read_int_sockopt(current, optval, optlen)?;
                socket.set_passcred(value != 0);
                return Ok(0);
            }
            (SOL_SOCKET, SO_REUSEADDR) => {
                // Linux accepts this generic socket option before netlink
                // bind. Netlink port and multicast-group binding in Starry
                // does not use local-address reuse to resolve conflicts.
                socket.set_reuse_address(read_int_sockopt(current, optval, optlen)? != 0);
                return Ok(0);
            }
            _ => return Err(StarryError::from(Errno::ENOPROTOOPT)),
        }
    }

    let socket = socket_file.into_network()?;
    {
        use linux_raw_sys::net::{SO_BINDTODEVICE, SOL_SOCKET};
        if (level, optname) == (SOL_SOCKET, SO_BINDTODEVICE) {
            let binding = read_bind_to_device(&socket, current, optval, optlen)?;
            socket.set_option(SetSocketOption::BindToDevice(&binding))?;
            return Ok(0);
        }
    }

    fn get<T: AnyBitPattern>(
        current: &crate::task::UserTaskRef,
        val: UserConstPtr<u8>,
        len: socklen_t,
    ) -> crate::StarryResult<T> {
        if len as usize != size_of::<T>() {
            return Err(StarryError::InvalidInput);
        }
        val.cast().read(current)
    }

    /// Reads an integer-only C ABI option record.
    ///
    /// # Safety
    ///
    /// Every bit pattern supplied by userspace must be a valid `T`.
    unsafe fn get_abi<T>(
        current: &crate::task::UserTaskRef,
        val: UserConstPtr<u8>,
        len: socklen_t,
    ) -> crate::StarryResult<T> {
        if len as usize != size_of::<T>() {
            return Err(crate::StarryError::InvalidInput);
        }
        // SAFETY: the caller supplies the validity contract for T.
        unsafe { val.cast().read_abi(current) }
    }

    if level == SOL_SOCKET && matches!(optname, ABI_SO_TIMESTAMP_OLD | ABI_SO_TIMESTAMP_NEW) {
        let enabled = get::<i32>(current, optval, optlen)? != 0;
        socket.set_option(SetSocketOption::ReceiveTimestamp(&enabled))?;
        socket.set_receive_timestamp_new(enabled && optname == ABI_SO_TIMESTAMP_NEW);
        return Ok(0);
    }

    if level == PROTO_IP && optname == IP_TTL {
        let ttl = read_ip_ttl(current, optval, optlen)?;
        socket.set_option(SetSocketOption::Ttl(&ttl))?;
        return Ok(0);
    }
    if level == PROTO_IP && optname == IP_RECVTTL {
        let enabled = read_ip_bool_sockopt(current, optval, optlen)?;
        socket.set_option(SetSocketOption::RecvTtl(&enabled))?;
        return Ok(0);
    }
    if level == PROTO_TCP && optname == TCP_INFO {
        return Err(StarryError::from(Errno::ENOPROTOOPT));
    }

    if level == PROTO_TCP && optname == TCP_CONGESTION {
        let congestion_control = read_tcp_congestion(current, &socket, optval, optlen)?;
        socket.set_option(SetSocketOption::TcpCongestionControl(&congestion_control))?;
        return Ok(0);
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_V6ONLY {
        // TODO: Store and enforce IPV6_V6ONLY once native IPv6 sockets exist.
        let _ = get::<i32>(current, optval, optlen)?;
        return Ok(0);
    }

    if level == PROTO_IP && optname == IP_TOS {
        let tos = normalize_ip_tos(get::<i32>(current, optval, optlen)?);
        socket.set_option(SetSocketOption::IpTos(&tos))?;
        return Ok(0);
    }

    if level == PROTO_IP && optname == linux_raw_sys::net::IP_PKTINFO {
        if !socket.is_inet() {
            return Err(StarryError::OperationNotSupported);
        }
        let enabled = match optlen as i32 {
            length if length < 0 => return Err(StarryError::InvalidInput),
            0 => false,
            1..=3 => optval.read(current)? != 0,
            _ => optval.cast::<i32>().read(current)? != 0,
        };
        socket.set_option(SetSocketOption::RecvPacketInfo(&enabled))?;
        return Ok(0);
    }

    // Native IPv6 packet-info delivery remains outside the IPv4 implementation.
    {
        use linux_raw_sys::net::{IPV6_PKTINFO, IPV6_RECVPKTINFO};
        if level == IPPROTO_IPV6 as u32 && (optname == IPV6_RECVPKTINFO || optname == IPV6_PKTINFO)
        {
            ensure_ipv6_socket(&socket)?;
            let _ = read_int_sockopt(current, optval, optlen)?;
            return Ok(0);
        }
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_TCLASS {
        ensure_ipv6_socket(&socket)?;
        let tclass = normalize_ipv6_tclass(get::<i32>(current, optval, optlen)?)?;
        socket.set_option(SetSocketOption::IpTos(&tclass))?;
        return Ok(0);
    }

    if level == IPPROTO_IPV6 as u32 && optname == IPV6_RECVTCLASS {
        ensure_ipv6_socket(&socket)?;
        let enabled = get::<i32>(current, optval, optlen)? != 0;
        socket.set_option(SetSocketOption::RecvTrafficClass(&enabled))?;
        return Ok(0);
    }

    macro_rules! dispatch {
        ($which:ident) => {
            let mut val = get(current, optval, optlen)?;
            socket.set_option(SetSocketOption::$which(&mut val))?;
        };
        ($which:ident as $conv:ty) => {
            // SAFETY: every conversion record in call_dispatch is a C ABI
            // structure made only of integer fields (currently timeval and
            // ucred), so all copied bit patterns are valid before conversion.
            let raw = unsafe { get_abi(current, optval, optlen)? };
            let mut val = <$conv>::sys_to_rust(raw)?;
            socket.set_option(SetSocketOption::$which(&mut val))?;
        };
    }
    call_dispatch!(dispatch, (level, optname));

    Ok(0)
}

#[cfg(all(test, not(axtest)))]
fn net_opt_normalization_rules_hold_for_test() -> bool {
    // normalize_ip_tos: strips ECN bits (lower 2 bits masked)
    assert!(normalize_ip_tos(0x00) == 0x00); // No TOS, no ECN
    assert!(normalize_ip_tos(0xFF) == 0xFC); // Full TOS, ECN stripped
    assert!(normalize_ip_tos(0x03) == 0x00); // Only ECN bits
    assert!(normalize_ip_tos(0xA4) == 0xA4); // High bits unchanged

    // normalize_ipv6_tclass: -1 maps to 0
    assert!(normalize_ipv6_tclass(-1).unwrap() == 0);

    // normalize_ipv6_tclass: valid range 0-255, then normalize_ip_tos applied
    assert!(normalize_ipv6_tclass(0).unwrap() == 0);
    assert!(normalize_ipv6_tclass(252).unwrap() == 252); // No ECN bits
    assert!(normalize_ipv6_tclass(128).unwrap() == 128); // High bits unchanged
    assert!(normalize_ipv6_tclass(255).unwrap() == 252); // ECN bits stripped by normalize_ip_tos

    // normalize_ipv6_tclass: out of range fails
    assert!(normalize_ipv6_tclass(256).is_err());
    assert!(normalize_ipv6_tclass(-2).is_err());

    // SO_TIMESTAMP_OLD and SO_TIMESTAMP_NEW report independent flavors.
    assert!(timestamp_option_enabled(true, false, ABI_SO_TIMESTAMP_OLD));
    assert!(!timestamp_option_enabled(true, false, ABI_SO_TIMESTAMP_NEW));
    assert!(!timestamp_option_enabled(true, true, ABI_SO_TIMESTAMP_OLD));
    assert!(timestamp_option_enabled(true, true, ABI_SO_TIMESTAMP_NEW));
    assert!(!timestamp_option_enabled(false, true, ABI_SO_TIMESTAMP_NEW));

    const {
        assert!(IP_TOS_ECN_MASK == 0x03);
        assert!(PROTO_TCP == 6);
        assert!(PROTO_IP == 0);
    }

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn net_opt_normalization_rules_hold() {
        assert!(super::net_opt_normalization_rules_hold_for_test());
    }
}
