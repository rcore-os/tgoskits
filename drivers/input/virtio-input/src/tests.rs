use alloc::{
    alloc::{alloc_zeroed, dealloc},
    boxed::Box,
    sync::Arc,
};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
};

use ax_virtio_queue::{AVAIL_IDX, AVAIL_RING, USED_ELEMENT_LEN, USED_IDX, USED_RING};
use ax_virtio_transport::{
    Config, Doorbell, InterruptSource, InterruptStatus, Notify, QueueAddresses, Registers,
    VERSION_1,
};
use dma_api::{
    DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaError, DmaMapHandle, DmaStreaming,
};

use super::*;

#[test]
fn reads_input_configuration_without_consuming_the_irq() {
    let (device, dma, hardware) = fixture(true, false);
    // SAFETY: the fixture creates these endpoints and DMA for one fake device.
    let mut input = unsafe { Input::new(device, &dma) }.unwrap();
    let mut irq = input.take_interrupt().unwrap();
    assert!(matches!(input.take_interrupt(), Err(Error::AlreadyUsed)));

    assert_eq!(input.name().unwrap(), "keyboard");
    let id = input.ids().unwrap();
    assert_eq!(
        (id.bus_type, id.vendor, id.product, id.version),
        (6, 0x1234, 3, 1)
    );

    assert!(input.event_bits(1, &mut []).unwrap());
    let mut bitmap = [0xcc; 4];
    assert!(input.event_bits(1, &mut bitmap).unwrap());
    assert_eq!(bitmap, [0xa5, 0x80, 0xcc, 0xcc]);
    assert!(!input.event_bits(2, &mut bitmap).unwrap());
    assert_eq!(input.prop_bits(&mut bitmap[..1]).unwrap(), 1);
    assert_eq!(bitmap, [0x01, 0x80, 0xcc, 0xcc]);
    let abs = input.abs_info(5).unwrap();
    assert_eq!(
        (abs.min, abs.max, abs.fuzz, abs.flat, abs.res),
        (-10, 256, 1, 2, 3)
    );
    assert_eq!(input.abs_info(6), Err(Error::IoError));
    assert_eq!(input.event_bits(0xff, &mut bitmap), Err(Error::IoError));
    assert_eq!(bitmap, [0x01, 0x80, 0xcc, 0xcc]);

    assert_eq!(input.read_event(), Err(Error::NotReady));
    assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 0);
    assert_eq!(irq.ack(), InterruptStatus::QUEUE_INTERRUPT);
    assert_eq!(irq.ack(), InterruptStatus::empty());
}

#[test]
fn returns_signed_events_reposts_and_rejects_short_completions() {
    for legacy in [false, true] {
        let (device, dma, hardware) = fixture(legacy, false);
        // SAFETY: the fixture creates these endpoints and DMA for one fake device.
        let mut input = unsafe { Input::new(device, &dma) }.unwrap();
        let backing = input.backing.as_mut().unwrap();
        assert_eq!(hardware.queues.load(Ordering::Relaxed), 0b11);
        assert_eq!(available_index(&backing.events), QUEUE_SIZE as u16);
        assert_eq!(hardware.kicks.load(Ordering::Relaxed), 1);

        let token = 7_u16;
        let index = backing.slots[usize::from(token)].unwrap();
        backing
            .buffers
            .set_cpu(index, [2, 0, 8, 0, 0xfd, 0xff, 0xff, 0xff]);
        complete(&backing.events, 0, token.into(), EVENT_SIZE as u32);
        assert_eq!(
            input.read_event().unwrap(),
            InputEvent {
                event_type: 2,
                code: 8,
                value: -3,
            }
        );
        let queue = &input.backing.as_ref().unwrap().events;
        assert_eq!(available_index(queue), QUEUE_SIZE as u16 + 1);
        assert_eq!(available_token(queue, 0), token);
        assert_eq!(hardware.kicks.load(Ordering::Relaxed), 2);
        assert_eq!(hardware.acknowledgements.load(Ordering::Relaxed), 0);

        complete(queue, 1, token.into(), EVENT_SIZE as u32 - 1);
        assert_eq!(input.read_event(), Err(Error::BadQueue));
        assert_eq!(input.read_event(), Err(Error::BadQueue));
        let queue = &input.backing.as_ref().unwrap().events;
        assert_eq!(available_index(queue), QUEUE_SIZE as u16 + 1);
        let allocations = hardware.allocations.load(Ordering::Relaxed);
        assert!(allocations > 0);
        assert_eq!(hardware.frees.load(Ordering::Relaxed), 0);
        input.shutdown().unwrap();
        assert!(!hardware.running.load(Ordering::Relaxed));
        assert_eq!(hardware.frees.load(Ordering::Relaxed), allocations);
    }
}

