//! Persistent FAT image OTA checks using real UEFI SNP and host forwarding.

use std::{
    collections::BTreeSet,
    env,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{Shutdown, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions, format_volume};
use httpboot_protocol::{DEVICE_PROTOCOL_VERSION_HEADER, device_protocol_version_header_value};
use ostool::ovmf::Arch;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    build::CommonConfig,
    context::{AppContext, WorkspaceContext},
    support::{ovmf::OvmfFirmware, process::output_tail},
};

const STATUS_TIMEOUT: Duration = Duration::from_secs(75);
const QEMU_202_WRITE_FAILURE_BOOT_ID: &str = "qemu-202-write-failure";

mod payloads;

struct QemuChild {
    firmware_arch: Arch,
    process: Mutex<Child>,
    _no_dhcp_peer: Option<UdpSocket>,
    monitor: Option<BufReader<TcpStream>>,
}

impl QemuChild {
    fn qmp(&mut self, command: &str, arguments: Value) -> anyhow::Result<()> {
        let monitor = self
            .monitor
            .as_mut()
            .context("QEMU monitor is unavailable")?;
        serde_json::to_writer(
            monitor.get_mut(),
            &serde_json::json!({"execute": command, "arguments": arguments}),
        )?;
        monitor.get_mut().write_all(b"\n")?;
        loop {
            let mut line = String::new();
            ensure!(monitor.read_line(&mut line)? != 0, "QEMU monitor closed");
            let reply: Value = serde_json::from_str(&line)?;
            ensure!(
                reply.get("error").is_none(),
                "QMP {command} failed: {reply}"
            );
            if reply.get("return").is_some() {
                return Ok(());
            }
        }
    }

    fn ensure_running(&self, root: &Path) -> anyhow::Result<()> {
        let mut child = self.process.lock().expect("QEMU process lock poisoned");
        let Some(status) = child.try_wait().context("failed to poll QEMU process")? else {
            return Ok(());
        };
        let serial = fs::read_to_string(root.join("ota-qemu.log")).unwrap_or_default();
        let stderr = fs::read_to_string(root.join("qemu-stderr.log")).unwrap_or_default();
        bail!(
            "QEMU exited before the test completed: {status}; serial tail:\n{}\nstderr tail:\n{}",
            output_tail(&serial, 4096),
            output_tail(&stderr, 4096),
        )
    }
}

