//! Ordered, byte-exact input for programs without a shell. The regular QEMU
//! monitor owns the serial stream, error matching, timeout and guest shutdown.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use ostool::run::{ShellCheckStep, qemu::QemuConfig};
use serde::Deserialize;

use crate::execution::{host_udp::UdpReply, qemu::checks::QemuChecks, serial_checks::SerialChecks};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SerialStep {
    expect: String,
    send: String,
    /// Inject one extra byte at the PL011 empty-FIFO read watchpoint.
    pl011_late_byte: Option<String>,
    /// Send to the UDP echo peer only when this test was selected.
    udp_echo_feature: Option<String>,
}

pub(super) fn configured(runtime: &toml::Value, features: &[String]) -> Result<bool> {
    Ok(!steps(runtime, features)?.is_empty())
}

fn steps(runtime: &toml::Value, features: &[String]) -> Result<Vec<SerialStep>> {
    let Some(value) = runtime.get("serial_steps") else {
        return Ok(Vec::new());
    };
    let mut steps: Vec<SerialStep> = value.clone().try_into().context("invalid serial_steps")?;
    ensure!(!steps.is_empty(), "empty serial_steps");
    for (index, step) in steps.iter().enumerate() {
        ensure!(
            !step.expect.is_empty() && !step.expect.contains(['\r', '\n']) && !step.send.is_empty(),
            "serial_steps[{index}] needs one complete marker and input"
        );
        if let Some(feature) = &step.udp_echo_feature {
            ensure!(
                !feature.is_empty()
                    && step.pl011_late_byte.is_none()
                    && runtime.get("host_udp_echo").is_some(),
                "serial_steps[{index}] needs a UDP echo fixture and a test feature"
            );
        }
        if let Some(byte) = &step.pl011_late_byte {
            ensure!(
                index == 0 && byte.len() == 1,
                "PL011 requires one late byte on the first step"
            );
        }
    }
    steps.retain(|step| {
        step.udp_echo_feature
            .as_ref()
            .is_none_or(|feature| features.contains(feature))
    });
    Ok(steps)
}

pub(super) fn start(
    config_path: &Path,
    qemu: &mut QemuConfig,
    features: &[String],
    udp: Option<UdpReply>,
) -> Result<Option<QemuChecks>> {
    let runtime = toml::from_str(&std::fs::read_to_string(config_path)?)?;
    let steps = steps(&runtime, features)?;
    let Some(first) = steps.first() else {
        return Ok(None);
    };
    let completion = qemu.shell_check_steps.clone();
    ensure!(
        !completion.is_empty()
            && completion.iter().all(|s| s.shell_cmd.is_none()
                && s.success_regex
                    .as_ref()
                    .is_some_and(|patterns| !patterns.is_empty())),
        "raw serial input requires passive completion checks"
    );
    let debugger = if first.pl011_late_byte.is_some() {
        Some(debug_channel(qemu)?)
    } else {
        None
    };
    QemuChecks::start(qemu, 0, move |serial, deadline, cancelled, _| {
        exchange(serial, &steps, debugger, udp.as_ref(), deadline, &cancelled)?;
        serial.run_until(&completion, deadline)?;
        Ok(Vec::new())
    })
    .map(Some)
}

fn exchange(
    serial: &mut SerialChecks,
    steps: &[SerialStep],
    mut debugger: Option<TcpListener>,
    udp: Option<&UdpReply>,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<()> {
    for (index, step) in steps.iter().enumerate() {
        if step.udp_echo_feature.is_some() {
            let reply = udp.context("missing UDP echo fixture")?;
            let pattern = regex::Regex::new(&format!(
                r"(?m)^{} ([0-9a-f]{{16}})\n",
                regex::escape(&step.expect)
            ))?;
            let mut nonce = None;
            serial
                .wait(deadline, |text| {
                    let Some(capture) = pattern.captures(text) else {
                        return Ok(None);
                    };
                    nonce = Some(u64::from_str_radix(&capture[1], 16)?);
                    Ok(capture.get(0).map(|m| m.end()))
                })
                .with_context(|| format!("waiting for UDP marker {:?}", step.expect))?;
            ensure!(
                !cancelled.load(Ordering::Acquire) && Instant::now() < deadline,
                "UDP trigger cancelled or expired"
            );
            reply.send(nonce.context("missing UDP nonce")?, &step.send)?;
            continue;
        }
        let window = debugger
            .take()
            .map(|channel| pl011_base(serial, deadline).map(|base| (channel, base)))
            .transpose()?;
        // Require the terminating newline, including when a longer marker
        // arrives in two reads split immediately after a shared prefix.
        let ready = ShellCheckStep {
            success_regex: Some(vec![format!("(?m)^{}\\n", regex::escape(&step.expect))]),
            ..Default::default()
        };
        serial
            .run_until(&[ready], deadline)
            .with_context(|| format!("serial_steps[{index}] waiting for {:?}", step.expect))?;
        if let Some((channel, base)) = window {
            let byte = step.pl011_late_byte.as_ref().context("missing late byte")?;
            Debugger::connect(channel, deadline, cancelled)?.inject_after_empty(
                serial,
                base,
                step.send.as_bytes(),
                byte.as_bytes(),
            )?;
        } else {
            serial.send_raw(step.send.as_bytes(), deadline)?;
        }
    }
    Ok(())
}

fn debug_channel(qemu: &mut QemuConfig) -> Result<TcpListener> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    qemu.args.extend([
        "-chardev".into(),
        format!(
            "socket,id=pl011-debug,host=127.0.0.1,port={},nodelay=on",
            listener.local_addr()?.port()
        ),
        "-gdb".into(),
        "chardev:pl011-debug".into(),
    ]);
    Ok(listener)
}

