//! Exclusive non-cacheable ownership of kernel direct-map pages.
//!
//! A DMA buffer can be kept coherent either by giving the kernel a second,
//! non-cacheable alias of the same frames, or by changing the memory
//! attributes of the direct-map leaves that already map them. The alias
//! approach costs a virtual interval per buffer and leaves two views of the
//! same physical memory; this module implements the second approach for pages
//! whose direct mapping is a whole run of leaves, and deliberately owns those
//! pages until an explicit release can prove that every access stopped.
//!
//! # Why the attributes are switched instead of aliased
//!
//! On AArch64 the stage-one descriptor of a leaf selects the memory
//! attributes: Normal write-back, Normal non-cacheable, or Device.
//! [`MappingFlags::UNCACHED`] selects Normal non-cacheable, which is still
//! Normal memory with a cacheability-free access model, and is the only bit
//! this module adds or removes. Device memory is a different attribute set with
//! ordering guarantees a DMA buffer does not want, and a user-accessible or
//! executable leaf describes an access this module cannot reason about, so both
//! are refused rather than rewritten.
//!
//! A leaf attribute change keeps the physical address, but it still has to obey
//! break-before-make: a core may hold a live translation of the old descriptor,
//! and installing the new one without first invalidating the old translation in
//! the platform's inner-shareable domain would leave that core using cached
//! write-back accesses while the rest of the system switched to non-cacheable.
//! Dirty cache lines are the second reason: a line the CPU wrote while the run
//! was write-back must be cleaned to the point of coherency before the
//! attributes change, otherwise a later eviction could write stale data over
//! what a device already wrote through the non-cacheable mapping.
//!
//! # Why the whole run is switched in one page-table request
//!
//! `PageTableRef::replace_whole_leaf_attributes` pre-checks the complete
//! request, clears every descriptor of the run, broadcasts one inner-shareable
//! TLBI, installs every replacement descriptor at the same physical address and
//! invalidates once more. This module therefore never splits a leaf itself and
//! never issues one shootdown per page: a partly switched run would expose a
//! mixture of attributes to a device that is already programmed, and a
//! per-page invalidation would need remote acknowledgements from inside the
//! kernel address-space lock.
//!
//! # Why the run is owned
//!
//! After the switch the pages are only usable through non-cacheable accesses.
//! Returning them to the buddy allocator would let the next allocation inherit
//! non-cacheable leaves without knowing it, and restoring the attributes
//! requires proof that no core, device or second mapping can still touch them.
//! Only an explicit [`NonCacheablePages::release`] can be given that proof, so
//! the owner carries the pages in [`ManuallyDrop`] and dropping it keeps the
//! backing allocated instead of guessing.

use core::{fmt, mem::ManuallyDrop};

use ax_alloc::{OwnedPages, PageSegment, UsageKind};
#[cfg(target_arch = "aarch64")]
use ax_hal::mem::{DCacheOp, dcache_range};
#[cfg(target_arch = "aarch64")]
use ax_hal::paging::{MappingFlags, PagingResult, TableMeta};
use ax_hal::{
    mem::{MemRegionFlags, memory_regions, phys_to_virt},
    paging::{
        ArchPagingMeta, LeafReplacementError, LeafReplacementScratch, PageTable, PagingError,
    },
};
#[cfg(target_arch = "aarch64")]
use ax_memory_addr::VirtAddr;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};

use crate::{MmError, MmResult, kernel_aspace, kernel_aspace_initialized};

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
    /// The page table refused before changing any descriptor, so the leaves
    /// still carry the attributes they had before the request.
    NotStarted(MmError),
    /// At least one descriptor may carry the new attributes and the page table
    /// could not prove the run uniform again.
    Unconfirmed(MmError),
}

