//! Optional UDP echo fixture, configured by the caller's runtime description.
use std::{
    fs,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, ensure};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EchoConfig {
    #[serde(default = "loopback")]
    bind: IpAddr,
    port: u16,
}

fn loopback() -> IpAddr {
    Ipv4Addr::LOCALHOST.into()
}

#[derive(Deserialize)]
struct RuntimeFixtures {
    host_udp_echo: Option<EchoConfig>,
}

/// The guest registers a nonce by echoing its eight network-order bytes.
/// Use the same socket and NAT peer for the subsequent unsolicited datagram.
#[derive(Clone)]
pub(crate) struct UdpReply {
    socket: Arc<UdpSocket>,
    registration: Arc<Mutex<Option<(u64, SocketAddr)>>>,
}

impl UdpReply {
    pub(crate) fn send(&self, nonce: u64, prefix: &str) -> anyhow::Result<()> {
        let (_, peer) = self
            .registration
            .lock()
            .unwrap()
            .take_if(|(registered, _)| *registered == nonce)
            .context("no UDP echo peer registered for this marker")?;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(&nonce.to_be_bytes());
        ensure!(
            self.socket.send_to(&bytes, peer)? == bytes.len(),
            "partial UDP trigger"
        );
        Ok(())
    }
}

pub(crate) struct HostUdpEchoGuard {
    address: SocketAddr,
    pub(crate) reply: UdpReply,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<anyhow::Result<()>>>,
}

impl HostUdpEchoGuard {
    pub(crate) fn start_for_case(path: &Path) -> anyhow::Result<Option<Self>> {
        let config: RuntimeFixtures = toml::from_str(&fs::read_to_string(path)?)
            .with_context(|| format!("invalid UDP echo configuration in {}", path.display()))?;
        config.host_udp_echo.as_ref().map(Self::start).transpose()
    }

    pub(crate) fn is_configured(runtime: &toml::Value) -> anyhow::Result<bool> {
        let fixtures: RuntimeFixtures = runtime
            .clone()
            .try_into()
            .context("invalid host_udp_echo runtime configuration")?;
        Ok(fixtures.host_udp_echo.is_some())
    }

    fn start(config: &EchoConfig) -> anyhow::Result<Self> {
        let requested = SocketAddr::new(config.bind, config.port);
        let socket = UdpSocket::bind(requested)
            .with_context(|| format!("failed to bind host UDP echo {requested}"))?;
        let address = socket.local_addr()?;
        // Binding makes the socket ready before QEMU starts. Bounded I/O lets
        // cancellation join the owner thread without leaving a live fixture.
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let reply = UdpReply {
            socket: Arc::new(socket),
            registration: Arc::default(),
        };
        let receiver = reply.clone();
        let worker = thread::Builder::new()
            .name("host-udp-echo".into())
            .spawn(move || echo_datagrams(receiver, &worker_stop))
            .context("failed to spawn host UDP echo worker")?;
        println!("  host udp echo: {address}");
        Ok(Self {
            address,
            reply,
            stop,
            worker: Some(worker),
        })
    }

    pub(crate) fn finish(mut self) -> anyhow::Result<()> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> anyhow::Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("host UDP echo {} panicked", self.address))?
                .with_context(|| format!("host UDP echo {} failed", self.address))?;
        }
        Ok(())
    }
}

fn echo_datagrams(reply: UdpReply, stop: &AtomicBool) -> anyhow::Result<()> {
    let socket = &reply.socket;
    let mut buffer = [0; 65536];
    while !stop.load(Ordering::Acquire) {
        match socket.recv_from(&mut buffer) {
            Ok((len, peer)) => {
                if let Ok(bytes) = buffer[..len].try_into() {
                    // Publish before echoing so the guest can immediately arm
                    // its next receive without racing peer registration.
                    *reply.registration.lock().unwrap() = Some((u64::from_be_bytes(bytes), peer));
                }
                let sent = socket
                    .send_to(&buffer[..len], peer)
                    .context("failed to echo UDP datagram")?;
                ensure!(sent == len, "UDP echo returned a partial datagram");
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error).context("failed to receive UDP datagram"),
        }
    }
    Ok(())
}

impl Drop for HostUdpEchoGuard {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            eprintln!("  host udp echo cleanup: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagrams_are_preserved_and_fixture_releases_its_exclusive_port() {
        // Other host-tool tests replace process stdio and launch children.
        // Verify descriptor release in a process that owns only this fixture.
        const CHILD: &str = "AXBUILD_UDP_LIFETIME_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let name = concat!(
                module_path!(),
                "::datagrams_are_preserved_and_fixture_releases_its_exclusive_port"
            );
            let name = name.split_once("::").unwrap().1;
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let fixture = HostUdpEchoGuard::start(&EchoConfig {
            bind: loopback(),
            port: 0,
        })
        .unwrap();
        let address = fixture.address;
        assert!(
            HostUdpEchoGuard::start(&EchoConfig {
                bind: address.ip(),
                port: address.port()
            })
            .is_err()
        );
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        for payload in [&[][..], b"message\0\xff".as_slice(), &[0xa5; 4096][..]] {
            assert_eq!(client.send_to(payload, address).unwrap(), payload.len());
            let mut received = [0; 4097];
            let (len, peer) = client.recv_from(&mut received).unwrap();
            assert_eq!(peer, address);
            assert_eq!(&received[..len], payload);
        }
        let nonce = 17u64.to_be_bytes();
        client.send_to(&nonce, address).unwrap();
        let mut received = [0; 64];
        let (len, _) = client.recv_from(&mut received).unwrap();
        assert_eq!(&received[..len], nonce);
        assert!(fixture.reply.send(18, "next").is_err());
        fixture.reply.send(17, "next").unwrap();
        let (len, peer) = client.recv_from(&mut received).unwrap();
        assert_eq!(peer, address);
        assert_eq!(&received[..len], [b"next".as_slice(), &nonce].concat());
        assert!(fixture.reply.send(17, "next").is_err());
        fixture.finish().unwrap();
        let rebound = UdpSocket::bind(address).unwrap();
        drop(rebound);
        let fixture = HostUdpEchoGuard::start(&EchoConfig {
            bind: address.ip(),
            port: address.port(),
        })
        .unwrap();
        drop(fixture);
        let released = UdpSocket::bind(address);
        assert!(
            released.is_ok(),
            "UDP fixture {address} was not released: {released:?}"
        );
    }

    #[test]
    fn optional_fixture_is_explicit_and_invalid_configuration_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("runtime.toml");
        fs::write(&path, "args=[]\n").unwrap();
        assert!(HostUdpEchoGuard::start_for_case(&path).unwrap().is_none());
        fs::write(&path, "[host_udp_echo]\nbind=\"not-an-address\"\nport=1\n").unwrap();
        assert!(HostUdpEchoGuard::start_for_case(&path).is_err());
        fs::write(&path, "[host_udp_echo]\nport=0\nunknown=true\n").unwrap();
        assert!(HostUdpEchoGuard::start_for_case(&path).is_err());
    }
}
