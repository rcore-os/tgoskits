//! Persistent TCP heartbeat test for AxVisor's internal VirtIO-net switch.
//!
//! Every guest configures `eth0` from its MAC or compile-time identity, then runs
//! both roles at the same time: the server in its own thread, the client in the
//! main thread. Both stay alive forever:
//!
//! * the server accepts sessions in a loop and answers every heartbeat;
//! * the client keeps one logical session alive towards the peer address derived
//!   from its own address (last octet plus one), sends one heartbeat every four
//!   seconds and waits for the matching acknowledgement.
//!
//! Every transport error, EOF or mismatched acknowledgement tears the session
//! down; the client then reconnects on its own and the server goes back to
//! `accept`. Transient failures are reported as warnings, so
//! `VMx_VIRTIO_NET_FAIL` stays reserved for setup errors that cannot be
//! recovered from.
//!
//! With `AXVIRTIO_BENCH` set, the same binary instead runs one server and one
//! client benchmark round set. `AXVIRTIO_ROLE=auto` selects the role from the
//! guest MAC last byte, while explicit `server` and `client` values allow
//! independent guest images.
//!
//! With the `iperf3-compat` package feature enabled and `AXVIRTIO_IPERF3=1`
//! set at build time, the binary runs the bounded iperf3-compatible TCP
//! benchmark. Omitting this environment selector preserves the heartbeat and
//! fixed-payload modes.

#[cfg(not(feature = "arceos"))]
use core::time::Duration;
#[cfg(feature = "arceos")]
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "arceos")]
use ax_std as _;
#[cfg(feature = "iperf3-compat")]
mod iperf3;

const VM_TAG: &str = match option_env!("AXVIRTIO_VM_TAG") {
    Some(value) => value,
    None => "VM",
};
const LOCAL_IP: &str = match option_env!("AXVIRTIO_LOCAL_IP") {
    Some(value) => value,
    None => "10.0.2.15",
};
#[cfg(feature = "arceos")]
const PEER_IP: &str = match option_env!("AXVIRTIO_PEER_IP") {
    Some(value) => value,
    None => "10.0.2.16",
};
#[cfg(feature = "arceos")]
const ROLE: &str = match option_env!("AXVIRTIO_ROLE") {
    Some(value) => value,
    None => "server",
};
#[cfg(feature = "arceos")]
struct PeerIdentity {
    tag: String,
    local_ip: String,
}

#[cfg(feature = "arceos")]
impl PeerIdentity {
    fn for_mac(mac: Option<[u8; 6]>) -> std::io::Result<Self> {
        if option_env!("AXVIRTIO_IDENTITY_FROM_MAC") != Some("1") {
            return Ok(Self {
                tag: VM_TAG.into(),
                local_ip: LOCAL_IP.into(),
            });
        }
        let mac = mac.ok_or_else(|| std::io::Error::other("eth0 has no MAC address"))?;
        if mac[..5] != [0x52, 0x54, 0x00, 0x20, 0x01] || !(1..=240).contains(&mac[5]) {
            return Err(std::io::Error::other(
                "expected peer MAC 52:54:00:20:01:01..f0",
            ));
        }
        Ok(Self {
            tag: format!("VM{}", mac[5]),
            local_ip: format!("10.0.2.{}", 14 + mac[5]),
        })
    }
}

/// Heartbeat period in milliseconds (compile-time override).
const HEARTBEAT_PERIOD_MS: &str = match option_env!("AXVIRTIO_HEARTBEAT_PERIOD_MS") {
    Some(value) => value,
    None => "4000",
};
/// Successful heartbeats after which the pass marker is first printed.
const PASS_AFTER_HEARTBEATS: &str = match option_env!("AXVIRTIO_HEARTBEAT_PASS_AFTER") {
    Some(value) => value,
    None => "3",
};

