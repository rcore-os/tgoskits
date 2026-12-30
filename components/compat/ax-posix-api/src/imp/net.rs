use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    ffi::{c_char, c_int, c_void},
    mem::size_of,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
};

use ax_io::PollState;
use ax_net_runtime::{
    ConnectStatus, NetError, RecvOptions, SendOptions, Shutdown, SocketAddrEx, SocketOps,
    SocketWaitPolicy,
    options::{Configurable, GetSocketOption, SetSocketOption},
    poll_socket_io,
    tcp::TcpSocket,
    udp::UdpSocket,
};
use axpoll::{IoEvents, Pollable};

use super::fd_ops::FileLike;
use crate::{PosixError, PosixResult, ctypes, utils::char_ptr_to_str};

pub enum Socket {
    Udp(Box<UdpSocket>),
    Tcp(Box<TcpSocket>),
}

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

    fn send(&self, buf: &[u8]) -> PosixResult<usize> {
        match self {
            Socket::Udp(socket) => {
                let src = buf;
                let mut options = SendOptions::default();
                let policy = socket.send_wait_policy(false)?;
                wait_socket_io(
                    socket.as_ref(),
                    IoEvents::OUT,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_send(src, &mut options),
                )
            }
            Socket::Tcp(socket) => {
                let src = buf;
                let mut options = SendOptions::default();
                let policy = socket.send_wait_policy(false)?;
                wait_socket_io(
                    socket.as_ref(),
                    IoEvents::OUT,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_send(src, &mut options),
                )
            }
        }
    }

    fn recv(&self, buf: &mut [u8]) -> PosixResult<usize> {
        match self {
            Socket::Udp(socket) => {
                let mut dst = buf;
                let mut options = RecvOptions::default();
                let policy = socket.recv_wait_policy(false)?;
                wait_socket_io(
                    socket.as_ref(),
                    IoEvents::IN,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_recv(&mut dst, &mut options),
                )
            }
            Socket::Tcp(socket) => {
                let mut dst = buf;
                let mut options = RecvOptions::default();
                let policy = socket.recv_wait_policy(false)?;
                wait_socket_io(
                    socket.as_ref(),
                    IoEvents::IN,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_recv(&mut dst, &mut options),
                )
            }
        }
    }

    pub fn poll(&self) -> PosixResult<PollState> {
        match self {
            Socket::Udp(socket) => Ok(poll_state(socket.poll(), socket.readiness_version())),
            Socket::Tcp(socket) => Ok(poll_state(socket.poll(), socket.readiness_version())),
        }
    }

    fn local_addr(&self) -> PosixResult<SocketAddr> {
        match self {
            Socket::Udp(socket) => Ok(into_ip_addr(socket.local_addr()?)?),
            Socket::Tcp(socket) => Ok(into_ip_addr(socket.local_addr()?)?),
        }
    }

    fn peer_addr(&self) -> PosixResult<SocketAddr> {
        match self {
            Socket::Udp(socket) => Ok(into_ip_addr(socket.peer_addr()?)?),
            Socket::Tcp(socket) => Ok(into_ip_addr(socket.peer_addr()?)?),
        }
    }

    fn bind(&self, addr: SocketAddr) -> PosixResult {
        match self {
            Socket::Udp(socket) => Ok(socket.bind(SocketAddrEx::Ip(addr))?),
            Socket::Tcp(socket) => Ok(socket.bind(SocketAddrEx::Ip(addr))?),
        }
    }

    fn connect(&self, addr: SocketAddr) -> PosixResult {
        match self {
            Socket::Udp(socket) => {
                let status = socket.start_connect(SocketAddrEx::Ip(addr))?;
                debug_assert_eq!(status, ConnectStatus::Connected);
                Ok(())
            }
            Socket::Tcp(socket) => {
                let policy = socket.send_wait_policy(false)?;
                match socket.start_connect(SocketAddrEx::Ip(addr))? {
                    ConnectStatus::Connected => Ok(()),
                    ConnectStatus::InProgress if policy.nonblocking => {
                        Err(NetError::InProgress.into())
                    }
                    ConnectStatus::InProgress => wait_socket_io(
                        socket.as_ref(),
                        IoEvents::OUT,
                        policy,
                        NetError::TimedOut,
                        || match socket.connect_status()? {
                            ConnectStatus::Connected => Ok(()),
                            ConnectStatus::InProgress => Err(NetError::WouldBlock),
                        },
                    ),
                }
            }
        }
    }

    fn sendto(&self, buf: &[u8], addr: SocketAddr) -> PosixResult<usize> {
        match self {
            // diff: must bind before sendto
            Socket::Udp(socket) => {
                let src = buf;
                let mut options = SendOptions {
                    to: Some(SocketAddrEx::Ip(addr)),
                    ..SendOptions::default()
                };
                let policy = socket.send_wait_policy(false)?;
                wait_socket_io(
                    socket.as_ref(),
                    IoEvents::OUT,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_send(src, &mut options),
                )
            }
            Socket::Tcp(_) => Err(PosixError::EISCONN),
        }
    }

    fn recvfrom(&self, buf: &mut [u8]) -> PosixResult<(usize, Option<SocketAddr>)> {
        match self {
            // diff: must bind before recvfrom
            Socket::Udp(socket) => {
                let mut from = SocketAddrEx::Ip(SocketAddr::from(([0, 0, 0, 0], 0)));
                let mut dst = buf;
                let mut options = RecvOptions {
                    from: Some(&mut from),
                    ..RecvOptions::default()
                };
                let policy = socket.recv_wait_policy(false)?;
                let len = wait_socket_io(
                    socket.as_ref(),
                    IoEvents::IN,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_recv(&mut dst, &mut options),
                )?;
                Ok((len, Some(into_ip_addr(from)?)))
            }
            Socket::Tcp(socket) => {
                let mut dst = buf;
                let mut options = RecvOptions::default();
                let policy = socket.recv_wait_policy(false)?;
                let len = wait_socket_io(
                    socket.as_ref(),
                    IoEvents::IN,
                    policy,
                    NetError::WouldBlock,
                    || socket.try_recv(&mut dst, &mut options),
                )?;
                Ok((len, None))
            }
        }
    }

    fn listen(&self, backlog: usize) -> PosixResult {
        match self {
            Socket::Udp(_) => Err(PosixError::EOPNOTSUPP),
            Socket::Tcp(socket) => Ok(socket.listen(backlog)?),
        }
    }

    fn accept(&self) -> PosixResult<TcpSocket> {
        match self {
            Socket::Udp(_) => Err(PosixError::EOPNOTSUPP),
            Socket::Tcp(listener) => {
                let policy = listener.recv_wait_policy(false)?;
                let accepted = wait_socket_io(
                    listener.as_ref(),
                    IoEvents::IN,
                    policy,
                    NetError::WouldBlock,
                    || listener.try_accept(),
                )?;
                let ax_net_runtime::Socket::Tcp(socket) = accepted else {
                    unreachable!("TCP listener accepted a non-TCP socket");
                };
                Ok(*socket)
            }
        }
    }

    fn shutdown(&self) -> PosixResult {
        match self {
            Socket::Udp(socket) => {
                socket.peer_addr()?;
                socket.shutdown(Shutdown::Both)?;
                Ok(())
            }

            Socket::Tcp(socket) => {
                socket.peer_addr()?;
                socket.shutdown(Shutdown::Both)?;
                Ok(())
            }
        }
    }

    fn set_option(&self, option: SetSocketOption<'_>) -> PosixResult {
        match self {
            Self::Udp(socket) => Ok(socket.set_option(option)?),
            Self::Tcp(socket) => Ok(socket.set_option(option)?),
        }
    }

    fn set_reuseaddr(&self, reuse: bool) -> PosixResult {
        match self {
            Socket::Udp(socket) => Ok(socket.set_option(SetSocketOption::ReuseAddress(&reuse))?),
            Socket::Tcp(socket) => Ok(socket.set_option(SetSocketOption::ReuseAddress(&reuse))?),
        }
    }
}

