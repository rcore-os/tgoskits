//! [ArceOS](https://github.com/arceos-org/arceos) global memory allocator.
//!
//! It provides [`GlobalAllocator`], which implements the trait
//! [`core::alloc::GlobalAlloc`]. A static global variable of type
//! [`GlobalAllocator`] is defined with the `#[global_allocator]` attribute, to
//! be registered as the standard library's default allocator.

#![no_std]

#[allow(unused_imports)]
#[macro_use]
extern crate log;
extern crate alloc;

use core::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use strum::{IntoStaticStr, VariantArray};

const PAGE_SIZE: usize = 0x1000;
const MIN_RECLAIM_PAGES: usize = 16;
const MAX_RECLAIM_ATTEMPTS: usize = 4;

/// A function that tries to reclaim physical pages (e.g. by evicting
/// clean file-backed page cache pages). Returns the number of pages freed.
pub type PageReclaimFn = fn(num_pages: usize) -> usize;

static PAGE_RECLAIM_FN: ax_sync::RawSpinLock<Option<PageReclaimFn>> =
    ax_sync::RawSpinLock::new(None);
static PAGE_RECLAIM_ACTIVE: AtomicBool = AtomicBool::new(false);

struct PageReclaimLease;

impl PageReclaimLease {
    fn try_acquire() -> Option<Self> {
        PAGE_RECLAIM_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for PageReclaimLease {
    fn drop(&mut self) {
        PAGE_RECLAIM_ACTIVE.store(false, Ordering::Release);
    }
}

/// Register a callback that the allocator invokes when a page or Rust heap
/// allocation cannot be satisfied.
///
/// The callback is an allocator-pressure capability: it must not allocate from
/// this allocator, perform I/O, wait for contended locks, or invoke unknown
/// callbacks. It may use try-lock based, clean-page-only eviction.
pub fn register_page_reclaim_fn(f: PageReclaimFn) {
    *PAGE_RECLAIM_FN.lock_irqsave() = Some(f);
}

/// Try to reclaim physical pages by invoking the registered callback.
/// Returns the number of pages actually freed.
///
/// The registration lock and allocator backend lock are released before the
/// callback runs. A typed lease rejects recursive or concurrent reclaim; this
/// is the allocator equivalent of Linux's bounded direct-reclaim context.
pub fn try_page_reclaim(num_pages: usize) -> usize {
    let Some(_lease) = PageReclaimLease::try_acquire() else {
        return 0;
    };
    let reclaim_fn = { *PAGE_RECLAIM_FN.lock_irqsave() };
    reclaim_fn.map_or(0, |f| f(num_pages))
}

pub(crate) fn retry_after_page_reclaim<T>(
    target_pages: usize,
    mut attempt: impl FnMut() -> AllocResult<T>,
    mut reclaim: impl FnMut(usize) -> usize,
) -> AllocResult<T> {
    match attempt() {
        Ok(value) => return Ok(value),
        Err(AllocError::NoMemory) => {}
        Err(error) => return Err(error),
    }

    let target_pages = target_pages.max(MIN_RECLAIM_PAGES);
    for _ in 0..MAX_RECLAIM_ATTEMPTS {
        let reclaimed = reclaim(target_pages);

        // Retry even without local progress: another CPU may have completed a
        // reclaim or deallocation after the first allocation attempt failed.
        match attempt() {
            Ok(value) => return Ok(value),
            Err(AllocError::NoMemory) if reclaimed != 0 => {}
            Err(error) => return Err(error),
        }
    }
    Err(AllocError::NoMemory)
}

impl ReclaimPolicy {
    fn run<T>(
        self,
        pages: usize,
        mut attempt: impl FnMut() -> AllocResult<T>,
        reclaim: impl FnMut(usize) -> usize,
    ) -> AllocResult<T> {
        match self {
            Self::OnFailure => retry_after_page_reclaim(pages, attempt, reclaim),
            Self::Never => attempt(),
        }
    }
}

#[cfg(buddy_slab)]
pub(crate) const fn layout_reclaim_pages(layout: core::alloc::Layout) -> usize {
    layout.size().div_ceil(PAGE_SIZE)
}

mod page;
/// Periodic start window of a page block.
///
/// Re-exported so a caller can name the type of
/// [`PageRequest::physical_boundary`] without depending on `ax-memory-addr`
/// itself. The type is independent of the page backend, so the request field
/// exists in every build.
pub use ax_memory_addr::PhysicalBoundary;
pub use page::{OwnedPages, PageLayout, PageRequest, PageSegment, Placement, ReclaimPolicy};

/// Search alternative placements for a single allocation before reclaiming.
///
/// `candidates` must reproduce the placements in the same order, each for
/// the same transfer. Return `None` from `attempt` only for a placement miss.
/// A terminal error can be returned as `Some(Err(error))`. The first request
/// supplies the reclaim policy and target. An empty search never runs reclaim.
pub fn allocate_from_candidates<I, T>(
    candidates: impl Fn() -> I,
    attempt: impl FnMut(PageRequest) -> Option<T>,
) -> Option<T>
where
    I: IntoIterator<Item = PageRequest>,
{
    search_candidates(candidates, attempt, try_page_reclaim)
}

fn search_candidates<I, T>(
    candidates: impl Fn() -> I,
    mut attempt: impl FnMut(PageRequest) -> Option<T>,
    reclaim: impl FnMut(usize) -> usize,
) -> Option<T>
where
    I: IntoIterator<Item = PageRequest>,
{
    let mut initial = candidates().into_iter().peekable();
    let request = *initial.peek()?;
    let mut first = Some(initial);
    request
        .reclaim
        .run(
            request.count.get(),
            || {
                first
                    .take()
                    .unwrap_or_else(|| candidates().into_iter().peekable())
                    .find_map(|mut candidate| {
                        candidate.reclaim = ReclaimPolicy::Never;
                        attempt(candidate)
                    })
                    .ok_or(AllocError::NoMemory)
            },
            reclaim,
        )
        .ok()
}

/// Test-only counting wrapper around the selected backend allocator.
///
/// Kernel axtests use it to prove that a call path never allocates: probe
/// context may run with the heap allocator's lock already held by the
/// interrupted code, so a whole call chain must stay off the heap. Enabled
/// with the `alloc-audit` feature; nothing here is compiled into production
/// builds.
#[cfg(feature = "alloc-audit")]
pub mod alloc_audit;

#[cfg(all(
    feature = "alloc-audit",
    any(target_os = "none", feature = "global-allocator"),
    not(test)
))]
#[global_allocator]
static GLOBAL_ALLOCATOR_AUDIT: alloc_audit::AuditAllocator = alloc_audit::AuditAllocator;