/// The peer of a guest is its own IPv4 address with the last octet offset by
/// this: `10.0.2.15` talks to `10.0.2.16`, `10.0.2.16` to `10.0.2.17`, and so
/// on, so a chain of guests forms a chain of sessions.
const PEER_OCTET_OFFSET: u8 = 1;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 4000;
const DEFAULT_CONNECT_START_DELAY_MS: u64 = 10000;
/// Budget for one connect attempt (compile-time override). A blocking connect to
/// an address nobody answers blocks for minutes on ARP backoff, so every attempt
/// gets its own deadline and an unreachable peer turns into a visible retry.
const CONNECT_TIMEOUT_MS: &str = match option_env!("AXVIRTIO_CONNECT_TIMEOUT_MS") {
    Some(value) => value,
    None => "4000",
};
/// Grace period before the client's first connect attempt (compile-time
/// override). `run.sh` is the source of the per-guest value and of how the two
/// QEMU scenarios start guests: the default scenario selects all guests before
/// the shell is available, while `--vcpus` selects guests in tail-first order
/// through the host cmdline. The delay lets the guest finish its own network
/// setup before it dials the next hop.
/// Failed ARP retries are paced by `connect_retry_backoff`.
const CONNECT_START_DELAY_MS: &str = match option_env!("AXVIRTIO_CONNECT_START_DELAY_MS") {
    Some(value) => value,
    None => "10000",
};
const DEFAULT_HEARTBEAT_PERIOD_MS: u64 = 4000;
const DEFAULT_PASS_AFTER_HEARTBEATS: u64 = 3;
/// Base delay for a connect retry and for the next session after a drop, so
/// retries stay calm. Failed connect attempts grow exponentially from here.
const RETRY_DELAY_MS: u64 = 1000;
/// Upper bound of the exponential connect-backoff growth (milliseconds).
const CONNECT_RETRY_MAX_DELAY_MS: u64 = 8000;
/// Log every connect retry up to this count, then only every tenth attempt.
const CONNECT_RETRY_LOG_BURST: u64 = 5;
const TEST_PORT: u16 = 5001;
const IPV4_PREFIX_LEN: u8 = 24;
const MAX_LINE_LEN: usize = 256;
const STATUS_EVERY_HEARTBEATS: u64 = 10;

#[cfg(feature = "arceos")]
const BENCH_MODE: bool = option_env!("AXVIRTIO_BENCH").is_some();
#[cfg(feature = "iperf3-compat")]
const IPERF3_ENV: Option<&str> = option_env!("AXVIRTIO_IPERF3");
#[cfg(feature = "arceos")]
const BENCH_PORT: u16 = 5002;
#[cfg(feature = "arceos")]
const BENCH_ROUNDS: usize = 5;
#[cfg(feature = "arceos")]
const BENCH_PAYLOAD_BITS: usize = 512_000_000;
#[cfg(feature = "arceos")]
const BENCH_PAYLOAD_LEN: usize = BENCH_PAYLOAD_BITS / 8;
#[cfg(feature = "arceos")]
const BENCH_ACK_LEN: usize = 17;
#[cfg(feature = "arceos")]
const BENCH_HEADER_LEN: usize = 24;
#[cfg(feature = "arceos")]
const BENCH_CONSOLE_ATTACH_DELAY: Duration = Duration::from_millis(800);
#[cfg(feature = "arceos")]
const BENCH_START_DELAY: Duration = Duration::from_millis(300);
#[cfg(feature = "arceos")]
const BENCH_CONSOLE_SWITCH_DELAY: Duration = Duration::from_millis(3_000);
#[cfg(feature = "arceos")]
const BENCH_SERVER_IP: &str = "10.0.2.15";
#[cfg(feature = "arceos")]
const BENCH_CLIENT_IP: &str = "10.0.2.16";

#[cfg(feature = "arceos")]
fn main() {
    #[cfg(feature = "iperf3-compat")]
    if IPERF3_ENV == Some("1") {
        if let Err(error) = run_iperf3_benchmark() {
            println!(
                "AXVISOR_IPERF3_RESULT=FAIL direction=setup status=1 pair=arceos-arceos \
                 error={error}"
            );
        }
        thread::sleep(Duration::from_millis(200));
        return;
    }

    if BENCH_MODE {
        if let Err(error) = run_benchmark() {
            println!("AXVISOR_VIRTIO_NET_BENCH_FAIL {error}");
        }
        thread::sleep(Duration::from_millis(200));
        return;
    }

    if let Err(error) = run() {
        println!("{VM_TAG}_VIRTIO_NET_FAIL {error}");
    }
}

#[cfg(feature = "iperf3-compat")]
fn run_iperf3_benchmark() -> std::io::Result<()> {
    let interface = ax_net::interface_by_name("eth0")
        .ok_or_else(|| std::io::Error::other("eth0 was not discovered"))?;
    let mac_last_byte = interface
        .mac
        .map(|mac| mac.0[5])
        .ok_or_else(|| std::io::Error::other("eth0 has no MAC address"))?;
    let (role, local_ip) = match mac_last_byte {
        1 => ("server", Ipv4Addr::new(10, 0, 2, 15)),
        2 => ("client", Ipv4Addr::new(10, 0, 2, 16)),
        _ => {
            return Err(std::io::Error::other(
                "iperf3 benchmark role requires MAC last byte 1 or 2",
            ));
        }
    };
    if let Some(current) = ax_net::ipv4_config("eth0") {
        ax_net::remove_interface_ipv4(
            interface.id,
            Ipv4Addr::from(current.address.address().octets()),
            current.address.prefix_len(),
        )
        .map_err(|error| std::io::Error::other(format!("clear eth0 address: {error}")))?;
    }
    ax_net::set_interface_ipv4(interface.id, local_ip, IPV4_PREFIX_LEN)
        .map_err(|error| std::io::Error::other(format!("configure eth0: {error}")))?;

    if role == "server" {
        let listener = iperf3::create_server_listener()?;
        println!("AXVISOR_VIRTIO_NET_BENCH_READY role=server ip={local_ip}");
        iperf3::run_server(listener)
    } else {
        println!("AXVISOR_VIRTIO_NET_BENCH_READY role=client ip={local_ip}");
        iperf3::run_client(Ipv4Addr::new(10, 0, 2, 15))
    }
}

