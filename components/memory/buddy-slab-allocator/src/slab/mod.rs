//! Slab allocator — bitmap-based with lock-free cross-CPU freeing.
//!
//! The [`SlabAllocator`] is a standalone component that manages object allocation
//! within pre-supplied slab pages.  It does **not** allocate pages itself; instead
//! it returns [`SlabAllocResult::NeedsSlab`] to request pages from the caller.
//!
//! Cross-CPU frees go through the lock-free [`SlabPageHeader::remote_free`] path.

/// Per-size-class caches of partially used, full, and empty slab pages.
pub mod cache;
/// Slab page headers, local bitmaps, and lock-free remote-free queues.
pub mod page;
/// Fixed object-size classes and page-count selection for slab pages.
pub mod size_class;

use core::{
    alloc::Layout,
    ptr::NonNull,
    sync::atomic::{AtomicU16, Ordering},
};

use ax_sync::{RawSpinLock, RawSpinLockUnpinnedGuard};
use cache::{CacheDeallocResult, SlabCache};
pub use page::SlabPageHeader;
pub use size_class::SizeClass;

use crate::error::{AllocError, AllocResult};

/// Result of a slab allocation attempt.
pub enum SlabAllocResult {
    /// Object successfully allocated.
    Allocated(
        /// Pointer to the allocated object.
        NonNull<u8>,
    ),
    /// The slab cache for this size class has no free objects.
    /// The caller should allocate `pages` pages from the buddy allocator,
    /// call [`SlabAllocator::add_slab`], and retry.
    NeedsSlab {
        /// Size class whose cache exhausted its available slabs.
        size_class: SizeClass,
        /// Number of consecutive pages required for one slab of `size_class`.
        pages: usize,
    },
}

/// Result of a slab deallocation.
pub enum SlabDeallocResult {
    /// Object freed, nothing else to do.
    Done,
    /// The slab page at `base` became empty and should be returned to the buddy.
    FreeSlab {
        /// Virtual base address of the empty slab page or page run.
        base: usize,
        /// Number of consecutive pages occupied by the slab.
        pages: usize,
    },
}

/// Result of a pool-mediated slab deallocation.
pub enum SlabPoolDeallocResult {
    /// Object freed on the local CPU path.
    Done,
    /// Object was queued onto the owner's remote-free list.
    RemoteQueued,
    /// The slab page at `base` became empty and should be returned to the buddy.
    FreeSlab {
        /// Virtual base address of the empty slab page or page run.
        base: usize,
        /// Number of consecutive pages occupied by the slab.
        pages: usize,
    },
}

/// Size classes that took a cross-CPU free since the owner last walked their
/// full list. It sits outside the slab lock so the lock-free free path can set
/// it, letting the owner skip the linear walk when nothing was announced.
pub struct RemoteFreeHint(AtomicU16);

const _: () = assert!(
    SizeClass::COUNT <= u16::BITS as usize,
    "RemoteFreeHint needs one bit per size class",
);

impl RemoteFreeHint {
    /// Create a hint with no pending class.
    pub const fn new() -> Self {
        Self(AtomicU16::new(0))
    }

    /// Announce a remote free queued for `size_class`.
    #[inline]
    pub fn mark(&self, size_class: SizeClass) {
        self.0.fetch_or(1 << size_class.index(), Ordering::Release);
    }

    /// Clear `size_class`'s flag and report whether it was set. Clearing before
    /// the walk keeps a racing free from being lost: it marks the class again.
    #[inline]
    pub fn take(&self, size_class: SizeClass) -> bool {
        let bit = 1 << size_class.index();
        self.0.fetch_and(!bit, Ordering::AcqRel) & bit != 0
    }

    /// Forget every pending class.
    #[inline]
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}

impl Default for RemoteFreeHint {
    fn default() -> Self {
        Self::new()
    }
}

/// Object-safe slab interface used by [`crate::GlobalAllocator`] EII hooks.
pub trait SlabTrait: Sync {
    /// Logical CPU id this slab belongs to.
    fn cpu_id(&self) -> usize;

