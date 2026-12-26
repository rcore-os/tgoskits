#![allow(dead_code)]

use core::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    cell::Cell,
    sync::{Mutex, MutexGuard, OnceLock},
};

use buddy_slab_allocator::{
    AllocError, BuddyAllocator, GlobalAllocator, ManagedSection, PerCpuSlab, SlabPoolTrait,
    interface::BuddySlabIf,
};
use rand::{SeedableRng, rngs::StdRng};

/// Spin-lock backend for host test binaries; the kernel runtime links the real one.
struct HostSpinOps;

use ax_sync::spin::{RawSpinOps, SpinOps, SpinRequest, SpinState, SpinStorage};

// SAFETY: this host fixture uses atomics for exclusive access and supplies
// no kernel scheduling or IRQ operations. Every success is paired with one
// Release store, using the same originating host thread's acquisition token.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostSpinOps {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(req.storage()) {
            core::hint::spin_loop();
        }
        host_spin_state(&req)
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(req.storage()).then(|| host_spin_state(&req))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        release_host_spin(storage, state);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        host_spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_: &mut SpinStorage) {}
}

// SAFETY: this host atomic operation does not change execution context.
// The same word excludes all raw and ordinary contenders.
#[ax_sync::impl_extern_trait]
unsafe impl RawSpinOps for HostSpinOps {
    unsafe fn lock_raw(req: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(req.storage()) {
            core::hint::spin_loop();
        }
        host_spin_state(&req)
    }

    unsafe fn try_lock_raw(req: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(req.storage()).then(|| host_spin_state(&req))
    }

    unsafe fn unlock_raw(storage: &SpinStorage, state: SpinState) {
        release_host_spin(storage, state);
    }
}

fn host_spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: this provider never replaces its const-ready atomic word.
    unsafe { storage.native() }
}

fn try_host_spin(storage: &SpinStorage) -> bool {
    host_spin_word(storage)
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn host_spin_state(_req: &SpinRequest<'_>) -> SpinState {
    SpinState::new(())
}

fn release_host_spin(storage: &SpinStorage, state: SpinState) {
    // SAFETY: this provider always returns a unit token.
    unsafe { state.take::<()>() };
    host_spin_word(storage).store(false, Ordering::Release);
}

thread_local! {
    static CURRENT_CPU: Cell<usize> = const { Cell::new(0) };
}

const TEST_PAGE_SIZE: usize = 0x1000;
const MAX_TEST_CPUS: usize = 64;

/// Deterministic direct-map fixture for the host heap.
///
/// `virt_to_phys(v) == v + FIXTURE_PHYS_DELTA` is linear and injective, so
/// distinct host regions keep distinct physical spans. The delta is page aligned
/// but not 2 MiB aligned, which keeps the physical and virtual base offsets
/// different: alignment tests cannot pass by treating both address spaces as
/// identical.
const FIXTURE_PHYS_DELTA: usize = 0x1234_5000;

fn direct_map(vaddr: usize) -> usize {
    vaddr.wrapping_add(FIXTURE_PHYS_DELTA)
}

/// Declare before test allocators so their Drop runs while the lock is held.
pub struct GlobalTestContext {
    _guard: MutexGuard<'static, ()>,
}

struct TestSlabPool {
    slabs: &'static [PerCpuSlab<TEST_PAGE_SIZE>],
}

fn global_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

impl Drop for GlobalTestContext {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let probe = GlobalAllocator::<TEST_PAGE_SIZE>::new();
            // SAFETY: the empty region is a valid writable slice; init must
            // reject it without retaining memory. AlreadyInitialized means a
            // test allocator is still live when its serialization lock exits.
            let result = unsafe { probe.init(&mut []) };
            assert_eq!(
                result,
                Err(AllocError::InvalidParam),
                "test allocator must drop before releasing the global test lock",
            );
        }
    }
}

fn test_cpu_slabs() -> &'static [PerCpuSlab<TEST_PAGE_SIZE>] {
    static SLABS: OnceLock<Box<[PerCpuSlab<TEST_PAGE_SIZE>]>> = OnceLock::new();
    SLABS.get_or_init(|| {
        (0..MAX_TEST_CPUS)
            .map(|cpu| PerCpuSlab::new(cpu as u16))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    })
}

fn reset_cpu_slabs(cpu_count: usize) {
    assert!(
        cpu_count <= MAX_TEST_CPUS,
        "cpu_count exceeds test slab pool"
    );
    for slab in &test_cpu_slabs()[..cpu_count] {
        slab.reset();
    }
}

impl SlabPoolTrait for TestSlabPool {
    fn current_slab(&self) -> &dyn buddy_slab_allocator::SlabTrait {
        &self.slabs[CURRENT_CPU.with(|slot| slot.get())]
    }

