//! AArch64 direct-boot QEMU regression harness.

use std::{
    fs::{self, File},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use httpboot_protocol::{LoaderAnnouncement, LoaderDeviceStatus};
use tempfile::TempDir;

use super::{
    aarch64_direct::{
        ConsoleEvidence, DEFAULT_BOOT_FILE, DirectPreset, build_bootargs, build_helloworld_payload,
        build_preset, fresh_run_id, fresh_seed_hex, require_cmdline,
    },
    serial,
    v7_client::{QEMU_202_WRITE_FAILURE_BOOT_ID, V7Client},
};
use crate::{context::WorkspaceContext, support::fingerprint::sha256_hex};

const EXT4_HOSTNAME_CONTENT: &[u8] = b"axloader-qemu-ext4\n";
const EXT4_IMAGE_SIZE: &str = "16M";
const QEMU_BINARY: &str = "qemu-system-aarch64";
const BOOT_DISK_PLACEHOLDER: &str = "${workspace}/target/axbuild/axloader/aarch64-ext4.img";
const HOSTFWD_PLACEHOLDER: &str = "hostfwd=tcp:127.0.0.1:3999-:2999";
const SERIAL_BEACON_TIMEOUT: Duration = Duration::from_secs(15);
const BEACON_POLL_INTERVAL: Duration = Duration::from_millis(100);

struct QemuGuard {
    child: Child,
}

impl Drop for QemuGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run the full AArch64 direct-boot QEMU flow: ext4 proof, v7 checks, and second-kernel boot.
pub(crate) async fn test(workspace: &WorkspaceContext) -> anyhow::Result<()> {
    let (config_path, qemu_config) = load_qemu_config(workspace.root(), DirectPreset::QemuAarch64)?;
    validate_qemu_config(&qemu_config, &config_path)?;
    let base_cmdline = require_cmdline(qemu_config.boot.cmdline.as_deref(), &config_path)?;
    let port = allocate_local_port()?;
    let seed = fresh_seed_hex()?;
    let run_id = fresh_run_id()?;
    let bootargs = build_bootargs(&base_cmdline, &seed)?;

    let loader = build_preset(workspace, DirectPreset::QemuAarch64, false).await?;
    let payload = build_helloworld_payload(workspace, false).await?;
    let kernel_bytes = fs::read(&payload.bin_path)
        .with_context(|| format!("failed to read payload {}", payload.bin_path.display()))?;

    let temp_dir = TempDir::new().context("failed to create temporary QEMU run directory")?;
    let ext4_path = create_ext4_fixture(temp_dir.path())?;

    let qemu_args = build_qemu_args(
        qemu_config,
        &config_path,
        &ext4_path,
        port,
        &loader.bin_path,
        &bootargs,
    )?;

    let log_path = temp_dir.path().join("qemu.log");
    let capture = temp_dir.path().join("network.pcap");
    let log_file = File::create(&log_path)
        .with_context(|| format!("failed to create {}", log_path.display()))?;
    let stderr_file = log_file
        .try_clone()
        .context("failed to clone QEMU log file handle")?;

    println!(
        "axloader qemu-aarch64: booting {}",
        loader.bin_path.display()
    );
    let child = Command::new(QEMU_BINARY)
        .args(&qemu_args)
        .arg("-object")
        .arg(format!(
            "filter-dump,id=discovery,netdev=net0,file={}",
            capture.display()
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .with_context(|| format!("failed to spawn `{QEMU_BINARY}`"))?;
    let mut guard = QemuGuard { child };

    let result = run_qemu_assertions(
        &mut guard.child,
        &log_path,
        port,
        kernel_bytes,
        &capture,
        &run_id,
    )
    .await;

    if let Err(error) = result {
        dump_log_tail(&log_path, 120);
        return Err(error);
    }

    for line in fs::read_to_string(&log_path)?.lines().filter(|line| {
        line.starts_with("axloader_file_ok:")
            || line.starts_with("network_ready:")
            || line.starts_with(serial::beacon_prefix())
            || line.starts_with("loader_http_error:")
            || line.starts_with("HOST_CMDLINE:")
            || matches!(
                *line,
                "ready_to_handoff" | "runtime_handoff_devices_stopped" | "Hello, world!"
            )
    }) {
        println!("{line}");
    }
    println!(
        "axloader qemu-aarch64: file proof, UDP discovery, v7 protocol, and second kernel verified"
    );
    Ok(())
}

async fn run_qemu_assertions(
    child: &mut Child,
    log_path: &Path,
    port: u16,
    kernel_bytes: Vec<u8>,
    capture: &Path,
    run_id: &str,
) -> anyhow::Result<()> {
    let client = V7Client::new(format!("http://127.0.0.1:{port}"))?;
    let status =
        wait_for_loader_or_failure(child, log_path, &client, Duration::from_secs(120)).await?;
    let epoch = status.boot_epoch.clone();
    let serial_status = serial::require_ready_serial(&status)?;
    let serial_id = serial_status.serial_id.clone();
    ensure!(
        serial_status.binding.is_none(),
        "expected unbound serial state before QEMU negative checks, got {:?}",
        serial_status.binding
    );
    let source_ip =
        wait_for_serial_beacon(child, log_path, &serial_id, &epoch, SERIAL_BEACON_TIMEOUT).await?;
    wait_for_discovery(child, capture, &status, &serial_id, source_ip).await?;
    client.verify_unbound_status(&epoch, &serial_id).await?;
    let binding_id = fresh_seed_hex()?;

    client
        .verify_negative_flows(&epoch, &serial_id, &binding_id)
        .await?;
    let cmdline = format!("axloader.run_id={run_id}");
    let uploaded_bytes = client
        .stage_for_start(
            &epoch,
            &serial_id,
            &binding_id,
            QEMU_202_WRITE_FAILURE_BOOT_ID,
            kernel_bytes,
            &cmdline,
        )
        .await?;
    let log_offset = fs::read(log_path)
        .with_context(|| format!("failed to read {}", log_path.display()))?
        .len();
    client
        .start_expect_write_failure(&epoch, &binding_id, QEMU_202_WRITE_FAILURE_BOOT_ID)
        .await?;
    wait_for_injected_write_failure(child, log_path, log_offset, Duration::from_secs(15)).await?;

    let after_fail = client
        .get_job(QEMU_202_WRITE_FAILURE_BOOT_ID, false)
        .await?;
    ensure!(
        after_fail.boot_id == QEMU_202_WRITE_FAILURE_BOOT_ID
            && after_fail.phase == "ready"
            && after_fail.kernel_received
            && after_fail.last_error.is_none(),
        "expected ready job with no failure after injected 202 write error, got {after_fail:?}"
    );
    client
        .verify_bound_status(&epoch, &serial_id, &binding_id)
        .await?;
    client
        .start_and_verify(
            &epoch,
            &binding_id,
            QEMU_202_WRITE_FAILURE_BOOT_ID,
            uploaded_bytes,
        )
        .await?;

    let evidence = wait_for_second_kernel(child, log_path, run_id, Duration::from_secs(90)).await?;
    let raw_log =
        fs::read(log_path).with_context(|| format!("failed to read {}", log_path.display()))?;
    serial::verify_matching_beacon(&raw_log, &serial_id)?;
    evidence.verify_complete(
        DEFAULT_BOOT_FILE,
        Some((
            EXT4_HOSTNAME_CONTENT.len() as u64,
            &sha256_hex(EXT4_HOSTNAME_CONTENT),
        )),
        run_id,
    )
}

/// Check the actual Ethernet broadcast against the independently queried HTTP identity.
async fn wait_for_discovery(
    child: &mut Child,
    capture: &Path,
    status: &LoaderDeviceStatus,
    serial_id: &str,
    source_ip: Ipv4Addr,
) -> anyhow::Result<()> {
    // Announcements repeat every two seconds, independently of serial output.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match fs::read(capture) {
            Ok(bytes) if has_discovery(&bytes, status, serial_id, source_ip)? => return Ok(()),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", capture.display()));
            }
        }
        if let Some(exit) = child.try_wait()? {
            bail!("QEMU exited with {exit} before UDP discovery");
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for axloader UDP broadcast to port 2998 in {}",
                capture.display()
            );
        }
        tokio::time::sleep(BEACON_POLL_INTERVAL).await;
    }
}

