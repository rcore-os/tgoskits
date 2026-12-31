//! Shared ArceOS runtime transport and frontend entrypoint for `axloader`.
//!
//! LoongArch `arceos-efi` attaches persistent A/B OTA and ELF/EFI handoff;
//! AArch64 `arceos-direct` runs the same v7 HTTP core without OTA and hands
//! off through `crate::arm64::BootExecution`.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    println,
    string::String,
    time::{Duration, Instant},
};

#[cfg(feature = "arceos-direct")]
use axloader::http_control::MAX_ARM64_KERNEL_BYTES;
#[cfg(feature = "arceos-efi")]
use axloader::http_control::MAX_IMAGE_BYTES;
use axloader::{
    boot_job::BootJob,
    http_session::{
        BodyReadError, BootBackend, BootController, ControllerConfig, OtaBackend, RequestIo,
        SessionAction, format_http_response, format_serial_beacon_frame, hex_encode,
        read_and_handle_request,
    },
};
use httpboot_protocol::{
    DEVICE_PROTOCOL_VERSION, DeviceOperationError, LoaderAnnouncement, LoaderHardwareInfo,
    LoaderSerialStatus, MAX_HTTP_BOOT_INITRAMFS_BYTES, MacAddress, SerialParameters,
};
use sha2::{Digest, Sha256};

const BEACON_INTERVAL: Duration = Duration::from_millis(250);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(2);
const ACCEPT_RETRY: Duration = Duration::from_millis(20);
const HTTP_PORT: u16 = 2999;
const DISCOVERY_PORT: u16 = 2998;
const MAX_UDP_ANNOUNCEMENT_BYTES: usize = 1400;

#[cfg(feature = "arceos-efi")]
const IMAGE_RESOURCE: someboot::boot_resources::ResourceId =
    someboot::boot_resources::ResourceId(1);
#[cfg(feature = "arceos-efi")]
const ARCHIVE_RESOURCE: someboot::boot_resources::ResourceId =
    someboot::boot_resources::ResourceId(2);
#[cfg(feature = "arceos-efi")]
const SLOT_RESOURCE: someboot::boot_resources::ResourceId = someboot::boot_resources::ResourceId(3);
#[cfg(feature = "arceos-efi")]
const FIRMWARE_RESOURCE: someboot::boot_resources::ResourceId =
    someboot::boot_resources::ResourceId(4);

#[cfg(feature = "arceos-efi")]
someboot::declare_boot_resources! {
    someboot::boot_resources::ResourceRequest::new(
        IMAGE_RESOURCE,
        32 * 1024 * 1024,
        4096,
        someboot::boot_resources::Placement::At(0x20_0000),
    ),
    someboot::boot_resources::ResourceRequest::new(
        ARCHIVE_RESOURCE,
        256 * 1024 * 1024,
        4096,
        someboot::boot_resources::Placement::Anywhere,
    ),
    someboot::boot_resources::ResourceRequest::new(
        SLOT_RESOURCE,
        32 * 1024 * 1024,
        4096,
        someboot::boot_resources::Placement::Anywhere,
    ),
    someboot::boot_resources::ResourceRequest::new(
        FIRMWARE_RESOURCE,
        MAX_IMAGE_BYTES as u64,
        4096,
        someboot::boot_resources::Placement::Anywhere,
    )
    .with_initial_contents(someboot::boot_resources::InitialContents::FirmwareBootImage),
}

#[cfg(feature = "arceos-efi")]
mod handoff;
#[cfg(feature = "arceos-efi")]
mod image;
#[cfg(feature = "arceos-efi")]
mod ota;

#[cfg(feature = "arceos-direct")]
mod fetch;

#[cfg(feature = "arceos-efi")]
const ARCH_NAME: &str = axloader::target::LOONGARCH64_EFI.arch_name;
#[cfg(feature = "arceos-direct")]
const ARCH_NAME: &str = "aarch64";

#[cfg(feature = "arceos-direct")]
const INTERFACE_WAIT_ATTEMPTS: usize = 120;
#[cfg(feature = "arceos-direct")]
const INTERFACE_WAIT_INTERVAL: core::time::Duration = core::time::Duration::from_millis(250);