    /// Page size used by this slab.
    fn page_size(&self) -> usize;

    /// Allocate one object.
    fn alloc(&self, layout: Layout) -> AllocResult<SlabAllocResult>;

    /// Register a freshly allocated slab page.
    fn add_slab(&self, size_class: SizeClass, base: usize, bytes: usize);

    /// Free an object on the owner CPU path.
    fn dealloc_local(&self, ptr: NonNull<u8>, layout: Layout) -> SlabDeallocResult;

    /// Hint this slab publishes remote frees into; `None` walks on every allocation.
    fn remote_free_hint(&self) -> Option<&RemoteFreeHint> {
        None
    }

    /// Free an object on the remote CPU path.
    fn dealloc_remote(&self, ptr: NonNull<u8>) {
        let owner_cpu = u16::try_from(self.cpu_id()).expect("CPU id exceeds slab owner range");
        let queued = unsafe { SlabPageHeader::queue_remote_free(ptr, owner_cpu, self.page_size()) };
        if let Some(size_class) = queued
            && let Some(hint) = self.remote_free_hint()
        {
            hint.mark(size_class);
        }
    }
}

/// Object-safe slab-pool interface used by [`crate::GlobalAllocator`] EII hooks.
pub trait SlabPoolTrait: Sync {
    /// Return the slab belonging to the current CPU.
    fn current_slab(&self) -> &dyn SlabTrait;

    /// Return the owner slab for the given CPU.
    fn owner_slab(&self, cpu_idx: usize) -> &dyn SlabTrait;

    /// Logical CPU id of the current CPU.
    fn current_cpu_id(&self) -> usize {
        self.current_slab().cpu_id()
    }

    /// Allocate one object from the current CPU's slab.
    fn alloc(&self, layout: Layout) -> AllocResult<SlabAllocResult> {
        self.current_slab().alloc(layout)
    }

    /// Register a freshly allocated slab page in the current CPU's slab.
    fn add_slab(&self, size_class: SizeClass, base: usize, bytes: usize) {
        self.current_slab().add_slab(size_class, base, bytes)
    }

    /// Free an object, routing to local or remote slab ownership as needed.
    fn dealloc(&self, ptr: NonNull<u8>, layout: Layout, owner_cpu: usize) -> SlabPoolDeallocResult {
        if owner_cpu == self.current_cpu_id() {
            match self.current_slab().dealloc_local(ptr, layout) {
                SlabDeallocResult::Done => SlabPoolDeallocResult::Done,
                SlabDeallocResult::FreeSlab { base, pages } => {
                    SlabPoolDeallocResult::FreeSlab { base, pages }
                }
            }
        } else {
            self.owner_slab(owner_cpu).dealloc_remote(ptr);
            SlabPoolDeallocResult::RemoteQueued
        }
    }
}

/// Convenience helpers for callback-style slab access.
pub trait SlabPoolExt: SlabPoolTrait {
    /// Access the current CPU's slab via a callback.
    fn with_current_slab<R>(&self, f: impl FnOnce(&dyn SlabTrait) -> R) -> R {
        f(self.current_slab())
    }

    /// Access the given owner's slab via a callback.
    fn with_owner_slab<R>(&self, cpu_idx: usize, f: impl FnOnce(&dyn SlabTrait) -> R) -> R {
        f(self.owner_slab(cpu_idx))
    }
}

impl<T: ?Sized + SlabPoolTrait> SlabPoolExt for T {}

/// Standalone slab allocator (one per CPU or standalone use).
pub struct SlabAllocator<const PAGE_SIZE: usize = 0x1000> {
    caches: [SlabCache; SizeClass::COUNT],
}

/// Default per-CPU slab wrapper used by EII integrators.
pub struct PerCpuSlab<const PAGE_SIZE: usize = 0x1000> {
    cpu_id: u16,
    inner: RawSpinLock<SlabAllocator<PAGE_SIZE>>,
    remote_hint: RemoteFreeHint,
}

