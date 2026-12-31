use std::{
    io::{Read, Write},
    net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

#[cfg(target_arch = "x86_64")]
const HOST_FIXTURE: &str = "10.0.2.2:18180";
#[cfg(target_arch = "aarch64")]
const HOST_FIXTURE: &str = "10.0.2.2:18181";
#[cfg(target_arch = "riscv64")]
const HOST_FIXTURE: &str = "10.0.2.2:18182";
#[cfg(target_arch = "loongarch64")]
const HOST_FIXTURE: &str = "10.0.2.2:18183";
const HOST_HTTP_BODY: &str = "ArceOS rust test suite host fixture\n";
const HTTP_REQUEST: &str = "GET / HTTP/1.1\r\nHost: axbuild.local\r\nAccept: */*\r\n\r\n";

pub fn run() -> crate::TestResult {
    // Finish the controlled receive before TCP teardown can supply unrelated work.
    test_udp_round_trip()?;
    test_udp_broadcast_permission();
    test_ipv6_tcp();
    test_ipv6_udp();
    test_host_http_client();
    check_queue_placement();
    Ok(())
}

fn test_udp_broadcast_permission() {
    use ax_std::{StdError, io::Error, net::UdpSocket};

    let socket = UdpSocket::bind("0.0.0.0:0").expect("bind broadcast test socket");
    let send = || socket.send_to(b"probe", "255.255.255.255:9999");
    let expect_denied = || {
        let StdError::Api(error) = send().expect_err("broadcast must be disabled") else {
            panic!("expected a socket permission error");
        };
        assert_eq!(Error::from(error), Error::PermissionDenied);
    };
    expect_denied();
    socket.set_broadcast(true).expect("enable broadcast");
    assert_eq!(send().expect("send enabled broadcast"), 5);
    socket.set_broadcast(false).expect("disable broadcast");
    expect_denied();
}

fn check_queue_placement() {
    let queues = ax_net_runtime::net_queue_snapshots();
    for queue in &queues {
        let owner = queue.identity.owner_cpu;
        let stats = queue.stats;
        // Each field is sampled independently. Idle groups need not have
        // seen traffic, but every observed CPU must match its fixed owner.
        if let Some(cpu) = stats.last_irq_cpu {
            assert_eq!(cpu, owner, "IRQ delivered off owner: {queue:?}");
        }
        if let Some(cpu) = stats.last_poll_cpu {
            assert_eq!(cpu, owner, "poll ran off owner: {queue:?}");
        }
        assert_eq!(stats.irq_to_poll_remote_wake, 0, "remote IRQ: {queue:?}");
    }
}

fn test_host_http_client() {
    let mut stream = TcpStream::connect(HOST_FIXTURE).expect("failed to connect host HTTP fixture");
    stream
        .write_all(HTTP_REQUEST.as_bytes())
        .expect("failed to send host HTTP request");

    let mut buf = [0; 512];
    let mut len = 0;
    while len < buf.len() {
        let read_len = stream
            .read(&mut buf[len..])
            .expect("failed to read host HTTP response");
        if read_len == 0 {
            break;
        }
        len += read_len;
    }
    assert_ne!(len, 0, "host HTTP response was empty");
    let response = core::str::from_utf8(&buf[..len]).expect("host HTTP response was not utf8");
    assert!(
        response.contains("HTTP/1.1 200 OK"),
        "host HTTP response did not contain status line: {response:?}"
    );
    assert!(
        response.contains(HOST_HTTP_BODY),
        "host HTTP response body mismatch: {response:?}"
    );
    println!("net_http: host HTTP client OK");
}

fn test_udp_round_trip() -> crate::TestResult {
    let peer: SocketAddr = HOST_FIXTURE
        .parse()
        .expect("invalid host UDP fixture address");
    for bind in ["0.0.0.0:0", "0.0.0.0:5555"] {
        let socket = UdpSocket::bind(bind).expect("failed to bind UDP socket");
        let local = socket
            .local_addr()
            .expect("failed to read bound UDP address");
        assert_ne!(local.port(), 0, "UDP bind did not allocate a port");
        if bind == "0.0.0.0:5555" {
            assert_eq!(
                local.port(),
                5555,
                "UDP fixed-port bind changed the requested port"
            );
        }
        socket
            .set_nonblocking(true)
            .expect("failed to make UDP socket nonblocking");
        for payload in [
            b"ArceOS UDP request\0\xff".as_slice(),
            b"second datagram".as_slice(),
        ] {
            println!(
                "NET_UDP_BEGIN local={local} peer={peer} bytes={}",
                payload.len()
            );
            assert!(udp_ready(&socket, libc::POLLOUT));
            assert_eq!(
                socket
                    .send_to(payload, peer)
                    .expect("failed to send UDP datagram"),
                payload.len(),
                "UDP send returned the wrong length"
            );
            assert!(udp_ready(&socket, libc::POLLIN));
            let mut received = [0; 64];
            let (len, source) = socket
                .recv_from(&mut received)
                .expect("UDP echo timed out or receive failed");
            assert_eq!(source, peer, "UDP datagram came from an unexpected peer");
            assert_eq!(&received[..len], payload, "UDP echo payload mismatch");
        }
        println!("NET_UDP_ROUND_TRIP_OK local={local} datagrams=2");
        if bind == "0.0.0.0:5555" {
            check_irq_receive(&socket, peer)?;
        }
    }
    Ok(())
}

fn check_irq_receive(socket: &UdpSocket, peer: SocketAddr) -> crate::TestResult {
    // Echo a registration on this NAT mapping. The host sends the distinct
    // probe only after seeing the complete, numbered serial marker.
    let nonce = ax_time::monotonic_time_nanos();
    let registration = nonce.to_be_bytes();
    let mut received = [0; 64];
    assert!(udp_ready(socket, libc::POLLOUT));
    assert_eq!(
        socket.send_to(&registration, peer).unwrap(),
        registration.len()
    );
    assert!(udp_ready(socket, libc::POLLIN));
    let (len, source) = socket.recv_from(&mut received).unwrap();
    assert_eq!(source, peer);
    assert_eq!(&received[..len], registration);

    check_queue_placement();
    let queues = ax_net_runtime::net_queue_snapshots();
    let [queue] = queues.as_slice() else {
        println!("net_http: expected one published group, got {queues:?}");
        return Err("ambiguous network IRQ group");
    };
    let probe = ax_net_runtime::QueueIrqProbe::request(*queue, nonce)
        .ok_or("cannot observe network IRQ group")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let before = loop {
        if let Some(stats) = probe.arm() {
            break stats;
        }
        if Instant::now() >= deadline {
            println!(
                "net_http: rearm timeout nonce={nonce:x} queue={queue:?} status={:?}",
                probe.status()
            );
            return Err("network IRQ rearm timed out");
        }
        thread::sleep(Duration::from_millis(1));
    };
    println!("NET_IRQ_READY {nonce:016x}");
    let deadline = Instant::now() + Duration::from_secs(3);
    let readable = udp_ready(socket, libc::POLLIN);
    // The protocol CPU can consume the ring entry just before the owner
    // records its successful push. Wait for that publication within budget.
    while readable && probe.result().is_none() && Instant::now() < deadline {
        thread::yield_now();
    }
    let (stage, after) = probe.status();
    let owner = Some(queue.identity.owner_cpu);
    println!(
        "net_http: nonce={nonce:x} group={:?} interface={:?} stage={stage} irq={}->{} cpu={:?} \
         poll={}->{} cpu={:?} deferred={}->{} spurious={}->{} remote={}",
        queue.identity,
        queue.interface,
        before.irq,
        after.irq,
        after.last_irq_cpu,
        before.poll_batches,
        after.poll_batches,
        after.last_poll_cpu,
        before.probe_deferred,
        after.probe_deferred,
        before.spurious,
        after.spurious,
        after.irq_to_poll_remote_wake
    );
    if !readable {
        return Err("network IRQ datagram missing");
    }
    let (len, source) = socket
        .recv_from(&mut received)
        .map_err(|_| "network IRQ receive failed")?;
    if source != peer
        || received[..len].strip_prefix(b"ArceOS IRQ datagram ") != Some(registration.as_slice())
    {
        return Err("wrong network IRQ datagram");
    }
    if probe.result() != Some(true)
        || after.irq <= before.irq
        || after.poll_batches <= before.poll_batches
        || after.last_irq_cpu != owner
        || after.last_poll_cpu != owner
        || after.irq_to_poll_remote_wake != 0
    {
        return Err("network IRQ did not drive this receive on its owner");
    }
    Ok(())
}

fn udp_ready(socket: &UdpSocket, events: libc::c_short) -> bool {
    let mut descriptor = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: descriptor is one initialized, exclusively borrowed pollfd. The
    // socket stays alive for this synchronous call, and poll retains no pointer.
    let ready = unsafe { libc::poll(&mut descriptor, 1, 3000) };
    if ready == 0 {
        return false;
    }
    assert_eq!(
        ready, 1,
        "UDP readiness timed out or poll failed: events={events}"
    );
    assert_eq!(
        descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL),
        0,
        "UDP socket reported an error: revents={}",
        descriptor.revents
    );
    descriptor.revents & events != 0
}