impl FileLike for Socket {
    fn read(&self, buf: &mut [u8]) -> PosixResult<usize> {
        self.recv(buf)
    }

    fn write(&self, buf: &[u8]) -> PosixResult<usize> {
        self.send(buf)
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
        self.poll()
    }

    fn set_nonblocking(&self, nonblock: bool) -> PosixResult {
        match self {
            Socket::Udp(socket) => Ok(socket.set_option(SetSocketOption::NonBlocking(&nonblock))?),
            Socket::Tcp(socket) => Ok(socket.set_option(SetSocketOption::NonBlocking(&nonblock))?),
        }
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

fn into_ip_addr(addr: SocketAddrEx) -> PosixResult<SocketAddr> {
    Ok(addr.into_ip()?)
}

fn poll_state(events: IoEvents, readiness_version: u64) -> PollState {
    PollState {
        readable: events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP),
        writable: events.contains(IoEvents::OUT),
        read_readiness_version: readiness_version,
        write_readiness_version: readiness_version,
    }
}

fn wait_socket_io<P, F, T>(
    pollable: &P,
    events: IoEvents,
    policy: SocketWaitPolicy,
    timeout_error: NetError,
    mut operation: F,
) -> PosixResult<T>
where
    P: Pollable + ?Sized,
    F: FnMut() -> ax_net_runtime::NetResult<T>,
{
    if policy.nonblocking {
        return Ok(ax_runtime::task::executor::block_on(poll_socket_io(
            pollable,
            events,
            true,
            &mut operation,
        ))?);
    }
    match policy.timeout {
        Some(timeout) => match ax_runtime::task::executor::block_on_timeout(
            timeout,
            poll_socket_io(pollable, events, false, &mut operation),
        ) {
            Ok(result) => Ok(result?),
            Err(_) => Err(timeout_error.into()),
        },
        None => Ok(ax_runtime::task::executor::block_on(poll_socket_io(
            pollable, events, false, operation,
        ))?),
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

fn into_sockaddr(addr: SocketAddr) -> (ctypes::sockaddr, ctypes::socklen_t) {
    debug!("    Sockaddr: {addr}");
    match addr {
        SocketAddr::V4(addr) => (
            unsafe { *(&ctypes::sockaddr_in::from(addr) as *const _ as *const ctypes::sockaddr) },
            size_of::<ctypes::sockaddr>() as _,
        ),
        SocketAddr::V6(_) => panic!("IPv6 is not supported"),
    }
}

fn from_sockaddr(
    addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> PosixResult<SocketAddr> {
    if addr.is_null() {
        return Err(PosixError::EFAULT);
    }
    if addrlen != size_of::<ctypes::sockaddr>() as _ {
        return Err(PosixError::EINVAL);
    }

    let mid = unsafe { *(addr as *const ctypes::sockaddr_in) };
    if mid.sin_family != ctypes::AF_INET as _ {
        return Err(PosixError::EINVAL);
    }

    let res = SocketAddr::V4(mid.into());
    debug!("    load sockaddr:{:#x} => {:?}", addr as usize, res);
    Ok(res)
}

/// Create an socket for communication.
///
/// Return the socket file descriptor.
pub fn sys_socket(domain: c_int, socktype: c_int, protocol: c_int) -> c_int {
    debug!("sys_socket <= {domain} {socktype} {protocol}");
    let (domain, socktype, protocol) = (domain as u32, socktype as u32, protocol as u32);
    syscall_body!(sys_socket, {
        match (domain, socktype, protocol) {
            (ctypes::AF_INET, ctypes::SOCK_STREAM, ctypes::IPPROTO_TCP)
            | (ctypes::AF_INET, ctypes::SOCK_STREAM, 0) => {
                Socket::Tcp(Box::new(TcpSocket::new()?)).add_to_fd_table()
            }
            (ctypes::AF_INET, ctypes::SOCK_DGRAM, ctypes::IPPROTO_UDP)
            | (ctypes::AF_INET, ctypes::SOCK_DGRAM, 0) => {
                Socket::Udp(Box::new(UdpSocket::new())).add_to_fd_table()
            }
            _ => Err(PosixError::EINVAL),
        }
    })
}

/// Bind a address to a socket.
///
/// Return 0 if success.
pub fn sys_bind(
    socket_fd: c_int,
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_bind <= {} {:#x} {}",
        socket_fd, socket_addr as usize, addrlen
    );
    syscall_body!(sys_bind, {
        let addr = from_sockaddr(socket_addr, addrlen)?;
        Socket::from_fd(socket_fd)?.bind(addr)?;
        Ok(0)
    })
}

/// Connects the socket to the address specified.
///
/// Return 0 if success.
pub fn sys_connect(
    socket_fd: c_int,
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> c_int {
    debug!(
        "sys_connect <= {} {:#x} {}",
        socket_fd, socket_addr as usize, addrlen
    );
    syscall_body!(sys_connect, {
        let addr = from_sockaddr(socket_addr, addrlen)?;
        Socket::from_fd(socket_fd)?.connect(addr)?;
        Ok(0)
    })
}

/// Send a message on a socket to the address specified.
///
/// Return the number of bytes sent if success.
pub fn sys_sendto(
    socket_fd: c_int,
    buf_ptr: *const c_void,
    len: ctypes::size_t,
    flag: c_int, // currently not used
    socket_addr: *const ctypes::sockaddr,
    addrlen: ctypes::socklen_t,
) -> ctypes::ssize_t {
    debug!(
        "sys_sendto <= {} {:#x} {} {} {:#x} {}",
        socket_fd, buf_ptr as usize, len, flag, socket_addr as usize, addrlen
    );
    syscall_body!(sys_sendto, {
        if buf_ptr.is_null() {
            return Err(PosixError::EFAULT);
        }
        let addr = from_sockaddr(socket_addr, addrlen)?;
        let buf = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, len) };
        Socket::from_fd(socket_fd)?.sendto(buf, addr)
    })
}

/// Send a message on a socket to the address connected.
///
/// Return the number of bytes sent if success.
pub fn sys_send(
    socket_fd: c_int,
    buf_ptr: *const c_void,
    len: ctypes::size_t,
    flag: c_int, // currently not used
) -> ctypes::ssize_t {
    debug!(
        "sys_sendto <= {} {:#x} {} {}",
        socket_fd, buf_ptr as usize, len, flag
    );
    syscall_body!(sys_send, {
        if buf_ptr.is_null() {
            return Err(PosixError::EFAULT);
        }
        let buf = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, len) };
        Socket::from_fd(socket_fd)?.send(buf)
    })
}

/// Receive a message on a socket and get its source address.
///
/// Return the number of bytes received if success.
pub unsafe fn sys_recvfrom(
    socket_fd: c_int,
    buf_ptr: *mut c_void,
    len: ctypes::size_t,
    flag: c_int, // currently not used
    socket_addr: *mut ctypes::sockaddr,
    addrlen: *mut ctypes::socklen_t,
) -> ctypes::ssize_t {
    debug!(
        "sys_recvfrom <= {} {:#x} {} {} {:#x} {:#x}",
        socket_fd, buf_ptr as usize, len, flag, socket_addr as usize, addrlen as usize
    );
    syscall_body!(sys_recvfrom, {
        if buf_ptr.is_null() || socket_addr.is_null() || addrlen.is_null() {
            return Err(PosixError::EFAULT);
        }
        let socket = Socket::from_fd(socket_fd)?;
        let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, len) };

        let res = socket.recvfrom(buf)?;
        if let Some(addr) = res.1 {
            unsafe {
                (*socket_addr, *addrlen) = into_sockaddr(addr);
            }
        }
        Ok(res.0)
    })
}

