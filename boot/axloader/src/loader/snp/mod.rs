//! IPv4 control over one firmware SNP, without a kernel network runtime.

use alloc::vec;

use axloader::{ota::OtaController, target::CURRENT};
use httpboot_protocol::{DEVICE_PROTOCOL_VERSION, LoaderAnnouncement, MacAddress};
use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet},
    socket::{dhcpv4, tcp, udp},
    time::{Duration, Instant},
    wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr},
};
use uefi::{Handle, Status, boot, proto::network::snp::SimpleNetwork};

use super::{
    arch,
    boot_server::{UefiBackend, new_controller},
    http::{Action, handle_http},
    identity::BootIdentity,
    serial::SerialBeacon,
    smbios,
};

mod admission;
mod clock;
mod connection;
mod device;

use admission::SynBackpressure;
use clock::Clock;
use device::Device;

use crate::tcp_listener::{HTTP_PORT, Listeners};

const DISCOVERY_PORT: u16 = 2998;
const MAX_DISCOVERY_DATAGRAM_BYTES: usize = 1400;
const DISCOVERY_CLIENT_PORT: u16 = 2997;
const TCP_BUFFER_BYTES: usize = 64 * 1024;

pub struct Network {
    pub mac_address: MacAddress,
    pub current_mac_address: MacAddress,
    device: Device,
    interface: Interface,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    udp: SocketHandle,
    tcp: Listeners,
    address: Option<Ipv4Cidr>,
    next_announcement: Instant,
}

impl Network {
    fn open(clock: Clock) -> uefi::Result<Self> {
        let mut retries = 0_u8;
        loop {
            let mut last_error = Status::NOT_FOUND.into();
            let mut retry_network = false;
            for handle in boot::find_handles::<SimpleNetwork>()? {
                let mut network = match Self::open_candidate(handle, clock) {
                    Ok(network) => network,
                    Err(error) => {
                        if retries < 3 {
                            crate::logln!(
                                "loader_snp_candidate_open_failed: handle={handle:?} \
                                 error={error:?}"
                            );
                        }
                        retry_network |=
                            matches!(error.status(), Status::NO_MEDIA | Status::TIMEOUT);
                        last_error = error;
                        continue;
                    }
                };
                match network.acquire_address() {
                    Ok(()) => return Ok(network),
                    Err(error) => {
                        if retries < 3 {
                            crate::logln!(
                                "loader_snp_candidate_dhcp_failed: handle={handle:?} \
                                 error={error:?}"
                            );
                        }
                        // Complete the same NIC quiescence used before handoff
                        // before releasing packet storage or opening the next NIC.
                        network.close()?;
                        retry_network |=
                            matches!(error.status(), Status::NO_MEDIA | Status::TIMEOUT);
                        last_error = error;
                    }
                }
            }
            if !retry_network {
                return Err(last_error);
            }
            if retries < 3 {
                crate::logln!("loader_snp_retry: no candidate acquired an address");
            }
            retries = retries.saturating_add(1);
            // Every candidate is closed before another pass. A late cable or
            // DHCP server must not return a healthy loader to its OTA launcher.
            boot::stall(core::time::Duration::from_secs(2));
        }
    }