#[cfg(not(feature = "arceos"))]
fn main() {}

#[cfg(feature = "arceos")]
fn run() -> std::io::Result<()> {
    let interface = ax_net::interface_by_name("eth0")
        .ok_or_else(|| std::io::Error::other("eth0 was not discovered"))?;
    let identity = Arc::new(PeerIdentity::for_mac(interface.mac.map(|mac| mac.0))?);
    let vm_tag = &identity.tag;
    let local_ip_str = &identity.local_ip;
    let local_ip: Ipv4Addr = local_ip_str
        .parse()
        .map_err(|_| std::io::Error::other("invalid local IPv4 address"))?;
    let peer_ip = peer_ip_of(local_ip)?;
    // A physical uplink can finish DHCP before the app starts. Replace that
    // lease with the test address instead of treating it as a duplicate.
    if let Some(current) = ax_net::ipv4_config("eth0") {
        ax_net::remove_interface_ipv4(
            interface.id,
            Ipv4Addr::from(current.address.address().octets()),
            current.address.prefix_len(),
        )
        .map_err(|error| std::io::Error::other(format!("clear eth0 address: {error}")))?;
    }
    ax_net::set_interface_ipv4(interface.id, local_ip, IPV4_PREFIX_LEN)
        .map_err(|error| std::io::Error::other(format!("configure eth0: {error}")))?;
    let guest_cpus = thread::available_parallelism()
        .map_err(|error| std::io::Error::other(format!("guest CPU count: {error}")))?;

    println!(
        "{vm_tag}_VIRTIO_NET_READY roles=server+client local={local_ip}/{IPV4_PREFIX_LEN} \
         peer={peer_ip}:{TEST_PORT} period_ms={} cpus={guest_cpus} mac={:?}",
        heartbeat_period().as_millis(),
        interface.mac
    );
    println!("{vm_tag}_VIRTIO_NET_IFACES {}", interface_report());

    // The server owns a thread of its own so that both roles run at the same
    // time; the client keeps the main thread busy for the rest of the guest's
    // life, which also keeps the process alive.
    let server_identity = Arc::clone(&identity);
    thread::Builder::new()
        .name(String::from("virtio-net-server"))
        .spawn(move || {
            let vm_tag = &server_identity.tag;
            if let Err(error) = run_server(&server_identity) {
                // The test runner stops at the FAIL marker; emit the cause
                // first so the diagnostic survives an immediate stop.
                println!("{vm_tag}_VIRTIO_NET_SERVER_ERROR role=server error={error}");
                println!("{vm_tag}_VIRTIO_NET_FAIL role=server error={error}");
            }
        })
        .map_err(|error| std::io::Error::other(format!("spawn server thread: {error}")))?;
    run_client(peer_ip, &identity)
}

/// Derives the peer address from the local address: `10.0.2.15` -> `10.0.2.16`.
#[cfg(feature = "arceos")]
fn peer_ip_of(local_ip: Ipv4Addr) -> std::io::Result<Ipv4Addr> {
    let octets = local_ip.octets();
    let last = octets[3]
        .checked_add(PEER_OCTET_OFFSET)
        .ok_or_else(|| std::io::Error::other("peer IPv4 address octet overflows"))?;
    Ok(Ipv4Addr::new(octets[0], octets[1], octets[2], last))
}

/// Accepts sessions forever and answers every heartbeat with an acknowledgement
/// that repeats the client's sequence number.
#[cfg(feature = "arceos")]
fn run_server(identity: &PeerIdentity) -> std::io::Result<()> {
    let vm_tag = &identity.tag;
    let local_ip_str = &identity.local_ip;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, TEST_PORT))?;
    println!("{vm_tag}_VIRTIO_NET_LISTEN addr=0.0.0.0:{TEST_PORT} local={local_ip_str}");
    let mut sessions = 0u64;
    let mut pass_reported = false;

    loop {
        let (mut stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) => {
                println!("{vm_tag}_VIRTIO_NET_ACCEPT_RETRY error={error}");
                thread::sleep(retry_delay());
                continue;
            }
        };
        sessions += 1;
        println!("{vm_tag}_VIRTIO_NET_ACCEPT session={sessions} peer={peer} local={local_ip_str}");
        let mut heartbeats = 0u64;
        let mut reason = String::from("peer closed the session");

        loop {
            let line = match read_line(&mut stream) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    reason = format!("recv: {error}");
                    break;
                }
            };
            let sequence = field(&line, "seq=").unwrap_or("?");
            heartbeats += 1;
            if let Err(error) =
                stream.write_all(format!("ACK {vm_tag} seq={sequence}\n").as_bytes())
            {
                reason = format!("send ack: {error}");
                break;
            }
            println!(
                "{vm_tag}_VIRTIO_NET_HB_RX session={sessions} count={heartbeats} seq={sequence} \
                 local={local_ip_str} peer={peer} payload=\"{line}\""
            );
            // Report the first pass immediately, then repeat it on the status
            // cadence so a console attached after the pass still sees it.
            if heartbeats >= pass_after_heartbeats()
                && (!pass_reported || heartbeats.is_multiple_of(STATUS_EVERY_HEARTBEATS))
            {
                pass_reported = true;
                println!("{vm_tag}_VIRTIO_NET_PASS role=server heartbeats={heartbeats}");
            }
            if heartbeats.is_multiple_of(STATUS_EVERY_HEARTBEATS) {
                println!(
                    "{vm_tag}_VIRTIO_NET_STATUS role=server session={sessions} \
                     heartbeats={heartbeats} local={local_ip_str} peer={peer} ifaces={}",
                    interface_report()
                );
            }
        }

        let _ = stream.shutdown(Shutdown::Both);
        println!(
            "{vm_tag}_VIRTIO_NET_SESSION_END role=server session={sessions} \
             heartbeats={heartbeats} reason={reason} (waiting for the next session)"
        );
    }
}

