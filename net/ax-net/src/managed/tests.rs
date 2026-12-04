use alloc::{string::ToString, vec};
use core::net::{IpAddr, Ipv4Addr};

use ax_sync::RawSpinRwLock;
use smoltcp::{
    phy::ChecksumCapabilities,
    wire::{Icmpv6Packet, Icmpv6Repr, Ipv4Repr, Ipv6Repr, NdiscRepr, UdpPacket, UdpRepr},
};

use super::*;
use crate::{
    config::{InterfaceFlags, InterfaceKind},
    router::{RouteTable, Rule},
    service::NetInterface,
};

const CLIENT: Ipv4Addr = Ipv4Addr::new(10, 10, 1, 2);
const SERVER: Ipv4Addr = Ipv4Addr::new(10, 10, 2, 2);

fn create_port(
    id: u32,
    guest: Ipv4Addr,
    allow: Vec<ManagedRule>,
) -> (Arc<ManagedInterface>, Arc<AtomicU64>) {
    let mut gateway = guest.octets();
    gateway[3] = 1;
    let received = Arc::new(AtomicU64::new(0));
    let observed = received.clone();
    let port = Arc::new(ManagedInterface::new(
        InterfaceId::new(id),
        "test-guest".to_string(),
        ManagedConfig {
            mac: [2, 3, 4, 5, 6, id as u8],
            links: vec![StaticLink {
                guest: guest.into(),
                gateway: Ipv4Addr::from(gateway).into(),
                prefix_len: 30,
            }],
            allow,
        },
        Box::new(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }),
    ));
    (port, received)
}

fn datagram(
    port: &ManagedInterface,
    source: Ipv4Addr,
    destination: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
) -> Vec<u8> {
    let udp = UdpRepr { src_port, dst_port };
    let payload = b"test";
    let ip = Ipv4Repr {
        src_addr: source,
        dst_addr: destination,
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + payload.len(),
        hop_limit: 64,
    };
    let mut bytes = vec![0; ip.buffer_len() + ip.payload_len];
    let caps = ChecksumCapabilities::default();
    let mut packet = Ipv4Packet::new_unchecked(&mut bytes);
    ip.emit(&mut packet, &caps);
    udp.emit(
        &mut UdpPacket::new_unchecked(packet.payload_mut()),
        &source.into(),
        &destination.into(),
        payload.len(),
        |buffer| buffer.copy_from_slice(payload),
        &caps,
    );
    ethernet(
        EthernetAddress(port.config.mac),
        port.mac,
        EthernetProtocol::Ipv4,
        &bytes,
    )
}

#[test]
fn routes_only_authorized_endpoints_and_retires_return_paths() {
    let routes = Arc::new(RawSpinRwLock::new(RouteTable::new()));
    let control = NetControl::new(vec![], routes.clone(), vec![]);
    let mut router = Router::new(routes);
    let mut sockets = SocketSet::new(vec![]);
    let mut gateway = Gateway::default();
    let now = Instant::from_millis(20);
    let (client, client_rx) = create_port(
        2,
        CLIENT,
        vec![ManagedRule {
            target: ManagedTarget::Guest,
            destination: IpAddr::V4(SERVER),
            tcp: false,
            port: 5001,
        }],
    );
    let (server, server_rx) = create_port(3, SERVER, vec![]);
    gateway.add(client.clone());
    gateway.add(server.clone());

    // An allow rule grants one service, and the destination VM can reply
    // through the corresponding active link without its own initiating rule.
    for (src, dst) in [(32123, 5001), (32124, 5002)] {
        client
            .enqueue(&datagram(&client, CLIENT, SERVER, src, dst))
            .unwrap();
    }
    gateway.poll(&mut router, &control, now, &mut sockets);
    assert_eq!(server_rx.load(Ordering::Relaxed), 1);
    assert_eq!(client.counters.denied.load(Ordering::Relaxed), 1);
    let response = datagram(&server, SERVER, CLIENT, 5001, 32123);
    server.enqueue(&response).unwrap();
    gateway.poll(&mut router, &control, now, &mut sockets);
    assert_eq!(client_rx.load(Ordering::Relaxed), 1);

    // Closing the original link revokes existing flow authorizations and all
    // frames queued on it. A replacement has an entirely new interface ID.
    let waiting = datagram(&client, CLIENT, SERVER, 32123, 5001);
    client.enqueue(&waiting).unwrap();
    gateway.remove(client.id).unwrap();
    assert_eq!(client.enqueue(&waiting), Err(ManagedError::Closed));
    assert!(client.queues.lock().from_guest.is_empty());
    let (replacement, replacement_rx) = create_port(4, CLIENT, vec![]);
    gateway.add(replacement);
    server.enqueue(&response).unwrap();
    gateway.poll(&mut router, &control, now, &mut sockets);
    assert_eq!(replacement_rx.load(Ordering::Relaxed), 0);
    assert_eq!(server_rx.load(Ordering::Relaxed), 1);
}

