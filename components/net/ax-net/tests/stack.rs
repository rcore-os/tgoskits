//! No host networking or sleeps. Every packet and timer is driven explicitly.
#![cfg(feature = "ipv4")]
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use ax_net::{Config, Error, Kind, Stack};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[cfg(feature = "udp")]
#[test]
fn single_slot_event_loop_preserves_datagrams_and_request_ownership() {
    use ax_net::{Outcome, Request};
    use ax_operation::Submission;
    use etherparse::{IpNumber, Ipv4Header, UdpHeader};

    let mut stack = Stack::new(Config {
        sockets: 1,
        queue: 1,
        ..Default::default()
    });
    #[cfg(not(feature = "tcp"))]
    assert_eq!(stack.open(Kind::Tcp, false), Err(Error::Unsupported));
    let id = stack.open(Kind::Udp, false).unwrap();
    let local = stack.bind(id, SocketAddr::new(LOCAL, 9000)).unwrap();
    assert_eq!(stack.open(Kind::Udp, false), Err(Error::NoBuffer));
    let receive = || Request::Receive {
        id,
        buffer: vec![9; 3],
        peek: false,
    };
    let Submission::Pending(token) = stack.submit(receive()).unwrap() else {
        panic!("empty socket")
    };
    let Some(Request::Receive { buffer, .. }) = stack.cancel(token) else {
        panic!("lost receive buffer")
    };
    assert_eq!(buffer, [9; 3]);
    assert!(stack.cancel(token).is_none());

    let mut ip = Ipv4Header::new(13, 42, IpNumber::UDP, [192, 0, 2, 1], [127, 0, 0, 1]).unwrap();
    ip.header_checksum = ip.calc_header_checksum();
    let udp = UdpHeader::with_ipv4_checksum(2300, 9000, &ip, b"hello").unwrap();
    let mut wire = ip.to_bytes().to_vec();
    wire.extend(udp.to_bytes());
    wire.extend(b"hello");
    wire[32] ^= 1;
    assert_eq!(stack.ingress(&wire), Err(Error::Invalid));
    wire[32] ^= 1;
    let Submission::Pending(second) = stack.submit(receive()).unwrap() else {
        panic!("bad packet delivered")
    };
    stack.ingress_on(7, &wire).unwrap();
    assert_eq!(stack.peek(id, &mut []).unwrap().total, 5);
    stack.advance(0, 1);
    assert!(stack.take_completion(token).is_none());
    let Outcome::Received(meta, data) = stack.take_completion(second).unwrap().unwrap() else {
        panic!("unexpected result")
    };
    assert_eq!(data, b"hel");
    assert_eq!(
        (meta.interface, meta.ttl, meta.total, meta.len),
        (7, 42, 5, 3)
    );
    assert_eq!(meta.dst, local);
    assert_eq!(meta.src, "192.0.2.1:2300".parse::<SocketAddr>().unwrap());
    assert_eq!(stack.pop_event(), Some(id));
    assert!(stack.pop_event().is_none());
    assert!(!stack.readiness(id).unwrap().readable);
    assert!(stack.take_completion(second).is_none());

    stack.send(id, b"1", LOCAL, Some(local)).unwrap();
    assert_eq!(
        stack.send(id, b"2", LOCAL, Some(local)),
        Err(Error::WouldBlock)
    );
    let first = stack.pop_packet().unwrap();
    assert_eq!(stack.pop_event(), Some(id));
    stack.ingress(&first).unwrap();
    stack.close(id);
    assert!(stack.pop_event().is_none());
    let replacement = stack.open(Kind::Udp, false).unwrap();
    assert_ne!(replacement, id);
    stack.bind(replacement, local).unwrap();
    assert_eq!(
        stack.peek(replacement, &mut [0]).unwrap_err(),
        Error::WouldBlock
    );
}

#[cfg(all(feature = "udp", feature = "ipv6", feature = "fragmentation"))]
#[test]
fn reverse_fragment_delivery_is_interface_scoped_and_lossless() {
    for ip in [LOCAL, IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)] {
        let mut s = Stack::new(Config {
            mtu: 1280,
            ..Default::default()
        });
        let id = s.open(Kind::Udp, ip.is_ipv6()).unwrap();
        let addr = s.bind(id, SocketAddr::new(ip, 12345)).unwrap();
        let data: Vec<u8> = (0..3101).map(|n| n as u8).collect();
        s.send(id, &data, ip, Some(addr)).unwrap();
        let packets: Vec<_> = std::iter::from_fn(|| s.pop_packet()).collect();
        assert_eq!(packets.len(), 3);
        s.ingress_on(1, &packets[0]).unwrap();
        for p in packets[1..].iter().rev() {
            s.ingress_on(2, p).unwrap()
        }
        assert!(!s.readiness(id).unwrap().readable);
        s.ingress_on(2, &packets[0]).unwrap();
        let mut output = vec![0; data.len()];
        assert_eq!(s.peek(id, &mut output).unwrap().interface, 2);
        assert_eq!(output, data);
        s.consume(id, output.len()).unwrap();
        s.advance(30000, 1);
        #[cfg(feature = "metrics")]
        if ip.is_ipv4() {
            let stats = s.snmp_stats();
            assert_eq!((stats.ip_in_receives, stats.ip_in_delivers), (4, 1));
            assert_eq!(
                (
                    stats.ip_reasm_reqds,
                    stats.ip_reasm_oks,
                    stats.ip_reasm_timeout,
                    stats.ip_reasm_fails
                ),
                (4, 1, 1, 1)
            );
            assert_eq!(
                (
                    stats.ip_out_requests,
                    stats.ip_out_transmits,
                    stats.ip_frag_oks,
                    stats.ip_frag_creates
                ),
                (1, 3, 1, 3)
            );
        }
        assert_eq!(s.next_deadline(), None);
    }
}