#[cfg(feature = "arceos-efi")]
struct LoongBackend;

#[cfg(feature = "arceos-efi")]
impl BootBackend for LoongBackend {
    type Execution = image::BootExecution;

    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError> {
        let kernel = job.kernel().expect("prepare checked kernel presence");
        let elf = image::LoadedElf::load(kernel, axloader::target::LOONGARCH64_EFI)
            .map_err(|error| error.device_error())?;
        let payload = handoff::PreparedHandoff::new(
            job.initramfs(),
            job.manifest().cmdline.as_deref(),
            Some((elf.load_addr as usize, elf.load_end as usize)),
        )?;
        Ok(image::BootExecution { elf, payload })
    }
}

#[cfg(feature = "arceos-direct")]
struct Arm64Backend;

#[cfg(feature = "arceos-direct")]
impl BootBackend for Arm64Backend {
    type Execution = crate::arm64::BootExecution;

    fn prepare(&mut self, job: &BootJob) -> Result<Self::Execution, DeviceOperationError> {
        let kernel = job.kernel().expect("prepare checked kernel presence");
        crate::arm64::BootExecution::prepare(
            kernel,
            job.manifest().cmdline.as_deref(),
            job.initramfs(),
            job.dtb(),
        )
    }
}

#[cfg(feature = "arceos-efi")]
pub fn run() {
    println!("axloader: LoongArch ArceOS EFI frontend");
    report_memory_image();
    let exit = {
        let (interface, controller, mut ota) = bootstrap_loong();
        serve(&interface, controller, LoongBackend, Some(&mut ota))
    };
    finish_loong(exit);
}

#[cfg(feature = "arceos-efi")]
fn bootstrap_loong() -> (Interface, BootController, ota::LaOta) {
    use ota::{LaOta, firmware_boot_image, inherited_ota_slot};

    let current_image = firmware_boot_image()
        .unwrap_or_else(|| panic!("ota_bootstrap: current loader image unavailable"));
    let mut current_digest: [u8; 32] = Sha256::digest(&current_image).into();
    let mut ota = LaOta::open(&current_image);
    let inherited_slot =
        inherited_ota_slot(&ota.state).unwrap_or_else(|error| panic!("ota_handoff: {error}"));
    // The parent commits the generation immediately before entering an
    // inherited loader. Treat that handoff as the same boot attempt instead
    // of advancing the durable identity a second time in the child.
    let mut boot_advanced = inherited_slot.is_some();
    if let Some(slot) = inherited_slot {
        ota.set_running_slot(slot)
            .unwrap_or_else(|error| panic!("ota_slot: {error}"));
        current_digest = *ota.state.digest(ota.slot);
    } else if let Some(slot) = ota
        .prepare_bootstrap(current_digest)
        .unwrap_or_else(|error| panic!("ota_bootstrap: {error}"))
    {
        // Commit the generation before entering a different slot so the child
        // can reuse this durable identity through the inherited handoff.
        ota.advance_boot()
            .unwrap_or_else(|error| panic!("ota_bootstrap: {error}"));
        boot_advanced = true;
        match ota.launch_slot(slot) {
            Ok(()) => panic!("ota_slot_returned"),
            Err(error) => {
                println!("ota_slot_failed: {error}");
                let _ = ota.rollback(axloader::ota::Outcome::LoadFailed);
            }
        }
    }

    if !boot_advanced {
        // Stable boots and firmware-loaded slots without an inherited payload
        // publish an epoch only after committing their new generation.
        ota.advance_boot()
            .unwrap_or_else(|error| panic!("ota_bootstrap: {error}"));
    }

    let interface = select_interface().unwrap_or_else(|error| panic!("network_ready: {error}"));
    let epoch = efi_boot_epoch(interface.mac, ota.boot_identity(current_digest));
    let controller = new_controller(epoch.clone(), epoch, interface);
    (interface, controller, ota)
}

