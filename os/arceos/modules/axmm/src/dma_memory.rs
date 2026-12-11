//! Exclusive non-cacheable ownership of kernel direct-map pages.
//!
//! A DMA buffer stays coherent here without a second kernel alias: while one
//! [`NonCacheablePages`] owns its pages, the direct-map leaves that already map
//! them carry Normal non-cacheable attributes instead of Normal write-back.
//!
//! The change keeps the physical address but still needs break-before-make,
//! because a core may hold a translation of the old descriptor, and dirty
//! write-back lines must be cleaned to the point of coherency first, or a later
//! eviction writes stale data over what a device already wrote. The page-table
//! transaction invalidates the whole run, and its `before_break` hook performs
//! that maintenance while the old write-back mapping is still live.
//!
//! Ownership is the other half: after the switch the pages are only usable
//! non-cacheably, so they may neither return to the allocator nor be restored
//! without proof that every CPU and device access stopped. Only
//! [`NonCacheablePages::release`] carries that proof. The kernel address space
//! records each range together with its canonical direct-map address, and the
//! ordinary mapping paths refuse to alias or re-protect a recorded range; that
//! guard covers those paths only, and any other mapping of the same frames stays
//! the caller's obligation (see [`NonCacheablePages::convert`]).

use alloc::vec::Vec;
use core::{fmt, mem::ManuallyDrop};

use ax_alloc::{OwnedPages, PageSegment, UsageKind};
#[cfg(target_arch = "aarch64")]
use ax_hal::mem::{DCacheOp, dcache_range};
#[cfg(target_arch = "aarch64")]
use ax_hal::paging::{PagingResult, TableMeta};
use ax_hal::{
    mem::{MemRegionFlags, memory_regions, phys_to_virt},
    paging::{
        ArchPagingMeta, LeafReplacementError, LeafReplacementScratch, MappingFlags, PageTable,
        PagingError,
    },
};
#[cfg(target_arch = "aarch64")]
use ax_memory_addr::VirtAddr;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};

use crate::{
    MmError, MmResult,
    aspace::{DIRECT_MAP_WRITE_BACK_FLAGS, NonCacheableRecord, NonCacheableState, RecordInsertion},
    kernel_aspace, kernel_aspace_initialized,
};

/// Registrations attempted before a contended record table is reported busy.
const NON_CACHEABLE_RESERVE_ATTEMPTS: usize = 4;