#[cfg(feature = "tcp")]
fn loopback(stack: &mut Stack) {
    use etherparse::{Ipv4HeaderSlice, TcpHeaderSlice};
    for _ in 0..128 {
        let Some(packet) = stack.pop_packet() else {
            return;
        };
        let ip = Ipv4HeaderSlice::from_slice(&packet).unwrap();
        let tcp = TcpHeaderSlice::from_slice(&packet[ip.slice().len()..]).unwrap();
        let data = &packet[ip.slice().len() + tcp.slice().len()..];
        assert_eq!(tcp.checksum(), tcp.calc_checksum_ipv4(&ip, data).unwrap());
        stack.ingress(&packet).unwrap();
    }
    panic!("loopback never quiesced")
}

#[cfg(feature = "tcp")]
#[test]
fn passive_open_copies_listener_options_on_the_final_ack() {
    let mut stack = Stack::new(Config::default());
    let listener = stack.open(Kind::Tcp, false).unwrap();
    let local = stack.bind(listener, SocketAddr::new(LOCAL, 8080)).unwrap();
    stack.listen(listener, 1).unwrap();
    let client = stack.open(Kind::Tcp, false).unwrap();
    stack.connect(client, LOCAL, local).unwrap();
    for _ in 0..2 {
        let packet = stack.pop_packet().unwrap();
        stack.ingress(&packet).unwrap();
    }
    assert_eq!(stack.accept(listener), Err(Error::WouldBlock));
    let mut opts = *stack.options(listener).unwrap();
    opts.ttl = 37;
    opts.keep_idle_ms = 30_000;
    stack.set_options(listener, opts).unwrap();
    let ack = stack.pop_packet().unwrap();
    stack.ingress(&ack).unwrap();
    opts.ttl = 42;
    opts.keep_idle_ms = 60_000;
    stack.set_options(listener, opts).unwrap();
    let child = stack.accept(listener).unwrap();
    let inherited = stack.options(child).unwrap();
    assert_eq!(inherited.ttl, 37);
    assert_eq!(inherited.keep_idle_ms, 30_000);
    assert!(!inherited.keepalive);
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_retransmits_lost_handshake_and_tail_then_completes_half_close() {
    use std::sync::Arc;

    use ax_net_buffer::Packet;

    let mut s = Stack::new(Config::default());
    let server = s.open(Kind::Tcp, false).unwrap();
    let listen = s.bind(server, SocketAddr::new(LOCAL, 8080)).unwrap();
    s.listen(server, 2).unwrap();
    let client = s.open(Kind::Tcp, false).unwrap();
    s.connect(client, LOCAL, listen).unwrap();
    let syn = s.pop_packet().unwrap();
    assert_eq!(syn[33], 2);
    let due = s.next_deadline().unwrap();
    s.advance(due - 1, 8);
    assert!(s.pop_packet().is_none());
    s.advance(due, 8);
    loopback(&mut s);
    let child = s.accept(server).unwrap();
    let local = s.addresses(client).unwrap().0.unwrap();
    assert_eq!(s.addresses(child).unwrap(), (Some(listen), Some(local)));
    assert!(s.readiness(client).unwrap().connected);
    assert!(s.tcp_info(child).unwrap().sack);
    #[cfg(feature = "metrics")]
    {
        let stats = s.snmp_stats();
        assert_eq!((stats.tcp_active_opens, stats.tcp_passive_opens), (1, 1));
        assert_eq!(stats.tcp_curr_estab, 2);
        assert_eq!(stats.tcp_retrans_segs, 1);
    }
    s.close(server);

    let mut opts = *s.options(client).unwrap();
    opts.nodelay = true;
    s.set_options(client, opts).unwrap();
    let chunk: Arc<[u8]> = vec![27; 2048].into();
    let mut packet = Packet::default();
    packet.append(chunk.clone(), 0..1024).unwrap();
    packet.append(chunk.clone(), 1024..2048).unwrap();
    assert_eq!(s.send_packet(client, &packet, LOCAL, None).unwrap(), 2048);
    drop(packet);
    let first = s.pop_packet().unwrap();
    let lost = s.pop_packet().unwrap();
    // The push boundary belongs to the tail of the write, even when lost.
    assert_eq!(first[33], 0x10);
    assert_eq!(lost[33], 0x18);
    s.ingress(&first).unwrap();
    loopback(&mut s);
    assert!(Arc::strong_count(&chunk) > 1);
    let deadline = s.next_deadline().unwrap();
    s.advance(deadline, 8);
    loopback(&mut s);
    assert_eq!(Arc::strong_count(&chunk), 1);
    let mut bytes = [0; 2048];
    assert_eq!(s.peek(child, &mut bytes).unwrap().len, 2048);
    assert_eq!(bytes.as_slice(), &*chunk);
    s.consume(child, 2048).unwrap();
    s.shutdown(client, false, true).unwrap();
    let writer = s.readiness(client).unwrap();
    assert!(writer.writable && !writer.read_closed && !writer.closed);
    loopback(&mut s);
    let reader = s.readiness(child).unwrap();
    assert!(reader.read_closed && reader.readable && reader.writable && !reader.closed);
    assert_eq!(s.peek(child, &mut bytes).unwrap().len, 0);
    assert_eq!(s.send(child, b"done", LOCAL, None).unwrap(), 4);
    s.close(child);
    loopback(&mut s);
    assert_eq!(s.peek(client, &mut bytes).unwrap().len, 4);
    assert_eq!(&bytes[..4], b"done");
    s.consume(client, 4).unwrap();
    assert_eq!(s.peek(client, &mut bytes).unwrap().len, 0);
    assert!(s.readiness(client).unwrap().closed);
    assert_eq!(s.tcp_info(client).unwrap().state, 6);
    #[cfg(feature = "metrics")]
    {
        let stats = s.snmp_stats();
        assert_eq!(stats.tcp_curr_estab, 0);
        assert_eq!(stats.tcp_retrans_segs, 2);
    }
    s.close(client);
    s.advance(deadline + 60000, 32);
    assert_eq!(s.addresses(client), Err(Error::Closed));
}

#[cfg(all(feature = "ipv6", feature = "udp"))]
#[test]
fn dual_stack_port_ownership_and_receive_address_follow_v6_only() {
    let mut s = Stack::new(Config::default());
    let v6 = s.open(Kind::Udp, true).unwrap();
    let v4 = s.open(Kind::Udp, false).unwrap();
    let any = "[::]:7900".parse().unwrap();
    let addr = SocketAddr::new(LOCAL, 7900);
    s.bind(v6, any).unwrap();
    assert_eq!(s.bind(v4, addr), Err(Error::InUse));
    let peer = s.bind(v4, SocketAddr::new(LOCAL, 0)).unwrap();
    s.send(v4, b"hi", LOCAL, Some(addr)).unwrap();
    let packet = s.pop_packet().unwrap();
    s.ingress(&packet).unwrap();
    let meta = s.peek(v6, &mut [0; 2]).unwrap();
    assert_eq!(
        meta.src.ip(),
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped())
    );
    assert_eq!(meta.src.port(), peer.port());
    assert_eq!(meta.dst.ip(), meta.src.ip());
    let mut opts = *s.options(v6).unwrap();
    opts.v6_only = true;
    assert_eq!(s.set_options(v6, opts), Err(Error::Invalid));
    s.close(v6);
    let only = s.open(Kind::Udp, true).unwrap();
    s.set_options(only, opts).unwrap();
    s.bind(only, any).unwrap();
    assert_eq!(s.ingress(&packet), Err(Error::Refused));
    assert_eq!(
        s.send(only, b"hi", LOCAL, Some(meta.src)),
        Err(Error::Invalid)
    );
    let native = s.open(Kind::Udp, false).unwrap();
    s.bind(native, addr).unwrap();
    s.ingress(&packet).unwrap();
    assert!(s.readiness(native).unwrap().readable);
    assert!(!s.readiness(only).unwrap().readable);
}

