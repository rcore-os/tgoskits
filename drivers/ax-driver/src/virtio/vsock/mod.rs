//! VirtIO vsock transport, connection, and IRQ capability adapter.

extern crate alloc;

use alloc::{format, sync::Arc};

use rdif_vsock::{
    VsockAddr as RdifVsockAddr, VsockConnId, VsockError, VsockEvent, VsockIrqEndpoints,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};
use virtio_drivers::{
    Error as VirtIoError,
    device::socket::{
        DisconnectReason, SocketError, VirtIOSocket, VsockAddr, VsockConnectionManager,
        VsockEvent as RawVsockEvent, VsockEventType,
    },
    transport::{DeviceType, Transport},
};

use crate::{
    BindingInfo, binding_info_from_fdt, virtio::VirtIoHalImpl, vsock::PlatformDeviceVsock,
};
#[cfg(feature = "pci")]
use crate::{PciIrqRequirement, binding_info_from_pci};

const DEFAULT_RX_BUFFER_CAPACITY: u32 = 32 * 1024;

mod credit;
mod irq;

use credit::TxCreditBook;
use irq::{SharedVsockTransport, VsockTransportCell};

#[cfg(feature = "pci")]
crate::model_register!(
    name: "VirtIO Socket",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_pci,
    }],
);

#[cfg(feature = "pci")]
fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    let transport =
        crate::pci::take_virtio_transport_masked(probe.endpoint_mut(), DeviceType::Socket)?;
    let info = binding_info_from_pci(probe.info(), PciIrqRequirement::Required)?;
    register_transport_with_info(probe.into_platform_device(), transport, info)
}

/// Registers a VirtIO socket transport discovered from an FDT node.
///
/// Resolves the node's interrupt binding and registers the device with it.
/// Registration requires exactly one interrupt binding.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the FDT binding cannot be resolved or the
/// VirtIO socket cannot be initialized or registered.
pub fn register_fdt_transport<T: Transport + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    platform_device: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    register_transport_with_info(platform_device, transport, binding_info_from_fdt(info)?)
}

/// Registers a VirtIO socket transport with explicit interrupt bindings.
///
/// VirtIO sockets require exactly one interrupt binding.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the VirtIO socket cannot be initialized or the
/// binding is rejected during registration.
pub fn register_transport_with_info<T: Transport + 'static>(
    plat_dev: PlatformDevice,
    transport: T,
    info: BindingInfo,
) -> Result<(), OnProbeError> {
    let dev = VirtIoVsock::new(transport).map_err(|err| {
        OnProbeError::other(format!("failed to initialize virtio-socket: {err:?}"))
    })?;
    plat_dev.register_vsock_with_info(dev, info)?;
    log::info!("registered virtio socket device with mandatory IRQ binding");
    Ok(())
}

type Manager<T> = VsockConnectionManager<VirtIoHalImpl, SharedVsockTransport<T>>;

struct VirtIoVsock<T: Transport + 'static> {
    inner: Option<Manager<T>>,
    transport: Arc<VsockTransportCell<T>>,
    tx_credits: TxCreditBook,
    irq_endpoints: Option<VsockIrqEndpoints>,
}

// SAFETY: the manager and its queues move as a unit to their single owner.
// The IRQ endpoints can access only the transport through its access guard.
unsafe impl<T: Transport + 'static> Send for VirtIoVsock<T> {}

impl<T: Transport + 'static> Drop for VirtIoVsock<T> {
    fn drop(&mut self) {
        // Probe rejection and startup failures can bypass the worker stop path.
        if self.transport.shutdown().is_err() {
            log::warn!("retaining vsock queues after the device failed to reset");
            core::mem::forget(self.inner.take());
        }
    }
}

impl<T: Transport + 'static> VirtIoVsock<T> {
    fn manager(&mut self) -> &mut Manager<T> {
        self.inner.as_mut().expect("manager is taken only on drop")
    }

    fn new(transport: T) -> Result<Self, VirtIoError> {
        let (transport, irq_endpoints, control) = SharedVsockTransport::new(transport);
        let socket = VirtIOSocket::<VirtIoHalImpl, _>::new(transport)?;
        Ok(Self {
            inner: Some(VsockConnectionManager::new_with_capacity(
                socket,
                DEFAULT_RX_BUFFER_CAPACITY,
            )),
            transport: control,
            tx_credits: TxCreditBook::default(),
            irq_endpoints: Some(irq_endpoints),
        })
    }
}

