//! Interrupt-driven VirtIO MMIO block registration for the shared block runtime.
//!
//! The controller owns one split queue whose rings, request headers and
//! responses are allocated through the direct DMA capability the probe bound for
//! this device. Request payloads only ever reach a descriptor through the device
//! address of their in-flight backing, which was accepted under that same
//! capability, so this driver never translates a CPU pointer of its own.

extern crate alloc;

mod queue;

use alloc::{boxed::Box, format, sync::Arc, vec};
use core::{mem::ManuallyDrop, time::Duration};

use ax_sync::RawSpinLock;
use bitflags::bitflags;
use dma_api::{ContiguousBox, DeviceDma, DmaDirection, InFlightDma};
use mmio_api::MmioRaw;
use rdif_block::{
    BatchSubmitDisposition, BatchSubmitResult, BlkError, BlockController, CompletedRequest,
    CompletionSink, ControlEvent, ControllerEvent, ControllerState, ControllerUpdate, DeviceInfo,
    DriverGeneric, HardIrqHandler, HardwareQueue, IrqAck, IrqEndpoint, IrqQueueMask,
    OwnedRequestBatch, QueueInfo, QueueLimits, RequestId, RequestOp, SubmissionSink,
    validate_owned_request,
};
use rdrive::{PlatformDevice, probe::OnProbeError};
use virtio_drivers::{
    Error as VirtIoError,
    transport::{DeviceStatus, Transport},
};

use self::queue::{Buffer, SplitQueue, UsedState};
use crate::{binding_info_from_fdt, block::PlatformDeviceBlock};

const INTERRUPT_STATUS: usize = 0x60;
const INTERRUPT_ACK: usize = 0x64;
const QUEUE_INTERRUPT: u32 = 1;
const CONFIGURATION_CHANGE_INTERRUPT: u32 = 2;
const SECTOR_SIZE: usize = 512;
/// Request header and response keep the sizes the block protocol defines.
const HEADER_LEN: usize = 16;
const RESPONSE_LEN: usize = 1;
/// An unwritten response must not be mistaken for a successful completion.
const RESPONSE_UNWRITTEN: u8 = 3;
/// Status reads spent waiting for the device to acknowledge the initial reset.
const RESET_CONFIRM_READS: usize = 1024;
const RESET_RETRY_DELAY: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetState {
    Running,
    Resetting,
    Stopped,
}

// Only task-context control and queue endpoints acquire this lock. The hard
// IRQ endpoint owns separate interrupt registers and never takes this lock.
struct TransportControl<T: Transport> {
    transport: T,
    state: ResetState,
}

impl<T: Transport> TransportControl<T> {
    fn ensure_running(&self) -> Result<(), BlkError> {
        if self.state == ResetState::Running {
            Ok(())
        } else {
            Err(BlkError::Io)
        }
    }

    fn stop(&mut self) -> ControllerState {
        if self.state == ResetState::Running {
            // Serialize descriptor publication and notification against reset.
            self.state = ResetState::Resetting;
            self.transport.set_status(DeviceStatus::empty());
        }
        if self.state == ResetState::Resetting && self.transport.get_status().is_empty() {
            // VirtIO 1.2 section 2.4: status zero confirms that the device will
            // no longer notify or interact with queues until reinitialized.
            self.state = ResetState::Stopped;
        }
        if self.state == ResetState::Stopped {
            ControllerState::Shutdown
        } else {
            ControllerState::RegisterPending {
                retry_after: RESET_RETRY_DELAY,
            }
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug)]
    struct BlockFeatures: u64 {
        const READ_ONLY = 1 << 5;
        const FLUSH = 1 << 9;
        const VERSION_1 = 1 << 32;
    }
}

/// Everything the device can still reach until a reset is confirmed.
///
/// The rings, the request header and the response are allocated once from the
/// probed capability and released together, so a reset that the device never
/// acknowledges cannot free any of them through an ordinary field drop.
struct QueueBacking {
    /// Request header of the single outstanding request.
    header: ContiguousBox<[u8; HEADER_LEN]>,
    /// Response byte of the single outstanding request.
    response: ContiguousBox<u8>,
    rings: SplitQueue,
}

struct RawBlock<T: Transport> {
    control: Arc<RawSpinLock<TransportControl<T>>>,
    backing: ManuallyDrop<QueueBacking>,
    device: DeviceInfo,
    flush_supported: bool,
}