#[cfg(feature = "ipv6")]
#[test]
fn duplicate_address_detection_precedes_router_solicitation() {
    use ax_net::Slaac;
    let mut link = Slaac::new([2, 1, 2, 3, 4, 5]);
    let probe = link.poll(0).unwrap();
    assert_eq!(probe[40], 135);
    assert_eq!(&probe[48..], &link.link_local().octets());
    assert!(!link.link_local_ready());
    assert!(link.poll(999).is_none());
    let rs = link.poll(1000).unwrap();
    assert_eq!(rs[40], 133);
    assert!(link.link_local_ready());
    let mut duplicate = Slaac::new([2, 1, 2, 3, 4, 5]);
    duplicate.poll(0).unwrap();
    duplicate.ingress(10, &probe).unwrap();
    assert!(duplicate.poll(2000).is_none());
    assert!(!duplicate.link_local_ready());
}

#[cfg(all(feature = "udp", feature = "ipv6", feature = "fragmentation"))]
#[test]
fn udp_size_limits_follow_wire_family_and_path_mtu() {
    for (ip, header, limit) in [
        (LOCAL, 28, 65507),
        (IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 48, 65527),
    ] {
        let mut stack = Stack::new(Config::default());
        let id = stack.open(Kind::Udp, ip.is_ipv6()).unwrap();
        let addr = stack.bind(id, SocketAddr::new(ip, 9010)).unwrap();
        let mut opts = *stack.options(id).unwrap();
        opts.pmtudisc = 2;
        stack.set_options(id, opts).unwrap();
        let send = |s: &mut Stack, len: usize| s.send(id, &vec![1; len], ip, Some(addr));
        send(&mut stack, 1500 - header).unwrap();
        assert_eq!(stack.pop_packet().unwrap().len(), 1500);
        let error = send(&mut stack, 1501 - header).unwrap_err();
        assert_eq!(error, Error::MessageTooLong);
        assert!(stack.pop_packet().is_none());
        stack.set_loopback_mtu(65536).unwrap();
        assert_eq!(
            stack.path_mtu(ip, ip),
            if ip.is_ipv4() { 65535 } else { 65536 }
        );
        stack.set_loopback_mtu(i32::MAX as usize).unwrap();
        assert_eq!(stack.path_mtu(ip, ip), limit + header);
        assert_eq!(stack.path_mtu(ip, "192.0.2.1".parse().unwrap()), 1500);
        send(&mut stack, 1600 - header).unwrap();
        assert_eq!(stack.pop_packet().unwrap().len(), 1600);
        stack.set_loopback_mtu(1500).unwrap();
        opts.pmtudisc = 0;
        stack.set_options(id, opts).unwrap();
        assert_eq!(send(&mut stack, limit + 1), Err(error));
        assert_eq!(send(&mut stack, limit), Ok(limit));
        while let Some(fragment) = stack.pop_packet() {
            stack.ingress(&fragment).unwrap();
        }
        assert_eq!(stack.peek(id, &mut []).unwrap().total, limit);
    }
}