/// Tracking of memory usage, enabled with the `tracking` feature.
#[cfg(feature = "tracking")]
pub mod tracking;

/// Fixed-capacity tracing for the buddy-slab backend, which provides the event hooks.
#[cfg(all(feature = "memory-trace", buddy_slab))]
pub mod memory_trace;

/// Kinds of memory usage for tracking.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, VariantArray, IntoStaticStr)]
pub enum UsageKind {
    /// Heap allocations made by kernel Rust code.
    RustHeap,
    /// Virtual memory, usually used for user space.
    VirtMem,
    /// Page cache for file systems.
    PageCache,
    /// Page tables.
    PageTable,
    /// Page-backed kernel task stacks.
    TaskStack,
    /// DMA memory.
    Dma,
    /// Physical pages reserved by the non-cacheable conversion pool.
    NonCacheable,
    /// Pages without a more specific usage.
    Global,
}

/// Statistics of memory usages.
#[derive(Clone, Copy)]
pub struct Usages([usize; UsageKind::VARIANTS.len()]);

impl Usages {
    const fn new() -> Self {
        Self([0; UsageKind::VARIANTS.len()])
    }

    #[allow(dead_code)]
    fn alloc(&mut self, kind: UsageKind, size: usize) {
        self.0[kind as usize] += size;
    }

    #[allow(dead_code)]
    fn dealloc(&mut self, kind: UsageKind, size: usize) {
        self.0[kind as usize] -= size;
    }

    /// Get the memory usage for a specific kind.
    pub fn get(&self, kind: UsageKind) -> usize {
        self.0[kind as usize]
    }
}

impl fmt::Debug for Usages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("UsageStats");
        for &kind in UsageKind::VARIANTS {
            d.field(kind.into(), &self.0[kind as usize]);
        }
        d.finish()
    }
}

/// The error type used for allocation operations in `ax-alloc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AllocError {
    /// Invalid size, alignment, or other input parameter.
    #[error("invalid allocation parameter")]
    InvalidParam,
    /// The allocator has already been initialized.
    #[error("allocator is already initialized")]
    AlreadyInitialized,
    /// A region overlaps with an existing managed region.
    #[error("memory region overlaps an existing allocation region")]
    MemoryOverlap,
    /// Not enough memory is available to satisfy the request.
    #[error("not enough memory")]
    NoMemory,
    /// Attempted to deallocate memory that was not allocated.
    #[error("memory was not allocated by this allocator")]
    NotAllocated,
    /// The allocator has not been initialized.
    #[error("allocator is not initialized")]
    NotInitialized,
    /// The requested address or entity was not found.
    #[error("allocation was not found")]
    NotFound,
}

