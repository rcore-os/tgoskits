//! Memory allocator implementation backed by `buddy-slab-allocator`.

use alloc::vec::Vec;
use core::{
    alloc::{GlobalAlloc, Layout},
    num::NonZeroUsize,
    ops::Range,
    ptr::NonNull,
    slice,
};

use ax_memory_addr::{PhysAddr, VirtAddr};
use ax_sync::{PreemptIrqSaveGuard, RawSpinLock};
use buddy_slab_allocator::{
    AllocatedBlock, GlobalAllocator as InnerAllocator, PageConstraints, PlacementPreference,
    RemoteFreeHint, SizeClass, SlabAllocResult, SlabAllocator, SlabDeallocResult, SlabPoolTrait,
    SlabTrait, buddy::MAX_ORDER, interface::BuddySlabIf,
};

#[cfg(feature = "memory-trace")]
use super::memory_trace::{self, TracePath};
use super::{
    AllocError, AllocResult, UsageKind, Usages,
    page::{OwnedPages, PageLayout, PageRequest, PageSegment, Placement},
};

/// The global allocator instance for buddy-slab mode.
#[cfg_attr(
    all(
        any(target_os = "none", feature = "global-allocator"),
        not(feature = "alloc-audit"),
        not(test)
    ),
    global_allocator
)]
static GLOBAL_ALLOCATOR: GlobalAllocator = GlobalAllocator::new();

/// The default byte allocator for buddy-slab mode.
pub type DefaultByteAllocator = buddy_slab_allocator::SlabAllocator<PAGE_SIZE>;

const PAGE_SIZE: usize = 0x1000;

#[ax_percpu::def_percpu]
static PERCPU_SLAB: PercpuSlab<PAGE_SIZE> = PercpuSlab::new_uninit();

static SLAB_POOL: SlabPool = SlabPool;

struct PercpuSlab<const PAGE_SIZE: usize = 0x1000> {
    cpu_id: Option<u16>,
    inner: RawSpinLock<SlabAllocator<PAGE_SIZE>>,
    remote_hint: RemoteFreeHint,
}

impl<const PAGE_SIZE: usize> PercpuSlab<PAGE_SIZE> {
    const fn new_uninit() -> Self {
        Self {
            cpu_id: None,
            inner: RawSpinLock::new(SlabAllocator::new()),
            remote_hint: RemoteFreeHint::new(),
        }
    }

    fn init_during_cpu_bringup(&mut self, cpu_id: usize) {
        let cpu_id = u16::try_from(cpu_id).expect("CPU id exceeds per-CPU slab range");
        assert!(
            self.cpu_id.is_none(),
            "per-CPU slab is already initialized on this CPU",
        );
        self.cpu_id = Some(cpu_id);
        *self.inner.get_mut() = SlabAllocator::new();
        self.remote_hint.clear();
    }

    fn cpu_id_checked(&self) -> u16 {
        self.cpu_id
            .expect("per-CPU slab is not initialized on this CPU")
    }
}

impl<const PAGE_SIZE: usize> SlabTrait for PercpuSlab<PAGE_SIZE> {
    fn cpu_id(&self) -> usize {
        self.cpu_id_checked() as usize
    }

    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc(&self, layout: Layout) -> buddy_slab_allocator::AllocResult<SlabAllocResult> {
        self.inner
            .lock_irqsave()
            .alloc_hinted(layout, Some(&self.remote_hint))
    }

    fn add_slab(&self, size_class: SizeClass, base: usize, bytes: usize) {
        self.inner
            .lock_irqsave()
            .add_slab(size_class, base, bytes, self.cpu_id_checked());
    }

    fn dealloc_local(&self, ptr: NonNull<u8>, layout: Layout) -> SlabDeallocResult {
        self.inner.lock_irqsave().dealloc(ptr, layout)
    }

    fn remote_free_hint(&self) -> Option<&RemoteFreeHint> {
        Some(&self.remote_hint)
    }
}

fn current_percpu_slab() -> NonNull<PercpuSlab<PAGE_SIZE>> {
    // SAFETY: the heap gate disables local IRQs/preemption before
    // upstream buddy-slab-allocator calls this hook. CPU areas live until
    // shutdown and PercpuSlab serializes all later interior mutation.
    unsafe { ax_percpu::with_cpu_pin(|pin| PERCPU_SLAB.current_ptr(pin)) }
        .expect("allocator access requires an installed CPU area")
}

