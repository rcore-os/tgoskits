//! Synchronous device stub and separate CPU/device addresses for host tests.

use alloc::{
    alloc::{alloc_zeroed, dealloc},
    boxed::Box,
    sync::Arc,
    vec::Vec,
};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::sync::Mutex;

use ax_virtio_transport::{
    Config, Device, DeviceType, Doorbell, Error, InterruptSource, InterruptStatus, Notify,
    QueueAddresses, Registers, Result, VERSION_1,
};
use dma_api::{
    DeviceDma, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
    DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};
use rdif_block::{CompletedRequest, CompletionSink, RequestId, SubmissionSink};

pub(super) const DRIVER_OK: u8 = 4;
pub(super) const FEATURES_OK: u8 = 8;

#[derive(Default)]
pub(super) struct Recorded {
    pub accepted: Option<RequestId>,
    pub completed: Option<CompletedRequest>,
}

impl SubmissionSink for Recorded {
    fn accepted(&mut self, id: RequestId) {
        assert!(self.accepted.replace(id).is_none());
    }
}

impl CompletionSink for Recorded {
    fn complete(&mut self, request: CompletedRequest) {
        assert!(self.completed.replace(request).is_none());
    }
}

pub(super) struct FakeDevice {
    pub legacy: bool,
    pub features: u64,
    pub refuse_features: bool,
    pub initial_reset_reads: usize,
    pub stop_reset_reads: usize,
    pub refuse_ready: bool,
}

impl Default for FakeDevice {
    fn default() -> Self {
        Self {
            legacy: false,
            features: VERSION_1 | super::FLUSH,
            refuse_features: false,
            initial_reset_reads: 0,
            stop_reset_reads: 0,
            refuse_ready: false,
        }
    }
}

impl FakeDevice {
    pub(super) fn device(self) -> (Device, Arc<Mutex<Observation>>) {
        let observation = Arc::new(Mutex::new(Observation::default()));
        let irq = FakeIrq(Arc::clone(&observation));
        let regs = FakeRegisters {
            config: self,
            observation: Arc::clone(&observation),
        };
        // SAFETY: Both stub endpoints use the same test-owned state. The
        // synchronous tests perform all simulated DMA themselves.
        let device = unsafe {
            Device::new(
                DeviceType::Block,
                regs.config.legacy,
                Box::new(regs),
                Box::new(irq),
            )
        };
        (device, observation)
    }
}

pub(super) struct Observation {
    status: u8,
    remaining_reset_reads: usize,
    pub status_writes: Vec<u8>,
    pub status_reads: usize,
    pub dropped_status_writes: usize,
    pub programmed: Option<QueueAddresses>,
    pub doorbells: usize,
    pub irq: InterruptStatus,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            status: 0,
            remaining_reset_reads: 0,
            status_writes: Vec::new(),
            status_reads: 0,
            dropped_status_writes: 0,
            programmed: None,
            doorbells: 0,
            irq: InterruptStatus::empty(),
        }
    }
}

struct FakeRegisters {
    config: FakeDevice,
    observation: Arc<Mutex<Observation>>,
}

impl Registers for FakeRegisters {
    fn status(&self) -> u8 {
        let mut state = self.observation.lock().unwrap();
        state.status_reads += 1;
        if state.remaining_reset_reads > 0 {
            state.remaining_reset_reads -= 1;
            DRIVER_OK
        } else {
            state.status
        }
    }

    fn set_status(&mut self, value: u8) {
        let mut state = self.observation.lock().unwrap();
        state.status_writes.push(value);
        if value == 0 {
            state.remaining_reset_reads = if state.programmed.is_some() {
                self.config.stop_reset_reads
            } else {
                self.config.initial_reset_reads
            };
            state.status = 0;
        } else if state.remaining_reset_reads > 0 {
            state.dropped_status_writes += 1;
        } else {
            state.status = value;
            if self.config.refuse_features {
                state.status &= !FEATURES_OK;
            }
            if self.config.refuse_ready {
                state.status &= !DRIVER_OK;
            }
        }
    }

