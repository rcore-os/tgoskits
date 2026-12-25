//! Owned UDP datagrams and the synchronous smoltcp ingress handoff.
//!
//! The protocol executor holds `SOCKET_SET` for the entire handoff. smoltcp's
//! private receive waker only identifies a candidate; it also fires on failed
//! enqueue, bind and close, so only an actual dequeue publishes a datagram.
//! Application receive readiness belongs exclusively to the owned queue.

use alloc::{
    sync::{Arc, Weak},
    task::Wake,
    vec,
};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

use ax_sync::{Mutex, RawSpinLock};
use axpoll::IoEvents;
use axpoll_set::PollSet;
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::udp::{self as smol, UdpMetadata},
    storage::{PacketBuffer, PacketMetadata},
};

use crate::{
    InterfaceId, NetError, NetResult, ReadinessVersion, RecvFlags,
    consts::UDP_RX_BUF_LEN,
    defer_poll_wake,
    general::GeneralOptions,
    rx_meta::{IngressPacketMetadata, Ipv4IngressPacketInfo},
};

/// Metadata owned together with one datagram's payload.
#[derive(Clone, Copy)]
pub(super) struct ReceivedDatagram {
    pub transport: UdpMetadata,
    pub packet_info: Option<(InterfaceId, Ipv4IngressPacketInfo)>,
}

#[derive(Default)]
struct IngressCandidate {
    active: bool,
    receiver: Option<Weak<UdpReceiver>>,
}

/// A single protocol call can select at most one UDP socket in smoltcp 0.13.1.
/// This slot is scoped to that call, never a retained packet-id lookup table.
pub(crate) struct UdpIngress {
    candidate: RawSpinLock<IngressCandidate>,
}

impl UdpIngress {
    pub(crate) fn new() -> Self {
        Self {
            candidate: RawSpinLock::new_initialized(IngressCandidate::default()),
        }
    }

    /// Called with the socket-set lock held, before exactly one ingress poll.
    pub(crate) fn begin(&self) {
        let previous = {
            let mut candidate = self.candidate.lock();
            candidate.active = true;
            candidate.receiver.take()
        };
        // Do not release a possibly final Weak allocation under the spin lock.
        drop(previous);
    }

    fn mark(&self, receiver: &Weak<UdpReceiver>) {
        let previous = {
            let mut candidate = self.candidate.lock();
            if candidate.active {
                candidate.receiver.replace(receiver.clone())
            } else {
                None
            }
        };
        drop(previous);
    }

    /// Completes the handoff before the next ingress or any egress processing.
    pub(crate) fn finish(
        &self,
        sockets: &mut SocketSet<'_>,
        context: Option<IngressPacketMetadata>,
    ) {
        let candidate = {
            let mut candidate = self.candidate.lock();
            candidate.active = false;
            candidate.receiver.take()
        };
        let receiver = candidate.and_then(|receiver| receiver.upgrade());
        if let Some(receiver) = receiver {
            // Removal and this handoff share the socket-set lock. The socket
            // is removed before its owning receiver can be destroyed, so a
            // live Weak upgrade cannot identify a subsequently reused handle.
            let socket = sockets.get_mut::<smol::Socket>(receiver.handle);
            receiver.drain(socket, context);
            receiver.arm(socket);
        }
    }
}

/// One receiver owns the handle identity, its datagrams and their notifications.
/// Queue access always follows the socket-set lock; no queue path reacquires it.
pub(super) struct UdpReceiver {
    handle: SocketHandle,
    queue: Mutex<PacketBuffer<'static, ReceivedDatagram>>,
    general: Arc<GeneralOptions>,
    poll_state: Arc<PollSet>,
    readiness_version: ReadinessVersion,
    waker: Waker,
    closed: AtomicBool,
}

impl UdpReceiver {
    pub(super) fn new(
        handle: SocketHandle,
        ingress: Arc<UdpIngress>,
        general: Arc<GeneralOptions>,
        poll_state: Arc<PollSet>,
        readiness_version: ReadinessVersion,
    ) -> Arc<Self> {
        Arc::new_cyclic(|receiver| Self {
            handle,
            queue: Mutex::new_initialized(PacketBuffer::new(
                vec![PacketMetadata::EMPTY; 256],
                vec![0; UDP_RX_BUF_LEN],
            )),
            general,
            poll_state,
            readiness_version,
            waker: Waker::from(Arc::new(ReceiveWake {
                ingress,
                receiver: receiver.clone(),
            })),
            closed: AtomicBool::new(false),
        })
    }

    pub(super) fn handle(&self) -> SocketHandle {
        self.handle
    }

    pub(super) fn arm(&self, socket: &mut smol::Socket<'_>) {
        socket.register_recv_waker(&self.waker);
    }

    pub(super) fn with_datagram<R>(
        &self,
        flags: RecvFlags,
        consume: impl FnOnce(ReceivedDatagram, &[u8]) -> NetResult<R>,
    ) -> NetResult<R> {
        let mut queue = self.queue.lock();
        let (meta, payload) = if flags.contains(RecvFlags::PEEK) {
            queue.peek().map(|(meta, payload)| (*meta, payload))
        } else {
            queue.dequeue().map(|(meta, payload)| (meta, &*payload))
        }
        .map_err(|_| NetError::WouldBlock)?;
        consume(meta, payload)
    }

    pub(super) fn can_recv(&self) -> bool {
        !self.queue.lock().is_empty()
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear();
        // Closing smoltcp used to notify its public receive registration.
        // That registration is private now, so the owned queue must notify it.
        self.notify_readers();
    }

    /// Discards unpublished data when a bind transaction rolls back.
    pub(super) fn clear(&self) {
        let mut queue = self.queue.lock();
        while queue.dequeue().is_ok() {}
    }

    fn drain(&self, socket: &mut smol::Socket<'_>, context: Option<IngressPacketMetadata>) {
        // Staging has exactly one packet slot. It is always drained, including
        // when the application queue is full, so no later poll can relabel it.
        let mut received = false;
        while let Ok((payload, transport)) = socket.recv() {
            // The one-slot staging buffer is empty at the preceding handoff's
            // exit. More than one packet would violate that ownership contract.
            debug_assert!(!received);
            if received {
                continue;
            }
            received = true;
            if self.closed.load(Ordering::Acquire) {
                continue;
            }
            let Some(context) = context else { continue };
            let packet_info = if self.general.recv_packet_info() {
                context.ipv4.map(|ipv4| (context.interface, ipv4))
            } else {
                None
            };
            if let Some(ipv4) = context.ipv4
                && transport.local_address != Some(ipv4.destination.into())
            {
                continue;
            }
            let accepted = {
                let mut queue = self.queue.lock();
                if let Ok(destination) = queue.enqueue(
                    payload.len(),
                    ReceivedDatagram {
                        transport,
                        packet_info,
                    },
                ) {
                    destination.copy_from_slice(payload);
                    true
                } else {
                    false
                }
            };
            if accepted {
                self.notify_readers();
            }
        }
        debug_assert!(!socket.can_recv());
    }

    fn notify_readers(&self) {
        self.readiness_version.publish();
        // Only the existing deferred notifier runs here; application wakes
        // execute after the outer protocol/socket locks have been released.
        defer_poll_wake(self.poll_state.clone(), IoEvents::IN);
    }
}

struct ReceiveWake {
    ingress: Arc<UdpIngress>,
    receiver: Weak<UdpReceiver>,
}

impl Wake for ReceiveWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.ingress.mark(&self.receiver);
    }
}