/// Default static slab-pool wrapper used by EII integrators.
pub struct StaticSlabPool<const PAGE_SIZE: usize = 0x1000, const N: usize = 1> {
    slabs: [PerCpuSlab<PAGE_SIZE>; N],
    current_cpu_id: fn() -> usize,
}

impl<const PAGE_SIZE: usize> PerCpuSlab<PAGE_SIZE> {
    /// Create an empty per-CPU slab wrapper for `cpu_id`.
    pub const fn new(cpu_id: u16) -> Self {
        Self {
            cpu_id,
            inner: RawSpinLock::new(SlabAllocator::new()),
            remote_hint: RemoteFreeHint::new(),
        }
    }

    #[inline]
    fn inner(&self) -> RawSpinLockUnpinnedGuard<'_, SlabAllocator<PAGE_SIZE>> {
        // SAFETY: per-CPU slab access preserves the legacy raw-lock contract:
        // the pool selects one owner CPU and callers exclude local re-entry.
        unsafe { self.inner.lock_raw() }
    }

    /// Reset the inner slab allocator to an empty state.
    pub fn reset(&self) {
        *self.inner() = SlabAllocator::new();
        self.remote_hint.clear();
    }

    /// Return this slab's logical CPU id.
    pub const fn cpu_id(&self) -> usize {
        self.cpu_id as usize
    }

    /// Allocate one object.
    pub fn alloc(&self, layout: Layout) -> AllocResult<SlabAllocResult> {
        self.inner().alloc_hinted(layout, Some(&self.remote_hint))
    }

    /// Full-list nodes this slab has walked looking for remote frees.
    #[cfg(feature = "host-test")]
    pub fn full_walk_steps(&self, size_class: SizeClass) -> usize {
        self.inner().full_walk_steps(size_class)
    }

    /// Register a freshly allocated slab page.
    pub fn add_slab(&self, size_class: SizeClass, base: usize, bytes: usize) {
        self.inner().add_slab(size_class, base, bytes, self.cpu_id);
    }

    /// Free an object on the owner CPU path.
    pub fn dealloc_local(&self, ptr: NonNull<u8>, layout: Layout) -> SlabDeallocResult {
        self.inner().dealloc(ptr, layout)
    }

    /// Queue an object onto this slab's remote-free list.
    pub fn dealloc_remote(&self, ptr: NonNull<u8>) {
        if let Some(size_class) =
            unsafe { SlabPageHeader::queue_remote_free(ptr, self.cpu_id, PAGE_SIZE) }
        {
            self.remote_hint.mark(size_class);
        }
    }
}

impl<const PAGE_SIZE: usize, const N: usize> StaticSlabPool<PAGE_SIZE, N> {
    /// Create a static slab pool from pre-built per-CPU slabs and a CPU-id hook.
    pub const fn new(slabs: [PerCpuSlab<PAGE_SIZE>; N], current_cpu_id: fn() -> usize) -> Self {
        Self {
            slabs,
            current_cpu_id,
        }
    }
}

impl<const PAGE_SIZE: usize> SlabAllocator<PAGE_SIZE> {
    /// Create a new (empty) slab allocator.  No pages are owned yet.
    pub const fn new() -> Self {
        Self {
            caches: [
                SlabCache::new(SizeClass::Bytes8),
                SlabCache::new(SizeClass::Bytes16),
                SlabCache::new(SizeClass::Bytes32),
                SlabCache::new(SizeClass::Bytes64),
                SlabCache::new(SizeClass::Bytes128),
                SlabCache::new(SizeClass::Bytes256),
                SlabCache::new(SizeClass::Bytes512),
                SlabCache::new(SizeClass::Bytes1024),
                SlabCache::new(SizeClass::Bytes2048),
            ],
        }
    }
}