fn remote_percpu_slab(cpu_idx: usize) -> NonNull<PercpuSlab<PAGE_SIZE>> {
    let cpu_index = ax_percpu::CpuIndex::try_from(cpu_idx)
        .expect("allocator CPU index must fit the CPU-local ABI");
    let area = ax_percpu::area(cpu_index)
        .expect("allocator CPU index must name an initialized CPU-local area");
    PERCPU_SLAB.remote_ptr(area)
}

struct SlabPool;

impl SlabPoolTrait for SlabPool {
    fn current_slab(&self) -> &dyn SlabTrait {
        // SAFETY: CPU areas outlive the global pool, and the allocator's outer
        // heap gate pins the current CPU while the returned trait borrow is used.
        unsafe { current_percpu_slab().as_ref() }
    }

    fn owner_slab(&self, cpu_idx: usize) -> &dyn SlabTrait {
        // SAFETY: the selected area is permanent and PercpuSlab serializes all
        // local and remote interior mutation through its IRQ-safe lock.
        unsafe { remote_percpu_slab(cpu_idx).as_ref() }
    }
}

struct BuddySlabIfImpl;

#[ax_crate_interface::impl_interface]
impl BuddySlabIf for BuddySlabIfImpl {
    fn virt_to_phys(vaddr: usize) -> usize {
        ax_plat::mem::virt_to_phys(vaddr.into()).as_usize()
    }

    fn slab_pool() -> &'static dyn SlabPoolTrait {
        &SLAB_POOL
    }
}

/// The global allocator used by ArceOS when `buddy-slab` is enabled.
pub struct GlobalAllocator {
    // Byte operations retain their common gate: remote slab publication must
    // finish before an owner drains and returns the slab to the buddy.
    heap_gate: RawSpinLock<()>,
    inner: InnerAllocator<PAGE_SIZE>,
    usages: RawSpinLock<Usages>,
    logical_usages: RawSpinLock<Usages>,
}

impl Default for GlobalAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalAllocator {
    /// Creates an empty [`GlobalAllocator`].
    pub const fn new() -> Self {
        Self {
            heap_gate: RawSpinLock::new(()),
            inner: InnerAllocator::<PAGE_SIZE>::new(),
            usages: RawSpinLock::new(Usages::new()),
            logical_usages: RawSpinLock::new(Usages::new()),
        }
    }

