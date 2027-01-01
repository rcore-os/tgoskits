//! Task-neutral socket waits and protocol-owned one-shot wake slots.
//!
//! Socket waits use a check/register/recheck handshake. The consuming
//! OS chooses how the future is driven, timed out, or interrupted. Protocol
//! slots are owned by the socket, not by any individual waiting task.

use alloc::{
    sync::{Arc, Weak},
    task::Wake,
};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::{Poll, Waker},
};

use axpoll::{IoEvents, Readiness, Source};
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::{raw, tcp, udp},
};

use crate::{NetError, NetResult};

/// Repeats one non-blocking operation after race-free readiness registration.
///
/// Dropping the future drops its subscriptions, so an OS-level timeout, signal, or
/// task cancellation cannot leave a stale socket waiter behind.
pub async fn poll_socket_io<P, F, T>(
    pollable: &P,
    events: IoEvents,
    nonblocking: bool,
    mut operation: F,
) -> NetResult<T>
where
    P: Readiness + ?Sized,
    F: FnMut() -> NetResult<T>,
{
    if nonblocking {
        return operation();
    }
    // Socket operations cannot guarantee handoff on cancellation or peek.
    axpoll::wait_for(
        events,
        || match operation() {
            Err(NetError::WouldBlock) => Poll::Pending,
            result => Poll::Ready(result),
        },
        |q| {
            pollable.poll_ready(q);
        },
    )
    .await
    .map_err(|_| NetError::NoMemory)?
}

/// The UDP receive slot belongs to the synchronous ingress handoff.
#[derive(Clone, Copy)]
pub(crate) enum Protocol {
    Tcp,
    Accept(Option<smoltcp::wire::IpListenEndpoint>),
    Udp,
    Raw,
}

/// One binding per smoltcp handle owner, independent of observer lifetimes.
pub(crate) struct ProtocolBinding {
    active: Arc<AtomicBool>,
}

impl ProtocolBinding {
    pub(crate) fn new(
        sockets: &mut SocketSet<'_>,
        handle: SocketHandle,
        protocol: Protocol,
        source: &Arc<Source>,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        for receive in [true, false] {
            // A pending child only needs the state-change wake on its RX slot.
            if matches!(
                (protocol, receive),
                (Protocol::Udp, true) | (Protocol::Accept(_), false)
            ) {
                continue;
            }
            Arc::new(ProtocolWake {
                handle,
                active: active.clone(),
                source: Arc::downgrade(source),
                protocol,
                receive,
            })
            .arm(sockets);
        }
        Self { active }
    }

    /// Invalidate before releasing or transferring a reusable socket handle.
    pub(crate) fn retire(&self) {
        self.active.store(false, Ordering::Release);
    }
}

impl Drop for ProtocolBinding {
    fn drop(&mut self) {
        self.retire();
    }
}

pub(super) struct ProtocolWake {
    handle: SocketHandle,
    active: Arc<AtomicBool>,
    source: Weak<Source>,
    protocol: Protocol,
    receive: bool,
}

impl Wake for ProtocolWake {
    fn wake(self: Arc<Self>) {
        super::enqueue_poll_wake(super::DeferredPollEntry::Protocol(self));
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.clone().wake();
    }
}

impl ProtocolWake {
    // A single-use slot must be restored before any observer can consume
    // the notification. The set lock orders validation against handle reuse.
    pub(super) fn rearm(self: &Arc<Self>) -> Option<(Arc<Source>, IoEvents)> {
        let ready = {
            let mut sockets = crate::SOCKET_SET.inner.lock();
            if !self.active.load(Ordering::Acquire) {
                return None;
            }
            if matches!(self.protocol, Protocol::Accept(_)) {
                // Once acceptable, further payload belongs to the future
                // accepted endpoint, not a new listener edge.
                if !crate::listen_table::is_acceptable(&sockets, self.handle) {
                    self.arm(&mut sockets);
                    return None;
                }
            } else {
                self.arm(&mut sockets);
            }
            match self.protocol {
                Protocol::Accept(_) => IoEvents::IN,
                Protocol::Tcp => {
                    let socket = sockets.get::<tcp::Socket>(self.handle);
                    let mut ready = self.direction();
                    ready |= tcp_terminal(socket.state());
                    if socket.state() == tcp::State::Closed {
                        ready |= IoEvents::OUT | IoEvents::ERR;
                    }
                    ready
                }
                _ => self.direction(),
            }
        };
        let source = self.source.upgrade()?;
        if let Protocol::Accept(Some(endpoint)) = self.protocol {
            crate::LISTEN_TABLE.notify_accept_peers(endpoint, &source);
        }
        Some((source, ready))
    }

    fn arm(self: &Arc<Self>, sockets: &mut SocketSet<'_>) {
        let waker = Waker::from(self.clone());
        match self.protocol {
            Protocol::Tcp | Protocol::Accept(_) => {
                let socket = sockets.get_mut::<tcp::Socket>(self.handle);
                if self.receive {
                    socket.register_recv_waker(&waker);
                } else {
                    socket.register_send_waker(&waker);
                }
            }
            Protocol::Raw => {
                let socket = sockets.get_mut::<raw::Socket>(self.handle);
                if self.receive {
                    socket.register_recv_waker(&waker);
                } else {
                    socket.register_send_waker(&waker);
                }
            }
            Protocol::Udp => sockets
                .get_mut::<udp::Socket>(self.handle)
                .register_send_waker(&waker),
        }
    }

    fn direction(&self) -> IoEvents {
        if self.receive {
            IoEvents::IN
        } else {
            IoEvents::OUT
        }
    }
}

/// FIN is visible even while the receive buffer still holds unread data.
pub(crate) fn tcp_terminal(state: tcp::State) -> IoEvents {
    use tcp::State;
    match state {
        State::CloseWait => IoEvents::IN | IoEvents::RDHUP,
        State::Closing | State::LastAck | State::TimeWait | State::Closed => {
            IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP
        }
        _ => IoEvents::empty(),
    }
}