#[cfg(all(feature = "udp", feature = "icmp", feature = "ipv6"))]
#[test]
fn udp_port_unreachable_is_quoted_matched_and_consumed_once() {
    for (ip, header, code) in [
        (LOCAL, 20, [3, 3]),
        (IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 40, [1, 4]),
    ] {
        let mut stack = Stack::new(Config::default());
        let id = stack.open(Kind::Udp, ip.is_ipv6()).unwrap();
        let peer = SocketAddr::new(ip, 9020);
        stack.connect(id, ip, peer).unwrap();
        stack.send(id, &[8; 1300], ip, None).unwrap();
        let packet = stack.pop_packet().unwrap();
        assert_eq!(stack.ingress(&packet), Err(Error::Refused));
        assert_eq!(stack.take_error(id), Ok(None));
        let error = stack.pop_packet().expect("missing ICMP error");
        let port = stack.addresses(id).unwrap().0.unwrap().port();
        assert_eq!(
            ax_net::quoted_flow(&error).map(|(_, local, _)| local.port()),
            Some(port)
        );
        assert_eq!(&error[header..header + 2], &code);
        let quote = &error[header + 8..];
        assert!(quote.len() >= header + 8 && packet.starts_with(quote));
        assert!(error.len() <= if ip.is_ipv4() { 576 } else { 1280 });
        stack.ingress(&error).unwrap();
        let ready = stack.readiness(id).unwrap();
        assert!(ready.connected && !ready.closed);
        assert_eq!(ready.error, Some(Error::Refused));
        assert_eq!(stack.take_error(id), Ok(Some(Error::Refused)));
        assert_eq!(stack.take_error(id), Ok(None));
        stack.ingress(&error).unwrap();
        assert_eq!(stack.send(id, &[9], ip, None), Err(Error::Refused));
        assert_eq!(stack.take_error(id), Ok(None));
        stack.ingress(&error).unwrap();
        assert_eq!(stack.peek(id, &mut []).unwrap_err(), Error::Refused);
        assert_eq!(stack.peek(id, &mut []).unwrap_err(), Error::WouldBlock);
        stack.connect(id, ip, SocketAddr::new(ip, 9021)).unwrap();
        stack.ingress(&error).unwrap();
        assert_eq!(stack.take_error(id), Ok(None));
        assert!(stack.pop_packet().is_none());
    }
}

#[cfg(all(feature = "udp", feature = "icmp"))]
#[test]
fn udp_group_destinations_never_generate_icmp_errors() {
    let mut stack = Stack::new(Config::default());
    let id = stack.open(Kind::Udp, false).unwrap();
    for dst in [Ipv4Addr::BROADCAST, Ipv4Addr::new(239, 1, 1, 1)] {
        let peer = SocketAddr::new(dst.into(), 9030);
        stack.send(id, &[1], LOCAL, Some(peer)).unwrap();
        let packet = stack.pop_packet().unwrap();
        stack.ingress(&packet).unwrap();
        assert!(stack.pop_packet().is_none());
    }
}

