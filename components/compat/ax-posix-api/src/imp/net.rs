use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    ffi::{c_char, c_int, c_void},
    mem::{size_of, size_of_val},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use ax_io::PollState;
use ax_net_runtime::{
    IpVersion, RecvFlags, RecvOptions, SendFlags, SendOptions, Shutdown, Socket as Endpoint,
    SocketAddrEx, SocketOps, TcpSocket, UdpSocket, blocking,
    options::{Configurable, GetSocketOption, SetSocketOption},
};
use axpoll::{IoEvents, Pollable};

use super::fd_ops::FileLike;
use crate::{PosixError, PosixResult, ctypes, utils::char_ptr_to_str};

/// Associates a runtime endpoint with the POSIX file table.
struct Socket(Endpoint);

impl Socket {
    fn add_to_fd_table(self) -> PosixResult<c_int> {
        super::fd_ops::add_file_like(Arc::new(self))
    }

    fn from_fd(fd: c_int) -> PosixResult<Arc<Self>> {
        let f = super::fd_ops::get_file_like(fd)?;
        f.into_any()
            .downcast::<Self>()
            .map_err(|_| PosixError::EINVAL)
    }

    fn readiness(&self) -> (IoEvents, u64) {
        let version = match &self.0 {
            Endpoint::Tcp(socket) => socket.readiness_version(),
            Endpoint::Udp(socket) => socket.readiness_version(),
            _ => unreachable!("only IP stream and datagram sockets are installed here"),
        };
        (self.0.poll(), version)
    }

    fn require_ipv6(&self) -> PosixResult {
        let mut domain = 0;
        self.0
            .get_option(GetSocketOption::SocketDomain(&mut domain))?;
        if domain != ctypes::AF_INET6 as c_int {
            return Err(PosixError::ENOPROTOOPT);
        }
        Ok(())
    }
}

impl FileLike for Socket {
    fn read(&self, buf: &mut [u8]) -> PosixResult<usize> {
        blocking::recv(&self.0, buf, &mut RecvOptions::default()).map_err(Into::into)
    }

    fn write(&self, buf: &[u8]) -> PosixResult<usize> {
        blocking::send(&self.0, buf, &mut SendOptions::default()).map_err(Into::into)
    }

