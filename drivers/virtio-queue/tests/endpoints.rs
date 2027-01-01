//! Host-only split-ring contract checks. This does not prove a hardware IRQ.
//! The PLIC system fixture uses a real QEMU entropy device instead.
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    num::NonZeroUsize,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ax_virtio_queue::{Buffer, SplitRing, USED_IDX, USED_RING};
use ax_virtio_transport::{
    Config, Device, DeviceType, Doorbell, Error, InterruptSource, InterruptStatus, Notify,
    QueueAddresses, Registers, Result, VERSION_1,
};
use dma_api::{
    DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};

#[test]
fn queue_endpoints_preserve_selection_publication_and_completion_ownership() {
    let memory = Arc::new(Memory::default());
    let dma = DeviceDma::new_shared(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        memory.clone(),
    )
    .unwrap();
    let state = Arc::new(Mutex::new(State::default()));
    // SAFETY: both synthetic endpoints exclusively describe this host fixture.
    // The device never accesses memory asynchronously; reset clears its queues.
    let mut device = unsafe {
        Device::new(
            DeviceType::EntropySource,
            false,
            Box::new(Control {
                status: 0,
                state: state.clone(),
            }),
            Box::new(NoInterrupt),
        )
    };
    device.negotiate(0, 0).unwrap();
    let regions = SplitRing::<4>::allocate(&mut device, 0, &dma).unwrap();
    let other_regions = SplitRing::<4>::allocate(&mut device, 1, &dma).unwrap();
    assert!(state.lock().unwrap().addresses.iter().all(Option::is_none));
    let live = memory.live.load(Ordering::Relaxed);
    assert_eq!(
        SplitRing::<4>::allocate(&mut device, 2, &dma).err(),
        Some(Error::BadMapping)
    );
    assert_eq!(
        memory.live.load(Ordering::Relaxed),
        live,
        "failed preparation leaked DMA"
    );
    // SAFETY: both sets of regions came from this exact device and binding;
    // this fixture resets it before dropping any programmed region.
    let mut ring = unsafe { SplitRing::program(&mut device, regions) };
    let mut other_ring = unsafe { SplitRing::program(&mut device, other_regions) };
    device.finish().unwrap();
    let mut interrupt = device.take_interrupt().unwrap();
    assert_eq!(device.take_interrupt().err(), Some(Error::AlreadyUsed));
    assert!(interrupt.ack().is_empty());

    let backing = dma
        .contiguous_array_zero::<u8>(8, DmaDirection::FromDevice)
        .unwrap();
    let a = Buffer::new(backing.dma_addr(), 4, true).unwrap();
    let b = Buffer::new(backing.dma_addr().checked_add(4).unwrap(), 4, true).unwrap();
    // SAFETY: disjoint parts of the live backing allocation are held until
    // successful reclaim. The synthetic device only observes ring bytes.
    let token = unsafe { ring.add(&[a, b]) }.unwrap();
    assert_eq!(ring.reclaim(token, Some(8)), Err(Error::NotReady));
    assert_eq!(ring.available_desc(), 2);
    ring.notify();
    let second_backing = dma
        .contiguous_array_zero::<u8>(4, DmaDirection::FromDevice)
        .unwrap();
    let second = Buffer::new(second_backing.dma_addr(), 4, true).unwrap();
    // SAFETY: this distinct backing is also retained until reclaim.
    let other_token = unsafe { other_ring.add(&[second]) }.unwrap();
    other_ring.notify();
    assert_eq!(state.lock().unwrap().notifications, vec![0, 1]);

    let first = state.lock().unwrap().addresses[0].unwrap();
    let other = state.lock().unwrap().addresses[1].unwrap();
    // SAFETY: these addresses are the CPU-identical host DMA allocations
    // programmed above. The fixture is the sole device-side writer and every
    // offset is inside the four-slot used area; no access is concurrent.
    unsafe {
        let used = first.device.as_u64() as usize as *mut u8;
        used.add(USED_RING)
            .cast::<u32>()
            .write_volatile(u32::from(token).to_le());
        used.add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(8u32.to_le());
        // Two descriptors are only ONE published chain, not two completions.
        used.add(USED_IDX)
            .cast::<u16>()
            .write_volatile(2u16.to_le());
    }
    assert_eq!(ring.reclaim(token, Some(8)), Err(Error::IoError));
    assert_eq!(ring.available_desc(), 2, "overrun reclaimed DMA ownership");
    // SAFETY: restore a valid publication in this synchronous fixture, then
    // publish a foreign head and an oversized length at the same used slot.
    unsafe {
        let used = first.device.as_u64() as usize as *mut u8;
        used.add(USED_IDX)
            .cast::<u16>()
            .write_volatile(1u16.to_le());
        used.add(USED_RING)
            .cast::<u32>()
            .write_volatile(u32::from(token + 1).to_le());
    }
    assert_eq!(ring.reclaim(token, Some(8)), Err(Error::WrongToken));
    // SAFETY: same live used slot as above.
    unsafe {
        let used = first.device.as_u64() as usize as *mut u8;
        used.add(USED_RING)
            .cast::<u32>()
            .write_volatile(u32::from(token).to_le());
        used.add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(9u32.to_le());
    }
    assert_eq!(ring.reclaim(token, Some(8)), Err(Error::InvalidParam));
    assert_eq!(ring.available_desc(), 2);
    // SAFETY: same live used slots, each published once in its own queue.
    unsafe {
        let used = first.device.as_u64() as usize as *mut u8;
        used.add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(8u32.to_le());
        used.cast::<u16>().write_volatile(1u16.to_le());
        let used = other.device.as_u64() as usize as *mut u8;
        used.add(USED_RING)
            .cast::<u32>()
            .write_volatile(u32::from(other_token).to_le());
        used.add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(4u32.to_le());
        used.add(USED_IDX)
            .cast::<u16>()
            .write_volatile(1u16.to_le());
    }
    assert!(!ring.should_notify());
    ring.notify(); // The endpoint itself is unconditional, policy stays outside.
    assert_eq!(state.lock().unwrap().notifications, vec![0, 1, 0]);
    assert_eq!(ring.reclaim(token, Some(8)).unwrap(), 8);
    assert_eq!(ring.available_desc(), 4);
    assert_eq!(ring.reclaim(token, Some(8)), Err(Error::NotReady));
    assert_eq!(other_ring.reclaim(other_token, Some(4)).unwrap(), 4);
    device.reset().unwrap();
    drop((ring, other_ring, backing, second_backing));
    assert_eq!(memory.live.load(Ordering::Relaxed), 0);
}