    fn open_candidate(handle: Handle, clock: Clock) -> uefi::Result<Self> {
        let mut device = Device::open(handle, clock)?;
        let (mac_address, current_mac_address) = device.addresses()?;
        let mut config = Config::new(EthernetAddress(current_mac_address.octets()).into());
        // This seed randomizes transport sequence numbers, independently of the
        // externally visible boot identity owned by the caller.
        config.random_seed = current_mac_address
            .octets()
            .iter()
            .fold(device.now().total_millis() as u64, |seed, byte| {
                seed.rotate_left(8) ^ u64::from(*byte)
            });
        let now = device.now();
        let interface = Interface::new(config, &mut device, now);
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = sockets.add(dhcpv4::Socket::new());
        let mut udp_socket = udp::Socket::new(
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; 1],
                vec![0; MAX_DISCOVERY_DATAGRAM_BYTES],
            ),
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; 2],
                vec![0; MAX_DISCOVERY_DATAGRAM_BYTES * 2],
            ),
        );
        udp_socket
            .bind(DISCOVERY_CLIENT_PORT)
            .map_err(|_| Status::INVALID_PARAMETER)?;
        let udp = sockets.add(udp_socket);
        let mut tcp_listener = || -> uefi::Result<SocketHandle> {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER_BYTES]),
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER_BYTES]),
            );
            socket.set_timeout(Some(Duration::from_secs(30)));
            socket
                .listen(HTTP_PORT)
                .map_err(|_| Status::INVALID_PARAMETER)?;
            Ok(sockets.add(socket))
        };
        // Keep a listener while the preceding HTTP connection finishes its
        // FIN exchange. Business requests remain serial and storage is bounded.
        let tcp = [tcp_listener()?, tcp_listener()?];
        crate::logln!("loader_snp_open: mac={mac_address} current={current_mac_address}");
        Ok(Self {
            mac_address,
            current_mac_address,
            device,
            interface,
            sockets,
            dhcp,
            udp,
            tcp: Listeners::new(tcp),
            address: None,
            next_announcement: Instant::from_millis(0),
        })
    }

    fn acquire_address(&mut self) -> uefi::Result<()> {
        let deadline = self.device.now() + Duration::from_secs(30);
        loop {
            // Initial DHCP and the serving loop share ingress, DHCP state
            // updates, and egress. Identity-dependent announcements start only
            // after the selected NIC has an address and run() creates serial.
            let now = self.poll_transport(None)?;
            self.poll_egress(now)?;
            if self.address.is_some() {
                return Ok(());
            }
            if now >= deadline {
                return Err(Status::TIMEOUT.into());
            }
            boot::stall(core::time::Duration::from_millis(1));
        }
    }

    pub fn poll(
        &mut self,
        ota: &mut Option<OtaController>,
        server: &mut axloader::http_session::BootController,
        backend: &mut UefiBackend,
        serial: &mut SerialBeacon,
    ) -> uefi::Result<Action> {
        serial.progress(server.serial_mut());
        self.drive(server.serial(), server.epoch(), None)?;
        let Some(tcp) = self.tcp.handles().into_iter().find(|handle| {
            let socket = self.sockets.get::<tcp::Socket>(*handle);
            matches!(
                socket.state(),
                tcp::State::Established | tcp::State::CloseWait
            ) && socket.can_recv()
        }) else {
            return Ok(Action::None);
        };
        // An active transaction always occupies the first TCP slot. Its spare
        // listener must follow it in smoltcp's first-match packet dispatch.
        let tcp = self.tcp.promote(&mut self.sockets, tcp);
        let mut connection = connection::Connection::new(self, serial, server.epoch().into(), tcp);
        let result = handle_http(&mut connection, ota, server, backend);
        match result {
            Ok(action) => {
                #[cfg(feature = "qemu-fail-202-write")]
                {
                    if matches!(&action, Action::Boot(_))
                        && server
                            .status()
                            .is_some_and(|status| status.boot_id == "qemu-202-write-failure")
                    {
                        connection.inject_response_fault();
                    }
                    if matches!(&action, Action::Reset)
                        && ota.as_ref().is_some_and(|ota| {
                            ota.protocol_state().pending_update_id.as_deref()
                                == Some("01234567-89ab-cdef-0123-456789abcdef")
                        })
                    {
                        connection.abort();
                        crate::logln!("loader_ota_response_reset_injected");
                    }
                }
                if let Err(error) = connection.finish() {
                    crate::logln!("loader_http_response_failed: {error:?}");
                    connection.abort();
                    if let Action::Boot(execution) = action {
                        execution.cancel();
                    }
                    self.device.health()?;
                    return Ok(Action::None);
                }
                Ok(action)
            }
            Err(error) => {
                crate::logln!("loader_http_error: {error:?}");
                connection.abort();
                Ok(Action::None)
            }
        }
    }

    /// Quiesces the NIC before any payload is entered. Failure is terminal in
    /// Device::drop, which retains all submitted packets while resetting.
    pub fn close(mut self) -> uefi::Result<()> {
        self.device.close()
    }

    fn drive(
        &mut self,
        state: &httpboot_protocol::LoaderSerialStatus,
        epoch: &str,
        active_tcp: Option<SocketHandle>,
    ) -> uefi::Result<()> {
        let now = self.poll_transport(active_tcp)?;
        if let Some(address) = self.address
            && now >= self.next_announcement
            && self.sockets.get::<udp::Socket>(self.udp).can_send()
        {
            let announcement = LoaderAnnouncement {
                protocol_version: DEVICE_PROTOCOL_VERSION,
                mac_address: self.mac_address,
                current_mac_address: self.current_mac_address,
                arch: CURRENT.arch_name.into(),
                loader_version: env!("CARGO_PKG_VERSION").into(),
                boot_epoch: epoch.into(),
                http_port: HTTP_PORT,
                serial_id: Some(state.serial_id.clone()),
                serial_ready: state.ready,
            };
            let bytes = serde_json::to_vec(&announcement).map_err(|_| Status::ABORTED)?;
            if bytes.len() > MAX_DISCOVERY_DATAGRAM_BYTES {
                return Err(Status::BAD_BUFFER_SIZE.into());
            }
            let destination = address.broadcast().unwrap_or(Ipv4Address::BROADCAST);
            self.sockets
                .get_mut::<udp::Socket>(self.udp)
                .send_slice(&bytes, (IpAddress::Ipv4(destination), DISCOVERY_PORT))
                .map_err(|_| Status::NOT_READY)?;
            self.next_announcement = now + Duration::from_secs(2);
        }
        self.poll_egress(now)
    }

    fn poll_transport(&mut self, active_tcp: Option<SocketHandle>) -> uefi::Result<Instant> {
        self.device.begin_poll()?;
        let now = self.device.now();
        self.interface.poll_maintenance(now);
        // Re-arm released sockets between ingress frames. Draining a whole RX
        // batch first would reject a new SYN queued immediately after a FIN/RST.
        // Device retains its finite RX budget across this entire drive call.
        loop {
            if active_tcp.is_some_and(|handle| !self.sockets.get::<tcp::Socket>(handle).is_active())
            {
                break;
            }
            self.tcp
                .listen(&mut self.sockets, active_tcp, now)
                .map_err(|_| Status::DEVICE_ERROR)?;
            // With no listening socket, smoltcp would reject a fresh SYN with
            // RST. Delay only new handshakes until a slot is available; existing
            // connections must continue receiving their ACK/FIN/RST traffic.
            self.device
                .set_syn_backpressure(self.address.and_then(|address| {
                    SynBackpressure::when_full(
                        address.address(),
                        self.tcp
                            .handles()
                            .map(|handle| self.sockets.get::<tcp::Socket>(handle)),
                    )
                }));
            if self
                .interface
                .poll_ingress_single(now, &mut self.device, &mut self.sockets)
                == PollIngressSingleResult::None
            {
                break;
            }
        }
        self.device.health()?;
        self.apply_dhcp(now)?;
        Ok(now)
    }

    fn apply_dhcp(&mut self, now: Instant) -> uefi::Result<()> {
        match self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll() {
            Some(dhcpv4::Event::Configured(config)) => {
                self.interface.update_ip_addrs(|addresses| {
                    addresses.clear();
                    addresses
                        .push(IpCidr::Ipv4(config.address))
                        .expect("one IPv4 address fits");
                });
                if let Some(router) = config.router {
                    self.interface
                        .routes_mut()
                        .add_default_ipv4_route(router)
                        .map_err(|_| Status::OUT_OF_RESOURCES)?;
                } else {
                    self.interface.routes_mut().remove_default_ipv4_route();
                }
                self.address = Some(config.address);
                self.next_announcement = now;
                crate::logln!(
                    "loader_snp_dhcp: address={} router={:?}",
                    config.address,
                    config.router
                );
            }
            Some(dhcpv4::Event::Deconfigured) => {
                self.address = None;
                self.interface
                    .update_ip_addrs(|addresses| addresses.clear());
                self.interface.routes_mut().remove_default_ipv4_route();
                for handle in self.tcp.handles() {
                    self.sockets.get_mut::<tcp::Socket>(handle).abort();
                }
                crate::logln!("loader_snp_dhcp_lost");
            }
            None => {}
        }
        Ok(())
    }

    fn poll_egress(&mut self, now: Instant) -> uefi::Result<()> {
        self.interface
            .poll_egress(now, &mut self.device, &mut self.sockets);
        self.device.health()?;
        // DHCP dispatch can expire a lease in the same poll that drained
        // the response queue. Consume that event before accepting the ACK.
        self.apply_dhcp(now)
    }
}