    fn features(&mut self) -> u64 {
        self.config.features
    }

    fn set_features(&mut self, _value: u64) {}

    fn generation(&self) -> u32 {
        0
    }

    fn read(&self, offset: usize, width: Config) -> Result<u32> {
        match (offset, width) {
            (0, Config::U32) => Ok(2048),
            (4, Config::U32) => Ok(0),
            _ => Err(Error::ConfigSpaceTooSmall),
        }
    }

    fn write(&mut self, _offset: usize, _width: Config, _value: u32) -> Result<()> {
        Ok(())
    }

    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        if index != 0 || size > 64 {
            return Err(Error::BadQueue);
        }
        Ok(Box::new(FakeDoorbell(Arc::clone(&self.observation))))
    }

    unsafe fn enable_queue(&mut self, _index: u16, _size: u16, addresses: QueueAddresses) {
        self.observation.lock().unwrap().programmed = Some(addresses);
    }
}

struct FakeDoorbell(Arc<Mutex<Observation>>);

impl Notify for FakeDoorbell {
    fn notify(&self) {
        self.0.lock().unwrap().doorbells += 1;
    }
}

struct FakeIrq(Arc<Mutex<Observation>>);

impl InterruptSource for FakeIrq {
    fn ack(&mut self) -> InterruptStatus {
        let mut state = self.0.lock().unwrap();
        let irq = state.irq;
        state.irq = InterruptStatus::empty();
        irq
    }
}

pub(super) struct WindowDma {
    next_address: AtomicU64,
    pub allocations: AtomicUsize,
    pub live: AtomicUsize,
}

impl WindowDma {
    pub(super) fn capability(base: u64, coherency: DmaCoherency) -> (DeviceDma, Arc<Self>) {
        let backend = Arc::new(Self {
            next_address: AtomicU64::new(base),
            allocations: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
        });
        let info = DmaDeviceInfo::new(
            DmaDomainId::Direct,
            coherency,
            DmaConstraints::new(u64::MAX),
        );
        let op: Arc<dyn dma_api::DmaOp> = backend.clone();
        (DeviceDma::new_shared(info, op).unwrap(), backend)
    }
}

// SAFETY: The backend supplies distinct aligned allocations and keeps their
// device ranges separate. Only synchronous test code simulates device access.
unsafe impl DmaAllocation for WindowDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _constraints: DmaConstraints,
        layout: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        // SAFETY: `layout` describes the requested DMA allocation.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        let len = (layout.size().max(1) as u64).div_ceil(4096) * 4096;
        let device = self.next_address.fetch_add(len, Ordering::Relaxed);
        self.allocations.fetch_add(1, Ordering::Relaxed);
        self.live.fetch_add(1, Ordering::Relaxed);
        // SAFETY: The host allocation and its simulated device range stay
        // live until this backend deallocates the returned handle.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(device), layout) })
    }

    unsafe fn dealloc_contiguous(
        &self,
        handle: DmaAllocHandle,
    ) -> core::result::Result<(), DmaError> {
        // SAFETY: The owner returns the pointer and layout allocated above.
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        self.live.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _constraints: DmaConstraints,
        _layout: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn dealloc_coherent(
        &self,
        _handle: DmaAllocHandle,
    ) -> core::result::Result<(), DmaError> {
        Ok(())
    }
}

// SAFETY: This stub does not provide any streaming mappings.
unsafe impl DmaStreaming for WindowDma {
    unsafe fn map_streaming(
        &self,
        _constraints: DmaConstraints,
        _addr: NonNull<u8>,
        _size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> core::result::Result<DmaMapHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> core::result::Result<(), DmaError> {
        Ok(())
    }
}

impl DmaBinding for WindowDma {}

impl DmaCache for WindowDma {}
