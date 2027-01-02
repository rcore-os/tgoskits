//! Kernel-owned non-cacheable page runs for the DMA path.
//!
//! A device gets memory that is already Normal non-cacheable in the kernel direct
//! map, never a second alias over write-back pages. Two shapes serve it, and both
//! keep the real owner on the kernel side:
//!
//! - A run narrower than one canonical direct-map leaf is leased from a
//!   [`NonCacheableExtent`]. The leaf belongs to the pool in this module, disjoint
//!   runs of it are leased to different requests at the same time, and each device
//!   only ever sees the pages it was given.
//! - A run of at least one leaf gets an owner of its own. The attribute switch
//!   replaces whole direct-map leaves, so the owner is rounded up to a
//!   power-of-two page count that covers them, and the caller receives the
//!   sub-run it asked for.
//!
//! Neither shape filters by usage. Owners use the neutral `NonCacheable` physical
//! category, while every logical claim is accounted independently by its requested
//! usage and requested page count.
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

use ax_alloc::{AllocError, OwnedPages, PageRequest, PageSegment, Placement, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_sync::RawSpinLock;

use crate::{
    MmError, MmResult, NonCacheablePages,
    dma_memory::ConversionError,
    error::map_alloc_error,
    nc_extent::{ExtentClaim, NonCacheableExtent, shape_admits, validate_request},
    nc_provider::{NonCacheableMemoryCapability, non_cacheable_capability},
};

/// Leaf geometry is supplied by the installed platform capability. No generic
/// allocator path assumes a particular leaf size.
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
    Dedicated {
        owner: NonCacheablePages,
        usage: ax_alloc::UsageKind,
    },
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
    /// Only a [`PageLayout::Contiguous`] request is answered, whatever its usage:
    /// the usage is accounted, never matched as an eligibility rule. A run narrower
    /// than one leaf is leased from any already converted extent that can carry it;
    /// otherwise one more leaf is converted, and a window
    /// that cannot hold a leaf falls back to the exact request. A run of at least
    /// one leaf always gets an owner of its own.
    ///
    /// Every physical constraint the planner put into `request` is honoured as
    /// given: the half-open window is never widened, both alignments keep their
    /// remainder, and the periodic boundary judges the transfer that starts at the
    /// returned run. A request whose grids no whole-leaf owner can carry is
    /// refused rather than rounded onto another grid.
    ///
    /// # Safety
    ///
    /// The invariant is runtime exclusivity of the whole converted run — every
    /// direct-map leaf this call switches, not only the returned pages — with no
    /// valid reference, alias, guest or DMA-reachable grant left except the canonical
    /// write-back direct-map mapping that the switch replaces. Because that run is a
    /// whole leaf or a whole rounded owner, it is larger than the reported segment by
    /// the leaf padding around it, and the proof has to cover all of it.
    ///
    /// For that whole range, and while the conversion runs, the caller proves that no
    /// CPU executes an access expecting other attributes, that no device transaction
    /// is in flight, that no user or guest mapping and no stage-2 alias exists, that
    /// no other kernel mapping such as an `iomap_*` result covers it, and that no
    /// page-table root still mapping it with other attributes can be loaded.
    ///
    /// These frames are not new memory: they come from the page allocator and may
    /// have been mapped and dropped earlier, so the obligation is about what can
    /// reach them now, not about their history. A canonical direct-map translation
    /// already in the inner-shareable domain is covered by the switch's own
    /// break-before-make invalidation in [`NonCacheablePages`]; every other domain,
    /// and every grant no kernel structure records, stays the caller's to prove, and
    /// nothing here claims to have observed them.
    ///
    /// A request with an explicit window bounds that proof to the window, because the
    /// whole converted run is placed inside it. A request placed `Anywhere` is served
    /// from memory the allocator picks, so the caller has to prove it over every range
    /// the allocator may hand out for it.
    pub unsafe fn allocate(request: PageRequest) -> MmResult<Self> {
        let pages = validate_request(&request)?;
        let capability = non_cacheable_capability().ok_or(MmError::Unsupported)?;
        if !capability
            .max_leaf
            .get()
            .is_multiple_of(capability.base_page.get())
        {
            return Err(MmError::BadState("invalid non-cacheable leaf capability"));
        }
        let leaf_pages = capability.max_leaf.get() / capability.base_page;
        if leaf_pages == 0 {
            return Err(MmError::Unsupported);
        }
        let result = if pages < leaf_pages {
            allocate_small(request, capability, leaf_pages)
        } else {
            allocate_large(request, capability, leaf_pages)
        };
        if result.is_err() {
            crate::dma_memory::record_contiguous_failure();
        }
        result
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
    /// For a run leased from an extent that proof is about the leased run, because the
    /// rest of the extent stays non-cacheable and is not restored. For a dedicated
    /// allocation it is about the whole converted owner, whose attributes this call
    /// switches back, so it is wider than the returned segment.
    ///
    /// A refused or unconfirmed restore leaves the pages non-cacheable or in an
    /// unknown attribute state. The range is then quarantined: its record stays,
    /// the pages stay allocated, and neither is ever handed out again. The retired
    /// logical run is no longer charged, but its physical backing still is.
    pub unsafe fn release(self) -> MmResult {
        let this = core::mem::ManuallyDrop::new(self);
        // SAFETY: `this` never runs `Drop`, and the backing is taken exactly once
        // here; `segment` is `Copy` and needs no such care.
        let backing = unsafe { core::ptr::read(&this.backing) };
        match backing {
            Backing::Dedicated { owner, usage } => {
                // The caller retired the logical run even if restoring its physical
                // backing fails. The owner keeps that backing charged in quarantine.
                release_logical_run(usage, this.segment.page_count);
                // SAFETY: the caller's proof covers a dedicated owner unchanged.
                unsafe { owner.release() }
            }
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
            "non-cacheable allocation dropped without release: physical {:#x}..{:#x} (virtual \
             {:#x}..{:#x}, {} pages, {})",
            self.segment.physical_start.as_usize(),
            self.segment.physical_start.as_usize() + self.segment.page_count.get() * PAGE_SIZE_4K,
            self.segment.virtual_start.as_usize(),
            self.segment.virtual_start.as_usize() + self.segment.page_count.get() * PAGE_SIZE_4K,
            self.segment.page_count.get(),
            match self.backing {
                Backing::Extent(_) => "leased from an extent that keeps the pages occupied",
                Backing::Dedicated { .. } => "dedicated, so the owner quarantines the pages",
            },
        );
    }
}

/// Allocates a run narrower than one leaf.
fn allocate_small(
    request: PageRequest,
    capability: NonCacheableMemoryCapability,
    leaf_pages: usize,
) -> MmResult<NonCacheableAllocation> {
    // A published extent is tried first: its pages are already converted.
    if let Some(claim) = lease_published(&request)? {
        return Ok(from_claim(claim));
    }
    // A window that cannot hold a leaf answers `None`, and a leaf whose shape
    // cannot carry this run is not converted at all.
    if let Some(extent) = convert_leaf(&request, capability, leaf_pages)? {
        return publish_leaf(extent, &request);
    }
    allocate_exact(request)
}

/// Wraps one lease as an allocation of exactly the leased pages.
///
/// The extent judged these addresses against the request before it issued the token, so
/// the lease needs no second pass: unlike a dedicated owner, the pages around it stay
/// non-cacheable and are not restored here.
fn from_claim(claim: ExtentClaim) -> NonCacheableAllocation {
    account_logical_run(claim.usage, claim.page_count);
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
fn convert_leaf(
    request: &PageRequest,
    capability: NonCacheableMemoryCapability,
    leaf_pages: usize,
) -> MmResult<Option<NonCacheableExtent>> {
    let leaf = whole_request(
        request,
        NonZeroUsize::new(leaf_pages).ok_or(MmError::Unsupported)?,
        capability,
    );
    let pages = match global_allocator().allocate_pages(leaf) {
        Ok(pages) => pages,
        // A window that cannot hold one aligned leaf is not a failure of the
        // request: the caller still has the exact request as a fallback.
        Err(AllocError::NoMemory | AllocError::InvalidParam) => {
            return Ok(None);
        }
        Err(error) => return Err(map_alloc_error(error)),
    };
    let segment = contiguous(&pages)?;
    let owner_size = pages
        .allocated_pages()
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::InvalidInput("owner size overflows"))?;
    if !capability.allows(segment.physical_start, owner_size) {
        return Ok(None);
    }
    match shape_admits(segment, request) {
        Ok(true) => {}
        // Dropping the owner returns the pages before anything was converted.
        Ok(false) | Err(MmError::NoMemory) => return Ok(None),
        Err(error) => return Err(error),
    }
    // SAFETY: the allocator handed this leaf out inside this call, so this call is
    // its only owner and nothing was published from it. The proof that no other agent
    // can reach the leaf's frames — the whole leaf, not only the run that will be
    // leased from it — is the caller's, stated once in `allocate`.
    let converted = unsafe { NonCacheablePages::convert_with_status(pages) };
    let Some(owner) = leaf_conversion_candidate(converted)? else {
        return Ok(None);
    };

    match NonCacheableExtent::new(owner) {
        Ok(extent) => Ok(Some(extent)),
        Err(error) => {
            let (error, owner) = *error;
            restore_pages(owner)?;
            // A dedicated run needs no bitmap. Unexpected shape errors still
            // propagate, even after a successful write-back restore.
            match error {
                MmError::NoMemory => Ok(None),
                error => Err(error),
            }
        }
    }
}

/// The exact request may need less scratch than a whole leaf. Only a resource
/// failure that left the candidate write-back and freed it permits this retry.
fn leaf_conversion_candidate(
    result: Result<NonCacheablePages, ConversionError>,
) -> MmResult<Option<NonCacheablePages>> {
    match result {
        Ok(owner) => Ok(Some(owner)),
        Err(ConversionError::Restored(MmError::NoMemory)) => Ok(None),
        Err(error) => Err(error.into()),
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
            restore_pending(&mut pending)?;
            return Err(error);
        }
    };

    for _ in 0..POOL_ATTEMPTS {
        let mut retry = None;
        let mut leased = None;
        let mut replaced = None;
        let mut withdrawn = None;
        let mut failed = None;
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
                            Err(error) => failed = Some(error),
                        }
                        // A published extent carrying the same run is just as
                        // valid, and the new leaf stays pooled either way.
                        if leased.is_none() && failed.is_none() {
                            match lease_published_in(&mut pool, request) {
                                Ok(claim) => leased = claim,
                                Err(error) => failed = Some(error),
                            }
                        }
                        if leased.is_none() {
                            // Nothing was leased from the extent this call just
                            // published, so it leaves the pool again under this same
                            // lock instead of staying behind as an empty entry.
                            withdrawn = Some(pool.swap_remove(index));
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
        // The replaced table is dropped and a withdrawn extent is restored here, never
        // under the lock: dropping a table frees it, and the restore switches leaves.
        drop(replaced);
        if let Some(extent) = withdrawn {
            restore_unpublished(extent)?;
        }
        if let Some(error) = failed {
            return Err(error);
        }
        if let Some(needed) = retry {
            match reserve_pool(needed) {
                Ok(table) => {
                    spare = Some(table);
                    continue;
                }
                Err(error) => {
                    restore_pending(&mut pending)?;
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
    restore_pending(&mut pending)?;
    Err(MmError::NoMemory)
}

/// Allocates exactly the requested pages and hands them to the caller alone.
fn allocate_exact(request: PageRequest) -> MmResult<NonCacheableAllocation> {
    let usage = request.usage;
    let pages = global_allocator()
        .allocate_pages(request.with_usage(ax_alloc::UsageKind::NonCacheable))
        .map_err(map_alloc_error)?;
    let segment = contiguous(&pages)?;
    // SAFETY: this call is the only owner of the pages and has published nothing from
    // them. The proof that no other agent can reach their frames is the caller's,
    // stated once in `allocate`, and it covers the whole converted run.
    let Some(owner) =
        exact_conversion_candidate(unsafe { NonCacheablePages::convert_with_status(pages) })?
    else {
        // On a multi-page-leaf direct map, a sub-leaf fallback page cannot be
        // converted without touching neighbouring frames. Report `NoMemory` so
        // callers iterating direct DMA windows continue to the next window.
        return Err(MmError::NoMemory);
    };
    account_logical_run(usage, segment.page_count);
    Ok(NonCacheableAllocation {
        segment,
        backing: Backing::Dedicated { owner, usage },
    })
}

/// Maps a sub-leaf exact fallback miss to `Ok(None)` so multi-window direct DMA
/// searches can move on, while keeping quarantine and real state errors fatal.
fn exact_conversion_candidate(
    result: Result<NonCacheablePages, ConversionError>,
) -> MmResult<Option<NonCacheablePages>> {
    match result {
        Ok(owner) => Ok(Some(owner)),
        Err(ConversionError::NotWholeLeaf) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The one contiguous segment of `pages`, or the state error that names the request.
fn contiguous(pages: &OwnedPages) -> MmResult<PageSegment> {
    pages
        .contiguous_segment()
        .ok_or(MmError::BadState("a contiguous request is not one block"))
}

/// Converts one owner and publishes `segment` as the run it carries.
///
/// The switch covers everything the allocator handed out, so the caller's proof for
/// [`NonCacheableAllocation::allocate`] has to cover that whole run and not only
/// `segment`.
fn dedicated(
    pages: OwnedPages,
    segment: PageSegment,
    usage: ax_alloc::UsageKind,
) -> MmResult<NonCacheableAllocation> {
    // SAFETY: this call is the only owner of the pages and has published nothing from
    // them. The proof that no other agent can reach their frames is the caller's,
    // stated once in `allocate`, and it covers the whole converted run.
    let owner = unsafe { NonCacheablePages::convert(pages) }?;
    account_logical_run(usage, segment.page_count);
    Ok(NonCacheableAllocation {
        segment,
        backing: Backing::Dedicated { owner, usage },
    })
}

/// Allocates a run of at least one leaf with an owner of its own.
///
/// The switch replaces whole leaves, so the owner is a power-of-two page count that
/// is a whole number of leaves, placed on a grid that carries both the leaf size and
/// the request's alignment. The run the caller asked for is then a sub-run of that
/// owner, and the offset search is what keeps the request's alignment remainder,
/// virtual grid and periodic boundary: the owner's own start is only leaf aligned,
/// never a device address.
fn allocate_large(
    request: PageRequest,
    capability: NonCacheableMemoryCapability,
    leaf_pages: usize,
) -> MmResult<NonCacheableAllocation> {
    let mut owner_pages = next_owner_pages(request.count.get(), leaf_pages)?;
    for _ in 0..OWNER_ATTEMPTS {
        let owner = whole_request(&request, owner_pages, capability);
        let alignment = owner.physical_alignment;
        let usage = request.usage;
        let pages = global_allocator()
            .allocate_pages(owner.with_usage(ax_alloc::UsageKind::NonCacheable))
            .map_err(map_alloc_error)?;
        let segment = contiguous(&pages)?;
        let owner_size = pages
            .allocated_pages()
            .checked_mul(PAGE_SIZE_4K)
            .ok_or(MmError::InvalidInput("owner size overflows"))?;
        if !capability.allows(segment.physical_start, owner_size) {
            return Err(MmError::NoMemory);
        }
        if !segment.physical_start.as_usize().is_multiple_of(alignment) {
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
                // The offset search decided with the same predicates, so this pass only
                // keeps the last word: a run that does not carry the request is never
                // converted, and its pages go back to the allocator on this path.
                verify_run(&request, run)?;
                return dedicated(pages, run, usage);
            }
            // The legal start lies past this owner, so a bigger one is needed; the
            // pages go back before it is retried.
            SubRun::Larger(needed) => {
                drop(pages);
                owner_pages = next_owner_pages(needed, leaf_pages)?;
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

/// The request that obtains one whole leaf or one whole owner block.
///
/// Buddy sections start at different physical offsets. Even when an owner
/// spans several leaves, only the leaf and device grids constrain its start.
/// The owner size already guarantees that the last leaf is complete.
fn whole_request(
    request: &PageRequest,
    count: NonZeroUsize,
    capability: NonCacheableMemoryCapability,
) -> PageRequest {
    let base = PageRequest::contiguous(count, ax_alloc::UsageKind::NonCacheable)
        .with_physical_alignment(capability.max_leaf.get().max(request.physical_alignment))
        // The owner only needs the base-page virtual grid; the logical sub-run is
        // checked against the request after placement.
        .with_virtual_alignment(PAGE_SIZE_4K)
        .with_reclaim(request.reclaim);
    match request.placement {
        Placement::Anywhere => base,
        Placement::Within(range) => base.within(range),
    }
}

/// Smallest power-of-two page count that covers `pages` and at least one leaf.
fn next_owner_pages(pages: usize, leaf_pages: usize) -> MmResult<NonZeroUsize> {
    let rounded = pages
        .checked_next_power_of_two()
        .and_then(NonZeroUsize::new)
        .ok_or(MmError::InvalidInput("owner size overflows"))?;
    Ok(rounded.max(NonZeroUsize::new(leaf_pages).ok_or(MmError::Unsupported)?))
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
/// The candidate this owner already starts with is accepted as it comes: a phase the
/// boundary takes needs no jump, and jumping anyway could land past the end of an
/// owner that was able to carry the run from its first page. Only a refused phase is
/// moved forward. Candidate starts differ by `step`, so their phases are one
/// congruence class modulo the period; its smallest member decides whether the class
/// reaches the accepted window at all. A class that does not reach it keeps that
/// phase for every owner on this grid, so no owner size changes the answer.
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
    if boundary.contains_start(start) {
        return Some(first_offset);
    }
    if step >= period {
        // Every candidate keeps the same phase, and this one was just refused.
        return None;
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

/// Re-checks the run this module is about to publish against its request.
///
/// The allocator and the offset search decide with the same predicates, so this pass
/// only keeps the last word, and it is what an integration has to be able to compare a
/// published segment against: the reported size is the requested one, both grids keep
/// their remainder, the half-open window still holds the whole run, and the transfer
/// still starts inside its period.
fn verify_run(request: &PageRequest, run: PageSegment) -> MmResult<()> {
    if run.page_count != request.count {
        return Err(MmError::BadState(
            "a published run is not the requested size",
        ));
    }
    let start = run.physical_start.as_usize();
    let bytes = run
        .page_count
        .get()
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::InvalidInput("published run overflows"))?;
    let end = start
        .checked_add(bytes)
        .ok_or(MmError::InvalidInput("published run overflows"))?;
    if !start.is_multiple_of(PAGE_SIZE_4K)
        || !run.virtual_start.as_usize().is_multiple_of(PAGE_SIZE_4K)
        || start % request.physical_alignment != request.physical_alignment_offset
        || !run
            .virtual_start
            .as_usize()
            .is_multiple_of(request.virtual_alignment)
    {
        return Err(MmError::BadState(
            "a published run does not carry its grids",
        ));
    }
    if let Placement::Within(range) = request.placement
        && (start < range.start.as_usize() || end > range.end.as_usize())
    {
        return Err(MmError::BadState("a published run is outside its window"));
    }
    if let Some(boundary) = request.physical_boundary.as_ref()
        && !boundary.contains_start(start)
    {
        return Err(MmError::BadState(
            "a published run starts outside its transfer",
        ));
    }
    Ok(())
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
fn restore_pending(pending: &mut Option<NonCacheableExtent>) -> MmResult {
    match pending.take() {
        Some(extent) => restore_unpublished(extent),
        None => Ok(()),
    }
}

/// Restores one extent this call converted but could not place in the pool.
///
/// Nothing was ever leased from it: it either never entered the pool or left it again
/// under the lock before any other CPU could lease from it.
fn restore_unpublished(mut extent: NonCacheableExtent) -> MmResult {
    let pages = extent.take_idle_pages().ok_or(MmError::BadState(
        "an unpublished non-cacheable extent is not idle",
    ))?;
    restore_pages(pages)
}

/// Restores an owner this module converted but never published.
fn restore_pages(pages: NonCacheablePages) -> MmResult {
    // SAFETY: the owner was converted inside this call, never published and never
    // leased, so nothing but this call reaches the run. `release` logs its own
    // quarantine if the switch back cannot be confirmed.
    match unsafe { pages.release() } {
        // A failed restore isolates the backing. Do not let the DMA candidate
        // search interpret it as mere allocator pressure and try another window.
        Err(MmError::NoMemory) => Err(MmError::BadState("non-cacheable backing was not restored")),
        result => result,
    }
}

/// Returns a leased run to the extent that issued it.
///
/// # Safety
///
/// The caller proves that no CPU and no device reaches the run any more, exactly as
/// [`NonCacheableExtent::release_claim`] requires.
unsafe fn return_claim(claim: ExtentClaim) -> MmResult {
    let usage = claim.usage;
    let pages = claim.page_count;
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
        // This is the linearization point of the release: the record leaves the pool
        // and its owner is taken in one critical section, so no new lease can be taken
        // from a run whose attributes are about to change. A run that is still leased
        // keeps both its record and its pages.
        if let Some(pages) = pool[index].take_idle_pages() {
            retired = Some(pool.swap_remove(index));
            idle = Some(pages);
        }
    }
    // The retired entry and the owner are handled after the lock: dropping an entry
    // frees its table and the write-back restore must not run under the pool lock. A
    // restore that cannot be confirmed keeps its resources, because `release` leaves
    // the record and the pages quarantined instead of handing them back.
    drop(retired);
    release_logical_run(usage, pages);
    match idle {
        // SAFETY: the extent no longer publishes the run, and the caller's proof
        // still holds.
        Some(pages) => unsafe { pages.release() },
        None => Ok(()),
    }
}

// The request's byte length was checked before allocation. Count only the leased
// pages here; the backend separately accounts the whole physical NC owner.
fn account_logical_run(usage: ax_alloc::UsageKind, pages: NonZeroUsize) {
    global_allocator().account_logical(usage, pages.get() * PAGE_SIZE_4K);
}

fn release_logical_run(usage: ax_alloc::UsageKind, pages: NonZeroUsize) {
    global_allocator().release_logical(usage, pages.get() * PAGE_SIZE_4K);
}

#[cfg(test)]
mod tests {
    use ax_alloc::{PhysicalBoundary, UsageKind};
    use ax_memory_addr::PhysAddrRange;

    use super::*;

    /// Virtual base of the synthetic owners, aligned to every grid used here.
    const VIRT: usize = 0xFFFF_0000_4000_0000;
    /// Physical base of the synthetic owners, leaf and 2 MiB aligned.
    const PHYS: usize = 0x4000_0000;

    fn test_leaf_pages() -> usize {
        512
    }

    fn test_capability() -> NonCacheableMemoryCapability {
        NonCacheableMemoryCapability {
            base_page: NonZeroUsize::new(PAGE_SIZE_4K).unwrap(),
            max_leaf: NonZeroUsize::new(test_leaf_pages() * PAGE_SIZE_4K).unwrap(),
            allowed_range: |_, _| true,
        }
    }

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("a test value covers at least one page")
    }

    fn request(
        pages: usize,
        alignment: usize,
        offset: usize,
        virtual_alignment: usize,
    ) -> PageRequest {
        PageRequest::contiguous(nz(pages), UsageKind::Dma)
            .with_physical_alignment_offset(alignment, offset)
            .with_virtual_alignment(virtual_alignment)
            .with_reclaim(ax_alloc::ReclaimPolicy::OnFailure)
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
    fn sub_leaf_exact_conversion_allows_candidate_fallback() {
        use ConversionError::{NotWholeLeaf, Quarantined, Restored};

        assert!(matches!(
            exact_conversion_candidate(Err(NotWholeLeaf)),
            Ok(None)
        ));
        assert_eq!(
            exact_conversion_candidate(Err(Quarantined)).unwrap_err(),
            MmError::BadState("direct-map attribute switch for DMA pages is unconfirmed")
        );
        for error in [MmError::Unsupported, MmError::BadState("invalid root")] {
            assert_eq!(
                exact_conversion_candidate(Err(Restored(error))).unwrap_err(),
                error
            );
        }

        // Mimic SharedBuffer::allocate_for_device iterating two direct windows:
        // a sub-leaf window returning NotWholeLeaf (-> NoMemory) lets the search
        // advance to the second window instead of aborting with BadState.
        let first = PageRequest::contiguous(nz(1), UsageKind::Dma).within(PhysAddrRange::new(
            PhysAddr::from_usize(0x10_0000),
            PhysAddr::from_usize(0x18_0000),
        ));
        let second = PageRequest::contiguous(nz(1), UsageKind::Dma).within(PhysAddrRange::new(
            PhysAddr::from_usize(0x20_0000),
            PhysAddr::from_usize(0x40_0000),
        ));
        let windows = [first, second];
        let mut tried = Vec::new();
        let chosen = ax_alloc::allocate_from_candidates(
            || windows.iter().copied(),
            |request| {
                tried.push(request);
                let outcome = if request.placement == first.placement {
                    match exact_conversion_candidate(Err(NotWholeLeaf)) {
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => Err(MmError::NoMemory),
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(())
                };
                match outcome {
                    Ok(()) => Some(Ok(request)),
                    Err(MmError::NoMemory) => None,
                    Err(error) => Some(Err(error)),
                }
            },
        );
        assert_eq!(chosen.unwrap().unwrap().placement, second.placement);
        assert_eq!(tried.len(), 2);
        assert_eq!(tried[0].placement, first.placement);
        assert_eq!(tried[1].placement, second.placement);
    }

    #[test]
    fn only_released_leaf_resource_failures_allow_an_exact_retry() {
        use ConversionError::{Quarantined, Restored};

        assert!(matches!(
            leaf_conversion_candidate(Err(Restored(MmError::NoMemory))),
            Ok(None)
        ));
        assert_eq!(
            leaf_conversion_candidate(Err(Quarantined)).unwrap_err(),
            MmError::BadState("direct-map attribute switch for DMA pages is unconfirmed"),
            "quarantine must not allow the DMA candidate search to retry"
        );
        for error in [MmError::Unsupported, MmError::BadState("invalid root")] {
            assert_eq!(
                leaf_conversion_candidate(Err(Restored(error))).unwrap_err(),
                error
            );
        }
    }

    #[test]
    fn logical_runs_charge_only_requested_bytes_without_changing_physical_usage() {
        let allocator = global_allocator();
        let initial_physical = allocator.usages();
        let initial_logical = allocator.logical_usages();
        let dma = UsageKind::Dma;
        let virt = UsageKind::VirtMem;

        account_logical_run(dma, nz(3));
        account_logical_run(virt, nz(1));
        assert_eq!(
            allocator.logical_usages().get(dma),
            initial_logical.get(dma) + 3 * PAGE_SIZE_4K
        );
        assert_eq!(
            allocator.logical_usages().get(virt),
            initial_logical.get(virt) + PAGE_SIZE_4K
        );
        for usage in [dma, virt, UsageKind::NonCacheable] {
            assert_eq!(allocator.usages().get(usage), initial_physical.get(usage));
        }
        release_logical_run(dma, nz(3));
        assert_eq!(
            allocator.logical_usages().get(virt),
            initial_logical.get(virt) + PAGE_SIZE_4K
        );
        release_logical_run(virt, nz(1));

        for usage in [dma, virt, UsageKind::NonCacheable] {
            assert_eq!(
                allocator.logical_usages().get(usage),
                initial_logical.get(usage)
            );
            assert_eq!(allocator.usages().get(usage), initial_physical.get(usage));
        }
    }

    #[test]
    fn allocation_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<NonCacheableAllocation>();
    }

    #[test]
    fn a_leaf_aligned_owner_carries_the_run_at_its_start() {
        // A buddy section may start one leaf past a block-size boundary.
        // The entire block is still made up of whole direct-map leaves.
        for pages in [2, test_leaf_pages() + 1] {
            let request = request(pages, PAGE_SIZE_4K, 0, PAGE_SIZE_4K);
            let count = next_owner_pages(pages, test_leaf_pages()).unwrap();
            let owner = whole_request(&request, count, test_capability());
            let start = PHYS + (test_leaf_pages() * PAGE_SIZE_4K);
            assert!(start.is_multiple_of(owner.physical_alignment));
            assert_eq!(place(count.get(), start, VIRT, &request), SubRun::Fits(0));
        }
    }

    #[test]
    fn the_physical_remainder_chooses_the_offset() {
        // The owner start carries a 64 KiB grid, so the requested remainder is what
        // the offset has to add.
        let request = request(2, 0x1_0000, 0x3000, PAGE_SIZE_4K);
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &request),
            SubRun::Fits(0x3000)
        );
    }

    #[test]
    fn the_virtual_grid_chooses_the_offset() {
        // One page into a 64 KiB virtual grid, the next valid start is 60 KiB
        // later. The physical base-page grid stays satisfied on its own.
        let request = request(1, PAGE_SIZE_4K, 0, 0x1_0000);
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT + 0x1000, &request),
            SubRun::Fits(0xF000)
        );
    }

    #[test]
    fn grids_that_cannot_meet_inside_one_leaf_are_refused() {
        // Four KiB past a 2 MiB grid and a 1 MiB virtual grid share no start.
        let request = request(1, 0x20_0000, PAGE_SIZE_4K, 0x10_0000);
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &request),
            SubRun::Impossible
        );
    }

    #[test]
    fn the_periodic_boundary_moves_the_start_inside_the_owner() {
        // Every owner below starts at one leaf-aligned address and carries the phase
        // through the translation instead, which is the only way a real owner is
        // placed; each boundary is one a real request could carry, which is the
        // precondition `validate_request` applies to it.
        //
        // A transfer of 0x1800 bytes that starts one page into an 8 KiB period would
        // cross the period end, so the run starts at the next boundary instead.
        let crossing =
            request(2, PAGE_SIZE_4K, 0, PAGE_SIZE_4K).with_physical_boundary(PhysicalBoundary {
                period: nz(0x2000),
                offset: PAGE_SIZE_4K,
                length: nz(0x1800),
            });
        assert!(
            crossing
                .physical_boundary
                .is_some_and(|boundary| boundary.is_valid_for(0x2000))
        );
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &crossing),
            SubRun::Fits(PAGE_SIZE_4K)
        );

        // A phase the boundary already accepts keeps its place: this leaf carries its
        // whole run from its first page, while the jump to the smallest phase of the
        // class would land past the leaf's end.
        let accepted = request(test_leaf_pages(), PAGE_SIZE_4K, 0, PAGE_SIZE_4K)
            .with_physical_boundary(PhysicalBoundary {
                period: nz(0x4000),
                offset: 0x3000,
                length: nz(PAGE_SIZE_4K),
            });
        assert!(
            accepted
                .physical_boundary
                .is_some_and(|boundary| boundary.is_valid_for(0x20_0000))
        );
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &accepted),
            SubRun::Fits(0)
        );

        // A refused phase still moves forward inside the same owner. Three pages carry
        // the 0x3000-byte transfer this boundary describes.
        let refused =
            request(3, PAGE_SIZE_4K, 0, PAGE_SIZE_4K).with_physical_boundary(PhysicalBoundary {
                period: nz(0x4000),
                offset: 0x2000,
                length: nz(0x3000),
            });
        assert!(
            refused
                .physical_boundary
                .is_some_and(|boundary| boundary.is_valid_for(0x3000))
        );
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &refused),
            SubRun::Fits(0x2000)
        );
    }

    #[test]
    fn a_start_past_the_owner_asks_for_a_bigger_one() {
        // The remainder sits one page below a 2 MiB grid, so two pages only fit an
        // owner of two leaves.
        let request = request(2, 0x20_0000, 0x1F_F000, PAGE_SIZE_4K);
        assert_eq!(
            place(test_leaf_pages(), PHYS, VIRT, &request),
            SubRun::Larger(test_leaf_pages() + 1)
        );
        assert_eq!(
            place(2 * test_leaf_pages(), PHYS, VIRT, &request),
            SubRun::Fits(0x1F_F000)
        );
    }

    fn run_segment(physical_start: usize, pages: usize, virtual_start: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: nz(pages),
        }
    }

    #[test]
    fn a_published_run_has_to_carry_its_request() {
        // A two-page request in a window that holds exactly two pages.
        let windowed = request(2, PAGE_SIZE_4K, 0, PAGE_SIZE_4K).within(PhysAddrRange::new(
            PhysAddr::from_usize(PHYS),
            PhysAddr::from_usize(PHYS + 0x2000),
        ));
        assert!(verify_run(&windowed, run_segment(PHYS, 2, VIRT)).is_ok());
        // The second page starts inside the window but its transfer ends outside it.
        assert!(verify_run(&windowed, run_segment(PHYS + 0x1000, 2, VIRT + 0x1000)).is_err());
        // The reported size is the requested one, never the leaf padding.
        assert!(verify_run(&windowed, run_segment(PHYS, 3, VIRT)).is_err());

        // The virtual grid is judged on its own.
        let grid = request(1, PAGE_SIZE_4K, 0, 0x2000);
        assert!(verify_run(&grid, run_segment(PHYS, 1, VIRT)).is_ok());
        assert!(verify_run(&grid, run_segment(PHYS, 1, VIRT + 0x1000)).is_err());
    }
}