#[test]
fn private_link_is_bounded_and_never_floods_to_another_guest() {
    let routes = Arc::new(RawSpinRwLock::new(RouteTable::new()));
    let control = NetControl::new(vec![], routes.clone(), vec![]);
    let mut router = Router::new(routes);
    let mut sockets = SocketSet::new(vec![]);
    let mut gateway = Gateway::default();
    let (source, _) = create_port(2, CLIENT, vec![]);
    let (peer, received) = create_port(3, SERVER, vec![]);
    let frame = datagram(&source, CLIENT, SERVER, 3001, 3002);
    for destination in [
        EthernetAddress(peer.config.mac),
        EthernetAddress::BROADCAST,
        EthernetAddress([1, 0, 94, 0, 0, 1]),
    ] {
        let mut candidate = frame.clone();
        EthernetFrame::new_unchecked(&mut candidate).set_dst_addr(destination);
        source.enqueue(&candidate).unwrap();
    }
    let mut other_mac = frame.clone();
    EthernetFrame::new_unchecked(&mut other_mac).set_src_addr(EthernetAddress(peer.config.mac));
    assert_eq!(source.enqueue(&other_mac), Err(ManagedError::Denied));
    source
        .enqueue(&datagram(&source, SERVER, CLIENT, 3001, 3002))
        .unwrap();
    gateway.add(source.clone());
    gateway.add(peer);
    gateway.poll(&mut router, &control, Instant::ZERO, &mut sockets);
    assert_eq!(received.load(Ordering::Relaxed), 0);
    assert_eq!(source.counters.denied.load(Ordering::Relaxed), 4);

    for _ in 0..QUEUE_DEPTH {
        source.enqueue(&frame).unwrap();
    }
    assert_eq!(source.enqueue(&frame), Err(ManagedError::Backpressure));
}

#[test]
fn neighbor_discovery_replies_only_on_the_requesting_link() {
    use core::net::Ipv6Addr;

    let routes = Arc::new(RawSpinRwLock::new(RouteTable::new()));
    let control = NetControl::new(vec![], routes.clone(), vec![]);
    let mut router = Router::new(routes);
    let mut sockets = SocketSet::new(vec![]);
    let mut policy = Gateway::default();
    let (mut source, responses) = create_port(2, CLIENT, vec![]);
    let (peer, peer_rx) = create_port(3, SERVER, vec![]);
    let guest: Ipv6Addr = "fd00:1::2".parse().unwrap();
    let gateway: Ipv6Addr = "fd00:1::1".parse().unwrap();
    let solicited: Ipv6Addr = "ff02::1:ff00:1".parse().unwrap();
    Arc::get_mut(&mut source)
        .unwrap()
        .config
        .links
        .push(StaticLink {
            guest: guest.into(),
            gateway: gateway.into(),
            prefix_len: 64,
        });
    policy.add(source.clone());
    policy.add(peer);

    let mac = EthernetAddress(source.config.mac);
    let solicitation = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
        target_addr: gateway,
        lladdr: Some(mac.into()),
    });
    let ip = Ipv6Repr {
        src_addr: guest,
        dst_addr: solicited,
        next_header: IpProtocol::Icmpv6,
        hop_limit: 255,
        payload_len: solicitation.buffer_len(),
    };
    let mut bytes = vec![0; ip.buffer_len() + ip.payload_len];
    let mut packet = Ipv6Packet::new_unchecked(&mut bytes);
    ip.emit(&mut packet);
    solicitation.emit(
        &guest,
        &solicited,
        &mut Icmpv6Packet::new_unchecked(packet.payload_mut()),
        &ChecksumCapabilities::default(),
    );
    let frame = ethernet(
        mac,
        EthernetAddress([0x33, 0x33, 0xff, 0, 0, 1]),
        EthernetProtocol::Ipv6,
        &bytes,
    );
    source.enqueue(&frame).unwrap();
    policy.poll(&mut router, &control, Instant::ZERO, &mut sockets);

    assert_eq!(responses.load(Ordering::Relaxed), 1);
    assert_eq!(peer_rx.load(Ordering::Relaxed), 0);
}

