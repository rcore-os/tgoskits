//! VirtIO stream socket frontend with a move-only IRQ endpoint.

#![no_std]

extern crate alloc;

use alloc::{
    boxed::Box,
    collections::{BTreeSet, VecDeque},
    sync::Arc,
};
use core::fmt;

use ax_virtio_transport::{Device, DeviceType, Error, Result};
use dma_api::{DeviceDma, DmaCoherency, DmaDomainId};
use rdif_vsock::{
    DriverGeneric, Interface, VsockConnId, VsockError, VsockEvent, VsockIrqEndpoints,
};
use virtio_spec::vsock::{EventId, F};

use self::{
    connection::{Action, Connections, WINDOW},
    irq::IrqState,
    queue::{DEPTH, Queue, StagedQueue},
    wire::{EVENT_LEN, HEADER_LEN, Packet, valid_id},
};

mod connection;
mod irq;
mod queue;
mod wire;

const RX: u16 = 0;
const TX: u16 = 1;
const EVENT: u16 = 2;
const MAX_PACKET: usize = HEADER_LEN + WINDOW as usize;
const MAX_PENDING_CONTROL: usize = DEPTH * 2;

/// Optional task-only physical interrupt mask for a device on a shared line.
///
/// `false` arms an initially masked function once; `true` stops it and must
/// prevent a later arm from racing the stop. The adapter must check readback
/// and return hardware errors. This callback is never reachable from hard IRQ.
pub type TaskIrqMask = Arc<dyn Fn(bool) -> core::result::Result<(), VsockError> + Send + Sync>;

/// Owns the device control, queues and connection table in task context.
///
/// [`Interface::take_irq_endpoints`] moves the only hardware IRQ handler to
/// the runtime. Its control counterpart only exchanges atomic work hints.
pub struct VirtIoVsock {
    hardware: Option<Hardware>,
    guest_cid: u64,
    connections: Connections,
    pending_control: VecDeque<Packet>,
    tx_waiters: BTreeSet<VsockConnId>,
    events: VecDeque<VsockEvent>,
    irq: Arc<IrqState>,
    mask: Option<TaskIrqMask>,
    endpoints: Option<VsockIrqEndpoints>,
}

struct Hardware {
    device: Device,
    rx: Queue,
    tx: Queue,
    event: Queue,
}

impl VirtIoVsock {
    /// Initializes split RX, TX and event queues for a stream socket device.
    ///
    /// Only coherent, untranslated DMA is supported. With a physical mask
    /// callback, the route stays masked until the first task `quiesce` call.
    /// The OS must install and enable its IRQ action before that call.
    ///
    /// # Safety
    /// `dma` must be the guest-physical DMA capability for `device`; neither
    /// object may be used by another frontend for the duration of this owner.
    /// The IRQ endpoint must be used from a non-reentrant callback.
    pub unsafe fn new(
        mut device: Device,
        dma: DeviceDma,
        mask: Option<TaskIrqMask>,
    ) -> Result<Self> {
        if device.device_type() != DeviceType::Socket {
            return Err(Error::InvalidDevice);
        }
        if dma.info().domain() != DmaDomainId::Direct
            || dma.info().coherency() != DmaCoherency::Coherent
        {
            return Err(Error::Unsupported);
        }
        let staged = (|| {
            device.negotiate(F::STREAM.bits().to_ne() as u64, 0)?;
            let cid = read_cid(&device)?;
            let event = StagedQueue::allocate(&mut device, EVENT, &dma, EVENT_LEN)?;
            let rx = StagedQueue::allocate(&mut device, RX, &dma, MAX_PACKET)?;
            let tx = StagedQueue::allocate(&mut device, TX, &dma, MAX_PACKET)?;
            let interrupt = device.take_interrupt()?;
            Ok((cid, event, rx, tx, interrupt))
        })();
        let (guest_cid, event, rx, tx, interrupt) = match staged {
            Ok(staged) => staged,
            Err(error) => {
                if let Err(reset) = device.reset() {
                    log::error!("virtio-socket: initialization reset failed: {reset:?}");
                }
                return Err(error);
            }
        };
        // SAFETY: all three rings were prepared for this transport and same
        // capability. From the first publication, Hardware retains every DMA
        // allocation, including on initialization failure.
        let hardware = unsafe { Hardware::program(device, event, rx, tx) };
        let irq = Arc::new(IrqState::default());
        let mut socket = Self {
            hardware: Some(hardware),
            guest_cid,
            connections: Connections::default(),
            pending_control: VecDeque::with_capacity(MAX_PENDING_CONTROL),
            tx_waiters: BTreeSet::new(),
            events: VecDeque::new(),
            endpoints: Some(irq::endpoints(interrupt, &irq, mask.clone())),
            irq,
            mask,
        };
        if let Err(error) = socket.hardware.as_mut().expect("staged hardware").start() {
            socket.stop();
            return Err(error);
        }
        Ok(socket)
    }
}

