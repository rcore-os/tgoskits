//! Host-only split-ring contract checks. This does not prove a hardware IRQ.
//! The PLIC system fixture uses a real QEMU entropy device instead.
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    collections::VecDeque,
    num::NonZeroUsize,
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ax_virtio_queue::{
    AVAIL_IDX, AVAIL_RING, Buffer, DESC_ADDR, DESC_FLAGS, DESC_LEN, DESCRIPTOR_SIZE, SplitRing,
    USED_ELEMENT_LEN, USED_IDX, USED_RING,
};
use ax_virtio_transport::{
    Config, Device, DeviceType, Doorbell, Error, InterruptSource, InterruptStatus, Notify,
    QueueAddresses, Registers, Result, VERSION_1,
};
use dma_api::{
    DeviceDma, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
    DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};

#[test]
fn queue_endpoints_preserve_selection_publication_and_completion_ownership() {
    let Fixture {
        mut device,
        dma,
        state,
        memory,
    } = Fixture::new(4);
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

    let (used, other_used) = {
        let state = state.lock().unwrap();
        (
            host_dma_ptr(state.programmed_queue(0).device),
            host_dma_ptr(state.programmed_queue(1).device),
        )
    };
    // SAFETY: these addresses are the CPU-identical host DMA allocations
    // programmed above. The fixture is the sole device-side writer and every
    // offset is inside the four-slot used area; no access is concurrent.
    unsafe {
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
        used.add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(8u32.to_le());
        used.cast::<u16>().write_volatile(1u16.to_le());
        other_used
            .add(USED_RING)
            .cast::<u32>()
            .write_volatile(u32::from(other_token).to_le());
        other_used
            .add(USED_RING + 4)
            .cast::<u32>()
            .write_volatile(4u32.to_le());
        other_used
            .add(USED_IDX)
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

#[test]
fn shared_ring_handles_sixty_four_live_chains_across_slot_wraps() {
    const DEPTH: usize = 64;
    let Fixture {
        mut device,
        dma,
        state,
        ..
    } = Fixture::new(DEPTH as u16);
    // SAFETY: The test owns the ring and resets the stub before release.
    let mut ring = unsafe { SplitRing::<DEPTH>::new(&mut device, 0, &dma) }.unwrap();
    // The programmed addresses name queue 0's aligned host allocations.
    // Only this test touches these areas, and the ring owns them through reset.
    let addresses = state.lock().unwrap().programmed_queue(0);
    let driver = host_dma_ptr(addresses.driver);
    let used = host_dma_ptr(addresses.device);
    let mut in_flight = VecDeque::new();
    for slot in 0..DEPTH {
        let backing = dma
            .contiguous_box_zero::<[u8; 8]>(DmaDirection::FromDevice)
            .unwrap();
        let buffer = Buffer::new(backing.dma_addr(), 8, true).unwrap();
        // SAFETY: The test retains each buffer through reclaim.
        let token = unsafe { ring.add(&[buffer]) }.unwrap();
        assert!(in_flight.iter().all(|(previous, _)| token != *previous));
        // SAFETY: The ring just published this aligned slot within its driver area.
        assert_eq!(unsafe { read_u16(driver, AVAIL_RING + 2 * slot) }, token);
        in_flight.push_back((token, backing));
    }
    assert_eq!(ring.available_desc(), 0);
    let spare = dma
        .contiguous_box_zero::<[u8; 8]>(DmaDirection::FromDevice)
        .unwrap();
    let buffer = Buffer::new(spare.dma_addr(), 8, true).unwrap();
    // SAFETY: The test retains the spare through reset, even on unexpected success.
    assert_eq!(unsafe { ring.add(&[buffer]) }, Err(Error::QueueFull));

    let rounds = 2 * DEPTH + 3;
    for step in 0..rounds + DEPTH {
        let (token, backing) = in_flight.pop_front().unwrap();
        // SAFETY: The used slot is inside the live ring and this test is its only writer.
        unsafe { device_returns(used, (step + 1) as u16, step % DEPTH, token, 8) };
        assert_eq!(ring.used_count(), 1);
        if step == 0 {
            let other = in_flight.front().unwrap().0;
            assert_eq!(ring.reclaim(other, Some(8)), Err(Error::WrongToken));
            assert_eq!(ring.available_desc(), 0);
        }
        assert_eq!(ring.reclaim(token, Some(8)), Ok(8));
        assert_eq!(ring.used_count(), 0);
        if step < rounds {
            let buffer = Buffer::new(backing.dma_addr(), 8, true).unwrap();
            // SAFETY: Reclaim ended the old chain; the test now retains
            // the same allocation through the new publication.
            let next = unsafe { ring.add(&[buffer]) }.unwrap();
            assert!(in_flight.iter().all(|(previous, _)| next != *previous));
            // SAFETY: The modulo wraps within the live driver area's aligned slots.
            assert_eq!(
                unsafe { read_u16(driver, AVAIL_RING + 2 * (step % DEPTH)) },
                next
            );
            in_flight.push_back((next, backing));
        }
    }
    assert_eq!(ring.available_desc(), DEPTH);
    assert!(in_flight.is_empty());
    device.reset().unwrap();
}

#[test]
fn shared_ring_never_reclaims_a_continuation_as_a_chain_head() {
    const DEPTH: usize = 16;
    let Fixture {
        mut device,
        dma,
        state,
        ..
    } = Fixture::new(DEPTH as u16);
    // SAFETY: The test owns the ring and resets the stub before release.
    let mut ring = unsafe { SplitRing::<DEPTH>::new(&mut device, 0, &dma) }.unwrap();
    let backing = dma
        .contiguous_box_zero::<[u8; 8]>(DmaDirection::ToDevice)
        .unwrap();
    let buffer = Buffer::new(backing.dma_addr(), 8, false).unwrap();
    let reply = dma
        .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
        .unwrap();
    let response = Buffer::new(reply.dma_addr(), 1, true).unwrap();
    // SAFETY: The test retains all chain backing through reclaim.
    let head = unsafe { ring.add(&[buffer, buffer, response]) }.unwrap();
    // These three aligned regions belong to the live ring until after reset.
    // The synthetic device performs no concurrent access.
    let addresses = state.lock().unwrap().programmed_queue(0);
    let table = host_dma_ptr(addresses.descriptors);
    let driver = host_dma_ptr(addresses.driver);
    let used = host_dma_ptr(addresses.device);
    // SAFETY: The test owns the descriptor table for all of these fields.
    let before = unsafe { descriptor_snapshot(table) };
    for other in [head + 1, head + 2, head + 3] {
        // SAFETY: Only the test writes these allocated used-ring fields.
        unsafe { device_returns(used, 1, 0, other, 1) };
        assert_eq!(ring.reclaim(head, Some(1)), Err(Error::WrongToken));
        assert_eq!(ring.reclaim(other, Some(1)), Err(Error::WrongToken));
        assert_eq!(ring.available_desc(), DEPTH - 3);
        assert_eq!(ring.used_count(), 1);
        // SAFETY: Only the idle test device accesses the live table and ring.
        unsafe {
            assert_eq!(descriptor_snapshot(table), before);
            assert_eq!(read_u16(driver, AVAIL_IDX), 1);
        }
    }
    // SAFETY: Only the test writes these allocated used-ring fields.
    unsafe { device_returns(used, 1, 0, head, 1) };
    assert_eq!(ring.reclaim(head, Some(1)), Ok(1));
    assert_eq!(ring.available_desc(), DEPTH);
    assert_eq!(ring.used_count(), 0);
    // SAFETY: The test reports complete and still owns the descriptor table.
    // Recycled slots may retain a next-free link but must not name DMA.
    unsafe {
        for slot in 0..3 {
            let entry = table.add(slot * DESCRIPTOR_SIZE);
            assert_eq!(read_u64(entry, DESC_ADDR), 0);
            assert_eq!(read_u32(entry, DESC_LEN), 0);
            assert_eq!(read_u16(entry, DESC_FLAGS), 0);
        }
    }
    // SAFETY: Both allocations stay owned through this final reset.
    let again = unsafe { ring.add(&[buffer, response]) }.unwrap();
    // SAFETY: The queue just republished the next live available slot.
    assert_eq!(unsafe { read_u16(driver, AVAIL_RING + 2) }, again);
    device.reset().unwrap();
}

struct Fixture {
    device: Device,
    dma: DeviceDma,
    state: Arc<Mutex<State>>,
    memory: Arc<Memory>,
}

impl Fixture {
    fn new(queue_size: u16) -> Self {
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
                    queue_size,
                }),
                Box::new(NoInterrupt),
            )
        };
        device.negotiate(0, 0).unwrap();
        Self {
            device,
            dma,
            state,
            memory,
        }
    }
}