struct PhysicalDevice(Arc<AtomicU64>);

impl Device for PhysicalDevice {
    fn name(&self) -> &str {
        "test-uplink"
    }

    fn recv(
        &mut self,
        _: InterfaceId,
        _: &mut PacketBuffer<InterfaceId>,
        _: Instant,
        _: &mut dyn FnMut(&[u8]),
    ) -> usize {
        0
    }

    fn send(&mut self, _: IpAddress, _: &[u8], _: Instant) -> usize {
        0
    }

    fn try_forward(
        &mut self,
        _: IpAddress,
        packet: &[u8],
        _: Instant,
    ) -> Result<usize, NetDeviceError> {
        let packet = Ipv4Packet::new_checked(packet).expect("routed IPv4 packet");
        assert_eq!(packet.hop_limit(), 63);
        assert!(packet.verify_checksum());
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(14 + usize::from(packet.total_len()))
    }
}

#[test]
fn uplink_return_is_bound_to_the_selected_interface_and_live_flow() {
    let external = Ipv4Addr::new(192, 0, 2, 3);
    let physical_address = Ipv4Addr::new(192, 0, 2, 2);
    let physical_id = InterfaceId::new(2);
    let routes = Arc::new(RawSpinRwLock::new(RouteTable::new()));
    let mut router = Router::new(routes.clone());
    let sent = Arc::new(AtomicU64::new(0));
    let dev = router.add_device(physical_id, Box::new(PhysicalDevice(sent.clone())));
    let connected = IpCidr::new(physical_address.into(), 24);
    router.add_rule(Rule::new(
        connected,
        None,
        dev,
        physical_id,
        physical_address.into(),
        1,
    ));
    let control = NetControl::new(
        vec![NetInterface {
            id: physical_id,
            name: "test-uplink".to_string(),
            kind: InterfaceKind::Ethernet,
            mac: Some(EthernetAddress([2, 0, 1, 0, 0, 1])),
            ipv4: Some(smoltcp::wire::Ipv4Cidr::new(physical_address, 24)),
            ipv6: None,
            gateway: None,
            mtu: STANDARD_MTU,
            metric: 1,
            flags: InterfaceFlags::UP | InterfaceFlags::RUNNING,
        }],
        routes,
        vec![],
    );
    let mut sockets = SocketSet::new(vec![]);
    let mut gateway = Gateway::default();
    let (client, rx) = create_port(
        3,
        CLIENT,
        vec![ManagedRule {
            target: ManagedTarget::External,
            destination: external.into(),
            tcp: false,
            port: 5001,
        }],
    );
    gateway.add(client.clone());
    let request = datagram(&client, CLIENT, external, 30000, 5001);
    let response = datagram(&client, external, CLIENT, 5001, 30000);
    let ip_reply = EthernetFrame::new_checked(response.as_slice())
        .unwrap()
        .payload();
    assert!(gateway.intercept(physical_id, ip_reply, Instant::ZERO));
    assert_eq!(rx.load(Ordering::Relaxed), 0);

    client.enqueue(&request).unwrap();
    gateway.poll(&mut router, &control, Instant::ZERO, &mut sockets);
    assert_eq!(sent.load(Ordering::Relaxed), 1);
    assert!(gateway.intercept(InterfaceId::new(4), ip_reply, Instant::ZERO));
    assert_eq!(rx.load(Ordering::Relaxed), 0);
    assert!(gateway.intercept(physical_id, ip_reply, Instant::ZERO));
    assert_eq!(rx.load(Ordering::Relaxed), 1);
}