    fn stat(&self) -> PosixResult<ctypes::stat> {
        // not really implemented
        let st_mode = 0o140000 | 0o777u32; // S_IFSOCK | rwxrwxrwx
        Ok(ctypes::stat {
            st_ino: 1,
            st_nlink: 1,
            st_mode,
            st_uid: 1000,
            st_gid: 1000,
            st_blksize: 4096,
            ..Default::default()
        })
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn core::any::Any + Send + Sync> {
        self
    }

    fn poll(&self) -> PosixResult<PollState> {
        let (events, version) = self.readiness();
        Ok(poll_state(events, version))
    }

    #[cfg(feature = "poll")]
    fn poll_revents(&self, requested: i16) -> PosixResult<i16> {
        let (events, version) = self.readiness();
        let mut flags = super::fd_ops::poll_revents(poll_state(events, version), requested);
        // Linux reports these unconditionally. In particular a failed connect
        // may be writable, and std only checks SO_ERROR on POLLERR or POLLHUP.
        if events.contains(IoEvents::ERR) {
            flags |= ctypes::POLLERR as i16;
        }
        if events.contains(IoEvents::HUP) {
            flags |= ctypes::POLLHUP as i16;
        }
        Ok(flags)
    }

    fn set_nonblocking(&self, nonblock: bool) -> PosixResult {
        self.0.set_option(SetSocketOption::NonBlocking(&nonblock))?;
        Ok(())
    }
}

impl From<SocketAddrV4> for ctypes::sockaddr_in {
    fn from(addr: SocketAddrV4) -> ctypes::sockaddr_in {
        ctypes::sockaddr_in {
            sin_family: ctypes::AF_INET as _,
            sin_port: addr.port().to_be(),
            sin_addr: ctypes::in_addr {
                // `s_addr` is stored as BE on all machines and the array is in BE order.
                // So the native endian conversion method is used so that it's never swapped.
                s_addr: u32::from_ne_bytes(addr.ip().octets()),
            },
            sin_zero: [0; 8],
            ..Default::default()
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

impl From<ctypes::sockaddr_in> for SocketAddrV4 {
    fn from(addr: ctypes::sockaddr_in) -> SocketAddrV4 {
        SocketAddrV4::new(
            Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()),
            u16::from_be(addr.sin_port),
        )
    }
}

// As in Rust's Unix socket adapter, flowinfo carries the raw ABI bits.
// Only the port needs a byte swap. Scope IDs are native interface indices.
impl From<SocketAddrV6> for ctypes::sockaddr_in6 {
    fn from(addr: SocketAddrV6) -> Self {
        let mut ip = ctypes::in6_addr::default();
        ip.__in6_union.__s6_addr = addr.ip().octets();
        Self {
            sin6_family: ctypes::AF_INET6 as _,
            sin6_port: addr.port().to_be(),
            sin6_flowinfo: addr.flowinfo(),
            sin6_addr: ip,
            sin6_scope_id: addr.scope_id(),
        }
    }
}

fn encode_addr(addr: SocketAddr) -> (ctypes::aibuf_sa, usize) {
    match addr {
        SocketAddr::V4(v4) => (
            ctypes::aibuf_sa { sin: v4.into() },
            size_of::<ctypes::sockaddr_in>(),
        ),
        SocketAddr::V6(v6) => (
            ctypes::aibuf_sa { sin6: v6.into() },
            size_of::<ctypes::sockaddr_in6>(),
        ),
    }
}

/// # Safety
/// A non-null address must expose the specified readable range with initialized ABI fields.
unsafe fn from_sockaddr(
    addr: *const ctypes::sockaddr,
    len: ctypes::socklen_t,
) -> PosixResult<SocketAddr> {
    let len = len as usize;
    if !(size_of::<ctypes::sa_family_t>()..=size_of::<ctypes::sockaddr_storage>()).contains(&len) {
        return Err(PosixError::EINVAL);
    }
    if addr.is_null() {
        return Err(PosixError::EFAULT);
    }
    // SAFETY: the checked prefix contains the native family field even for unaligned input.
    let family = unsafe { addr.cast::<ctypes::sa_family_t>().read_unaligned() };
    match u32::from(family) {
        ctypes::AF_INET => {
            if len < size_of::<ctypes::sockaddr_in>() {
                return Err(PosixError::EINVAL);
            }
            // SAFETY: the caller supplies the checked IPv4 fields. Skip unused sin_zero bytes.
            let v4 = addr.cast::<ctypes::sockaddr_in>();
            let (ip, port) = unsafe {
                (
                    (&raw const (*v4).sin_addr.s_addr).read_unaligned(),
                    (&raw const (*v4).sin_port).read_unaligned(),
                )
            };
            Ok(SocketAddr::from((ip.to_ne_bytes(), u16::from_be(port))))
        }
        ctypes::AF_INET6 => {
            // Linux also accepts the original RFC 2133 structure without scope_id.
            let prefix = core::mem::offset_of!(ctypes::sockaddr_in6, sin6_scope_id);
            if len < prefix {
                return Err(PosixError::EINVAL);
            }
            let mut v6 = ctypes::sockaddr_in6::default();
            let count = if len < size_of::<ctypes::sockaddr_in6>() {
                prefix
            } else {
                size_of::<ctypes::sockaddr_in6>()
            };
            // SAFETY: both ranges cover count bytes and the local cannot overlap input.
            unsafe {
                core::ptr::copy_nonoverlapping(addr.cast::<u8>(), (&raw mut v6).cast(), count);
            }
            // SAFETY: the entire 16-byte union is initialized in both accepted layouts.
            let ip = unsafe { v6.sin6_addr.__in6_union.__s6_addr };
            Ok(SocketAddr::V6(SocketAddrV6::new(
                ip.into(),
                u16::from_be(v6.sin6_port),
                v6.sin6_flowinfo,
                v6.sin6_scope_id,
            )))
        }
        _ => Err(PosixError::Errno(syscalls::Errno::EAFNOSUPPORT)),
    }
}

struct AddressOutput {
    addr: *mut ctypes::sockaddr,
    len: *mut ctypes::socklen_t,
    capacity: usize,
}

impl AddressOutput {
    /// # Safety
    /// Non-null len must be readable and writable. The address must be writable
    /// for its reported capacity. Both must remain exclusive until write returns.
    unsafe fn new(addr: *mut ctypes::sockaddr, len: *mut ctypes::socklen_t) -> PosixResult<Self> {
        if len.is_null() {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: len points to a live caller-owned socklen_t, possibly unaligned.
        let capacity = unsafe { len.read_unaligned() } as i32;
        if capacity < 0 {
            return Err(PosixError::EINVAL);
        }
        if addr.is_null() && capacity != 0 {
            return Err(PosixError::EFAULT);
        }
        Ok(Self {
            addr,
            len,
            capacity: capacity as usize,
        })
    }

    fn write(self, value: Option<SocketAddr>) {
        let mut size = 0;
        if let Some(value) = value {
            let (encoded, full) = encode_addr(value);
            size = full;
            let count = full.min(self.capacity);
            if count != 0 {
                // SAFETY: only copy the initialized union member, bounded by the
                // exclusive caller buffer checked before the socket operation.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (&raw const encoded).cast::<u8>(),
                        self.addr.cast(),
                        count,
                    );
                }
            }
        }
        // SAFETY: new requires writable length storage through this final access.
        unsafe {
            self.len.write_unaligned(size as _);
        }
    }
}

/// Create an socket for communication.
///
/// Return the socket file descriptor.
pub fn sys_socket(domain: c_int, socktype: c_int, protocol: c_int) -> c_int {
    debug!("sys_socket <= {domain} {socktype} {protocol}");
    let (domain, socktype, protocol) = (domain as u32, socktype as u32, protocol as u32);
    syscall_body!(sys_socket, {
        let version = match domain {
            ctypes::AF_INET => IpVersion::Ipv4,
            ctypes::AF_INET6 => IpVersion::Ipv6,
            _ => return Err(PosixError::Errno(syscalls::Errno::EAFNOSUPPORT)),
        };
        match (socktype, protocol) {
            (ctypes::SOCK_STREAM, 0 | ctypes::IPPROTO_TCP) => {
                Socket(TcpSocket::new(version).into()).add_to_fd_table()
            }
            (ctypes::SOCK_DGRAM, 0 | ctypes::IPPROTO_UDP) => {
                Socket(UdpSocket::new(version).into()).add_to_fd_table()
            }
            _ => Err(PosixError::Errno(syscalls::Errno::EPROTONOSUPPORT)),
        }
    })
}

/// Bind a address to a socket.
///
/// Return 0 if success.
///
/// # Safety
/// The non-null address must be readable for addrlen bytes with initialized address fields.
pub unsafe fn sys_bind(
    socket_fd: c_int,
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_bind <= {} {:#x} {}",
        socket_fd, socket_addr as usize, addrlen
    );
    syscall_body!(sys_bind, {
        // SAFETY: the syscall contract supplies readable fields within addrlen.
        let addr = unsafe { from_sockaddr(socket_addr, addrlen) }?;
        Socket::from_fd(socket_fd)?.0.bind(SocketAddrEx::Ip(addr))?;
        Ok(0)
    })
}

/// Connects the socket to the address specified.
///
/// Return 0 if success.
///
/// # Safety
/// The non-null address must be readable for addrlen bytes with initialized address fields.
pub unsafe fn sys_connect(
    socket_fd: c_int,
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_connect <= {} {:#x} {}",
        socket_fd, socket_addr as usize, addrlen
    );
    syscall_body!(sys_connect, {
        // SAFETY: the syscall contract supplies readable fields within addrlen.
        let addr = unsafe { from_sockaddr(socket_addr, addrlen) }?;
        blocking::connect(&Socket::from_fd(socket_fd)?.0, SocketAddrEx::Ip(addr))?;
        Ok(0)
    })
}

/// Send a message on a socket to the address specified.
///
/// Return the number of bytes sent if success.
///
/// # Safety
/// The non-null address must be readable for addrlen bytes with initialized address fields.
/// The payload must be readable for len bytes throughout the call.
pub unsafe fn sys_sendto(
    socket_fd: c_int,
    buf_ptr: *const c_void,
    len: ctypes::size_t,
    flag: c_int,
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> ctypes::ssize_t {
    debug!(
        "sys_sendto <= {} {:#x} {} {} {:#x} {}",
        socket_fd, buf_ptr as usize, len, flag, socket_addr as usize, addrlen
    );
    syscall_body!(sys_sendto, {
        if (buf_ptr.is_null() && len != 0) || len > isize::MAX as usize {
            return Err(PosixError::EFAULT);
        }
        let to = if socket_addr.is_null() {
            None
        } else {
            // SAFETY: the caller supplies readable address fields within addrlen.
            Some(SocketAddrEx::Ip(unsafe {
                from_sockaddr(socket_addr, addrlen)
            }?))
        };
        // SAFETY: the caller provides the checked non-empty readable payload.
        let buf = if len == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(buf_ptr.cast::<u8>(), len) }
        };
        let mut options = SendOptions {
            to,
            flags: SendFlags::from_bits_retain(flag as u32),
            ..SendOptions::default()
        };
        blocking::send(&Socket::from_fd(socket_fd)?.0, buf, &mut options).map_err(PosixError::from)
    })
}

/// Send a message on a socket to the address connected.
///
/// Return the number of bytes sent if success.
///
/// # Safety
/// The payload must be readable for len bytes throughout the call.
pub unsafe fn sys_send(
    socket_fd: c_int,
    buf_ptr: *const c_void,
    len: ctypes::size_t,
    flag: c_int,
) -> ctypes::ssize_t {
    // SAFETY: a null destination selects the connected peer, preserving the input range.
    unsafe { sys_sendto(socket_fd, buf_ptr, len, flag, core::ptr::null(), 0) }
}

/// Receive a message on a socket and get its source address.
///
/// Return the number of bytes received if success.
///
/// # Safety
/// The payload must be exclusively writable for len bytes throughout the call.
/// For address output, supply an exclusive read/write length and a disjoint
/// writable address buffer of that capacity for the duration of the call.
pub unsafe fn sys_recvfrom(
    socket_fd: c_int,
    buf_ptr: *mut c_void,
    len: ctypes::size_t,
    flag: c_int,
    socket_addr: *mut ctypes::sockaddr,
    addrlen: *mut ctypes::socklen_t,
) -> ctypes::ssize_t {
    debug!(
        "sys_recvfrom <= {} {:#x} {} {} {:#x} {:#x}",
        socket_fd, buf_ptr as usize, len, flag, socket_addr as usize, addrlen as usize
    );
    syscall_body!(sys_recvfrom, {
        let output = if socket_addr.is_null() {
            None
        } else {
            // SAFETY: the output pair remains exclusive across the receive.
            Some(unsafe { AddressOutput::new(socket_addr, addrlen) }?)
        };
        let socket = Socket::from_fd(socket_fd)?;
        if (buf_ptr.is_null() && len != 0) || len > isize::MAX as usize {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: the caller supplies an exclusive payload range separate from the output.
        let buf = if len == 0 {
            &mut []
        } else {
            unsafe { core::slice::from_raw_parts_mut(buf_ptr.cast::<u8>(), len) }
        };
        let mut flags = RecvFlags::empty();
        for (bit, option) in [
            (ctypes::MSG_PEEK, RecvFlags::PEEK),
            (ctypes::MSG_TRUNC, RecvFlags::TRUNCATE),
            (ctypes::MSG_DONTWAIT, RecvFlags::DONTWAIT),
            (ctypes::MSG_OOB, RecvFlags::OOB),
            (ctypes::MSG_ERRQUEUE, RecvFlags::ERRQUEUE),
        ] {
            flags.set(option, flag as u32 & bit != 0);
        }
        let report_source = output.is_some() && matches!(&socket.0, Endpoint::Udp(_));
        let mut source = SocketAddrEx::Ip(SocketAddr::from(([0; 4], 0)));
        let mut options = RecvOptions {
            from: report_source.then_some(&mut source),
            flags,
            ..RecvOptions::default()
        };
        let len = blocking::recv(&socket.0, buf, &mut options)?;
        if let Some(output) = output {
            output.write(if report_source {
                Some(source.into_ip()?)
            } else {
                None
            });
        }
        Ok(len)
    })
}

/// Receive a message on a socket.
///
/// Return the number of bytes received if success.
///
/// # Safety
/// The payload must be exclusively writable for len bytes throughout the call.
pub unsafe fn sys_recv(
    socket_fd: c_int,
    buf_ptr: *mut c_void,
    len: ctypes::size_t,
    flag: c_int,
) -> ctypes::ssize_t {
    // SAFETY: the caller supplies the payload. No address output is requested.
    unsafe {
        sys_recvfrom(
            socket_fd,
            buf_ptr,
            len,
            flag,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    }
}

/// Listen for connections on a socket
///
/// Return 0 if success.
pub fn sys_listen(socket_fd: c_int, backlog: c_int) -> c_int {
    debug!("sys_listen <= {socket_fd} {backlog}");
    syscall_body!(sys_listen, {
        if backlog < 0 && backlog != -1 {
            return Err(PosixError::EINVAL);
        }
        Socket::from_fd(socket_fd)?.0.listen(backlog as usize)?;
        Ok(0)
    })
}

/// Accept for connections on a socket
///
/// Return file descriptor for the accepted socket if success.
///
/// # Safety
/// For address output, supply an exclusive read/write length and a disjoint
/// writable address buffer of that capacity for the duration of the call.
pub unsafe fn sys_accept(
    socket_fd: c_int,
    socket_addr: *mut ctypes::sockaddr,
    socket_len: *mut ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_accept <= {} {:#x} {:#x}",
        socket_fd, socket_addr as usize, socket_len as usize
    );
    syscall_body!(sys_accept, {
        let output = if socket_addr.is_null() {
            None
        } else {
            // SAFETY: the output pair remains exclusive across accept.
            Some(unsafe { AddressOutput::new(socket_addr, socket_len) }?)
        };
        let new_socket = blocking::accept(&Socket::from_fd(socket_fd)?.0)?;
        if let Some(output) = output {
            output.write(Some(new_socket.peer_addr()?.into_ip()?));
        }
        Socket(new_socket).add_to_fd_table()
    })
}

/// Shut down a full-duplex connection.
///
/// Return 0 if success.
pub fn sys_shutdown(socket_fd: c_int, flag: c_int) -> c_int {
    debug!("sys_shutdown <= {socket_fd} {flag}");
    syscall_body!(sys_shutdown, {
        let socket = Socket::from_fd(socket_fd)?;
        let how = match flag as u32 {
            ctypes::SHUT_RD => Shutdown::Read,
            ctypes::SHUT_WR => Shutdown::Write,
            ctypes::SHUT_RDWR => Shutdown::Both,
            _ => return Err(PosixError::EINVAL),
        };
        socket.0.shutdown(how)?;
        Ok(0)
    })
}

/// Resolve numeric IPv4/IPv6 addresses (including numeric IPv6 zones) or
/// DNS names. Only numeric service ports are supported.
fn resolve_addresses(
    name: Option<&str>,
    port: u16,
    family: u32,
    flags: u32,
) -> PosixResult<Vec<SocketAddr>> {
    let passive = flags & ctypes::AI_PASSIVE != 0;
    let mut addresses = match name {
        None => vec![
            SocketAddr::from((
                if passive {
                    Ipv4Addr::UNSPECIFIED
                } else {
                    Ipv4Addr::LOCALHOST
                },
                port,
            )),
            SocketAddr::from((
                if passive {
                    Ipv6Addr::UNSPECIFIED
                } else {
                    Ipv6Addr::LOCALHOST
                },
                port,
            )),
        ],
        Some(host) if host.contains(':') => {
            let (ip, scope) = match host.split_once('%') {
                Some((ip, zone)) => (ip, zone.parse::<u32>().ok()),
                None => (host, Some(0)),
            };
            let (Ok(ip), Some(scope)) = (ip.parse::<Ipv6Addr>(), scope) else {
                return Ok(Vec::new());
            };
            vec![SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope))]
        }
        Some(host) => {
            if let Ok(ip) = host.parse::<Ipv4Addr>() {
                vec![SocketAddr::from((ip, port))]
            } else if flags & ctypes::AI_NUMERICHOST != 0 {
                return Ok(Vec::new());
            } else {
                let version = match family {
                    ctypes::AF_INET => Some(IpVersion::Ipv4),
                    ctypes::AF_INET6 => Some(IpVersion::Ipv6),
                    ctypes::AF_UNSPEC => None,
                    _ => return Ok(Vec::new()),
                };
                match ax_net_runtime::dns_query_for(host, version) {
                    Ok(addresses) => addresses
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, port))
                        .collect(),
                    Err(ax_net_runtime::NetError::NotFound) => return Ok(Vec::new()),
                    Err(error) => return Err(error.into()),
                }
            }
        }
    };
    addresses.retain(|addr| match family {
        ctypes::AF_UNSPEC => true,
        ctypes::AF_INET => addr.is_ipv4(),
        ctypes::AF_INET6 => addr.is_ipv6(),
        _ => false,
    });
    Ok(addresses)
}