fn pl011_base(serial: &SerialChecks, deadline: Instant) -> Result<u64> {
    let pattern = regex::Regex::new(r"PL011 serial@0x([0-9a-fA-F]+) ")?;
    let mut base = None;
    serial.wait(deadline, |text| {
        let Some(matched) = pattern.captures(text) else {
            return Ok(None);
        };
        base = Some(u64::from_str_radix(&matched[1], 16)?);
        Ok(matched.get(0).map(|m| m.end()))
    })?;
    base.context("missing PL011 register mapping")
}

/// Minimal GDB remote client for QEMU's MMIO read watchpoints. No target code
/// or register values are changed: only execution is paused at the RX window.
struct Debugger<'a> {
    cancelled: &'a AtomicBool,
    stream: std::io::BufReader<TcpStream>,
    deadline: Instant,
}

impl<'a> Debugger<'a> {
    fn connect(
        listener: TcpListener,
        deadline: Instant,
        cancelled: &'a AtomicBool,
    ) -> anyhow::Result<Self> {
        // The QEMU client connects to its GDB chardev before the guest starts.
        listener.set_nonblocking(true)?;
        let (stream, _) = listener.accept().context("missing PL011 debug channel")?;
        stream.set_nodelay(true)?;
        Ok(Self {
            cancelled,
            stream: std::io::BufReader::new(stream),
            deadline,
        })
    }

