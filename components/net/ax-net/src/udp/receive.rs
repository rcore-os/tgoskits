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
    wire::IpEndpoint,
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
            state: Mutex::new_initialized(ReceiveState {
                connected_peer: None,
                buffer: PacketBuffer::new(
                    vec![PacketMetadata::EMPTY; 256],
                    vec![0; UDP_RX_BUF_LEN],
                ),
            }),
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

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear();
        // Closing smoltcp used to notify its public receive registration.
        // That registration is private now, so the owned queue must notify it.
        self.notify_readers();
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

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, string::String, vec, vec::Vec};
    use std::{sync::Barrier, thread};

    use ax_sync::RawSpinRwLock;
    use smoltcp::wire::{IpAddress, IpListenEndpoint, Ipv4Address, Ipv4Cidr};

    use super::*;
    use crate::{
        config::{InterfaceFlags, InterfaceKind},
        consts::{STANDARD_MTU, UDP_TX_BUF_LEN},
        device::LoopbackDevice,
        router::{RouteTable, Router, Rule},
        service::{NetControl, NetInterface, Service},
    };

    const RX_PORT: u16 = 4000;
    const PEER_A_PORT: u16 = 4001;
    const PEER_B_PORT: u16 = 4002;

    struct LoopbackHarness {
        service: Service,
        sockets: SocketSet<'static>,
        ingress: Arc<UdpIngress>,
        receiver: Arc<UdpReceiver>,
        readiness_version: ReadinessVersion,
        peer_a: SocketHandle,
        peer_b: SocketHandle,
        rx_endpoint: IpEndpoint,
        peer_a_endpoint: IpEndpoint,
        peer_b_endpoint: IpEndpoint,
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
        let poll_state = Arc::new(PollSet::new());
        let readiness_version = ReadinessVersion::new();
        let receiver = UdpReceiver::new(
            rx_handle,
            ingress.clone(),
            general,
            poll_state,
            readiness_version.clone(),
        );
        receiver.arm(sockets.get_mut::<smol::Socket>(rx_handle));

        LoopbackHarness {
            service,
            sockets,
            ingress,
            receiver,
            readiness_version,
            peer_a,
            peer_b,
            rx_endpoint,
            peer_a_endpoint,
            peer_b_endpoint,
        }
    }

    impl LoopbackHarness {
        fn poll_once(&mut self) {
            self.service.poll(&mut self.sockets, &self.ingress);
        }

        fn deliver(&mut self, sender: SocketHandle, payload: &[u8]) {
            self.sockets
                .get_mut::<smol::Socket>(sender)
                .send_slice(payload, self.rx_endpoint)
                .unwrap();
            // First poll emits TX into loopback RX; second poll delivers ingress.
            self.poll_once();
            self.poll_once();
        }
    }

    fn recv_datagram(receiver: &UdpReceiver, flags: RecvFlags) -> NetResult<(IpEndpoint, Vec<u8>)> {
        receiver.with_datagram(flags, |meta, payload| {
            Ok((meta.transport.endpoint, payload.to_vec()))
        })
    }

    #[test]
    fn drain_drops_non_matching_peer_without_publishing_readiness() {
        let mut harness = loopback_harness();
        let peer_b = harness.peer_b;
        harness
            .receiver
            .set_connected_peer(Some(harness.peer_a_endpoint));
        let before = harness.readiness_version.current();

        harness.deliver(peer_b, b"rogue");

        assert_eq!(harness.readiness_version.current(), before);
        assert!(!harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Err(NetError::WouldBlock)
        );
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::empty()),
            Err(NetError::WouldBlock)
        );
    }

    #[test]
    fn connect_and_reconnect_retain_already_queued_datagrams() {
        let mut harness = loopback_harness();
        let peer_a = harness.peer_a;
        let peer_b = harness.peer_b;
        let peer_a_endpoint = harness.peer_a_endpoint;
        let peer_b_endpoint = harness.peer_b_endpoint;

        harness.deliver(peer_a, b"pre_connect");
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
        assert!(harness.receiver.can_recv());

        harness.receiver.set_connected_peer(Some(peer_b_endpoint));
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

        let before = harness.readiness_version.current();
        harness.deliver(peer_a, b"stale_a");
        assert_eq!(harness.readiness_version.current(), before);
        assert!(!harness.receiver.can_recv());
        assert_eq!(
            recv_datagram(&harness.receiver, RecvFlags::PEEK),
            Err(NetError::WouldBlock)
        );

        harness.deliver(peer_b, b"new_b");
        assert_ne!(harness.readiness_version.current(), before);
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

        let start = Barrier::new(2);
        let writer_done = AtomicBool::new(false);
        let received = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                start.wait();
                let mut received = [false; TOTAL];
                let mut count = 0usize;
                loop {
                    if receiver.can_recv() {
                        let peeked = receiver
                            .with_datagram(RecvFlags::PEEK, |meta, payload| {
                                assert_eq!(meta.transport.endpoint, peer_b_endpoint);
                                assert_eq!(payload.len(), 1);
                                Ok(payload[0])
                            })
                            .expect("can_recv promised a datagram for PEEK");
                        let consumed = receiver
                            .with_datagram(RecvFlags::empty(), |meta, payload| {
                                assert_eq!(meta.transport.endpoint, peer_b_endpoint);
                                assert_eq!(payload.len(), 1);
                                Ok(payload[0])
                            })
                            .expect("can_recv promised a datagram for dequeue");
                        assert_eq!(
                            peeked, consumed,
                            "PEEK and dequeue must observe the same head datagram"
                        );
                        let index = consumed as usize;
                        assert!(index < TOTAL);
                        assert!(!received[index], "datagram {index} was delivered twice");
                        received[index] = true;
                        count += 1;
                        continue;
                    }
                    if writer_done.load(Ordering::Acquire) && !receiver.can_recv() {
                        break;
                    }
                    thread::yield_now();
                }
                assert!(
                    received.iter().all(|seen| *seen),
                    "concurrent reconnect/drain lost queued datagrams"
                );
                count
            });

            start.wait();
            for index in 0..TOTAL {
                // Toggle to the old peer to exercise the former snapshot/prune
                // race; peer_b is restored before draining each peer_b datagram.
                receiver.set_connected_peer(Some(peer_a_endpoint));
                receiver.set_connected_peer(Some(peer_b_endpoint));
                harness.deliver(peer_b, &[index as u8]);
            }
            writer_done.store(true, Ordering::Release);
            reader.join().unwrap()
        });

        assert_eq!(received, TOTAL);
        assert!(!harness.receiver.can_recv());
    }

    #[test]
    fn barrier_ordered_reconnect_keeps_pre_queued_datagram_readable() {
        let mut harness = loopback_harness();
        let peer_a = harness.peer_a;
        let peer_a_endpoint = harness.peer_a_endpoint;
        let peer_b_endpoint = harness.peer_b_endpoint;
        harness.receiver.set_connected_peer(Some(peer_a_endpoint));
        harness.deliver(peer_a, b"pre_a");
        assert!(harness.receiver.can_recv());

        let receiver = harness.receiver.clone();
        let queued = Barrier::new(2);
        let reconnected = Barrier::new(2);
        std::thread::scope(|scope| {
            let reconnector = scope.spawn(|| {
                queued.wait();
                receiver.set_connected_peer(Some(peer_b_endpoint));
                reconnected.wait();
            });

            queued.wait();
            reconnected.wait();
            assert!(
                receiver.can_recv(),
                "pre-queued datagram disappeared across reconnect"
            );
            assert_eq!(
                recv_datagram(&receiver, RecvFlags::PEEK),
                Ok((peer_a_endpoint, b"pre_a".to_vec()))
            );
            assert!(receiver.can_recv(), "PEEK must not consume the datagram");
            assert_eq!(
                recv_datagram(&receiver, RecvFlags::empty()),
                Ok((peer_a_endpoint, b"pre_a".to_vec()))
            );
            assert!(!receiver.can_recv(), "dequeue drained the only datagram");
            assert_eq!(
                recv_datagram(&receiver, RecvFlags::empty()),
                Err(NetError::WouldBlock)
            );
            reconnector.join().unwrap();
        });
    }
}
