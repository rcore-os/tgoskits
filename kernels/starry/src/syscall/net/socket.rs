use alloc::boxed::Box;

#[cfg(feature = "net")]
use ax_net_runtime::vsock::VsockSocket;
use ax_net_runtime::{
    Shutdown, Socket as SocketInner, SocketAddrEx, SocketOps,
    raw::{IpProtocol, IpVersion, RawSocket},
    tcp::TcpSocket,
    udp::UdpSocket,
    unix::{DgramTransport, StreamTransport, UnixSocket},
};
use linux_raw_sys::{
    general::{O_CLOEXEC, O_NONBLOCK},
    net::{
        AF_INET, AF_INET6, AF_NETLINK, AF_PACKET, AF_UNIX, AF_VSOCK, IPPROTO_ICMP, IPPROTO_TCP,
        IPPROTO_UDP, SHUT_RD, SHUT_RDWR, SHUT_WR, SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET,
        SOCK_STREAM, sockaddr, socklen_t,
    },
    netlink::{NETLINK_GENERIC, NETLINK_KOBJECT_UEVENT, NETLINK_ROUTE},
};

use super::addr::{
    SocketAddrExt, normalize_socket_addr_ex_for_ip_stack, socket_addr_ex_for_user_name,
};
use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, PacketSocket, SockAddrLl, Socket, add_file_like, netlink::NetlinkSocket},
    mm::{UserConstPtr, UserPtr},
};

const SOCK_TYPE_MASK: u32 = 0xf;

const SOCK_MAX: u32 = 11;

const SOCK_FLAGS_MASK: u32 = O_NONBLOCK | O_CLOEXEC;