/// Receive a message on a socket.
///
/// Return the number of bytes received if success.
pub fn sys_recv(
    socket_fd: c_int,
    buf_ptr: *mut c_void,
    len: ctypes::size_t,
    flag: c_int, // currently not used
) -> ctypes::ssize_t {
    debug!(
        "sys_recv <= {} {:#x} {} {}",
        socket_fd, buf_ptr as usize, len, flag
    );
    syscall_body!(sys_recv, {
        if buf_ptr.is_null() {
            return Err(PosixError::EFAULT);
        }
        let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, len) };
        Socket::from_fd(socket_fd)?.recv(buf)
    })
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
        Socket::from_fd(socket_fd)?.listen(backlog as usize)?;
        Ok(0)
    })
}

/// Accept for connections on a socket
///
/// Return file descriptor for the accepted socket if success.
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
        if socket_addr.is_null() || socket_len.is_null() {
            return Err(PosixError::EFAULT);
        }
        let socket = Socket::from_fd(socket_fd)?;
        let new_socket = socket.accept()?;
        let addr = into_ip_addr(new_socket.peer_addr()?)?;
        let new_fd = Socket::add_to_fd_table(Socket::Tcp(Box::new(new_socket)))?;
        unsafe {
            (*socket_addr, *socket_len) = into_sockaddr(addr);
        }
        Ok(new_fd)
    })
}

