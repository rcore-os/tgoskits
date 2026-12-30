//! IRQ-driven vsock device runtime and socket-facing transport access.
//!
//! This module owns the single
//! registered vsock interface, adapts its event stream into the connection
//! manager, and binds its hard IRQ to one fixed-CPU task-context worker.
//!
//! # IRQ Model
//!
//! The vsock device exposes connection and credit events rather than IP
//! packets. Hard IRQ context only acknowledges/coalesces work. The fixed worker
//! drains a bounded event batch, publishes socket readiness, and closes the
//! IRQ-versus-sleep race before parking. There is no periodic fallback.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

use ax_lazyinit::OnceLock;
use irq_framework::IrqId;
use rdif_vsock::{Interface, VsockAddr, VsockConnId, VsockError, VsockIrqEndpoints};

use crate::{
    NetError, NetResult, PinnedNetIrqRegistrar,
    vsock::connection_manager::{Connection, ConnectionState},
};

mod irq_runtime;

#[cfg(axtest)]
pub use irq_runtime::VsockEventWorker;
use irq_runtime::VsockIrqRuntime;
pub use irq_runtime::VsockRuntimeError;

pub type VsockDevice = Box<dyn Interface>;
pub type VsockDeviceList = Vec<VsockDeviceInput>;

/// One resolved vsock device and its mandatory IRQ capabilities.
pub struct VsockDeviceInput {
    pub name: String,
    pub device: VsockDevice,
    pub irq: IrqId,
    pub endpoints: VsockIrqEndpoints,
}

static VSOCK_RUNTIME: OnceLock<VsockIrqRuntime> = OnceLock::new();

/// Initializes the single IRQ-driven vsock device runtime.
pub fn init_vsock_device(
    mut devices: VsockDeviceList,
    registrar: &dyn PinnedNetIrqRegistrar,
    owner_cpu: usize,
    topology_len: usize,
) -> Result<(), VsockRuntimeError> {
    if devices.is_empty() {
        return Ok(());
    }
    if devices.len() != 1 || VSOCK_RUNTIME.get().is_some() {
        return Err(VsockRuntimeError::InvalidTopology);
    }
    let input = devices.pop().expect("one validated vsock input must exist");
    let runtime = VsockIrqRuntime::start(input, registrar, owner_cpu, topology_len)?;
    VSOCK_RUNTIME.call_once(|| runtime);
    Ok(())
}

fn runtime() -> NetResult<&'static VsockIrqRuntime> {
    VSOCK_RUNTIME.get().ok_or(NetError::NotFound)
}

pub(crate) fn shutdown_vsock() -> Result<(), crate::NetworkRuntimeError> {
    VSOCK_RUNTIME
        .get()
        .map_or(Ok(()), VsockIrqRuntime::shutdown)
}

pub(crate) fn request_vsock_work() {
    if let Some(runtime) = VSOCK_RUNTIME.get() {
        runtime.request_task_work();
    }
}

pub fn vsock_listen(addr: VsockAddr) -> NetResult<()> {
    runtime()?.submit(move |device| device.listen(addr.port).map_err(map_vsock_error))
}

fn map_vsock_error(e: VsockError) -> NetError {
    match e {
        VsockError::AlreadyExists => NetError::AlreadyExists,
        VsockError::Retry => NetError::WouldBlock,
        VsockError::NotConnected => NetError::NotConnected,
        VsockError::NotAvailable => NetError::NotFound,
        VsockError::NotSupported => NetError::Unsupported,
        VsockError::Other(_) => NetError::BadState,
    }
}

pub fn vsock_connect(conn_id: VsockConnId) -> NetResult<()> {
    runtime()?.submit(move |device| device.connect(conn_id).map_err(map_vsock_error))
}

pub(crate) fn vsock_send(
    conn_id: VsockConnId,
    connection: &Arc<Connection>,
    data: Vec<u8>,
) -> NetResult<usize> {
    let connection = connection.clone();
    runtime()?.submit(move |device| {
        {
            let state = connection.lock();
            if state.tx_closed() {
                return Err(NetError::BrokenPipe);
            }
            if state.state() != ConnectionState::Connected {
                return Err(NetError::NotConnected);
            }
        }
        let result = device.send(conn_id, &data).map_err(map_vsock_error);
        let credit = device.send_capacity(conn_id).unwrap_or_default();
        connection.lock().set_send_capacity(credit);
        // Hand remaining space to the next exclusive writer.
        if credit != 0 {
            connection.wake_tx();
        }
        match result {
            Ok(0) => Err(NetError::WouldBlock),
            result => result,
        }
    })
}

pub fn vsock_unlisten(port: u32) -> NetResult<()> {
    runtime()?.submit(move |device| {
        device.unlisten(port);
        Ok(())
    })
}

pub fn vsock_abort(id: VsockConnId) -> NetResult<()> {
    runtime()?.submit(move |device| device.abort(id).map_err(map_vsock_error))
}

pub fn vsock_shutdown(id: VsockConnId, how: crate::Shutdown) -> NetResult<()> {
    runtime()?.submit(move |device| {
        device
            .shutdown(id, how.has_read(), how.has_write())
            .map_err(map_vsock_error)
    })
}

pub fn vsock_disconnect(conn_id: VsockConnId) -> NetResult<()> {
    runtime()?.submit(move |device| device.disconnect(conn_id).map_err(map_vsock_error))
}

pub fn vsock_guest_cid() -> NetResult<u64> {
    runtime()?.submit(|device| Ok(device.guest_cid()))
}