impl<T: Transport + 'static> DriverGeneric for VirtIoVsock<T> {
    fn name(&self) -> &str {
        "virtio-socket"
    }
}

impl<T: Transport + 'static> rdif_vsock::Interface for VirtIoVsock<T> {
    fn guest_cid(&self) -> u64 {
        self.inner
            .as_ref()
            .expect("manager is taken only on drop")
            .guest_cid()
    }

    fn listen(&mut self, port: u32) -> Result<(), VsockError> {
        validate_port(port)?;
        self.manager().listen(port);
        Ok(())
    }

    fn connect(&mut self, id: VsockConnId) -> Result<(), VsockError> {
        let (peer, local_port) = map_conn_id(id)?;
        self.manager()
            .connect(peer, local_port)
            .map_err(map_vsock_error)?;
        self.tx_credits.open(id);
        Ok(())
    }

    fn send_capacity(&mut self, id: VsockConnId) -> Result<usize, VsockError> {
        let _validated = map_conn_id(id)?;
        self.tx_credits
            .available(id, DEFAULT_RX_BUFFER_CAPACITY)
            .ok_or(VsockError::NotConnected)
    }

    fn send(&mut self, id: VsockConnId, buf: &[u8]) -> Result<usize, VsockError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let capacity = self
            .tx_credits
            .available(id, DEFAULT_RX_BUFFER_CAPACITY)
            .ok_or(VsockError::NotConnected)?;
        if capacity == 0 {
            return Err(VsockError::Retry);
        }
        let send_length = buf.len().min(capacity);
        let length = u32::try_from(send_length).map_err(|_| VsockError::NotSupported)?;
        let (peer, local_port) = map_conn_id(id)?;
        self.manager()
            .send(peer, local_port, &buf[..send_length])
            .map_err(map_vsock_error)?;
        let recorded = self.tx_credits.record_sent(id, length);
        debug_assert!(
            recorded,
            "a successful send must retain its opened credit entry"
        );
        Ok(send_length)
    }

    fn recv(&mut self, id: VsockConnId, buf: &mut [u8]) -> Result<usize, VsockError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (peer, local_port) = map_conn_id(id)?;
        let read = self
            .manager()
            .recv(peer, local_port, buf)
            .map_err(map_vsock_error)?;
        if read != 0 {
            let _ = self.manager().update_credit(peer, local_port);
        }
        Ok(read)
    }

    fn recv_avail(&mut self, id: VsockConnId) -> Result<usize, VsockError> {
        let (peer, local_port) = map_conn_id(id)?;
        let available = self
            .manager()
            .recv_buffer_available_bytes(peer, local_port)
            .map_err(map_vsock_error)?;
        let _ = self.manager().update_credit(peer, local_port);
        Ok(available)
    }

    fn disconnect(&mut self, id: VsockConnId) -> Result<(), VsockError> {
        let (peer, local_port) = map_conn_id(id)?;
        let result = self.manager().shutdown(peer, local_port);
        complete_local_disconnect(&mut self.tx_credits, id, result)
    }

    fn abort(&mut self, id: VsockConnId) -> Result<(), VsockError> {
        let (peer, local_port) = map_conn_id(id)?;
        self.manager()
            .force_close(peer, local_port)
            .map_err(map_vsock_error)?;
        self.tx_credits.close(id);
        Ok(())
    }

    fn poll_event(&mut self) -> Result<Option<VsockEvent>, VsockError> {
        let Some(event) = self.manager().poll().map_err(map_vsock_error)? else {
            return Ok(None);
        };
        let connection = map_event_conn(&event);
        let connected = matches!(
            event.event_type,
            VsockEventType::ConnectionRequest | VsockEventType::Connected
        );
        let disconnected = matches!(event.event_type, VsockEventType::Disconnected { .. });
        if connected {
            self.tx_credits.open(connection);
        }
        if disconnected {
            self.tx_credits.close(connection);
        } else {
            self.tx_credits.update_peer(
                connection,
                event.buffer_status.buffer_allocation,
                event.buffer_status.forward_count,
            );
        }
        let event = map_event(event);
        Ok(Some(event))
    }

    fn take_irq_endpoints(&mut self) -> Result<VsockIrqEndpoints, VsockError> {
        self.irq_endpoints.take().ok_or(VsockError::NotAvailable)
    }
}