/// Shut down a full-duplex connection.
///
/// Return 0 if success.
pub fn sys_shutdown(
    socket_fd: c_int,
    flag: c_int, // currently not used
) -> c_int {
    debug!("sys_shutdown <= {socket_fd} {flag}");
    syscall_body!(sys_shutdown, {
        Socket::from_fd(socket_fd)?.shutdown()?;
        Ok(0)
    })
}

/// Query addresses for a domain name.
///
/// Only IPv4. Ports are always 0. Ignore servname and hint.
/// Results' ai_flags and ai_canonname are 0 or NULL.
///
/// Return address number if success.
pub unsafe fn sys_getaddrinfo(
    nodename: *const c_char,
    servname: *const c_char,
    _hints: *const ctypes::addrinfo,
    res: *mut *mut ctypes::addrinfo,
) -> c_int {
    let name = char_ptr_to_str(nodename);
    let port = char_ptr_to_str(servname);
    debug!("sys_getaddrinfo <= {name:?} {port:?}");
    syscall_body!(sys_getaddrinfo, {
        if nodename.is_null() && servname.is_null() {
            return Ok(0);
        }
        if res.is_null() {
            return Err(PosixError::EFAULT);
        }

        let port = port.map_or(0, |p| p.parse::<u16>().unwrap_or(0));
        let ip_addrs = if let Ok(domain) = name {
            if let Ok(a) = domain.parse::<IpAddr>() {
                vec![a]
            } else {
                ax_net_runtime::dns_query(domain)?
            }
        } else {
            vec![Ipv4Addr::LOCALHOST.into()]
        };

        let len = ip_addrs.len().min(ctypes::MAXADDRS as usize);
        if len == 0 {
            return Ok(0);
        }

        let mut out: Vec<ctypes::aibuf> = Vec::with_capacity(len);
        for (i, &ip) in ip_addrs.iter().enumerate().take(len) {
            let buf = match ip {
                IpAddr::V4(ip) => ctypes::aibuf {
                    ai: ctypes::addrinfo {
                        ai_family: ctypes::AF_INET as _,
                        // TODO: This is a hard-code part, only return TCP parameters
                        ai_socktype: ctypes::SOCK_STREAM as _,
                        ai_protocol: ctypes::IPPROTO_TCP as _,
                        ai_addrlen: size_of::<ctypes::sockaddr_in>() as _,
                        ai_addr: core::ptr::null_mut(),
                        ai_canonname: core::ptr::null_mut(),
                        ai_next: core::ptr::null_mut(),
                        ai_flags: 0,
                    },
                    sa: ctypes::aibuf_sa {
                        sin: SocketAddrV4::new(ip, port).into(),
                    },
                    slot: i as i16,
                    lock: [0],
                    ref_: 0,
                },
                _ => panic!("IPv6 is not supported"),
            };
            out.push(buf);
            out[i].ai.ai_addr = core::ptr::addr_of_mut!(out[i].sa.sin) as *mut ctypes::sockaddr;
            if i > 0 {
                out[i - 1].ai.ai_next = core::ptr::addr_of_mut!(out[i].ai);
            }
        }

        out[0].ref_ = len as i16;
        unsafe { *res = core::ptr::addr_of_mut!(out[0].ai) };
        core::mem::forget(out); // drop in `sys_freeaddrinfo`
        Ok(len)
    })
}