#[cfg(feature = "udp")]
#[test]
fn deadlines_and_close_return_owned_buffers_exactly_once() {
    use ax_net::Request;
    use ax_operation::{Submission, SubmitError};
    let mut s = Stack::new(Config {
        queue: 2,
        sockets: 1,
        socket_buffer_bytes: 128,
        output_bytes: 64,
        fragment_bytes: 64,
        ..Default::default()
    });
    let id = s.open(Kind::Udp, false).unwrap();
    let local = s.bind(id, SocketAddr::new(LOCAL, 1337)).unwrap();
    assert_eq!(s.options(id).unwrap().recv_buf, 128);
    let recv = || Request::Receive {
        id,
        buffer: vec![42; 16],
        peek: false,
    };
    let Submission::Pending(first) = s.submit_until(recv(), Some(40)).unwrap() else {
        panic!()
    };
    let Submission::Pending(second) = s.submit_until(recv(), Some(30)).unwrap() else {
        panic!()
    };
    assert!(matches!(
        s.submit(recv()),
        Err(SubmitError::Busy(Request::Receive { .. }))
    ));
    assert_eq!(s.next_deadline(), Some(30));
    s.advance(29, 8);
    assert!(s.pop_completion().is_none());
    s.advance(30, 1);
    assert!(s.cancel(second).is_none());
    let (Request::Receive { buffer, .. }, Error::TimedOut) =
        s.take_completion(second).unwrap().unwrap_err()
    else {
        panic!()
    };
    assert_eq!(buffer, [42; 16]);
    // Byte capacity can run out before the packet slots do.
    s.send(id, &[0; 33], LOCAL, Some(local)).unwrap();
    let send = Request::Send {
        id,
        data: vec![1; 24],
        src: LOCAL,
        dst: Some(local),
    };
    let Submission::Pending(tx) = s.submit(send).unwrap() else {
        panic!()
    };
    s.pop_packet().unwrap();
    s.advance(31, 4);
    assert!(matches!(
        s.take_completion(tx),
        Some(Ok(ax_net::Outcome::Sent(24)))
    ));
    s.close(id);
    s.advance(32, 4);
    assert!(matches!(
        s.take_completion(first),
        Some(Err((Request::Receive { .. }, Error::Closed)))
    ));
    assert!(s.pop_completion().is_none());
    assert_eq!(s.next_deadline(), None);
}