    /// Returns the name of the allocator.
    pub const fn name(&self) -> &'static str {
        "buddy-slab-allocator"
    }

    /// Initializes the allocator with the given region.
    pub fn init(&self, start_vaddr: usize, size: usize) -> AllocResult {
        info!(
            "Initialize global memory allocator, start_vaddr: {:#x}, size: {:#x}",
            start_vaddr, size
        );
        let region = unsafe { slice::from_raw_parts_mut(start_vaddr as *mut u8, size) };
        let _heap = self.heap_gate.lock_irqsave();
        unsafe { self.inner.init(region) }.map_err(Into::into)
    }

    /// Add the given region to the allocator.
    pub fn add_memory(&self, start_vaddr: usize, size: usize) -> AllocResult {
        info!(
            "Add memory region, start_vaddr: {:#x}, size: {:#x}",
            start_vaddr, size
        );
        let region = unsafe { slice::from_raw_parts_mut(start_vaddr as *mut u8, size) };
        let _heap = self.heap_gate.lock_irqsave();
        unsafe { self.inner.add_region(region) }.map_err(Into::into)
    }

    /// Adds a region and reports allocator-visible bytes after metadata and padding.
    /// Small fragments use page alignment; regions that can hold a 2 MiB heap
    /// use 2 MiB heap alignment. Alignment padding consumes a prefix of the region.
    ///
    /// # Safety
    /// The address range must be writable, uniquely owned, and remain mapped
    /// for the allocator lifetime. It must not overlap managed memory.
    pub unsafe fn add_compact_memory(&self, start_vaddr: usize, size: usize) -> AllocResult<usize> {
        // SAFETY: the caller owns this entire mapped region for the allocator lifetime.
        let region = unsafe { slice::from_raw_parts_mut(start_vaddr as *mut u8, size) };
        let _heap = self.heap_gate.lock_irqsave();
        // SAFETY: the region is disjoint from all existing allocator regions.
        unsafe { self.inner.add_compact_region(region) }.map_err(Into::into)
    }

    /// Allocate arbitrary number of bytes. Returns the left bound of the
    /// allocated region.
    pub fn alloc(&self, layout: Layout) -> AllocResult<NonNull<u8>> {
        let result = crate::ReclaimPolicy::OnFailure.run(
            crate::layout_reclaim_pages(layout),
            || {
                let _heap = self.heap_gate.lock_irqsave();
                self.inner.alloc(layout).map_err(AllocError::from)
            },
            crate::try_page_reclaim,
        );
        let ptr = result?;
        self.usages
            .lock_irqsave()
            .alloc(UsageKind::RustHeap, layout.size());
        #[cfg(feature = "memory-trace")]
        memory_trace::record_alloc(
            TracePath::Heap,
            UsageKind::RustHeap,
            ptr.as_ptr() as usize,
            layout.size(),
        );
        Ok(ptr)
    }

    /// Gives back the allocated region to the byte allocator.
    pub fn dealloc(&self, pos: NonNull<u8>, layout: Layout) {
        // Record releases before the backend can recycle the address on another CPU.
        #[cfg(feature = "memory-trace")]
        memory_trace::record_dealloc(
            TracePath::Heap,
            UsageKind::RustHeap,
            pos.as_ptr() as usize,
            layout.size(),
        );
        {
            let _heap = self.heap_gate.lock_irqsave();
            unsafe { self.inner.dealloc(pos, layout) };
        }
        self.usages
            .lock_irqsave()
            .dealloc(UsageKind::RustHeap, layout.size());
    }

    /// Allocates the pages described by `request`.
    ///
    /// The returned owner releases every block when dropped. Allocation does
    /// not zero memory. A contiguous request is served by one block of the next
    /// power of two page count; a scatter request is filled greedily, each round
    /// taking the largest block that still fits the remaining pages. A failed
    /// attempt releases the blocks and the accounting it already took before the
    /// bounded reclaim retry runs.
    #[inline]
    pub fn allocate_pages(&'static self, request: PageRequest) -> AllocResult<OwnedPages> {
        request.validate()?;
        let requested_pages = request.count.get();
        // Each attempt hands back the blocks it already took, without holding
        // the backend lock, before the reclaim callback runs.
        let storage = request.reclaim.run(
            requested_pages,
            || self.attempt_pages(&request),
            crate::try_page_reclaim,
        )?;
        Ok(OwnedPages::new(
            self,
            request.usage,
            requested_pages,
            storage,
        ))
    }

    /// Runs one allocation attempt for a validated request.
    #[inline]
    fn attempt_pages(&self, request: &PageRequest) -> AllocResult<PagesStorage> {
        match request.layout {
            PageLayout::Contiguous => self.attempt_contiguous(request),
            PageLayout::Scatter => self.attempt_scatter(request),
        }
    }

    fn attempt_contiguous(&self, request: &PageRequest) -> AllocResult<PagesStorage> {
        let order = contiguous_order(request.count.get())?;
        let block = self.acquire_block(order, request)?;
        Ok(PagesStorage::Single(block))
    }

    /// Fills a scatter request with the largest block each round can hold.
    ///
    /// An order that cannot be served falls back to the next smaller order, so
    /// physical fragmentation costs segments rather than failing the request.
    /// Any other error, and an order zero failure, releases the whole attempt.
    #[inline(never)]
    fn attempt_scatter(&self, request: &PageRequest) -> AllocResult<PagesStorage> {
        let requested_pages = request.count.get();
        let mut attempt = PartialBlocks::new(self, request.usage);
        // The worst case is one block per requested page. Reserving it before
        // any block is taken keeps descriptor allocation off the backend lock.
        attempt.reserve(requested_pages)?;

        let mut remaining = requested_pages;
        while remaining > 0 {
            let mut order = scatter_order(remaining);
            loop {
                match self.acquire_block(order, request) {
                    Ok(block) => {
                        remaining -= block_pages(&block);
                        attempt.push(block);
                        break;
                    }
                    Err(AllocError::NoMemory) if order > 0 => order -= 1,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(attempt.into_storage())
    }

    /// Acquires one block of `order` under the request's placement rule.
    ///
    /// [`Placement::Anywhere`] tries high physical memory first and only then
    /// allocates anywhere. An explicit [`Placement::Within`] is passed to the
    /// backend as the requested byte range and is never widened, so a request
    /// that does not fit its range fails.
    #[inline]
    fn acquire_block(&self, order: usize, request: &PageRequest) -> AllocResult<AllocatedBlock> {
        match request.placement {
            Placement::Within(range) => self.acquire_placed_block(
                order,
                block_constraints(request, Some(range.start.as_usize()..range.end.as_usize())),
                PlacementPreference::HighestPhysical,
                request.usage,
            ),
            Placement::Anywhere => match preferred_high_physical_range() {
                Some(window) => match self.acquire_placed_block(
                    order,
                    block_constraints(request, Some(window)),
                    PlacementPreference::HighestPhysical,
                    request.usage,
                ) {
                    Err(AllocError::NoMemory) => self.acquire_unrestricted_block(order, request),
                    result => result,
                },
                // The preferred window does not fit this address width, so
                // there is nothing to prefer: go straight to the unrestricted
                // placement instead of repeating the same request.
                None => self.acquire_unrestricted_block(order, request),
            },
        }
    }

    /// Allocates one block without a physical placement restriction.
    fn acquire_unrestricted_block(
        &self,
        order: usize,
        request: &PageRequest,
    ) -> AllocResult<AllocatedBlock> {
        self.acquire_placed_block(
            order,
            block_constraints(request, None),
            PlacementPreference::LowestPhysical,
            request.usage,
        )
    }

    /// Allocates one block from the backend and accounts its real page count.
    fn acquire_placed_block(
        &self,
        order: usize,
        constraints: PageConstraints,
        preference: PlacementPreference,
        usage: UsageKind,
    ) -> AllocResult<AllocatedBlock> {
        #[cfg(feature = "memory-trace")]
        let path = match &constraints.physical_range {
            Some(range) if range.end as u64 <= 1u64 << 32 => TracePath::Dma32Pages,
            _ => TracePath::Pages,
        };
        // The backend buddy lock owns page metadata. Local context exclusion
        // prevents IRQ re-entry without serializing slab work.
        let block = {
            let _context = PreemptIrqSaveGuard::new();
            self.inner
                .alloc_block(order, constraints, preference)
                .map_err(AllocError::from)?
        };
        let bytes = block_bytes(&block);
        self.usages.lock_irqsave().alloc(usage, bytes);
        #[cfg(feature = "memory-trace")]
        memory_trace::record_alloc(path, usage, block.virtual_start(), bytes);
        Ok(block)
    }

    /// Returns `block` to the backend and drops its usage accounting.
    #[inline]
    pub(crate) fn release_block(&self, block: AllocatedBlock, usage: UsageKind) {
        let bytes = block_bytes(&block);
        #[cfg(feature = "memory-trace")]
        memory_trace::record_dealloc(TracePath::Pages, usage, block.virtual_start(), bytes);
        {
            let _context = PreemptIrqSaveGuard::new();
            // SAFETY: `block` was acquired from this backend and is moved here
            // exactly once, so it cannot be released twice.
            unsafe { self.inner.dealloc_block(block) };
        }
        self.usages.lock_irqsave().dealloc(usage, bytes);
    }

    /// Releases a raw segment produced by [`OwnedPages::into_raw_contiguous`].
    ///
    /// # Safety
    ///
    /// `segment` must be the value returned by a successful
    /// [`OwnedPages::into_raw_contiguous`] call on this exact allocator, no
    /// reference into its pages may be live, and `usage` must be the usage of
    /// the request that produced it. The requested page count carried by the
    /// segment identifies the block, so it must not be edited.
    pub unsafe fn release_raw_contiguous(&self, segment: PageSegment, usage: UsageKind) {
        let requested_pages = segment.page_count.get();
        // A single block always holds the next power of two page count of the
        // request, which is the amount recorded in the usage statistics.
        let allocated_pages = requested_pages
            .checked_next_power_of_two()
            .expect("raw page segment came from a validated request");
        #[cfg(feature = "memory-trace")]
        memory_trace::record_dealloc(
            TracePath::Pages,
            usage,
            segment.virtual_start.as_usize(),
            allocated_pages * PAGE_SIZE,
        );
        {
            let _context = PreemptIrqSaveGuard::new();
            // The buddy metadata at this address records the real order, so the
            // raw path only returns the original virtual address and page count.
            self.inner
                .dealloc_pages(segment.virtual_start.as_usize(), requested_pages);
        }
        self.usages
            .lock_irqsave()
            .dealloc(usage, allocated_pages * PAGE_SIZE);
    }

    /// Returns the number of allocated bytes in the allocator backend.
    pub fn used_bytes(&self) -> usize {
        let _context = PreemptIrqSaveGuard::new();
        self.inner.allocated_bytes()
    }

    /// Returns the number of available bytes in the allocator backend.
    pub fn available_bytes(&self) -> usize {
        let _context = PreemptIrqSaveGuard::new();
        self.inner.available_bytes()
    }

    /// Returns the number of allocated pages in the allocator backend.
    pub fn used_pages(&self) -> usize {
        self.used_bytes() / PAGE_SIZE
    }

    /// Returns the number of available pages in the allocator backend.
    pub fn available_pages(&self) -> usize {
        self.available_bytes() / PAGE_SIZE
    }

    /// Returns the usage statistics of the allocator.
    pub fn usages(&self) -> Usages {
        *self.usages.lock_irqsave()
    }

    /// Records logical bytes owned by a caller without changing physical occupancy.
    pub fn account_logical(&self, usage: UsageKind, bytes: usize) {
        self.logical_usages.lock_irqsave().alloc(usage, bytes);
    }

    /// Returns logical bytes previously recorded for a caller.
    pub fn release_logical(&self, usage: UsageKind, bytes: usize) {
        self.logical_usages.lock_irqsave().dealloc(usage, bytes);
    }

    /// Returns logical usage separately from physical allocator occupancy.
    pub fn logical_usages(&self) -> Usages {
        *self.logical_usages.lock_irqsave()
    }
}

/// Returns the reference to the global allocator.
pub fn global_allocator() -> &'static GlobalAllocator {
    &GLOBAL_ALLOCATOR
}

/// Initializes the per-CPU slab for the current CPU during CPU bring-up.
///
/// Must run after per-CPU storage is initialized and before scheduler, IPI, or
/// IRQ paths can allocate on this CPU.
pub fn init_percpu_slab(cpu_id: usize) {
    // SAFETY: CPU bring-up excludes migration, IRQ/re-entry, and remote access
    // until this CPU-local slab has been initialized.
    unsafe {
        ax_percpu::with_cpu_pin(|pin| {
            ax_percpu::with_exclusive_cpu(pin, |exclusive| {
                PERCPU_SLAB.with_current_mut(exclusive, |slab| slab.init_during_cpu_bringup(cpu_id))
            })
        })
    }
    .expect("per-CPU slab initialization requires an installed CPU area");
}

/// Initializes the global allocator with the given memory region.
pub fn global_init(start_vaddr: usize, size: usize) -> AllocResult {
    debug!(
        "initialize global allocator at: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.init(start_vaddr, size)?;
    info!("global allocator initialized");
    Ok(())
}

/// Add the given memory region to the global allocator.
pub fn global_add_memory(start_vaddr: usize, size: usize) -> AllocResult {
    debug!(
        "add a memory region to global allocator: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.add_memory(start_vaddr, size)
}

/// Adds reclaimable memory and reports allocator-visible bytes after metadata and padding.
/// Small fragments use page alignment; regions that can hold a 2 MiB heap
/// use 2 MiB heap alignment. Alignment padding consumes a prefix of the region.
///
/// # Safety
/// The address range must be writable, uniquely owned, and remain mapped for
/// the allocator lifetime. It must not overlap managed memory.
pub unsafe fn global_add_memory_compact(start_vaddr: usize, size: usize) -> AllocResult<usize> {
    unsafe { GLOBAL_ALLOCATOR.add_compact_memory(start_vaddr, size) }
}

unsafe impl GlobalAlloc for GlobalAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let inner = move || {
            if let Ok(ptr) = GlobalAllocator::alloc(self, layout) {
                ptr.as_ptr()
            } else {
                // Let fallible containers observe allocation failure. The
                // standard library still calls its allocation-error handler
                // for infallible Box/Vec/Arc construction after a null result.
                core::ptr::null_mut()
            }
        };

        #[cfg(feature = "tracking")]
        {
            crate::tracking::with_state(|state| match state {
                None => inner(),
                Some(state) => {
                    let ptr = inner();
                    if ptr.is_null() {
                        return ptr;
                    }
                    let generation = state.generation;
                    state.generation += 1;
                    state.map.insert(
                        ptr as usize,
                        crate::tracking::AllocationInfo {
                            layout,
                            backtrace: axbacktrace::Backtrace::capture(),
                            generation,
                        },
                    );
                    ptr
                }
            })
        }

        #[cfg(not(feature = "tracking"))]
        inner()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let ptr = NonNull::new(ptr).expect("dealloc null ptr");
        let inner = || GlobalAllocator::dealloc(self, ptr, layout);

        #[cfg(feature = "tracking")]
        crate::tracking::with_state(|state| match state {
            None => inner(),
            Some(state) => {
                let address = ptr.as_ptr() as usize;
                state.map.remove(&address);
                inner()
            }
        });

        #[cfg(not(feature = "tracking"))]
        inner();
    }
}

impl From<buddy_slab_allocator::AllocError> for super::AllocError {
    fn from(value: buddy_slab_allocator::AllocError) -> Self {
        match value {
            buddy_slab_allocator::AllocError::InvalidParam => Self::InvalidParam,
            buddy_slab_allocator::AllocError::AlreadyInitialized => Self::AlreadyInitialized,
            buddy_slab_allocator::AllocError::MemoryOverlap => Self::MemoryOverlap,
            buddy_slab_allocator::AllocError::NoMemory => Self::NoMemory,
            buddy_slab_allocator::AllocError::NotAllocated => Self::NotAllocated,
            buddy_slab_allocator::AllocError::NotInitialized => Self::NotInitialized,
            buddy_slab_allocator::AllocError::NotFound => Self::NotFound,
        }
    }
}

/// The real blocks serving an [`OwnedPages`] request.
pub(crate) enum PagesStorage {
    /// One block serves the whole request. It is held inline, so a one-block
    /// request such as a page-table frame during early boot needs no heap.
    Single(AllocatedBlock),
    /// Several blocks, each providing one contiguous run of requested pages.
    Scatter(Vec<AllocatedBlock>),
}

impl PagesStorage {
    /// Blocks in allocation order.
    fn blocks(&self) -> &[AllocatedBlock] {
        match self {
            Self::Single(block) => core::slice::from_ref(block),
            Self::Scatter(blocks) => blocks,
        }
    }

    /// See [`OwnedPages::allocated_pages`].
    pub(crate) fn allocated_pages(&self) -> usize {
        self.blocks().iter().map(block_pages).sum()
    }

    /// See [`OwnedPages::segments`].
    pub(crate) fn segments(
        &self,
        requested_pages: usize,
    ) -> impl Iterator<Item = PageSegment> + '_ {
        let mut remaining = requested_pages;
        self.blocks().iter().filter_map(move |block| {
            let pages = block_pages(block).min(remaining);
            if pages == 0 {
                return None;
            }
            remaining -= pages;
            Some(block_segment(block, pages))
        })
    }

    /// See [`OwnedPages::contiguous_segment`].
    pub(crate) fn contiguous_segment(&self, requested_pages: usize) -> Option<PageSegment> {
        match self {
            Self::Single(block) => Some(block_segment(
                block,
                block_pages(block).min(requested_pages),
            )),
            Self::Scatter(_) => None,
        }
    }

    /// See [`OwnedPages::zero`].
    pub(crate) fn zero(&mut self, requested_pages: usize) {
        let mut remaining = requested_pages;
        for block in self.blocks() {
            let pages = block_pages(block).min(remaining);
            if pages == 0 {
                break;
            }
            remaining -= pages;
            // SAFETY: the owning `OwnedPages` holds these pages exclusively and
            // `&mut self` excludes every other access. The block is mapped and
            // owned by this allocator, and only requested pages are written,
            // never the rounded padding of the last block.
            unsafe {
                core::ptr::write_bytes(block.virtual_start() as *mut u8, 0, pages * PAGE_SIZE)
            }
        }
    }

    /// See [`OwnedPages::into_raw_contiguous`].
    pub(crate) fn into_single_segment(self, requested_pages: usize) -> Result<PageSegment, Self> {
        match self {
            Self::Single(block) => {
                // `AllocatedBlock` has no destructor, so moving it out of the
                // owner releases nothing: the release obligation moves to the
                // returned segment.
                Ok(block_segment(
                    &block,
                    block_pages(&block).min(requested_pages),
                ))
            }
            other => Err(other),
        }
    }

    /// Returns every block to `allocator`, which is called once from
    /// [`OwnedPages`]'s destructor.
    #[inline]
    pub(crate) fn release(self, allocator: &GlobalAllocator, usage: UsageKind) {
        match self {
            Self::Single(block) => allocator.release_block(block, usage),
            Self::Scatter(blocks) => {
                for block in blocks {
                    allocator.release_block(block, usage);
                }
            }
        }
    }
}