unsafe fn read_u16(base: *mut u8, offset: usize) -> u16 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u16::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u16>()) })
}

// SAFETY: Tests supply a live split-ring span and aligned fields within it.
unsafe fn device_returns(used: *mut u8, index: u16, slot: usize, token: u16, len: u32) {
    // SAFETY: `slot` and `USED_IDX` designate live, aligned fields of the ring.
    unsafe {
        let entry = used.add(USED_RING + slot * USED_ELEMENT_LEN);
        ptr::write_volatile(entry.cast::<u32>(), u32::from(token).to_le());
        ptr::write_volatile(entry.add(4).cast::<u32>(), len.to_le());
        ptr::write_volatile(used.add(USED_IDX).cast::<u16>(), index.to_le());
    }
}

unsafe fn descriptor_snapshot(table: *mut u8) -> [u8; 3 * DESCRIPTOR_SIZE] {
    // SAFETY: The caller supplies three consecutive live descriptors.
    core::array::from_fn(|offset| unsafe { ptr::read_volatile(table.add(offset)) })
}

unsafe fn read_u64(base: *mut u8, offset: usize) -> u64 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u64::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u64>()) })
}

unsafe fn read_u32(base: *mut u8, offset: usize) -> u32 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u32::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u32>()) })
}

#[derive(Default)]
struct State {
    addresses: [Option<QueueAddresses>; 2],
    notifications: Vec<u16>,
}

struct Control {
    status: u8,
    state: Arc<Mutex<State>>,
    queue_size: u16,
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
        if size > self.queue_size {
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
        assert_eq!(size, self.queue_size);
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
        let driver = host_dma_ptr(state.programmed_queue(self.index as usize).driver);
        // SAFETY: the fixture retains this queue's host DMA allocations while
        // it is enabled. The available index is aligned and inside that area.
        let index = unsafe { driver.add(AVAIL_IDX).cast::<u16>().read_volatile() };
        assert_eq!(u16::from_le(index), 1, "doorbell preceded ring publication");
        state.notifications.push(self.index);
    }
}

impl State {
    fn programmed_queue(&self, index: usize) -> QueueAddresses {
        self.addresses[index].expect("fixture queue was not programmed")
    }
}

fn host_dma_ptr(address: DmaAddr) -> *mut u8 {
    // Memory exposes the host allocation's provenance when creating its DMA address.
    // The raw pointer does not keep the allocation alive; the ring owner does.
    ptr::with_exposed_provenance_mut(usize::try_from(address.as_u64()).unwrap())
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
        let address = ptr.as_ptr().expose_provenance() as u64;
        // SAFETY: host-only identity device addressing; never sent to hardware.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, address.into(), layout) })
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