/// Sole owner of one DMA page run whose direct-map leaves are non-cacheable.
///
/// The value exposes the physical and virtual range of the run, but never a
/// slice or a reference over it: the pages belong to a device for as long as
/// this owner exists, so constructing an ordinary `&[u8]` over them would claim
/// an exclusivity the owner does not have.
#[must_use = "dropping the owner quarantines the pages instead of restoring them"]
pub struct NonCacheablePages {
    segment: PageSegment,
    size: usize,
    /// Page-table metadata reserved before the lock, retained so that
    /// [`Self::release`] performs no allocation while it restores the run.
    scratch: LeafReplacementScratch<ArchPagingMeta>,
    /// The page owner is released only by [`Self::release`]; `Drop` cannot prove
    /// that every access stopped and must not hand the run back.
    pages: ManuallyDrop<OwnedPages>,
}

impl NonCacheablePages {
    /// Switches one exclusively owned DMA page run to Normal non-cacheable
    /// direct-map leaves.
    ///
    /// # Safety
    ///
    /// The caller must be able to prove, for as long as the returned owner
    /// lives, that
    ///
    /// - no core or lower-privileged context reads, writes or executes the run
    ///   through any mapping, and none holds a translation of it;
    /// - no device or other bus master has an access in flight, and the device
    ///   is programmed only after this call returned successfully;
    /// - the run has no second mapping: no other kernel mapping such as an
    ///   `iomap_*` result, no user mapping, no mapping in another address space
    ///   and no stage-2 or guest mapping, and no such mapping is created while
    ///   the owner lives;
    /// - no page-table root can still reach a descriptor of the run with its
    ///   old attributes; in particular the retired boot root is never reloaded.
    ///
    /// This function itself proves only what the kernel address space records:
    /// the pages are free RAM, the direct map maps them linearly and
    /// write-back, and no other linear kernel area covers the same physical
    /// pages. Failures that happen before the first descriptor changes leave
    /// the allocation untouched, and it returns to the allocator through the
    /// owner this call consumed.
    pub unsafe fn convert(pages: OwnedPages) -> MmResult<Self> {
        if pages.usage() != UsageKind::Dma {
            return Err(MmError::InvalidInput(
                "only a DMA page request can become non-cacheable",
            ));
        }
        if pages.requested_pages() != pages.allocated_pages() {
            return Err(MmError::InvalidInput(
                "DMA page request is spread over several blocks",
            ));
        }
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

        // The reservation happens outside the kernel address-space lock, so an
        // allocator that needs to reclaim cannot re-enter the lock it is about
        // to be held under. One slot per base page is the worst case: a
        // covering block descriptor may have to be split down to base pages
        // before its attributes can be replaced.
        let mut scratch = LeafReplacementScratch::<ArchPagingMeta>::new();
        scratch
            .try_reserve(segment.page_count.get())
            .map_err(|_| MmError::NoMemory)?;

        match switch_direct_map_run(segment, size, &mut scratch, SwitchDirection::ToNonCacheable) {
            SwitchOutcome::Applied => Ok(Self {
                segment,
                size,
                scratch,
                pages: ManuallyDrop::new(pages),
            }),
            SwitchOutcome::NotStarted(error) => {
                // No descriptor changed: the pages are still ordinary
                // write-back memory and return to the allocator through the
                // owner this function owns.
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
    /// The result carries addresses and a page count only. It is not an access
    /// permission: while the owner lives the pages belong to a device, so no
    /// slice or reference over them can be formed.
    pub const fn segment(&self) -> PageSegment {
        self.segment
    }

    /// Restores Normal write-back attributes and releases the pages.
    ///
    /// # Safety
    ///
    /// The caller must be able to prove that every access listed in
    /// [`Self::convert`] has ended and will not resume: no core holds or uses a
    /// translation of the run, no device access is in flight, the device is
    /// quiesced, and no other mapping of these pages exists.
    ///
    /// A refused or unconfirmed restore leaves the pages non-cacheable or in an
    /// unknown attribute state. In that case the run is quarantined: it stays
    /// allocated, is never handed to the allocator again, and is reported in the
    /// log with its physical range. The returned error describes the switch
    /// failure, not a recoverable owner.
    pub unsafe fn release(self) -> MmResult {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` never runs `Drop`, and each field is taken exactly
        // once here: the page owner below and the scratch metadata next.
        let pages = unsafe { ManuallyDrop::take(&mut this.pages) };
        let segment = this.segment;
        let size = this.size;
        // SAFETY: as above. `this.scratch` is not used afterwards, and
        // `ManuallyDrop` suppresses its drop, so the buffer is freed exactly
        // once by the local owner.
        let mut scratch = unsafe { core::ptr::read(&this.scratch) };

        match switch_direct_map_run(segment, size, &mut scratch, SwitchDirection::ToWriteBack) {
            SwitchOutcome::Applied => {
                // The leaves are write-back again and this owner still holds
                // the pages exclusively, so releasing them cannot hand a
                // non-cacheable range to the next allocation.
                drop(scratch);
                drop(pages);
                Ok(())
            }
            SwitchOutcome::NotStarted(error) | SwitchOutcome::Unconfirmed(error) => {
                // A refused restore leaves every leaf non-cacheable, and an
                // unconfirmed one may have left them mixed. Neither state can be
                // reused, and restoring again is exactly what just failed.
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
        // Restoring the leaves needs proof that no core, device or second
        // mapping can still touch the run, and `Drop` cannot be given that
        // proof. The run is therefore kept: the pages stay allocated through
        // the `ManuallyDrop` owner, so no future allocation can inherit pages
        // whose leaves are non-cacheable.
        log_quarantine(
            self.segment,
            self.size,
            MmError::BadState("non-cacheable DMA pages were dropped without release"),
        );
    }
}

/// Switches one run of direct-map leaves.
///
/// The prechecks and the whole-run bookkeeping are architecture independent;
/// only [`replace_run`] knows how this build changes the descriptors.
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

    let mut aspace = kernel_aspace().lock_irqsave();
    // Only the root that hardware actually loads can be revalidated: a switch
    // made through any other table would leave the live translation with the
    // old attributes. No pending TLB quarantine is retried here because an
    // attribute-only replacement releases no page-table frame.
    if aspace.page_table_root() != ax_hal::KernelMmu::read_kernel_page_table() {
        return SwitchOutcome::NotStarted(MmError::BadState(
            "the loaded page-table root is not the kernel address space",
        ));
    }
    if let Err(error) =
        aspace.verify_direct_map_run(segment.virtual_start, segment.physical_start, size)
    {
        return SwitchOutcome::NotStarted(error);
    }

    match replace_run(aspace.page_table_mut(), segment, size, scratch, direction) {
        // This build has no implementation; no descriptor was written.
        None => SwitchOutcome::NotStarted(MmError::Unsupported),
        Some(Ok(())) => SwitchOutcome::Applied,
        Some(Err(LeafReplacementError::NotStarted(cause))) => {
            SwitchOutcome::NotStarted(map_paging_error(cause))
        }
        Some(Err(LeafReplacementError::Unconfirmed(cause))) => {
            SwitchOutcome::Unconfirmed(map_paging_error(cause))
        }
    }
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
        Ok(match direction {
            SwitchDirection::ToNonCacheable => flags | MappingFlags::UNCACHED,
            SwitchDirection::ToWriteBack => flags & !MappingFlags::UNCACHED,
        })
    };
    let before_break = || match direction {
        SwitchDirection::ToNonCacheable => {
            publish_write_back_contents_for_device(start, size);
        }
        SwitchDirection::ToWriteBack => drain_non_cacheable_stores(),
    };

    // SAFETY: the run is one whole kernel direct-map area of write-back Normal
    // memory in the root hardware currently loads, and no other linear kernel
    // area covers the same physical pages. Every access that could still use the
    // old attributes is the caller's proof, stated in `convert` and `release`.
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

/// Refuses to replace descriptors, because the switch needs the AArch64
/// inner-shareable break-before-make domain and AArch64 cache-maintenance
/// primitives. Every other architecture keeps its cached direct map.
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
    // The whole design depends on the runtime AArch64 4 KiB stage-one table:
    // only there do base pages, block descriptors and the inner-shareable
    // break-before-make domain coexist as this module assumes. Neither the
    // architecture name nor a feature switch is treated as a substitute for
    // that runtime fact.
    if <ArchPagingMeta as TableMeta>::PAGE_SIZE != PAGE_SIZE_4K {
        return Err(MmError::Unsupported);
    }
    if !ax_hal::boot::initial_wb_root_retired() {
        // A boot root that still maps allocatable RAM keeps a write-back alias
        // of the run reachable through a root this switch cannot invalidate.
        return Err(MmError::BadState(
            "the boot page table still maps allocatable pages",
        ));
    }
    // Fails early when the platform has no inner-shareable domain, instead of
    // after the first descriptor was already cleared.
    <ArchPagingMeta as TableMeta>::prepare_break_before_make().map_err(|_| MmError::Unsupported)?;
    Ok(())
}

/// Refuses the switch unless this build can perform it safely.
#[cfg(not(target_arch = "aarch64"))]
fn platform_ready() -> MmResult {
    Err(MmError::Unsupported)
}

/// Cleans every write-back line of the run to the point of coherency and orders
/// that maintenance before the descriptors lose their cacheable attributes.
///
/// The clean runs by virtual address while the leaves still select Normal
/// write-back memory, which is the only time the CPU can reach those lines
/// through this run. Its purpose is to remove the two hazards of a late
/// attribute change: a dirty line evicted after the switch would overwrite what
/// a device wrote through the non-cacheable mapping, and a line left cached
/// after the switch would keep answering CPU accesses that are supposed to
/// bypass the cache.
#[cfg(target_arch = "aarch64")]
fn publish_write_back_contents_for_device(start: usize, size: usize) {
    dcache_range(DCacheOp::CleanInvalidate, VirtAddr::from_usize(start), size);
    ax_cpu::barrier::data_sync_system();
}

/// Orders the non-cacheable accesses of the run before its descriptors select
/// write-back memory again.
///
/// Normal non-cacheable accesses do not allocate cache lines, so there is
/// nothing to clean and cleaning through a non-cacheable mapping would maintain
/// lines that mapping never created. What the switch does require is that every
/// non-cacheable store has reached the point of coherency before the new
/// descriptors become visible, which a system-wide data synchronization
/// barrier provides once all accesses have stopped.
#[cfg(target_arch = "aarch64")]
fn drain_non_cacheable_stores() {
    ax_cpu::barrier::data_sync_system();
}

/// Reports a run that must never be reused.
///
/// The caller invokes this after releasing the kernel address-space lock, so the
/// message is emitted without holding a lock the allocator might take.
fn log_quarantine(segment: PageSegment, size: usize, cause: MmError) {
    error!(
        "non-cacheable DMA quarantine: physical {:#x}..{:#x} (virtual {:#x}..{:#x}, {} pages) \
         keeps its current attributes and stays allocated: {cause}",
        segment.physical_start.as_usize(),
        segment.physical_start.as_usize() + size,
        segment.virtual_start.as_usize(),
        segment.virtual_start.as_usize() + size,
        segment.page_count.get(),
    );
}

/// Byte length of one contiguous page run.
fn run_size(segment: PageSegment) -> MmResult<usize> {
    segment
        .page_count
        .get()
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::InvalidInput("DMA page run overflows"))
}

/// Checks that the physical run is still allocatable RAM.
///
/// The allocator handed these pages out, so they must be covered by the ranges
/// the HAL reports as free memory. A run that leaves those ranges, or that
/// touches a reserved or device range, is not a page run the direct map
/// describes as Normal write-back memory for the whole range.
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
        // Regions are sorted by physical address, so an allocatable range that
        // starts above the first uncovered byte leaves a hole the run crosses.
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
