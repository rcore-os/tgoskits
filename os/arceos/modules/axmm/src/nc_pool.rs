//! Kernel-owned non-cacheable page runs for the DMA path.
//!
//! A device gets memory that is already Normal non-cacheable in the kernel direct
//! map, never a second alias over write-back pages. Two shapes serve it, and both
//! keep the real owner on the kernel side:
//!
//! - A run narrower than one canonical direct-map leaf is leased from a
//!   [`NonCacheableExtent`]. The leaf belongs to the pool in this module, one
//!   extent leases one run at a time, and the device only ever sees the pages it
//!   was given.
//! - A run of at least one leaf gets an owner of its own. The attribute switch
//!   replaces whole direct-map leaves, so the owner is rounded up to a
//!   power-of-two page count that covers them, and the caller receives the
//!   sub-run it asked for.
//!
//! Neither shape exposes padding, a neighbouring frame or a bare address. An owner
//! is restored only through [`NonCacheableAllocation::release`], which is also the
//! only path that returns the pages to the allocator; a dropped allocation
//! quarantines its run exactly as [`NonCacheablePages`] does.
//!
//! The pool is the only place a converted extent is found, so publication, the
//! lease that justifies it and the removal of an idle extent happen under one
//! lock. An extent whose last lease is gone leaves the pool under that lock and is
//! restored after it, so its run can never be selected again before it is
//! write-back. Nothing allocates, releases or logs while the lock is held.

use alloc::vec::Vec;
use core::num::NonZeroUsize;

