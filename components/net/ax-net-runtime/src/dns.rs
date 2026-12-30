//! DNS queries over namespace-local UDP sockets.
use alloc::{vec, vec::Vec};
use core::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use ax_net::dns::Query;
use ax_task::executor::block_on_timeout;
use ax_time::monotonic_time;
use axpoll::IoEvents;
use smallvec::SmallVec;

use crate::{
    IpVersion, NetError, NetResult, RecvOptions, SendOptions, SocketAddrEx, SocketOps, UdpSocket,
    poll_socket_io,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const ROUNDS: usize = 2;

/// Resolves both address families, returning IPv4 answers first.
pub fn dns_query(name: &str) -> NetResult<Vec<IpAddr>> {
    dns_query_for(name, None)
}

/// Selects the answer family independently of the DNS server's transport.
/// With no family specified, send both questions before waiting for replies.
pub fn dns_query_for(name: &str, family: Option<IpVersion>) -> NetResult<Vec<IpAddr>> {
    resolve(name, family, DEFAULT_TIMEOUT)
}

/// Resolves both families within a single monotonic timeout including retries.
pub fn dns_query_timeout(name: &str, timeout: Duration) -> NetResult<Vec<IpAddr>> {
    resolve(name, None, timeout)
}

// A completed negative answer also retires its question. Keep the state outside
// the timed future so cancellation never discards a successful sibling answer.
struct Question {
    query: Query,
    answer: Option<Vec<IpAddr>>,
}

fn resolve(name: &str, family: Option<IpVersion>, timeout: Duration) -> NetResult<Vec<IpAddr>> {
    if let Ok(address) = name.parse::<IpAddr>() {
        return match (family, address) {
            (Some(IpVersion::Ipv4), IpAddr::V6(_)) | (Some(IpVersion::Ipv6), IpAddr::V4(_)) => {
                Err(NetError::NotFound)
            }
            _ => Ok(vec![address]),
        };
    }
    // An invalid literal or a scoped address cannot be represented as an
    // IpAddr. The POSIX adapter handles numeric zones before DNS resolution.
    if name.contains(':') {
        return Err(NetError::InvalidInput);
    }
    let start = monotonic_time();
    let servers = crate::dns_servers();
    if servers.is_empty() {
        return Err(NetError::NotFound);
    }
    let id = start.as_nanos() as u16;
    let mut questions = SmallVec::<[Question; 2]>::new();
    let families = [IpVersion::Ipv4, IpVersion::Ipv6];
    for &version in family.as_ref().map_or(&families[..], core::slice::from_ref) {
        let ipv6 = matches!(version, IpVersion::Ipv6);
        let query = Query::new(name, id.wrapping_add(u16::from(ipv6)), ipv6)
            .map_err(|_| NetError::InvalidInput)?;
        questions.push(Question {
            query,
            answer: None,
        });
    }

    let deadline = start.saturating_add(timeout);
    let attempts = servers.len() * ROUNDS;
    let mut error = NetError::TimedOut;
    let mut buffer = vec![0; 4096];
    for (index, &server) in servers.iter().cycle().take(attempts).enumerate() {
        let now = monotonic_time();
        let remaining = deadline.saturating_sub(now);
        if remaining.is_zero() {
            error = NetError::TimedOut;
            break;
        }
        // Divide only the remaining budget so a fast refusal gives the next
        // server more time without ever extending the original deadline.
        let budget = remaining / (attempts - index) as u32;
        let attempt = exchange(
            server,
            &mut questions,
            &mut buffer,
            now.saturating_add(budget),
        );
        match block_on_timeout(budget, attempt) {
            Ok(Ok(())) => {
                error = NetError::NotFound;
                break;
            }
            Ok(Err(e)) => error = e,
            Err(_) => error = NetError::TimedOut,
        }
    }
    let addresses: Vec<_> = questions
        .into_iter()
        .filter_map(|q| q.answer)
        .flatten()
        .collect();
    if addresses.is_empty() {
        Err(error)
    } else {
        Ok(addresses)
    }
}

async fn exchange(
    server: IpAddr,
    questions: &mut [Question],
    buffer: &mut [u8],
    deadline: Duration,
) -> NetResult {
    let socket = UdpSocket::new(server.into());
    socket.start_connect(SocketAddrEx::Ip(SocketAddr::new(server, 53)))?;
    let mut pending: SmallVec<[&mut Question; 2]> = questions
        .iter_mut()
        .filter(|q| q.answer.is_none())
        .collect();
    for question in &pending {
        poll_socket_io(&socket, IoEvents::OUT, false, || {
            socket.try_send(question.query.as_bytes(), &mut SendOptions::default())
        })
        .await?;
    }
    let mut error = None;
    while !pending.is_empty() {
        // Ignore unrelated datagrams, but do not let a busy socket defeat the timer.
        if monotonic_time() >= deadline {
            return Err(NetError::TimedOut);
        }
        let n = poll_socket_io(&socket, IoEvents::IN, false, || {
            socket.try_recv(&mut *buffer, &mut RecvOptions::default())
        })
        .await?;
        for (index, question) in pending.iter_mut().enumerate() {
            match question.query.decode(&buffer[..n]) {
                Ok(answer) => question.answer = Some(answer),
                Err(ax_net::Error::Invalid) => continue,
                Err(e) => error = Some(NetError::from(e)),
            }
            // Retire this ID for this attempt even on a retryable error.
            // A duplicate reply cannot complete the other question.
            pending.swap_remove(index);
            break;
        }
    }
    error.map_or(Ok(()), Err)
}