fn has_discovery(
    bytes: &[u8],
    status: &LoaderDeviceStatus,
    serial_id: &str,
    source_ip: Ipv4Addr,
) -> anyhow::Result<bool> {
    // QEMU filter-dump writes native-endian classic pcap with Ethernet frames.
    let Some(mut records) = bytes.get(24..) else {
        return Ok(false);
    };
    while let Some((header, data)) = records.split_first_chunk::<16>() {
        let captured = u32::from_ne_bytes(header[8..12].try_into()?) as usize;
        let Some((frame, rest)) = data.split_at_checked(captured) else {
            break; // QEMU may still be writing the final record.
        };
        records = rest;
        // The fixture uses untagged Ethernet and IPv4 without options.
        let Some((ethernet, packet)) = frame.split_first_chunk::<14>() else {
            continue;
        };
        if ethernet[..6] != [0xff; 6] || ethernet[12..] != [0x08, 0x00] {
            continue;
        }
        let Some((ip, datagram)) = packet.split_first_chunk::<20>() else {
            continue;
        };
        if ip[0] != 0x45 || ip[9] != 17 {
            continue;
        }
        let Some((udp, _)) = datagram.split_first_chunk::<8>() else {
            continue;
        };
        if u16::from_be_bytes([udp[2], udp[3]]) != 2998 {
            continue;
        }
        // The board pool uses the datagram source to connect back to the loader.
        let sender = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        ensure!(
            sender == source_ip,
            "discovery source {sender} differs from network_ready IP {source_ip}"
        );
        // net0 uses QEMU user networking with the default 10.0.2.0/24 subnet.
        ensure!(
            ip[16..20] == [10, 0, 2, 255],
            "unexpected discovery IPv4 destination: {:?}",
            &ip[16..20]
        );
        let len = usize::from(u16::from_be_bytes([udp[4], udp[5]]));
        let announcement: LoaderAnnouncement = serde_json::from_slice(
            datagram
                .get(udp.len()..len)
                .context("invalid discovery datagram length")?,
        )?;
        ensure!(
            ethernet[6..12] == status.current_mac_address.octets(),
            "discovery frame source MAC does not match the active HTTP interface"
        );
        ensure!(
            announcement.protocol_version == status.protocol_version
                && announcement.arch == status.arch
                && announcement.loader_version == status.loader_version
                && announcement.boot_epoch == status.boot_epoch
                && announcement.mac_address == status.mac_address
                && announcement.current_mac_address == status.current_mac_address
                && announcement.serial_id.as_deref() == Some(serial_id)
                && announcement.serial_ready
                && announcement.http_port == 2999,
            "discovery identity does not match HTTP status: {announcement:?}"
        );
        return Ok(true);
    }
    Ok(false)
}

