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
use core::{
    mem::{self, ManuallyDrop},
    time::Duration,
};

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

use self::queue::{Buffer, SplitQueue};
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

struct RawBlock<T: Transport> {
    control: Arc<RawSpinLock<TransportControl<T>>>,
    // The device may still reach these rings until a reset is confirmed, so the
    // queue is released explicitly instead of by `Drop`.
    queue: ManuallyDrop<SplitQueue>,
    device: DeviceInfo,
    flush_supported: bool,
}

impl<T: Transport> RawBlock<T> {
    fn new(mut transport: T, dma: &DeviceDma) -> Result<Self, VirtIoError> {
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
        let queue = SplitQueue::new(&mut transport, 0, dma)?;
        transport.finish_init();
        let mut device = DeviceInfo::new(capacity, SECTOR_SIZE);
        device.read_only = features.contains(BlockFeatures::READ_ONLY);
        device.name = Some("virtio-blk");
        Ok(Self {
            control: Arc::new(RawSpinLock::new(TransportControl {
                transport,
                state: ResetState::Running,
            })),
            queue: ManuallyDrop::new(queue),
            device,
            flush_supported: features.contains(BlockFeatures::FLUSH),
        })
    }

    fn has_completion(&self) -> bool {
        self.queue.has_used_entry()
    }

    fn submit(&mut self, pending: &mut PendingRequest) -> Result<u16, VirtIoError> {
        let header = Buffer::new(pending.header.dma_addr(), HEADER_LEN, false)?;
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
        let response = Buffer::new(pending.response.dma_addr(), RESPONSE_LEN, true)?;
        let mut chain = [header; 3];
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
        // SAFETY: the pending request owns the header, the response and, for a
        // data transfer, the in-flight backing. It keeps all of them until the
        // token returned here is reclaimed, and every buffer names a device range
        // of the capability that validated this request.
        unsafe { self.queue.add(&chain[..len]) }
    }

    fn complete(&mut self, pending: &mut PendingRequest) -> Result<(), VirtIoError> {
        // The sole queue owner reclaims exactly this token; a used entry for any
        // other chain is refused instead of retiring this request.
        self.queue.pop_used(pending.token)?;
        match pending.response.read_from_device() {
            0 => Ok(()),
            2 => Err(VirtIoError::Unsupported),
            _ => Err(VirtIoError::IoError),
        }
    }
}

impl<T: Transport> Drop for RawBlock<T> {
    fn drop(&mut self) {
        // Drop must never spin waiting for hardware. If the single reset
        // observation is inconclusive, ManuallyDrop retains the DMA rings, which
        // leaves their device-visible addresses with their owner.
        if self.control.lock().stop() == ControllerState::Shutdown {
            // SAFETY: Reset completion was observed under the same lock that
            // excludes publication. No endpoint can restart this transport, so no
            // device access to the rings can follow this release.
            unsafe { ManuallyDrop::drop(&mut self.queue) }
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
    header: ContiguousBox<[u8; HEADER_LEN]>,
    response: ContiguousBox<u8>,
    data: Option<InFlightDma>,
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
        let request_type: u32 = match request.op {
            RequestOp::Read => 0,
            RequestOp::Write => 1,
            RequestOp::Flush => 4,
            RequestOp::WriteZeroes => {
                return BatchSubmitResult::new(
                    0,
                    BatchSubmitDisposition::Fatal(BlkError::NotSupported),
                );
            }
        };
        // The header and the response are request backing as well: both come from
        // the same capability and stay owned by this request until the device is
        // done with them.
        let Ok(mut header) = dma.contiguous_box_zero::<[u8; HEADER_LEN]>(DmaDirection::ToDevice)
        else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(BlkError::Io));
        };
        let Ok(mut response) = dma.contiguous_box_zero::<u8>(DmaDirection::FromDevice) else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(BlkError::Io));
        };
        let mut header_value = [0_u8; HEADER_LEN];
        header_value[..4].copy_from_slice(&request_type.to_le_bytes());
        // Flush addresses the whole device and requires sector zero.
        if request.is_data_op() {
            header_value[8..].copy_from_slice(&request.lba.to_le_bytes());
        }
        header.write_for_device(header_value);
        // An unwritten response must not be mistaken for a success.
        response.write_for_device(RESPONSE_UNWRITTEN);
        let descriptors_needed = if request.is_data_op() { 3 } else { 2 };

        let control = Arc::clone(&raw.control);
        let control = control.lock();
        if let Err(error) = control.ensure_running() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if raw.queue.available_desc() < descriptors_needed {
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
            header,
            response,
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
        if raw.queue.should_notify() {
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
        if !raw.has_completion() {
            return Ok(());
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
        // reclaim an aborted request: the queue and the request backing stay
        // retained so nothing still reachable by the device is released.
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
        if let Some(pending) = self.pending.take() {
            if stopped {
                // SAFETY: The reset read-back above proves that no DMA can reach
                // this backing, and no endpoint can restart the device.
                drop(
                    pending
                        .data
                        .map(|data| unsafe { data.complete_after_quiesce() }),
                );
            } else {
                // A failed reset retains the header and response storage as well
                // as the rings, because the device may still name them.
                mem::forget(pending);
            }
        }
        // RawBlock retains the rings unless reset completion is confirmed.
    }
}

#[cfg(test)]
pub(super) mod test_support {
    //! Host-side doubles for one transport and one direct DMA capability.
    //!
    //! Neither models hardware. The DMA backend reports identity device
    //! addresses, so a test can act as the device on the same bytes, and the
    //! transport records the addresses a real MMIO transport would program.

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

    struct IdentityDma;

    /// First device address handed out by the fake backend.
    static NEXT_DEVICE_ADDRESS: AtomicU64 = AtomicU64::new(0x1000_0000);

    /// Reserves a page-granular device range for one allocation.
    ///
    /// Page granularity keeps every reported address aligned the way the legacy
    /// page frame number requires, and keeps two allocations distinguishable.
    fn reserve_device_range(len: usize) -> u64 {
        let len = (len.max(1) as u64).div_ceil(4096) * 4096;
        NEXT_DEVICE_ADDRESS.fetch_add(len, Ordering::Relaxed)
    }

    impl DmaOp for IdentityDma {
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
            // number can express, so the fake publishes a reserved low device
            // range while the bytes stay where the allocator placed them.
            let device = reserve_device_range(layout.size());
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

    static IDENTITY_DMA: IdentityDma = IdentityDma;

    /// Creates one coherent direct capability over the identity backend.
    pub(super) fn identity_dma() -> dma_api::DeviceDma {
        dma_api::DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &IDENTITY_DMA,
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
}