/// Blocks acquired by one allocation attempt.
///
/// Dropping the guard returns every block together with its usage accounting,
/// so a failed attempt leaves neither pages nor statistics behind.
struct PartialBlocks<'a> {
    allocator: &'a GlobalAllocator,
    usage: UsageKind,
    blocks: Vec<AllocatedBlock>,
}

impl<'a> PartialBlocks<'a> {
    fn new(allocator: &'a GlobalAllocator, usage: UsageKind) -> Self {
        Self {
            allocator,
            usage,
            blocks: Vec::new(),
        }
    }

    /// Reserves the worst-case descriptor capacity before any block is taken.
    fn reserve(&mut self, capacity: usize) -> AllocResult {
        self.blocks
            .try_reserve(capacity)
            .map_err(|_| AllocError::NoMemory)
    }

    fn push(&mut self, block: AllocatedBlock) {
        self.blocks.push(block);
    }

    /// Converts the acquired blocks into page storage without releasing them.
    fn into_storage(mut self) -> PagesStorage {
        let blocks = core::mem::take(&mut self.blocks);
        if blocks.len() == 1 {
            // A single block stays inline and costs no descriptors.
            PagesStorage::Single(blocks.into_iter().next().expect("one acquired block"))
        } else {
            PagesStorage::Scatter(blocks)
        }
    }
}