#[cfg(feature = "smp")]
#[test]
fn listener_replicas_reserve_one_backlog_until_accept_or_teardown() {
    use std::sync::Arc;

    use ax_net::Backlog;
    let capacity = Arc::new(Backlog::new(1));
    let setup = || {
        let mut s = Stack::new(Config::default());
        let listener = s.open(Kind::Tcp, false).unwrap();
        let local = s.bind(listener, SocketAddr::new(LOCAL, 1443)).unwrap();
        s.listen_shared(listener, capacity.clone()).unwrap();
        let client = s.open(Kind::Tcp, false).unwrap();
        s.connect(client, LOCAL, local).unwrap();
        let syn = s.pop_packet().unwrap();
        (s, listener, syn)
    };
    let (mut a, listener, syn) = setup();
    let (mut b, other, second) = setup();
    a.ingress(&syn).unwrap();
    assert_eq!(b.ingress(&second), Err(Error::NoBuffer));
    loopback(&mut a);
    assert_eq!(b.ingress(&second), Err(Error::NoBuffer));
    let first = a.accept(listener).unwrap();
    b.ingress(&second).unwrap();
    b.close(other);
    assert!(a.readiness(first).unwrap().connected);
    let (mut c, _, third) = setup();
    c.ingress(&third).unwrap();
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_user_timeout_bounds_a_stalled_transfer_across_probes() {
    let mut s = Stack::new(Config::default());
    let sock = s.open(Kind::Tcp, false).unwrap();
    let addr = s.bind(sock, SocketAddr::new(LOCAL, 3141)).unwrap();
    s.listen(sock, 1).unwrap();
    let client = s.open(Kind::Tcp, false).unwrap();
    s.connect(client, LOCAL, addr).unwrap();
    loopback(&mut s);
    let mut opts = *s.options(client).unwrap();
    opts.user_timeout_ms = 150;
    s.set_options(client, opts).unwrap();
    s.send(client, b"lost", LOCAL, None).unwrap();
    s.pop_packet().unwrap();
    s.advance(40, 10);
    assert!(s.pop_packet().is_some());
    assert_eq!(s.next_deadline(), Some(150));
    s.advance(149, 10);
    assert!(s.readiness(client).unwrap().connected);
    s.advance(150, 10);
    assert_eq!(s.take_error(client).unwrap(), Some(Error::TimedOut));
}

#[cfg(all(feature = "ipv6", feature = "icmp", feature = "udp"))]
#[test]
fn packet_too_big_updates_only_the_quoted_path_and_expires() {
    use ax_net_buffer::Checksum;
    use etherparse::{IpNumber, Ipv4Header};
    let mut s = Stack::new(Config::default());
    let client = s.open(Kind::Udp, false).unwrap();
    let remote = "192.0.2.10:7000".parse::<SocketAddr>().unwrap();
    let src = Ipv4Addr::new(192, 0, 2, 9);
    let mut opts = *s.options(client).unwrap();
    opts.recv_errors = true;
    opts.pmtudisc = 2;
    s.set_options(client, opts).unwrap();
    s.connect(client, src.into(), remote).unwrap();
    s.send(client, &[7; 1400], src.into(), None).unwrap();
    let packet = s.pop_packet().unwrap();
    let mut icmp = vec![3, 4, 0, 0, 0, 0, 5, 0];
    icmp.extend_from_slice(&packet[..32]);
    let mut sum = Checksum::default();
    sum.update(&icmp);
    icmp[2..4].copy_from_slice(&sum.finish().to_be_bytes());
    let mut ip = Ipv4Header::new(
        icmp.len() as u16,
        64,
        IpNumber::ICMP,
        [192, 0, 2, 1],
        src.octets(),
    )
    .unwrap();
    ip.header_checksum = ip.calc_header_checksum();
    let mut message = ip.to_bytes().to_vec();
    message.extend_from_slice(&icmp);
    s.ingress(&message).unwrap();
    assert_eq!(s.path_mtu(src.into(), remote.ip()), 1280);
    assert_eq!(s.path_mtu(src.into(), LOCAL), 1500);
    let error = s.pop_error(client).unwrap();
    assert_eq!(
        (error.origin, error.kind, error.code, error.info),
        (2, 3, 4, 1280)
    );
    assert_eq!(error.payload, [7; 4]);
    assert_eq!(
        s.send(client, &[7; 1400], src.into(), None),
        Err(Error::MessageTooLong)
    );
    assert_eq!(s.pop_error(client).unwrap().origin, 1);
    s.advance(600_000, 1);
    assert_eq!(s.path_mtu(src.into(), remote.ip()), 1500);
}

#[cfg(all(feature = "udp", feature = "multicast", feature = "metrics"))]
#[test]
fn multicast_accounting_follows_the_datagram_across_port_shards() {
    use ax_net::UdpFanout;
    let group: IpAddr = "239.2.3.4".parse().unwrap();
    let destination = SocketAddr::new(group, 9000);
    let mut source = Stack::new(Config::default());
    let tx = source.open(Kind::Udp, false).unwrap();
    source.send(tx, b"test", LOCAL, Some(destination)).unwrap();
    let mut packet = source.pop_packet().unwrap();
    let mut a = Stack::new(Config::default());
    let mut b = Stack::new(Config::default());
    let socket = b.open(Kind::Udp, false).unwrap();
    b.bind(socket, destination).unwrap();
    let deliver = |a: &mut Stack, b: &mut Stack, p: &[u8], expected| {
        let fanout = UdpFanout::new(2);
        assert_eq!(a.ingress_fanout(1, p, &fanout), expected);
        assert_eq!(b.ingress_fanout(1, p, &fanout), expected);
    };
    deliver(&mut a, &mut b, &packet, Ok(()));
    b.join(socket, 1, LOCAL, group).unwrap();
    let mut opts = *b.options(socket).unwrap();
    opts.recv_buf = 4;
    b.set_options(socket, opts).unwrap();
    deliver(&mut b, &mut a, &packet, Ok(()));
    deliver(&mut a, &mut b, &packet, Ok(()));
    assert_eq!(b.peek(socket, &mut []).unwrap().total, 4);
    b.consume(socket, 4).unwrap();
    packet[28] ^= 1;
    deliver(&mut a, &mut b, &packet, Err(Error::Invalid));
    let mut stats = a.snmp_stats();
    stats += b.snmp_stats();
    assert_eq!((stats.ip_in_receives, stats.ip_in_delivers), (4, 4));
    assert_eq!((stats.udp_in_datagrams, stats.udp_ignored_multi), (1, 1));
    assert_eq!(
        (
            stats.udp_in_errors,
            stats.udp_in_csum_errors,
            stats.udp_rcvbuf_errors,
            stats.udp_mem_errors
        ),
        (2, 1, 1, 0)
    );
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_output_waits_for_capacity_only_when_the_segment_fits() {
    let dst = SocketAddr::new(LOCAL, 8080);
    let mut s = Stack::new(Config {
        output_bytes: 39,
        ..Config::default()
    });
    let client = s.open(Kind::Tcp, false).unwrap();
    assert_eq!(s.connect(client, LOCAL, dst), Err(Error::NoBuffer));
    assert_eq!(s.next_deadline(), None);

    // The handshake fits, but a shared data packet cannot fit even alone.
    let mut s = Stack::new(Config {
        output_bytes: 80,
        ..Config::default()
    });
    let server = s.open(Kind::Tcp, false).unwrap();
    s.bind(server, dst).unwrap();
    s.listen(server, 1).unwrap();
    let client = s.open(Kind::Tcp, false).unwrap();
    s.connect(client, LOCAL, dst).unwrap();
    loopback(&mut s);
    let ax_operation::Submission::Pending(token) = s
        .submit(ax_net::Request::Receive {
            id: client,
            buffer: vec![0],
            peek: false,
        })
        .unwrap()
    else {
        panic!("read should wait")
    };
    let bytes: std::sync::Arc<[u8]> = vec![1; 64].into();
    let mut packet = ax_net_buffer::Packet::default();
    packet.append(bytes.clone(), 0..64).unwrap();
    assert_eq!(
        s.send_packet(client, &packet, LOCAL, None),
        Err(Error::NoBuffer)
    );
    drop(packet);
    assert_eq!(std::sync::Arc::strong_count(&bytes), 1);
    s.advance(0, 8);
    assert!(matches!(
        s.take_completion(token),
        Some(Err((_, Error::NoBuffer)))
    ));
    assert_eq!(s.next_deadline(), None);

    let mut s = Stack::new(Config {
        queue: 1,
        ..Config::default()
    });
    let first = s.open(Kind::Tcp, false).unwrap();
    let second = s.open(Kind::Tcp, false).unwrap();
    s.connect(first, LOCAL, dst).unwrap();
    s.connect(second, LOCAL, dst).unwrap();
    assert_eq!(s.next_deadline(), Some(1000));
    assert_eq!(s.tcp_info(second).unwrap().unacked, 0);
    let syn = s.pop_packet().unwrap();
    assert_eq!(s.next_deadline(), Some(0));
    s.advance(0, 1);
    // Leave the resumed SYN in the queue while the first RTO fires.
    s.advance(1000, 1);
    assert_eq!(s.tcp_info(first).unwrap().retransmits, 0);
    let resumed = s.pop_packet().unwrap();
    s.advance(1000, 1);
    assert_eq!(s.tcp_info(first).unwrap().retransmits, 1);
    assert_eq!(s.tcp_info(first).unwrap().rto_ms, 2000);
    assert_ne!(&syn[20..22], &resumed[20..22]);
    assert_eq!(s.tcp_info(second).unwrap().unacked, 1);
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_ack_clock_pairs_stream_segments_and_cancels_on_reply() {
    let mut s = Stack::new(Config::default());
    let server = s.open(Kind::Tcp, false).unwrap();
    let addr = s.bind(server, SocketAddr::new(LOCAL, 8080)).unwrap();
    s.listen(server, 1).unwrap();
    let client = s.open(Kind::Tcp, false).unwrap();
    s.connect(client, LOCAL, addr).unwrap();
    // Give the receiver an RTT sample above the delayed ACK minimum.
    let syn = s.pop_packet().unwrap();
    s.ingress(&syn).unwrap();
    s.advance(100, 0);
    loopback(&mut s);
    let child = s.accept(server).unwrap();
    let full = vec![1; s.tcp_info(client).unwrap().mss];
    // A large receive window reaches the Linux cap of 16 quick ACKs.
    for _ in 0..16 {
        s.send(client, &full, LOCAL, None).unwrap();
        loopback(&mut s);
        assert_eq!(s.tcp_info(client).unwrap().unacked, 0);
    }
    // Reading ahead lets the receiver advance its advertised window.
    s.consume(child, full.len() * 16).unwrap();
    for expected in [1, 0, 1] {
        s.send(client, &full, LOCAL, None).unwrap();
        loopback(&mut s);
        assert_eq!(s.tcp_info(client).unwrap().unacked, expected);
    }
    assert_eq!(s.next_deadline(), Some(140));
    s.advance(139, 8);
    assert!(s.pop_packet().is_none());
    s.advance(140, 8);
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 0);

    s.send(client, &full, LOCAL, None).unwrap();
    loopback(&mut s);
    // Timer expiry doubled the ATO. The measured 100 ms RTT permits it.
    assert_eq!(s.next_deadline(), Some(220));
    s.consume(child, full.len() * 4).unwrap();
    loopback(&mut s);
    assert_eq!(s.next_deadline(), None);

    // A short tail is acknowledged on drain, not on arrival.
    s.send(client, &full[..1000], LOCAL, None).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 1);
    s.consume(child, 999).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 1);
    s.consume(child, 1).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 0);

    // A reply carries the pending ACK and enters ping-pong mode.
    s.send(client, &full[..1000], LOCAL, None).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 1);
    s.send(child, b"reply", LOCAL, None).unwrap();
    loopback(&mut s);
    assert_eq!(s.next_deadline(), None);
    s.consume(child, 1000).unwrap();

    // One short request can wait for a reply. Two tails force an ACK
    // on drain even in ping-pong mode.
    let mut opts = *s.options(client).unwrap();
    opts.nodelay = true;
    s.set_options(client, opts).unwrap();
    for outstanding in 1..=2 {
        s.send(client, b"x", LOCAL, None).unwrap();
        loopback(&mut s);
        assert_eq!(s.tcp_info(client).unwrap().unacked, outstanding);
        s.consume(child, 1).unwrap();
        loopback(&mut s);
        assert_eq!(s.tcp_info(client).unwrap().unacked, 2 - outstanding);
    }
    assert_eq!(s.next_deadline(), None);

    // An even QUICKACK request restores ping-pong only if an ACK was
    // scheduled. An unread tail cannot be acknowledged as a drained queue.
    assert!(!s.tcp_quickack(child).unwrap());
    s.set_tcp_quickack(child, 2).unwrap();
    assert!(s.tcp_quickack(child).unwrap());
    assert!(s.pop_packet().is_none());
    s.set_tcp_quickack(child, 0).unwrap();
    s.send(client, b"xy", LOCAL, None).unwrap();
    loopback(&mut s);
    s.consume(child, 1).unwrap();
    s.set_tcp_quickack(child, 2).unwrap();
    assert!(!s.tcp_quickack(child).unwrap());
    assert!(s.pop_packet().is_none());
    s.consume(child, 1).unwrap();
    assert!(s.pop_packet().is_none());
    s.set_tcp_quickack(child, 1).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 0);
    assert!(s.tcp_quickack(child).unwrap());

    // Advertise a small window on the one-shot ACK. Draining a full
    // window must still unblock the sender while ping-pong is enabled.
    let mut opts = *s.options(child).unwrap();
    opts.recv_buf = 512;
    s.set_options(child, opts).unwrap();
    s.set_tcp_quickack(child, 0).unwrap();
    s.send(client, b"x", LOCAL, None).unwrap();
    loopback(&mut s);
    s.consume(child, 1).unwrap();
    assert!(s.pop_packet().is_none());
    s.set_tcp_quickack(child, 2).unwrap();
    loopback(&mut s);
    assert!(!s.tcp_quickack(child).unwrap());
    assert_eq!(s.tcp_info(client).unwrap().unacked, 0);
    s.send(client, &full[..512], LOCAL, None).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 1);
    s.consume(child, 512).unwrap();
    loopback(&mut s);
    assert_eq!(s.tcp_info(client).unwrap().unacked, 0);
    assert_eq!(s.next_deadline(), None);
}