#[test]
fn reset_timeout_keeps_published_dma_owned() {
    let (device, dma, hardware) = fixture(false, true);
    // SAFETY: the fixture creates these endpoints and DMA for one fake device.
    let input = unsafe { Input::new(device, &dma) }.unwrap();
    let allocations = hardware.allocations.load(Ordering::Relaxed);
    assert!(allocations > 0);
    assert_eq!(input.shutdown(), Err(Error::ResetTimeout));
    assert!(hardware.running.load(Ordering::Relaxed));
    // This test intentionally exercises quarantine. The small, private
    // allocations are not reused or exposed to another fixture.
    assert_eq!(hardware.frees.load(Ordering::Relaxed), 0);
}

fn fixture(legacy: bool, refuse_reset: bool) -> (Device, DeviceDma, Arc<Hardware>) {
    let hardware = Arc::new(Hardware {
        refuse_reset,
        next_addr: AtomicUsize::new(0x1000),
        ..Hardware::default()
    });
    let dma = DeviceDma::new_shared(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        hardware.clone(),
    )
    .unwrap();
    // SAFETY: the fake control and IRQ endpoints refer to this fixture alone.
    let device = unsafe {
        Device::new(
            DeviceType::Input,
            legacy,
            Box::new(Control {
                hardware: hardware.clone(),
                status: 0,
                selector: 0,
                subselector: 0,
            }),
            Box::new(Irq(hardware.clone(), InterruptStatus::QUEUE_INTERRUPT)),
        )
    };
    (device, dma, hardware)
}

fn available_index(queue: &Ring) -> u16 {
    // SAFETY: AVAIL_IDX is the aligned atomic index in the live queue.
    let index = unsafe { AtomicU16::from_ptr(queue.driver_area().add(AVAIL_IDX).cast()) };
    u16::from_le(index.load(Ordering::Acquire))
}

fn available_token(queue: &Ring, slot: usize) -> u16 {
    // SAFETY: the test reads only a valid slot in the live queue's driver area.
    u16::from_le(unsafe {
        queue
            .driver_area()
            .add(AVAIL_RING + slot * size_of::<u16>())
            .cast::<u16>()
            .read_volatile()
    })
}

fn complete(queue: &Ring, slot: usize, token: u32, len: u32) {
    // SAFETY: the fixture acts as the sole device and writes one aligned used
    // element within the ring before publishing the index.
    unsafe {
        let base = queue.device_area();
        let entry = base.add(USED_RING + slot * USED_ELEMENT_LEN).cast::<u32>();
        entry.write_volatile(token.to_le());
        entry.add(1).write_volatile(len.to_le());
        AtomicU16::from_ptr(base.add(USED_IDX).cast())
            .store(((slot + 1) as u16).to_le(), Ordering::Release);
    }
}

struct Control {
    hardware: Arc<Hardware>,
    status: u8,
    selector: u8,
    subselector: u8,
}

impl Registers for Control {
    fn status(&self) -> u8 {
        self.status
    }

    fn set_status(&mut self, value: u8) {
        if value == 0 && self.hardware.refuse_reset && self.status != 0 {
            return;
        }
        self.status = value;
        self.hardware
            .running
            .store(value & 4 != 0, Ordering::Relaxed);
    }

    fn features(&mut self) -> u64 {
        VERSION_1
    }

    fn set_features(&mut self, _: u64) {}

    fn generation(&self) -> u32 {
        0
    }

