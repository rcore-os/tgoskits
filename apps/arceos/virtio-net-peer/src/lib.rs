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
//! The QEMU check opts into finite, console-gated rounds; the default demo
//! retains its persistent sessions and four-second heartbeat cadence. In check
//! mode, transport and protocol failures emit FAIL instead of reconnecting.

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

const VM_TAG: &str = match option_env!("AXVIRTIO_VM_TAG") {
    Some(value) => value,
    None => "VM",
};
const LOCAL_IP: &str = match option_env!("AXVIRTIO_LOCAL_IP") {
    Some(value) => value,
    None => "10.0.2.15",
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
const CHECK_MODE: bool = option_env!("AXVIRTIO_CHECK_ROUNDS").is_some();

#[cfg(feature = "arceos")]
pub fn run() {
    if let Err(error) = execute() {
        println!("{VM_TAG}_VIRTIO_NET_FAIL {error}");
    }
}

#[cfg(not(feature = "arceos"))]
pub fn run() {}

#[cfg(feature = "arceos")]
fn execute() -> std::io::Result<()> {
    let rounds = check_rounds()?;
    let interface = ax_net_runtime::NetworkNamespace::root()
        .interface_by_name("eth0")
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
    if let Some(current) = ax_net_runtime::NetworkNamespace::root().ipv4_config("eth0") {
        ax_net_runtime::NetworkNamespace::root()
            .remove_interface_ipv4(
                interface.id,
                Ipv4Addr::from(current.address.address().octets()),
                current.address.prefix_len(),
            )
            .map_err(|error| std::io::Error::other(format!("clear eth0 address: {error}")))?;
    }
    ax_net_runtime::NetworkNamespace::root()
        .set_interface_ipv4(interface.id, local_ip, IPV4_PREFIX_LEN)
        .map_err(|error| std::io::Error::other(format!("configure eth0: {error}")))?;
    let guest_cpus = thread::available_parallelism()
        .map_err(|error| std::io::Error::other(format!("guest CPU count: {error}")))?;

    let server_only = option_env!("AXVIRTIO_SERVER_ONLY") == Some("1");
    let roles = if server_only {
        "server"
    } else {
        "server+client"
    };
    println!(
        "{vm_tag}_VIRTIO_NET_READY roles={roles} local={local_ip}/{IPV4_PREFIX_LEN} \
         peer={peer_ip}:{TEST_PORT} period_ms={} cpus={guest_cpus} mac={:?}",
        heartbeat_period().as_millis(),
        interface.mac
    );
    println!("{vm_tag}_VIRTIO_NET_IFACES {}", interface_report());
    // Bind before starting the client so LISTEN precedes all client markers,
    // even when the two guest vCPUs schedule the roles in a different order.
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, TEST_PORT))?;
    println!("{vm_tag}_VIRTIO_NET_LISTEN addr=0.0.0.0:{TEST_PORT} local={local_ip_str}");
    if server_only {
        return run_server(listener, &identity);
    }

    // The server owns a thread of its own so that both roles run at the same
    // time; the client keeps the main thread busy for the rest of the guest's
    // life, which also keeps the process alive.
    let server_identity = Arc::clone(&identity);
    let server = thread::Builder::new()
        .name(String::from("virtio-net-server"))
        .spawn(move || {
            let vm_tag = &server_identity.tag;
            if let Err(error) = run_server(listener, &server_identity) {
                // The test runner stops at the FAIL marker; emit the cause
                // first so the diagnostic survives an immediate stop.
                println!("{vm_tag}_VIRTIO_NET_SERVER_ERROR role=server error={error}");
                println!("{vm_tag}_VIRTIO_NET_FAIL role=server error={error}");
            }
        })
        .map_err(|error| std::io::Error::other(format!("spawn server thread: {error}")))?;
    // Keep the completed client's stream alive as well as the guest server:
    // teardown belongs to the QEMU fixture, not a successful traffic phase.
    let _client = run_client(peer_ip, &identity, rounds)?;
    server
        .join()
        .map_err(|_| std::io::Error::other("server thread panicked"))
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
fn run_server(listener: TcpListener, identity: &PeerIdentity) -> std::io::Result<()> {
    let vm_tag = &identity.tag;
    let local_ip_str = &identity.local_ip;
    let mut sessions = 0u64;
    let mut pass_reported = false;

    loop {
        let (mut stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) => {
                if CHECK_MODE {
                    return Err(error);
                }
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
                    if CHECK_MODE {
                        return Err(error);
                    }
                    reason = format!("recv: {error}");
                    break;
                }
            };
            if CHECK_MODE {
                validate_heartbeat(&line, peer, identity, heartbeats + 1)?;
            }
            let sequence = field(&line, "seq=").unwrap_or("?");
            heartbeats += 1;
            if let Err(error) =
                stream.write_all(format!("ACK {vm_tag} seq={sequence}\n").as_bytes())
            {
                if CHECK_MODE {
                    return Err(error);
                }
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

/// Keeps reconnecting forever: one session, one heartbeat every four seconds,
/// and a session restart as soon as anything about it fails.
#[cfg(feature = "arceos")]
fn run_client(
    peer_ip: Ipv4Addr,
    identity: &PeerIdentity,
    rounds: Option<u64>,
) -> std::io::Result<TcpStream> {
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
    if rounds.is_none() {
        thread::sleep(connect_start_delay());
    }

    loop {
        let mut stream = if rounds.is_some() {
            TcpStream::connect_timeout(&SocketAddr::from(target), connect_timeout())?
        } else {
            connect_forever(target, &mut failed_sessions, identity)
        };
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
            let ack_matches = if rounds.is_some() {
                let peer_tag = peer_ip.octets()[3]
                    .checked_sub(14)
                    .ok_or_else(|| std::io::Error::other("invalid check peer identity"))?;
                acknowledgement == format!("ACK VM{peer_tag} seq={sequence}")
            } else {
                field(&acknowledgement, "seq=") == Some(expected.as_str())
            };
            if !ack_matches {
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
            if rounds == Some(sequence) {
                println!(
                    "{vm_tag}_VIRTIO_NET_DONE role=client heartbeats={sequence} \
                     sessions={sessions}"
                );
                return Ok(stream);
            }
            if rounds.is_some() {
                if sequence == 3 {
                    // Only explicit input after console reattachment releases
                    // the next rounds. Buffered PASS output cannot do so.
                    println!("{vm_tag}_VIRTIO_NET_CONTINUE after=3");
                    // Stdin::read_line uses a nonblocking raw reader in
                    // ax-std; Read::read_exact uses the blocking stdin path.
                    let mut command = [0u8; 9];
                    std::io::stdin().read_exact(&mut command)?;
                    if &command != b"continue\n" {
                        return Err(std::io::Error::other("expected continue command"));
                    }
                }
            } else {
                thread::sleep(heartbeat_period());
            }
        }

        if rounds.is_some() {
            return Err(std::io::Error::other(reason));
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

#[cfg(feature = "arceos")]
fn check_rounds() -> std::io::Result<Option<u64>> {
    match option_env!("AXVIRTIO_CHECK_ROUNDS") {
        None => Ok(None),
        Some("3") => Ok(Some(3)),
        Some("10") => Ok(Some(STATUS_EVERY_HEARTBEATS)),
        Some(_) => Err(std::io::Error::other("check rounds must be 3 or 10")),
    }
}

/// Validates the existing heartbeat wire format against the TCP predecessor
/// and the next sequence before acknowledging or counting it.
#[cfg(feature = "arceos")]
fn validate_heartbeat(
    line: &str,
    peer: SocketAddr,
    identity: &PeerIdentity,
    sequence: u64,
) -> std::io::Result<()> {
    let local: Ipv4Addr = identity
        .local_ip
        .parse()
        .map_err(|_| std::io::Error::other("invalid local IPv4 address"))?;
    let octets = local.octets();
    let predecessor = octets[3]
        .checked_sub(1)
        .ok_or_else(|| std::io::Error::other("predecessor address underflows"))?;
    let address = Ipv4Addr::new(octets[0], octets[1], octets[2], predecessor);
    let tag = predecessor
        .checked_sub(14)
        .ok_or_else(|| std::io::Error::other("invalid predecessor identity"))?;
    let prefix = format!("HB VM{tag} seq={sequence} local={address} peer={local} uptime=");
    let valid = sequence <= STATUS_EVERY_HEARTBEATS
        && line
            .strip_prefix(&prefix)
            .and_then(|uptime| uptime.strip_suffix('s'))
            .is_some_and(|uptime| {
                !uptime.is_empty() && uptime.bytes().all(|byte| byte.is_ascii_digit())
            });
    if peer.ip() != std::net::IpAddr::V4(address) || !valid {
        return Err(std::io::Error::other(format!(
            "unexpected heartbeat from {peer}: {line}"
        )));
    }
    Ok(())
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
            if !line.is_empty() && CHECK_MODE {
                return Err(std::io::Error::other("unterminated peer line"));
            }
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
    let interfaces = ax_net_runtime::NetworkNamespace::root().interfaces();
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
