use core::net::{IpAddr, SocketAddr};

pub use ax_net_runtime::IpVersion;
use ax_net_runtime::{
    RecvFlags, RecvOptions, SendOptions, Shutdown, Socket, SocketAddrEx, SocketOps, TcpSocket,
    UdpSocket, blocking,
    options::{Configurable, SetSocketOption},
};
use axpoll::{IoEvents, Pollable};

use crate::{ApiResult, io::AxPollState};

/// A handle to a TCP socket.
pub struct AxTcpSocketHandle(TcpSocket);

/// A handle to a UDP socket.
pub struct AxUdpSocketHandle(UdpSocket);

////////////////////////////////////////////////////////////////////////////////
// TCP socket
////////////////////////////////////////////////////////////////////////////////

pub fn ax_tcp_socket(version: IpVersion) -> AxTcpSocketHandle {
    AxTcpSocketHandle(TcpSocket::new(version))
}

pub fn ax_tcp_socket_addr(socket: &AxTcpSocketHandle) -> ApiResult<SocketAddr> {
    into_ip_addr(socket.0.local_addr()?)
}

pub fn ax_tcp_peer_addr(socket: &AxTcpSocketHandle) -> ApiResult<SocketAddr> {
    into_ip_addr(socket.0.peer_addr()?)
}

pub fn ax_tcp_set_nonblocking(socket: &AxTcpSocketHandle, nonblocking: bool) -> ApiResult {
    socket
        .0
        .set_option(SetSocketOption::NonBlocking(&nonblocking))?;
    Ok(())
}

pub fn ax_tcp_connect(socket: &AxTcpSocketHandle, addr: SocketAddr) -> ApiResult {
    blocking::connect(&socket.0, SocketAddrEx::Ip(addr)).map_err(Into::into)
}

pub fn ax_tcp_bind(socket: &AxTcpSocketHandle, addr: SocketAddr) -> ApiResult {
    socket.0.bind(SocketAddrEx::Ip(addr))?;
    Ok(())
}

pub fn ax_tcp_listen(socket: &AxTcpSocketHandle, backlog: usize) -> ApiResult {
    socket.0.listen(backlog)?;
    Ok(())
}

pub fn ax_tcp_accept(socket: &AxTcpSocketHandle) -> ApiResult<(AxTcpSocketHandle, SocketAddr)> {
    let new_sock = blocking::accept(&socket.0)?;
    let Socket::Tcp(new_sock) = new_sock else {
        unreachable!("TCP listener accepted a non-TCP socket");
    };
    let addr = into_ip_addr(new_sock.peer_addr()?)?;
    Ok((AxTcpSocketHandle(*new_sock), addr))
}

pub fn ax_tcp_send(socket: &AxTcpSocketHandle, buf: &[u8]) -> ApiResult<usize> {
    blocking::send(&socket.0, buf, &mut SendOptions::default()).map_err(Into::into)
}

pub fn ax_tcp_recv(socket: &AxTcpSocketHandle, buf: &mut [u8]) -> ApiResult<usize> {
    blocking::recv(&socket.0, buf, &mut RecvOptions::default()).map_err(Into::into)
}

pub fn ax_tcp_poll(socket: &AxTcpSocketHandle) -> ApiResult<AxPollState> {
    Ok(poll_state(socket.0.poll(), socket.0.readiness_version()))
}

pub fn ax_tcp_shutdown(socket: &AxTcpSocketHandle) -> ApiResult {
    socket.0.shutdown(Shutdown::Both)?;
    Ok(())
}

////////////////////////////////////////////////////////////////////////////////
// UDP socket
////////////////////////////////////////////////////////////////////////////////

pub fn ax_udp_socket(version: IpVersion) -> AxUdpSocketHandle {
    AxUdpSocketHandle(UdpSocket::new(version))
}

pub fn ax_udp_socket_addr(socket: &AxUdpSocketHandle) -> ApiResult<SocketAddr> {
    into_ip_addr(socket.0.local_addr()?)
}

pub fn ax_udp_peer_addr(socket: &AxUdpSocketHandle) -> ApiResult<SocketAddr> {
    into_ip_addr(socket.0.peer_addr()?)
}

pub fn ax_udp_set_nonblocking(socket: &AxUdpSocketHandle, nonblocking: bool) -> ApiResult {
    socket
        .0
        .set_option(SetSocketOption::NonBlocking(&nonblocking))?;
    Ok(())
}

pub fn ax_udp_bind(socket: &AxUdpSocketHandle, addr: SocketAddr) -> ApiResult {
    socket.0.bind(SocketAddrEx::Ip(addr))?;
    Ok(())
}

pub fn ax_udp_recv_from(
    socket: &AxUdpSocketHandle,
    buf: &mut [u8],
) -> ApiResult<(usize, SocketAddr)> {
    udp_recv_from(socket, buf, RecvFlags::empty())
}

pub fn ax_udp_peek_from(
    socket: &AxUdpSocketHandle,
    buf: &mut [u8],
) -> ApiResult<(usize, SocketAddr)> {
    udp_recv_from(socket, buf, RecvFlags::PEEK)
}

pub fn ax_udp_send_to(
    socket: &AxUdpSocketHandle,
    buf: &[u8],
    addr: SocketAddr,
) -> ApiResult<usize> {
    let mut options = SendOptions {
        to: Some(SocketAddrEx::Ip(addr)),
        ..SendOptions::default()
    };
    blocking::send(&socket.0, buf, &mut options).map_err(Into::into)
}

pub fn ax_udp_connect(socket: &AxUdpSocketHandle, addr: SocketAddr) -> ApiResult {
    blocking::connect(&socket.0, SocketAddrEx::Ip(addr)).map_err(Into::into)
}

pub fn ax_udp_send(socket: &AxUdpSocketHandle, buf: &[u8]) -> ApiResult<usize> {
    blocking::send(&socket.0, buf, &mut SendOptions::default()).map_err(Into::into)
}

pub fn ax_udp_recv(socket: &AxUdpSocketHandle, buf: &mut [u8]) -> ApiResult<usize> {
    blocking::recv(&socket.0, buf, &mut RecvOptions::default()).map_err(Into::into)
}

pub fn ax_udp_poll(socket: &AxUdpSocketHandle) -> ApiResult<AxPollState> {
    Ok(poll_state(socket.0.poll(), socket.0.readiness_version()))
}

////////////////////////////////////////////////////////////////////////////////
// Miscellaneous
////////////////////////////////////////////////////////////////////////////////

pub fn ax_dns_query(domain_name: &str) -> ApiResult<alloc::vec::Vec<IpAddr>> {
    Ok(ax_net_runtime::dns_query(domain_name)?)
}

fn into_ip_addr(addr: SocketAddrEx) -> ApiResult<SocketAddr> {
    Ok(addr.into_ip()?)
}

fn udp_recv_from(
    socket: &AxUdpSocketHandle,
    buf: &mut [u8],
    flags: RecvFlags,
) -> ApiResult<(usize, SocketAddr)> {
    let mut from = SocketAddrEx::Ip(SocketAddr::from(([0; 4], 0)));
    let mut options = RecvOptions {
        from: Some(&mut from),
        flags,
        ..RecvOptions::default()
    };
    let len = blocking::recv(&socket.0, buf, &mut options)?;
    Ok((len, from.into_ip()?))
}

fn poll_state(events: IoEvents, version: u64) -> AxPollState {
    AxPollState {
        readable: events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP),
        writable: events.contains(IoEvents::OUT),
        read_readiness_version: version,
        write_readiness_version: version,
    }
}