    fn remaining(&self) -> Result<Duration> {
        ensure!(
            !self.cancelled.load(Ordering::Acquire),
            "PL011 exchange cancelled"
        );
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "PL011 watchpoint deadline expired");
        Ok(remaining)
    }

    fn socket(&mut self) -> Result<&mut TcpStream> {
        let remaining = self.remaining()?;
        let stream = self.stream.get_mut();
        stream.set_write_timeout(Some(remaining))?;
        Ok(stream)
    }

    fn read_byte(&mut self) -> Result<u8> {
        let mut byte = [0];
        loop {
            let remaining = self.remaining()?;
            if self.stream.buffer().is_empty() {
                // A partial reply must not restart the case budget or keep
                // the monitor alive after the serial peer has failed.
                self.stream
                    .get_ref()
                    .set_read_timeout(Some(remaining.min(Duration::from_millis(50))))?;
            }
            match self.stream.read_exact(&mut byte) {
                Ok(()) => return Ok(byte[0]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn send(&mut self, command: &str) -> anyhow::Result<()> {
        let checksum = command.bytes().fold(0u8, u8::wrapping_add);
        self.socket()?
            .write_all(format!("${command}#{checksum:02x}").as_bytes())?;
        Ok(())
    }

    fn reply(&mut self) -> anyhow::Result<String> {
        while self.read_byte()? != b'$' {}
        let mut bytes = Vec::new();
        loop {
            let byte = self.read_byte()?;
            if byte == b'#' {
                break;
            }
            if bytes.len() == 4096 {
                bail!("oversized GDB response");
            }
            bytes.push(byte);
        }
        let checksum = [self.read_byte()?, self.read_byte()?];
        let expected = u8::from_str_radix(std::str::from_utf8(&checksum)?, 16)?;
        if bytes.iter().copied().fold(0u8, u8::wrapping_add) != expected {
            bail!("invalid GDB response checksum");
        }
        self.socket()?.write_all(b"+")?;
        Ok(String::from_utf8(bytes)?)
    }

    fn command(&mut self, command: &str) -> anyhow::Result<String> {
        self.send(command)?;
        self.reply()
    }

    fn watch(&mut self, install: bool, address: u64) -> anyhow::Result<()> {
        let op = if install { 'Z' } else { 'z' };
        let reply = self.command(&format!("{op}3,{address:x},4"))?;
        if reply != "OK" {
            bail!("QEMU rejected MMIO read watchpoint: {reply}");
        }
        Ok(())
    }

    fn read_u32(&mut self, address: u64) -> anyhow::Result<u32> {
        let reply = self.command(&format!("m{address:x},4"))?;
        if reply.len() != 8 {
            bail!("invalid GDB memory response: {reply}");
        }
        Ok(u32::from_str_radix(&reply, 16)?.swap_bytes())
    }

    fn inject_after_empty(
        &mut self,
        serial: &SerialChecks,
        base: u64,
        burst: &[u8],
        late_byte: &[u8],
    ) -> anyhow::Result<()> {
        self.socket()?.write_all(&[3])?;
        let stopped = self.reply()?;
        if !stopped.starts_with('T') && !stopped.starts_with('S') {
            bail!("QEMU did not stop: {stopped}");
        }
        self.watch(true, base)?; // UARTDR
        self.watch(true, base + 4)?; // UARTRSR
        serial.send_raw(burst, self.deadline)?;
        let mut received = 0;
        loop {
            let stop = self.command("c")?;
            let address = stop
                .split_once("rwatch:")
                .and_then(|(_, rest)| rest.split(';').next())
                .context("QEMU stopped without a read watchpoint")?;
            let address = u64::from_str_radix(address, 16)?;
            if address == base {
                received += 1;
                if received > burst.len() {
                    bail!("unexpected UARTDR reads before injection");
                }
            } else if address == base + 4 && received == burst.len() {
                // read_rx_sample reaches RSR only after observing RXFE. A
                // late byte must survive this handler and reach the next IRQ.
                if self.read_u32(base + 0x18)? & 0x10 == 0 {
                    bail!("RX FIFO was not empty at the controlled window");
                }
                serial.send_raw(late_byte, self.deadline)?;
                while self.read_u32(base + 0x3c)? & 0x10 == 0 {
                    std::thread::yield_now();
                }
                self.watch(false, base)?;
                self.watch(false, base + 4)?;
                let reply = self.command("D")?;
                if reply != "OK" {
                    bail!("QEMU detach failed: {reply}");
                }
                println!("serial RX: injected final byte after RXFE with RXMIS asserted");
                return Ok(());
            }
            // QEMU stops before the watched MMIO load. Step that load with
            // its watchpoint removed before watching the next access.
            self.watch(false, address)?;
            let stepped = self.command("s")?;
            if !stepped.starts_with('T') && !stepped.starts_with('S') {
                bail!("QEMU did not single-step the watched load: {stepped}");
            }
            self.watch(true, address)?;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{io, os::unix::net::UnixListener, sync::Arc};

    use super::*;
    use crate::execution::serial_checks::SerialMonitor;

    #[test]
    fn watchpoint_packets_share_the_guest_deadline() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.write_all(b"++").unwrap();
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut debugger = Debugger::connect(listener, deadline, &cancelled).unwrap();
        assert_eq!(debugger.read_byte().unwrap(), b'+');
        debugger.deadline = Instant::now();
        assert!(
            debugger.read_byte().is_err(),
            "late acknowledgement extended the case"
        );
        debugger.deadline = deadline;
        cancelled.store(true, Ordering::Release);
        assert!(
            debugger.read_byte().is_err(),
            "cancelled peer consumed another byte"
        );
    }

    #[test]
    fn serial_input_matches_complete_lines_and_leaves_the_result_buffered() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("peer");
        let listener = UnixListener::bind(&socket).unwrap();
        let budget = Duration::from_secs(3);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (monitor, mut serial) = SerialMonitor::start(
            &socket,
            &[],
            Arc::clone(&cancelled),
            budget,
            None,
            io::sink(),
        )
        .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(budget)).unwrap();
        let deadline = Instant::now() + budget;
        let steps = steps(
            &toml::from_str(
                r#"
            [[serial_steps]]
            expect = "ready+"
            send = "A"
            [[serial_steps]]
            expect = "ready+_2"
            send = "B"
        "#,
            )
            .unwrap(),
            &[],
        )
        .unwrap();
        // The first whole line is a prefix collision. All subsequent bytes,
        // including the final result, may arrive in the same read.
        peer.write_all(b"ready+_2\r\nready+\r\nready+_2\r\nfinished\n")
            .unwrap();
        exchange(&mut serial, &steps, None, None, deadline, &cancelled).unwrap();
        serial
            .run_until(
                &[ShellCheckStep {
                    success_regex: Some(vec![String::from("(?m)^finished$")]),
                    ..Default::default()
                }],
                deadline,
            )
            .unwrap();
        let mut received = [0; 2];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"AB");

        // An unterminated marker and a longer name cannot authorize writes.
        peer.write_all(b"ready+_2\nready+").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let error =
            exchange(&mut serial, &steps[..1], None, None, deadline, &cancelled).unwrap_err();
        assert!(format!("{error:#}").contains("closed before"), "{error:#}");
        monitor.finish().unwrap();
        drop(serial);
        assert_eq!(peer.read(&mut received).unwrap(), 0);
    }
}