#[cfg(feature = "arceos-efi")]
fn finish_loong(exit: ServerExit<image::BootExecution>) -> ! {
    match exit {
        ServerExit::Reset => {
            println!("ota_staged_reboot");
            ax_plat::power::system_reset();
        }
        ServerExit::Boot(execution) => {
            println!(
                "elf_loaded: load={:#x} end={:#x} entry={:#x} pages={}",
                execution.elf.load_addr,
                execution.elf.load_end,
                execution.elf.entry_point,
                (execution.elf.load_end - execution.elf.load_addr) / 4096
            );
            println!("ready_to_handoff");
            // SAFETY: `serve` dropped the request stream, listener, backend,
            // and boot controller, and the OTA state exited scope above with no
            // outstanding persistent writes.
            unsafe { execution.handoff() };
        }
    }
}

#[cfg(feature = "arceos-direct")]
pub fn run() {
    println!("axloader: AArch64 ArceOS direct frontend");
    let fetch_digest = fetch::parse_fetch_bootarg(ax_plat::boot::bootargs())
        .unwrap_or_else(|error| fetch::fail_closed(error));
    let interface = select_interface().unwrap_or_else(|error| panic!("network_ready: {error}"));
    let execution = match fetch_digest {
        Some(expected_sha256) => {
            let seed = ax_plat::boot::bootargs()
                .and_then(axloader::http_session::parse_axloader_seed)
                .unwrap_or_else(|| fetch::fail_closed("missing or invalid axloader.seed"));
            fetch::run_pull(&expected_sha256, &hex_encode(&seed), &mut Arm64Backend)
                .unwrap_or_else(|error| fetch::fail_closed(&error))
        }
        None => {
            let (epoch, serial_id) = direct_boot_identities(interface.mac);
            let controller = new_controller(epoch, serial_id, interface);
            match serve(&interface, controller, Arm64Backend, None) {
                ServerExit::Reset => panic!("ota_reset_unavailable"),
                ServerExit::Boot(execution) => execution,
            }
        }
    };
    println!("ready_to_handoff");
    // SAFETY: Both `serve` and `fetch::run_pull` close all transport handles
    // (sockets, listener, and any serial input lease) and drop controller or
    // job state before returning this execution handle.
    unsafe { execution.handoff() };
}

enum ServerExit<E> {
    Reset,
    Boot(E),
}