/// Runs the native EFI control plane over the current target's SNP clock.
pub(super) fn run(mut ota: Option<OtaController>) -> Status {
    #[cfg(target_arch = "riscv64")]
    let fdt = match super::fdt::Fdt::prepare() {
        Ok(fdt) => fdt,
        Err(error) => {
            crate::logln!("loader_fdt_unavailable: {error:?}");
            return error.status();
        }
    };
    crate::logln!("loader_network_backend: snp");
    #[cfg(target_arch = "riscv64")]
    let frequency = fdt.frequency;
    #[cfg(not(target_arch = "riscv64"))]
    let frequency = match arch::clock_frequency() {
        Ok(frequency) => frequency,
        Err(error) => return error.status(),
    };
    let mut network = match Network::open(Clock::new(frequency)) {
        Ok(network) => network,
        Err(error) => {
            crate::logln!("loader_snp_unavailable: {error:?}");
            return error.status();
        }
    };
    let mut identity_failures = 0_u8;
    let identity = loop {
        match BootIdentity::establish(network.mac_address) {
            Ok(identity) => break identity,
            Err(status) => {
                if identity_failures < 3 {
                    crate::logln!("loader_identity_unavailable: {status:?}");
                }
                if !arch::RETRY_IDENTITY_FAILURE {
                    return close_before_return(network, status);
                }
                identity_failures = identity_failures.saturating_add(1);
                boot::stall(core::time::Duration::from_secs(2));
            }
        }
    };
    let (mut serial, status) = SerialBeacon::new(identity.serial_id);
    let mut server = new_controller(
        identity.epoch,
        network.mac_address,
        network.current_mac_address,
        smbios::hardware_info(),
        status,
    );
    let mut backend = UefiBackend {
        #[cfg(target_arch = "riscv64")]
        uploaded: None,
        #[cfg(target_arch = "riscv64")]
        base: fdt,
    };
    crate::logln!(
        "loader_device_listening: port=2999 epoch={}",
        server.epoch()
    );
    loop {
        let action = match network.poll(&mut ota, &mut server, &mut backend, &mut serial) {
            // OTA commits before replying. Unlike a kernel handoff, its reset
            // cannot be cancelled by a response write or acknowledgement error.
            _ if ota.as_ref().is_some_and(OtaController::reboot_pending) => Action::Reset,
            Ok(action) => action,
            Err(error) => {
                crate::logln!("loader_snp_failed: {error:?}");
                return close_before_return(network, error.status());
            }
        };
        match action {
            Action::None => boot::stall(core::time::Duration::from_millis(1)),
            Action::Reset => {
                crate::logln!("ota_staged_reboot");
                if let Err(error) = network.close() {
                    crate::logln!("loader_snp_shutdown_failed: {error:?}");
                    reset(error.status());
                }
                drop(serial);
                reset(Status::SUCCESS);
            }
            Action::Boot(execution) => {
                crate::logln!(
                    "elf_loaded: load={:#x} end={:#x} entry={:#x}",
                    execution.image.start,
                    execution.image.end().expect("validated image extent"),
                    execution.entry
                );
                if let Err(error) = network.close() {
                    crate::logln!("loader_snp_shutdown_failed: {error:?}");
                    reset(error.status());
                }
                drop(serial);
                // Uploaded buffers have no role in the receiving kernel and
                // must be released before EBS. OTA only retains value data.
                drop(server);
                crate::logln!("ready_to_handoff");
                // SAFETY: validated ELF entry and allocation remain live; TCP
                // acknowledged the response, and SNP/UART resources are closed.
                // The shared handoff owner terminates instead of unwinding if a
                // child returns after invalidating Boot Services.
                let result = unsafe { execution.enter() };
                if let Err(someboot::handoff::HandoffError::RollbackFailed(status)) = result {
                    super::reset_failed_handoff(status);
                }
                crate::logln!("jump_error: {result:?}");
                return Status::LOAD_ERROR;
            }
        }
    }
}

fn close_before_return(network: Network, status: Status) -> Status {
    if let Err(error) = network.close() {
        crate::logln!("loader_snp_shutdown_failed: {error:?}");
        reset(error.status());
    }
    status
}

fn reset(status: Status) -> ! {
    uefi::runtime::reset(uefi::runtime::ResetType::COLD, status, None)
}