/// Returns the number of resolved addresses. The caller owns the result list.
///
/// # Safety
/// Non-null strings must be readable through their NUL terminators. Non-null
/// hints must supply the four integer fields. The output slot must be exclusive
/// and writable for a pointer, disjoint from those inputs.
pub unsafe fn sys_getaddrinfo(
    nodename: *const c_char,
    servname: *const c_char,
    hints: *const ctypes::addrinfo,
    res: *mut *mut ctypes::addrinfo,
) -> c_int {
    syscall_body!(sys_getaddrinfo, {
        if res.is_null() {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: res is the caller's exclusive result slot.
        unsafe { res.write_unaligned(core::ptr::null_mut()) };
        if nodename.is_null() && servname.is_null() {
            return Ok(0);
        }
        let (family, flags, kind, proto) = if hints.is_null() {
            (ctypes::AF_UNSPEC, 0, 0, 0)
        } else {
            // SAFETY: only the initialized input fields are accessed. Pointer
            // fields and padding in the caller's hints may be uninitialized.
            unsafe {
                (
                    (&raw const (*hints).ai_family).read_unaligned() as u32,
                    (&raw const (*hints).ai_flags).read_unaligned() as u32,
                    (&raw const (*hints).ai_socktype).read_unaligned() as u32,
                    (&raw const (*hints).ai_protocol).read_unaligned() as u32,
                )
            }
        };
        let (kind, proto) = match (kind, proto) {
            (0 | ctypes::SOCK_STREAM, 0 | ctypes::IPPROTO_TCP) => {
                (ctypes::SOCK_STREAM, ctypes::IPPROTO_TCP)
            }
            (0 | ctypes::SOCK_DGRAM, 0 | ctypes::IPPROTO_UDP) => {
                (ctypes::SOCK_DGRAM, ctypes::IPPROTO_UDP)
            }
            _ => return Ok(0),
        };
        let port = if servname.is_null() {
            0
        } else {
            let Ok(port) = char_ptr_to_str(servname)?.parse::<u16>() else {
                return Ok(0);
            };
            port
        };
        let name = if nodename.is_null() {
            None
        } else {
            Some(char_ptr_to_str(nodename)?)
        };
        let addresses = resolve_addresses(name, port, family, flags)?;
        let len = addresses.len().min(ctypes::MAXADDRS as usize);
        if len == 0 {
            return Ok(0);
        }
        let mut out = Vec::with_capacity(len);
        for (i, addr) in addresses.into_iter().take(len).enumerate() {
            let (sa, size) = encode_addr(addr);
            out.push(ctypes::aibuf {
                ai: ctypes::addrinfo {
                    ai_family: if addr.is_ipv4() {
                        ctypes::AF_INET
                    } else {
                        ctypes::AF_INET6
                    } as _,
                    ai_socktype: kind as _,
                    ai_protocol: proto as _,
                    ai_addrlen: size as _,
                    ..Default::default()
                },
                sa,
                slot: i as i16,
                lock: [0],
                ref_: 0,
            });
        }
        out[0].ref_ = len as i16;
        // Link only after allocation has its final size and stable address.
        let list = Box::into_raw(out.into_boxed_slice()).cast::<ctypes::aibuf>();
        const _: () = assert!(core::mem::offset_of!(ctypes::aibuf, ai) == 0);
        for i in 0..len {
            // SAFETY: each node and its optional successor lie in the owned
            // slice. The first field is addrinfo and the union starts at sa.
            unsafe {
                let node = list.add(i);
                (*node).ai.ai_addr = (&raw mut (*node).sa).cast();
                if i + 1 < len {
                    (*node).ai.ai_next = node.add(1).cast();
                }
            }
        }
        // SAFETY: publish the list to the caller only after all links are valid.
        unsafe { res.write_unaligned(list.cast()) };
        Ok(len)
    })
}

/// Releases a result list returned by sys_getaddrinfo.
///
/// # Safety
/// A non-null pointer must be the original, uniquely owned list head returned
/// by sys_getaddrinfo and must not have been freed previously.
pub unsafe fn sys_freeaddrinfo(res: *mut ctypes::addrinfo) {
    if res.is_null() {
        return;
    }
    let list = res.cast::<ctypes::aibuf>();
    // SAFETY: the first addrinfo shares the allocation's base address. Its
    // private ref_ records the exact slice length used by Box::into_raw.
    unsafe {
        let len = (*list).ref_ as usize;
        drop(Box::from_raw(core::ptr::slice_from_raw_parts_mut(
            list, len,
        )));
    }
}

/// Get current address to which the socket sockfd is bound.
///
/// # Safety
/// For address output, supply an exclusive read/write length and a disjoint
/// writable address buffer of that capacity for the duration of the call.
pub unsafe fn sys_getsockname(
    sock_fd: c_int,
    addr: *mut ctypes::sockaddr,
    addrlen: *mut ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_getsockname <= {} {:#x} {:#x}",
        sock_fd, addr as usize, addrlen as usize
    );
    syscall_body!(sys_getsockname, {
        // SAFETY: both result buffers are exclusively available until return.
        let output = unsafe { AddressOutput::new(addr, addrlen) }?;
        output.write(Some(Socket::from_fd(sock_fd)?.0.local_addr()?.into_ip()?));
        Ok(0)
    })
}

/// Get peer address to which the socket sockfd is connected.
///
/// # Safety
/// For address output, supply an exclusive read/write length and a disjoint
/// writable address buffer of that capacity for the duration of the call.
pub unsafe fn sys_getpeername(
    sock_fd: c_int,
    addr: *mut ctypes::sockaddr,
    addrlen: *mut ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_getpeername <= {} {:#x} {:#x}",
        sock_fd, addr as usize, addrlen as usize
    );
    syscall_body!(sys_getpeername, {
        // SAFETY: both result buffers are exclusively available until return.
        let output = unsafe { AddressOutput::new(addr, addrlen) }?;
        output.write(Some(Socket::from_fd(sock_fd)?.0.peer_addr()?.into_ip()?));
        Ok(0)
    })
}

/// Reads a socket option, truncating it to the caller's buffer length.
///
/// # Safety
/// The caller must supply a readable and writable length, and a writable
/// option buffer of at least the specified length.
pub unsafe fn sys_getsockopt(
    fd: c_int,
    level: c_int,
    optname: c_int,
    optval: *mut c_void,
    optlen: *mut ctypes::socklen_t,
) -> c_int {
    syscall_body!(sys_getsockopt, {
        let socket = Socket::from_fd(fd)?;
        if optlen.is_null() {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: the caller supplies a readable length, checked for null above.
        let length = unsafe { optlen.read_unaligned() };
        if (length as i32) < 0 {
            return Err(PosixError::EINVAL);
        }
        if length != 0 && optval.is_null() {
            return Err(PosixError::EFAULT);
        }
        let write = |src: *const u8, size: usize| {
            let count = (length as usize).min(size);
            if count != 0 {
                // SAFETY: each arm passes a live local with its own size, disjoint
                // from the caller's output region of at least count bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(src, optval.cast(), count);
                }
            }
            count
        };
        let mut flag = false;
        let mut error = 0;
        let mut capacity = 0;
        let mut timeout = core::time::Duration::ZERO;
        let mut linger = [0; 2];
        use GetSocketOption as O;
        let key = (level as u32, optname as u32);
        if key == (ctypes::IPPROTO_IPV6, ctypes::IPV6_V6ONLY) {
            socket.require_ipv6()?;
            flag = match &socket.0 {
                Endpoint::Udp(s) => s.ipv6_only(),
                Endpoint::Tcp(s) => s.ipv6_only(),
                _ => return Err(PosixError::ENOPROTOOPT),
            };
        } else {
            socket.0.get_option(match key {
                (ctypes::SOL_SOCKET, ctypes::SO_LINGER) => O::Linger(&mut linger),
                (ctypes::SOL_SOCKET, ctypes::SO_REUSEADDR) => O::ReuseAddress(&mut flag),
                (ctypes::SOL_SOCKET, ctypes::SO_BROADCAST) => O::Broadcast(&mut flag),
                (ctypes::SOL_SOCKET, ctypes::SO_KEEPALIVE) => O::KeepAlive(&mut flag),
                (ctypes::SOL_SOCKET, ctypes::SO_ERROR) => O::Error(&mut error),
                (ctypes::SOL_SOCKET, ctypes::SO_SNDBUF) => O::SendBuffer(&mut capacity),
                (ctypes::SOL_SOCKET, ctypes::SO_RCVBUF) => O::ReceiveBuffer(&mut capacity),
                (ctypes::SOL_SOCKET, ctypes::SO_SNDTIMEO) => O::SendTimeout(&mut timeout),
                (ctypes::SOL_SOCKET, ctypes::SO_RCVTIMEO) => O::ReceiveTimeout(&mut timeout),
                (ctypes::IPPROTO_TCP, ctypes::TCP_NODELAY) => O::NoDelay(&mut flag),
                _ => return Err(PosixError::ENOPROTOOPT),
            })?;
        }
        let count = match key {
            (ctypes::SOL_SOCKET, ctypes::SO_LINGER) => {
                write(linger.as_ptr().cast(), size_of_val(&linger))
            }
            (ctypes::SOL_SOCKET, ctypes::SO_SNDTIMEO | ctypes::SO_RCVTIMEO) => {
                let tv = ctypes::timeval::from(timeout);
                write((&raw const tv).cast(), size_of_val(&tv))
            }
            _ => {
                let value = match key {
                    (ctypes::SOL_SOCKET, ctypes::SO_ERROR) => error,
                    (ctypes::SOL_SOCKET, ctypes::SO_SNDBUF | ctypes::SO_RCVBUF) => {
                        capacity.min(c_int::MAX as usize) as c_int
                    }
                    _ => c_int::from(flag),
                };
                write((&raw const value).cast(), size_of_val(&value))
            }
        };
        // SAFETY: the caller supplies a writable length.
        unsafe { optlen.write_unaligned(count as _) };
        Ok(0)
    })
}

/// Sets a socket option from caller storage.
///
/// # Safety
/// The option must be readable for optlen bytes during this call.
pub unsafe fn sys_setsockopt(
    socket_fd: c_int,
    level: c_int,
    optname: c_int,
    optval: *const c_void,
    optlen: ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_setsockopt <= {} {} {} {:#x} {}",
        socket_fd, level, optname, optval as usize, optlen
    );
    syscall_body!(sys_setsockopt, {
        if optval.is_null() {
            return Err(PosixError::EFAULT);
        }
        let socket = Socket::from_fd(socket_fd)?;
        if level == ctypes::SOL_SOCKET as _ {
            match optname as _ {
                ctypes::SO_REUSEADDR | ctypes::SO_BROADCAST | ctypes::SO_KEEPALIVE => {
                    if optlen < size_of::<c_int>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: optlen covers the integer read from the caller.
                    let flag = unsafe { optval.cast::<c_int>().read_unaligned() } != 0;
                    socket.0.set_option(match optname as u32 {
                        ctypes::SO_REUSEADDR => SetSocketOption::ReuseAddress(&flag),
                        ctypes::SO_BROADCAST => SetSocketOption::Broadcast(&flag),
                        _ => SetSocketOption::KeepAlive(&flag),
                    })?;
                    Ok(0)
                }
                ctypes::SO_RCVTIMEO | ctypes::SO_SNDTIMEO => {
                    if optlen < size_of::<ctypes::timeval>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: the caller supplied a readable timeval-sized value.
                    let tv = unsafe { optval.cast::<ctypes::timeval>().read_unaligned() };
                    if tv.tv_sec < 0 || !(0..1_000_000).contains(&tv.tv_usec) {
                        return Err(PosixError::EINVAL);
                    }
                    let timeout = core::time::Duration::from(tv);
                    socket
                        .0
                        .set_option(if optname == ctypes::SO_RCVTIMEO as _ {
                            SetSocketOption::ReceiveTimeout(&timeout)
                        } else {
                            SetSocketOption::SendTimeout(&timeout)
                        })?;
                    Ok(0)
                }
                ctypes::SO_LINGER => {
                    if (optlen as i32) < size_of::<[c_int; 2]>() as i32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: optlen covers both fields of the caller's struct linger.
                    let value = unsafe { optval.cast::<[c_int; 2]>().read_unaligned() };
                    socket.0.set_option(SetSocketOption::Linger(&value))?;
                    Ok(0)
                }
                _ => {
                    warn!(
                        "sys_setsockopt: unsupported SOL_SOCKET option {:#x}",
                        optname
                    );
                    Err(PosixError::ENOPROTOOPT)
                }
            }
        } else if (level as u32, optname as u32) == (ctypes::IPPROTO_IPV6, ctypes::IPV6_V6ONLY) {
            socket.require_ipv6()?;
            if optlen < size_of::<c_int>() as u32 {
                return Err(PosixError::EINVAL);
            }
            // SAFETY: the validated input contains one possibly unaligned C integer.
            let enabled = unsafe { optval.cast::<c_int>().read_unaligned() } != 0;
            match &socket.0 {
                Endpoint::Udp(s) => s.set_ipv6_only(enabled)?,
                Endpoint::Tcp(s) => s.set_ipv6_only(enabled)?,
                _ => return Err(PosixError::ENOPROTOOPT),
            }
            Ok(0)
        } else if level == ctypes::IPPROTO_TCP as _ {
            match optname as _ {
                ctypes::TCP_NODELAY => {
                    if optlen < size_of::<c_int>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: optlen covers the integer read from the caller.
                    let flag = unsafe { optval.cast::<c_int>().read_unaligned() };
                    socket
                        .0
                        .set_option(SetSocketOption::NoDelay(&(flag != 0)))?;
                    Ok(0)
                }
                _ => {
                    warn!(
                        "sys_setsockopt: unsupported IPPROTO_TCP option {:#x}",
                        optname
                    );
                    Err(PosixError::ENOPROTOOPT)
                }
            }
        } else {
            warn!(
                "sys_setsockopt: unsupported level {} option {:#x}",
                level, optname
            );
            Err(PosixError::ENOPROTOOPT)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_poll_state_preserves_readiness_generation() {
        let state = poll_state(IoEvents::IN, 7);

        assert!(state.readable);
        assert_eq!(state.read_readiness_version, 7);
        assert_eq!(state.write_readiness_version, 7);
    }
}