fn serve<B: BootBackend>(
    interface: &Interface,
    mut controller: BootController,
    mut backend: B,
    mut ota: Option<&mut dyn OtaBackend>,
) -> ServerExit<B::Execution> {
    let listener = bind_listener(interface, &controller);
    listener
        .set_nonblocking(true)
        .expect("nonblocking loader listener");
    let mut beacon_at: Option<Instant> = None;
    let mut announce_at = beacon_at;
    loop {
        // Only the listener is nonblocking. The accepted stream still uses
        // the same blocking request/response contract on both frontends.
        if beacon_at.is_none_or(|last| last.elapsed() >= BEACON_INTERVAL) {
            if let Some(id) = controller.serial_beacon_id() {
                let _ = emit_serial_beacon(id);
            }
            beacon_at = Some(Instant::now());
        }
        if announce_at.is_none_or(|last| last.elapsed() >= ANNOUNCE_INTERVAL) {
            announce_status(interface, controller.epoch(), controller.serial());
            announce_at = Some(Instant::now());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(std::StdError::Api(error))
                if std::io::Error::from(error) == std::io::Error::WouldBlock =>
            {
                std::thread::sleep(ACCEPT_RETRY);
                continue;
            }
            Err(error) => panic!("loader_accept: {error}"),
        };
        match handle_connection(
            &mut stream,
            &mut backend,
            ota.as_mut()
                .map(|backend| &mut **backend as &mut dyn OtaBackend),
            &mut controller,
        ) {
            Ok(SessionAction::None) => {}
            Ok(SessionAction::Reset) => {
                // Close application sockets and controller state before reset.
                drop(stream);
                drop(listener);
                drop(controller);
                return ServerExit::Reset;
            }
            Ok(SessionAction::Boot { execution }) => {
                // Close application sockets before the runtime joins network
                // workers and confirms that device DMA has stopped.
                drop(stream);
                drop(listener);
                drop(controller);
                return ServerExit::Boot(execution);
            }
            Err(error) => {
                println!("loader_http_error: {error}");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Interface {
    mac: MacAddress,
    ip: Option<Ipv4Addr>,
    broadcast: Ipv4Addr,
}

fn new_controller(epoch: String, serial_id: String, interface: Interface) -> BootController {
    let parameters = active_serial_parameters();
    #[cfg(feature = "arceos-direct")]
    let max_kernel_bytes = MAX_ARM64_KERNEL_BYTES;
    #[cfg(feature = "arceos-efi")]
    let max_kernel_bytes = MAX_IMAGE_BYTES;
    BootController::new(ControllerConfig {
        epoch,
        mac_address: interface.mac,
        current_mac_address: interface.mac,
        arch_name: ARCH_NAME,
        loader_version: env!("CARGO_PKG_VERSION"),
        hardware: LoaderHardwareInfo::default(),
        max_kernel_bytes,
        max_initramfs_bytes: MAX_HTTP_BOOT_INITRAMFS_BYTES,
        serial: LoaderSerialStatus {
            serial_id,
            ready: parameters.is_some(),
            parameters,
            binding: None,
            error: parameters
                .is_none()
                .then(|| "axstd runtime console has no active UART binding".into()),
        },
    })
}

fn bind_listener(interface: &Interface, controller: &BootController) -> TcpListener {
    #[cfg(feature = "arceos-direct")]
    let bind_ip = interface.ip.unwrap_or_else(|| {
        panic!("loader_server: selected Ethernet interface has no IPv4 address")
    });
    #[cfg(feature = "arceos-efi")]
    let bind_ip = Ipv4Addr::UNSPECIFIED;
    let listener = TcpListener::bind((bind_ip, HTTP_PORT))
        .unwrap_or_else(|error| panic!("loader_server: {error}"));
    #[cfg(feature = "arceos-direct")]
    {
        let local = listener
            .local_addr()
            .unwrap_or_else(|error| panic!("loader_server: {error}"));
        assert_eq!(
            local,
            std::net::SocketAddr::V4(SocketAddrV4::new(bind_ip, HTTP_PORT)),
            "loader_server: listener bound to unexpected address"
        );
    }
    match interface.ip {
        Some(ip) => {
            println!(
                "network_ready: arch={ARCH_NAME} mac={} ip={ip} port={HTTP_PORT} epoch={}",
                interface.mac,
                controller.epoch()
            );
        }
        None => {
            println!(
                "network_ready: arch={ARCH_NAME} mac={} port={HTTP_PORT}",
                interface.mac
            );
        }
    }
    println!("loader_server: port={HTTP_PORT}");
    #[cfg(feature = "arceos-efi")]
    if let Some(ip) = interface.ip {
        println!("loader_local_ip: {ip}");
    }
    listener
}

fn emit_serial_beacon(id: &str) -> Result<(), &'static str> {
    let frame = format_serial_beacon_frame(id).map_err(|_| "invalid serial ID")?;
    let output = ax_runtime::console::output().map_err(|_| "console output unavailable")?;
    output
        .write_all(&frame)
        .map_err(|_| "serial beacon write failed")?;
    output.drain().map_err(|_| "serial beacon drain failed")
}

#[cfg(feature = "arceos-efi")]
fn select_interface() -> Result<Interface, &'static str> {
    ax_net::interfaces()
        .into_iter()
        .find_map(|info| {
            let mac = mac_from_interface(&info)?;
            let (ip, broadcast) = ipv4_from_interface(&info);
            Some(Interface { mac, ip, broadcast })
        })
        .ok_or("no usable Ethernet interface")
}

#[cfg(feature = "arceos-direct")]
fn select_interface() -> Result<Interface, &'static str> {
    for attempt in 0..INTERFACE_WAIT_ATTEMPTS {
        for info in ax_net::interfaces() {
            if info.kind != ax_net::InterfaceKind::Ethernet
                || !info
                    .flags
                    .contains(ax_net::InterfaceFlags::UP | ax_net::InterfaceFlags::RUNNING)
            {
                continue;
            }
            let Some(mac) = mac_from_interface(&info) else {
                continue;
            };
            let (Some(ip), broadcast) = ipv4_from_interface(&info) else {
                continue;
            };
            if ip.is_unspecified() || ip.is_loopback() {
                continue;
            }
            return Ok(Interface {
                mac,
                ip: Some(ip),
                broadcast,
            });
        }
        if attempt + 1 < INTERFACE_WAIT_ATTEMPTS {
            std::thread::sleep(INTERFACE_WAIT_INTERVAL);
        }
    }
    Err("no active Ethernet interface with an IPv4 address")
}

fn mac_from_interface(info: &ax_net::InterfaceInfo) -> Option<MacAddress> {
    let mac = info.mac?;
    let mut octets = [0_u8; 6];
    octets.copy_from_slice(mac.as_bytes());
    let address = MacAddress::new(octets);
    (!address.is_zero()).then_some(address)
}

fn ipv4_from_interface(info: &ax_net::InterfaceInfo) -> (Option<Ipv4Addr>, Ipv4Addr) {
    let Some(cfg) = info.ipv4 else {
        return (None, Ipv4Addr::BROADCAST);
    };
    let ip = Ipv4Addr::from(cfg.address.address().octets());
    let broadcast = cfg
        .address
        .broadcast()
        .map_or(Ipv4Addr::BROADCAST, |addr| Ipv4Addr::from(addr.octets()));
    (Some(ip), broadcast)
}

fn announce_status(interface: &Interface, epoch: &str, serial: &LoaderSerialStatus) {
    #[cfg(feature = "arceos-direct")]
    let Some(bind_ip) = interface.ip else {
        return;
    };
    #[cfg(feature = "arceos-efi")]
    let bind_ip = Ipv4Addr::UNSPECIFIED;
    let payload = match serde_json::to_vec(&LoaderAnnouncement {
        protocol_version: DEVICE_PROTOCOL_VERSION,
        mac_address: interface.mac,
        current_mac_address: interface.mac,
        arch: ARCH_NAME.into(),
        loader_version: env!("CARGO_PKG_VERSION").into(),
        boot_epoch: epoch.into(),
        http_port: HTTP_PORT,
        serial_id: Some(serial.serial_id.clone()),
        serial_ready: serial.ready,
    }) {
        Ok(payload) if payload.len() <= MAX_UDP_ANNOUNCEMENT_BYTES => payload,
        Ok(payload) => {
            println!(
                "loader_discovery_error: announcement too large: {} bytes",
                payload.len()
            );
            return;
        }
        Err(error) => {
            println!("loader_discovery_error: encode: {error}");
            return;
        }
    };
    let destination = SocketAddrV4::new(interface.broadcast, DISCOVERY_PORT);
    let result = UdpSocket::bind((bind_ip, 0)).and_then(|socket| {
        socket.set_broadcast(true)?;
        socket.send_to(&payload, destination)
    });
    if let Err(error) = result {
        println!("loader_discovery_error: {bind_ip} -> {destination}: {error}");
    }
}

#[cfg(feature = "arceos-efi")]
fn efi_boot_epoch(mac: MacAddress, fallback_identity: [u8; 32]) -> String {
    let mut hash = Sha256::new();
    hash.update(mac.octets());
    if let Some(seed) = someboot::boot_entropy() {
        hash.update(seed);
    } else {
        // Firmware without a trusted entropy source cannot provide a
        // cryptographic identity. The durable OTA generation is committed
        // before this value is published, so a reboot cannot replay it.
        hash.update(fallback_identity);
    }
    hex_encode(&hash.finalize()[..16])
}

#[cfg(feature = "arceos-direct")]
fn direct_boot_identities(mac: MacAddress) -> (String, String) {
    let entropy = ax_plat::boot::boot_entropy();
    let seed = entropy.is_none().then(|| {
        ax_plat::boot::bootargs()
            .and_then(axloader::http_session::parse_axloader_seed)
            .unwrap_or_else(|| {
                panic!("boot_epoch: missing boot entropy and valid axloader.seed=<32 hex chars>")
            })
    });
    let derive = |domain: &[u8]| {
        let mut hash = Sha256::new();
        hash.update(domain);
        hash.update(mac.octets());
        if let Some(entropy) = entropy.as_ref() {
            hash.update(entropy);
        } else if let Some(seed) = seed.as_ref() {
            hash.update(seed);
        }
        hex_encode(&hash.finalize()[..16])
    };
    (
        derive(b"axloader-direct-boot-v1"),
        derive(b"axloader-direct-serial-v1"),
    )
}

struct AxstdIo<'a>(&'a mut TcpStream);

