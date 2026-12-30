//! Exclusive non-cacheable ownership of kernel direct-map pages.
//!
//! A DMA buffer stays coherent here without a second kernel alias: while one
//! [`NonCacheablePages`] owns its pages, the direct-map leaves that already map
//! them carry Normal non-cacheable attributes instead of Normal write-back.
//! Dirty write-back lines are cleaned before that attribute change, and the
//! page-table transaction invalidates the whole run in the metadata's domain, so
//! neither a stale translation nor a late eviction can cross it.
//!
//! Ownership covers the other half: the pages may neither return to the allocator
//! nor be restored without proof that every access stopped, and only
//! [`NonCacheablePages::release`] carries that proof. The kernel address space
//! records each range with its canonical direct-map address, and the ordinary
//! mapping paths refuse to alias or re-protect a recorded range — those paths
//! only, so any other mapping of the same frames stays the caller's obligation.

use alloc::vec::Vec;
use core::{
    fmt,
    mem::ManuallyDrop,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_alloc::{OwnedPages, PageSegment};
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use ax_memory_addr::VirtAddr;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use ax_plat::mem::DCacheOp;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use ax_plat::mem::dcache_range;
use ax_plat::mem::{MemRegionFlags, memory_regions, phys_to_virt};

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use crate::paging::PagingResult;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use crate::paging::TableMeta;
use crate::{
    AddrSpace, MmError, MmResult,
    aspace::{DIRECT_MAP_WRITE_BACK_FLAGS, DirectMapRecord, DirectMapState, RecordInsertion},
    kernel_aspace, kernel_aspace_initialized,
    paging::{
        ArchPagingMeta, LeafReplacementError, LeafReplacementScratch, MappingFlags, PageTable,
        PagingError,
    },
};

#[cfg(target_arch = "aarch64")]
mod loan;
#[cfg(target_arch = "aarch64")]
pub use loan::LoanablePages;

/// Registrations attempted before a contended record table is reported busy.
const DIRECT_MAP_RESERVE_ATTEMPTS: usize = 4;

/// Direction of one direct-map attribute switch.
#[derive(Clone, Copy, Eq, PartialEq)]
enum SwitchDirection {
    /// Leave the canonical write-back mapping.
    FromWriteBack,
    /// Restore write-back after external access stopped.
    ToWriteBack,
}

/// Outcome of one whole-run attribute switch.
enum SwitchOutcome {
    /// Every leaf of the run carries the requested attributes.
    Applied,
    /// The page table refused before changing any descriptor.
    NotStarted(MmError),
    /// At least one descriptor may carry the new attributes and the page table
    /// could not prove the run uniform again.
    Unconfirmed(MmError),
}

/// Failed conversion after the page owner resolved its resource disposition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConversionError {
    /// No descriptor changed; the write-back pages were returned to the allocator.
    Restored(MmError),
    /// No descriptor changed because the untouched run did not cover whole live leaves.
    NotWholeLeaf,
    /// The switch was unconfirmed; the record and the pages remain quarantined.
    Quarantined,
}

impl From<ConversionError> for MmError {
    fn from(error: ConversionError) -> Self {
        match error {
            ConversionError::Restored(error) => error,
            ConversionError::NotWholeLeaf => {
                Self::BadState("direct-map run is not covered by whole live leaves")
            }
            // In particular, never let a quarantined conversion appear as a
            // retryable NoMemory to the DMA candidate search. The cause was logged.
            ConversionError::Quarantined => {
                Self::BadState("direct-map attribute switch for DMA pages is unconfirmed")
            }
        }
    }
}

/// What the record of a run becomes after one switch attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecordDisposition {
    /// The leaves carry the requested attributes.
    Keep,
    /// The leaves carry their original attributes.
    Forget,
    /// The range must never be handed out again.
    Quarantine,
}