fn complete_local_disconnect(
    tx_credits: &mut TxCreditBook,
    connection: VsockConnId,
    result: Result<(), VirtIoError>,
) -> Result<(), VsockError> {
    result.map_err(map_vsock_error)?;
    tx_credits.close(connection);
    Ok(())
}

fn validate_port(port: u32) -> Result<(), VsockError> {
    if port == 0 {
        return Err(VsockError::NotAvailable);
    }
    Ok(())
}

fn map_conn_id(id: VsockConnId) -> Result<(VsockAddr, u32), VsockError> {
    validate_port(id.peer_addr.port)?;
    validate_port(id.local_port)?;
    Ok((
        VsockAddr {
            cid: id.peer_addr.cid,
            port: id.peer_addr.port,
        },
        id.local_port,
    ))
}

fn map_rdif_addr(addr: VsockAddr) -> RdifVsockAddr {
    RdifVsockAddr {
        cid: addr.cid,
        port: addr.port,
    }
}

fn map_event_conn(event: &RawVsockEvent) -> VsockConnId {
    VsockConnId {
        peer_addr: map_rdif_addr(event.source),
        local_port: event.destination.port,
    }
}

fn map_event(event: RawVsockEvent) -> VsockEvent {
    let conn = map_event_conn(&event);
    match event.event_type {
        VsockEventType::ConnectionRequest => VsockEvent::ConnectionRequest(conn),
        VsockEventType::Connected => VsockEvent::Connected(conn),
        VsockEventType::Received { length } => VsockEvent::Received(conn, length),
        VsockEventType::Disconnected { reason } => {
            let _ = map_disconnect_reason(reason);
            VsockEvent::Disconnected(conn)
        }
        VsockEventType::CreditUpdate => VsockEvent::CreditUpdate(conn),
        VsockEventType::CreditRequest => VsockEvent::Unknown,
    }
}

fn map_disconnect_reason(reason: DisconnectReason) -> DisconnectReason {
    reason
}

fn map_vsock_error(err: VirtIoError) -> VsockError {
    match err {
        VirtIoError::Unsupported => VsockError::NotSupported,
        VirtIoError::QueueFull | VirtIoError::NotReady => VsockError::Retry,
        VirtIoError::AlreadyUsed => VsockError::AlreadyExists,
        VirtIoError::SocketDeviceError(SocketError::InsufficientBufferSpaceInPeer) => {
            VsockError::Retry
        }
        VirtIoError::SocketDeviceError(SocketError::ConnectionExists) => VsockError::AlreadyExists,
        VirtIoError::SocketDeviceError(
            SocketError::NotConnected | SocketError::PeerSocketShutdown,
        ) => VsockError::NotConnected,
        error => VsockError::Other(alloc::boxed::Box::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONNECTION: VsockConnId = VsockConnId {
        peer_addr: RdifVsockAddr { cid: 2, port: 3 },
        local_port: 4,
    };

    #[test]
    fn peer_credit_exhaustion_is_retryable_not_a_disconnect() {
        assert!(matches!(
            map_vsock_error(VirtIoError::SocketDeviceError(
                SocketError::InsufficientBufferSpaceInPeer
            )),
            VsockError::Retry
        ));
    }

    #[test]
    fn successful_local_disconnect_retires_transmit_credit() {
        let mut credits = TxCreditBook::default();
        credits.open(CONNECTION);
        credits.update_peer(CONNECTION, 4096, 0);
        assert_eq!(credits.available(CONNECTION, 4096), Some(4096));

        complete_local_disconnect(&mut credits, CONNECTION, Ok(())).unwrap();

        assert_eq!(
            credits.available(CONNECTION, 4096),
            None,
            "a transport that accepted local disconnect must not remain writable"
        );
    }
}