/// A [`Result`] alias with [`AllocError`] as the error type.
pub type AllocResult<T = ()> = Result<T, AllocError>;

// Select implementation based on build.rs-generated cfg flags.
#[cfg(buddy_slab)]
mod buddy_slab;
#[cfg(not(buddy_slab))]
mod stub_impl;

#[cfg(buddy_slab)]
use buddy_slab as imp;
#[cfg(buddy_slab)]
pub use imp::global_add_memory_compact;
pub use imp::{
    DefaultByteAllocator, GlobalAllocator, global_add_memory, global_init, init_percpu_slab,
};
#[cfg(not(buddy_slab))]
use stub_impl as imp;

/// Returns the reference to the global allocator.
pub fn global_allocator() -> &'static GlobalAllocator {
    imp::global_allocator()
}

/// Stub for builds without an allocator backend.
///
/// # Safety
/// The address range must be writable, uniquely owned, and remain mapped for
/// the allocator lifetime. It must not overlap managed memory.
#[cfg(not(buddy_slab))]
pub unsafe fn global_add_memory_compact(_start_vaddr: usize, _size: usize) -> AllocResult<usize> {
    unimplemented!("no allocator backend enabled")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_follows_a_complete_placement_search() {
        use core::{cell::Cell, num::NonZeroUsize};

        use ax_memory_addr::{PhysAddr, PhysAddrRange};

        let windows = [1, 2].map(|page| {
            PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Dma).within(PhysAddrRange::new(
                PhysAddr::from_usize(page * PAGE_SIZE),
                PhysAddr::from_usize((page + 1) * PAGE_SIZE),
            ))
        });
        for required_reclaims in [0, 1] {
            let reclaims = Cell::new(0);
            let attempts = Cell::new(0);
            let choice = search_candidates(
                || windows,
                |request| {
                    assert_eq!(request.reclaim, ReclaimPolicy::Never);
                    let index = attempts.get() % windows.len();
                    assert_eq!(request.placement, windows[index].placement);
                    attempts.set(attempts.get() + 1);
                    (index == 1 && reclaims.get() == required_reclaims).then_some(index)
                },
                |_| {
                    assert_eq!(attempts.get(), windows.len());
                    reclaims.set(reclaims.get() + 1);
                    1
                },
            );
            assert_eq!(choice, Some(1));
            assert_eq!(reclaims.get(), required_reclaims);
        }
    }

    #[test]
    fn no_memory_retries_after_reclaim_progress() {
        let mut attempts = 0;
        let mut reclaims = 0;
        let result = retry_after_page_reclaim(
            1,
            || {
                attempts += 1;
                (attempts == 2).then_some(42).ok_or(AllocError::NoMemory)
            },
            |target| {
                reclaims += 1;
                assert_eq!(target, MIN_RECLAIM_PAGES);
                1
            },
        );

        assert_eq!(result, Ok(42));
        assert_eq!(attempts, 2);
        assert_eq!(reclaims, 1);
    }

    #[test]
    fn zero_reclaim_progress_gets_one_concurrent_retry() {
        let mut attempts = 0;
        let mut reclaims = 0;
        let result = retry_after_page_reclaim::<()>(
            32,
            || {
                attempts += 1;
                Err(AllocError::NoMemory)
            },
            |target| {
                reclaims += 1;
                assert_eq!(target, 32);
                0
            },
        );

        assert_eq!(result, Err(AllocError::NoMemory));
        assert_eq!(attempts, 2);
        assert_eq!(reclaims, 1);
    }

    #[test]
    fn non_memory_error_does_not_enter_reclaim() {
        let mut reclaims = 0;
        let result = retry_after_page_reclaim::<()>(
            1,
            || Err(AllocError::InvalidParam),
            |_| {
                reclaims += 1;
                1
            },
        );

        assert_eq!(result, Err(AllocError::InvalidParam));
        assert_eq!(reclaims, 0);
    }

    #[test]
    fn reclaim_progress_has_a_bounded_retry_budget() {
        let mut attempts = 0;
        let mut reclaims = 0;
        let result = retry_after_page_reclaim::<()>(
            usize::MAX,
            || {
                attempts += 1;
                Err(AllocError::NoMemory)
            },
            |_| {
                reclaims += 1;
                1
            },
        );

        assert_eq!(result, Err(AllocError::NoMemory));
        assert_eq!(attempts, MAX_RECLAIM_ATTEMPTS + 1);
        assert_eq!(reclaims, MAX_RECLAIM_ATTEMPTS);
    }
}