pub fn sys_socket(
    current: &crate::task::UserTaskRef,
    domain: u32,
    raw_ty: u32,
    proto: u32,
) -> crate::StarryResult<isize> {
    debug!("sys_socket <= domain: {domain}, ty: {raw_ty}, proto: {proto}");
    let ty = raw_ty & SOCK_TYPE_MASK;
    if raw_ty & !(SOCK_TYPE_MASK | SOCK_FLAGS_MASK) != 0 || ty >= SOCK_MAX {
        return Err(StarryError::InvalidInput);
    }

    #[cfg(not(feature = "net"))]
    if matches!(domain, AF_INET | AF_INET6 | AF_PACKET | AF_VSOCK) {
        return Err(StarryError::from(Errno::EAFNOSUPPORT));
    }

    if domain == AF_PACKET {
        // Linux packet_create checks the namespace capability before the
        // family-specific socket type, including unsupported stream sockets.
        let network = crate::namespace::NetNamespaceView::current();
        if !current.as_thread().cred().has_cap_net_raw(&network.owner()) {
            return Err(crate::StarryError::from(crate::Errno::EPERM));
        }
        if !matches!(ty, SOCK_DGRAM | SOCK_RAW) {
            return Err(StarryError::from(Errno::ESOCKTNOSUPPORT));
        }
        let socket = PacketSocket::new(network, proto as u16, ty == SOCK_RAW)?;
        if raw_ty & O_NONBLOCK != 0 {
            socket.set_nonblocking(true)?;
        }
        let cloexec = raw_ty & O_CLOEXEC != 0;
        return socket.add_to_fd_table(cloexec).map(|fd| fd as isize);
    }

    if domain == AF_UNIX {
        validate_unix_protocol(proto)?;
    }

    let network = crate::namespace::NetNamespaceView::current();
    let unix_credentials = Socket::current_unix_credentials();
    let ip_domain = if domain == AF_INET || domain == AF_INET6 {
        domain
    } else {
        AF_INET
    };

    let socket = match (domain, ty) {
        (AF_INET | AF_INET6, SOCK_STREAM) => {
            if proto != 0 && proto != IPPROTO_TCP as _ {
                return Err(StarryError::from(Errno::EPROTONOSUPPORT));
            }
            let socket = TcpSocket::new_in(network.runtime())?;
            socket.set_ipv6(domain == AF_INET6);
            socket.into()
        }
        (AF_INET | AF_INET6, SOCK_DGRAM)
            if (domain == AF_INET && proto == IPPROTO_ICMP as u32)
                || (domain == AF_INET6 && proto == linux_raw_sys::net::IPPROTO_ICMPV6) =>
        {
            let (low, high) = network.ping_groups();
            let cred = current.as_thread().cred();
            let contains = |gid: u32| (low..=high).contains(&gid);
            if !contains(cred.egid) && !cred.groups.iter().copied().any(contains) {
                return Err(Errno::EACCES.into());
            }
            let version = if domain == AF_INET {
                IpVersion::Ipv4
            } else {
                IpVersion::Ipv6
            };
            SocketInner::Raw(Box::new(RawSocket::new_ping_in(network.runtime(), version)))
        }
        (AF_INET | AF_INET6, SOCK_DGRAM) => {
            if proto != 0 && proto != IPPROTO_UDP as _ {
                return Err(StarryError::from(Errno::EPROTONOSUPPORT));
            }
            let socket = UdpSocket::new_in(network.runtime());
            socket.set_ipv6(domain == AF_INET6);
            socket.into()
        }
        (AF_UNIX, SOCK_STREAM) => UnixSocket::new(StreamTransport::new(unix_credentials)).into(),
        (AF_UNIX, SOCK_DGRAM) => UnixSocket::new(DgramTransport::new(unix_credentials)).into(),
        (AF_UNIX, SOCK_SEQPACKET) => {
            UnixSocket::new(DgramTransport::new_seqpacket(unix_credentials)).into()
        }
        (AF_NETLINK, SOCK_RAW) | (AF_NETLINK, SOCK_DGRAM) => {
            match proto {
                NETLINK_KOBJECT_UEVENT | NETLINK_ROUTE | NETLINK_GENERIC => {}
                _ => return Err(StarryError::from(Errno::EPROTONOSUPPORT)),
            }
            if proto == NETLINK_KOBJECT_UEVENT && ty != SOCK_RAW {
                return Err(StarryError::from(Errno::ESOCKTNOSUPPORT));
            }
            let socket = NetlinkSocket::new(proto, ty);
            if raw_ty & O_NONBLOCK != 0 {
                socket.set_nonblocking(true)?;
            }
            let cloexec = raw_ty & O_CLOEXEC != 0;
            return add_file_like(socket as _, cloexec).map(|fd| fd as isize);
        }
        #[cfg(feature = "net")]
        (AF_VSOCK, SOCK_STREAM) => VsockSocket::new().into(),
        (AF_INET | AF_INET6, SOCK_RAW) => {
            if proto == 0 || proto > 255 {
                return Err(Errno::EPROTONOSUPPORT.into());
            }
            if !current.as_thread().cred().has_cap_net_raw(&network.owner()) {
                return Err(Errno::EPERM.into());
            }
            let version = if domain == AF_INET {
                IpVersion::Ipv4
            } else {
                IpVersion::Ipv6
            };
            let protocol = match proto {
                1 => IpProtocol::Icmp,
                58 => IpProtocol::Icmpv6,
                n => IpProtocol::Other(n as u8),
            };
            SocketInner::Raw(Box::new(RawSocket::new_in(
                network.runtime(),
                version,
                protocol,
            )))
        }
        (AF_INET | AF_INET6, _) | (AF_UNIX, _) | (AF_NETLINK, _) | (AF_VSOCK, _) => {
            warn!("Unsupported socket type: domain: {domain}, ty: {ty}");
            return Err(StarryError::from(Errno::ESOCKTNOSUPPORT));
        }
        _ => {
            return Err(StarryError::from(Errno::EAFNOSUPPORT));
        }
    };
    let socket = Socket::in_network(socket, ip_domain, network);

    if raw_ty & O_NONBLOCK != 0 {
        socket.set_nonblocking(true)?;
    }
    let cloexec = raw_ty & O_CLOEXEC != 0;

    socket.add_to_fd_table(cloexec).map(|fd| fd as isize)
}

pub fn sys_bind(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserConstPtr<sockaddr>,
    addrlen: u32,
) -> crate::StarryResult<isize> {
    if let Ok(socket) = NetlinkSocket::from_fd(fd) {
        let addr = super::addr::read_netlink_addr(current, addr, addrlen as _)?;
        debug!("sys_bind <= fd: {fd}, netlink_addr: {addr:?}");
        socket.bind(addr)?;
        return Ok(0);
    }

    if let Ok(packet) = PacketSocket::from_fd(fd) {
        let addr = SockAddrLl::read_from_user(current, addr.as_ptr(), addrlen)?;
        packet.bind_ll(addr)?;
        return Ok(0);
    }

    let socket = Socket::from_fd(fd)?;
    let mut addr = SocketAddrEx::read_from_user(current, addr, addrlen)?;
    if socket.ip_domain() == AF_INET6 {
        addr = normalize_socket_addr_ex_for_ip_stack(addr, true)?;
    }
    debug!("sys_bind <= fd: {fd}, addr: {addr:?}");

    socket.bind(addr)?;

    Ok(0)
}

