//! DNS queries over namespace-local UDP sockets.
use alloc::{vec, vec::Vec};
use core::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use ax_net::dns::Query;

use crate::{NetError, NetResult, RecvOptions, SendOptions, SocketAddrEx, SocketOps, UdpSocket};

/// Resolves an IPv4 host name using the current server list.
pub fn dns_query(name: &str) -> NetResult<Vec<IpAddr>> {
    dns_query_timeout(name, Duration::from_secs(5))
}

/// Tries the configured servers within one monotonic timeout.
pub fn dns_query_timeout(name: &str, timeout: Duration) -> NetResult<Vec<IpAddr>> {
    if let Ok(address) = name.parse() {
        return Ok(vec![address]);
    }

    let servers = crate::dns_servers();
    if servers.is_empty() {
        return Err(NetError::NotFound);
    }
    let start = ax_time::monotonic_time_nanos();
    let per_server = (timeout.as_nanos() / servers.len() as u128).min(u128::from(u64::MAX)) as u64;
    let mut error = NetError::TimedOut;
    for (i, server) in servers.into_iter().enumerate() {
        let id = ax_time::monotonic_time_nanos() as u16;
        let query = Query::new(name, id, false).map_err(|_| NetError::InvalidInput)?;
        let socket = UdpSocket::new(crate::IpVersion::Ipv4);
        if let Err(e) = socket.start_connect(SocketAddrEx::Ip(SocketAddr::new(server.into(), 53))) {
            error = e;
            continue;
        }
        socket.try_send(query.as_bytes(), &mut SendOptions::default())?;
        let deadline = start.saturating_add(per_server.saturating_mul(i as u64 + 1));
        let mut buf = vec![0; 4096];
        while ax_time::monotonic_time_nanos() < deadline {
            let n = match socket.try_recv(&mut buf[..], &mut RecvOptions::default()) {
                Ok(n) => n,
                Err(NetError::WouldBlock) => {
                    crate::yield_network_thread();
                    continue;
                }
                Err(e) => {
                    error = e;
                    break;
                }
            };
            let Ok(addresses) = query.decode(&buf[..n]) else {
                continue;
            };
            if !addresses.is_empty() {
                return Ok(addresses);
            }
            error = NetError::NotFound;
            break;
        }
    }
    Err(error)
}