#[cfg(feature = "arceos")]
fn run_benchmark() -> std::io::Result<()> {
    let interface = ax_net::interface_by_name("eth0")
        .ok_or_else(|| std::io::Error::other("eth0 was not discovered"))?;
    let mac_last_byte = interface.mac.map(|mac| mac.0[5]);
    let role = match ROLE {
        "server" => "server",
        "client" => "client",
        "auto" => match mac_last_byte {
            Some(1) => "server",
            Some(2) => "client",
            _ => {
                return Err(std::io::Error::other(
                    "auto benchmark role requires MAC last byte 1 or 2",
                ));
            }
        },
        _ => return Err(std::io::Error::other("invalid AXVIRTIO_ROLE")),
    };
    let (local_ip, peer_ip) = if ROLE == "auto" {
        match role {
            "server" => (BENCH_SERVER_IP, BENCH_CLIENT_IP),
            "client" => (BENCH_CLIENT_IP, BENCH_SERVER_IP),
            _ => unreachable!("benchmark role is selected above"),
        }
    } else {
        (LOCAL_IP, PEER_IP)
    };
    let local_ip: Ipv4Addr = local_ip
        .parse()
        .map_err(|_| std::io::Error::other("invalid benchmark local IPv4 address"))?;
    let peer_ip: Ipv4Addr = peer_ip
        .parse()
        .map_err(|_| std::io::Error::other("invalid benchmark peer IPv4 address"))?;
    ax_net::set_interface_ipv4(interface.id, local_ip, 24)
        .map_err(|error| std::io::Error::other(format!("configure eth0: {error}")))?;
    let ready = format!(
        "AXVISOR_VIRTIO_NET_BENCH_READY role={role} ip={local_ip} mac={:?}",
        interface.mac
    );

    match role {
        "server" => {
            let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, BENCH_PORT))?;
            println!("{ready}");
            run_benchmark_server(listener)
        }
        "client" => run_benchmark_client(peer_ip, &ready),
        _ => unreachable!("benchmark role is selected above"),
    }
}

#[cfg(feature = "arceos")]
fn run_benchmark_server(listener: TcpListener) -> std::io::Result<()> {
    let (mut stream, _peer) = listener.accept()?;
    let mut samples = [(0usize, 0u128, 0.0f64); BENCH_ROUNDS];
    for (round, sample) in samples.iter_mut().enumerate() {
        let start = Instant::now();
        let (received, checksum) = receive_benchmark_payload(&mut stream, round)?;
        let elapsed_ns = start.elapsed().as_nanos();
        let throughput_mbps = benchmark_throughput_mbps(received, elapsed_ns)?;
        *sample = (received, elapsed_ns, throughput_mbps);
        send_benchmark_ack(&mut stream, received, checksum)?;
    }
    // The server and client rounds complete concurrently. Wait for the client's
    // completion signal so the runner has switched back to this console before
    // the rx samples and result are printed.
    let mut completion = [0u8; 1];
    stream.read_exact(&mut completion)?;
    if completion[0] != 1 {
        return Err(std::io::Error::other("benchmark completion marker missing"));
    }
    let mut throughputs = [0.0f64; BENCH_ROUNDS];
    for (round, (bytes, elapsed_ns, throughput_mbps)) in samples.iter().enumerate() {
        throughputs[round] = *throughput_mbps;
        println!(
            "AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index={round} bits={} elapsed={} \
             throughput={}",
            human_bits(*bytes),
            human_elapsed(*elapsed_ns),
            human_throughput(*throughput_mbps),
        );
    }
    print_benchmark_result("rx", throughputs)
}