async fn wait_for_serial_beacon(
    child: &mut Child,
    log_path: &Path,
    expected_serial_id: &str,
    epoch: &str,
    timeout: Duration,
) -> anyhow::Result<Ipv4Addr> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = child.try_wait().context("failed to poll QEMU process")?;
        let raw_log = fs::read(log_path).unwrap_or_default();
        let evidence = ConsoleEvidence::parse(&String::from_utf8_lossy(&raw_log));
        evidence.ensure_no_failure()?;
        if serial::poll_matching_beacon(&raw_log, expected_serial_id)?.is_some() {
            ensure!(
                evidence.boot_epoch.as_deref() == Some(epoch),
                "network_ready epoch does not match HTTP status"
            );
            return evidence
                .board_ip
                .context("missing network_ready IPv4 address");
        }
        if let Some(status) = status {
            bail!(
                "QEMU exited with status {status} before emitting matching serial beacon \
                 `{expected_serial_id}`"
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for clean standalone serial beacon `{expected_serial_id}` in {}",
                log_path.display()
            );
        }
        tokio::time::sleep(BEACON_POLL_INTERVAL).await;
    }
}

async fn wait_for_loader_or_failure(
    child: &mut Child,
    log_path: &Path,
    client: &V7Client,
    timeout: Duration,
) -> anyhow::Result<httpboot_protocol::LoaderDeviceStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = child.try_wait().context("failed to poll QEMU process")?;
        let log = fs::read_to_string(log_path).unwrap_or_default();
        ConsoleEvidence::parse(&log).ensure_no_failure()?;
        if let Some(status) = status {
            bail!("QEMU exited early with status {status} before loader HTTP v7 became ready");
        }
        let last_error = match client.get_status(Duration::from_secs(2)).await {
            Ok(status) if status.arch == "aarch64" => return Ok(status),
            Ok(status) => format!("unexpected arch `{}` (expected `aarch64`)", status.arch),
            Err(error) => format!("{error:#}"),
        };
        if Instant::now() >= deadline {
            bail!("timed out waiting for AArch64 axloader v7 readiness: {last_error}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_injected_write_failure(
    child: &mut Child,
    log_path: &Path,
    log_offset: usize,
    timeout: Duration,
) -> anyhow::Result<()> {
    const INJECTED_MARKER: &str = "loader_http_error: injected 202 response write failure";
    let deadline = Instant::now() + timeout;
    loop {
        let status = child.try_wait().context("failed to poll QEMU process")?;
        let log = fs::read(log_path)?;
        let recent = log.get(log_offset..).unwrap_or_default();
        let text = String::from_utf8_lossy(recent);
        let evidence = ConsoleEvidence::parse(&text);
        evidence.ensure_no_failure()?;
        ensure!(
            !evidence.ready_to_handoff && !evidence.devices_stopped,
            "injected 202 write failure handed off the kernel"
        );
        if text.contains(INJECTED_MARKER) {
            return Ok(());
        }
        if let Some(status) = status {
            bail!("QEMU exited with status {status} before logging `{INJECTED_MARKER}`");
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for `{INJECTED_MARKER}` in QEMU log");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_second_kernel(
    child: &mut Child,
    log_path: &Path,
    run_id: &str,
    timeout: Duration,
) -> anyhow::Result<ConsoleEvidence> {
    let deadline = Instant::now() + timeout;
    loop {
        // Once exit is observed, the following read includes the final console
        // writes. Checking exit after reading can miss a fast target shutdown.
        let status = child.try_wait().context("failed to poll QEMU process")?;
        let log = fs::read(log_path)?;
        let evidence = ConsoleEvidence::parse(&String::from_utf8_lossy(&log));
        evidence.ensure_no_failure()?;
        if evidence.second_kernel_verified(run_id) {
            return Ok(evidence);
        }
        if let Some(status) = status {
            bail!(
                "QEMU exited with status {status} before second kernel verified `{run_id}` and \
                 `Hello, world!`"
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for second kernel markers (HOST_CMDLINE `{run_id}` and `Hello, \
                 world!`)"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn create_ext4_fixture(dir: &Path) -> anyhow::Result<PathBuf> {
    let root = dir.join("ext4-root");
    let etc = root.join("etc");
    fs::create_dir_all(&etc).with_context(|| format!("failed to create {}", etc.display()))?;
    fs::write(etc.join("hostname"), EXT4_HOSTNAME_CONTENT)
        .context("failed to write ext4 /etc/hostname fixture")?;

    let image = dir.join("aarch64-ext4.img");
    let status = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-L", "rootfs", "-d"])
        .arg(&root)
        .arg(&image)
        .arg(EXT4_IMAGE_SIZE)
        .status()
        .context("failed to execute `mkfs.ext4` (install e2fsprogs)")?;
    ensure!(
        status.success(),
        "`mkfs.ext4` failed with status {status} while creating {}",
        image.display()
    );
    Ok(image)
}

fn load_qemu_config(
    workspace_root: &Path,
    preset: DirectPreset,
) -> anyhow::Result<(PathBuf, ostool::run::qemu::QemuConfig)> {
    let config_path = workspace_root.join(preset.runtime_config_rel());
    let text = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    let parsed: ostool::run::qemu::QemuConfig = toml::from_str(&text)
        .with_context(|| format!("failed to parse {}", config_path.display()))?;
    Ok((config_path, parsed))
}

fn validate_qemu_config(
    config: &ostool::run::qemu::QemuConfig,
    config_path: &Path,
) -> anyhow::Result<()> {
    let has_disk = config
        .args
        .iter()
        .any(|arg| arg.contains(BOOT_DISK_PLACEHOLDER));
    let has_fwd = config
        .args
        .iter()
        .any(|arg| arg.contains(HOSTFWD_PLACEHOLDER));
    ensure!(
        has_disk && has_fwd,
        "{} must contain both `{BOOT_DISK_PLACEHOLDER}` and `{HOSTFWD_PLACEHOLDER}`",
        config_path.display()
    );
    Ok(())
}

fn build_qemu_args(
    config: ostool::run::qemu::QemuConfig,
    config_path: &Path,
    ext4_path: &Path,
    port: u16,
    kernel_bin: &Path,
    bootargs: &str,
) -> anyhow::Result<Vec<String>> {
    validate_qemu_config(&config, config_path)?;

    let mut args = Vec::with_capacity(config.args.len() + 4);
    for arg in config.args {
        if arg.contains(BOOT_DISK_PLACEHOLDER) {
            args.push(arg.replace(BOOT_DISK_PLACEHOLDER, &ext4_path.to_string_lossy()));
        } else if arg.contains(HOSTFWD_PLACEHOLDER) {
            args.push(arg.replace(
                HOSTFWD_PLACEHOLDER,
                &format!("hostfwd=tcp:127.0.0.1:{port}-:2999"),
            ));
        } else {
            args.push(arg);
        }
    }
    args.push("-kernel".to_owned());
    args.push(kernel_bin.to_string_lossy().into_owned());
    args.push("-append".to_owned());
    args.push(bootargs.to_owned());
    Ok(args)
}

fn allocate_local_port() -> anyhow::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("failed to reserve a local TCP port for QEMU hostfwd")?;
    Ok(listener.local_addr()?.port())
}

fn dump_log_tail(path: &Path, lines: usize) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    eprintln!("==> {} (last {} lines)", path.display(), all.len() - start);
    for line in &all[start..] {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_waits_for_complete_records_and_rejects_stale_identity() {
        let serial = "0123456789abcdef0123456789abcdef";
        let status = super::super::v7_client::tests::sample_status(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            serial,
            None,
        );
        let payload = serde_json::to_vec(&LoaderAnnouncement {
            protocol_version: status.protocol_version,
            mac_address: status.mac_address,
            current_mac_address: status.current_mac_address,
            arch: status.arch.clone(),
            loader_version: status.loader_version.clone(),
            boot_epoch: status.boot_epoch.clone(),
            http_port: 2999,
            serial_id: Some(serial.into()),
            serial_ready: true,
        })
        .unwrap();
        // A filter-dump record with Ethernet, IPv4 and UDP headers.
        let mut frame = vec![0xff; 6];
        frame.extend(status.current_mac_address.octets());
        frame.extend([0x08, 0x00]);
        let udp_len = 8 + payload.len() as u16;
        let mut ip = [0u8; 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&(20 + udp_len).to_be_bytes());
        ip[9] = 17;
        let source_ip = Ipv4Addr::new(10, 0, 2, 15);
        ip[12..16].copy_from_slice(&source_ip.octets());
        ip[16..].copy_from_slice(&[10, 0, 2, 255]);
        let source_offset = frame.len() + 12;
        frame.extend(ip);
        frame.extend(12345u16.to_be_bytes());
        frame.extend(2998u16.to_be_bytes());
        frame.extend(udp_len.to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(payload);
        let mut capture = vec![0; 24 + 8];
        let size = (frame.len() as u32).to_ne_bytes();
        capture.extend(size);
        capture.extend(size);
        let source = capture.len() + source_offset;
        capture.extend(frame);
        for end in 0..capture.len() {
            assert!(!has_discovery(&capture[..end], &status, serial, source_ip).unwrap());
        }
        assert!(has_discovery(&capture, &status, serial, source_ip).unwrap());
        assert!(
            has_discovery(
                &capture,
                &status,
                "ffffffffffffffffffffffffffffffff",
                source_ip
            )
            .is_err()
        );
        for wrong_ip in [[0; 4], [10, 0, 2, 16]] {
            capture[source..source + 4].copy_from_slice(&wrong_ip);
            assert!(has_discovery(&capture, &status, serial, source_ip).is_err());
        }
    }

    #[test]
    fn allocate_local_port_returns_nonzero() {
        assert_ne!(allocate_local_port().unwrap(), 0);
    }

    #[test]
    fn build_qemu_args_rewrites_disk_and_hostfwd_and_appends_kernel() {
        let dir = TempDir::new().unwrap();
        let cfg_dir = dir.path().join("boot/axloader");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("qemu-aarch64-http.toml"),
            r#"
args = [
  "-machine", "virt",
  "-drive", "id=disk0,if=none,format=raw,readonly=on,file=${workspace}/target/axbuild/axloader/aarch64-ext4.img",
  "-netdev", "user,id=net0,hostfwd=tcp:127.0.0.1:3999-:2999",
]
cmdline = "root=/dev/vda ro rootfstype=ext4 axloader.file=/etc/hostname"
uefi = false
to_bin = true
fail_regex = ["panic"]
timeout = 180
"#,
        )
        .unwrap();
        let (config_path, config) =
            load_qemu_config(dir.path(), DirectPreset::QemuAarch64).unwrap();
        let base_cmdline = require_cmdline(config.boot.cmdline.as_deref(), &config_path).unwrap();
        assert_eq!(
            base_cmdline,
            "root=/dev/vda ro rootfstype=ext4 axloader.file=/etc/hostname"
        );
        let args = build_qemu_args(
            config,
            &config_path,
            Path::new("/tmp/test.ext4"),
            41234,
            Path::new("/tmp/axloader.bin"),
            "root=/dev/vda axloader.file=/etc/hostname axloader.seed=00",
        )
        .unwrap();
        assert!(args.iter().any(|a| a.contains("/tmp/test.ext4")));
        assert!(args.iter().any(|a| a.contains("127.0.0.1:41234-:2999")));
        assert!(
            args.windows(2)
                .any(|w| w == ["-kernel", "/tmp/axloader.bin"])
        );
    }
}