#[derive(Default)]
struct State {
    addresses: [Option<QueueAddresses>; 2],
    notifications: Vec<u16>,
}

struct Control {
    status: u8,
    state: Arc<Mutex<State>>,
}

impl Registers for Control {
    fn status(&self) -> u8 {
        self.status
    }
    fn set_status(&mut self, value: u8) {
        self.status = value;
        if value == 0 {
            self.state.lock().unwrap().addresses = [None; 2];
        }
    }
    fn features(&mut self) -> u64 {
        VERSION_1
    }
    fn set_features(&mut self, _: u64) {}
    fn generation(&self) -> u32 {
        0
    }
    fn read(&self, _: usize, _: Config) -> Result<u32> {
        Err(Error::Unsupported)
    }
    fn write(&mut self, _: usize, _: Config, _: u32) -> Result<()> {
        Err(Error::Unsupported)
    }
    fn prepare_queue(&mut self, index: u16, size: u16) -> Result<Doorbell> {
        if index >= 2 {
            return Err(Error::BadMapping);
        }
        if size > 4 {
            return Err(Error::BadQueue);
        }
        if self.state.lock().unwrap().addresses[index as usize].is_some() {
            return Err(Error::AlreadyUsed);
        }
        Ok(Box::new(Bell {
            index,
            state: self.state.clone(),
        }))
    }
    unsafe fn enable_queue(&mut self, index: u16, size: u16, addresses: QueueAddresses) {
        assert_eq!(size, 4);
        self.state.lock().unwrap().addresses[index as usize] = Some(addresses);
    }
}

struct Bell {
    index: u16,
    state: Arc<Mutex<State>>,
}

impl Notify for Bell {
    fn notify(&self) {
        let mut state = self.state.lock().unwrap();
        let driver = state.addresses[self.index as usize].unwrap().driver;
        // SAFETY: the fixture retains this queue's host DMA allocations while
        // it is enabled. The available index is aligned and inside that area.
        let index = unsafe {
            (driver.as_u64() as usize as *const u16)
                .add(1)
                .read_volatile()
        };
        assert_eq!(u16::from_le(index), 1, "doorbell preceded ring publication");
        state.notifications.push(self.index);
    }
}

struct NoInterrupt;

impl InterruptSource for NoInterrupt {
    fn ack(&mut self) -> InterruptStatus {
        InterruptStatus::empty()
    }
}

#[derive(Default)]
struct Memory {
    live: AtomicUsize,
}

// SAFETY: each handle uniquely owns one host allocation with an identical
// synthetic CPU/device address. The fixture performs no asynchronous DMA and
// consumes each handle exactly once after confirmed synthetic reset.
unsafe impl DmaAllocation for Memory {
    fn page_size(&self) -> usize {
        4096
    }
    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        // SAFETY: the DMA capability requests nonzero valid layouts. The handle
        // exclusively retains the allocation until dealloc_contiguous.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        self.live.fetch_add(1, Ordering::Relaxed);
        // SAFETY: host-only identity device addressing; never sent to hardware.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout) })
    }
    unsafe fn dealloc_contiguous(
        &self,
        handle: DmaAllocHandle,
    ) -> core::result::Result<(), DmaError> {
        // SAFETY: this consumes the unique handle and its original layout.
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        self.live.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }
    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> core::result::Result<DmaAllocHandle, DmaError> {
        Err(DmaError::Unsupported("noncoherent host fixture"))
    }
    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> core::result::Result<(), DmaError> {
        unreachable!()
    }
}

// SAFETY: this fixture never creates streaming mappings.
unsafe impl DmaStreaming for Memory {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> core::result::Result<DmaMapHandle, DmaError> {
        Err(DmaError::MappingFailed)
    }
    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> core::result::Result<(), DmaError> {
        unreachable!()
    }
}

impl DmaBinding for Memory {}
impl DmaCache for Memory {}
