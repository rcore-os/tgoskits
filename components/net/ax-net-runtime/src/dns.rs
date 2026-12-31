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
    ConnectStatus, IpVersion, NetError, NetResult, RecvOptions, SendOptions, SocketAddrEx,
    SocketOps, TcpSocket, UdpSocket, poll_socket_io,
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
    truncated: bool,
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
            truncated: false,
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
        error = match block_on_timeout(budget, attempt) {
            Ok(Ok(())) => NetError::NotFound,
            Ok(Err(e)) => e,
            Err(_) => NetError::TimedOut,
        };
        // Finish collecting out-of-order UDP replies before opening a stream.
        // Only matching TC responses qualify for TCP. Successful sibling
        // answers remain available even if this server stops responding.
        for question in &mut questions {
            if !core::mem::take(&mut question.truncated) {
                continue;
            }
            let remaining = deadline.saturating_sub(monotonic_time());
            if remaining.is_zero() {
                error = NetError::TimedOut;
                break;
            }
            let fallback = tcp_answer(server, &question.query, &mut buffer);
            match block_on_timeout(remaining.min(budget), fallback) {
                Ok(Ok(answer)) => question.answer = Some(answer),
                Ok(Err(e)) => error = e,
                Err(_) => error = NetError::TimedOut,
            }
        }
        if questions.iter().all(|q| q.answer.is_some()) {
            error = NetError::NotFound;
            break;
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
                Err(ax_net::Error::MessageTooLong) => question.truncated = true,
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

// RFC 1035 section 4.2.2 frames each message with a two-byte network-order
// length. Neither the prefix nor the response has to fit in one TCP segment.
async fn tcp_answer(server: IpAddr, query: &Query, buffer: &mut Vec<u8>) -> NetResult<Vec<IpAddr>> {
    let socket = TcpSocket::new(server.into());
    let peer = SocketAddrEx::Ip(SocketAddr::new(server, 53));
    if matches!(socket.start_connect(peer)?, ConnectStatus::InProgress) {
        poll_socket_io(&socket, IoEvents::OUT, false, || {
            match socket.connect_status()? {
                ConnectStatus::Connected => Ok(()),
                ConnectStatus::InProgress => Err(NetError::WouldBlock),
            }
        })
        .await?;
    }
    let question = query.as_bytes();
    let length = u16::try_from(question.len()).map_err(|_| NetError::MessageTooLong)?;
    buffer[..2].copy_from_slice(&length.to_be_bytes());
    buffer[2..2 + question.len()].copy_from_slice(question);
    let mut frame = &buffer[..2 + question.len()];
    while !frame.is_empty() {
        let n = poll_socket_io(&socket, IoEvents::OUT, false, || {
            socket.try_send(frame, &mut SendOptions::default())
        })
        .await?;
        if n == 0 {
            return Err(NetError::BrokenPipe);
        }
        frame = &frame[n..];
    }
    let mut size = [0; 2];
    read_exact(&socket, &mut size).await?;
    let size = usize::from(u16::from_be_bytes(size));
    if size > buffer.len() {
        buffer
            .try_reserve_exact(size - buffer.len())
            .map_err(|_| NetError::NoMemory)?;
        buffer.resize(size, 0);
    }
    read_exact(&socket, &mut buffer[..size]).await?;
    Ok(query.decode(&buffer[..size])?)
}

async fn read_exact(socket: &TcpSocket, mut data: &mut [u8]) -> NetResult {
    while !data.is_empty() {
        let n = poll_socket_io(socket, IoEvents::IN, false, || {
            socket.try_recv(&mut *data, &mut RecvOptions::default())
        })
        .await?;
        if n == 0 {
            return Err(NetError::InvalidData);
        }
        data = &mut data[n..];
    }
    Ok(())
}