#[cfg(feature = "arceos")]
fn run_benchmark_client(peer_ip: Ipv4Addr, ready: &str) -> std::io::Result<()> {
    let mut stream = connect_with_retry(peer_ip, BENCH_PORT)?;
    // Give the board runner time to attach VM 2 and wait for this marker.
    // The delay only serializes console control and is outside timed rounds.
    thread::sleep(BENCH_CONSOLE_ATTACH_DELAY);
    println!("{ready}");
    // The runner remains on VM 2 while collecting the TX rounds.
    thread::sleep(BENCH_START_DELAY);
    let mut samples = [0.0f64; BENCH_ROUNDS];
    for (round, sample) in samples.iter_mut().enumerate() {
        let expected_checksum = benchmark_checksum(round);
        let start = Instant::now();
        send_benchmark_payload(&mut stream, round, expected_checksum)?;
        let mut ack = [0u8; BENCH_ACK_LEN];
        stream.read_exact(&mut ack)?;
        let elapsed_ns = start.elapsed().as_nanos();
        if ack[0] != 1 {
            return Err(std::io::Error::other("benchmark acknowledgement failed"));
        }
        let mut length_bytes = [0u8; 8];
        length_bytes.copy_from_slice(&ack[1..9]);
        let received = u64::from_be_bytes(length_bytes) as usize;
        let mut checksum_bytes = [0u8; 8];
        checksum_bytes.copy_from_slice(&ack[9..17]);
        let received_checksum = u64::from_be_bytes(checksum_bytes);
        if received != BENCH_PAYLOAD_LEN || received_checksum != expected_checksum {
            return Err(std::io::Error::other(
                "benchmark acknowledgement length or checksum mismatch",
            ));
        }
        let throughput_mbps = benchmark_throughput_mbps(received, elapsed_ns)?;
        *sample = throughput_mbps;
        println!(
            "AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=tx index={round} bits={} elapsed={} \
             throughput={}",
            human_bits(received),
            human_elapsed(elapsed_ns),
            human_throughput(throughput_mbps),
        );
    }
    print_benchmark_result("tx", samples)?;
    // Give the runner time to switch back to the server console before signaling
    // completion; the server prints its rx result only after this signal.
    thread::sleep(BENCH_CONSOLE_SWITCH_DELAY);
    stream.write_all(&[1])
}

#[cfg(feature = "arceos")]
fn receive_benchmark_payload(
    stream: &mut TcpStream,
    expected_round: usize,
) -> std::io::Result<(usize, u64)> {
    let mut header = [0u8; BENCH_HEADER_LEN];
    stream.read_exact(&mut header)?;
    let mut round_bytes = [0u8; 8];
    round_bytes.copy_from_slice(&header[0..8]);
    let round = u64::from_be_bytes(round_bytes) as usize;
    let mut length_bytes = [0u8; 8];
    length_bytes.copy_from_slice(&header[8..16]);
    let length = u64::from_be_bytes(length_bytes) as usize;
    let mut checksum_bytes = [0u8; 8];
    checksum_bytes.copy_from_slice(&header[16..24]);
    let expected_checksum = u64::from_be_bytes(checksum_bytes);
    if round != expected_round
        || length != BENCH_PAYLOAD_LEN
        || expected_checksum != benchmark_checksum(expected_round)
    {
        return Err(std::io::Error::other(
            "benchmark payload header does not match the expected round",
        ));
    }
    let (received, checksum) = receive_payload(stream, length)?;
    if received != length || checksum != expected_checksum {
        return Err(std::io::Error::other(
            "benchmark payload length or checksum mismatch",
        ));
    }
    Ok((received, checksum))
}

#[cfg(feature = "arceos")]
fn send_benchmark_payload(
    stream: &mut TcpStream,
    round: usize,
    checksum: u64,
) -> std::io::Result<()> {
    let mut header = [0u8; BENCH_HEADER_LEN];
    header[0..8].copy_from_slice(&(round as u64).to_be_bytes());
    header[8..16].copy_from_slice(&(BENCH_PAYLOAD_LEN as u64).to_be_bytes());
    header[16..24].copy_from_slice(&checksum.to_be_bytes());
    stream.write_all(&header)?;

    let mut buffer = [0u8; 4096];
    for offset in (0..BENCH_PAYLOAD_LEN).step_by(buffer.len()) {
        let length = (BENCH_PAYLOAD_LEN - offset).min(buffer.len());
        fill_benchmark_buffer(&mut buffer[..length], round, offset);
        stream.write_all(&buffer[..length])?;
    }
    Ok(())
}

#[cfg(feature = "arceos")]
fn send_benchmark_ack(stream: &mut TcpStream, length: usize, checksum: u64) -> std::io::Result<()> {
    let mut ack = [0u8; BENCH_ACK_LEN];
    ack[0] = 1;
    ack[1..9].copy_from_slice(&(length as u64).to_be_bytes());
    ack[9..17].copy_from_slice(&checksum.to_be_bytes());
    stream.write_all(&ack)
}