impl<T: Transport> RawBlock<T> {
    fn new(mut transport: T, dma: &DeviceDma) -> Result<Self, VirtIoError> {
        // `Transport::begin_init` writes status zero and continues immediately, so
        // it never observes whether the device finished resetting. A device that is
        // still resetting may drop the status sequence that follows, so the probe
        // resets explicitly and reads the status back a bounded number of times:
        // queue publication starts only after the device reports that it is idle,
        // and an unresponsive device fails the probe instead of spinning forever.
        confirm_reset(&mut transport)?;
        let features = transport
            .begin_init(BlockFeatures::READ_ONLY | BlockFeatures::FLUSH | BlockFeatures::VERSION_1);
        // Legacy MMIO has no FEATURES_OK handshake. Modern devices may reject
        // the proposed subset; do not configure queues or publish a controller
        // until the device has accepted it (VirtIO 1.2 section 3.1).
        if !transport.requires_legacy_layout() {
            let status = transport.get_status();
            if !status.contains(DeviceStatus::FEATURES_OK) {
                transport.set_status(status | DeviceStatus::FAILED);
                return Err(VirtIoError::Unsupported);
            }
        }
        let capacity = transport.read_consistent(|| {
            let low: u32 = transport.read_config_space(0)?;
            let high: u32 = transport.read_config_space(4)?;
            Ok(u64::from(low) | (u64::from(high) << 32))
        })?;
        // The header and the response are the only per-request backing this
        // driver owns, and both are allocated once here — before the queue
        // registers are written — from the same probed capability. Every later
        // submission rewrites them in place at the exclusive queue boundary, so a
        // request costs no additional DMA allocation.
        let header = dma
            .contiguous_box_zero::<[u8; HEADER_LEN]>(DmaDirection::ToDevice)
            .map_err(|_| VirtIoError::DmaError)?;
        let response = dma
            .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
            .map_err(|_| VirtIoError::DmaError)?;
        let rings = SplitQueue::new(&mut transport, 0, dma)?;
        transport.finish_init();
        let mut device = DeviceInfo::new(capacity, SECTOR_SIZE);
        device.read_only = features.contains(BlockFeatures::READ_ONLY);
        device.name = Some("virtio-blk");
        Ok(Self {
            control: Arc::new(RawSpinLock::new(TransportControl {
                transport,
                state: ResetState::Running,
            })),
            backing: ManuallyDrop::new(QueueBacking {
                header,
                response,
                rings,
            }),
            device,
            flush_supported: features.contains(BlockFeatures::FLUSH),
        })
    }

    fn used_state(&self) -> UsedState {
        self.backing.rings.used_state()
    }

    fn submit(&mut self, pending: &mut PendingRequest) -> Result<u16, VirtIoError> {
        let request_type: u32 = match pending.op {
            RequestOp::Read => 0,
            RequestOp::Write => 1,
            RequestOp::Flush => 4,
            RequestOp::WriteZeroes => return Err(VirtIoError::Unsupported),
        };
        // The header and the response are rewritten at the same exclusive
        // boundary that publishes this chain, so the previous request can never
        // leave its status behind for this one. This requester is proven coherent
        // at queue construction, so no cache maintenance is involved; the
        // required ordering is the publication barrier inside the queue.
        let backing = &mut self.backing;
        let mut header = [0_u8; HEADER_LEN];
        header[..4].copy_from_slice(&request_type.to_le_bytes());
        // Flush addresses the whole device and requires sector zero.
        if transfers_data(pending.op) {
            header[8..].copy_from_slice(&pending.lba.to_le_bytes());
        }
        backing.header.write_cpu(header);
        // An unwritten response must not be mistaken for a success.
        backing.response.write_cpu(RESPONSE_UNWRITTEN);

        let header_buffer = Buffer::new(backing.header.dma_addr(), HEADER_LEN, false)?;
        // A read moves data into the caller's buffer, a write moves it out.
        let payload = match (pending.op, pending.data.as_ref()) {
            (RequestOp::Read, Some(data)) => {
                Some(Buffer::new(data.dma_addr(), data.len().get(), true)?)
            }
            (RequestOp::Write, Some(data)) => {
                Some(Buffer::new(data.dma_addr(), data.len().get(), false)?)
            }
            (RequestOp::Flush, None) => None,
            _ => return Err(VirtIoError::InvalidParam),
        };
        let response = Buffer::new(backing.response.dma_addr(), RESPONSE_LEN, true)?;
        let mut chain = [header_buffer; 3];
        let len = match payload {
            Some(payload) => {
                chain[1] = payload;
                chain[2] = response;
                3
            }
            None => {
                chain[1] = response;
                2
            }
        };
        // SAFETY: the retained backing owns the header and the response, and the
        // pending request owns the in-flight payload. All three live until the
        // token returned here is reclaimed, and every buffer names a device range
        // of the capability that validated this request.
        unsafe { backing.rings.add(&chain[..len]) }
    }