/// Decides the record state for one attempt, including a restore that failed
/// before it touched a descriptor.
///
/// A conversion forgets a run that never started, because nothing changed and no
/// mapping reaches those frames any more; a conversion that only partly applied
/// is quarantined. A restore is quarantined for every failure, because the leaves
/// are then still non-cacheable or in an unknown state.
fn record_disposition(direction: SwitchDirection, outcome: &SwitchOutcome) -> RecordDisposition {
    match (direction, outcome) {
        (SwitchDirection::FromWriteBack, SwitchOutcome::Applied) => RecordDisposition::Keep,
        (SwitchDirection::FromWriteBack, SwitchOutcome::NotStarted(_)) => RecordDisposition::Forget,
        (SwitchDirection::FromWriteBack, SwitchOutcome::Unconfirmed(_)) => {
            RecordDisposition::Quarantine
        }
        (SwitchDirection::ToWriteBack, SwitchOutcome::Applied) => RecordDisposition::Forget,
        (SwitchDirection::ToWriteBack, SwitchOutcome::NotStarted(_))
        | (SwitchDirection::ToWriteBack, SwitchOutcome::Unconfirmed(_)) => {
            RecordDisposition::Quarantine
        }
    }
}

/// Applies one attempt's disposition to the record the run holds.
fn apply_record_disposition(
    aspace: &mut AddrSpace,
    index: usize,
    direction: SwitchDirection,
    outcome: &SwitchOutcome,
    external: DirectMapState,
) {
    match record_disposition(direction, outcome) {
        RecordDisposition::Keep => {
            aspace.mark_direct_map(index, external);
        }
        RecordDisposition::Forget => aspace.forget_direct_map(index),
        RecordDisposition::Quarantine => {
            aspace.mark_direct_map(index, DirectMapState::Quarantined);
        }
    }
}

/// Leaf scratch that may move into an owner guarded by a kernel lock.
///
/// [`LeafReplacementScratch`] is not `Send` only because its slots hold `NonNull`
/// writer handles. The transaction clears those on entry and on every return
/// path, and a running transaction borrows the buffer mutably, so a buffer that
/// is not inside a call carries no handle.
struct MovableScratch(LeafReplacementScratch<ArchPagingMeta>);

// SAFETY: no live writer handle can be in the buffer while its owner moves,
// because a call holds the only mutable borrow and clears the slots.
unsafe impl Send for MovableScratch {}

/// Counters for observable non-cacheable conversion outcomes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NonCacheableStats {
    /// Number of conversion attempts, including preflight.
    pub conversion_attempts: usize,
    /// Number of conversions that were not applied or became unconfirmed.
    pub conversion_failures: usize,
    /// Bytes retained by successfully converted owners.
    pub retained_bytes: usize,
    /// Requests that could not obtain one contiguous non-cacheable run.
    pub contiguous_failures: usize,
}

static CONVERSION_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static CONVERSION_FAILURES: AtomicUsize = AtomicUsize::new(0);
static RETAINED_BYTES: AtomicUsize = AtomicUsize::new(0);
static CONTIGUOUS_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// Returns conversion counters without combining physical and logical usage.
pub fn non_cacheable_stats() -> NonCacheableStats {
    NonCacheableStats {
        conversion_attempts: CONVERSION_ATTEMPTS.load(Ordering::Relaxed),
        conversion_failures: CONVERSION_FAILURES.load(Ordering::Relaxed),
        retained_bytes: RETAINED_BYTES.load(Ordering::Relaxed),
        contiguous_failures: CONTIGUOUS_FAILURES.load(Ordering::Relaxed),
    }
}