impl RequestIo for AxstdIo<'_> {
    fn read_chunk(
        &mut self,
        buf: &mut [u8],
        _serial: &mut LoaderSerialStatus,
    ) -> Result<usize, BodyReadError> {
        self.0
            .read(buf)
            .map_err(|_| BodyReadError::Io("request body read failed"))
    }

    fn write_response(&mut self, status: &str, body: &[u8]) -> Result<(), &'static str> {
        let bytes = format_http_response(status, body);
        self.0
            .write_all(&bytes)
            .map_err(|_| "response write failed")
    }
}

fn handle_connection<B: BootBackend>(
    stream: &mut TcpStream,
    backend: &mut B,
    ota: Option<&mut dyn OtaBackend>,
    controller: &mut BootController,
) -> Result<SessionAction<B::Execution>, &'static str> {
    let mut io = AxstdIo(stream);
    read_and_handle_request(controller, backend, ota, &mut io)
}

fn active_serial_parameters() -> Option<SerialParameters> {
    let runtime = ax_runtime::serial::runtimes()
        .iter()
        .find(|runtime| ax_runtime::console::is_active(runtime))?;
    let baud_rate = runtime
        .startup_baudrate()
        .map_or(runtime.info().initial_baudrate, core::num::NonZeroU32::get);
    // A bare -kernel launch can inherit an unprogrammed UART. Advertise
    // a requested rate only after the active driver has applied it.
    #[cfg(feature = "arceos-direct")]
    let baud_rate = if baud_rate == 0 {
        configure_uninitialized_uart()?
    } else {
        baud_rate
    };
    let parameters = SerialParameters {
        baud_rate: u64::from(baud_rate),
        ..SerialParameters::default()
    };
    parameters.validate().ok().map(|()| parameters)
}