pub fn sys_connect(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserConstPtr<sockaddr>,
    addrlen: u32,
) -> crate::StarryResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let mut addr = SocketAddrEx::read_from_user(current, addr, addrlen)?;
    if socket.ip_domain() == AF_INET6 {
        addr = normalize_socket_addr_ex_for_ip_stack(addr, false)?;
    }
    debug!("sys_connect <= fd: {fd}, addr: {addr:?}");

    socket.connect_user(current, addr)?;

    Ok(0)
}

pub fn sys_listen(fd: i32, backlog: i32) -> StarryResult<isize> {
    debug!("sys_listen <= fd: {fd}, backlog: {backlog}");

    let socket = Socket::from_fd(fd)?;
    // The listen table owns LISTEN_QUEUE_SIZE and clamps both negative and
    // oversized values. Use an above-limit sentinel so every negative backlog
    // takes the same clamp path as a positive oversized request.
    let backlog = usize::try_from(backlog).unwrap_or(usize::MAX);
    socket.listen(backlog)?;

    Ok(0)
}

pub fn sys_accept(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
) -> crate::StarryResult<isize> {
    sys_accept4(current, fd, addr, addrlen, 0)
}

pub fn sys_accept4(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
    flags: u32,
) -> StarryResult<isize> {
    debug!("sys_accept <= fd: {fd}, flags: {flags}");

    // accept4 only accepts SOCK_CLOEXEC / SOCK_NONBLOCK (== O_CLOEXEC / O_NONBLOCK);
    // any other bit is EINVAL (Linux net/socket.c __sys_accept4).
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(StarryError::InvalidInput);
    }

    let listener = Socket::from_fd(fd)?;
    let socket = listener.accept_user(current)?;
    install_accepted(current, socket, addr, addrlen, flags)
}

fn install_accepted(
    current: &crate::task::UserTaskRef,
    socket: Socket,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
    flags: u32,
) -> StarryResult<isize> {
    let cloexec = flags & O_CLOEXEC != 0;
    if flags & O_NONBLOCK != 0 {
        socket.set_nonblocking(true)?;
    }

    let remote_addr = socket_addr_ex_for_user_name(socket.ip_domain(), socket.peer_addr()?);
    // Linux accepts the connection before reading the output length. A bad
    // copyout drops this uninstalled socket rather than leaking its fd.
    if !addr.is_null() {
        let mut addrlen_value = addrlen.read(current)?;
        remote_addr.write_to_user(current, addr, &mut addrlen_value)?;
        addrlen.write(current, addrlen_value)?;
    }

    let fd = socket.add_to_fd_table(cloexec).map(|fd| fd as isize)?;
    debug!("sys_accept => fd: {fd}, addr: {remote_addr:?}");
    Ok(fd)
}

pub fn sys_shutdown(fd: i32, how: u32) -> StarryResult<isize> {
    debug!("sys_shutdown <= fd: {fd}, how: {how:?}");

    let socket = Socket::from_fd(fd)?;
    let how = match how {
        SHUT_RD => Shutdown::Read,
        SHUT_WR => Shutdown::Write,
        SHUT_RDWR => Shutdown::Both,
        _ => return Err(StarryError::InvalidInput),
    };
    Ok(socket.shutdown(how).map(|_| 0)?)
}