/// Free queried `addrinfo` struct
pub unsafe fn sys_freeaddrinfo(res: *mut ctypes::addrinfo) {
    if res.is_null() {
        return;
    }
    let aibuf_ptr = res as *mut ctypes::aibuf;
    let len = unsafe { *aibuf_ptr }.ref_ as usize;
    assert!(unsafe { *aibuf_ptr }.slot == 0);
    assert!(len > 0);
    let vec = unsafe { Vec::from_raw_parts(aibuf_ptr, len, len) }; // TODO: lock
    drop(vec);
}

/// Get current address to which the socket sockfd is bound.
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
        if addr.is_null() || addrlen.is_null() {
            return Err(PosixError::EFAULT);
        }
        if unsafe { *addrlen } < size_of::<ctypes::sockaddr>() as u32 {
            return Err(PosixError::EINVAL);
        }
        unsafe {
            (*addr, *addrlen) = into_sockaddr(Socket::from_fd(sock_fd)?.local_addr()?);
        }
        Ok(0)
    })
}

/// Get peer address to which the socket sockfd is connected.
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
        if addr.is_null() || addrlen.is_null() {
            return Err(PosixError::EFAULT);
        }
        if unsafe { *addrlen } < size_of::<ctypes::sockaddr>() as u32 {
            return Err(PosixError::EINVAL);
        }
        unsafe {
            (*addr, *addrlen) = into_sockaddr(Socket::from_fd(sock_fd)?.peer_addr()?);
        }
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
        if level != ctypes::SOL_SOCKET as c_int || optname != ctypes::SO_LINGER as c_int {
            return Err(PosixError::ENOPROTOOPT);
        }
        if optlen.is_null() {
            return Err(PosixError::EFAULT);
        }
        // SAFETY: the caller supplies a readable length, checked for null above.
        let length = unsafe { optlen.read_unaligned() };
        if (length as i32) < 0 {
            return Err(PosixError::EINVAL);
        }
        let mut value = [0; 2];
        let option = GetSocketOption::Linger(&mut value);
        match socket.as_ref() {
            Socket::Udp(s) => s.get_option(option)?,
            Socket::Tcp(s) => s.get_option(option)?,
        }
        let count = (length as usize).min(core::mem::size_of_val(&value));
        if count != 0 {
            if optval.is_null() {
                return Err(PosixError::EFAULT);
            }
            // SAFETY: count fits the local array and the supplied output buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(value.as_ptr().cast::<u8>(), optval.cast(), count)
            };
        }
        // SAFETY: the caller supplies a writable length.
        unsafe { optlen.write_unaligned(count as _) };
        Ok(0)
    })
}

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
        let _socket = Socket::from_fd(socket_fd)?;
        if level == ctypes::SOL_SOCKET as _ {
            match optname as _ {
                ctypes::SO_REUSEADDR => {
                    if optlen < size_of::<c_int>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    let flag = unsafe { *(optval as *const c_int) };
                    _socket.set_reuseaddr(flag != 0)?;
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
                    _socket.set_option(if optname == ctypes::SO_RCVTIMEO as _ {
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
                    _socket.set_option(SetSocketOption::Linger(&value))?;
                    Ok(0)
                }
                ctypes::SO_KEEPALIVE => {
                    if optlen < size_of::<c_int>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: optlen covers the integer read from the caller.
                    let flag = unsafe { optval.cast::<c_int>().read_unaligned() };
                    _socket.set_option(SetSocketOption::KeepAlive(&(flag != 0)))?;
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
        } else if level == ctypes::IPPROTO_TCP as _ {
            match optname as _ {
                ctypes::TCP_NODELAY => {
                    if optlen < size_of::<c_int>() as u32 {
                        return Err(PosixError::EINVAL);
                    }
                    // SAFETY: optlen covers the integer read from the caller.
                    let flag = unsafe { optval.cast::<c_int>().read_unaligned() };
                    _socket.set_option(SetSocketOption::NoDelay(&(flag != 0)))?;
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