impl DriverGeneric for VirtIoVsock {
    fn name(&self) -> &str {
        "virtio-socket"
    }
}

impl Interface for VirtIoVsock {
    fn guest_cid(&self) -> u64 {
        self.guest_cid
    }

    fn listen(&mut self, port: u32) -> core::result::Result<(), VsockError> {
        self.check_running()?;
        if port == 0 {
            return Err(VsockError::NotAvailable);
        }
        self.connections.listen(port);
        Ok(())
    }

    fn connect(&mut self, id: VsockConnId) -> core::result::Result<(), VsockError> {
        self.check_connection(id)?;
        self.reserve_control()?;
        let packet = self.connections.connect(id)?;
        self.publish_control(packet)
    }

    fn send_capacity(&mut self, id: VsockConnId) -> core::result::Result<usize, VsockError> {
        self.check_connection(id)?;
        let capacity = self.connections.capacity(id)?;
        if capacity == 0
            && self.pending_control.len() < MAX_PENDING_CONTROL
            && let Some(request) = self.connections.request_credit(id)
        {
            self.publish_control(request)?;
        }
        if capacity != 0 && !self.data_tx_ready() {
            self.tx_waiters.insert(id);
            return Ok(0);
        }
        Ok(capacity)
    }

    fn send(&mut self, id: VsockConnId, buf: &[u8]) -> core::result::Result<usize, VsockError> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_connection(id)?;
        let packet = self.connections.data_packet(id)?;
        let len = self.send_capacity(id)?.min(buf.len());
        if len == 0 {
            return Err(VsockError::Retry);
        }
        let cid = self.guest_cid;
        let tx = &mut self.hardware.as_mut().expect("running hardware").tx;
        let result = tx.send(HEADER_LEN + len, |bytes| {
            packet.encode(cid, &buf[..len], bytes)
        });
        if let Err(error) = result {
            return Err(self.fail(error));
        }
        self.connections.sent(id, len);
        self.hardware
            .as_ref()
            .expect("running hardware")
            .tx
            .notify();
        Ok(len)
    }

    fn recv(&mut self, id: VsockConnId, buf: &mut [u8]) -> core::result::Result<usize, VsockError> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_connection(id)?;
        let len = self.connections.recv(id, buf)?;
        // Keep the IO result once bytes were copied; a device fault is
        // reported by the next operation and through disconnect events.
        if len != 0
            && let Err(error) = self.drive_control()
        {
            self.fail(error);
        }
        Ok(len)
    }

    fn recv_avail(&mut self, id: VsockConnId) -> core::result::Result<usize, VsockError> {
        self.check_connection(id)?;
        self.connections.recv_avail(id)
    }

    fn disconnect(&mut self, id: VsockConnId) -> core::result::Result<(), VsockError> {
        self.check_connection(id)?;
        self.reserve_control()?;
        let packet = self.connections.disconnect(id)?;
        self.tx_waiters.remove(&id);
        self.publish_control(packet)
    }

    fn abort(&mut self, id: VsockConnId) -> core::result::Result<(), VsockError> {
        self.check_connection(id)?;
        self.reserve_control()?;
        let packet = self.connections.abort(id)?;
        self.retire_pending(id);
        self.publish_control(packet)
    }

    fn poll_event(&mut self) -> core::result::Result<Option<VsockEvent>, VsockError> {
        if self.hardware.is_none() || self.irq.stopped() {
            return Ok(self.events.pop_front());
        }
        if let Err(error) = self.poll_queues() {
            let error = self.fail(error);
            return self
                .events
                .pop_front()
                .map_or(Err(error), |event| Ok(Some(event)));
        }
        Ok(self.events.pop_front())
    }

    fn take_irq_endpoints(&mut self) -> core::result::Result<VsockIrqEndpoints, VsockError> {
        self.check_running()?;
        self.endpoints.take().ok_or(VsockError::NotAvailable)
    }
}