pub fn sys_socketpair(
    current: &crate::task::UserTaskRef,
    domain: u32,
    raw_ty: u32,
    proto: u32,
    fds: UserPtr<[i32; 2]>,
) -> StarryResult<isize> {
    debug!("sys_socketpair <= domain: {domain}, ty: {raw_ty}, proto: {proto}");
    if raw_ty & !(SOCK_TYPE_MASK | SOCK_FLAGS_MASK) != 0 {
        return Err(StarryError::InvalidInput);
    }
    let ty = raw_ty & SOCK_TYPE_MASK;
    let cloexec = raw_ty & O_CLOEXEC != 0;
    let [first, second] = crate::file::prepare_file_pair(
        |numbers| {
            // Linux publishes each number separately before socket creation.
            // A fault on the second output preserves the first user write.
            let output = fds.cast::<i32>();
            output.write(current, numbers[0])?;
            UserPtr::from(output.as_ptr().wrapping_add(1)).write(current, numbers[1])
        },
        || {
            if domain != AF_UNIX {
                return Err(StarryError::from(Errno::EAFNOSUPPORT));
            }
            if ty >= SOCK_MAX {
                return Err(StarryError::InvalidInput);
            }
            validate_unix_protocol(proto)?;

            let credentials = Socket::current_unix_credentials();
            let (sock1, sock2) = match ty {
                SOCK_STREAM => {
                    let (sock1, sock2) = StreamTransport::new_pair(credentials);
                    (
                        UnixSocket::new_connected(sock1),
                        UnixSocket::new_connected(sock2),
                    )
                }
                SOCK_DGRAM => {
                    let (sock1, sock2) = DgramTransport::new_pair(credentials);
                    (
                        UnixSocket::new_connected(sock1),
                        UnixSocket::new_connected(sock2),
                    )
                }
                SOCK_SEQPACKET => {
                    let (sock1, sock2) = DgramTransport::new_pair_seqpacket(credentials);
                    (
                        UnixSocket::new_connected(sock1),
                        UnixSocket::new_connected(sock2),
                    )
                }
                _ => {
                    warn!("Unsupported socketpair type: {ty}");
                    return Err(StarryError::from(Errno::ESOCKTNOSUPPORT));
                }
            };
            let sock1 = Socket::new(sock1.into(), AF_UNIX);
            let sock2 = Socket::new(sock2.into(), AF_UNIX);

            if raw_ty & O_NONBLOCK != 0 {
                sock1.set_nonblocking(true)?;
                sock2.set_nonblocking(true)?;
            }
            Ok([
                alloc::sync::Arc::try_new(sock1).map_err(|_| StarryError::NoMemory)?,
                alloc::sync::Arc::try_new(sock2).map_err(|_| StarryError::NoMemory)?,
            ])
        },
        cloexec,
    )?;
    first.install();
    second.install();
    Ok(0)
}

fn validate_unix_protocol(protocol: u32) -> StarryResult<()> {
    // Linux accepts PF_UNIX as a legacy protocol number in addition to zero.
    if protocol != 0 && protocol != AF_UNIX {
        return Err(StarryError::from(Errno::EPROTONOSUPPORT));
    }
    Ok(())
}

pub(crate) fn uring_accept(
    current: &crate::task::UserTaskRef,
    listener: &Socket,
    sqe: &crate::file::io_uring::IoUringSqe,
) -> StarryResult<isize> {
    if sqe.rw_flags & !(O_CLOEXEC | O_NONBLOCK) != 0 || sqe.splice_fd_in != 0 {
        return Err(StarryError::InvalidInput);
    }
    let socket = Socket::in_network(
        listener.try_accept()?,
        listener.ip_domain(),
        listener.network().clone(),
    );
    install_accepted(
        current,
        socket,
        UserPtr::from(sqe.addr as *mut sockaddr),
        UserPtr::from(sqe.off as *mut socklen_t),
        sqe.rw_flags,
    )
}

pub(crate) fn uring_connect(
    current: &crate::task::UserTaskRef,
    socket: &Socket,
    sqe: &crate::file::io_uring::IoUringSqe,
    started: &mut bool,
) -> StarryResult<isize> {
    let status = if *started {
        socket.connect_status()?
    } else {
        let mut addr = SocketAddrEx::read_from_user(
            current,
            UserConstPtr::from(sqe.addr as *const sockaddr),
            sqe.off.try_into().map_err(|_| StarryError::InvalidInput)?,
        )?;
        if socket.ip_domain() == AF_INET6 {
            addr = normalize_socket_addr_ex_for_ip_stack(addr, false)?;
        }
        let status = socket.start_connect(addr)?;
        *started = true;
        status
    };
    match status {
        ax_net_runtime::ConnectStatus::Connected => Ok(0),
        ax_net_runtime::ConnectStatus::InProgress => Err(StarryError::WouldBlock),
    }
}