    fn complete(&mut self, pending: &mut PendingRequest) -> Result<(), VirtIoError> {
        // The sole queue owner reclaims exactly this token; a used entry for any
        // other chain, an index jump or an impossible length is refused instead of
        // retiring this request.
        let used = self
            .backing
            .rings
            .pop_used(pending.token, pending.writable)?;
        // A modern report that does not reach the end of the chain leaves the
        // status byte unproven, so it is neither read nor interpreted: the trusted
        // token is retired as a failure instead.
        if !status_is_proven(pending.writable, used) {
            return Err(VirtIoError::IoError);
        }
        let evidence = match pending.writable {
            Some(writable) => WrittenEvidence::Reported {
                len: used,
                writable,
            },
            None => WrittenEvidence::Ignored,
        };
        request_outcome(self.backing.response.read_cpu(), evidence)
    }
}

impl<T: Transport> Drop for RawBlock<T> {
    fn drop(&mut self) {
        // Drop must never spin waiting for hardware. If the single reset
        // observation is inconclusive, ManuallyDrop retains the rings, the header
        // and the response together, which leaves every device-visible address
        // with its owner.
        if self.control.lock().stop() == ControllerState::Shutdown {
            // SAFETY: Reset completion was observed under the same lock that
            // excludes publication. No endpoint can restart this transport, so no
            // device access to this backing can follow this release.
            unsafe { ManuallyDrop::drop(&mut self.backing) }
        }
    }
}

pub fn register_fdt_transport<T: Transport + Send + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    platform: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    if binding.irq().is_none() {
        return Err(OnProbeError::other("virtio-blk requires a wired IRQ"));
    }
    // The probe binds the direct DMA capability before any ring byte exists, so
    // every later allocation is made under the identity the firmware proved.
    let dma = crate::binding_resolver::bind_virtio_mmio_dma(info)?;
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other("virtio-blk MMIO registers missing"))?;
    let irq_regs =
        axklib::mmio::ioremap_raw(reg.address.into(), reg.size.unwrap_or(0x1000) as usize)
            .map_err(|err| OnProbeError::other(format!("virtio-blk IRQ MMIO mapping: {err:?}")))?;
    if irq_regs.size() < INTERRUPT_ACK + size_of::<u32>() {
        return Err(OnProbeError::other("virtio-blk MMIO registers too short"));
    }
    let raw = RawBlock::<T>::new(transport, &dma)
        .map_err(|err| OnProbeError::other(format!("virtio-blk initialization: {err:?}")))?;
    let device = raw.device;
    let controller = VirtioBlockController {
        control: Arc::clone(&raw.control),
        raw: Some(raw),
        irq_regs: Some(irq_regs),
        device,
        dma,
        started: false,
    };
    platform.register_block_with_info(controller, binding);
    Ok(())
}

// Start transfers the bootstrap queue and IRQ mapping to their sole owners.
struct VirtioBlockController<T: Transport + Send + 'static> {
    raw: Option<RawBlock<T>>,
    irq_regs: Option<MmioRaw>,
    device: DeviceInfo,
    dma: DeviceDma,
    started: bool,
    control: Arc<RawSpinLock<TransportControl<T>>>,
}

impl<T: Transport + Send + 'static> DriverGeneric for VirtioBlockController<T> {
    fn name(&self) -> &str {
        "virtio-blk"
    }
}

impl<T: Transport + Send + 'static> BlockController for VirtioBlockController<T> {
    fn device_info(&self) -> DeviceInfo {
        self.device
    }

    fn max_io_queues(&self) -> usize {
        1
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { target_queues } if target_queues > 0 && !self.started => {
                self.control.lock().ensure_running()?;
                let raw = self.raw.take().ok_or(BlkError::InvalidRequest)?;
                let regs = self.irq_regs.take().ok_or(BlkError::InvalidRequest)?;
                self.started = true;
                let mut limits = QueueLimits::simple(SECTOR_SIZE, self.dma.info());
                limits.supports_flush = raw.flush_supported;
                let queue = VirtioBlockQueue {
                    raw: Some(raw),
                    pending: None,
                    next_id: 0,
                    info: QueueInfo {
                        id: 0,
                        device: self.device,
                        limits,
                    },
                    // The queue keeps its own handle of the same capability, so
                    // the runtime prepares request backing under exactly the scope
                    // this queue accepts.
                    dma: self.dma.clone(),
                };
                let irq = IrqEndpoint::new(
                    0,
                    IrqQueueMask::from_queue(0),
                    Box::new(VirtioBlockIrq { regs }),
                );
                Ok(ControllerUpdate::with_resources(
                    ControllerState::Ready,
                    vec![Box::new(queue)],
                    vec![irq],
                )
                .with_device_info(self.device))
            }
            ControllerEvent::OnlineSmp { .. } | ControllerEvent::Rearm { source_id: 0 }
                if self.started =>
            {
                self.control.lock().ensure_running()?;
                Ok(ControllerUpdate::state(ControllerState::Ready))
            }
            ControllerEvent::Irq(event) if self.started => {
                if event.bits() & u64::from(CONFIGURATION_CHANGE_INTERRUPT) == 0 {
                    self.control.lock().ensure_running()?;
                    return Ok(ControllerUpdate::state(ControllerState::Ready));
                }
                // The shared block runtime freezes geometry once queues become
                // ready. Stop the transport instead of continuing with stale
                // capacity after an unsupported live configuration change.
                self.started = false;
                Ok(ControllerUpdate::state(self.control.lock().stop()))
            }
            ControllerEvent::QuiesceIrqs
            | ControllerEvent::Watchdog { .. }
            | ControllerEvent::Shutdown => {
                // Quiescing IRQs starts the reset as well: VirtIO has no
                // transport-wide interrupt mask. The runtime waits for this
                // transition before asking queues to return their DMA backing.
                self.started = false;
                Ok(ControllerUpdate::state(self.control.lock().stop()))
            }
            ControllerEvent::RegisterRetry
                if self.control.lock().state == ResetState::Resetting =>
            {
                Ok(ControllerUpdate::state(self.control.lock().stop()))
            }
            _ => Err(BlkError::InvalidRequest),
        }
    }
}