/// Records a failed contiguous candidate without taking the NC pool lock.
pub(crate) fn record_contiguous_failure() {
    CONTIGUOUS_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// Sole owner of one page run whose direct-map leaves are non-cacheable.
///
/// The value exposes the physical and virtual range of the run, but never a slice
/// or a reference over it: while it lives the pages belong to whoever the caller
/// handed them to and to non-cacheable CPU accesses, so an ordinary `&[u8]` would
/// claim an exclusivity the owner does not have.
#[must_use = "dropping the owner quarantines the pages instead of restoring them"]
pub struct NonCacheablePages {
    segment: PageSegment,
    size: usize,
    /// Metadata reserved before the lock and retained so that
    /// [`Self::release`] restores the run without allocating.
    scratch: MovableScratch,
    /// Released only by [`Self::release`]; `Drop` cannot prove that every access
    /// stopped and must not hand the pages back.
    pages: ManuallyDrop<OwnedPages>,
}

impl NonCacheablePages {
    /// Switches one exclusively owned page run to Normal non-cacheable direct-map
    /// leaves.
    ///
    /// The owner is always accounted under the neutral `NonCacheable` category;
    /// logical request usage is tracked separately by the NC pool.
    ///
    /// # Safety
    ///
    /// The invariant is runtime exclusivity of the whole converted run: every
    /// direct-map leaf this call covers has no valid reference, alias, guest or
    /// DMA-reachable grant left except the canonical write-back direct-map mapping,
    /// which the switch replaces. A run handed in here may have been mapped and
    /// dropped earlier; what has to hold is that nothing valid reaches its frames
    /// now, not that they were never mapped.
    ///
    /// Three parties prove three things.
    ///
    /// This caller proves, for the *whole* converted run and not only for the pages
    /// it asked for, that no CPU and no device actually accesses the run while the
    /// call runs, and that no agent holds another *usable* view of these frames: no
    /// other kernel mapping such as an `iomap_*` result, no user or guest mapping,
    /// no mapping in another address space, no stage-2 alias, no DMA-reachable
    /// grant, and no page-table root that could still be loaded with a differently
    /// attributed mapping of the same frames.
    ///
    /// The owner side proves only what the kernel address space records: the pages
    /// are free RAM, and the run is covered by whole live write-back leaves of the
    /// direct map's own linear area with no other linear kernel area or recorded
    /// range over the same addresses or frames.
    ///
    /// The transaction performs the break-before-make invalidation for the whole
    /// run in the metadata's domain, which is what covers stale canonical
    /// direct-map translations already in the inner-shareable domain: the caller
    /// need not enumerate them, nor exclude a quiescent cached entry of that same
    /// mapping. Everything outside that domain, and every grant no kernel structure
    /// records, stays the caller's obligation: nothing here pretends to have
    /// checked hardware state it cannot observe.
    ///
    /// While the returned owner lives, no second mapping of the run may be
    /// created, and every software path that touches the frames must know they
    /// are non-cacheable. Handing the pages to a device, and accessing them from a
    /// core that expects non-cacheable memory, is the intended use and is allowed
    /// once this call returned.
    pub unsafe fn convert(pages: OwnedPages) -> MmResult<Self> {
        // SAFETY: the caller proves exclusivity for the same whole run.
        unsafe { Self::convert_with_status(pages) }.map_err(MmError::from)
    }

    /// Converts a run and reports whether a failure returned or quarantined its pages.
    ///
    /// # Safety
    /// The caller must provide the whole-run exclusivity required by [`Self::convert`].
    pub(crate) unsafe fn convert_with_status(pages: OwnedPages) -> Result<Self, ConversionError> {
        CONVERSION_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        let (segment, size, mut scratch) = prepare_conversion(&pages).map_err(|error| {
            CONVERSION_FAILURES.fetch_add(1, Ordering::Relaxed);
            ConversionError::Restored(error)
        })?;

        let (outcome, not_whole_leaf) = switch_direct_map_run_checked(
            segment,
            size,
            &mut scratch.0,
            SwitchDirection::FromWriteBack,
        );
        match outcome {
            SwitchOutcome::Applied => {
                RETAINED_BYTES.fetch_add(size, Ordering::Relaxed);
                Ok(Self {
                    segment,
                    size,
                    scratch,
                    pages: ManuallyDrop::new(pages),
                })
            }
            SwitchOutcome::NotStarted(error) => {
                // Nothing changed and no record remains: the pages are ordinary
                // memory again and return through the owner this call holds.
                drop(pages);
                CONVERSION_FAILURES.fetch_add(1, Ordering::Relaxed);
                if not_whole_leaf {
                    Err(ConversionError::NotWholeLeaf)
                } else {
                    Err(ConversionError::Restored(error))
                }
            }
            SwitchOutcome::Unconfirmed(error) => {
                // The run may be partly non-cacheable and nothing proves which
                // attributes its pages carry, so neither the allocator nor a
                // future write-back mapping may see them again.
                core::mem::forget(pages);
                log_quarantine(segment, size, error);
                CONVERSION_FAILURES.fetch_add(1, Ordering::Relaxed);
                Err(ConversionError::Quarantined)
            }
        }
    }

    /// Returns the physical and virtual range of the run.
    ///
    /// Addresses and a page count only: the pages belong to a device while this
    /// owner lives, so no slice or reference over them can be formed.
    pub const fn segment(&self) -> PageSegment {
        self.segment
    }

    /// Restores Normal write-back attributes and releases the pages.
    ///
    /// # Safety
    ///
    /// This caller proves that the run has no access left to protect: no CPU
    /// executes an access to it, no device transaction is in flight, the device is
    /// quiesced, and no other usable mapping of these frames exists. As in
    /// [`Self::convert`], stale canonical direct-map translations already in the
    /// inner-shareable domain are covered by the transaction's own invalidation
    /// rather than by this contract.
    ///
    /// A refused or unconfirmed restore leaves the pages non-cacheable or in an
    /// unknown attribute state. The range is then quarantined: its record stays,
    /// the pages stay allocated, and neither is ever handed out again.
    pub unsafe fn release(self) -> MmResult {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` never runs `Drop`, and each field is taken exactly once
        // here: the page owner below and the scratch metadata next.
        let pages = unsafe { ManuallyDrop::take(&mut this.pages) };
        let segment = this.segment;
        let size = this.size;
        // SAFETY: as above. `this.scratch` is not used afterwards and
        // `ManuallyDrop` suppresses its drop, so the buffer is freed once.
        let mut scratch = unsafe { core::ptr::read(&this.scratch) };

        match switch_direct_map_run(segment, size, &mut scratch.0, SwitchDirection::ToWriteBack) {
            SwitchOutcome::Applied => {
                // The leaves are write-back again and the record is gone, so
                // releasing the pages cannot hand a non-cacheable range on.
                RETAINED_BYTES.fetch_sub(size, Ordering::Relaxed);
                drop(scratch);
                drop(pages);
                Ok(())
            }
            SwitchOutcome::NotStarted(error) | SwitchOutcome::Unconfirmed(error) => {
                // The record is quarantined by the switch, so the range can never
                // be reused even though the pages are leaked here.
                core::mem::forget(pages);
                drop(scratch);
                log_quarantine(segment, size, error);
                Err(error)
            }
        }
    }
}

impl fmt::Debug for NonCacheablePages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NonCacheablePages")
            .field("physical_start", &self.segment.physical_start)
            .field("virtual_start", &self.segment.virtual_start)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Drop for NonCacheablePages {
    fn drop(&mut self) {
        // `Drop` cannot prove that no core, device or second mapping still
        // touches the run, so nothing is restored or released. The pages stay
        // allocated and the address-space record stays, which keeps the range
        // guarded and leaves no later caller a usable handle.
        log_quarantine(
            self.segment,
            self.size,
            MmError::BadState("non-cacheable DMA pages were dropped without release"),
        );
    }
}

/// Validates the backing and reserves all conversion scratch before touching the page table.
fn prepare_conversion(pages: &OwnedPages) -> MmResult<(PageSegment, usize, MovableScratch)> {
    // `contiguous_segment` refuses a layout spread over several blocks and
    // cuts the run at the requested pages, so the rounded tail of the last
    // block is not part of this request.
    let Some(requested_segment) = pages.contiguous_segment() else {
        return Err(MmError::InvalidInput(
            "page request is not one contiguous block",
        ));
    };
    // The conversion owner covers the allocator's real reservation, including
    // buddy rounding and leaf padding. The public NC allocation may expose a
    // smaller logical run, but the attribute transaction must cover all pages
    // physically retained by this owner.
    let owner_pages = pages.allocated_pages();
    let Some(owner_count) = NonZeroUsize::new(owner_pages) else {
        return Err(MmError::InvalidInput("empty non-cacheable owner"));
    };
    let segment = PageSegment {
        physical_start: requested_segment.physical_start,
        virtual_start: requested_segment.virtual_start,
        page_count: owner_count,
    };
    let size = run_size(segment)?;
    platform_ready()?;
    verify_free_ram_run(segment.physical_start, size)?;
    if !segment.physical_start.is_aligned_4k()
        || !segment.virtual_start.is_aligned_4k()
        || segment.virtual_start != phys_to_virt(segment.physical_start)
    {
        return Err(MmError::BadState(
            "DMA pages are not mapped at their direct-map address",
        ));
    }

    // Reserved outside the kernel address-space lock, so a reclaiming
    // allocator cannot re-enter the lock this reservation is used under.
    // Whole live leaves bound the count: the smallest leaf is a base page.
    let mut scratch = MovableScratch(LeafReplacementScratch::<ArchPagingMeta>::new());
    scratch
        .0
        .try_reserve(segment.page_count.get())
        .map_err(|_| MmError::NoMemory)?;
    Ok((segment, size, scratch))
}

/// Checks the hardware root and the whole-leaf run before anything is touched.
fn preflight_direct_map_run(
    aspace: &AddrSpace,
    segment: PageSegment,
    size: usize,
    expected_flags: MappingFlags,
) -> Result<usize, crate::aspace::DirectMapRunError> {
    #[cfg(target_arch = "riscv64")]
    let matches = aspace.shares_active_kernel_tables(segment.virtual_start, size);
    #[cfg(not(target_arch = "riscv64"))]
    let matches = aspace.page_table_root() == crate::KernelMmu::read_kernel_page_table();
    if !matches {
        return Err(crate::aspace::DirectMapRunError::Other(MmError::BadState(
            "the loaded page-table root is not the kernel address space",
        )));
    }
    aspace.verify_direct_map_run_checked(
        segment.virtual_start,
        segment.physical_start,
        size,
        expected_flags,
    )
}

/// Switches one run of direct-map leaves and moves its record with it.
fn switch_direct_map_run(
    segment: PageSegment,
    size: usize,
    scratch: &mut LeafReplacementScratch<ArchPagingMeta>,
    direction: SwitchDirection,
) -> SwitchOutcome {
    switch_direct_map_run_checked(segment, size, scratch, direction).0
}

fn switch_direct_map_run_checked(
    segment: PageSegment,
    size: usize,
    scratch: &mut LeafReplacementScratch<ArchPagingMeta>,
    direction: SwitchDirection,
) -> (SwitchOutcome, bool) {
    transition_direct_map_checked(
        segment,
        size,
        direction,
        DirectMapState::NonCacheable,
        |pt| replace_run(pt, segment, size, scratch, direction),
    )
}

/// Serialize the descriptor change and its range registration together. A
/// returning owner must claim the same kind of record it published.
#[cfg(target_arch = "aarch64")]
fn transition_direct_map(
    segment: PageSegment,
    size: usize,
    direction: SwitchDirection,
    external: DirectMapState,
    change: impl FnOnce(&mut PageTable) -> Option<Result<(), LeafReplacementError>>,
) -> SwitchOutcome {
    transition_direct_map_checked(segment, size, direction, external, change).0
}

fn transition_direct_map_checked(
    segment: PageSegment,
    size: usize,
    direction: SwitchDirection,
    external: DirectMapState,
    change: impl FnOnce(&mut PageTable) -> Option<Result<(), LeafReplacementError>>,
) -> (SwitchOutcome, bool) {
    if !kernel_aspace_initialized() {
        return (
            SwitchOutcome::NotStarted(MmError::BadState("kernel address space is not initialized")),
            false,
        );
    }

    // Growing the record table needs an allocation, which must not happen under
    // the address-space lock: room for one more record is reserved outside it and
    // handed in. The block below owns the guard, so both the replaced table and
    // the unused reservation drop after the lock is released.
    let mut spare: Option<Vec<DirectMapRecord>> = None;
    for _ in 0..DIRECT_MAP_RESERVE_ATTEMPTS {
        let (outcome, replaced) = {
            let mut replaced = None;
            let mut aspace = kernel_aspace().lock_irqsave();
            let expected_flags = match direction {
                SwitchDirection::FromWriteBack => DIRECT_MAP_WRITE_BACK_FLAGS,
                SwitchDirection::ToWriteBack => {
                    DIRECT_MAP_WRITE_BACK_FLAGS | MappingFlags::UNCACHED
                }
            };

            // A restore claims its record before it checks anything else, so
            // every failure between here and the descriptor change quarantines
            // exactly this range. A conversion instead registers only after the
            // preflight passed, so it never publishes a range it will not switch.
            let claimed = match direction {
                SwitchDirection::ToWriteBack => {
                    match aspace.claim_direct_map_restore(
                        segment.virtual_start,
                        segment.physical_start,
                        size,
                        external,
                    ) {
                        Some(index) => Some(index),
                        None => {
                            // A published owner's record cannot disappear: only
                            // this module removes one, under this lock, after a
                            // confirmed restore. A missing or non-live record is
                            // therefore an invariant violation; the caller leaks
                            // the owner and no other range is created or changed.
                            return (
                                SwitchOutcome::NotStarted(MmError::BadState(
                                    "the direct-map record of this run is gone",
                                )),
                                false,
                            );
                        }
                    }
                }
                SwitchDirection::FromWriteBack => None,
            };

            let preflight = match (direction, external) {
                #[cfg(target_arch = "aarch64")]
                (SwitchDirection::ToWriteBack, DirectMapState::Withdrawn) => {
                    // The leaf walker revalidates vacant slots in the original
                    // root. There are no live mapping flags to compare here.
                    if aspace.page_table_root() == crate::KernelMmu::read_kernel_page_table() {
                        Ok(())
                    } else {
                        Err(crate::aspace::DirectMapRunError::Other(MmError::BadState(
                            "kernel translation root changed",
                        )))
                    }
                }
                _ => preflight_direct_map_run(&aspace, segment, size, expected_flags).map(|_| ()),
            };
            let index = match (claimed, preflight) {
                (Some(index), Err(preflight_error)) => {
                    let error = preflight_error.into_mm_error();
                    // The restore cannot even start, yet its leaves are still
                    // unavailable for write-back access, so the same disposition table quarantines it.
                    apply_record_disposition(
                        &mut aspace,
                        index,
                        direction,
                        &SwitchOutcome::NotStarted(error),
                        external,
                    );
                    return (SwitchOutcome::NotStarted(error), false);
                }
                (Some(index), Ok(())) => index,
                (None, Err(preflight_error)) => {
                    let not_whole_leaf = matches!(
                        preflight_error,
                        crate::aspace::DirectMapRunError::NotWholeLeaf
                    );
                    return (
                        SwitchOutcome::NotStarted(preflight_error.into_mm_error()),
                        not_whole_leaf,
                    );
                }
                (None, Ok(())) => {
                    let record = DirectMapRecord::new(
                        segment.virtual_start,
                        segment.physical_start,
                        size,
                        DirectMapState::Switching,
                    );
                    match aspace.begin_direct_map_change(record, &mut spare) {
                        RecordInsertion::Registered {
                            index,
                            retired: table,
                        } => {
                            replaced = table;
                            index
                        }
                        // Another range is already recorded here, so this run
                        // may not take the same addresses or frames.
                        RecordInsertion::Rejected(error) => {
                            return (SwitchOutcome::NotStarted(error), false);
                        }
                        RecordInsertion::NeedCapacity { needed } => {
                            drop(aspace);
                            match reserve_record_table(needed) {
                                Ok(table) => {
                                    spare = Some(table);
                                    continue;
                                }
                                Err(error) => return (SwitchOutcome::NotStarted(error), false),
                            }
                        }
                    }
                }
            };

            let switched = change(aspace.page_table_mut());
            let outcome = match switched {
                None => SwitchOutcome::NotStarted(MmError::Unsupported),
                Some(Ok(())) => SwitchOutcome::Applied,
                Some(Err(LeafReplacementError::NotStarted(cause))) => {
                    SwitchOutcome::NotStarted(map_paging_error(cause))
                }
                Some(Err(LeafReplacementError::Unconfirmed(cause))) => {
                    SwitchOutcome::Unconfirmed(map_paging_error(cause))
                }
            };
            // The record follows the descriptors it describes.
            apply_record_disposition(&mut aspace, index, direction, &outcome, external);
            (outcome, replaced)
        };
        drop(replaced);
        return (outcome, false);
    }

    // Every attempt found the record table grown by another CPU and could not
    // register inside the reservation it observed.
    (SwitchOutcome::NotStarted(MmError::NoMemory), false)
}

/// Replaces the run on the live kernel table in the validated TLB domain.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn replace_run(
    page_table: &mut PageTable,
    segment: PageSegment,
    size: usize,
    scratch: &mut LeafReplacementScratch<ArchPagingMeta>,
    direction: SwitchDirection,
) -> Option<Result<(), LeafReplacementError>> {
    let start = segment.virtual_start.as_usize();
    let replacement = |flags: MappingFlags| -> PagingResult<MappingFlags> {
        // `UNCACHED` is the only bit that separates Normal non-cacheable from
        // Normal write-back, so every other attribute is preserved.
        Ok(match direction {
            SwitchDirection::FromWriteBack => flags | MappingFlags::UNCACHED,
            SwitchDirection::ToWriteBack => flags & !MappingFlags::UNCACHED,
        })
    };
    let before_break = || match direction {
        SwitchDirection::FromWriteBack => publish_write_back_contents_for_device(start, size),
        SwitchDirection::ToWriteBack => complete_memory_accesses(),
    };

    // SAFETY: the caller established the whole-leaf run, the exclusivity of the
    // covered hierarchy and the quiescence of every other agent.
    Some(unsafe {
        page_table.replace_whole_leaf_attributes(
            segment.virtual_start,
            segment.physical_start,
            size,
            scratch,
            replacement,
            before_break,
        )
    })
}

/// Other backends do not yet provide a validated attribute transition.
#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
fn replace_run(
    _page_table: &mut PageTable,
    _segment: PageSegment,
    _size: usize,
    _scratch: &mut LeafReplacementScratch<ArchPagingMeta>,
    _direction: SwitchDirection,
) -> Option<Result<(), LeafReplacementError>> {
    None
}

/// Refuses the switch unless this build can perform it safely.
///
/// This observes only this build's runtime facts, including the latch that the
/// boot root mapping allocatable RAM is retired and will not be reloaded. It is
/// not a proof about any other page-table root or alias, which stays part of the
/// caller's obligation.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn platform_ready() -> MmResult {
    #[cfg(target_arch = "riscv64")]
    {
        use crate::paging::{PageTableEntry, StageOneEntry};

        // Local SFENCE.VMA covers all ASIDs, but cannot retire remote
        // translations. Require real MAE encoding and cache maintenance.
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::UNCACHED;
        if ax_percpu::cpu_num() != 1
            || !ax_plat::mem::has_dma_cache_maintenance()
            || StageOneEntry::new_page(PhysAddr::from_usize(0), flags, false).config(false) != flags
        {
            return Err(MmError::Unsupported);
        }
    }
    if <ArchPagingMeta as TableMeta>::PAGE_SIZE != PAGE_SIZE_4K {
        return Err(MmError::Unsupported);
    }
    if !ax_plat::boot::initial_wb_root_retired() {
        // A boot root that still maps allocatable RAM keeps a write-back alias
        // reachable through a root this switch cannot invalidate.
        return Err(MmError::BadState(
            "the boot page table still maps allocatable pages",
        ));
    }
    // Validate the architecture invalidation domain before clearing any entry.
    <ArchPagingMeta as TableMeta>::prepare_break_before_make().map_err(|_| MmError::Unsupported)?;
    Ok(())
}

/// Refuses the switch unless this build can perform it safely.
#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
fn platform_ready() -> MmResult {
    Err(MmError::Unsupported)
}

/// Cleans the write-back lines of the run and orders that before the switch.
///
/// Without it a line dirtied while the run was write-back could be evicted after
/// the attribute change and overwrite what a device wrote, or keep answering
/// accesses that are supposed to bypass the cache. The clean runs by virtual
/// address while the leaves still select Normal write-back memory.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn publish_write_back_contents_for_device(start: usize, size: usize) {
    dcache_range(DCacheOp::CleanInvalidate, VirtAddr::from_usize(start), size);
    complete_memory_accesses();
}

/// Complete write-back cache maintenance before conversion or drain
/// non-cacheable stores before restoring the write-back mapping.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn complete_memory_accesses() {
    ax_plat::arch::barrier::data_fence();
}

/// Reports a run that must never be reused, after the lock has been released.
fn log_quarantine(segment: PageSegment, size: usize, cause: MmError) {
    error!(
        "non-cacheable DMA quarantine: physical {:#x}..{:#x} (virtual {:#x}..{:#x}, {} pages) \
         keeps its attributes, its record and its pages: {cause}",
        segment.physical_start.as_usize(),
        segment.physical_start.as_usize() + size,
        segment.virtual_start.as_usize(),
        segment.virtual_start.as_usize() + size,
        segment.page_count.get(),
    );
}

/// Reserves room for `needed` records outside the address-space lock.
fn reserve_record_table(needed: usize) -> MmResult<Vec<DirectMapRecord>> {
    let mut table = Vec::new();
    table.try_reserve(needed).map_err(|_| MmError::NoMemory)?;
    Ok(table)
}

/// Byte length of one contiguous page run, excluding block rounding.
fn run_size(segment: PageSegment) -> MmResult<usize> {
    segment
        .page_count
        .get()
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::InvalidInput("DMA page run overflows"))
}

/// Checks that the physical run is still allocatable RAM.
///
/// The allocator handed these pages out, so the run must be covered by the ranges
/// the HAL reports as free memory. A run that leaves them, or that touches a
/// reserved or device range, is not one the direct map describes as Normal
/// write-back memory for its whole length.
fn verify_free_ram_run(start: PhysAddr, size: usize) -> MmResult {
    let end = start
        .as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("DMA page run overflows"))?;
    let mut covered = start.as_usize();
    for region in memory_regions() {
        if !allocatable_ram(region.flags) {
            continue;
        }
        let region_end = region
            .paddr
            .as_usize()
            .checked_add(region.size)
            .ok_or(MmError::InvalidInput("memory region overflows"))?;
        if region_end <= covered {
            continue;
        }
        // Regions are sorted by physical address, so an allocatable range above
        // the first uncovered byte leaves a hole the run crosses.
        if region.paddr.as_usize() > covered {
            break;
        }
        covered = region_end;
        if covered >= end {
            return Ok(());
        }
    }
    Err(MmError::BadState("DMA page run is not covered by free RAM"))
}

/// Whether a region is memory the allocator may hand out.
fn allocatable_ram(flags: MemRegionFlags) -> bool {
    (flags.contains(MemRegionFlags::RECLAIMABLE)
        || (flags.contains(MemRegionFlags::FREE) && !flags.contains(MemRegionFlags::RESERVED)))
        && !flags
            .intersects(MemRegionFlags::DEVICE | MemRegionFlags::UNCACHED | MemRegionFlags::NO_MAP)
}

/// Maps a page-table failure onto the address-space error type.
fn map_paging_error(error: PagingError) -> MmError {
    match error {
        PagingError::NoMemory => MmError::NoMemory,
        PagingError::NotMapped => MmError::BadAddress,
        _ => MmError::BadState("direct-map attribute switch failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    /// A future non-cacheable extent is moved into a lock-guarded kernel owner,
    /// so the owner must be `Send`. `Sync` is neither required nor claimed: the
    /// pages are shared with a device, not between cores.
    #[test]
    fn non_cacheable_owner_is_send() {
        assert_send::<NonCacheablePages>();
    }

    /// Every failure of a restore keeps its range quarantined, including the
    /// restore that failed before it touched a descriptor; only a confirmed
    /// restore frees the range, and a conversion that never started releases it
    /// because nothing changed.
    #[test]
    fn record_disposition_covers_every_attempt() {
        use RecordDisposition::{Forget, Keep, Quarantine};
        use SwitchOutcome::{Applied, NotStarted, Unconfirmed};

        let not_started = NotStarted(MmError::BadState("preflight refused"));
        let unconfirmed = Unconfirmed(MmError::BadState("invalidation failed"));

        assert_eq!(
            record_disposition(SwitchDirection::FromWriteBack, &Applied),
            Keep
        );
        assert_eq!(
            record_disposition(SwitchDirection::FromWriteBack, &not_started),
            Forget
        );
        assert_eq!(
            record_disposition(SwitchDirection::FromWriteBack, &unconfirmed),
            Quarantine
        );

        assert_eq!(
            record_disposition(SwitchDirection::ToWriteBack, &Applied),
            Forget
        );
        assert_eq!(
            record_disposition(SwitchDirection::ToWriteBack, &not_started),
            Quarantine
        );
        assert_eq!(
            record_disposition(SwitchDirection::ToWriteBack, &unconfirmed),
            Quarantine
        );
    }
}