#[cfg(feature = "arceos")]
fn fill_benchmark_buffer(buffer: &mut [u8], round: usize, offset: usize) {
    let round_term = (round as u8).wrapping_mul(17).wrapping_add(3);
    for (index, byte) in buffer.iter_mut().enumerate() {
        *byte = ((offset + index) as u8)
            .wrapping_mul(31)
            .wrapping_add(7)
            .wrapping_add(round_term);
    }
}

#[cfg(feature = "arceos")]
fn benchmark_checksum(round: usize) -> u64 {
    let mut block = [0u8; 256];
    fill_benchmark_buffer(&mut block, round, 0);
    let block_checksum = block.iter().map(|byte| u64::from(*byte)).sum::<u64>();
    let full_blocks = BENCH_PAYLOAD_LEN / block.len();
    let remainder = BENCH_PAYLOAD_LEN % block.len();
    let mut checksum = block_checksum * full_blocks as u64;
    if remainder != 0 {
        let mut tail = [0u8; 256];
        let tail_start = BENCH_PAYLOAD_LEN - remainder;
        fill_benchmark_buffer(&mut tail[..remainder], round, tail_start);
        checksum += tail[..remainder]
            .iter()
            .map(|byte| u64::from(*byte))
            .sum::<u64>();
    }
    checksum
}

#[cfg(feature = "arceos")]
fn benchmark_throughput_mbps(bytes: usize, elapsed_ns: u128) -> std::io::Result<f64> {
    if elapsed_ns == 0 {
        return Err(std::io::Error::other("benchmark elapsed time is zero"));
    }
    let seconds = elapsed_ns as f64 / 1e9;
    let mbps = (bytes as f64 * 8.0) / seconds / 1e6;
    if mbps.is_finite() && mbps > 0.0 {
        Ok(mbps)
    } else {
        Err(std::io::Error::other(
            "benchmark throughput is not a positive finite value",
        ))
    }
}

#[cfg(feature = "arceos")]
fn trim_fraction(mut text: String) -> String {
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text
}

#[cfg(feature = "arceos")]
fn human_bits(bytes: usize) -> String {
    let bits = bytes as f64 * 8.0;
    if bits >= 1e9 {
        trim_fraction(format!("{:.3}Gb", bits / 1e9))
    } else if bits >= 1e6 {
        trim_fraction(format!("{:.3}Mb", bits / 1e6))
    } else if bits >= 1e3 {
        trim_fraction(format!("{:.3}Kb", bits / 1e3))
    } else {
        trim_fraction(format!("{:.3}b", bits))
    }
}

#[cfg(feature = "arceos")]
fn human_elapsed(elapsed_ns: u128) -> String {
    let nanos = elapsed_ns as f64;
    if nanos >= 1e9 {
        trim_fraction(format!("{:.3}s", nanos / 1e9))
    } else if nanos >= 1e6 {
        trim_fraction(format!("{:.3}ms", nanos / 1e6))
    } else if nanos >= 1e3 {
        trim_fraction(format!("{:.3}us", nanos / 1e3))
    } else {
        format!("{elapsed_ns}ns")
    }
}

#[cfg(feature = "arceos")]
fn human_throughput(mbps: f64) -> String {
    trim_fraction(format!("{:.9}Gbps", mbps / 1000.0))
}

#[cfg(feature = "arceos")]
fn print_benchmark_result(direction: &str, samples: [f64; BENCH_ROUNDS]) -> std::io::Result<()> {
    let average = samples.iter().sum::<f64>() / BENCH_ROUNDS as f64;
    if !average.is_finite() || average <= 0.0 {
        return Err(std::io::Error::other(
            "benchmark average throughput is not a positive finite value",
        ));
    }
    println!(
        "AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction={direction} avg={} samples={BENCH_ROUNDS} \
         bits={} rounds={BENCH_ROUNDS}",
        human_throughput(average),
        human_bits(BENCH_PAYLOAD_LEN),
    );
    Ok(())
}