fn check_loopback(addr: SocketAddr) {
    assert_eq!(addr.ip(), Ipv6Addr::LOCALHOST);
    assert_ne!(addr.port(), 0);
}

fn test_ipv6_tcp() {
    let listener = TcpListener::bind("[::1]:0").expect("bind IPv6 TCP listener");
    let local = listener.local_addr().unwrap();
    check_loopback(local);

    // Request only the family. The kernel must return the full address length
    // while leaving the rest of the caller's buffer untouched.
    let mut addr = [0xa5_u8; size_of::<libc::sockaddr_in6>()];
    let family = (libc::AF_INET6 as libc::sa_family_t).to_ne_bytes();
    let mut len = family.len() as libc::socklen_t;
    // SAFETY: addr has space for the entire address and len is writable.
    let result =
        unsafe { libc::getsockname(listener.as_raw_fd(), addr.as_mut_ptr().cast(), &mut len) };
    assert_eq!(result, 0);
    assert_eq!(len as usize, addr.len());
    assert_eq!(addr[..family.len()], family);
    assert!(addr[family.len()..].iter().all(|&byte| byte == 0xa5));

    let mut client =
        TcpStream::connect_timeout(&local, Duration::from_secs(3)).expect("connect IPv6 TCP");
    let (mut server, peer) = listener.accept().expect("accept IPv6 TCP");
    check_loopback(peer);
    assert_eq!(client.local_addr().unwrap(), peer);
    assert_eq!(client.peer_addr().unwrap(), local);
    assert_eq!(server.local_addr().unwrap(), local);
    assert_eq!(server.peer_addr().unwrap(), peer);
    client.write_all(b"tcp6").unwrap();
    let mut bytes = [0; 4];
    server.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"tcp6");
    client.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(server.read(&mut bytes).unwrap(), 0);
    server.write_all(b"read").unwrap();
    client.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"read");

    // The native Rust client chooses its family before connect, without libc.
    let mut native = ax_std::net::TcpStream::connect(local).expect("connect ax-std IPv6 TCP");
    let (mut second, peer) = listener.accept().unwrap();
    assert_eq!(native.local_addr().unwrap(), peer);
    assert_eq!(native.peer_addr().unwrap(), local);
    second.write_all(b"addr").unwrap();
    ax_std::io::Read::read_exact(&mut native, &mut bytes).unwrap();
    assert_eq!(&bytes, b"addr");
}

fn test_ipv6_udp() {
    let server = UdpSocket::bind("[::1]:0").expect("bind IPv6 UDP");
    let local = server.local_addr().unwrap();
    check_loopback(local);
    let client =
        ax_std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).expect("bind ax-std IPv6 UDP");
    let peer = client.local_addr().unwrap();
    check_loopback(peer);
    assert_ne!(local, peer);

    let payload = b"udp6";
    assert_eq!(client.send_to(payload, local).unwrap(), payload.len());
    assert!(
        udp_ready(&server, libc::POLLIN),
        "IPv6 UDP receive timed out"
    );
    let mut bytes = [0; 16];
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.peek_from(&mut bytes).unwrap(), (payload.len(), peer));
    assert_eq!(&bytes[..payload.len()], payload);
    bytes.fill(0);
    let (len, source) = server.recv_from(&mut bytes).unwrap();
    assert_eq!(source, peer);
    assert_eq!(&bytes[..len], payload);
    assert_eq!(server.send_to(b"reply", source).unwrap(), 5);
    let (len, source) = client.recv_from(&mut bytes).unwrap();
    assert_eq!(source, local);
    assert_eq!(&bytes[..len], b"reply");
}