#[cfg(all(feature = "ipv6", feature = "icmp", feature = "raw"))]
#[test]
fn unknown_protocol_reports_the_offending_field_unless_consumed_by_raw() {
    use etherparse::{IpNumber, Ipv4Header, Ipv6Header};

    let mut v4 = Ipv4Header::new(3, 64, IpNumber(253), [192, 0, 2, 1], [192, 0, 2, 2]).unwrap();
    v4.header_checksum = v4.calc_header_checksum();
    let mut v6 = Ipv6Header {
        source: "2001:db8::1"
            .parse::<std::net::Ipv6Addr>()
            .unwrap()
            .octets(),
        destination: "2001:db8::2"
            .parse::<std::net::Ipv6Addr>()
            .unwrap()
            .octets(),
        next_header: IpNumber(253),
        hop_limit: 64,
        payload_length: 3,
        ..Default::default()
    };
    let plain = v6.to_bytes().to_vec();
    v6.next_header = IpNumber(60);
    v6.payload_length += 8;
    let mut extended = v6.to_bytes().to_vec();
    extended.extend([253, 0, 0, 0, 0, 0, 0, 0]);

    for (mut packet, header, code, pointer) in [
        (v4.to_bytes().to_vec(), 20, [3, 2], 0u32),
        (plain, 40, [4, 1], 6),
        (extended, 40, [4, 1], 40),
    ] {
        packet.extend(b"abc");
        let mut stack = Stack::new(Config::default());
        assert_eq!(stack.ingress(&packet), Err(Error::Unsupported));
        let reply = stack.pop_packet().unwrap();
        assert_eq!(&reply[header..header + 2], &code);
        assert_eq!(&reply[header + 4..header + 8], &pointer.to_be_bytes());
        assert_eq!(&reply[header + 8..], packet);

        let raw = stack.open(Kind::Raw(253), header == 40).unwrap();
        stack.ingress(&packet).unwrap();
        let mut buf = [0; 64];
        let len = stack.peek(raw, &mut buf).unwrap().len;
        assert_eq!(&buf[..len], if header == 40 { b"abc" } else { &packet[..] });
        assert!(stack.pop_packet().is_none());
    }

    let mut stack = Stack::new(Config::default());
    v6.next_header = IpNumber(59);
    v6.payload_length = 0;
    stack.ingress(&v6.to_bytes()).unwrap();
    assert!(stack.pop_packet().is_none());
    v6.next_header = IpNumber(255);
    assert_eq!(stack.ingress(&v6.to_bytes()), Err(Error::Unsupported));
    let reply = stack.pop_packet().unwrap();
    assert_eq!(&reply[40..42], &[4, 1]);
    assert_eq!(&reply[44..48], &6u32.to_be_bytes());
    v6.destination[0] = 0xff;
    v6.next_header = IpNumber(253);
    assert_eq!(stack.ingress(&v6.to_bytes()), Err(Error::Unsupported));
    assert!(stack.pop_packet().is_none());
}