use ax_alloc::{AllocError, PageLayout, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_2M, PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_sync::RawSpinLock;

use crate::{
    MmError, MmResult, NonCacheablePages,
    nc_extent::{
        ExtentClaim, MAX_EXTENT_PAGES, NonCacheableExtent, shape_admits, validate_request,
    },
};

/// One canonical direct-map leaf: the smallest run the attribute switch replaces
/// as a whole on the AArch64 4 KiB granule.
///
/// The boot policy keeps a free RAM range mapped no coarser than this, so one leaf
/// is a run the switch can replace. It is only the shape this module asks the
/// allocator for: whether the leaves of a real candidate have that size is checked
/// against the live page table by [`NonCacheablePages::convert`], which refuses
/// instead of assuming it.
const LEAF_BYTES: usize = PAGE_SIZE_2M;

/// The same leaf as the page count a page request takes.
const LEAF_PAGES: NonZeroUsize = match NonZeroUsize::new(LEAF_BYTES / PAGE_SIZE_4K) {
    Some(pages) => pages,
    // `PAGE_SIZE_2M` is a positive multiple of the base page, so this arm is
    // unreachable; the count has to be a `NonZeroUsize` to build a request.
    None => panic!("a direct-map leaf holds at least one page"),
};

/// An extent that cannot describe a leaf cannot carry one either.
const _: () = assert!(
    LEAF_PAGES.get() <= MAX_EXTENT_PAGES,
    "one direct-map leaf has to fit one extent"
);

/// Number of publications attempted before a pool another CPU moves is reported
/// busy.
const POOL_ATTEMPTS: usize = 4;

/// Number of owners attempted for one large request.
const OWNER_ATTEMPTS: usize = 2;

/// Every extent the kernel keeps for later small DMA runs.
///
/// The pool holds the extent itself, so a leased run is leased from a real owner
/// whose pages never left the kernel. An entry is removed under the same lock that
/// takes its idle owner back, which is why it can never be handed out again after
/// its pages returned to the allocator.
static EXTENTS: RawSpinLock<Vec<NonCacheableExtent>> = RawSpinLock::new(Vec::new());

/// Where the pages of one allocation come from.
#[derive(Debug)]
enum Backing {
    /// A run leased from one published extent.
    Extent(ExtentClaim),
    /// A whole run converted for this allocation alone.
    Dedicated(NonCacheablePages),
}

/// One kernel-owned non-cacheable run handed to a single device.
///
/// The value exposes the physical and virtual range of the run, but never a slice
/// or a reference over it: while it lives the pages belong to a device and to
/// non-cacheable CPU accesses, so an ordinary `&[u8]` would claim an exclusivity
/// this owner does not have. [`Self::segment`] reports exactly the requested
/// pages, never the leaf padding around them.
#[must_use = "dropping the allocation quarantines its run instead of restoring it"]
#[derive(Debug)]
pub struct NonCacheableAllocation {
    segment: PageSegment,
    backing: Backing,
}

impl NonCacheableAllocation {
    /// Allocates one non-cacheable run for `request`.
    ///
    /// Only a [`PageLayout::Contiguous`] request of [`UsageKind::Dma`] is
    /// answered. A run narrower than one leaf is leased from an already converted
    /// extent when one can carry it; otherwise one more leaf is converted, and a
    /// window that cannot hold a leaf falls back to the exact request. A run of at
    /// least one leaf always gets an owner of its own.
    ///
    /// Every physical constraint the planner put into `request` is honoured as
    /// given: the half-open window is never widened, both alignments keep their
    /// remainder, and the periodic boundary judges the transfer that starts at the
    /// returned run. A request whose grids no whole-leaf owner can carry is
    /// refused rather than rounded onto another grid.
    ///
    /// # Safety
    ///
    /// The caller proves that no other agent uses the frames of the returned run
    /// while this call converts them and for as long as the allocation lives: no
    /// CPU executes an access that expects other attributes, no device transaction
    /// is in flight, no user or guest mapping and no stage-2 alias exists, no other
    /// kernel mapping such as an `iomap_*` result covers the frames, and no
    /// page-table root that still maps them with other attributes can be loaded. A
    /// canonical direct-map translation already in the inner-shareable domain is
    /// not part of that list: the attribute switch in [`NonCacheablePages`]
    /// invalidates the whole converted run break-before-make itself.
    ///
    /// The frames this call obtains come straight from the page allocator, so they
    /// were never mapped anywhere and the proof above is about the request's
    /// window, not about memory the caller already owned.
    pub unsafe fn allocate(request: PageRequest) -> MmResult<Self> {
        let pages = validate_request(&request)?;
        if pages < MAX_EXTENT_PAGES {
            allocate_small(request)
        } else {
            allocate_large(request)
        }
    }

    /// Returns the physical and virtual range of the run.
    ///
    /// Addresses and a page count only: the pages belong to a device while this
    /// allocation lives, so no slice or reference over them can be formed.
    pub const fn segment(&self) -> PageSegment {
        self.segment
    }

    /// Restores Normal write-back attributes and returns the pages.
    ///
    /// # Safety
    ///
    /// This caller proves that the run has no access left to protect: no CPU
    /// executes an access to it, no device transaction is in flight, the device is
    /// quiesced, and no other usable mapping of these frames exists. As in
    /// [`Self::allocate`], stale canonical direct-map translations already in the
    /// inner-shareable domain are covered by the switch's own invalidation rather
    /// than by this contract.
    ///
    /// A refused or unconfirmed restore leaves the pages non-cacheable or in an
    /// unknown attribute state. The range is then quarantined: its record stays,
    /// the pages stay allocated, and neither is ever handed out again.
    pub unsafe fn release(self) -> MmResult {
        let mut this = core::mem::ManuallyDrop::new(self);
        // SAFETY: `this` never runs `Drop`, and the backing is taken exactly once
        // here; `segment` is `Copy` and needs no such care.
        let backing = unsafe { core::ptr::read(&this.backing) };
        match backing {
            // SAFETY: the caller's proof covers a dedicated owner unchanged.
            Backing::Dedicated(owner) => unsafe { owner.release() },
            // SAFETY: the caller's proof covers the leased run, which is what its
            // extent needs before the pages may be published again.
            Backing::Extent(claim) => unsafe { return_claim(claim) },
        }
    }
}

impl Drop for NonCacheableAllocation {
    fn drop(&mut self) {
        // `Drop` cannot prove that every CPU, device and second mapping stopped
        // reaching the run, so nothing is restored here: a leased run keeps its
        // pages occupied, and a dedicated owner quarantines its own on drop. Both
        // are announced, because neither range may be handed out again.
        error!(
            "non-cacheable DMA allocation dropped without release: physical {:#x}..{:#x} (virtual \
             {:#x}..{:#x}, {} pages, {})",
            self.segment.physical_start.as_usize(),
            self.segment.physical_start.as_usize() + self.segment.page_count.get() * PAGE_SIZE_4K,
            self.segment.virtual_start.as_usize(),
            self.segment.virtual_start.as_usize() + self.segment.page_count.get() * PAGE_SIZE_4K,
            self.segment.page_count.get(),
            match self.backing {
                Backing::Extent(_) => "leased from an extent that keeps the pages occupied",
                Backing::Dedicated(_) => "dedicated, so the owner quarantines the pages",
            },
        );
    }
}

/// Allocates a run narrower than one leaf.
fn allocate_small(request: PageRequest) -> MmResult<NonCacheableAllocation> {
    // A published extent is tried first: its pages are already converted.
    if let Some(claim) = lease_published(&request)? {
        return Ok(from_claim(claim));
    }
    // A window that cannot hold a leaf answers `None`, and a leaf whose shape
    // cannot carry this run is not converted at all.
    if let Some(extent) = convert_leaf(&request)? {
        return publish_leaf(extent, &request);
    }
    allocate_exact(request)
}

/// Wraps one lease as an allocation of exactly the leased pages.
fn from_claim(claim: ExtentClaim) -> NonCacheableAllocation {
    NonCacheableAllocation {
        segment: claim.segment(),
        backing: Backing::Extent(claim),
    }
}

/// Leases the request from a published extent, or `None` when none can carry it.
fn lease_published(request: &PageRequest) -> MmResult<Option<ExtentClaim>> {
    let mut pool = EXTENTS.lock_irqsave();
    lease_published_in(&mut pool, request)
}

/// Leases the request from one of the extents `pool` already publishes.
///
/// An extent that cannot place a well-formed request is skipped instead of being
/// reported: the extents have different addresses and sizes, so another one may
/// still carry the run.
fn lease_published_in(
    pool: &mut [NonCacheableExtent],
    request: &PageRequest,
) -> MmResult<Option<ExtentClaim>> {
    for extent in pool.iter_mut() {
        match extent.try_claim(request) {
            Ok(Some(claim)) => return Ok(Some(claim)),
            // Well formed, but this extent has no free run of the requested shape.
            Ok(None) => {}
            // An extent whose owner was taken back is removed from the pool under
            // this lock, so this arm never fails a request another one can serve.
            Err(MmError::BadState(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Converts one fresh leaf for the pool, or `None` when it would not be used.
///
/// The shape prior is the point of this function: a leaf is made non-cacheable
/// only when the exact candidate that came back admits the run, so a window and a
/// boundary that leave no legal start never cost an attribute switch.
fn convert_leaf(request: &PageRequest) -> MmResult<Option<NonCacheableExtent>> {
    let pages = match global_allocator().allocate_pages(leaf_request(request)) {
        Ok(pages) => pages,
        // A window that cannot hold one aligned leaf is not a failure of the
        // request: the caller still has the exact request as a fallback.
        Err(AllocError::NoMemory | AllocError::InvalidParam | AllocError::NotInitialized) => {
            return Ok(None);
        }
        Err(error) => return Err(map_alloc_error(error)),
    };
    let Some(segment) = pages.contiguous_segment() else {
        return Err(MmError::BadState(
            "a contiguous leaf request is not one block",
        ));
    };
    if !shape_admits(segment, request) {
        // Dropping the owner returns the pages before anything was converted.
        return Ok(None);
    }
    // SAFETY: the allocator handed this leaf out inside this call, so no CPU,
    // device, guest, mapping or page-table root reaches it: the run was never
    // published, and the proof that no other agent exists is the caller's, stated
    // once in `allocate`.
    match unsafe { NonCacheablePages::convert(pages) } {
        Ok(owner) => match NonCacheableExtent::new(owner) {
            Ok(extent) => Ok(Some(extent)),
            // `ExtentState` refuses only shapes a leaf cannot have, so this is a
            // defensive restore of an owner that was never published.
            Err(owner) => {
                restore_pages(owner);
                Ok(None)
            }
        },
        // A switch that never started returned the pages to the allocator and left
        // the range write-back, so the exact request may still get an owner; a
        // switch that was not confirmed quarantined itself and logged it.
        Err(_) => Ok(None),
    }
}

/// Publishes one freshly converted leaf and leases the request from it.
///
/// Publication and the lease belong to one acquisition: the pool is the only place
/// a converted extent is found, so a run cannot be leased twice, and an extent that
/// never entered the pool is restored instead of being dropped into quarantine.
fn publish_leaf(
    extent: NonCacheableExtent,
    request: &PageRequest,
) -> MmResult<NonCacheableAllocation> {
    let mut pending = Some(extent);
    // Room for one more entry, reserved before the lock takes it.
    let mut spare = match reserve_pool(pool_len().saturating_add(1)) {
        Ok(table) => Some(table),
        Err(error) => {
            restore_pending(&mut pending);
            return Err(error);
        }
    };

    for _ in 0..POOL_ATTEMPTS {
        let mut retry = None;
        let mut leased = None;
        let mut replaced = None;
        {
            let mut pool = EXTENTS.lock_irqsave();
            if let Some(extent) = pending.take() {
                match insert_extent(&mut pool, extent, &mut spare) {
                    Insertion::Inserted { index, retired } => {
                        replaced = retired;
                        // The leaf was chosen because this exact shape admits the
                        // run, and nothing is leased from it yet.
                        match pool[index].try_claim(request) {
                            Ok(claim) => leased = claim,
                            Err(error) => return Err(error),
                        }
                        // A published extent carrying the same run is just as
                        // valid, and the new leaf stays pooled either way.
                        if leased.is_none() {
                            match lease_published_in(&mut pool, request) {
                                Ok(claim) => leased = claim,
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    // The reservation was sized for a shorter pool than another
                    // CPU left behind: the leaf comes back and is retried.
                    Insertion::NeedCapacity { extent, needed } => {
                        pending = Some(extent);
                        retry = Some(needed);
                    }
                }
            }
        }
        // The replaced table is dropped here, never under the lock.
        drop(replaced);
        if let Some(needed) = retry {
            match reserve_pool(needed) {
                Ok(table) => {
                    spare = Some(table);
                    continue;
                }
                Err(error) => {
                    restore_pending(&mut pending);
                    return Err(error);
                }
            }
        }
        let Some(claim) = leased else {
            // The chosen shape admitted the run before the conversion, so an empty
            // extent of that shape leases it afterwards as well.
            return Err(MmError::BadState(
                "a converted extent does not admit its own run",
            ));
        };
        return Ok(from_claim(claim));
    }

    // Every attempt found the pool grown past the reservation it observed.
    restore_pending(&mut pending);
    Err(MmError::NoMemory)
}

/// Allocates exactly the requested pages and hands them to the caller alone.
fn allocate_exact(request: PageRequest) -> MmResult<NonCacheableAllocation> {
    let pages = global_allocator()
        .allocate_pages(request)
        .map_err(map_alloc_error)?;
    // SAFETY: as in `allocate`: the pages were obtained by this call and never
    // published, so no other agent reaches them.
    let owner = unsafe { NonCacheablePages::convert(pages) }?;
    Ok(NonCacheableAllocation {
        segment: owner.segment(),
        backing: Backing::Dedicated(owner),
    })
}

/// Allocates a run of at least one leaf with an owner of its own.
///
/// The switch replaces whole leaves, so the owner is a power-of-two page count that
/// is a whole number of leaves, placed on a grid that carries both its own size and
/// the request's alignment. The run the caller asked for is then a sub-run of that
/// owner, and the offset search is what keeps the request's alignment remainder,
/// virtual grid and periodic boundary: the owner's own start is only leaf aligned,
/// never a device address.
fn allocate_large(request: PageRequest) -> MmResult<NonCacheableAllocation> {
    let mut owner_pages = next_owner_pages(request.count.get())?;
    for _ in 0..OWNER_ATTEMPTS {
        let pages = global_allocator()
            .allocate_pages(owner_request(&request, owner_pages))
            .map_err(map_alloc_error)?;
        let Some(segment) = pages.contiguous_segment() else {
            return Err(MmError::BadState(
                "a contiguous owner request is not one block",
            ));
        };
        if !segment
            .physical_start
            .as_usize()
            .is_multiple_of(owner_alignment(owner_pages, &request))
        {
            // The owner request asks for this alignment and the page backend
            // verifies what it was asked for, so this is a broken invariant.
            return Err(MmError::BadState(
                "an owner block does not carry its own alignment",
            ));
        }

        match place_sub_run(owner_pages.get(), segment, &request) {
            SubRun::Fits(offset) => {
                let run = PageSegment {
                    physical_start: PhysAddr::from_usize(
                        segment.physical_start.as_usize() + offset,
                    ),
                    virtual_start: VirtAddr::from_usize(segment.virtual_start.as_usize() + offset),
                    page_count: request.count,
                };
                // SAFETY: the pages were obtained by this call and are converted
                // before anything is published; the caller's proof covers them.
                let owner = unsafe { NonCacheablePages::convert(pages) }?;
                return Ok(NonCacheableAllocation {
                    segment: run,
                    backing: Backing::Dedicated(owner),
                });
            }
            // The legal start lies past this owner, so a bigger one is needed; the
            // pages go back before it is retried.
            SubRun::Larger(needed) => {
                drop(pages);
                owner_pages = next_owner_pages(needed)?;
            }
            SubRun::Impossible => {
                return Err(MmError::InvalidInput(
                    "the requested grids cannot be carried by one whole leaf",
                ));
            }
        }
    }
    Err(MmError::NoMemory)
}

/// The request that obtains one leaf for the pool.
fn leaf_request(request: &PageRequest) -> PageRequest {
    PageRequest {
        count: LEAF_PAGES,
        // The whole leaf has to lie inside the request's window: only the leased
        // run is published, but the extent's own frames stay non-cacheable.
        placement: request.placement,
        // Leaf alignment is what makes the area between two addresses a whole
        // leaf; the request's own alignment is kept on top of it.
        physical_alignment: LEAF_BYTES.max(request.physical_alignment),
        physical_alignment_offset: 0,
        // The lease inside the extent carries the request's virtual grid, which
        // `ExtentState` judges on the real addresses.
        virtual_alignment: PAGE_SIZE_4K,
        // The boundary covers the transfer, not the leaf that carries it.
        physical_boundary: None,
        layout: PageLayout::Contiguous,
        usage: UsageKind::Dma,
    }
}

/// The request that obtains the whole-leaf owner of one large run.
fn owner_request(request: &PageRequest, owner_pages: NonZeroUsize) -> PageRequest {
    PageRequest {
        count: owner_pages,
        // The padding the leaf rounding adds is never published, so it has to stay
        // inside the request's window as well: the window is not widened for it.
        placement: request.placement,
        physical_alignment: owner_alignment(owner_pages, request),
        physical_alignment_offset: 0,
        // The owner only has to be page aligned: the run inside it carries the
        // request's virtual grid through the offset search.
        virtual_alignment: PAGE_SIZE_4K,
        physical_boundary: None,
        layout: PageLayout::Contiguous,
        usage: UsageKind::Dma,
    }
}

/// Alignment the owner block has to carry.
///
/// It is a power of two of at least the owner's own byte length, which is what
/// keeps every converted leaf whole, and of at least the request's physical
/// alignment, which is what lets the offset carry only the requested remainder. A
/// request so wide that its length saturates is refused by the page backend rather
/// than placed here.
fn owner_alignment(owner_pages: NonZeroUsize, request: &PageRequest) -> usize {
    owner_pages
        .get()
        .saturating_mul(PAGE_SIZE_4K)
        .max(request.physical_alignment)
}

/// Smallest power-of-two page count that covers `pages` and at least one leaf.
fn next_owner_pages(pages: usize) -> MmResult<NonZeroUsize> {
    let rounded = pages
        .checked_next_power_of_two()
        .and_then(NonZeroUsize::new)
        .ok_or(MmError::InvalidInput("owner size overflows"))?;
    Ok(rounded.max(LEAF_PAGES))
}

/// Where inside a whole-leaf owner the requested run may start.
#[derive(Debug, Eq, PartialEq)]
enum SubRun {
    /// The run starts `offset` bytes into the owner.
    Fits(usize),
    /// No start inside this owner: an owner of `pages` pages would carry the run.
    Larger(usize),
    /// No whole-leaf owner of any size carries the requested grids.
    Impossible,
}

/// Places a run of `request` inside an owner of `owner_pages` pages.
///
/// This is geometry only: it reads addresses and a request, never a page table, so
/// the rules it applies can be exercised without a platform. The caller has to
/// place the owner first, on a grid that carries the request's physical alignment.
///
/// Both required grids are powers of two, so their intersection is one congruence
/// class of offsets whose step is the coarser grid; the requested remainder and the
/// virtual grid together decide the first candidate. The periodic boundary is
/// judged on the transfer that starts at the candidate, which is why it can move
/// the start further into the owner.
fn place_sub_run(owner_pages: usize, owner: PageSegment, request: &PageRequest) -> SubRun {
    let Some(owner_bytes) = owner_pages.checked_mul(PAGE_SIZE_4K) else {
        return SubRun::Impossible;
    };
    let Some(run_bytes) = request.count.get().checked_mul(PAGE_SIZE_4K) else {
        return SubRun::Impossible;
    };
    let alignment = request.physical_alignment;
    let virtual_modulus = request.virtual_alignment;
    // The owner request asks for `alignment` itself, and the page backend verifies
    // what it was asked for, so the start carries the grid instead of a remainder.
    debug_assert!(owner.physical_start.as_usize().is_multiple_of(alignment));

    let physical_remainder = request.physical_alignment_offset;
    let virtual_offset = owner.virtual_start.as_usize() % virtual_modulus;
    let virtual_remainder = if virtual_offset == 0 {
        0
    } else {
        virtual_modulus - virtual_offset
    };
    // The finer grid decides which remainders are reachable at all: a start can
    // only be one residue modulo its own step.
    let finer = alignment.min(virtual_modulus);
    if physical_remainder % finer != virtual_remainder % finer {
        return SubRun::Impossible;
    }
    let (first_offset, step) = if alignment >= virtual_modulus {
        (physical_remainder, alignment)
    } else {
        (virtual_remainder, virtual_modulus)
    };

    let Some(start) = legal_start(owner.physical_start, first_offset, step, request) else {
        return SubRun::Impossible;
    };
    let Some(end) = start.checked_add(run_bytes) else {
        return SubRun::Impossible;
    };
    if end <= owner_bytes {
        SubRun::Fits(start)
    } else {
        // One page count large enough to hold this start; the caller rounds it up
        // to the whole leaves it still has to cover.
        match end.checked_add(PAGE_SIZE_4K - 1) {
            Some(bytes) => SubRun::Larger(bytes / PAGE_SIZE_4K),
            None => SubRun::Impossible,
        }
    }
}

/// Offset of the first start that satisfies the periodic boundary, if any.
///
/// Candidate starts differ by `step`, so their boundary phases are one congruence
/// class modulo the period; its smallest member decides whether the class reaches
/// the accepted window at all. A class that does not reach it keeps that phase for
/// every owner on this grid, so no owner size changes the answer.
fn legal_start(
    physical_start: PhysAddr,
    first_offset: usize,
    step: usize,
    request: &PageRequest,
) -> Option<usize> {
    let Some(boundary) = request.physical_boundary.as_ref() else {
        return Some(first_offset);
    };
    let period = boundary.period.get();
    let length = boundary.length.get();
    if length > period {
        // A transfer longer than its own period has no legal start at all.
        return None;
    }
    let start = physical_start.as_usize().checked_add(first_offset)?;
    if step >= period {
        // Every candidate keeps the same phase, whether or not this owner holds it.
        return boundary.contains_start(start).then_some(first_offset);
    }
    let base = boundary.phase(start);
    let lowest = base % step;
    if lowest > period - length {
        return None;
    }
    // `lowest` and `base` agree modulo `step`, and the period is a whole number of
    // steps, so the distance to the first candidate with that phase is exact.
    let distance = (lowest + period - base) % period;
    first_offset.checked_add(distance)
}

/// Outcome of appending one extent to the pool.
enum Insertion {
    /// The extent is in the pool at `index`; the replaced table is dropped after
    /// the lock.
    Inserted {
        index: usize,
        retired: Option<Vec<NonCacheableExtent>>,
    },
    /// The reservation was sized for a shorter pool than another CPU left behind.
    NeedCapacity {
        extent: NonCacheableExtent,
        needed: usize,
    },
}

/// Appends `extent` to the pool, growing it from a table reserved outside the lock.
///
/// The returned table is the replaced one and has to be dropped after the lock. An
/// extent that does not fit the reservation comes back so the caller can reserve a
/// larger table.
fn insert_extent(
    pool: &mut Vec<NonCacheableExtent>,
    extent: NonCacheableExtent,
    spare: &mut Option<Vec<NonCacheableExtent>>,
) -> Insertion {
    if pool.len() < pool.capacity() {
        pool.push(extent);
        return Insertion::Inserted {
            index: pool.len() - 1,
            retired: None,
        };
    }
    let needed = pool.len().saturating_add(1);
    match spare.take() {
        Some(mut prepared) if prepared.capacity() >= needed => {
            // `append` moves the entries instead of copying them, so the pool keeps
            // one owner per extent.
            prepared.append(pool);
            prepared.push(extent);
            let retired = core::mem::replace(pool, prepared);
            Insertion::Inserted {
                index: pool.len() - 1,
                retired: Some(retired),
            }
        }
        other => {
            *spare = other;
            Insertion::NeedCapacity { extent, needed }
        }
    }
}

/// Reserves room for `needed` extents outside the pool lock.
fn reserve_pool(needed: usize) -> MmResult<Vec<NonCacheableExtent>> {
    let mut table = Vec::new();
    table.try_reserve(needed).map_err(|_| MmError::NoMemory)?;
    Ok(table)
}

/// Number of extents the pool publishes right now.
fn pool_len() -> usize {
    EXTENTS.lock_irqsave().len()
}

/// Restores the extent a publication attempt could not place.
fn restore_pending(pending: &mut Option<NonCacheableExtent>) {
    if let Some(extent) = pending.take() {
        restore_unpublished(extent);
    }
}

/// Restores one extent that was converted but could not be published.
fn restore_unpublished(mut extent: NonCacheableExtent) {
    match extent.take_idle_pages() {
        Some(pages) => restore_pages(pages),
        // Nothing was leased from an unpublished extent, so this arm only keeps
        // the report honest instead of dropping an owner into quarantine.
        None => error!("an unpublished non-cacheable extent still holds a lease"),
    }
}

/// Restores an owner this module converted but never published.
fn restore_pages(pages: NonCacheablePages) {
    // SAFETY: the owner was converted inside this call, never published and never
    // leased, so nothing but this call reaches the run. `release` logs its own
    // quarantine if the switch back cannot be confirmed.
    let _ = unsafe { pages.release() };
}

/// Returns a leased run to the extent that issued it.
///
/// # Safety
///
/// The caller proves that no CPU and no device reaches the run any more, exactly as
/// [`NonCacheableExtent::release_claim`] requires.
unsafe fn return_claim(claim: ExtentClaim) -> MmResult {
    let mut idle = None;
    let mut retired = None;
    {
        let mut pool = EXTENTS.lock_irqsave();
        let Some(index) = pool.iter().position(|extent| extent.owns(&claim)) else {
            // A live claim keeps its extent busy, so a published extent of this
            // pool always names it; nothing is freed on this path.
            return Err(MmError::BadState("a claim of no published extent"));
        };
        // The token is consumed here, so one lease is never released twice.
        // SAFETY: the caller's proof covers the leased run.
        unsafe { pool[index].release_claim(claim) }?;
        // The last lease makes the extent idle: it leaves the pool under this same
        // lock, so its run cannot be selected again before it is write-back.
        if let Some(pages) = pool[index].take_idle_pages() {
            retired = Some(pool.swap_remove(index));
            idle = Some(pages);
        }
    }
    // Both the retired entry and the owner are handled after the lock: dropping an
    // entry frees its table, and restoring the run must not happen while the pool
    // is held.
    drop(retired);
    match idle {
        // SAFETY: the extent no longer publishes the run, and the caller's proof
        // still holds.
        Some(pages) => unsafe { pages.release() },
        None => Ok(()),
    }
}

/// Maps a page-allocator failure onto this module's error type.
fn map_alloc_error(error: AllocError) -> MmError {
    match error {
        // The backend is unavailable or exhausted: another window may still have
        // memory for this transfer.
        AllocError::NoMemory | AllocError::NotInitialized => MmError::NoMemory,
        // The request itself is unrepresentable, such as a block order above the
        // backend's maximum.
        AllocError::InvalidParam => MmError::InvalidInput("page request"),
        _ => MmError::BadState("page allocator"),
    }
}

#[cfg(test)]
mod tests {
    use ax_alloc::{PhysicalBoundary, Placement};

    use super::*;

    /// Virtual base of the synthetic owners, aligned to every grid used here.
    const VIRT: usize = 0xFFFF_0000_4000_0000;
    /// Physical base of the synthetic owners, leaf and 2 MiB aligned.
    const PHYS: usize = 0x4000_0000;

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("a test value covers at least one page")
    }

    fn request(
        pages: usize,
        alignment: usize,
        offset: usize,
        virtual_alignment: usize,
    ) -> PageRequest {
        PageRequest {
            count: nz(pages),
            placement: Placement::Anywhere,
            physical_alignment: alignment,
            physical_alignment_offset: offset,
            virtual_alignment,
            physical_boundary: None,
            layout: PageLayout::Contiguous,
            usage: UsageKind::Dma,
        }
    }

    fn place(
        owner_pages: usize,
        physical_start: usize,
        virtual_start: usize,
        request: &PageRequest,
    ) -> SubRun {
        place_sub_run(
            owner_pages,
            PageSegment {
                physical_start: PhysAddr::from_usize(physical_start),
                virtual_start: VirtAddr::from_usize(virtual_start),
                page_count: nz(owner_pages),
            },
            request,
        )
    }

    #[test]
    fn allocation_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<NonCacheableAllocation>();
    }

    #[test]
    fn a_leaf_aligned_owner_carries_the_run_at_its_start() {
        let request = request(2, PAGE_SIZE_4K, 0, PAGE_SIZE_4K);
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Fits(0)
        );
    }

    #[test]
    fn the_physical_remainder_chooses_the_offset() {
        // The owner start carries a 64 KiB grid, so the requested remainder is what
        // the offset has to add.
        let request = request(2, 0x1_0000, 0x3000, PAGE_SIZE_4K);
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Fits(0x3000)
        );
    }

    #[test]
    fn the_virtual_grid_chooses_the_offset() {
        // One page into a 64 KiB virtual grid: only a start three pages later keeps
        // that grid, while the physical grid stays satisfied on its own.
        let request = request(1, PAGE_SIZE_4K, 0, 0x1_0000);
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT + 0x1000, &request),
            SubRun::Fits(0x3000)
        );
    }

    #[test]
    fn grids_that_cannot_meet_inside_one_leaf_are_refused() {
        // Four KiB past a 2 MiB grid and a 1 MiB virtual grid share no start.
        let request = request(1, 0x20_0000, PAGE_SIZE_4K, 0x10_0000);
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Impossible
        );
    }

    #[test]
    fn the_periodic_boundary_moves_the_start_inside_the_owner() {
        let mut request = request(1, PAGE_SIZE_4K, 0, PAGE_SIZE_4K);
        request.physical_boundary = Some(PhysicalBoundary {
            period: nz(0x2000),
            offset: 0x1000,
            length: nz(PAGE_SIZE_4K),
        });
        // One page into an 8 KiB period cannot carry a whole page, so the transfer
        // starts at the next period boundary.
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Fits(PAGE_SIZE_4K)
        );
    }

    #[test]
    fn a_start_past_the_owner_asks_for_a_bigger_one() {
        // The remainder sits one page below a 2 MiB grid, so two pages only fit an
        // owner of two leaves.
        let request = request(2, 0x20_0000, 0x1F_F000, PAGE_SIZE_4K);
        assert_eq!(
            place(LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Larger(LEAF_PAGES.get() + 1)
        );
        assert_eq!(
            place(2 * LEAF_PAGES.get(), PHYS, VIRT, &request),
            SubRun::Fits(0x1F_F000)
        );
    }
}