impl Drop for VirtIoVsock {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VirtIoVsock {
    fn check_running(&self) -> core::result::Result<(), VsockError> {
        if self.hardware.is_none() || self.irq.stopped() {
            Err(VsockError::NotAvailable)
        } else {
            Ok(())
        }
    }

    fn check_connection(&self, id: VsockConnId) -> core::result::Result<(), VsockError> {
        self.check_running()?;
        if valid_id(id) {
            Ok(())
        } else {
            Err(VsockError::NotAvailable)
        }
    }

    fn reserve_control(&mut self) -> core::result::Result<(), VsockError> {
        self.flush_control().map_err(|error| self.fail(error))?;
        if self.pending_control.len() == MAX_PENDING_CONTROL {
            Err(VsockError::Retry)
        } else {
            Ok(())
        }
    }

    fn publish_control(&mut self, packet: Packet) -> core::result::Result<(), VsockError> {
        self.pending_control.push_back(packet);
        self.flush_control().map_err(|error| self.fail(error))
    }

    fn retire_pending(&mut self, id: VsockConnId) {
        self.tx_waiters.remove(&id);
        self.pending_control.retain(|packet| packet.id != id);
    }

    fn data_tx_ready(&self) -> bool {
        // Reserve at least one hardware descriptor for protocol replies.
        self.pending_control.is_empty()
            && self
                .hardware
                .as_ref()
                .is_some_and(|hardware| hardware.tx.available() > 1)
    }

    fn drive_control(&mut self) -> Result<()> {
        self.flush_control()?;
        for _ in 0..DEPTH {
            let can_reply = self.pending_control.len() < MAX_PENDING_CONTROL;
            let Some(action) = self.connections.maintenance(can_reply) else {
                break;
            };
            self.apply_action(action);
        }
        self.flush_control()
    }

    fn flush_control(&mut self) -> Result<()> {
        let cid = self.guest_cid;
        let tx = &mut self.hardware.as_mut().ok_or(Error::NotReady)?.tx;
        let mut sent = false;
        while tx.available() != 0 {
            let Some(packet) = self.pending_control.pop_front() else {
                break;
            };
            tx.send(HEADER_LEN, |bytes| packet.encode(cid, &[], bytes))?;
            sent = true;
        }
        if sent {
            tx.notify();
        }
        Ok(())
    }

    fn apply_action(&mut self, action: Action) {
        if let Some(event) = action.event {
            if let VsockEvent::Disconnected(id) = event {
                self.retire_pending(id);
            }
            self.events.push_back(event);
        }
        if let Some(reply) = action.reply {
            self.pending_control.push_back(reply);
        }
    }

    fn poll_queues(&mut self) -> Result<()> {
        self.poll_transport_events()?;
        self.hardware
            .as_mut()
            .ok_or(Error::NotReady)?
            .tx
            .reap_tx()?;
        self.drive_control()?;
        if self.events.is_empty() && self.data_tx_ready() {
            while let Some(id) = self.tx_waiters.pop_first() {
                if self
                    .connections
                    .capacity(id)
                    .is_ok_and(|capacity| capacity != 0)
                {
                    self.events.push_back(VsockEvent::CreditUpdate(id));
                    break;
                }
            }
        }
        if self.events.is_empty() {
            self.poll_rx()?;
        }
        Ok(())
    }

    fn poll_transport_events(&mut self) -> Result<()> {
        if self
            .hardware
            .as_ref()
            .ok_or(Error::NotReady)?
            .device
            .needs_reset()
        {
            return Err(Error::IoError);
        }
        let mut notified = false;
        for _ in 0..DEPTH {
            let hardware = self.hardware.as_mut().ok_or(Error::NotReady)?;
            let Some(event) = hardware.event.receive(EVENT_LEN, |bytes| {
                Some(u32::from_le_bytes(
                    bytes.try_into().expect("fixed-size event"),
                ))
            })?
            else {
                break;
            };
            notified = true;
            if event == EventId::TransportReset as u32 {
                let new_cid = read_cid(&hardware.device)?;
                hardware.rx.discard_deferred()?;
                self.guest_cid = new_cid;
                self.reset_connections();
            } else if self.events.is_empty() {
                // Coalesce unknown events rather than grow a task backlog
                // faster than the interface can report them.
                self.events.push_back(VsockEvent::Unknown);
            }
        }
        if notified {
            let event = &self.hardware.as_ref().ok_or(Error::NotReady)?.event;
            event.notify();
            if event.can_progress(true) {
                self.irq.more_work();
            }
        }
        Ok(())
    }