    fn read(&self, offset: usize, width: Config) -> Result<u32> {
        assert_eq!(width, Config::U8);
        let bytes: &[u8] = match (self.selector, self.subselector) {
            (0x01, 0) => b"keyboard",
            (0x03, 0) => &[6, 0, 0x34, 0x12, 3, 0, 1, 0],
            (0x10, 0) => &[0x01, 0x80],
            (0x11, 1) => &[0xa5, 0x80],
            (0x11, 0xff) => &[0; 129],
            (0x12, 5) => &[
                0xf6, 0xff, 0xff, 0xff, 0, 1, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0,
            ],
            _ => &[],
        };
        if offset == 2 {
            return Ok(bytes.len() as u32);
        }
        offset
            .checked_sub(8)
            .and_then(|index| bytes.get(index))
            .copied()
            .map(u32::from)
            .ok_or(Error::ConfigSpaceTooSmall)
    }

    fn write(&mut self, offset: usize, width: Config, value: u32) -> Result<()> {
        assert_eq!(width, Config::U8);
        match offset {
            0 => self.selector = value as u8,
            1 => self.subselector = value as u8,
            _ => return Err(Error::InvalidParam),
        }
        Ok(())
    }

    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        assert!(matches!(index, EVENT_QUEUE | STATUS_QUEUE));
        assert_eq!(usize::from(size), QUEUE_SIZE);
        Ok(Box::new(Kick(self.hardware.clone())))
    }

    unsafe fn enable_queue(&mut self, index: u16, _: u16, _: QueueAddresses) {
        self.hardware.queues.fetch_or(1 << index, Ordering::Relaxed);
    }
}

struct Kick(Arc<Hardware>);

impl Notify for Kick {
    fn notify(&self) {
        assert!(self.0.running.load(Ordering::Relaxed));
        self.0.kicks.fetch_add(1, Ordering::Relaxed);
    }
}

struct Irq(Arc<Hardware>, InterruptStatus);

impl InterruptSource for Irq {
    fn ack(&mut self) -> InterruptStatus {
        self.0.acknowledgements.fetch_add(1, Ordering::Relaxed);
        mem::take(&mut self.1)
    }
}

#[derive(Default)]
struct Hardware {
    refuse_reset: bool,
    running: AtomicBool,
    next_addr: AtomicUsize,
    allocations: AtomicUsize,
    frees: AtomicUsize,
    queues: AtomicUsize,
    kicks: AtomicUsize,
    acknowledgements: AtomicUsize,
}

// SAFETY: the mock allocates private host storage for each synthetic guest
// physical range. Each returned handle carries its unique CPU allocation.
unsafe impl DmaAllocation for Hardware {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        // All fixture layouts use alignment no greater than 4 KiB.
        assert!(layout.align() <= 4096);
        let size = layout.size().next_multiple_of(4096);
        let guest_addr = self.next_addr.fetch_add(size, Ordering::Relaxed) as u64;
        constraints.validate_range(guest_addr.into(), layout.size())?;
        // SAFETY: the DMA API supplies a valid nonempty layout.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        self.allocations.fetch_add(1, Ordering::Relaxed);
        // SAFETY: storage is uniquely owned by this handle until deallocation.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, guest_addr.into(), layout) })
    }

    unsafe fn dealloc_contiguous(
        &self,
        handle: DmaAllocHandle,
    ) -> core::result::Result<(), DmaError> {
        assert!(!self.running.load(Ordering::Relaxed));
        self.frees.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the handle came from alloc_contiguous and the device stopped.
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        // SAFETY: the fake device and the CPU use the same storage.
        unsafe { self.alloc_contiguous(constraints, layout) }
    }

    unsafe fn dealloc_coherent(
        &self,
        handle: DmaAllocHandle,
    ) -> core::result::Result<(), DmaError> {
        // SAFETY: alloc_coherent uses the same allocator and handle.
        unsafe { self.dealloc_contiguous(handle) }
    }
}

// SAFETY: the fixture never creates streaming mappings.
unsafe impl DmaStreaming for Hardware {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> core::result::Result<DmaMapHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> core::result::Result<(), DmaError> {
        unreachable!()
    }
}

impl DmaBinding for Hardware {}
impl DmaCache for Hardware {}
