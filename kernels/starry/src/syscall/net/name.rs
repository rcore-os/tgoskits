use core::net::{Ipv6Addr, SocketAddr};

use ax_net_runtime::{SocketAddrEx, SocketOps};
use linux_raw_sys::net::{AF_INET6, sockaddr, socklen_t};

use super::addr::{SocketAddrExt, socket_addr_ex_for_user_name};
use crate::{
    StarryError, StarryResult,
    file::{FileLike, PacketSocket, Socket, netlink::NetlinkSocket},
    mm::UserPtr,
};

pub fn sys_getsockname(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
) -> crate::StarryResult<isize> {
    if let Ok(packet) = PacketSocket::from_fd(fd) {
        let local_addr = packet.local_addr();
        let mut addrlen_value = read_addrlen(current, addrlen)?;
        local_addr.write_to_user(current, addr.as_ptr(), &mut addrlen_value)?;
        addrlen.write(current, addrlen_value)?;
        return Ok(0);
    }

    if let Ok(socket) = NetlinkSocket::from_fd(fd) {
        let local_addr = socket.local_addr();
        let mut addrlen_value = read_addrlen(current, addrlen)?;
        debug!("sys_getsockname <= fd: {fd}, netlink_addr: {local_addr:?}");
        super::addr::write_netlink_addr(current, &local_addr, addr, &mut addrlen_value)?;
        addrlen.write(current, addrlen_value)?;
        return Ok(0);
    }

    let socket = Socket::from_fd(fd)?;
    let local_addr = match socket.local_addr()? {
        SocketAddrEx::Ip(SocketAddr::V4(addr))
            if socket.ip_domain() == AF_INET6 && addr.ip().is_unspecified() && addr.port() == 0 =>
        {
            // The unbound name is native IPv6 even when the stack uses IPv4 endpoints.
            SocketAddrEx::Ip(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))
        }
        addr => socket_addr_ex_for_user_name(socket.ip_domain(), addr),
    };
    let mut addrlen_value = read_addrlen(current, addrlen)?;
    debug!("sys_getsockname <= fd: {fd}, addr: {local_addr:?}");

    local_addr.write_to_user(current, addr, &mut addrlen_value)?;
    addrlen.write(current, addrlen_value)?;
    Ok(0)
}

pub fn sys_getpeername(
    current: &crate::task::UserTaskRef,
    fd: i32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
) -> crate::StarryResult<isize> {
    let socket = Socket::from_fd(fd)?;
    let peer_addr = socket_addr_ex_for_user_name(socket.ip_domain(), socket.peer_addr()?);
    let mut addrlen_value = read_addrlen(current, addrlen)?;
    debug!("sys_getpeername <= fd: {fd}, addr: {peer_addr:?}");

    peer_addr.write_to_user(current, addr, &mut addrlen_value)?;
    addrlen.write(current, addrlen_value)?;
    Ok(0)
}

fn read_addrlen(
    current: &crate::task::UserTaskRef,
    addrlen: UserPtr<socklen_t>,
) -> StarryResult<socklen_t> {
    let len = addrlen.read(current)?;
    // Linux reads the length as a signed int, even though libc exposes socklen_t.
    if len > i32::MAX as socklen_t {
        return Err(StarryError::InvalidInput);
    }
    Ok(len)
}