// One IRQ registration owns this endpoint. Only it reads and clears the
// interrupt status; the queue task accesses other registers.
struct VirtioBlockIrq {
    regs: MmioRaw,
}

impl HardIrqHandler for VirtioBlockIrq {
    fn ack(&mut self) -> IrqAck {
        let status: u32 = self.regs.read(INTERRUPT_STATUS);
        if status == 0 {
            return IrqAck::spurious(0);
        }
        self.regs.write(INTERRUPT_ACK, status);
        IrqAck::cleared(
            if status & QUEUE_INTERRUPT != 0 {
                IrqQueueMask::from_queue(0)
            } else {
                IrqQueueMask::none()
            },
            ControlEvent::new(0, u64::from(status & CONFIGURATION_CHANGE_INTERRUPT)),
        )
    }
}

struct PendingRequest {
    id: RequestId,
    token: u16,
    op: RequestOp,
    /// First sector the request addresses; flush carries zero.
    lba: u64,
    /// Bytes the device may write into this chain: the response byte and, for a
    /// read, the payload it fills. `None` on a legacy transport, whose reported
    /// used length carries no contract.
    writable: Option<u32>,
    data: Option<InFlightDma>,
}

/// What the used entry's reported length proves about the bytes the device wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrittenEvidence {
    /// A legacy (transitional) transport. VirtIO 1.2's legacy block interface
    /// tells drivers to ignore the reported used length, so the status byte is the
    /// only completion evidence this path reads.
    Ignored,
    /// A modern transport. The device's own report covers the first `len` bytes
    /// of the writable part, and nothing beyond them can be assumed written.
    Reported { len: u32, writable: u32 },
}

/// Whether this operation transfers a DMA payload.
fn transfers_data(op: RequestOp) -> bool {
    matches!(op, RequestOp::Read | RequestOp::Write)
}

/// Bytes the device may write into the chain of one request.
fn writable_bytes(op: RequestOp, data_len: usize) -> Result<u32, VirtIoError> {
    // Only a read lets the device fill the payload; a write returns the status
    // byte alone, and flush carries no payload at all.
    let payload = if op == RequestOp::Read { data_len } else { 0 };
    RESPONSE_LEN
        .checked_add(payload)
        .and_then(|total| u32::try_from(total).ok())
        .ok_or(VirtIoError::InvalidParam)
}