    fn owner_slab(&self, cpu_idx: usize) -> &dyn buddy_slab_allocator::SlabTrait {
        &self.slabs[cpu_idx]
    }
}

fn test_slab_pool_ref() -> &'static TestSlabPool {
    static POOL: OnceLock<TestSlabPool> = OnceLock::new();
    POOL.get_or_init(|| TestSlabPool {
        slabs: test_cpu_slabs(),
    })
}

struct TestBuddySlabIf;

#[ax_crate_interface::impl_interface]
impl BuddySlabIf for TestBuddySlabIf {
    fn virt_to_phys(vaddr: usize) -> usize {
        direct_map(vaddr)
    }

    fn slab_pool() -> &'static dyn SlabPoolTrait {
        test_slab_pool_ref()
    }
}

pub fn set_current_cpu(cpu: usize) {
    CURRENT_CPU.with(|slot| slot.set(cpu));
}

pub fn seeded_rng(seed: u64) -> StdRng {
    StdRng::seed_from_u64(seed)
}

pub struct HostRegion {
    ptr: *mut u8,
    layout: Layout,
}

impl HostRegion {
    pub fn new(size: usize, align: usize) -> Self {
        let layout = Layout::from_size_align(size, align).unwrap();
        // SAFETY: a nonempty, valid layout is retained for Drop. Initialize
        // all bytes before exposing the backing storage as a byte slice.
        assert_ne!(layout.size(), 0);
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "host alloc failed");
        Self { ptr, layout }
    }

    pub fn addr(&self) -> usize {
        self.ptr as usize
    }

    pub fn len(&self) -> usize {
        self.layout.size()
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }

    pub unsafe fn subslice(&mut self, offset: usize, len: usize) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(offset), len) }
    }
}

impl Drop for HostRegion {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

pub fn init_global_slice<const PAGE_SIZE: usize>(
    allocator: &GlobalAllocator<PAGE_SIZE>,
    region: &mut [u8],
    cpu_count: usize,
) -> GlobalTestContext {
    let ctx = global_test_context::<PAGE_SIZE>(cpu_count);
    unsafe { allocator.init(region).unwrap() };
    ctx
}

pub fn init_global<const PAGE_SIZE: usize>(
    allocator: &GlobalAllocator<PAGE_SIZE>,
    region: &mut HostRegion,
    cpu_count: usize,
) -> GlobalTestContext {
    init_global_slice(allocator, region.as_mut_slice(), cpu_count)
}

pub fn global_test_context<const PAGE_SIZE: usize>(cpu_count: usize) -> GlobalTestContext {
    assert_eq!(
        PAGE_SIZE, TEST_PAGE_SIZE,
        "test EII slab pool only supports PAGE_SIZE={TEST_PAGE_SIZE:#x}"
    );
    let guard = global_test_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_current_cpu(0);
    reset_cpu_slabs(cpu_count);
    GlobalTestContext { _guard: guard }
}

pub fn count_free_pages<const PAGE_SIZE: usize>(allocator: &GlobalAllocator<PAGE_SIZE>) -> usize {
    let mut addrs = Vec::new();
    while let Ok(addr) = allocator.alloc_pages(1, PAGE_SIZE) {
        addrs.push(addr);
    }
    let count = addrs.len();
    for addr in addrs {
        allocator.dealloc_pages(addr, 1);
    }
    count
}

pub fn nonnull_from_addr(addr: usize) -> NonNull<u8> {
    unsafe { NonNull::new_unchecked(addr as *mut u8) }
}

pub fn virt_to_phys(vaddr: usize) -> usize {
    direct_map(vaddr)
}

/// The managed section whose heap was carved out of `region`.
///
/// `section(index)` reports physical address order, so tests that mean "this
/// region's section" have to look it up by span instead of by index.
pub fn buddy_section_in<const PAGE_SIZE: usize>(
    buddy: &BuddyAllocator<PAGE_SIZE>,
    region: &HostRegion,
) -> ManagedSection {
    let (region_start, region_end) = (region.addr(), region.addr() + region.len());
    (0..buddy.section_count())
        .filter_map(|index| buddy.section(index))
        .find(|section| region_start <= section.start && section.start < region_end)
        .expect("region has no managed section")
}

/// The managed section whose heap was carved out of `region`.
pub fn global_section_in<const PAGE_SIZE: usize>(
    allocator: &GlobalAllocator<PAGE_SIZE>,
    region: &HostRegion,
) -> ManagedSection {
    let (region_start, region_end) = (region.addr(), region.addr() + region.len());
    (0..allocator.managed_section_count())
        .filter_map(|index| allocator.managed_section(index))
        .find(|section| region_start <= section.start && section.start < region_end)
        .expect("region has no managed section")
}