#[cfg(feature = "arceos-direct")]
fn configure_uninitialized_uart() -> Option<u32> {
    use ax_runtime::serial::{Config, DataBits, Parity, StopBits};

    let mut rates = ax_plat::boot::bootargs()?
        .split_ascii_whitespace()
        .take_while(|arg| *arg != "--")
        .filter_map(|arg| arg.strip_prefix("axloader.baud="));
    let baud = rates.next()?.parse::<core::num::NonZeroU32>().ok()?.get();
    if rates.next().is_some() {
        return None;
    }
    let config = Config::new()
        .baudrate(baud)
        .data_bits(DataBits::Eight)
        .stop_bits(StopBits::One)
        .parity(Parity::None);
    ax_runtime::console::output()
        .ok()?
        .reconfigure(Some(config), true, || {})
        .ok()?;
    Some(baud)
}

/// Report after the runtime console is active: firmware/early-map diagnostics
/// can be absent from CI serial capture. A cold record starts a new lifetime.
#[cfg(feature = "arceos-efi")]
fn report_memory_image() {
    use std::format;

    let image = someboot::handoff::current_image().expect("EFI loader image context");
    let inherited = someboot::handoff::previous_image().is_some();
    let record = format!(
        "axloader_memory inherited={} start={:#x} bytes={:#x}\n",
        u8::from(inherited),
        image.start,
        image.len
    );
    let output = ax_runtime::console::output()
        .unwrap_or_else(|error| panic!("loader memory console unavailable: {error}"));
    output
        .write_text_all(record.as_bytes())
        .unwrap_or_else(|error| panic!("loader memory report failed: {error}"));
    output
        .drain()
        .unwrap_or_else(|error| panic!("loader memory report drain failed: {error}"));
}