/// Confirms the device reports the reset status before initialization starts.
///
/// `Transport::begin_init` writes status zero and continues immediately, so it
/// never reads back whether the device finished resetting. The probe performs one
/// explicit reset and a bounded read-back first: the read count is fixed, so a
/// device that never reports zero fails the probe instead of keeping the boot in
/// an unbounded spin.
fn confirm_reset(transport: &mut impl Transport) -> Result<(), VirtIoError> {
    transport.set_status(DeviceStatus::empty());
    for _ in 0..RESET_CONFIRM_READS {
        if transport.get_status().is_empty() {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(VirtIoError::NotReady)
}

/// Whether the used report proves the status byte of this chain.
///
/// A legacy transport ignores the reported length by contract, so its status byte
/// is always read. A modern report covers only its first `len` bytes, and this
/// driver puts the status byte last in the writable part, so it is proven exactly
/// when the report reaches the whole chain.
fn status_is_proven(writable: Option<u32>, used: u32) -> bool {
    match writable {
        None => true,
        Some(writable) => used >= writable,
    }
}

/// Maps the device status and the written evidence to the request outcome.
///
/// A modern completion is only trusted as far as the device's own report reaches:
/// a read whose payload that report does not cover is a failure instead of a
/// successful transfer. A legacy transport ignores the reported length by
/// contract, so its status byte alone decides, and the unwritten sentinel can
/// never be read as success.
fn request_outcome(status: u8, evidence: WrittenEvidence) -> Result<(), VirtIoError> {
    match status {
        // VIRTIO_BLK_S_OK
        0 => match evidence {
            WrittenEvidence::Ignored => Ok(()),
            WrittenEvidence::Reported { len, writable } if len >= writable => Ok(()),
            WrittenEvidence::Reported { .. } => Err(VirtIoError::IoError),
        },
        // VIRTIO_BLK_S_UNSUPP
        2 => Err(VirtIoError::Unsupported),
        // VIRTIO_BLK_S_IOERR, the unwritten sentinel and any unknown status.
        _ => Err(VirtIoError::IoError),
    }
}

fn validate_request_direction(request: &rdif_block::OwnedRequest) -> Result<(), BlkError> {
    let Some(data) = request.data.as_ref() else {
        return Ok(());
    };
    let matches_operation = match request.op {
        RequestOp::Read => matches!(
            data.direction(),
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ),
        RequestOp::Write => matches!(
            data.direction(),
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ),
        RequestOp::Flush | RequestOp::WriteZeroes => false,
    };
    if matches_operation {
        Ok(())
    } else {
        Err(BlkError::InvalidRequest)
    }
}

// One task owns the queue and in-flight backing. The IRQ endpoint never
// accesses request memory; the transport is shared under the control lock.
struct VirtioBlockQueue<T: Transport + Send + 'static> {
    raw: Option<RawBlock<T>>,
    pending: Option<PendingRequest>,
    next_id: usize,
    info: QueueInfo,
    dma: DeviceDma,
}

impl<T: Transport + Send + 'static> HardwareQueue for VirtioBlockQueue<T> {
    fn id(&self) -> usize {
        self.info.id
    }

    fn info(&self) -> QueueInfo {
        self.info
    }

    fn dma(&self) -> &DeviceDma {
        &self.dma
    }

    fn submit_batch_owned(
        &mut self,
        requests: &mut OwnedRequestBatch,
        sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        let Self {
            raw,
            pending,
            next_id,
            info,
            dma,
        } = self;
        let Some(raw) = raw.as_mut() else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(BlkError::Io));
        };
        if let Err(error) = raw.control.lock().ensure_running() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if pending.is_some() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull);
        }
        let Some(request) = requests.front() else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Continue);
        };
        // Admission checks the request against this queue's own capability, so
        // backing prepared for another device scope never reaches a descriptor.
        if let Err(error) = validate_owned_request(*info, dma, request) {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if let Err(error) = validate_request_direction(request) {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if request.op == RequestOp::WriteZeroes {
            return BatchSubmitResult::new(
                0,
                BatchSubmitDisposition::Fatal(BlkError::NotSupported),
            );
        }
        // The legacy block interface tells drivers to ignore the used length, so
        // only a modern transport keeps the writable accounting this queue checks
        // against the device's own report.
        let writable = if raw.backing.rings.legacy() {
            None
        } else {
            match writable_bytes(request.op, request.data_len()) {
                Ok(writable) => Some(writable),
                Err(_) => {
                    return BatchSubmitResult::new(
                        0,
                        BatchSubmitDisposition::Fatal(BlkError::InvalidRequest),
                    );
                }
            }
        };
        let descriptors_needed = if request.is_data_op() { 3 } else { 2 };

        let control = Arc::clone(&raw.control);
        let control = control.lock();
        if let Err(error) = control.ensure_running() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if raw.backing.rings.available_desc() < descriptors_needed {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull);
        }
        let mut request = requests
            .pop_front()
            .expect("validated front request remains present");
        // SAFETY: This queue exclusively owns the prepared backing and retains
        // the in-flight value before publishing its descriptor.
        let data = request
            .data
            .take()
            .map(|data| unsafe { data.into_in_flight() });
        let mut request_pending = PendingRequest {
            id: RequestId::new(*next_id),
            token: 0,
            op: request.op,
            lba: request.lba,
            writable,
            data,
        };
        let token = match raw.submit(&mut request_pending) {
            Ok(token) => token,
            Err(error) => {
                // Publishing refused the chain before any descriptor became
                // visible, so this backing was never exposed to the device.
                request.data = request_pending.data.take().map(|data| {
                    // SAFETY: no descriptor names this backing yet.
                    unsafe { data.complete_after_quiesce() }
                        .into_cpu_buffer()
                        .prepare_for_device()
                });
                requests.push_front(request);
                let disposition = if error == VirtIoError::QueueFull {
                    BatchSubmitDisposition::QueueFull
                } else {
                    BatchSubmitDisposition::Fatal(BlkError::Io)
                };
                return BatchSubmitResult::new(0, disposition);
            }
        };
        request_pending.token = token;
        let id = request_pending.id;
        *next_id = next_id.wrapping_add(1);
        *pending = Some(request_pending);
        drop(control);
        sink.accepted(id);
        BatchSubmitResult::new(1, BatchSubmitDisposition::Continue)
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        let raw = self.raw.as_mut().ok_or(BlkError::Io)?;
        let mut control = raw.control.lock();
        control.ensure_running()?;
        if raw.backing.rings.should_notify() {
            // The notification is a memory-mapped register write, so the
            // published available index has to reach memory before it.
            raw.backing.rings.order_before_notify();
            control.transport.notify(0);
        }
        Ok(())
    }

    fn drain_completions(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        let Some(raw) = self.raw.as_mut() else {
            return Err(BlkError::Io);
        };
        let Some(pending) = self.pending.as_mut() else {
            return Ok(());
        };
        // One outstanding request can only produce one used entry. No entry is
        // not a completion, and a larger advance means the used ring moved for
        // something this queue never submitted: the runtime is told instead of
        // retiring the pending request on a guessed token. The state is read once
        // here; `pop_used` re-reads it as its own protection.
        match raw.used_state() {
            UsedState::Empty => return Ok(()),
            UsedState::Violated => return Err(BlkError::Io),
            UsedState::Ready => {}
        }
        let control = Arc::clone(&raw.control);
        let control = control.lock();
        control.ensure_running()?;
        let result = raw.complete(pending);
        if !matches!(
            result,
            Ok(()) | Err(VirtIoError::IoError | VirtIoError::Unsupported)
        ) {
            return Err(BlkError::Io);
        }
        let pending = self
            .pending
            .take()
            .expect("completion still owns pending request");
        // SAFETY: the device returned this exact chain in the used ring, so its
        // descriptors no longer name this backing, including when the reported
        // status is an I/O failure.
        let data = pending
            .data
            .map(|data| unsafe { data.complete_after_quiesce() });
        drop(control);
        sink.complete(CompletedRequest::new(
            pending.id,
            result.map_err(|_| BlkError::Io),
            data,
        ));
        Ok(())
    }

    fn shutdown(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        if let Some(raw) = self.raw.as_ref()
            && raw.control.lock().state != ResetState::Stopped
        {
            return Err(BlkError::TimedOut);
        }
        // A reset invalidates the used ring. Do not fabricate a used token or
        // reclaim an aborted request: the rings, the header and the response stay
        // retained together so nothing still reachable by the device is released.
        self.raw.take();
        if let Some(pending) = self.pending.take() {
            // SAFETY: The controller confirmed reset before queue teardown;
            // publication is permanently disabled by the shared reset state.
            let data = pending
                .data
                .map(|data| unsafe { data.complete_after_quiesce() });
            sink.complete(CompletedRequest::new(pending.id, Err(BlkError::Io), data));
        }
        Ok(())
    }
}