impl Drop for PartialBlocks<'_> {
    fn drop(&mut self) {
        for block in self.blocks.drain(..) {
            self.allocator.release_block(block, self.usage);
        }
    }
}

/// Order of the single block serving a contiguous request.
fn contiguous_order(count: usize) -> AllocResult<usize> {
    debug_assert!(count > 0);
    // ceil(log2(count)); a result too large to shift is also above MAX_ORDER.
    let order = (usize::BITS - (count - 1).leading_zeros()) as usize;
    if order > MAX_ORDER {
        return Err(AllocError::InvalidParam);
    }
    Ok(order)
}

/// Order of the largest block that still fits into `remaining` pages.
fn scatter_order(remaining: usize) -> usize {
    debug_assert!(remaining > 0, "a scatter round starts with pages left");
    let order = (usize::BITS - 1 - remaining.leading_zeros()) as usize;
    order.min(MAX_ORDER)
}

/// Number of pages held by `block`.
fn block_pages(block: &AllocatedBlock) -> usize {
    1 << block.order()
}

/// Bytes accounted for `block`.
fn block_bytes(block: &AllocatedBlock) -> usize {
    block_pages(block) * PAGE_SIZE
}

/// Constraints for one block of `request` inside `physical_range`.
fn block_constraints(
    request: &PageRequest,
    physical_range: Option<Range<usize>>,
) -> PageConstraints {
    PageConstraints {
        physical_range,
        physical_alignment: request.physical_alignment,
        physical_alignment_offset: request.physical_alignment_offset,
        virtual_alignment: request.virtual_alignment,
        physical_boundary: request.physical_boundary,
    }
}

/// Physical window [`Placement::Anywhere`] prefers: above the 32-bit DMA window,
/// so DMA requests keep the low physical memory available.
///
/// `None` when that window does not fit the target's address width. There is
/// then nothing to prefer, and the caller uses the unrestricted placement
/// directly rather than asking the backend for the same memory twice.
fn preferred_high_physical_range() -> Option<Range<usize>> {
    let start = usize::try_from(1u64 << 32).ok()?;
    (start < usize::MAX).then_some(start..usize::MAX)
}

/// Describes the run of `pages` pages of `block` starting at its first page.
fn block_segment(block: &AllocatedBlock, pages: usize) -> PageSegment {
    PageSegment {
        physical_start: PhysAddr::from_usize(block.physical_start()),
        virtual_start: VirtAddr::from_usize(block.virtual_start()),
        page_count: NonZeroUsize::new(pages).expect("a segment covers at least one page"),
    }
}
