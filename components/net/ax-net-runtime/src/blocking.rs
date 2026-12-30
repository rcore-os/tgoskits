//! Synchronous socket operations for ArceOS callers.
//!
//! Native Rust and POSIX use the same registration, timeout and retry behavior.
//! Starry can drive [`crate::poll_socket_io`] directly with interruptible waits.

use ax_task::executor::{block_on, block_on_timeout};
use axpoll::{IoEvents, Pollable};

use crate::{
    ConnectStatus, NetError, NetResult, RecvFlags, RecvOptions, SendFlags, SendOptions, Socket,
    SocketAddrEx, SocketOps, SocketWaitPolicy, poll_socket_io,
};

fn wait<T>(
    socket: &(impl Pollable + ?Sized),
    events: IoEvents,
    policy: SocketWaitPolicy,
    timeout_error: NetError,
    operation: impl FnMut() -> NetResult<T>,
) -> NetResult<T> {
    let future = poll_socket_io(socket, events, policy.nonblocking, operation);
    match policy.timeout {
        Some(duration) if !policy.nonblocking => {
            block_on_timeout(duration, future).map_err(|_| timeout_error)?
        }
        _ => block_on(future),
    }
}

/// Starts one connection and waits for completion unless the socket is nonblocking.
pub fn connect(socket: &(impl SocketOps + Pollable), peer: SocketAddrEx) -> NetResult {
    let policy = socket.send_wait_policy(false)?;
    match socket.start_connect(peer)? {
        ConnectStatus::Connected => Ok(()),
        ConnectStatus::InProgress if policy.nonblocking => Err(NetError::InProgress),
        ConnectStatus::InProgress => wait(
            socket,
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

/// Accepts a pending connection using the listener's receive policy.
pub fn accept(listener: &(impl SocketOps + Pollable)) -> NetResult<Socket> {
    wait(
        listener,
        IoEvents::IN,
        listener.recv_wait_policy(false)?,
        NetError::WouldBlock,
        || listener.try_accept(),
    )
}

/// Submits a byte slice, respecting both the descriptor and per-send flags.
pub fn send(
    socket: &(impl SocketOps + Pollable),
    bytes: &[u8],
    options: &mut SendOptions,
) -> NetResult<usize> {
    let policy = socket.send_wait_policy(options.flags.contains(SendFlags::DONTWAIT))?;
    wait(socket, IoEvents::OUT, policy, NetError::WouldBlock, || {
        socket.try_send(bytes, options)
    })
}

/// Receives into a caller-owned slice under a single timeout across retries.
pub fn recv(
    socket: &(impl SocketOps + Pollable),
    mut bytes: &mut [u8],
    options: &mut RecvOptions<'_>,
) -> NetResult<usize> {
    let policy = socket.recv_wait_policy(options.flags.contains(RecvFlags::DONTWAIT))?;
    wait(socket, IoEvents::IN, policy, NetError::WouldBlock, || {
        socket.try_recv(&mut bytes, options)
    })
}