impl Drop for QemuChild {
    fn drop(&mut self) {
        if let Ok(child) = self.process.get_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct QemuProfile {
    artifact_prefix: &'static str,
    qemu_binary: &'static str,
    machine: &'static str,
    cpu: &'static str,
    accel: &'static str,
    firmware_arch: Arch,
    boot_filename: &'static str,
    default_memory: &'static str,
    default_cpus: &'static str,
    guest_payloads: bool,
    no_dhcp_nic: bool,
}

impl QemuProfile {
    fn for_target(target: &str) -> anyhow::Result<Self> {
        match target {
            super::DEFAULT_UEFI_TARGET => Ok(Self {
                artifact_prefix: "x86-",
                qemu_binary: "qemu-system-x86_64",
                machine: "q35",
                cpu: "host,-la57",
                accel: "kvm",
                firmware_arch: Arch::X64,
                boot_filename: "BOOTX64.EFI",
                default_memory: "256M",
                default_cpus: "1",
                guest_payloads: true,
                no_dhcp_nic: false,
            }),
            super::LOONGARCH64_UEFI_TARGET => Ok(Self {
                artifact_prefix: "loongarch64-",
                qemu_binary: "qemu-system-loongarch64",
                machine: "virt",
                cpu: "la464",
                accel: "tcg",
                firmware_arch: Arch::LoongArch64,
                boot_filename: "BOOTLOONGARCH64.EFI",
                default_memory: "1G",
                default_cpus: "1",
                guest_payloads: false,
                no_dhcp_nic: false,
            }),
            crate::axloader::RISCV64_UEFI_TARGET => Ok(Self {
                artifact_prefix: "riscv64-",
                qemu_binary: "qemu-system-riscv64",
                machine: "virt,acpi=off",
                cpu: "rv64",
                accel: "tcg",
                firmware_arch: Arch::Riscv64,
                boot_filename: "BOOTRISCV64.EFI",
                default_memory: "1G",
                default_cpus: "1",
                guest_payloads: false,
                no_dhcp_nic: false,
            }),
            _ => bail!("unsupported axloader UEFI target `{target}`"),
        }
    }

    fn qemu_executable(self) -> PathBuf {
        if matches!(self.firmware_arch, Arch::LoongArch64)
            && let Some(path) = env::var_os("AXBUILD_QEMU_SYSTEM_LOONGARCH64")
        {
            return path.into();
        }
        self.qemu_binary.into()
    }
}

fn start_qemu(
    profile: QemuProfile,
    firmware: &OvmfFirmware,
    root: &Path,
    port: u16,
) -> anyhow::Result<QemuChild> {
    start_qemu_with_resources(
        profile,
        firmware,
        root,
        port,
        profile.default_memory,
        profile.default_cpus,
        None,
    )
}

fn start_qemu_with_resources(
    profile: QemuProfile,
    firmware: &OvmfFirmware,
    root: &Path,
    port: u16,
    memory: &str,
    cpus: &str,
    firmware_tree: Option<&Path>,
) -> anyhow::Result<QemuChild> {
    // Preserve each completed boot; the live serial path is shared by HTTP waiters.
    if root.join("ota-qemu.log").exists() {
        let index = (1..)
            .find(|index| !root.join(format!("qemu-{index}.log")).exists())
            .context("QEMU log index exhausted")?;
        fs::rename(
            root.join("ota-qemu.log"),
            root.join(format!("qemu-{index}.log")),
        )?;
        fs::rename(
            root.join("qemu-stderr.log"),
            root.join(format!("qemu-{index}.stderr")),
        )?;
    }
    let serial = fs::File::create(root.join("ota-qemu.log"))?;
    let stderr = fs::File::create(root.join("qemu-stderr.log"))?;
    // QEMU treats a single comma as a separator between drive options.
    let drive_path = |path: &Path| path.display().to_string().replace(',', ",,");
    let code = drive_path(firmware.code());
    let vars = drive_path(firmware.vars());
    let disk = drive_path(&root.join("esp.img"));
    let mut command = Command::new(profile.qemu_executable());
    let netdev = format!("user,id=user0,hostfwd=tcp:127.0.0.1:{port}-:2999");
    command.args([
        "-m",
        memory,
        "-smp",
        cpus,
        "-machine",
        profile.machine,
        "-accel",
        profile.accel,
        "-cpu",
        profile.cpu,
        "-display",
        "none",
        "-monitor",
        "none",
        "-serial",
        "stdio",
        "-netdev",
        &netdev,
    ]);
    if let Some(tree) = firmware_tree {
        command.arg("-dtb").arg(tree);
    }
    let no_dhcp_peer = profile
        .no_dhcp_nic
        .then(|| UdpSocket::bind("127.0.0.1:0"))
        .transpose()?;
    let monitor_listener = profile
        .no_dhcp_nic
        .then(|| TcpListener::bind("127.0.0.1:0"))
        .transpose()?;
    if let Some(listener) = &monitor_listener {
        // Pause before firmware execution so the usable NIC starts without a
        // link. The existing first boot then also exercises whole-pass recovery.
        command.args([
            "-S",
            "-qmp",
            &format!("tcp:{},server=off", listener.local_addr()?),
        ]);
    }
    if let Some(peer) = &no_dhcp_peer {
        command.args([
            "-netdev",
            &format!(
                "socket,id=no_dhcp,udp={},localaddr=127.0.0.1:0",
                peer.local_addr()?
            ),
            "-device",
            "virtio-net-pci,netdev=no_dhcp,mac=02:00:00:00:00:fe,romfile=",
        ]);
    }
    let network_device = if matches!(profile.firmware_arch, Arch::LoongArch64 | Arch::Riscv64) {
        "virtio-net-pci,netdev=user0,mac=02:00:00:00:00:01,romfile="
    } else {
        "virtio-net-pci,netdev=user0,mac=02:00:00:00:00:01"
    };
    command.args(["-device", network_device]);
    match profile.firmware_arch {
        Arch::LoongArch64 | Arch::Riscv64 => {
            // RISC-V EDK II saves the disk's device path at the first boot.
            // Keep that path when the DHCP failure NIC is removed.
            let boot_disk = if matches!(profile.firmware_arch, Arch::Riscv64) {
                "virtio-blk-pci,drive=esp,addr=0x3"
            } else {
                "virtio-blk-pci,drive=esp"
            };
            command.args([
                "-drive",
                &format!("if=pflash,format=raw,unit=0,readonly=on,file={code}"),
                "-drive",
                &format!("if=pflash,format=raw,unit=1,file={vars}"),
                "-drive",
                &format!("id=esp,if=none,format=raw,file={disk}"),
                "-device",
                boot_disk,
                "-device",
                "virtio-rng-pci,romfile=",
            ]);
        }
        _ => {
            command.args([
                "-drive",
                &format!("if=pflash,format=raw,readonly=on,file={code}"),
                "-drive",
                &format!("if=pflash,format=raw,file={vars}"),
                "-drive",
                &format!("format=raw,if=ide,file={disk}"),
            ]);
        }
    }
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(serial))
        .stderr(Stdio::from(stderr))
        .spawn()
        .context("failed to start OTA OVMF guest")?;
    let mut qemu = QemuChild {
        firmware_arch: profile.firmware_arch,
        process: Mutex::new(child),
        _no_dhcp_peer: no_dhcp_peer,
        monitor: None,
    };
    if let Some(listener) = monitor_listener {
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    qemu.ensure_running(root)?;
                    ensure!(Instant::now() < deadline, "QEMU monitor did not connect");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        qemu.monitor = Some(BufReader::new(stream));
        qemu.qmp("qmp_capabilities", serde_json::json!({}))?;
        qemu.qmp(
            "set_link",
            serde_json::json!({"name": "user0", "up": false}),
        )?;
        qemu.qmp("cont", serde_json::json!({}))?;
    }
    Ok(qemu)
}

async fn status(
    qemu: &QemuChild,
    client: &reqwest::Client,
    port: u16,
    root: &Path,
    predicate: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let url = format!("http://127.0.0.1:{port}/api/v1/ota/status");
    let mut last = String::new();
    while Instant::now() < deadline {
        qemu.ensure_running(root)?;
        match client.get(&url).send().await {
            Ok(response) => match response.json::<Value>().await {
                Ok(value) => {
                    if predicate(&value) {
                        return Ok(value);
                    }
                    last = value.to_string();
                }
                Err(error) => last = error.to_string(),
            },
            Err(error) => last = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let log = fs::read_to_string(root.join("ota-qemu.log")).unwrap_or_default();
    bail!(
        "OTA status timed out: {last}; QEMU serial tail:\n{}",
        output_tail(&log, 2048)
    )
}

async fn epoch(client: &reqwest::Client, port: u16) -> anyhow::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let response = client
            .get(format!("http://127.0.0.1:{port}/api/v1/status"))
            .timeout(Duration::from_secs(6))
            .send()
            .await;
        if let Ok(response) = response
            && let Ok(status) = response.error_for_status()
            && let Ok(value) = status.json::<Value>().await
            && let Some(epoch) = value["boot_epoch"].as_str()
        {
            return Ok(epoch.to_owned());
        }
        ensure!(
            Instant::now() < deadline,
            "loader epoch did not become available"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn upload(
    client: &reqwest::Client,
    port: u16,
    bytes: &[u8],
    digest: &str,
    version: &str,
) -> anyhow::Result<reqwest::Response> {
    client
        .put(format!("http://127.0.0.1:{port}/api/v1/ota/image"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch(client, port).await?)
        .header("X-Image-Sha256", digest)
        .header("X-Image-Version", version)
        .body(bytes.to_vec())
        .send()
        .await
        .context("direct OTA upload failed")
}

struct BootKernels {
    cmdline: Vec<u8>,
    initramfs: Vec<u8>,
}

struct BootScenario<'a> {
    name: &'a str,
    kernel: &'a [u8],
    dtb: Option<&'a [u8]>,
    initramfs: Option<&'a [u8]>,
    cmdline: Option<&'a str>,
    expected_lines: &'a [&'a str],
    check_retries: bool,
}

async fn build_boot_kernels(
    workspace: &WorkspaceContext,
    profile: QemuProfile,
) -> anyhow::Result<BootKernels> {
    let mut app = AppContext::from_workspace_root(workspace.root(), Some(workspace.target_dir()))?;
    let build_config = workspace.root().join("Cargo.toml");
    let runtime_env = ax_config::RuntimeEnv::capture()?;
    let (target, cmdline_feature, initramfs_feature) = match profile.firmware_arch {
        Arch::LoongArch64 => (
            "loongarch64-unknown-none-softfloat",
            "loong-efi-cmdline-smoke",
            "loong-efi-initramfs-smoke",
        ),
        Arch::Riscv64 => (
            "riscv64gc-unknown-none-elf",
            "cmdline-smoke",
            "initramfs-smoke",
        ),
        _ => ("x86_64-unknown-none", "cmdline-smoke", "initramfs-smoke"),
    };
    let build = |feature: &str| {
        let mut features = vec![feature.to_string()];
        if matches!(profile.firmware_arch, Arch::Riscv64) {
            features.push("boot-resources-smoke".into());
        }
        let mut info = CommonConfig {
            features,
            max_cpu_num: Some(1),
            ..CommonConfig::default()
        };
        if matches!(profile.firmware_arch, Arch::Riscv64) {
            // The guest reports the no-map interval it consumed from the uploaded DTB.
            info.log = crate::build::LogLevel::Info;
        }
        let runtime = ax_config::resolve_runtime(info.max_cpu_num, info.runtime, &runtime_env)?;
        let mut cargo = crate::build::into_prepared_std_cargo_config_with_metadata(
            info,
            "arceos-helloworld",
            target,
            workspace.metadata(),
            &workspace.axbuild_artifact_dir(),
            runtime,
        )?;
        crate::arceos::build::select_platform_application(&mut cargo, workspace.metadata());
        anyhow::Ok(cargo)
    };
    let output = app
        .build(build(cmdline_feature)?, build_config.clone())
        .await?;
    let cmdline = fs::read(output.elf_path()).with_context(|| {
        format!(
            "failed to read {target} cmdline smoke kernel for {}",
            profile.artifact_prefix
        )
    })?;
    let output = app.build(build(initramfs_feature)?, build_config).await?;
    let initramfs = fs::read(output.elf_path()).with_context(|| {
        format!(
            "failed to read {target} initramfs smoke kernel for {}",
            profile.artifact_prefix
        )
    })?;
    Ok(BootKernels { cmdline, initramfs })
}

pub(crate) async fn test_direct_ota(
    workspace: &WorkspaceContext,
    loader_path: &Path,
    target: &str,
    server_only: bool,
    firmware: Option<OvmfFirmware>,
) -> anyhow::Result<()> {
    let profile = QemuProfile::for_target(target)?;
    let kernels = if server_only {
        None
    } else {
        Some(build_boot_kernels(workspace, profile).await?)
    };
    let os_payloads = if server_only || !profile.guest_payloads {
        None
    } else {
        Some(payloads::OsPayloads::build(workspace).await?)
    };
    let workspace_root = workspace.root();
    let artifacts = workspace.axbuild_artifact_dir().join("axloader/qemu");
    fs::create_dir_all(&artifacts)?;
    let root = tempfile::Builder::new()
        .prefix(profile.artifact_prefix)
        .tempdir_in(artifacts)
        .context("failed to create OTA FAT image directory")?
        .keep();
    println!("axloader QEMU artifacts: {}", root.display());
    let root = root.as_path();
    let host_initramfs_path = root.join("host-initramfs.cpio");
    if !server_only {
        crate::image::pack_initramfs_dir(
            &workspace_root.join("tests/fixtures/host-initramfs"),
            &host_initramfs_path,
        )?;
    }
    let host_initramfs = if server_only {
        None
    } else {
        Some(fs::read(&host_initramfs_path).context("failed to read host initramfs")?)
    };
    let firmware = match firmware {
        Some(firmware) => firmware,
        None => OvmfFirmware::fetch(profile.firmware_arch).await?,
    };
    let firmware = prepare_firmware(profile, &firmware, root)?;
    let loader = fs::read(loader_path)?;
    // Distinct, valid PE files represent the old and the first new loader.
    let mut old_loader = loader.clone();
    old_loader.push(0x01);
    fs::write(root.join("A.EFI"), &old_loader)?;
    fs::write(root.join("B.EFI"), &loader)?;
    fs::copy(
        loader_path.with_file_name("axloader-launcher.efi"),
        root.join(profile.boot_filename),
    )?;
    let output = Command::new("python3")
        .arg(workspace_root.join("boot/axloader/scripts/init-ota-state.py"))
        .args(["--stable", "A.EFI", "--trial", "B.EFI", "--output", "."])
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "failed to initialize OTA records: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let migration = String::from_utf8(output.stdout)?;
    let initial_id = migration
        .trim()
        .strip_prefix("first trial update_id=")
        .context("missing migration ID")?;
    if server_only {
        fs::write(root.join("STATE1.BIN"), [0; 256])?;
    }

    let disk = root.join("esp.img");
    create_esp_image(profile, root, &disk)?;
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(35))
        .build()?;
    let mut initial_profile = profile;
    initial_profile.no_dhcp_nic = true;
    let mut qemu = start_qemu(initial_profile, &firmware, root, port)?;
    let deadline = Instant::now() + STATUS_TIMEOUT;
    loop {
        qemu.ensure_running(root)?;
        let log = fs::read_to_string(root.join("ota-qemu.log"))?;
        ensure!(
            !log.contains("loader_snp_stop_failed:"),
            "SNP cleanup failed before link recovery: {}",
            output_tail(&log, 4096)
        );
        // Restore the link only after the entire first pass, including the
        // injected receive error and the disconnected NIC, has finished.
        if log.contains("loader_snp_retry:") {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "initial NIC failures were not observed: {}",
            output_tail(&log, 4096)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    qemu.qmp("set_link", serde_json::json!({"name": "user0", "up": true}))?;
    status(&qemu, &client, port, root, |_| true).await?;
    let initial_log = fs::read_to_string(root.join("ota-qemu.log"))?;
    ensure!(
        initial_log.matches("loader_network_backend: snp").count() == 1
            && initial_log
                .matches("loader_snp_receive_error_injected")
                .count()
                == 1
            && initial_log.contains("loader_snp_open: mac=02:00:00:00:00:fe")
            && initial_log
                .lines()
                .any(|line| line.contains("loader_snp_candidate_dhcp_failed:")
                    && line.contains("DEVICE_ERROR"))
            && initial_log
                .lines()
                .any(|line| line.contains("loader_snp_candidate_dhcp_failed:")
                    && line.contains("TIMEOUT"))
            && initial_log.contains("loader_snp_open: mac=02:00:00:00:00:01")
            && !initial_log.contains("loader_snp_unavailable:"),
        "the initial network failure did not recover within the same loader: {initial_log}"
    );
    println!("axloader QEMU: initial DHCP and link failures recover on the usable controller");
    let mut probe = TcpStream::connect(("127.0.0.1", port))?;
    probe.set_read_timeout(Some(Duration::from_secs(5)))?;
    probe.shutdown(Shutdown::Write)?;
    ensure!(
        probe
            .read(&mut [0; 1])
            .context("empty HTTP connection did not close")?
            == 0,
        "unexpected response on an empty HTTP connection"
    );
    if server_only {
        status(&qemu, &client, port, root, |value| {
            value["running_slot"] == "a"
        })
        .await?;
        server_assignment(&qemu, &client, port, root, &loader).await?;
        drop(qemu);
        println!("axloader OTA QEMU: assigned v7 upload and confirmation passed");
        return Ok(());
    }
    let status0 = status(&qemu, &client, port, root, |value| {
        value["pending_update_id"] == initial_id && value["trial"] == true
    })
    .await?;
    ensure!(
        status0["running_slot"] == "b" && status0["active_slot"] == "a",
        "first trial is not B: {status0}"
    );
    let confirmed = client
        .post(format!("http://127.0.0.1:{port}/api/v1/ota/confirm"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch(&client, port).await?)
        .json(&serde_json::json!({"update_id": initial_id}))
        .send()
        .await?;
    ensure!(
        confirmed.status().is_success(),
        "first trial confirmation failed: {}",
        confirmed.status()
    );
    status(&qemu, &client, port, root, |value| {
        value["active_slot"] == "b" && value["pending_update_id"].is_null()
    })
    .await?;

    if matches!(profile.firmware_arch, Arch::Riscv64) {
        check_dtb_rejection(&client, port).await?;
    }
    let kernels = kernels.context("boot smoke kernels were not built")?;
    let host_initramfs = host_initramfs.context("host initramfs was not packed")?;
    let mut firmware_tree = None;
    let dtb = match profile.firmware_arch {
        Arch::Riscv64 => {
            let tree = riscv_boot_tree(profile, root).await?;
            let fixture = root.join("firmware-limit.dtb");
            fs::write(&fixture, check_external_trees(&client, port, &tree).await?)?;
            firmware_tree = Some(fixture);
            Some(tree)
        }
        Arch::X64 => {
            let mut tree = fdt_edit::Fdt::new();
            tree.add_node(tree.root_id(), fdt_edit::Node::new("chosen"));
            Some(tree.encode().as_ref().to_vec())
        }
        _ => None,
    };
    let scenarios = [
        BootScenario {
            name: "no-options",
            dtb: None,
            kernel: &kernels.cmdline,
            initramfs: None,
            cmdline: None,
            expected_lines: &["HOST_CMDLINE: ", "Hello, world!"],
            check_retries: false,
        },
        BootScenario {
            name: "cmdline-only",
            dtb: None,
            kernel: &kernels.cmdline,
            initramfs: None,
            cmdline: Some("axloader.cmdline=qemu-direct"),
            expected_lines: &[
                "HOST_CMDLINE: axloader.cmdline=qemu-direct",
                "Hello, world!",
            ],
            check_retries: false,
        },
        BootScenario {
            name: "initramfs-only",
            dtb: None,
            kernel: &kernels.initramfs,
            initramfs: Some(&host_initramfs),
            cmdline: None,
            expected_lines: &["HOST_CMDLINE: ", "HOST_INITRAMFS_PASSED", "Hello, world!"],
            check_retries: false,
        },
        BootScenario {
            name: "both",
            dtb: dtb.as_deref(),
            kernel: &kernels.initramfs,
            initramfs: Some(&host_initramfs),
            cmdline: Some("axloader.cmdline=qemu-direct"),
            expected_lines: &[
                "HOST_CMDLINE: axloader.cmdline=qemu-direct",
                "HOST_INITRAMFS_PASSED",
                "Hello, world!",
            ],
            check_retries: true,
        },
    ];
    let mut scenarios = scenarios.into_iter().peekable();
    while let Some(scenario) = scenarios.next() {
        status(&qemu, &client, port, root, |value| {
            value["running_slot"] == "b"
        })
        .await?;
        boot_smoke(&qemu, &client, port, root, scenario).await?;
        drop(qemu);
        if scenarios.peek().is_none() {
            break;
        }
        qemu = start_qemu(profile, &firmware, root, port)?;
    }
    if let Some(tree) = firmware_tree {
        let guest = start_qemu_with_resources(
            profile,
            &firmware,
            root,
            port,
            profile.default_memory,
            profile.default_cpus,
            Some(&tree),
        )?;
        status(&guest, &client, port, root, |value| {
            value["running_slot"] == "b"
        })
        .await?;
        boot_smoke(
            &guest,
            &client,
            port,
            root,
            BootScenario {
                name: "firmware-limit",
                dtb: dtb.as_deref(),
                kernel: &kernels.cmdline,
                initramfs: None,
                cmdline: None,
                expected_lines: &["HOST_CMDLINE: ", "Hello, world!"],
                check_retries: false,
            },
        )
        .await?;
    }
    write_esp_file(&disk, "EFI/BOOT/initramfs.cpio", &host_initramfs)?;
    // Verified slots must ignore a stale standalone kernel on the same ESP.
    write_esp_file(&disk, "EFI/BOOT/kernel.elf", b"stale")?;
    if matches!(profile.firmware_arch, Arch::Riscv64) {
        // A stale local DTB must not override the firmware tree or block HTTP boot.
        write_esp_file(&disk, "EFI/BOOT/board.dtb", b"stale")?;
    }
    qemu = start_qemu(profile, &firmware, root, port)?;
    status(&qemu, &client, port, root, |value| {
        value["running_slot"] == "b"
    })
    .await?;
    boot_smoke(
        &qemu,
        &client,
        port,
        root,
        BootScenario {
            name: "esp-initramfs-fallback",
            dtb: None,
            kernel: &kernels.initramfs,
            initramfs: None,
            cmdline: None,
            expected_lines: &["HOST_CMDLINE: ", "HOST_INITRAMFS_PASSED", "Hello, world!"],
            check_retries: false,
        },
    )
    .await?;
    drop(qemu);
    if let Some(payloads) = os_payloads {
        payloads
            .test(profile, &client, &firmware, root, port)
            .await?;
    }
    qemu = start_qemu(profile, &firmware, root, port)?;
    status(&qemu, &client, port, root, |value| {
        value["running_slot"] == "b"
    })
    .await?;
    println!("axloader OTA QEMU: checking failed uploads on stable B");

    let digest = format!("{:x}", Sha256::digest(&old_loader));
    let wrong = upload(&client, port, &old_loader, &"0".repeat(64), "qemu-ota").await?;
    ensure!(
        wrong.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "bad image SHA was accepted"
    );
    if matches!(profile.firmware_arch, Arch::LoongArch64 | Arch::Riscv64) {
        // A valid digest alone cannot establish the self-relocating PE contract.
        let pe = usize::try_from(crate::axloader::read_u32(&loader, 0x3c)?)?;
        let mut image = loader.clone();
        image
            .get_mut(pe + 48..pe + 56)
            .context("missing PE32+ ImageBase")?
            .copy_from_slice(&0x40_0000u64.to_le_bytes());
        let sha = format!("{:x}", Sha256::digest(&image));
        let response = upload(&client, port, &image, &sha, "qemu-ota").await?;
        ensure!(
            response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY
                && response.json::<Value>().await?["code"] == "invalid_ota_image",
            "expected rejection of a nonzero ImageBase before staging the trial"
        );
    }
    let mut short = TcpStream::connect(format!("127.0.0.1:{port}"))?;
    short.write_all(
        format!(
            "PUT /api/v1/ota/image HTTP/1.1\r\nHost: localhost\r\nX-Boot-Epoch: {}\r\n{}: \
             {}\r\nContent-Length: 10000\r\nX-Image-Sha256: {}\r\n\r\nhello",
            epoch(&client, port).await?,
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
            "0".repeat(64)
        )
        .as_bytes(),
    )?;
    short.shutdown(Shutdown::Write)?;
    let (code, error) = read_http_json_response(&mut short)?;
    ensure!(
        code == 422 && error["code"] == "image_receive_failed",
        "short OTA upload did not reach the receive failure path: {code} {error}"
    );
    drop(short);
    status(&qemu, &client, port, root, |value| {
        value["active_slot"] == "b"
            && value["pending_update_id"].is_null()
            && value["last_failure_reason"] == "short_image_upload"
    })
    .await?;

    let before_epoch = epoch(&client, port).await?;
    let staged = upload(
        &client,
        port,
        &old_loader,
        &digest,
        "qemu-ota-response-write-failure",
    )
    .await;
    ensure!(
        staged.is_err(),
        "OTA response write failure was not injected"
    );
    let trial = status(&qemu, &client, port, root, |value| {
        value["trial"] == true && value["running_slot"] == "a" && value["running_sha256"] == digest
    })
    .await?;
    ensure!(
        epoch(&client, port).await? != before_epoch
            && fs::read_to_string(root.join("ota-qemu.log"))?
                .contains("loader_ota_response_write_failure_injected"),
        "committed OTA did not reboot after its response write failed"
    );
    let id = trial["pending_update_id"]
        .as_str()
        .context("missing update ID")?
        .to_owned();
    // A killed trial retains its attempted record on the *same* FAT image.
    drop(qemu);
    qemu = start_qemu(profile, &firmware, root, port)?;
    let rolled = status(&qemu, &client, port, root, |value| {
        value["last_outcome"] == "rolled_back" && value["running_slot"] == "b"
    })
    .await?;
    ensure!(
        rolled["active_slot"] == "b"
            && rolled["pending_update_id"].is_null()
            && rolled["last_update_id"] == id,
        "wrong rollback: {rolled}"
    );

    let staged = upload(&client, port, &old_loader, &digest, "qemu-ota").await?;
    ensure!(
        staged.status() == reqwest::StatusCode::ACCEPTED,
        "second OTA upload failed"
    );
    let id = staged.json::<Value>().await?["update_id"]
        .as_str()
        .context("missing second ID")?
        .to_owned();
    status(&qemu, &client, port, root, |value| {
        value["pending_update_id"] == id && value["running_slot"] == "a"
    })
    .await?;
    let confirmed = client
        .post(format!("http://127.0.0.1:{port}/api/v1/ota/confirm"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch(&client, port).await?)
        .json(&serde_json::json!({"update_id": id}))
        .send()
        .await?;
    ensure!(
        confirmed.status().is_success(),
        "second confirmation failed"
    );
    drop(qemu);
    let qemu = start_qemu(profile, &firmware, root, port)?;
    let stable = status(&qemu, &client, port, root, |value| {
        value["active_slot"] == "a"
            && value["running_slot"] == "a"
            && value["pending_update_id"].is_null()
    })
    .await?;
    ensure!(
        stable["last_outcome"] == "confirmed",
        "confirmed state not persistent: {stable}"
    );
    println!(
        "axloader OTA QEMU: real FAT direct upload, bad SHA, short body, trial reset rollback, \
         and confirmation persistence passed"
    );
    drop(qemu);
    // A complete inactive-slot file without a new record must not be started.
    let mut uncommitted = loader.clone();
    uncommitted.push(0x42);
    println!("axloader OTA QEMU: checking complete but uncommitted inactive slot");
    fs::write(root.join("UNCOMMITTED.EFI"), &uncommitted)?;
    write_esp_file(&disk, "EFI/AXLOADER/B.EFI", &uncommitted)?;
    let qemu = start_qemu(profile, &firmware, root, port)?;
    status(&qemu, &client, port, root, |value| {
        value["running_slot"] == "a"
            && value["active_slot"] == "a"
            && value["pending_update_id"].is_null()
    })
    .await?;
    drop(qemu);
    // A valid pending record pointing at a file which cannot be loaded must
    // be committed as a failed trial before returning to the stable slot.
    println!("axloader OTA QEMU: checking unloadable pending trial");
    stage_unloadable_trial(root, &disk)?;
    let qemu = start_qemu(profile, &firmware, root, port)?;
    let failed = status(&qemu, &client, port, root, |value| {
        value["running_slot"] == "a"
            && value["active_slot"] == "a"
            && value["pending_update_id"].is_null()
            && value["last_outcome"] == "failed"
    })
    .await?;
    ensure!(
        failed["last_failure_reason"] == "trial_image_load_or_digest_failed",
        "unloadable EFI trial did not record the cause: {failed}"
    );
    drop(qemu);
    let qemu = start_qemu(profile, &firmware, root, port)?;
    status(&qemu, &client, port, root, |value| {
        value["running_slot"] == "a"
    })
    .await?;
    server_assignment(&qemu, &client, port, root, &loader).await?;
    drop(qemu);
    println!("axloader OTA QEMU: assigned v7 trial boot and confirmation passed");
    Ok(())
}

fn prepare_firmware(
    profile: QemuProfile,
    source: &OvmfFirmware,
    root: &Path,
) -> anyhow::Result<OvmfFirmware> {
    let flash_size = match profile.firmware_arch {
        Arch::LoongArch64 => Some(16 * 1024 * 1024),
        Arch::Riscv64 => Some(32 * 1024 * 1024),
        _ => None,
    };
    // Create writable files instead of inheriting the template's permissions.
    let copy_flash = |path: &Path, name: &str| -> anyhow::Result<PathBuf> {
        let destination = root.join(name);
        let mut file = fs::File::create(&destination)?;
        let size = std::io::copy(&mut fs::File::open(path)?, &mut file)?;
        if let Some(target) = flash_size
            && size < target
        {
            file.set_len(target)?;
        }
        Ok(destination)
    };
    let code = if flash_size.is_some() {
        copy_flash(source.code(), "code.fd")?
    } else {
        source.code().to_path_buf()
    };
    let vars = copy_flash(source.vars(), "vars.fd")?;
    OvmfFirmware::from_paths(code, vars)
}

fn create_esp_image(profile: QemuProfile, root: &Path, disk_path: &Path) -> anyhow::Result<()> {
    const ESP_SIZE: u64 = 128 * 1024 * 1024;
    let mut disk = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(disk_path)
        .context("failed to create ESP image")?;
    disk.set_len(ESP_SIZE)?;
    disk.seek(SeekFrom::Start(0))?;
    format_volume(
        &mut fatfs::StdIoWrapper::new(&mut disk),
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .volume_label(*b"OSTOOLBOOT "),
    )
    .context("failed to format ESP image")?;
    disk.seek(SeekFrom::Start(0))?;
    let fs = FileSystem::new(&mut disk, FsOptions::new()).context("failed to open ESP image")?;
    {
        let root_dir = fs.root_dir();
        root_dir.create_dir("EFI")?;
        root_dir.create_dir("EFI/BOOT")?;
        root_dir.create_dir("EFI/AXLOADER")?;
        copy_into_fat(
            &fs,
            &format!("EFI/BOOT/{}", profile.boot_filename),
            &fs::read(root.join(profile.boot_filename))?,
        )?;
        for name in ["A.EFI", "B.EFI", "STATE0.BIN", "STATE1.BIN"] {
            copy_into_fat(
                &fs,
                &format!("EFI/AXLOADER/{name}"),
                &fs::read(root.join(name))?,
            )?;
        }
    }
    fs.unmount().context("failed to unmount ESP image")?;
    disk.sync_all().context("failed to sync ESP image")
}

fn copy_into_fat(
    fs: &FileSystem<fatfs::StdIoWrapper<&mut fs::File>>,
    path: &str,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let mut file = fs.root_dir().create_file(path)?;
    file.truncate()?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn write_esp_file(disk_path: &Path, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let mut disk = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let fs = FileSystem::new(&mut disk, FsOptions::new()).context("failed to open ESP image")?;
    copy_into_fat(&fs, path, bytes)?;
    fs.unmount().context("failed to unmount ESP image")?;
    disk.sync_all().context("failed to sync ESP image")
}

fn read_esp_file(disk_path: &Path, path: &str) -> anyhow::Result<Vec<u8>> {
    let mut disk = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let fs = FileSystem::new(&mut disk, FsOptions::new()).context("failed to open ESP image")?;
    let mut bytes = Vec::new();
    {
        let root = fs.root_dir();
        root.open_file(path)?.read_to_end(&mut bytes)?;
    }
    fs.unmount().context("failed to unmount ESP image")?;
    Ok(bytes)
}

fn stage_unloadable_trial(root: &Path, disk_path: &Path) -> anyhow::Result<()> {
    let invalid = vec![0x55; 4096];
    write_esp_file(disk_path, "EFI/AXLOADER/B.EFI", &invalid)?;
    let records = [root.join("STATE0.BIN"), root.join("STATE1.BIN")];
    for (index, path) in records.iter().enumerate() {
        fs::write(
            path,
            read_esp_file(disk_path, &format!("EFI/AXLOADER/STATE{index}.BIN"))?,
        )?;
    }
    let records = [fs::read(&records[0])?, fs::read(&records[1])?];
    ensure!(
        records.iter().all(|record| record.len() == 256),
        "invalid OTA record"
    );
    let generation = |record: &[u8]| u64::from_le_bytes(record[8..16].try_into().unwrap());
    let latest = usize::from(generation(&records[1]) > generation(&records[0]));
    let mut next = records[latest].clone();
    ensure!(next[16] == 0 && next[17] == 0xff, "expected stable A slot");
    let next_generation = generation(&next)
        .checked_add(1)
        .context("OTA generation overflow")?;
    next[8..16].copy_from_slice(&next_generation.to_le_bytes());
    next[17] = 1;
    next[18] = 0;
    next[19] = 0;
    next[52..84].copy_from_slice(&Sha256::digest(&invalid));
    next[84..120].copy_from_slice(b"01234567-89ab-cdef-0123-456789abcdef");
    next[120] = 0;
    let checksum = Sha256::digest(&next[..224]);
    next[224..256].copy_from_slice(&checksum);
    let target = 1 - latest;
    let staged = root.join(format!("STAGE{target}.BIN"));
    fs::write(&staged, next)?;
    write_esp_file(
        disk_path,
        &format!("EFI/AXLOADER/STATE{target}.BIN"),
        &fs::read(staged)?,
    )
}

async fn server_assignment(
    qemu: &QemuChild,
    client: &reqwest::Client,
    port: u16,
    root: &Path,
    image: &[u8],
) -> anyhow::Result<()> {
    const ID: &str = "01234567-89ab-cdef-0123-456789abcdef";
    let digest = format!("{:x}", Sha256::digest(image));
    let before_epoch = epoch(client, port).await?;
    let response = client
        .put(format!("http://127.0.0.1:{port}/api/v1/ota/image"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &before_epoch)
        .header("X-Image-Sha256", digest.clone())
        .header("X-Update-Source", "server")
        .header("X-Update-Id", ID)
        .body(image.to_vec())
        .send()
        .await;
    if let Ok(response) = response {
        ensure!(
            response.status() == reqwest::StatusCode::ACCEPTED,
            "assigned upload failed: {}",
            response.status()
        );
    }
    status(qemu, client, port, root, |value| {
        value["pending_update_id"] == ID
            && value["running_slot"] == "b"
            && value["trial"] == true
            && value["running_sha256"] == digest
    })
    .await?;
    ensure!(
        epoch(client, port).await? != before_epoch
            && fs::read_to_string(root.join("ota-qemu.log"))?
                .contains("loader_ota_response_reset_injected"),
        "committed OTA did not reboot after its response connection was reset"
    );
    let response = client
        .post(format!("http://127.0.0.1:{port}/api/v1/ota/confirm"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch(client, port).await?)
        .header("X-Update-Source", "server")
        .json(&serde_json::json!({"update_id": ID}))
        .send()
        .await?;
    ensure!(
        response.status().is_success(),
        "assigned confirmation failed: {}",
        response.status()
    );
    status(qemu, client, port, root, |value| {
        value["running_slot"] == "b" && value["active_slot"] == "b" && value["source"] == "server"
    })
    .await?;
    Ok(())
}

fn elf_u16(image: &[u8], offset: usize) -> anyhow::Result<u16> {
    let bytes = image
        .get(offset..offset + 2)
        .context("ELF u16 field is outside the image")?;
    Ok(u16::from_le_bytes(bytes.try_into()?))
}

fn elf_u32(image: &[u8], offset: usize) -> anyhow::Result<u32> {
    let bytes = image
        .get(offset..offset + 4)
        .context("ELF u32 field is outside the image")?;
    Ok(u32::from_le_bytes(bytes.try_into()?))
}

fn elf_u64(image: &[u8], offset: usize) -> anyhow::Result<u64> {
    let bytes = image
        .get(offset..offset + 8)
        .context("ELF u64 field is outside the image")?;
    Ok(u64::from_le_bytes(bytes.try_into()?))
}

fn write_elf_u16(image: &mut [u8], offset: usize, value: u16) -> anyhow::Result<()> {
    image
        .get_mut(offset..offset + 2)
        .context("ELF u16 field is outside the image")?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_elf_u32(image: &mut [u8], offset: usize, value: u32) -> anyhow::Result<()> {
    image
        .get_mut(offset..offset + 4)
        .context("ELF u32 field is outside the image")?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_elf_u64(image: &mut [u8], offset: usize, value: u64) -> anyhow::Result<()> {
    image
        .get_mut(offset..offset + 8)
        .context("ELF u64 field is outside the image")?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn invalid_elf_cases(kernel: &[u8]) -> anyhow::Result<Vec<(&'static str, Vec<u8>, &'static str)>> {
    let mut wrong_machine = kernel.to_vec();
    let original_machine = elf_u16(kernel, 18)?;
    let wrong_machine_value = if original_machine == u16::MAX {
        u16::MAX - 1
    } else {
        u16::MAX
    };
    write_elf_u16(&mut wrong_machine, 18, wrong_machine_value)?;

    let mut missing_entry = kernel.to_vec();
    write_elf_u16(&mut missing_entry, 60, 0)?;

    let mut non_executable = kernel.to_vec();
    let program_offset = usize::try_from(elf_u64(kernel, 32)?)?;
    let program_entry_size = usize::from(elf_u16(kernel, 54)?);
    let program_count = usize::from(elf_u16(kernel, 56)?);
    let mut found_load = false;
    for index in 0..program_count {
        let offset = program_offset
            .checked_add(
                index
                    .checked_mul(program_entry_size)
                    .context("ELF header overflow")?,
            )
            .context("ELF header overflow")?;
        if elf_u32(kernel, offset)? == 1 {
            let flags = elf_u32(kernel, offset + 4)?;
            // Preserve read/write permissions so relocation targets stay valid.
            write_elf_u32(&mut non_executable, offset + 4, flags & !1)?;
            found_load = true;
        }
    }
    ensure!(found_load, "valid ELF has no PT_LOAD segment");

    let mut bad_segment = kernel.to_vec();
    let first_load = (0..program_count).find_map(|index| {
        let offset = program_offset + index * program_entry_size;
        (elf_u32(kernel, offset).ok() == Some(1)).then_some(offset)
    });
    let first_load = first_load.context("valid ELF has no first PT_LOAD segment")?;
    let memory_size = elf_u64(kernel, first_load + 40)?;
    write_elf_u64(
        &mut bad_segment,
        first_load + 32,
        memory_size.saturating_add(1),
    )?;

    Ok(vec![
        ("machine", wrong_machine, "elf_machine_mismatch"),
        ("missing-entry", missing_entry, "efi_entry_missing"),
        (
            "entry-not-executable",
            non_executable,
            "efi_entry_not_executable",
        ),
        ("bad-segment", bad_segment, "invalid_elf"),
    ])
}

async fn expect_injected_start_failures(
    qemu: &QemuChild,
    client: &reqwest::Client,
    port: u16,
    root: &Path,
    boot_id: &str,
    binding_id: &str,
) -> anyhow::Result<()> {
    let log_offset = fs::read(root.join("ota-qemu.log"))?.len();
    let epoch = epoch(client, port).await?;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))?;
    stream.write_all(
        format!(
            "POST /api/v1/boot/jobs/{boot_id}/start HTTP/1.1\r\nHost: localhost\r\nConnection: \
             close\r\n{}: {}\r\nX-Boot-Epoch: {epoch}\r\nX-Serial-Binding: \
             {binding_id}\r\nContent-Length: 0\r\n\r\n",
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .as_bytes(),
    )?;
    let _ = stream.shutdown(Shutdown::Write);
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = fs::read(root.join("ota-qemu.log"))?;
        let recent = log.get(log_offset..).unwrap_or_default();
        ensure!(
            !String::from_utf8_lossy(recent).contains("elf_loaded:"),
            "injected 202 write failure handed off the kernel"
        );
        if String::from_utf8_lossy(recent).contains("loader_http_error:") {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "injected 202 write failure did not reach the error path"
        );
        qemu.ensure_running(root)?;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let job: Value = client
        .get(format!(
            "http://127.0.0.1:{port}/api/v1/boot/jobs/{boot_id}"
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        job["phase"] == "ready" && job["kernel_received"] == true,
        "failed 202 write changed the ready transaction: {job}"
    );

    for (marker, expected) in [
        ("loader_http_response_reset_injected", "ABORTED"),
        ("loader_http_no_ack_injected", "TIMEOUT"),
        ("loader_http_lease_loss_injected", "ABORTED"),
    ] {
        let log_offset = fs::read(root.join("ota-qemu.log"))?.len();
        let response = client
            .post(format!(
                "http://127.0.0.1:{port}/api/v1/boot/jobs/{boot_id}/start"
            ))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .header("X-Serial-Binding", binding_id)
            .send()
            .await;
        // The host may receive a response before the guest sees its ACK.
        // Neither outcome authorizes handoff before the transport confirms it.
        if let Ok(response) = response {
            let _ = response.bytes().await;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = fs::read(root.join("ota-qemu.log"))?;
            let recent = String::from_utf8_lossy(log.get(log_offset..).unwrap_or_default());
            ensure!(
                !recent.contains("elf_loaded:"),
                "an unconfirmed response handed off the kernel"
            );
            if let Some((_, failure)) = recent.split_once("loader_http_response_failed:")
                && failure.contains('\n')
            {
                ensure!(
                    recent.contains(marker)
                        && failure
                            .lines()
                            .next()
                            .is_some_and(|line| line.contains(expected)),
                    "unexpected failure for {marker}: {recent}"
                );
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "{marker} did not reach the error path: {recent}"
            );
            qemu.ensure_running(root)?;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if marker == "loader_http_lease_loss_injected" {
            status(qemu, client, port, root, |_| true).await?;
        }
        let status: Value = client
            .get(format!(
                "http://127.0.0.1:{port}/api/v1/boot/jobs/{boot_id}"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            status["phase"] == "ready" && status["kernel_received"] == true,
            "{marker} changed the ready transaction: {status}"
        );
    }
    println!(
        "axloader QEMU: failed 202 write, reset, missing ACK and lease loss preserve the \
         retryable job"
    );
    Ok(())
}

fn read_http_json_response(stream: &mut TcpStream) -> anyhow::Result<(u16, Value)> {
    const READ_TIMEOUT: Duration = Duration::from_secs(10);

    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .context("failed to set raw HTTP response read timeout")?;
    let mut response = Vec::new();
    if let Err(error) = stream.read_to_end(&mut response) {
        let preview_len = response.len().min(4096);
        let preview = String::from_utf8_lossy(&response[..preview_len]);
        bail!(
            "failed to read raw HTTP response within {}s: {error}; received {} bytes: {preview:?}",
            READ_TIMEOUT.as_secs(),
            response.len(),
        );
    }
    let header_end = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .with_context(|| {
            let preview_len = response.len().min(4096);
            let preview = String::from_utf8_lossy(&response[..preview_len]);
            format!(
                "raw HTTP response has no header terminator; received {} bytes: {preview:?}",
                response.len(),
            )
        })?;
    let head = std::str::from_utf8(&response[..header_end])
        .context("raw HTTP response header is not UTF-8")?;
    let status = head
        .lines()
        .next()
        .context("raw HTTP response has no status line")?
        .split_ascii_whitespace()
        .nth(1)
        .context("raw HTTP response has no status code")?
        .parse::<u16>()
        .context("raw HTTP response status is not numeric")?;
    let body = serde_json::from_slice(&response[header_end + 4..])
        .context("raw HTTP response body is not JSON")?;
    Ok((status, body))
}

async fn elf_rejection_matrix(
    client: &reqwest::Client,
    port: u16,
    epoch: &str,
    binding_id: &str,
    kernel: &[u8],
) -> anyhow::Result<()> {
    let base = format!("http://127.0.0.1:{port}/api/v1/boot/jobs");
    let mismatch_id = "qemu-length-mismatch";
    let mismatch_digest = format!("{:x}", Sha256::digest(kernel));
    let mismatch_manifest = serde_json::json!({
        "boot_id": mismatch_id,
        "kernel": {"size": kernel.len(), "sha256": mismatch_digest.clone()},
    });
    let response = client
        .post(&base)
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .json(&mismatch_manifest)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::CREATED,
        "length mismatch manifest was rejected"
    );
    let response = client
        .put(format!("{base}/{mismatch_id}/kernel"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .header("X-Image-Sha256", mismatch_digest)
        .body(vec![0])
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "complete length mismatch upload did not return 422"
    );
    let error: Value = response.json().await?;
    ensure!(
        error["code"] == "image_size_mismatch",
        "complete length mismatch upload returned the wrong error: {error}"
    );
    let failed: Value = client
        .get(format!("{base}/{mismatch_id}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        failed["phase"] == "failed"
            && failed["kernel_received"] == false
            && failed["last_error"]["code"] == "image_size_mismatch",
        "complete length mismatch failed status is incomplete: {failed}"
    );
    let replay_start = client
        .post(format!("{base}/{mismatch_id}/start"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .header("X-Serial-Binding", binding_id)
        .send()
        .await?;
    ensure!(
        replay_start.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "complete length mismatch did not reject start"
    );
    let error: Value = replay_start.json().await?;
    ensure!(error["code"] == "image_size_mismatch");
    let deleted = client
        .delete(format!("{base}/{mismatch_id}"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .send()
        .await?;
    ensure!(
        deleted.status() == reqwest::StatusCode::NO_CONTENT,
        "complete length mismatch transaction could not be deleted"
    );

    let short_id = "qemu-short-upload";
    let short_digest = format!("{:x}", Sha256::digest(kernel));
    let short_manifest = serde_json::json!({
        "boot_id": short_id,
        "kernel": {"size": kernel.len(), "sha256": short_digest.clone()},
    });
    let response = client
        .post(&base)
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .json(&short_manifest)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::CREATED,
        "short upload manifest was rejected"
    );
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))?;
    stream.write_all(
        format!(
            "PUT /api/v1/boot/jobs/{short_id}/kernel HTTP/1.1\r\nHost: localhost\r\nConnection: \
             close\r\n{}: {}\r\nX-Boot-Epoch: {epoch}\r\nX-Image-Sha256: \
             {short_digest}\r\nContent-Length: {}\r\n\r\n",
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
            kernel.len(),
        )
        .as_bytes(),
    )?;
    stream.write_all(&kernel[..1])?;
    let _ = stream.shutdown(Shutdown::Write);
    let (status, error) = read_http_json_response(&mut stream)?;
    ensure!(
        status == 422 && error["code"] == "image_size_mismatch",
        "short upload did not return 422 image_size_mismatch: {error}"
    );
    let failed: Value = client
        .get(format!("{base}/{short_id}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        failed["phase"] == "failed"
            && failed["kernel_received"] == false
            && failed["last_error"]["code"] == "image_size_mismatch",
        "short upload failed status is incomplete: {failed}"
    );
    let replay_start = client
        .post(format!("{base}/{short_id}/start"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .header("X-Serial-Binding", binding_id)
        .send()
        .await?;
    ensure!(
        replay_start.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "short upload failed transaction did not reject start"
    );
    let error: Value = replay_start.json().await?;
    ensure!(error["code"] == "image_size_mismatch");
    let deleted = client
        .delete(format!("{base}/{short_id}"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
        .send()
        .await?;
    ensure!(
        deleted.status() == reqwest::StatusCode::NO_CONTENT,
        "short upload failed transaction could not be deleted"
    );

    expect_start_rejections(client, &base, epoch, binding_id, invalid_elf_cases(kernel)?).await
}

async fn expect_start_rejections(
    client: &reqwest::Client,
    base: &str,
    epoch: &str,
    binding_id: &str,
    cases: Vec<(&str, Vec<u8>, &str)>,
) -> anyhow::Result<()> {
    for (name, image, expected_code) in cases {
        let boot_id = format!("qemu-invalid-{name}");
        let digest = format!("{:x}", Sha256::digest(&image));
        let manifest = serde_json::json!({
            "boot_id": boot_id.clone(),
            "kernel": {"size": image.len(), "sha256": digest.clone()},
        });
        let response = client
            .post(base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            response.status() == reqwest::StatusCode::CREATED,
            "{name} test manifest was rejected before execution"
        );
        let response = client
            .put(format!("{base}/{boot_id}/kernel"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .header("X-Image-Sha256", &digest)
            .body(image.clone())
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "{name} test upload failed before device validation"
        );

        let start = client
            .post(format!("{base}/{boot_id}/start"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .header("X-Serial-Binding", binding_id)
            .send()
            .await?;
        ensure!(
            start.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "{name} test did not fail with 422"
        );
        let error: Value = start.json().await?;
        ensure!(
            error["code"] == expected_code,
            "{name} returned the wrong error: {error}"
        );

        let failed: Value = client
            .get(format!("{base}/{boot_id}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            failed["phase"] == "failed"
                && failed["last_error"]["code"] == expected_code
                && failed["kernel_received"] == false,
            "{name} failed status is incomplete: {failed}"
        );

        let replay_put = client
            .put(format!("{base}/{boot_id}/kernel"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .body(vec![0])
            .send()
            .await?;
        ensure!(
            replay_put.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "{name} failed PUT did not replay its first error"
        );
        let error: Value = replay_put.json().await?;
        ensure!(error["code"] == expected_code);

        let replay_start = client
            .post(format!("{base}/{boot_id}/start"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .header("X-Serial-Binding", binding_id)
            .send()
            .await?;
        ensure!(
            replay_start.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "{name} failed start did not replay its first error"
        );
        let error: Value = replay_start.json().await?;
        ensure!(error["code"] == expected_code);

        let deleted = client
            .delete(format!("{base}/{boot_id}"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", epoch)
            .send()
            .await?;
        ensure!(
            deleted.status() == reqwest::StatusCode::NO_CONTENT,
            "{name} failed transaction could not be deleted"
        );
    }
    Ok(())
}

// Mark one otherwise free page inside the 1 GiB virt guest. Only the replacement
// tree describes this no-map interval, so firmware fallback cannot satisfy the test.
const DTB_PAGE: u64 = 0x9800_0000;

async fn riscv_boot_tree(profile: QemuProfile, root: &Path) -> anyhow::Result<Vec<u8>> {
    use fdt_edit::{Fdt, Node, Property};
    let mut command = tokio::process::Command::new(profile.qemu_executable());
    command.current_dir(root).args([
        "-machine",
        &format!("{},dumpdtb=virt.dtb", profile.machine),
        "-cpu",
        profile.cpu,
        "-m",
        profile.default_memory,
        "-smp",
        profile.default_cpus,
        "-display",
        "none",
        "-nic",
        "none",
    ]);
    crate::support::process::run_process(&mut command, 30, "dump RISC-V virt device tree").await?;
    let mut tree = Fdt::from_bytes(&fs::read(root.join("virt.dtb"))?)
        .map_err(|error| anyhow::anyhow!("invalid virt DTB: {error:?}"))?;
    let reserved = tree.get_by_path_id("/reserved-memory").unwrap_or_else(|| {
        let mut node = Node::new("reserved-memory");
        for name in ["#address-cells", "#size-cells"] {
            node.set_property(Property::new(name, 2u32.to_be_bytes().to_vec()));
        }
        node.set_property(Property::new("ranges", vec![]));
        tree.add_node(tree.root_id(), node)
    });
    let mut page = Node::new(&format!("test@{DTB_PAGE:x}"));
    // Boot at the receiver's limit with one EFI claim and 127 exclusions
    // outside guest RAM. All 128 must survive through kernel takeover.
    let mut reg = [DTB_PAGE.to_be_bytes(), 4096u64.to_be_bytes()].concat();
    for index in 0..127u64 {
        reg.extend_from_slice(&(0x1_0000_0000 + index * 8192).to_be_bytes());
        reg.extend_from_slice(&4096u64.to_be_bytes());
    }
    page.set_property(Property::new("reg", reg));
    page.set_property(Property::new("no-map", vec![]));
    tree.add_node(reserved, page);
    Ok(tree.encode().as_ref().to_vec())
}

// Each isolated RAM page adds two boundaries. An exclusion above RAM
// adds one entry, so both parities can reach the exact admission limit.
fn handoff_tree(virt: &[u8], extra: u64) -> anyhow::Result<Vec<u8>> {
    use fdt_edit::{Fdt, MemoryReservation, Property};
    let mut tree =
        Fdt::from_bytes(virt).map_err(|error| anyhow::anyhow!("invalid virt tree: {error:?}"))?;
    let page = tree
        .get_by_path_id(&format!("/reserved-memory/test@{DTB_PAGE:x}"))
        .context("missing test reservation")?;
    let mut reg = [DTB_PAGE.to_be_bytes(), 4096u64.to_be_bytes()].concat();
    if extra % 2 == 1 {
        reg.extend_from_slice(&0x1_0000_0000u64.to_be_bytes());
        reg.extend_from_slice(&4096u64.to_be_bytes());
    }
    tree.node_mut(page)
        .unwrap()
        .set_property(Property::new("reg", reg));
    for i in 1..=extra / 2 {
        tree.memory_reservations.push(MemoryReservation {
            address: DTB_PAGE + i * 8192,
            size: 4096,
        });
    }
    Ok(tree.encode().as_ref().to_vec())
}

// The firmware's own descriptor count varies across EDK2 versions. Find
// the last accepted layout through the normal upload path, then load the
// real kernel in the same guest. No test hook changes the receiver limit.
async fn check_handoff_capacity(
    client: &reqwest::Client,
    base: &str,
    epoch: &str,
    binding: &str,
    kernel: &[u8],
    virt: &[u8],
    root: &Path,
) -> anyhow::Result<()> {
    let request = |r: reqwest::RequestBuilder| {
        r.header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", epoch)
    };
    let id = "handoff-capacity";
    let job = format!("{base}/{id}");
    let digest = format!("{:x}", Sha256::digest(kernel));
    let (mut low, mut high) = (0, 513);
    let log = root.join("ota-qemu.log");
    let upload_offset = loop {
        let final_probe = high - low == 1;
        let extra = (low + high) / 2;
        let tree = handoff_tree(virt, extra)?;
        let sha = format!("{:x}", Sha256::digest(&tree));
        let manifest = serde_json::json!({
            "boot_id": id,
            "kernel": {"size": kernel.len(), "sha256": digest},
            "dtb": {"size": tree.len(), "sha256": sha},
        });
        request(client.post(base))
            .json(&manifest)
            .send()
            .await?
            .error_for_status()?;
        let offset = fs::metadata(&log)?.len() as usize;
        let put = request(client.put(format!("{job}/dtb")))
            .header("X-Image-Sha256", sha)
            .body(tree)
            .send()
            .await?;
        let status = put.status().as_u16();
        let body: Value = put.json().await?;
        if status == 200 && body["dtb_received"] == true {
            if final_probe {
                break offset;
            }
            low = extra;
        } else {
            ensure!(
                !final_probe && status == 422 && body["code"] == "dtb_prepare_failed",
                "unexpected DTB result at {extra}: {status} {body}"
            );
            high = extra;
        }
        request(client.delete(&job))
            .send()
            .await?
            .error_for_status()?;
    };
    let ready: Value = request(client.put(format!("{job}/kernel")))
        .header("X-Image-Sha256", digest)
        .body(kernel.to_vec())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        ready["phase"] == "ready"
            && ready["kernel_received"] == true
            && ready["dtb_received"] == true,
        "boundary job not ready: {ready}"
    );
    let offset = fs::metadata(&log)?.len() as usize;
    let start = request(client.post(format!("{job}/start")))
        .header("X-Serial-Binding", binding)
        .send()
        .await?;
    let status = start.status().as_u16();
    let error: Value = start.json().await?;
    ensure!(
        status == 422 && error["code"] == "dtb_prepare_failed",
        "expected post-load capacity rejection at {low}: {status} {error}"
    );
    let failed: Value = client
        .get(&job)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        failed["phase"] == "failed"
            && failed["kernel_received"] == false
            && failed["dtb_received"] == false,
        "unexpected failed job status: {failed}"
    );
    let data = fs::read(log)?;
    // Earlier probes reuse the same pages. Only the final upload owns
    // the claims that must be released after this start request.
    let upload = String::from_utf8_lossy(&data[upload_offset..offset]);
    let recent = String::from_utf8_lossy(&data[offset..]);
    check_dtb_rollback(&upload, &recent)?;
    request(client.delete(&job))
        .send()
        .await?
        .error_for_status()?;
    println!(
        "axloader QEMU: post-load capacity rejection and rollback passed ({low} extra entries)"
    );
    Ok(())
}

fn check_dtb_rollback(upload: &str, recent: &str) -> anyhow::Result<()> {
    let mut held = BTreeSet::new();
    for range in upload
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix("loader_fdt_page: held "))
    {
        ensure!(held.insert(range), "duplicate DTB claim: {range}");
    }
    let first = format!("{DTB_PAGE:#x}..{:#x}", DTB_PAGE + 4096);
    ensure!(
        held.contains(first.as_str()) && held.len() > 1,
        "missing boundary DTB claims"
    );
    let installed = format!("loader_fdt_installed: source=http claims={}", held.len());
    ensure!(
        upload.lines().any(|line| line.trim_end() == installed),
        "incomplete DTB claim trace"
    );
    if let Some(error) = recent
        .lines()
        .find(|line| line.contains("loader_fdt_free_failed"))
    {
        bail!("DTB rollback failed: {error}");
    }
    let mut lines = recent.lines().map(str::trim_end);
    for marker in ["loader_fdt_capacity_exceeded", "loader_fdt_restored"] {
        ensure!(
            lines.any(|line| line == marker),
            "missing post-load rollback event: {marker}"
        );
    }
    for range in lines.filter_map(|line| line.strip_prefix("loader_fdt_page: free ")) {
        ensure!(
            held.remove(range),
            "unexpected or duplicate DTB release: {range}"
        );
    }
    ensure!(held.is_empty(), "DTB claims not released: {held:?}");
    Ok(())
}

// Use holes outside guest RAM so the EFI allocation count stays zero
// while the receiver's merged exclusion count crosses its limit.
async fn check_external_trees(
    client: &reqwest::Client,
    port: u16,
    virt: &[u8],
) -> anyhow::Result<Vec<u8>> {
    use fdt_edit::{Fdt, Property};

    let mut tree =
        Fdt::from_bytes(virt).map_err(|e| anyhow::anyhow!("invalid test tree: {e:?}"))?;
    let page = tree
        .get_by_path_id(&format!("/reserved-memory/test@{DTB_PAGE:x}"))
        .context("missing test reservation")?;
    let mut reg = Vec::new();
    let mut cases = Vec::new();
    for index in 0..129u64 {
        reg.extend_from_slice(&(0x1_0000_0000 + index * 8192).to_be_bytes());
        reg.extend_from_slice(&4096u64.to_be_bytes());
        if index >= 127 {
            tree.node_mut(page)
                .unwrap()
                .set_property(Property::new("reg", reg.clone()));
            cases.push((
                if index == 127 { "limit" } else { "over-limit" },
                tree.encode(),
                index == 127,
            ));
        }
    }
    let firmware_tree = tree.encode().as_ref().to_vec();
    // A late tuple bridges two of the first 129 disjoint regions.
    reg.extend_from_slice(&0x1_0000_1000u64.to_be_bytes());
    reg.extend_from_slice(&4096u64.to_be_bytes());
    tree.node_mut(page)
        .unwrap()
        .set_property(Property::new("reg", reg));
    cases.push(("merged", tree.encode(), true));

    let chosen = tree
        .get_by_path_id("/chosen")
        .context("missing virt chosen node")?;
    for (key, address) in [
        ("linux,initrd-start", 0x9000_0000u64),
        ("linux,initrd-end", 0x9100_0000),
    ] {
        tree.node_mut(chosen)
            .unwrap()
            .set_property(Property::new(key, address.to_be_bytes().to_vec()));
        cases.push((key, tree.encode(), false));
        if key == "linux,initrd-end" {
            tree.node_mut(chosen)
                .unwrap()
                .remove_property("linux,initrd-start");
            cases.push(("end-only", tree.encode(), false));
        }
    }
    // Ordinary reservations fragment RAM without consuming any no-map slots.
    // The covering tuple also proves this RAM is actually claimable on virt.
    tree.node_mut(chosen)
        .unwrap()
        .remove_property("linux,initrd-end");
    tree.node_mut(page).unwrap().remove_property("no-map");
    let mut fragments = Vec::new();
    for i in 0..513 {
        fragments.extend_from_slice(&(DTB_PAGE + i * 8192).to_be_bytes());
        fragments.extend_from_slice(&4096u64.to_be_bytes());
        if i == 260 {
            tree.node_mut(page)
                .unwrap()
                .set_property(Property::new("reg", fragments.clone()));
            cases.push(("fragmented-ram", tree.encode(), false));
        }
    }
    fragments.extend_from_slice(&DTB_PAGE.to_be_bytes());
    fragments.extend_from_slice(&(512u64 * 8192 + 4096).to_be_bytes());
    tree.node_mut(page)
        .unwrap()
        .set_property(Property::new("reg", fragments));
    cases.push(("late-cover", tree.encode(), true));

    let epoch = epoch(client, port).await?;
    let base = format!("http://127.0.0.1:{port}/api/v1/boot/jobs");
    let request = |r: reqwest::RequestBuilder| {
        r.header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &epoch)
    };
    let mut failures = Vec::new();
    for (case, tree, accept) in cases {
        let bytes: &[u8] = tree.as_ref();
        let digest = format!("{:x}", Sha256::digest(bytes));
        let image = serde_json::json!({"size": bytes.len(), "sha256": digest});
        let manifest = serde_json::json!({"boot_id": "tree-check", "kernel": image, "dtb": image});
        request(client.post(&base))
            .json(&manifest)
            .send()
            .await?
            .error_for_status()?;
        let job = format!("{base}/tree-check");
        let response = request(client.put(format!("{job}/dtb")))
            .header("X-Image-Sha256", digest)
            .body(bytes.to_vec())
            .send()
            .await?;
        let status = response.status().as_u16();
        let body: Value = response.json().await?;
        request(client.delete(&job))
            .send()
            .await?
            .error_for_status()?;
        if !(if accept {
            status == 200 && body["dtb_received"] == true
        } else {
            status == 422 && body["code"] == "dtb_prepare_failed"
        }) {
            failures.push(format!("{case}: {status} {body}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "external DTB admission failures: {failures:?}"
    );
    println!("axloader QEMU: DTB map capacity, late merging and stale initrd rejection passed");
    Ok(firmware_tree)
}

// Exercise the optional manifest extension through the real HTTP transport.
// A rejected tree must not let the job fall back to the firmware tree.
async fn check_dtb_rejection(client: &reqwest::Client, port: u16) -> anyhow::Result<()> {
    let base = format!("http://127.0.0.1:{port}/api/v1/boot/jobs");
    let epoch = epoch(client, port).await?;
    let mutation = |request: reqwest::RequestBuilder| {
        request
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
    };
    let id = "qemu-invalid-dtb";
    let bytes = b"invalid tree";
    let digest = format!("{:x}", Sha256::digest(bytes));
    let image = serde_json::json!({"size": bytes.len(), "sha256": digest});
    let manifest = serde_json::json!({"boot_id": id, "kernel": image, "dtb": image});
    mutation(client.post(&base))
        .json(&manifest)
        .send()
        .await?
        .error_for_status()?;
    for (file, status, code) in [
        ("kernel", 409, "dtb_not_uploaded"),
        ("dtb", 422, "dtb_prepare_failed"),
        ("kernel", 422, "dtb_prepare_failed"),
    ] {
        let response = mutation(client.put(format!("{base}/{id}/{file}")))
            .header("X-Image-Sha256", &digest)
            .body(bytes.as_slice())
            .send()
            .await?;
        let actual = response.status().as_u16();
        let error: Value = response.json().await?;
        ensure!(
            actual == status && error["code"] == code,
            "expected {status} {code} for {file}, received {actual} {error}"
        );
    }
    mutation(client.delete(format!("{base}/{id}")))
        .send()
        .await?
        .error_for_status()?;
    println!("axloader QEMU: DTB upload order, failure replay and cancellation passed");
    Ok(())
}

fn check_protocol_guard(port: u16, epoch: &str) -> anyhow::Result<()> {
    for version in [None, Some("6"), Some("invalid")] {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        let header = version
            .map(|version| format!("{DEVICE_PROTOCOL_VERSION_HEADER}: {version}\r\n"))
            .unwrap_or_default();
        // The advertised body is deliberately withheld: rejection must precede body reads.
        write!(
            stream,
            "POST /api/v1/boot/jobs HTTP/1.1\r\nHost: localhost\r\n{header}X-Boot-Epoch: \
             {epoch}\r\nContent-Length: 1000\r\n\r\n"
        )?;
        let (status, error) = read_http_json_response(&mut stream)
            .with_context(|| format!("protocol guard response for version {version:?}"))?;
        ensure!(
            status == 400,
            "legacy request was not rejected before its body: status={status}, error={error}"
        );
        ensure!(
            error["code"] == "unsupported_protocol"
                && error["message"] == "axloader protocol 7 is required",
            "unexpected protocol error: {error}"
        );
    }
    Ok(())
}

async fn boot_smoke(
    qemu: &QemuChild,
    client: &reqwest::Client,
    port: u16,
    root: &Path,
    scenario: BootScenario<'_>,
) -> anyhow::Result<()> {
    let kernel = scenario.kernel;
    let base = format!("http://127.0.0.1:{port}/api/v1/boot/jobs");
    let epoch = epoch(client, port).await?;
    if scenario.check_retries {
        check_protocol_guard(port, &epoch)?;
    }
    let boot_id = if scenario.check_retries {
        QEMU_202_WRITE_FAILURE_BOOT_ID.to_string()
    } else {
        format!("qemu-v7-{}", scenario.name)
    };
    let mut manifest = serde_json::json!({ "boot_id": boot_id });
    let uploads = crate::axloader::boot_uploads(kernel, scenario.dtb, scenario.initramfs)
        .into_iter()
        .filter_map(|(kind, bytes)| bytes.map(|bytes| (kind, bytes)));
    for (kind, bytes) in uploads.clone() {
        manifest[kind] = serde_json::json!({
            "size": bytes.len(),
            "sha256": format!("{:x}", Sha256::digest(bytes)),
        });
    }
    if let Some(cmdline) = scenario.cmdline {
        manifest["cmdline"] = serde_json::json!(cmdline);
    }
    if scenario.check_retries {
        let mut legacy_manifest = manifest.clone();
        legacy_manifest["arch"] = serde_json::json!("future-isa");
        let legacy = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&legacy_manifest)
            .send()
            .await?;
        ensure!(
            legacy.status() == reqwest::StatusCode::BAD_REQUEST,
            "removed v6 manifest fields were accepted"
        );
        let error: Value = legacy.json().await?;
        ensure!(
            error["code"] == "invalid_boot_manifest",
            "legacy manifest produced the wrong error: {error}"
        );
        ensure!(
            client
                .get(format!("{base}/{boot_id}"))
                .send()
                .await?
                .status()
                == reqwest::StatusCode::NOT_FOUND,
            "rejected mutation changed boot state"
        );
    }
    let response = client
        .post(&base)
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &epoch)
        .json(&manifest)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::CREATED,
        "boot manifest rejected: {}",
        response.text().await?
    );
    if scenario.check_retries {
        let stale = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", "previous-generation")
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            stale.status() == reqwest::StatusCode::CONFLICT,
            "stale epoch accepted"
        );
        let repeated = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            repeated.status() == reqwest::StatusCode::OK,
            "identical boot rejected"
        );
        let concurrent_ota = client
            .put(format!("http://127.0.0.1:{port}/api/v1/ota/image"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .header("X-Image-Sha256", "00".repeat(32))
            .body(vec![1])
            .send()
            .await?;
        ensure!(
            concurrent_ota.status() == reqwest::StatusCode::CONFLICT,
            "concurrent OTA accepted"
        );
        let mut conflicting_manifest = manifest.clone();
        conflicting_manifest["boot_id"] = serde_json::json!("another-boot-id");
        let conflicting = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&conflicting_manifest)
            .send()
            .await?;
        ensure!(
            conflicting.status() == reqwest::StatusCode::CONFLICT,
            "concurrent boot accepted"
        );
        let rejected = client
            .put(format!("{base}/{boot_id}/kernel"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .header("X-Image-Sha256", "00".repeat(32))
            .body(kernel.to_vec())
            .send()
            .await?;
        ensure!(
            rejected.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "bad digest did not produce a terminal 422"
        );
        let failed: Value = client
            .get(format!("{base}/{boot_id}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            failed["phase"] == "failed"
                && failed["kernel_received"] == false
                && failed["last_error"]["code"] == "image_digest_mismatch",
            "failed boot job was not queryable: {failed}"
        );
        let stale_failed = client
            .put(format!("{base}/{boot_id}/kernel"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", "previous-generation")
            .body(vec![0])
            .send()
            .await?;
        ensure!(
            stale_failed.status() == reqwest::StatusCode::CONFLICT,
            "stale presentation overrode a failed transaction"
        );
        let error: Value = stale_failed.json().await?;
        ensure!(error["code"] == "boot_epoch_mismatch");
        let failed_again: Value = client
            .get(format!("{base}/{boot_id}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            failed_again["last_error"]["code"] == "image_digest_mismatch",
            "stale failed PUT changed the first error: {failed_again}"
        );
        let replay = client
            .put(format!("{base}/{boot_id}/kernel"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .header("X-Image-Sha256", format!("{:x}", Sha256::digest(kernel)))
            .body(vec![0])
            .send()
            .await?;
        ensure!(
            replay.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "failed job did not replay its terminal error"
        );
        let retry = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            retry.status() == reqwest::StatusCode::OK,
            "failed manifest retry did not return current status"
        );
        let deleted = client
            .delete(format!("{base}/{boot_id}"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .send()
            .await?;
        ensure!(
            deleted.status() == reqwest::StatusCode::NO_CONTENT,
            "failed job could not be deleted"
        );
        let recreated = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            recreated.status() == reqwest::StatusCode::CREATED,
            "fresh transaction after DELETE was rejected"
        );
    }
    let upload_resources = || async {
        for (kind, bytes) in uploads.clone() {
            let digest = format!("{:x}", Sha256::digest(bytes));
            let response = client
                .put(format!("{base}/{boot_id}/{kind}"))
                .header(
                    DEVICE_PROTOCOL_VERSION_HEADER,
                    device_protocol_version_header_value(),
                )
                .header("X-Boot-Epoch", &epoch)
                .header("X-Image-Sha256", digest)
                .body(bytes.to_vec())
                .send()
                .await?;
            ensure!(
                response.status().is_success(),
                "{kind} upload failed: {} {}",
                response.status(),
                response.text().await?
            );
        }
        Ok::<_, anyhow::Error>(())
    };
    upload_resources().await?;
    // Upload is allowed before binding; handoff requires an exact current token.
    let gated = client
        .post(format!("{base}/{boot_id}/start"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &epoch)
        .send()
        .await?;
    ensure!(
        !gated.status().is_success(),
        "unconfirmed boot was accepted"
    );
    let observed: serde_json::Value = client
        .get(format!("http://127.0.0.1:{port}/api/v1/status"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let binding_id = "1234567890abcdef1234567890abcdef";
    let bound = scenario.name == "no-options";
    let serial_id = if bound {
        Some(
            observed["serial"]["serial_id"]
                .as_str()
                .context("missing UART ID")?
                .to_owned(),
        )
    } else {
        None
    };
    let frame = format!(
        "AXLOADER-SERIAL/1 {}",
        observed["serial"]["serial_id"]
            .as_str()
            .context("missing UART ID")?
    );
    if let Some(id) = serial_id.as_deref() {
        ensure!(
            observed["serial"]["ready"] == true,
            "firmware UART unavailable: {}",
            observed["serial"]
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let log = fs::read(root.join("ota-qemu.log")).unwrap_or_default();
            if crate::axloader::serial::poll_matching_beacon(&log, id)?.is_some() {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "UART identity frame did not arrive: {}",
                String::from_utf8_lossy(&log)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ensure!(
            observed["serial"]["parameters"]
                == serde_json::json!({
                    "baud_rate": 115_200,
                    "data_bits": 8,
                    "parity": "none",
                    "stop_bits": "one",
                    "flow_control": "none",
                }),
            "unexpected effective UART parameters: {}",
            observed["serial"]["parameters"]
        );
    }
    let binding = serde_json::json!({"serial_id": observed["serial"]["serial_id"], "binding_id": binding_id, "mode": if bound { "bound" } else { "direct" }});
    let continue_url = format!("http://127.0.0.1:{port}/api/v1/serial/continue");
    let malformed = client
        .post(&continue_url)
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &epoch)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{")
        .send()
        .await?;
    ensure!(
        malformed.status() == reqwest::StatusCode::BAD_REQUEST,
        "malformed serial binding was not rejected as bad request: {}",
        malformed.status()
    );
    for _ in 0..2 {
        let granted = client
            .post(&continue_url)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&binding)
            .send()
            .await?;
        ensure!(
            granted.status().is_success(),
            "serial continue failed: {}",
            granted.text().await?
        );
    }
    if let Some(id) = serial_id.as_deref() {
        let frames_before_revoke = crate::axloader::serial::verify_matching_beacon(
            &fs::read(root.join("ota-qemu.log")).unwrap_or_default(),
            id,
        )?;
        let revoked = client
            .delete(format!(
                "http://127.0.0.1:{port}/api/v1/serial/bindings/{binding_id}"
            ))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .send()
            .await?;
        ensure!(
            revoked.status() == reqwest::StatusCode::OK,
            "serial binding revoke failed: {}",
            revoked.text().await?
        );
        let status_url = format!("http://127.0.0.1:{port}/api/v1/status");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let value: serde_json::Value = client
                .get(&status_url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if value["serial"]["binding"].is_null() {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "serial binding was not revoked: {value}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let log = fs::read(root.join("ota-qemu.log")).unwrap_or_default();
            if crate::axloader::serial::poll_matching_beacon(&log, id)?
                .is_some_and(|frames| frames > frames_before_revoke)
            {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "UART identity frame did not resume after revoke"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let regranted = client
            .post(&continue_url)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&binding)
            .send()
            .await?;
        ensure!(
            regranted.status().is_success(),
            "serial continue after revoke failed: {}",
            regranted.text().await?
        );
    }
    let recovery = scenario.name == "firmware-limit";
    if scenario.check_retries || recovery {
        let deleted = client
            .delete(format!("{base}/{boot_id}"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .send()
            .await?;
        ensure!(
            deleted.status() == reqwest::StatusCode::NO_CONTENT,
            "ready job could not be deleted for start rejection checks"
        );
        if recovery {
            // Invalid ELF distinguishes a missing firmware guard from the
            // post-load layout check. Retry with the valid uploaded tree.
            expect_start_rejections(
                client,
                &base,
                &epoch,
                binding_id,
                vec![("firmware-limit", b"xyz".to_vec(), "dtb_prepare_failed")],
            )
            .await?;
            check_handoff_capacity(
                client,
                &base,
                &epoch,
                binding_id,
                kernel,
                scenario.dtb.context("missing recovery DTB")?,
                root,
            )
            .await?;
        } else {
            elf_rejection_matrix(client, port, &epoch, binding_id, kernel).await?;
        }

        let recreated = client
            .post(&base)
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .json(&manifest)
            .send()
            .await?;
        ensure!(
            recreated.status() == reqwest::StatusCode::CREATED,
            "boot job could not be recreated after start rejection checks"
        );
        upload_resources()
            .await
            .context("upload after start rejection checks")?;
        if scenario.check_retries {
            expect_injected_start_failures(qemu, client, port, root, &boot_id, binding_id).await?;
        }
    }
    let wrong = client
        .post(format!("{base}/{boot_id}/start"))
        .header(
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )
        .header("X-Boot-Epoch", &epoch)
        .header("X-Serial-Binding", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .send()
        .await?;
    ensure!(
        !wrong.status().is_success(),
        "conflicting binding token authorized boot"
    );
    if scenario.check_retries {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        write!(
            stream,
            "POST /api/v1/boot/jobs/{boot_id}/start HTTP/1.1\r\nHost: localhost\r\n{}: \
             {}\r\nX-Boot-Epoch: {epoch}\r\nX-Serial-Binding: {binding_id}\r\nContent-Length: \
             0\r\n\r\n",
            DEVICE_PROTOCOL_VERSION_HEADER,
            device_protocol_version_header_value(),
        )?;
        stream.shutdown(Shutdown::Write)?;
        let (status, body) = read_http_json_response(&mut stream)?;
        ensure!(
            status == 202 && body["phase"] == "ready_to_handoff",
            "half-closed same-ID retry was refused: {status} {body}"
        );
    } else {
        let response = client
            .post(format!("{base}/{boot_id}/start"))
            .header(
                DEVICE_PROTOCOL_VERSION_HEADER,
                device_protocol_version_header_value(),
            )
            .header("X-Boot-Epoch", &epoch)
            .header("X-Serial-Binding", binding_id)
            .send()
            .await?;
        ensure!(
            response.status() == reqwest::StatusCode::ACCEPTED,
            "boot handoff refused: {}",
            response.text().await?
        );
    }
    let deadline = Instant::now() + STATUS_TIMEOUT;
    while Instant::now() < deadline {
        let log = fs::read_to_string(root.join("ota-qemu.log")).unwrap_or_default();
        let lines = log
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line));
        if scenario
            .expected_lines
            .iter()
            .all(|expected| lines.clone().any(|line| line == *expected))
        {
            if scenario.dtb.is_some() && matches!(qemu.firmware_arch, Arch::Riscv64) {
                if recovery {
                    ensure!(
                        log.contains("loader_fdt_firmware_capacity_exceeded"),
                        "missing oversized firmware DTB"
                    );
                }
                let interval = format!(
                    "[PA:{DTB_PAGE:#x}, PA:{:#x}) reserved (RESERVED | NO_MAP)",
                    DTB_PAGE + 4096
                );
                ensure!(
                    log.contains(&interval),
                    "guest missed the uploaded reservation: {interval}"
                );
                ensure!(
                    log.contains("[PA:0x1000fc000, PA:0x1000fd000) reserved (RESERVED | NO_MAP)"),
                    "guest missed the last of 128 no-map regions"
                );
                let range = format!("{DTB_PAGE:#x}..{:#x}", DTB_PAGE + 4096);
                let held = format!("loader_fdt_page: held {range}");
                let free = format!("loader_fdt_page: free {range}");
                let mut events = log.lines().map(str::trim_end).filter(|line| {
                    line.starts_with("loader_fdt_page:") || *line == "loader_fdt_restored"
                });
                for expected in [
                    held.as_str(),
                    "loader_fdt_restored",
                    free.as_str(),
                    held.as_str(),
                ] {
                    ensure!(
                        events.any(|line| line == expected),
                        "missing EFI reservation transition: {expected}"
                    );
                }
            } else if let Some(tree) = scenario.dtb {
                let marker = format!("uefi_dtb_published: bytes={} acpi=true", tree.len());
                ensure!(
                    log.matches(&marker).count() >= 2,
                    "EFI DTB was not published on both attempts"
                );
            }
            // A diagnostic may interrupt the beacon before its prefix is complete.
            for line in log
                .lines()
                .take_while(|line| !line.starts_with("ready_to_handoff"))
            {
                if line.contains("axloader: ") {
                    ensure!(
                        line.starts_with("axloader: "),
                        "interleaved UART diagnostic: {line:?}"
                    );
                }
                if line.starts_with("AXLOADER-SERIAL/") {
                    ensure!(line == frame, "corrupt UART identity frame: {line:?}");
                }
            }
            println!("axloader QEMU: {} kernel output passed", scenario.name);
            return Ok(());
        }
        qemu.ensure_running(root)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "{} kernel output was incomplete: {}",
        scenario.name,
        fs::read_to_string(root.join("ota-qemu.log")).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esp_preserves_boot_files_when_replacing_a_trial_image() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let profile = QemuProfile::for_target(super::super::DEFAULT_UEFI_TARGET)?;
        for name in [
            profile.boot_filename,
            "A.EFI",
            "B.EFI",
            "STATE0.BIN",
            "STATE1.BIN",
        ] {
            fs::write(root.join(name), name)?;
        }
        let disk = root.join("esp.img");
        create_esp_image(profile, root, &disk)?;
        write_esp_file(&disk, "EFI/AXLOADER/B.EFI", b"new")?;
        assert_eq!(read_esp_file(&disk, "EFI/AXLOADER/B.EFI")?, b"new");
        let boot = format!("EFI/BOOT/{}", profile.boot_filename);
        assert_eq!(
            read_esp_file(&disk, &boot)?,
            profile.boot_filename.as_bytes()
        );
        assert_eq!(
            read_esp_file(&disk, "EFI/AXLOADER/STATE0.BIN")?,
            b"STATE0.BIN"
        );
        Ok(())
    }
}