impl<T: Transport + Send + 'static> Drop for VirtioBlockQueue<T> {
    fn drop(&mut self) {
        let stopped = self
            .raw
            .as_ref()
            .is_none_or(|raw| raw.control.lock().stop() == ControllerState::Shutdown);
        // Without a confirmed reset the payload keeps its owner: dropping an
        // in-flight value quarantines it instead of releasing it, and the rings,
        // the header and the response stay retained by `QueueBacking`, which
        // `RawBlock` releases only after a confirmed reset.
        if let Some(pending) = self.pending.take()
            && stopped
        {
            // SAFETY: The reset read-back above proves that no DMA can reach this
            // backing, and no endpoint can restart the device.
            drop(
                pending
                    .data
                    .map(|data| unsafe { data.complete_after_quiesce() }),
            );
        }
    }
}

#[cfg(test)]
pub(super) mod test_support {
    //! Host-side doubles for one transport and one direct DMA capability.
    //!
    //! Neither models hardware. The DMA backend hands out device addresses from
    //! its own page-granular window, which is deliberately *not* the CPU pointer
    //! of the allocation: a test therefore addresses the rings through the queue
    //! it built, and any descriptor that leaked a CPU pointer stays visible. The
    //! transport records the placement a real MMIO transport would program.

    use alloc::alloc::{alloc_zeroed, dealloc};
    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicU64, Ordering},
    };

    use dma_api::{
        DmaAddr, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
        DmaDomainId, DmaError, DmaMapHandle, DmaOp,
    };
    use virtio_drivers::{
        Error as VirtIoError,
        transport::{DeviceStatus, DeviceType, InterruptStatus, Transport},
    };
    use zerocopy::{FromBytes, Immutable, IntoBytes};

    /// Backend that publishes a reserved device window over host allocations.
    struct ReservedWindowDma {
        /// Next device address this backend hands out.
        next_address: AtomicU64,
    }

    impl ReservedWindowDma {
        const fn new(first_address: u64) -> Self {
            Self {
                next_address: AtomicU64::new(first_address),
            }
        }

        /// Reserves a page-granular device range for one allocation.
        ///
        /// Page granularity keeps every reported address aligned the way the
        /// legacy page frame number requires, and keeps two allocations apart.
        fn reserve(&self, len: usize) -> u64 {
            let len = (len.max(1) as u64).div_ceil(4096) * 4096;
            self.next_address.fetch_add(len, Ordering::Relaxed)
        }
    }

    impl DmaOp for ReservedWindowDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            // The host heap is far above the address space a legacy page frame
            // number can express, and the device side of a real window is a
            // translation rather than the CPU pointer, so the fake publishes its
            // own device range while the bytes stay where the allocator put them.
            let device = self.reserve(layout.size());
            Some(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(device), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    /// Coherent backend whose device window starts at 1 GiB.
    static TEST_DMA: ReservedWindowDma = ReservedWindowDma::new(0x1000_0000);

    /// Coherent backend whose first device address is page frame zero.
    static ZERO_WINDOW_DMA: ReservedWindowDma = ReservedWindowDma::new(0);

    fn device(info: DmaDeviceInfo, backend: &'static ReservedWindowDma) -> dma_api::DeviceDma {
        dma_api::DeviceDma::new(info, backend)
    }

    fn coherent_info() -> DmaDeviceInfo {
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        )
    }

    /// The coherent capability a probed block device would receive.
    pub(super) fn test_dma() -> dma_api::DeviceDma {
        device(coherent_info(), &TEST_DMA)
    }

    /// A coherent capability whose first device address is page frame zero.
    pub(super) fn zero_window_dma() -> dma_api::DeviceDma {
        device(coherent_info(), &ZERO_WINDOW_DMA)
    }

    /// A requester the device tree described as cache-incoherent.
    pub(super) fn non_coherent_dma() -> dma_api::DeviceDma {
        device(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            &TEST_DMA,
        )
    }

    /// Transport that records the queue placement a real MMIO transport programs.
    pub(super) struct FakeTransport {
        legacy: bool,
        /// Whether the device reports an empty status once a reset is requested.
        confirms_reset: bool,
        status: DeviceStatus,
        /// Largest queue the device advertises.
        pub(super) max_queue_size: u32,
        /// Descriptor table base the transport was programmed with.
        pub(super) descriptors: u64,
        /// Driver area base the transport was programmed with.
        pub(super) driver_area: u64,
        /// Device area base the transport was programmed with.
        pub(super) device_area: u64,
        /// Number of queue notifications the driver issued.
        pub(super) notified: usize,
    }

    impl FakeTransport {
        pub(super) fn new(legacy: bool) -> Self {
            Self {
                legacy,
                confirms_reset: true,
                status: DeviceStatus::empty(),
                max_queue_size: 16,
                descriptors: 0,
                driver_area: 0,
                device_area: 0,
                notified: 0,
            }
        }

        /// A device that never acknowledges a reset.
        pub(super) fn refusing_reset() -> Self {
            Self {
                confirms_reset: false,
                ..Self::new(false)
            }
        }
    }

    impl Transport for FakeTransport {
        fn device_type(&self) -> DeviceType {
            DeviceType::Block
        }

        fn read_device_features(&mut self) -> u64 {
            1 << 32
        }

        fn write_driver_features(&mut self, _features: u64) {}

        fn max_queue_size(&mut self, _queue: u16) -> u32 {
            self.max_queue_size
        }

        fn notify(&mut self, _queue: u16) {
            self.notified += 1;
        }

        fn get_status(&self) -> DeviceStatus {
            if self.confirms_reset {
                self.status
            } else {
                DeviceStatus::ACKNOWLEDGE
            }
        }

        fn set_status(&mut self, status: DeviceStatus) {
            self.status = status;
        }

        fn set_guest_page_size(&mut self, _page_size: u32) {}

        fn requires_legacy_layout(&self) -> bool {
            self.legacy
        }

        fn queue_set(
            &mut self,
            _queue: u16,
            _size: u32,
            descriptors: u64,
            driver_area: u64,
            device_area: u64,
        ) {
            self.descriptors = descriptors;
            self.driver_area = driver_area;
            self.device_area = device_area;
        }

        fn queue_unset(&mut self, _queue: u16) {}

        fn queue_used(&mut self, _queue: u16) -> bool {
            false
        }

        fn ack_interrupt(&mut self) -> InterruptStatus {
            InterruptStatus::default()
        }

        fn read_config_generation(&self) -> u32 {
            0
        }

        fn read_config_space<T: FromBytes + IntoBytes>(
            &self,
            _offset: usize,
        ) -> Result<T, VirtIoError> {
            Err(VirtIoError::ConfigSpaceTooSmall)
        }

        fn write_config_space<T: IntoBytes + Immutable>(
            &mut self,
            _offset: usize,
            _value: T,
        ) -> Result<(), VirtIoError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::FakeTransport, *};

    #[test]
    fn reset_releases_rings_only_after_the_device_confirms() {
        let mut control = TransportControl {
            transport: FakeTransport::refusing_reset(),
            state: ResetState::Running,
        };
        // The device keeps reporting a live status, so the transport stays in
        // reset and no owner may release its rings yet.
        assert!(matches!(
            control.stop(),
            ControllerState::RegisterPending { retry_after } if retry_after == RESET_RETRY_DELAY
        ));
        assert_eq!(control.state, ResetState::Resetting);
        assert!(matches!(
            control.stop(),
            ControllerState::RegisterPending { .. }
        ));
        assert_eq!(control.state, ResetState::Resetting);

        let mut control = TransportControl {
            transport: FakeTransport::new(false),
            state: ResetState::Running,
        };
        assert!(matches!(control.stop(), ControllerState::Shutdown));
        assert_eq!(control.state, ResetState::Stopped);
    }

    #[test]
    fn completed_status_requires_the_whole_writable_chain() {
        let reported = |len, writable| WrittenEvidence::Reported { len, writable };

        // A modern read whose report does not cover the payload is not a
        // successful transfer, even when the device reports completion.
        assert_eq!(
            request_outcome(0, reported(512, 513)),
            Err(VirtIoError::IoError)
        );
        assert_eq!(request_outcome(0, reported(513, 513)), Ok(()));
        // A write, flush or zero-range request only ever writes the status byte.
        assert_eq!(request_outcome(0, reported(1, 1)), Ok(()));
        assert_eq!(
            request_outcome(0, reported(0, 1)),
            Err(VirtIoError::IoError)
        );
        // Device-reported failures stay failures whatever the length is.
        assert_eq!(
            request_outcome(1, reported(1, 1)),
            Err(VirtIoError::IoError)
        );
        assert_eq!(
            request_outcome(1, reported(513, 513)),
            Err(VirtIoError::IoError)
        );
        assert_eq!(
            request_outcome(2, reported(1, 1)),
            Err(VirtIoError::Unsupported)
        );
        assert_eq!(
            request_outcome(2, reported(1, 513)),
            Err(VirtIoError::Unsupported)
        );
        // An unknown status, including the unwritten sentinel, is never a success.
        assert_eq!(
            request_outcome(9, reported(513, 513)),
            Err(VirtIoError::IoError)
        );
        assert_eq!(
            request_outcome(3, reported(513, 513)),
            Err(VirtIoError::IoError)
        );

        // The legacy block interface tells drivers to ignore the used length, so
        // the status byte decides and a transitional device that reports zero or
        // an arbitrary length is still a legal completion.
        assert_eq!(request_outcome(0, WrittenEvidence::Ignored), Ok(()));
        assert_eq!(
            request_outcome(1, WrittenEvidence::Ignored),
            Err(VirtIoError::IoError)
        );
        assert_eq!(
            request_outcome(2, WrittenEvidence::Ignored),
            Err(VirtIoError::Unsupported)
        );
        assert_eq!(
            request_outcome(3, WrittenEvidence::Ignored),
            Err(VirtIoError::IoError)
        );
    }

    #[test]
    fn writable_bytes_covers_the_status_byte_and_read_payloads() {
        assert_eq!(writable_bytes(RequestOp::Flush, 0), Ok(RESPONSE_LEN as u32));
        assert_eq!(writable_bytes(RequestOp::WriteZeroes, 0), Ok(1));
        assert_eq!(writable_bytes(RequestOp::Write, 512), Ok(1));
        assert_eq!(writable_bytes(RequestOp::Read, 512), Ok(1 + 512));
        // A payload that the used-length field cannot express is refused.
        assert_eq!(
            writable_bytes(RequestOp::Read, u32::MAX as usize),
            Err(VirtIoError::InvalidParam)
        );
        assert_eq!(
            writable_bytes(RequestOp::Read, usize::MAX),
            Err(VirtIoError::InvalidParam)
        );
    }

    #[test]
    fn a_short_modern_report_leaves_the_status_byte_unproven() {
        // The status byte is the last writable byte of the chain, so a report that
        // stops before the end cannot prove what the device wrote there.
        assert!(!status_is_proven(Some(513), 512));
        assert!(!status_is_proven(Some(1), 0));
        assert!(status_is_proven(Some(513), 513));
        assert!(status_is_proven(Some(1), 1));
        // The legacy interface ignores the reported length entirely.
        assert!(status_is_proven(None, 0));
        assert!(status_is_proven(None, u32::MAX));
    }

    #[test]
    fn initial_reset_waits_for_the_device_to_report_zero() {
        // A device that already reports the reset status needs no waiting.
        assert_eq!(confirm_reset(&mut FakeTransport::new(false)), Ok(()));
        // A device that never reports zero fails the probe instead of spinning.
        assert_eq!(
            confirm_reset(&mut FakeTransport::refusing_reset()),
            Err(VirtIoError::NotReady)
        );
    }
}