/// Keeps reconnecting forever: one session, one heartbeat every four seconds,
/// and a session restart as soon as anything about it fails.
#[cfg(feature = "arceos")]
fn run_client(peer_ip: Ipv4Addr, identity: &PeerIdentity) -> std::io::Result<()> {
    let vm_tag = &identity.tag;
    let local_ip_str = &identity.local_ip;
    let target = (peer_ip, TEST_PORT);
    let started = Instant::now();
    let mut sessions = 0u64;
    let mut failed_sessions = 0u64;
    let mut pass_reported = false;

    // The grace period gives the peer, when one is already started, time to
    // finish its initialization and configure its network address before the
    // first TCP connect attempt; the chain then connects instead of poisoning
    // the ARP cache with failed resolutions.
    thread::sleep(connect_start_delay());

    loop {
        let mut stream = connect_forever(target, &mut failed_sessions, identity);
        sessions += 1;
        println!(
            "{vm_tag}_VIRTIO_NET_CONNECTED session={sessions} local={local_ip_str}/{} \
             peer={peer_ip}:{TEST_PORT} stream={:?}->{:?} failed_sessions={failed_sessions}",
            IPV4_PREFIX_LEN,
            stream
                .local_addr()
                .map(|addr| addr.to_string())
                .unwrap_or_default(),
            stream
                .peer_addr()
                .map(|addr| addr.to_string())
                .unwrap_or_default()
        );

        let mut sequence = 0u64;
        let mut reason = String::from("peer closed the session");
        loop {
            sequence += 1;
            let uptime = started.elapsed().as_secs();
            let heartbeat = format!(
                "HB {vm_tag} seq={sequence} local={local_ip_str} peer={peer_ip} uptime={uptime}s\n"
            );
            if let Err(error) = stream.write_all(heartbeat.as_bytes()) {
                reason = format!("send heartbeat: {error}");
                break;
            }

            // The acknowledgement gives a per-heartbeat EOF/error signal, so a
            // vanished peer is detected without any socket timeout support.
            let acknowledgement = match read_line(&mut stream) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    reason = format!("recv ack: {error}");
                    break;
                }
            };
            let expected = sequence.to_string();
            if field(&acknowledgement, "seq=") != Some(expected.as_str()) {
                reason = format!("unexpected ack \"{acknowledgement}\"");
                break;
            }
            println!(
                "{vm_tag}_VIRTIO_NET_HB_TX session={sessions} count={sequence} \
                 local={local_ip_str} peer={peer_ip}:{TEST_PORT} uptime={uptime}s \
                 ack=\"{acknowledgement}\""
            );
            // A later console attach must still observe successful traffic.
            // Repeat the pass only after a fresh matching acknowledgement.
            if sequence >= pass_after_heartbeats()
                && (!pass_reported || sequence.is_multiple_of(STATUS_EVERY_HEARTBEATS))
            {
                pass_reported = true;
                println!(
                    "{vm_tag}_VIRTIO_NET_PASS role=client heartbeats={sequence} \
                     sessions={sessions}"
                );
            }
            if sequence.is_multiple_of(STATUS_EVERY_HEARTBEATS) {
                println!(
                    "{vm_tag}_VIRTIO_NET_STATUS role=client session={sessions} \
                     heartbeats={sequence} uptime={uptime}s local={local_ip_str} peer={peer_ip} \
                     failed_sessions={failed_sessions} ifaces={}",
                    interface_report()
                );
            }
            thread::sleep(heartbeat_period());
        }

        failed_sessions += 1;
        let _ = stream.shutdown(Shutdown::Both);
        println!(
            "{vm_tag}_VIRTIO_NET_SESSION_END session={sessions} heartbeats={sequence} \
             reason={reason} (reconnecting in {}ms)",
            RETRY_DELAY_MS
        );
        thread::sleep(retry_delay());
    }
}

/// Connects to `target`, retrying forever: a peer that is not listening yet is
/// an expected state while the guest chain boots, so this never gives up. Each
/// failed attempt waits on a bounded exponential backoff (1s, 2s, 4s, 8s) so an
/// absent peer stops emitting one ARP pending frame per second; the backoff
/// restarts from the base value because a successful connection returns and the
/// caller invokes this fresh. The first few attempts are logged, later ones only
/// every tenth attempt.
#[cfg(feature = "arceos")]
fn connect_forever(
    target: (Ipv4Addr, u16),
    attempts: &mut u64,
    identity: &PeerIdentity,
) -> TcpStream {
    let vm_tag = &identity.tag;
    let local_ip_str = &identity.local_ip;
    let (peer_ip, port) = target;
    let address = SocketAddr::from((peer_ip, port));
    let mut failures = 0u64;
    loop {
        match TcpStream::connect_timeout(&address, connect_timeout()) {
            Ok(stream) => return stream,
            Err(error) => {
                *attempts += 1;
                if *attempts <= CONNECT_RETRY_LOG_BURST || (*attempts).is_multiple_of(10) {
                    println!(
                        "{vm_tag}_VIRTIO_NET_CONNECT_RETRY attempt={} target={peer_ip}:{port} \
                         local={local_ip_str} error={error}",
                        *attempts
                    );
                }
                failures += 1;
                thread::sleep(connect_retry_backoff(failures));
            }
        }
    }
}

/// Reads one `\n`-terminated line. `Ok(None)` means the peer closed the session
/// before sending anything, which callers treat as a dropped connection.
#[cfg(feature = "arceos")]
fn read_line(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let mut byte = [0u8; 1];
    loop {
        let length = stream.read(&mut byte)?;
        if length == 0 {
            return Ok(if line.is_empty() { None } else { Some(line) });
        }
        match byte[0] {
            b'\n' => return Ok(Some(line)),
            b'\r' => {}
            other => line.push(other as char),
        }
        if line.len() > MAX_LINE_LEN {
            return Err(std::io::Error::other("peer line exceeded the size limit"));
        }
    }
}