impl<const PAGE_SIZE: usize> Default for SlabAllocator<PAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const PAGE_SIZE: usize> SlabAllocator<PAGE_SIZE> {
    /// Try to allocate an object matching `layout`.
    ///
    /// If the matching cache is exhausted, [`SlabAllocResult::NeedsSlab`] is returned
    /// so the caller can supply pages and retry.
    pub fn alloc(&mut self, layout: Layout) -> AllocResult<SlabAllocResult> {
        self.alloc_hinted(layout, None)
    }

    /// Allocate, consulting `hint` before walking the full list for remote
    /// frees; `None` walks every time.
    pub fn alloc_hinted(
        &mut self,
        layout: Layout,
        hint: Option<&RemoteFreeHint>,
    ) -> AllocResult<SlabAllocResult> {
        let sc = SizeClass::from_layout(layout).ok_or(AllocError::InvalidParam)?;
        let cache = &mut self.caches[sc.index()];

        match cache.alloc_object_hinted::<PAGE_SIZE>(|| hint.is_none_or(|hint| hint.take(sc))) {
            Some(addr) => {
                // SAFETY: `addr` is non-null, aligned, and within a live slab page.
                let ptr = unsafe { NonNull::new_unchecked(addr as *mut u8) };
                Ok(SlabAllocResult::Allocated(ptr))
            }
            None => Ok(SlabAllocResult::NeedsSlab {
                size_class: sc,
                pages: sc.slab_pages(PAGE_SIZE),
            }),
        }
    }

    /// Free an object previously allocated with [`alloc`](Self::alloc).
    ///
    /// This is the **local** (owner-CPU) path.  Cross-CPU frees should go through
    /// [`SlabPageHeader::remote_free`] directly (see [`GlobalAllocator`]).
    pub fn dealloc(&mut self, ptr: NonNull<u8>, layout: Layout) -> SlabDeallocResult {
        let sc = SizeClass::from_layout(layout).expect("layout exceeds slab size");
        let cache = &mut self.caches[sc.index()];

        match cache.dealloc_object::<PAGE_SIZE>(ptr.as_ptr() as usize) {
            CacheDeallocResult::Done => SlabDeallocResult::Done,
            CacheDeallocResult::FreeSlab { base, pages } => {
                SlabDeallocResult::FreeSlab { base, pages }
            }
        }
    }

    /// Supply a freshly allocated slab page to the given size class.
    ///
    /// `base` is the virtual address of the page(s), `bytes` = pages × PAGE_SIZE.
    pub fn add_slab(&mut self, size_class: SizeClass, base: usize, bytes: usize, owner_cpu: u16) {
        self.caches[size_class.index()].add_slab(base, bytes, owner_cpu);
    }

    /// Full-list nodes the cache for `size_class` has walked looking for
    /// remote frees.
    #[cfg(feature = "host-test")]
    pub fn full_walk_steps(&self, size_class: SizeClass) -> usize {
        self.caches[size_class.index()].full_walk_steps()
    }
}

impl<const PAGE_SIZE: usize> SlabTrait for PerCpuSlab<PAGE_SIZE> {
    fn cpu_id(&self) -> usize {
        PerCpuSlab::cpu_id(self)
    }

    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc(&self, layout: Layout) -> AllocResult<SlabAllocResult> {
        PerCpuSlab::alloc(self, layout)
    }

    fn add_slab(&self, size_class: SizeClass, base: usize, bytes: usize) {
        PerCpuSlab::add_slab(self, size_class, base, bytes)
    }

    fn dealloc_local(&self, ptr: NonNull<u8>, layout: Layout) -> SlabDeallocResult {
        PerCpuSlab::dealloc_local(self, ptr, layout)
    }

    fn remote_free_hint(&self) -> Option<&RemoteFreeHint> {
        Some(&self.remote_hint)
    }
}

impl<const PAGE_SIZE: usize, const N: usize> SlabPoolTrait for StaticSlabPool<PAGE_SIZE, N> {
    fn current_slab(&self) -> &dyn SlabTrait {
        &self.slabs[(self.current_cpu_id)()]
    }

    fn owner_slab(&self, cpu_idx: usize) -> &dyn SlabTrait {
        &self.slabs[cpu_idx]
    }
}
