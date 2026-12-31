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
use axpoll::{IoEvents, Source};
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::udp::{self as smol, UdpMetadata},
    storage::{PacketBuffer, PacketMetadata},
    wire::IpEndpoint,
};

use crate::{
    InterfaceId, NetError, NetResult, RecvFlags,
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

/// Checks whether a datagram sender satisfies a connected peer filter.
fn endpoint_matches(expected: IpEndpoint, sender: IpEndpoint) -> bool {
    (expected.addr.is_unspecified() || expected.addr == sender.addr)
        && (expected.port == 0 || expected.port == sender.port)
}

fn peer_matches(expected: Option<IpEndpoint>, sender: IpEndpoint) -> bool {
    match expected {
        Some(peer) => endpoint_matches(peer, sender),
        None => true,
    }
}

/// Receive-side peer filter and datagram queue share one synchronization
/// boundary so peer updates, ingress filtering and consumption observe a
/// consistent state.
struct ReceiveState {
    connected_peer: Option<IpEndpoint>,
    buffer: PacketBuffer<'static, ReceivedDatagram>,
}

/// One receiver owns the handle identity, its datagrams and their notifications.
/// Queue access always follows the socket-set lock; no queue path reacquires it.
pub(super) struct UdpReceiver {
    handle: SocketHandle,
    state: Mutex<ReceiveState>,
    general: Arc<GeneralOptions>,
    poll_state: Arc<Source>,
    waker: Waker,
    closed: AtomicBool,
}

impl UdpReceiver {
    pub(super) fn new(
        handle: SocketHandle,
        ingress: Arc<UdpIngress>,
        general: Arc<GeneralOptions>,
        poll_state: Arc<Source>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|receiver| Self {
            handle,
            state: Mutex::new_initialized(ReceiveState {
                connected_peer: None,
                buffer: PacketBuffer::new(
                    vec![PacketMetadata::EMPTY; 256],
                    vec![0; UDP_RX_BUF_LEN],
                ),
            }),
            general,
            poll_state,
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

    pub(super) fn set_connected_peer(&self, peer: Option<IpEndpoint>) {
        // Linux keeps already queued datagrams in `sk_receive_queue` across
        // connect/reconnect; filtering applies only to newly arriving packets.
        self.state.lock().connected_peer = peer;
    }

    pub(super) fn with_datagram<R>(
        &self,
        flags: RecvFlags,
        consume: impl FnOnce(ReceivedDatagram, &[u8]) -> NetResult<R>,
    ) -> NetResult<R> {
        let mut state = self.state.lock();
        let (meta, payload) = if flags.contains(RecvFlags::PEEK) {
            state.buffer.peek().map(|(meta, payload)| (*meta, payload))
        } else {
            state
                .buffer
                .dequeue()
                .map(|(meta, payload)| (meta, &*payload))
        }
        .map_err(|_| NetError::WouldBlock)?;
        consume(meta, payload)
    }

    pub(super) fn can_recv(&self) -> bool {
        !self.state.lock().buffer.is_empty()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear();
        defer_poll_wake(
            self.poll_state.clone(),
            IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP,
        );
    }

    /// Discards unpublished data when a bind transaction rolls back.
    pub(super) fn clear(&self) {
        let mut state = self.state.lock();
        while state.buffer.dequeue().is_ok() {}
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
                let mut state = self.state.lock();
                if !peer_matches(state.connected_peer, transport.endpoint) {
                    false
                } else if let Ok(destination) = state.buffer.enqueue(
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

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, string::String, vec, vec::Vec};
    use std::{sync::mpsc, thread};

    use ax_sync::RawSpinRwLock;
    use smoltcp::wire::{IpAddress, IpListenEndpoint, Ipv4Address, Ipv4Cidr};

    use super::*;
    use crate::{
        SOCKET_SET,
        config::{InterfaceFlags, InterfaceKind},
        consts::{STANDARD_MTU, UDP_TX_BUF_LEN},
        device::LoopbackDevice,
        drain_deferred_poll_wakes,
        observations::{observe, subscribe},
        readiness::{Protocol, ProtocolBinding},
        router::{RouteTable, Router, Rule},
        service::{NetControl, NetInterface, Service},
        udp::UdpSocket,
    };

    // Host models have no executor. Serialize drains so one test cannot
    // consume another's deferred wake between retirement and replacement.
    static DRAIN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const RX_PORT: u16 = 4000;
    const PEER_A_PORT: u16 = 4001;
    const PEER_B_PORT: u16 = 4002;

    struct LoopbackHarness {
        service: Service,
        sockets: SocketSet<'static>,
        ingress: Arc<UdpIngress>,
        receiver: Arc<UdpReceiver>,
        peer_a: SocketHandle,
        peer_b: SocketHandle,
        rx_endpoint: IpEndpoint,
        peer_a_endpoint: IpEndpoint,
        peer_b_endpoint: IpEndpoint,
    }

    #[test]
    fn one_shot_tx_slot_rearms_until_ownership_changes() {
        let _owner = DRAIN.lock().unwrap();
        let mut socket = UdpSocket::new();
        let original = observe(&socket, IoEvents::OUT);

        socket.with_smol_socket(|udp| udp.bind(RX_PORT).unwrap());
        assert_eq!(original.woke(), 0, "notification ran inside smoltcp");
        drain_deferred_poll_wakes();
        assert_eq!(original.woke(), 1);
        socket.with_smol_socket(|udp| udp.close());
        drain_deferred_poll_wakes();
        assert_eq!(original.woke(), 2, "TX slot was not restored");

        // Transfer this exact handle with its previous wake still queued.
        // The stale callback must neither publish nor replace the new slot.
        socket.with_smol_socket(|udp| udp.bind(RX_PORT).unwrap());
        let next = Arc::new(Source::new());
        let replacement = subscribe(&next, IoEvents::OUT);
        socket.binding = ProtocolBinding::new(
            &mut SOCKET_SET.inner.lock(),
            socket.receiver.handle(),
            Protocol::Udp,
            &next,
        );
        drain_deferred_poll_wakes();
        assert_eq!(original.woke(), 2);
        assert_eq!(replacement.woke(), 0);

        socket.with_smol_socket(|udp| udp.close());
        drain_deferred_poll_wakes();
        assert_eq!(replacement.woke(), 1);
        assert_eq!(original.woke(), 2);
        drop(original);
        drop(socket);
        drain_deferred_poll_wakes();
        assert_eq!(replacement.woke(), 1);
    }

    #[test]
    fn connect_and_reconnect_retain_already_queued_datagrams() {
        let mut harness = loopback_harness();
        let peer_a = harness.peer_a;
        let peer_b = harness.peer_b;
        let peer_a_endpoint = harness.peer_a_endpoint;
        let peer_b_endpoint = harness.peer_b_endpoint;

        let incoming = subscribe(&harness.receiver.poll_state, IoEvents::IN);
        harness.deliver(peer_a, b"pre_connect");
        assert_eq!(incoming.woke(), 1);
        assert!(harness.receiver.can_recv());

        harness.receiver.set_connected_peer(Some(peer_a_endpoint));
        assert!(harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Ok((peer_a_endpoint, b"pre_connect".to_vec()))
        );
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::empty()),
            Ok((peer_a_endpoint, b"pre_connect".to_vec()))
        );
        assert!(!harness.receiver.can_recv());

        harness.deliver(peer_a, b"queued_a");
        assert_eq!(incoming.woke(), 2);
        assert!(harness.receiver.can_recv());

        // A reconnect on a different thread must not prune a published packet.
        thread::scope(|scope| {
            let receiver = &harness.receiver;
            scope.spawn(move || receiver.set_connected_peer(Some(peer_b_endpoint)));
        });
        assert!(harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Ok((peer_a_endpoint, b"queued_a".to_vec()))
        );
        assert!(harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::empty()),
            Ok((peer_a_endpoint, b"queued_a".to_vec()))
        );
        assert!(!harness.receiver.can_recv());

        harness.deliver(peer_a, b"stale_a");
        assert_eq!(incoming.woke(), 2);
        assert!(!harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Err(NetError::WouldBlock)
        );

        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::empty()),
            Err(NetError::WouldBlock)
        );
        harness.deliver(peer_b, b"new_b");
        assert_eq!(incoming.woke(), 3);
        assert!(harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Ok((peer_b_endpoint, b"new_b".to_vec()))
        );
        assert!(harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::empty()),
            Ok((peer_b_endpoint, b"new_b".to_vec()))
        );
        assert!(!harness.receiver.can_recv());
    }

    #[test]
    fn concurrent_reconnect_and_drain_never_lose_queued_datagrams() {
        const TOTAL: usize = 64;

        let mut harness = loopback_harness();
        let peer_b = harness.peer_b;
        let peer_a_endpoint = harness.peer_a_endpoint;
        let peer_b_endpoint = harness.peer_b_endpoint;
        let receiver = harness.receiver.clone();
        receiver.set_connected_peer(Some(peer_a_endpoint));

        thread::scope(|scope| {
            // Bound producer lead while allowing reconnect to overlap dequeue.
            // Channel closure releases the reader if the producer fails.
            let (published, arrivals) = mpsc::sync_channel(1);
            let reader = scope.spawn(move || {
                for index in 0..TOTAL {
                    arrivals.recv().unwrap();
                    assert!(receiver.can_recv());
                    let expected = (peer_b_endpoint, vec![index as u8]);
                    let peek = recv_datagram(&receiver, RecvFlags::PEEK).unwrap();
                    assert_eq!(peek, expected);
                    let consumed = recv_datagram(&receiver, RecvFlags::empty()).unwrap();
                    assert_eq!(consumed, expected);
                }
            });

            for index in 0..TOTAL {
                harness.receiver.set_connected_peer(Some(peer_a_endpoint));
                harness.receiver.set_connected_peer(Some(peer_b_endpoint));
                harness.deliver(peer_b, &[index as u8]);
                published.send(()).unwrap();
            }
            reader.join().unwrap();
        });
        assert!(!harness.receiver.can_recv());
    }

    fn loopback_harness() -> LoopbackHarness {
        let local_addr = IpAddress::Ipv4(Ipv4Address::LOCALHOST);
        let routes = Arc::new(RawSpinRwLock::new_initialized(RouteTable::new()));
        let mut router = Router::new(routes.clone());
        let lo_dev = router.add_device(InterfaceId::LOOPBACK, Box::new(LoopbackDevice::new()));
        let lo_ip = Ipv4Cidr::new(Ipv4Address::LOCALHOST, 8);
        router.add_rule(Rule::new(
            lo_ip.into(),
            None,
            lo_dev,
            InterfaceId::LOOPBACK,
            lo_ip.address().into(),
            0,
        ));
        let interfaces = vec![NetInterface {
            tun: None,
            id: InterfaceId::LOOPBACK,
            name: String::from("lo"),
            kind: InterfaceKind::Loopback,
            mac: None,
            ipv4: Some(lo_ip),
            gateway: None,
            mtu: STANDARD_MTU,
            metric: 0,
            flags: InterfaceFlags::UP | InterfaceFlags::RUNNING | InterfaceFlags::LOOPBACK,
        }];
        let control = Arc::new(NetControl::new(interfaces, routes, Vec::new()));
        let mut service = Service::new(router, control);
        service.iface.update_ip_addrs(|addrs| {
            addrs.push(lo_ip.into()).unwrap();
        });

        let mut sockets: SocketSet<'static> = SocketSet::new(Vec::new());
        let ingress = Arc::new(UdpIngress::new());
        let rx_endpoint = IpEndpoint::new(local_addr, RX_PORT);
        let peer_a_endpoint = IpEndpoint::new(local_addr, PEER_A_PORT);
        let peer_b_endpoint = IpEndpoint::new(local_addr, PEER_B_PORT);

        let mut rx_socket = udp_socket();
        rx_socket
            .bind(IpListenEndpoint {
                addr: Some(local_addr),
                port: RX_PORT,
            })
            .unwrap();
        let rx_handle = sockets.add(rx_socket);

        let mut peer_a_socket = udp_socket();
        peer_a_socket
            .bind(IpListenEndpoint {
                addr: Some(local_addr),
                port: PEER_A_PORT,
            })
            .unwrap();
        let peer_a = sockets.add(peer_a_socket);

        let mut peer_b_socket = udp_socket();
        peer_b_socket
            .bind(IpListenEndpoint {
                addr: Some(local_addr),
                port: PEER_B_PORT,
            })
            .unwrap();
        let peer_b = sockets.add(peer_b_socket);

        let general = Arc::new(GeneralOptions::new(2, 2, 17));
        let receiver = UdpReceiver::new(rx_handle, ingress.clone(), general, Arc::default());
        receiver.arm(sockets.get_mut::<smol::Socket>(rx_handle));

        LoopbackHarness {
            service,
            sockets,
            ingress,
            receiver,
            peer_a,
            peer_b,
            rx_endpoint,
            peer_a_endpoint,
            peer_b_endpoint,
        }
    }

    fn udp_socket() -> smol::Socket<'static> {
        smol::Socket::new(
            smol::PacketBuffer::new(
                vec![smol::PacketMetadata::EMPTY; 1],
                vec![0; UDP_RX_BUF_LEN],
            ),
            smol::PacketBuffer::new(
                vec![smol::PacketMetadata::EMPTY; 16],
                vec![0; UDP_TX_BUF_LEN],
            ),
        )
    }

    impl LoopbackHarness {
        fn deliver(&mut self, sender: SocketHandle, payload: &[u8]) {
            self.sockets
                .get_mut::<smol::Socket>(sender)
                .send_slice(payload, self.rx_endpoint)
                .unwrap();
            // First poll emits TX into loopback RX; second poll delivers ingress.
            self.service.poll(&mut self.sockets, &self.ingress);
            self.service.poll(&mut self.sockets, &self.ingress);
            let _owner = DRAIN.lock().unwrap();
            drain_deferred_poll_wakes();
        }
    }

    fn recv_datagram(receiver: &UdpReceiver, flags: RecvFlags) -> NetResult<(IpEndpoint, Vec<u8>)> {
        receiver.with_datagram(flags, |meta, payload| {
            Ok((meta.transport.endpoint, payload.to_vec()))
        })
    }
}