/// Returns the value of a `key=value` token inside a heartbeat or ack line.
#[cfg(feature = "arceos")]
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(key))
}

/// One line summary of every interface known to `ax-net`, including the local
/// IPv4 configuration and the MAC address.
#[cfg(feature = "arceos")]
fn interface_report() -> String {
    let interfaces = ax_net::interfaces();
    let mut report = format!("count={}", interfaces.len());
    for interface in interfaces {
        let mac = interface
            .mac
            .map(|address| address.to_string())
            .unwrap_or_else(|| String::from("none"));
        let ipv4 = interface
            .ipv4
            .map(|config| match config.gateway {
                Some(gateway) => format!("{} gw={}", config.address, gateway),
                None => config.address.to_string(),
            })
            .unwrap_or_else(|| String::from("none"));
        report.push_str(&format!(
            " [name={} id={:?} mtu={} mac={} ipv4={}]",
            interface.name, interface.id, interface.mtu, mac, ipv4
        ));
    }
    report
}

#[cfg(feature = "arceos")]
fn heartbeat_period() -> Duration {
    Duration::from_millis(positive_u64(
        HEARTBEAT_PERIOD_MS,
        DEFAULT_HEARTBEAT_PERIOD_MS,
    ))
}

#[cfg(feature = "arceos")]
fn connect_with_retry(peer_ip: Ipv4Addr, port: u16) -> std::io::Result<TcpStream> {
    let mut last_error = None;
    for _ in 0..100 {
        match TcpStream::connect((peer_ip, port)) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("connection retry exhausted")))
}

#[cfg(feature = "arceos")]
fn pass_after_heartbeats() -> u64 {
    positive_u64(PASS_AFTER_HEARTBEATS, DEFAULT_PASS_AFTER_HEARTBEATS)
}

#[cfg(feature = "arceos")]
fn retry_delay() -> Duration {
    Duration::from_millis(RETRY_DELAY_MS)
}

/// Bounded exponential backoff for the nth consecutive failed connect attempt:
/// 1s, 2s, 4s, then capped at 8s. A fixed one-second retry keeps an unreachable
/// peer resolving ARP once per second, and several guests doing that at once
/// floods the switch with pending frames; widening the gap keeps retries calm
/// while a peer that appears later is still picked up.
fn connect_retry_backoff(failures: u64) -> Duration {
    let shift = failures.saturating_sub(1).min(3);
    let delay_ms = (RETRY_DELAY_MS << shift).min(CONNECT_RETRY_MAX_DELAY_MS);
    Duration::from_millis(delay_ms)
}

#[cfg(test)]
mod tests {
    use super::{CONNECT_RETRY_MAX_DELAY_MS, RETRY_DELAY_MS, connect_retry_backoff};

    #[test]
    fn connect_retry_backoff_grows_then_stays_capped() {
        let expected = [
            RETRY_DELAY_MS,
            RETRY_DELAY_MS * 2,
            RETRY_DELAY_MS * 4,
            CONNECT_RETRY_MAX_DELAY_MS,
            CONNECT_RETRY_MAX_DELAY_MS,
        ];
        for (failures, delay_ms) in (1..=5).zip(expected) {
            assert_eq!(connect_retry_backoff(failures).as_millis() as u64, delay_ms);
        }
        assert_eq!(connect_retry_backoff(0).as_millis() as u64, RETRY_DELAY_MS);
    }
}

#[cfg(feature = "arceos")]
fn connect_timeout() -> Duration {
    Duration::from_millis(positive_u64(CONNECT_TIMEOUT_MS, DEFAULT_CONNECT_TIMEOUT_MS))
}

#[cfg(feature = "arceos")]
fn connect_start_delay() -> Duration {
    Duration::from_millis(positive_u64(
        CONNECT_START_DELAY_MS,
        DEFAULT_CONNECT_START_DELAY_MS,
    ))
}

/// Parses a compile-time override, falling back to `default` when it is missing
/// or not a positive number.
#[cfg(feature = "arceos")]
fn positive_u64(value: &str, default: u64) -> u64 {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|parsed| *parsed > 0)
        .unwrap_or(default)
}

#[cfg(feature = "arceos")]
fn receive_payload(stream: &mut TcpStream, payload_len: usize) -> std::io::Result<(usize, u64)> {
    let mut received = 0usize;
    let mut checksum = 0u64;
    let mut buffer = [0u8; 1024];
    while received < payload_len {
        let read_len = (payload_len - received).min(buffer.len());
        let length = stream.read(&mut buffer[..read_len])?;
        if length == 0 {
            break;
        }
        checksum = buffer[..length]
            .iter()
            .fold(checksum, |sum, byte| sum.wrapping_add(u64::from(*byte)));
        received += length;
    }
    Ok((received, checksum))
}