/// Direction of one direct-map attribute switch.
#[derive(Clone, Copy, Eq, PartialEq)]
enum SwitchDirection {
    /// Normal write-back to Normal non-cacheable, before a device is programmed.
    ToNonCacheable,
    /// Normal non-cacheable to Normal write-back, after every access stopped.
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

/// Sole owner of one DMA page run whose direct-map leaves are non-cacheable.
///
/// The value exposes the physical and virtual range of the run, but never a slice
/// or a reference over it: while it lives the pages belong to a device and to
/// non-cacheable CPU accesses, so an ordinary `&[u8]` would claim an exclusivity
/// the owner does not have.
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
    /// Switches one exclusively owned DMA page run to Normal non-cacheable
    /// direct-map leaves.
    ///
    /// # Safety
    ///
    /// While this call runs, no core or device may access the run through any
    /// mapping, and no core may hold a translation the switch would have to
    /// revoke; no page-table root that maps these frames may still be loadable,
    /// in particular not the retired boot root.
    ///
    /// While the returned owner lives, the run must have no second mapping and
    /// none may be created: no other kernel mapping such as an `iomap_*` result,
    /// no user or guest mapping, no mapping in another address space and no
    /// stage-2 alias. Handing the pages to a device, and accessing them from a
    /// core that expects non-cacheable memory, is the intended use and is
    /// allowed once this call returned.
    ///
    /// This function proves only what the kernel address space records: the
    /// pages are free RAM, the direct map covers the run with whole live
    /// write-back leaves of its own linear area, and no other linear kernel area
    /// or recorded range covers the same addresses or frames.
    pub unsafe fn convert(pages: OwnedPages) -> MmResult<Self> {
        if pages.usage() != UsageKind::Dma {
            return Err(MmError::InvalidInput(
                "only a DMA page request can become non-cacheable",
            ));
        }
        // `contiguous_segment` refuses a layout spread over several blocks and
        // cuts the run at the requested pages, so the rounded tail of the last
        // block is not part of this request.
        let Some(segment) = pages.contiguous_segment() else {
            return Err(MmError::InvalidInput(
                "DMA page request is not one contiguous block",
            ));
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

        match switch_direct_map_run(
            segment,
            size,
            &mut scratch.0,
            SwitchDirection::ToNonCacheable,
        ) {
            SwitchOutcome::Applied => Ok(Self {
                segment,
                size,
                scratch,
                pages: ManuallyDrop::new(pages),
            }),
            SwitchOutcome::NotStarted(error) => {
                // Nothing changed and no record remains: the pages are ordinary
                // memory again and return through the owner this call holds.
                drop(pages);
                Err(error)
            }
            SwitchOutcome::Unconfirmed(error) => {
                // The run may be partly non-cacheable and nothing proves which
                // attributes its pages carry, so neither the allocator nor a
                // future write-back mapping may see them again.
                core::mem::forget(pages);
                log_quarantine(segment, size, error);
                Err(MmError::BadState(
                    "direct-map attribute switch for DMA pages is unconfirmed",
                ))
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
    /// Every access listed in [`Self::convert`] must have ended and must not
    /// resume: no core holds or uses a translation of the run, no device access
    /// is in flight, and no other mapping of these pages exists.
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
                drop(scratch);
                drop(pages);
                Ok(())
            }
            SwitchOutcome::NotStarted(error) | SwitchOutcome::Unconfirmed(error) => {
                // A refused restore leaves every leaf non-cacheable, and an
                // unconfirmed one may have left them mixed. The quarantined
                // record keeps the range out of every later allocation.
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

/// Switches one run of direct-map leaves and moves its record with it.
fn switch_direct_map_run(
    segment: PageSegment,
    size: usize,
    scratch: &mut LeafReplacementScratch<ArchPagingMeta>,
    direction: SwitchDirection,
) -> SwitchOutcome {
    if !kernel_aspace_initialized() {
        return SwitchOutcome::NotStarted(MmError::BadState(
            "kernel address space is not initialized",
        ));
    }

    // Growing the record table needs an allocation, which must not happen under
    // the address-space lock: room for one more record is reserved outside it and
    // handed in. The block below owns the guard, so both the replaced table and
    // the unused reservation drop after the lock is released.
    let mut spare: Option<Vec<NonCacheableRecord>> = None;
    for _ in 0..NON_CACHEABLE_RESERVE_ATTEMPTS {
        let (outcome, replaced) = {
            let mut aspace = kernel_aspace().lock_irqsave();
            // Only the root hardware actually loads can be revalidated; a switch
            // through any other table would leave the live translation with the
            // old attributes.
            if aspace.page_table_root() != ax_hal::KernelMmu::read_kernel_page_table() {
                return SwitchOutcome::NotStarted(MmError::BadState(
                    "the loaded page-table root is not the kernel address space",
                ));
            }
            let expected_flags = match direction {
                SwitchDirection::ToNonCacheable => DIRECT_MAP_WRITE_BACK_FLAGS,
                SwitchDirection::ToWriteBack => {
                    DIRECT_MAP_WRITE_BACK_FLAGS | MappingFlags::UNCACHED
                }
            };
            if let Err(error) = aspace.verify_direct_map_run(
                segment.virtual_start,
                segment.physical_start,
                size,
                expected_flags,
            ) {
                return SwitchOutcome::NotStarted(error);
            }

            let mut replaced = None;
            let index = match direction {
                SwitchDirection::ToNonCacheable => {
                    let record = NonCacheableRecord::new(
                        segment.virtual_start,
                        segment.physical_start,
                        size,
                        NonCacheableState::Switching,
                    );
                    match aspace.begin_non_cacheable(record, &mut spare) {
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
                            return SwitchOutcome::NotStarted(error);
                        }
                        RecordInsertion::NeedCapacity { needed } => {
                            drop(aspace);
                            match reserve_record_table(needed) {
                                Ok(table) => {
                                    spare = Some(table);
                                    continue;
                                }
                                Err(error) => return SwitchOutcome::NotStarted(error),
                            }
                        }
                    }
                }
                SwitchDirection::ToWriteBack => {
                    match aspace.begin_non_cacheable_restore(
                        segment.virtual_start,
                        segment.physical_start,
                        size,
                    ) {
                        Some(index) => index,
                        None => {
                            return SwitchOutcome::NotStarted(MmError::BadState(
                                "no live non-cacheable record for the direct-map run",
                            ));
                        }
                    }
                }
            };

            // SAFETY: the run is covered by whole live leaves of the kernel
            // direct map in the root hardware currently loads, and no other
            // linear kernel area or recorded range covers the same addresses or
            // frames. Every access that could still use the old attributes is
            // the caller's proof, stated in `convert` and `release`.
            let switched = replace_run(aspace.page_table_mut(), segment, size, scratch, direction);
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
            match (&outcome, direction) {
                (SwitchOutcome::Applied, SwitchDirection::ToNonCacheable) => {
                    aspace.mark_non_cacheable(index, NonCacheableState::NonCacheable);
                }
                (SwitchOutcome::Applied, SwitchDirection::ToWriteBack) => {
                    aspace.forget_non_cacheable(index);
                }
                (SwitchOutcome::NotStarted(_), SwitchDirection::ToNonCacheable) => {
                    // Nothing changed: the range is ordinary memory again.
                    aspace.forget_non_cacheable(index);
                }
                // A refused restore leaves the leaves non-cacheable, and an
                // unconfirmed switch may have left them mixed. Either way the
                // range must never be handed out again.
                _ => aspace.mark_non_cacheable(index, NonCacheableState::Quarantined),
            }
            (outcome, replaced)
        };
        drop(replaced);
        return outcome;
    }

    // Every attempt found the record table grown by another CPU and could not
    // register inside the reservation it observed.
    SwitchOutcome::NotStarted(MmError::NoMemory)
}

/// Replaces every leaf descriptor of the run on the AArch64 runtime table.
#[cfg(target_arch = "aarch64")]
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
            SwitchDirection::ToNonCacheable => flags | MappingFlags::UNCACHED,
            SwitchDirection::ToWriteBack => flags & !MappingFlags::UNCACHED,
        })
    };
    let before_break = || match direction {
        SwitchDirection::ToNonCacheable => publish_write_back_contents_for_device(start, size),
        SwitchDirection::ToWriteBack => drain_non_cacheable_stores(),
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

/// Refuses to replace descriptors: the switch needs the AArch64 inner-shareable
/// break-before-make domain and AArch64 cache-maintenance primitives.
#[cfg(not(target_arch = "aarch64"))]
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
#[cfg(target_arch = "aarch64")]
fn platform_ready() -> MmResult {
    // Only the runtime AArch64 4 KiB stage-one table has the base pages, block
    // descriptors and inner-shareable break-before-make domain this module
    // assumes; neither the architecture name nor a feature switch substitutes
    // for that runtime fact.
    if <ArchPagingMeta as TableMeta>::PAGE_SIZE != PAGE_SIZE_4K {
        return Err(MmError::Unsupported);
    }
    if !ax_hal::boot::initial_wb_root_retired() {
        // A boot root that still maps allocatable RAM keeps a write-back alias
        // reachable through a root this switch cannot invalidate.
        return Err(MmError::BadState(
            "the boot page table still maps allocatable pages",
        ));
    }
    // Reports a missing inner-shareable domain before anything is cleared.
    <ArchPagingMeta as TableMeta>::prepare_break_before_make().map_err(|_| MmError::Unsupported)?;
    Ok(())
}

/// Refuses the switch unless this build can perform it safely.
#[cfg(not(target_arch = "aarch64"))]
fn platform_ready() -> MmResult {
    Err(MmError::Unsupported)
}

/// Cleans the write-back lines of the run and orders that before the switch.
///
/// Without it a line dirtied while the run was write-back could be evicted after
/// the attribute change and overwrite what a device wrote, or keep answering
/// accesses that are supposed to bypass the cache. The clean runs by virtual
/// address while the leaves still select Normal write-back memory.
#[cfg(target_arch = "aarch64")]
fn publish_write_back_contents_for_device(start: usize, size: usize) {
    dcache_range(DCacheOp::CleanInvalidate, VirtAddr::from_usize(start), size);
    ax_cpu::barrier::data_sync_system();
}

/// Orders the non-cacheable accesses of the run before it becomes write-back.
///
/// Non-cacheable accesses allocate no cache lines, so there is nothing to clean
/// and cleaning through that mapping would maintain lines it never created; only
/// the completion of its stores needs ordering.
#[cfg(target_arch = "aarch64")]
fn drain_non_cacheable_stores() {
    ax_cpu::barrier::data_sync_system();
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
fn reserve_record_table(needed: usize) -> MmResult<Vec<NonCacheableRecord>> {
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
    flags.contains(MemRegionFlags::FREE)
        && !flags.intersects(
            MemRegionFlags::DEVICE | MemRegionFlags::UNCACHED | MemRegionFlags::RESERVED,
        )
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
}