    fn poll_rx(&mut self) -> Result<()> {
        let mut notified = false;
        for _ in 0..DEPTH {
            // Inspect RX even when control TX is full: shutdown and data
            // may need no response. A reply-dependent head waits for TX IRQ.
            let can_reply = self.pending_control.len() < MAX_PENDING_CONTROL;
            let cid = self.guest_cid;
            let connections = &mut self.connections;
            let rx = &mut self.hardware.as_mut().ok_or(Error::NotReady)?.rx;
            let Some(action) = rx.receive(HEADER_LEN, |bytes| {
                Packet::decode(cid, bytes).map_or_else(
                    || Some(Action::default()),
                    |(packet, body)| connections.try_receive(packet, body, can_reply),
                )
            })?
            else {
                break;
            };
            notified = true;
            self.apply_action(action);
            if !self.events.is_empty() {
                break;
            }
        }
        self.flush_control()?;
        if notified {
            let rx = &self.hardware.as_ref().ok_or(Error::NotReady)?.rx;
            rx.notify();
            if rx.can_progress(self.pending_control.len() < MAX_PENDING_CONTROL) {
                self.irq.more_work();
            }
        }
        Ok(())
    }

    fn reset_connections(&mut self) {
        self.pending_control.clear();
        self.tx_waiters.clear();
        self.events
            .retain(|event| matches!(event, VsockEvent::Disconnected(_)));
        self.events
            .extend(self.connections.reset().map(VsockEvent::Disconnected));
    }

    fn fail(&mut self, error: Error) -> VsockError {
        log::error!("virtio-socket: device stopped after {error:?}");
        self.reset_connections();
        self.stop();
        VsockError::Other(Box::new(DeviceFailure(error)))
    }

    fn stop(&mut self) {
        let Some(mut hardware) = self.hardware.take() else {
            return;
        };
        let masked = self.mask.as_ref().map_or(Ok(()), |mask| mask(true));
        // Exclude the only interrupt register accessor before touching reset.
        let stopped = self.irq.stop();
        if let Err(error) = masked {
            log::error!("virtio-socket: could not mask IRQ ({error}); quarantining device and DMA");
            core::mem::forget(hardware);
        } else if !stopped {
            log::error!("virtio-socket: IRQ did not quiesce; quarantining the device and DMA");
            core::mem::forget(hardware);
        } else if let Err(error) = hardware.device.reset() {
            log::error!(
                "virtio-socket: reset not confirmed ({error:?}); quarantining device and DMA"
            );
            core::mem::forget(hardware);
        }
    }
}

impl Hardware {
    /// # Safety
    /// All staged queues must have been prepared on this device with its bound DMA.
    unsafe fn program(
        mut device: Device,
        event: StagedQueue,
        rx: StagedQueue,
        tx: StagedQueue,
    ) -> Self {
        // SAFETY: the caller staged all queues on this device.
        let event = unsafe { Queue::program(&mut device, event) };
        // SAFETY: as above; this is a distinct set of allocations.
        let rx = unsafe { Queue::program(&mut device, rx) };
        // SAFETY: as above; this is a distinct set of allocations.
        let tx = unsafe { Queue::program(&mut device, tx) };
        Self {
            device,
            rx,
            tx,
            event,
        }
    }

    fn start(&mut self) -> Result<()> {
        self.event.fill_rx()?;
        self.rx.fill_rx()?;
        self.device.finish()?;
        self.event.notify();
        self.rx.notify();
        Ok(())
    }
}

fn read_cid(device: &Device) -> Result<u64> {
    let cid = device.read_consistent(|device| {
        let low = u64::from(device.read_u32(0)?);
        let high = u64::from(device.read_u32(4)?);
        Ok(low | high << 32)
    })?;
    if (3..u64::from(u32::MAX)).contains(&cid) {
        Ok(cid)
    } else {
        Err(Error::InvalidDevice)
    }
}

#[derive(Debug)]
struct DeviceFailure(Error);

impl fmt::Display for DeviceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "VirtIO socket device failure: {:?}", self.0)
    }
}

impl core::error::Error for DeviceFailure {}
