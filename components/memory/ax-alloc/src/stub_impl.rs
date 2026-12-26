//! Stub allocator implementation when no backend is enabled.

use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::NonNull,
};

use ax_sync::RawSpinLock;

use super::{
    AllocError, AllocResult, UsageKind, Usages,
    page::{OwnedPages, PageRequest, PageSegment},
};

/// The global allocator instance (stub).
#[cfg_attr(
    all(
        any(target_os = "none", feature = "global-allocator"),
        not(feature = "alloc-audit"),
        not(test)
    ),
    global_allocator
)]
static GLOBAL_ALLOCATOR: GlobalAllocator = GlobalAllocator::new();

/// Placeholder byte allocator type when no backend is enabled.
pub type DefaultByteAllocator = ();

/// The global allocator stub when no backend is enabled.
pub struct GlobalAllocator {
    usages: RawSpinLock<Usages>,
    logical_usages: RawSpinLock<Usages>,
}

impl Default for GlobalAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalAllocator {
    /// Creates a new empty stub allocator.
    pub const fn new() -> Self {
        Self {
            usages: RawSpinLock::new(Usages::new()),
            logical_usages: RawSpinLock::new(Usages::new()),
        }
    }

    /// Returns the name of the allocator.
    pub const fn name(&self) -> &'static str {
        "stub"
    }

    /// Initializes the allocator (stub).
    pub fn init(&self, _start_vaddr: usize, _size: usize) -> AllocResult {
        unimplemented!("no allocator backend enabled, enable the 'buddy-slab' feature")
    }

    /// Add memory (stub).
    pub fn add_memory(&self, _start_vaddr: usize, _size: usize) -> AllocResult {
        unimplemented!("no allocator backend enabled")
    }

    /// Allocate bytes (stub).
    pub fn alloc(&self, _layout: Layout) -> AllocResult<NonNull<u8>> {
        unimplemented!("no allocator backend enabled")
    }

    /// Deallocate bytes (stub).
    pub fn dealloc(&self, _pos: NonNull<u8>, _layout: Layout) {
        unimplemented!("no allocator backend enabled")
    }

    /// Allocates the pages described by `request`.
    ///
    /// A build without a page backend has no pages to hand out, so a valid
    /// request reports [`AllocError::NotInitialized`] while an invalid one is
    /// still rejected instead of silently succeeding.
    pub fn allocate_pages(&'static self, request: PageRequest) -> AllocResult<OwnedPages> {
        request.validate()?;
        Err(AllocError::NotInitialized)
    }

    /// Releases a raw page segment.
    ///
    /// # Safety
    ///
    /// Only a page backend can hand out a segment to release.
    pub unsafe fn release_raw_contiguous(&self, _segment: PageSegment, _usage: UsageKind) {
        unimplemented!("no allocator backend enabled")
    }
    /// Returns used bytes (stub).
    pub fn used_bytes(&self) -> usize {
        0
    }

    /// Returns available bytes (stub).
    pub fn available_bytes(&self) -> usize {
        0
    }

    /// Returns used pages (stub).
    pub fn used_pages(&self) -> usize {
        0
    }

    /// Returns available pages (stub).
    pub fn available_pages(&self) -> usize {
        0
    }

    /// Returns usage statistics.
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

/// Initializes per-CPU allocator state.
///
/// The stub backend has no per-CPU state.
pub fn init_percpu_slab(_cpu_id: usize) {}

/// Initializes the global allocator (stub).
pub fn global_init(start_vaddr: usize, size: usize) -> AllocResult {
    GLOBAL_ALLOCATOR.init(start_vaddr, size)
}

/// Add the given memory region to the global allocator (stub).
pub fn global_add_memory(start_vaddr: usize, size: usize) -> AllocResult {
    GLOBAL_ALLOCATOR.add_memory(start_vaddr, size)
}

unsafe impl GlobalAlloc for GlobalAllocator {
    unsafe fn alloc(&self, _layout: Layout) -> *mut u8 {
        unimplemented!("no allocator backend enabled")
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {
        unimplemented!("no allocator backend enabled")
    }
}

/// Absent page storage: without a page backend no owner can be constructed, so
/// this type has no values at all.
pub(crate) enum PagesStorage {}

impl PagesStorage {
    pub(crate) fn allocated_pages(&self) -> usize {
        match *self {}
    }

    /// A storage value cannot exist, so this iterator is never produced; it is
    /// empty rather than unreachable so the signature stays a plain iterator.
    pub(crate) fn segments(
        &self,
        _requested_pages: usize,
    ) -> impl Iterator<Item = PageSegment> + '_ {
        core::iter::empty()
    }

    pub(crate) fn contiguous_segment(&self, _requested_pages: usize) -> Option<PageSegment> {
        match *self {}
    }

    pub(crate) fn zero(&mut self, _requested_pages: usize) {
        match *self {}
    }
}
