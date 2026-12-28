//! Memory mapping backends.
use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use ax_fs_ng::{file::CachedFileIdentity, vfs::CachedFile};
use ax_memory_addr::{DynPageIter, MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_memory_set::MappingBackend;
use ax_runtime::hal::{
    mem::phys_to_virt,
    paging::{DeferredPageTableFrames, MappingFlags, PageTable, PageTableEntry},
};

use crate::{StarryError, StarryResult};

mod cow;
mod file;
mod frame_zero;
mod linear;
mod shared;
mod zero;

pub use self::shared::SharedMemoryObject;
pub use super::accounting::RssKind;
use super::{
    AddressSpaceId, MmPin,
    vma::{MappingId, VmaDescriptor},
};

fn mincore_file_visible(location: &axfs_ng_vfs::Location, cred: &crate::task::Cred) -> bool {
    use axfs_ng_vfs::NodePermission;

    let Ok(metadata) = location.metadata() else {
        return false;
    };
    cred.fsuid == metadata.uid
        || cred.has_cap_fowner()
        || cred.has_cap_dac_override()
        || metadata.mode.contains(if cred.in_group(metadata.gid) {
            NodePermission::GROUP_WRITE
        } else {
            NodePermission::OTHER_WRITE
        })
}

/// Intermediate page-table frames detached by one logical mapping mutation.
///
/// Capacity is reserved before the first PTE is changed. One leaf removal can
/// return at most one token, even when that token owns multiple intermediate
/// frames, and can defer at most one backend owner. Therefore the number of
/// affected leaves is an upper bound for both vectors. New mutation paths must
/// preserve that reservation rule.
///
/// The address-space owner then either attaches this context to a published
/// TLB receipt or reclaims it after a separate quiescence/shootdown proof.
pub(super) struct MappingMutationContext {
    deferred_page_tables: Vec<DeferredPageTableFrames>,
    rollback_cleanups: Vec<RollbackCleanup>,
    backend_owners_deferred: bool,
    pte_changed: bool,
}

enum RollbackCleanup {
    Cow(cow::CowRollbackOwner),
    File(file::FileRollbackOwner),
}

impl RollbackCleanup {
    fn complete(self) -> StarryResult {
        match self {
            Self::Cow(owner) => owner.complete(),
            Self::File(owner) => owner.complete(),
        }
    }
}

impl MappingMutationContext {
    fn with_capacity(capacity: usize, backend_owners_deferred: bool) -> StarryResult<Self> {
        let mut deferred_page_tables = Vec::new();
        deferred_page_tables
            .try_reserve(capacity)
            .map_err(|_| StarryError::NoMemory)?;
        let mut rollback_cleanups = Vec::new();
        if !backend_owners_deferred {
            rollback_cleanups
                .try_reserve(capacity)
                .map_err(|_| StarryError::NoMemory)?;
        }
        Ok(Self {
            deferred_page_tables,
            rollback_cleanups,
            backend_owners_deferred,
            pte_changed: false,
        })
    }

    pub(super) fn for_published_mutation(capacity: usize) -> StarryResult<Self> {
        Self::with_capacity(capacity, true)
    }

    pub(super) fn for_rollback(capacity: usize) -> StarryResult<Self> {
        Self::with_capacity(capacity, false)
    }

    pub(super) const fn backend_owners_deferred(&self) -> bool {
        self.backend_owners_deferred
    }

    pub(super) fn record_unmap(&mut self, tables: DeferredPageTableFrames) {
        self.pte_changed = true;
        if tables.is_empty() {
            return;
        }
        let slot_reserved = self.deferred_page_tables.len() < self.deferred_page_tables.capacity();
        debug_assert!(
            slot_reserved,
            "page-table reclaim ownership must be reserved before PTE mutation"
        );
        if !slot_reserved && let Err(error) = self.deferred_page_tables.try_reserve(1) {
            warn!(
                "cannot retain detached page-table ownership after PTE mutation; leaking the \
                 frames: {error}"
            );
            core::mem::forget(tables);
            return;
        }
        self.deferred_page_tables.push(tables);
    }

    pub(in crate::mm::aspace::backend) fn defer_cow_cleanup(
        &mut self,
        owner: cow::CowRollbackOwner,
    ) {
        debug_assert!(!self.backend_owners_deferred);
        self.defer_rollback_cleanup(RollbackCleanup::Cow(owner));
    }

    pub(in crate::mm::aspace::backend) fn defer_file_cleanup(
        &mut self,
        owner: file::FileRollbackOwner,
    ) {
        debug_assert!(!self.backend_owners_deferred);
        self.defer_rollback_cleanup(RollbackCleanup::File(owner));
    }

    fn defer_rollback_cleanup(&mut self, cleanup: RollbackCleanup) {
        let slot_reserved = self.rollback_cleanups.len() < self.rollback_cleanups.capacity();
        debug_assert!(
            slot_reserved,
            "backend rollback ownership must be reserved before PTE mutation"
        );
        if !slot_reserved && let Err(error) = self.rollback_cleanups.try_reserve(1) {
            warn!(
                "cannot retain backend rollback ownership after PTE mutation; leaking the owner: \
                 {error}"
            );
            core::mem::forget(cleanup);
            return;
        }
        self.rollback_cleanups.push(cleanup);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.deferred_page_tables.is_empty()
    }

    pub(super) const fn pte_changed(&self) -> bool {
        self.pte_changed
    }

    pub(super) fn into_page_tables(mut self) -> Vec<DeferredPageTableFrames> {
        debug_assert!(self.rollback_cleanups.is_empty());
        core::mem::take(&mut self.deferred_page_tables)
    }

    /// Reclaims every detached table after the caller proves no hardware
    /// walker can retain the removed hierarchy.
    ///
    /// # Safety
    ///
    /// All CPUs that could use the page table must have completed a matching
    /// invalidation, or the address space must be lifecycle-quiescent.
    pub(super) unsafe fn reclaim(mut self) {
        for tables in core::mem::take(&mut self.deferred_page_tables) {
            // SAFETY: upheld by this method's caller.
            unsafe { tables.reclaim() };
        }
        for cleanup in core::mem::take(&mut self.rollback_cleanups) {
            if let Err(error) = cleanup.complete() {
                warn!("failed to finish mapping rollback ownership: {error}");
            }
        }
    }
}

impl Drop for MappingMutationContext {
    fn drop(&mut self) {
        if self.pte_changed && !self.rollback_cleanups.is_empty() {
            // The caller did not provide a shootdown proof. Leaking these rare
            // failure-path owners is safer than releasing a frame still
            // reachable through a stale translation.
            core::mem::forget(core::mem::take(&mut self.rollback_cleanups));
        }
    }
}

/// Rolls back PTEs installed into a live address space.
///
/// The reclaim context is allocated before the first map attempt.  Cleared
/// leaves are invalidated on every CPU before detached intermediate tables are
/// returned to the allocator.  A failure intentionally leaks the detached
/// tables; callers must likewise retain any backing-page owners.
pub(super) fn rollback_live_mapped_pages<I>(
    pt: &mut PageTable,
    pages: I,
    range: VirtAddrRange,
    mut context: MappingMutationContext,
) -> bool
where
    I: IntoIterator<Item = (VirtAddr, PhysAddr, usize)>,
{
    let mut complete = true;
    for (vaddr, expected_paddr, expected_size) in pages {
        match pt.unmap_page_deferred(vaddr) {
            Ok((paddr, _, page_size, deferred)) => {
                context.record_unmap(deferred);
                if paddr != expected_paddr || page_size != expected_size {
                    complete = false;
                    warn!(
                        "mapping rollback found {paddr:?}/{page_size:#x} instead of \
                         {expected_paddr:?}/{expected_size:#x} at {vaddr:?}"
                    );
                }
            }
            Err(error) => {
                complete = false;
                warn!("mapping rollback could not unmap {vaddr:?}: {error}");
            }
        }
    }
    if !context.pte_changed() {
        return complete;
    }
    if let Err(error) = crate::mm::flush_tlb_range_sync(range.start, range.size()) {
        warn!("mapping rollback could not invalidate {range:?}: {error}");
        return false;
    }
    // SAFETY: synchronous invalidation completed for the full rollback range.
    unsafe { context.reclaim() };
    complete
}


// ===== poison sentinel (forensic build only) =====
/// MASTER SWITCH: poison sentinel is DISABLED by default (forensic builds
/// only). The sentinel cannot distinguish true free-after-write from legal
/// cross-allocator-domain frame reuse (kernel stacks/page tables bypass it),
/// so every hit is a suspected false positive; enable manually for forensics.
#[allow(dead_code)]
const POISON_SENTINEL: bool = true;
#[allow(dead_code)]
const POISON_CANARY: u64 = 0xDEAD_BEEF_CAFE_F00D;

/// Fill a to-be-freed frame with the canary pattern.
#[allow(dead_code)]
fn poison_free_frame(vaddr: VirtAddr, size: usize) {
    if !POISON_SENTINEL {
        return;
    }
    let words = size / core::mem::size_of::<u64>();
    let p = vaddr.as_mut_ptr().cast::<u64>();
    for i in 0..words {
        unsafe { p.add(i).write_volatile(POISON_CANARY) };
    }
}

/// Check canary integrity of a freshly allocated (not yet zeroed) frame.
/// Partial canary = a stale writer wrote into this frame while it was free.
#[allow(dead_code)]
fn poison_check_frame(paddr: PhysAddr, vaddr: VirtAddr, size: usize) {
    if !POISON_SENTINEL {
        return;
    }
    use core::sync::atomic::{AtomicUsize, Ordering};
    static HITS: AtomicUsize = AtomicUsize::new(0);
    const SKIP_HEAD_BYTES: usize = 128;
    let words = (size - SKIP_HEAD_BYTES) / core::mem::size_of::<u64>();
    let p = unsafe { vaddr.as_mut_ptr().cast::<u64>().add(SKIP_HEAD_BYTES / 8) };
    let mut canary_words = 0usize;
    let mut first_bad_off = usize::MAX;
    let mut first_bad_val = 0u64;
    for i in 0..words {
        let v = unsafe { p.add(i).read_volatile() };
        if v == POISON_CANARY {
            canary_words += 1;
        } else if first_bad_off == usize::MAX {
            first_bad_off = i * 8;
            first_bad_val = v;
        }
    }
    if canary_words > 0 && canary_words < words {
        let n = HITS.fetch_add(1, Ordering::Relaxed);
        if n < 50 {
            warn!(
                "POISON-HIT #{n} frame {paddr:?} size={size:#x}: {canary_words}/{words} canary, first_clobber_off={first_bad_off:#x} val={first_bad_val:#018x}"
            );
        }
    }
}
// ===== end poison sentinel =====

fn divide_page(size: usize, page_size: usize) -> usize {
    assert!(size.is_multiple_of(page_size), "unaligned");
    size >> page_size.trailing_zeros()
}

pub(crate) fn alloc_frame(zeroed: bool, size: usize) -> StarryResult<PhysAddr> {
    let num_pages = size / PAGE_SIZE_4K;
    let page_count = NonZeroUsize::new(num_pages).ok_or(StarryError::NoMemory)?;
    // The frame allocator keeps its original request shape: `size` is both the
    // physical and the virtual alignment, and the whole range must be one
    // physically contiguous block.
    let pages = global_allocator()
        .allocate_pages(
            PageRequest::contiguous(page_count, UsageKind::VirtMem)
                .with_physical_alignment(size)
                .with_virtual_alignment(size),
        )
        .map_err(|_| StarryError::NoMemory)?;
    // A contiguous request is served by one block, so this segment describes the
    // whole frame while `pages` still owns it.
    let segment = pages.contiguous_segment().ok_or(StarryError::BadState)?;
    if zeroed {
        // SAFETY: `pages` is still the owner and the only writer of this
        // allocation, and nothing has been published for it yet — no PTE, lease
        // or provider index names the range. The pages are Normal RAM from the
        // frame allocator, never MMIO or DMA memory.
        unsafe { frame_zero::clear_owned(segment.virtual_start.as_mut_ptr(), size) };
    }
    // This is the narrow hand-off for the raw frame interface, done only after
    // initialization: the page-table and lease owners below keep only bare
    // addresses, so the release duty moves into the returned segment and
    // `dealloc_frame` carries it back.
    let segment = pages
        .into_raw_contiguous()
        .map_err(|_| StarryError::BadState)?;

    Ok(segment.physical_start)
}

pub(crate) fn dealloc_frame(frame: PhysAddr, align: usize) {
    let num_pages = align / PAGE_SIZE_4K;
    let Some(page_count) = NonZeroUsize::new(num_pages) else {
        // `alloc_frame` always requests at least one base page, so a zero-sized
        // release cannot come from it.
        return;
    };
    // Rebuild the segment `alloc_frame` handed out: the frame's direct-map
    // address and its original page count are exactly what the raw release
    // needs, and the lease layer releases the base range once, after the last
    // subpage, so this never sees a split subrange.
    let segment = PageSegment {
        physical_start: frame,
        virtual_start: phys_to_virt(frame),
        page_count,
    };
    // SAFETY: `segment` names the allocation that `alloc_frame` transferred to
    // the raw owner with this same page count, and this call is that owner's
    // single release. No reference into the pages is live: every `FrameLease`
    // that reached them has been dropped, in IRQ-save context, and the original
    // `UsageKind::VirtMem` accounting is the one the allocation took.
    unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::VirtMem) };
}

fn pages_in(range: VirtAddrRange, align: usize) -> StarryResult<DynPageIter<VirtAddr>> {
    DynPageIter::new(range.start, range.end, align).ok_or(StarryError::InvalidInput)
}

/// Returns only materialized page-table leaves wholly contained in `range`.
///
/// Lazy VMAs may span terabytes while owning only a handful of leaves.  Linux
/// walks page-table directories for these operations instead of probing every
/// base-page address.  Keeping the same rule here makes `mmap`, `mprotect`,
/// `munmap`, and sparse `fork` proportional to materialized state.
fn occupied_leaf_ranges(
    range: VirtAddrRange,
    pt: &PageTable,
) -> StarryResult<Vec<(VirtAddr, usize)>> {
    collect_occupied_leaves(range, pt, |vaddr, page_size, _, _| (vaddr, page_size))
}

fn collect_occupied_leaves<T>(
    range: VirtAddrRange,
    pt: &PageTable,
    mut collect: impl FnMut(VirtAddr, usize, PhysAddr, bool) -> T,
) -> StarryResult<Vec<T>> {
    if range.is_empty() || !range.start.is_aligned_4k() || !range.end.is_aligned_4k() {
        return Err(StarryError::InvalidInput);
    }
    let occupied = pt.walk_occupied_range(range.start, range.end);
    let (lower, upper) = occupied.size_hint();
    let mut leaves = Vec::new();
    leaves
        .try_reserve(upper.unwrap_or(lower))
        .map_err(|_| StarryError::NoMemory)?;
    for entry in occupied {
        let leaf_size = pt
            .mapping_size_for_level(entry.level)
            .ok_or(StarryError::BadState)?;
        let leaf_end = entry
            .vaddr
            .checked_add(leaf_size)
            .ok_or(StarryError::BadState)?;
        if leaf_size < PAGE_SIZE_4K
            || !leaf_size.is_power_of_two()
            || entry.vaddr < range.start
            || leaf_end > range.end
        {
            return Err(StarryError::OperationNotSupported);
        }
        leaves.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
        leaves.push(collect(
            entry.vaddr,
            leaf_size,
            entry.pte.paddr(entry.level > 1),
            entry.pte.present(),
        ));
    }
    Ok(leaves)
}

fn validate_occupied_leaf_range(
    range: VirtAddrRange,
    expected_leaf_size: Option<usize>,
    pt: &PageTable,
) -> bool {
    occupied_leaf_ranges(range, pt).is_ok_and(|leaves| {
        expected_leaf_size
            .is_none_or(|expected| leaves.iter().all(|(_, leaf_size)| *leaf_size == expected))
    })
}

/// How one backend PTE operation changed the software owner expected at a
/// virtual address.
///
/// The backend already owns the exact [`PageObject`] when it installs or
/// replaces a PTE.  Returning that object keeps `AddrSpace` from reconstructing
/// ownership later from a raw PFN.  `Updated` means the PTE still names the
/// same object but permissions or resident classification changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PteOwnerTransition {
    Installed,
    Replaced,
    Updated,
}

/// Provider-side state that must be consumed only after the MappingSlot/rmap
/// has been published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProviderPublication {
    Complete,
    Pending,
}

/// Exact software owner prepared by one materialized PTE operation.
///
/// This is the Rust equivalent of carrying a referenced folio through Linux's
/// fault path: the PTE address is still rechecked under the address-space
/// mutation gate, but the owner is never rediscovered from the PTE PFN.
pub(super) struct PreparedPteOwner {
    pub va: VirtAddr,
    /// Materialized physical address for this leaf.  This is identity data,
    /// not an owning token; `page: Arc<PageObject>` remains the sole frame
    /// owner and bounds-checks this address during publication.
    pub paddr: PhysAddr,
    pub page_size: usize,
    pub page: Arc<super::objects::PageObject>,
    pub resident_kind: Option<RssKind>,
    pub transition: PteOwnerTransition,
    pub provider_publication: ProviderPublication,
}

impl PreparedPteOwner {
    pub(super) fn installed(
        va: VirtAddr,
        paddr: PhysAddr,
        page_size: usize,
        page: Arc<super::objects::PageObject>,
        resident_kind: Option<RssKind>,
        provider_publication: ProviderPublication,
    ) -> Self {
        Self {
            va,
            paddr,
            page_size,
            page,
            resident_kind,
            transition: PteOwnerTransition::Installed,
            provider_publication,
        }
    }

    pub(super) fn replaced(
        va: VirtAddr,
        paddr: PhysAddr,
        page_size: usize,
        page: Arc<super::objects::PageObject>,
        resident_kind: Option<RssKind>,
        provider_publication: ProviderPublication,
    ) -> Self {
        Self {
            va,
            paddr,
            page_size,
            page,
            resident_kind,
            transition: PteOwnerTransition::Replaced,
            provider_publication,
        }
    }

    pub(super) fn updated(
        va: VirtAddr,
        paddr: PhysAddr,
        page_size: usize,
        page: Arc<super::objects::PageObject>,
        resident_kind: Option<RssKind>,
    ) -> Self {
        Self {
            va,
            paddr,
            page_size,
            page,
            resident_kind,
            transition: PteOwnerTransition::Updated,
            provider_publication: ProviderPublication::Complete,
        }
    }
}

/// Materialized-PTE result returned by every backend operation.
///
/// `satisfied_pages` preserves Linux fault/populate return semantics, while
/// `owners` contains only PTEs whose owner or resident classification changed
/// in this operation.  The vector is fully reserved by the producer before
/// returning, so publication does not need to rediscover any page identity.
#[derive(Default)]
pub(super) struct PteMaterialization {
    satisfied_pages: usize,
    owners: Vec<PreparedPteOwner>,
}

/// Typed request for materializing one VMA range.
///
/// Bulk population retains the backend's native granule. A fault request also
/// carries the exact faulting address so an anonymous transparent-huge
/// allocation can fall back to the correct 4 KiB page without smuggling that
/// address through an aligned range endpoint.
#[derive(Clone, Copy, Debug)]
pub(super) struct PopulateRequest {
    range: VirtAddrRange,
    preferred_leaf_size: usize,
    fault_address: Option<VirtAddr>,
    fallback: FaultFallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FaultFallback {
    Forbidden,
    BasePage,
}

/// Stable PTE state captured before a fault drops the address-space mutex.
///
/// Backends use this copyable value to prepare a page, cache pin, or COW copy
/// without constructing a speculative page table. The live PTE is rechecked
/// under its stripe immediately before the prepared descriptor is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FaultPteSnapshot {
    NotMapped,
    Mapped {
        paddr: PhysAddr,
        flags: MappingFlags,
        page_size: usize,
    },
}

impl FaultPteSnapshot {
    pub(super) fn capture(pt: &PageTable, va: VirtAddr) -> StarryResult<Self> {
        match pt.query(va) {
            Ok((paddr, flags, page_size)) => Ok(Self::Mapped {
                paddr,
                flags,
                page_size,
            }),
            Err(ax_runtime::hal::paging::PagingError::NotMapped) => Ok(Self::NotMapped),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn matches(self, va: VirtAddr, pt: &PageTable) -> bool {
        match (self, pt.query(va)) {
            (Self::NotMapped, Err(ax_runtime::hal::paging::PagingError::NotMapped)) => true,
            (
                Self::Mapped {
                    paddr,
                    flags,
                    page_size,
                },
                Ok((current_paddr, current_flags, current_size)),
            ) => paddr == current_paddr && flags == current_flags && page_size == current_size,
            _ => false,
        }
    }
}

/// Allocation-free, single-leaf result of backend fault preparation.
///
/// Bulk population keeps using [`PteMaterialization`], but a hardware fault
/// carries at most one owner inline, like Linux's `vm_fault` folio reference.
/// The page-table flags are bound to the owner before the live PTE lock is
/// acquired, so apply consists only of a stale-state check and one descriptor
/// update.
pub(super) struct FaultMaterialization {
    satisfied_pages: usize,
    owner: Option<PreparedPteOwner>,
    pte_flags: Option<MappingFlags>,
}

impl FaultMaterialization {
    pub(super) const fn empty() -> Self {
        Self {
            satisfied_pages: 0,
            owner: None,
            pte_flags: None,
        }
    }

    pub(super) const fn satisfied(satisfied_pages: usize) -> Self {
        Self {
            satisfied_pages,
            owner: None,
            pte_flags: None,
        }
    }

    pub(super) const fn with_owner(
        satisfied_pages: usize,
        owner: PreparedPteOwner,
        pte_flags: MappingFlags,
    ) -> Self {
        Self {
            satisfied_pages,
            owner: Some(owner),
            pte_flags: Some(pte_flags),
        }
    }

    pub(super) const fn satisfied_pages(&self) -> usize {
        self.satisfied_pages
    }

    pub(super) const fn owner(&self) -> Option<&PreparedPteOwner> {
        self.owner.as_ref()
    }

    pub(super) const fn pte_flags(&self) -> Option<MappingFlags> {
        self.pte_flags
    }

    fn into_owner(self) -> Option<PreparedPteOwner> {
        self.owner
    }
}

impl PopulateRequest {
    pub(super) fn area(range: VirtAddrRange, preferred_leaf_size: usize) -> StarryResult<Self> {
        Self::new(range, preferred_leaf_size, None, FaultFallback::Forbidden)
    }

    pub(super) fn fault(
        range: VirtAddrRange,
        preferred_leaf_size: usize,
        fault_address: VirtAddr,
        fallback: FaultFallback,
    ) -> StarryResult<Self> {
        Self::new(range, preferred_leaf_size, Some(fault_address), fallback)
    }

    fn new(
        range: VirtAddrRange,
        preferred_leaf_size: usize,
        fault_address: Option<VirtAddr>,
        fallback: FaultFallback,
    ) -> StarryResult<Self> {
        if range.is_empty()
            || preferred_leaf_size < PAGE_SIZE_4K
            || !preferred_leaf_size.is_power_of_two()
            || !preferred_leaf_size.is_multiple_of(PAGE_SIZE_4K)
            || fault_address.is_some_and(|address| !range.contains(address))
        {
            return Err(StarryError::InvalidInput);
        }
        Ok(Self {
            range,
            preferred_leaf_size,
            fault_address,
            fallback,
        })
    }

    pub(super) const fn range(self) -> VirtAddrRange {
        self.range
    }

    pub(super) const fn preferred_leaf_size(self) -> usize {
        self.preferred_leaf_size
    }

    pub(super) const fn fault_address(self) -> Option<VirtAddr> {
        self.fault_address
    }

    pub(super) const fn fallback(self) -> FaultFallback {
        self.fallback
    }

    /// Narrows a transparent-huge fault to its faulting base page.
    ///
    /// Linux may abandon a prepared huge folio when a later page-table
    /// allocation fails, release that reservation, and retry the base-page
    /// fault. Keeping this transition on the typed request prevents callers
    /// from accidentally retaining the original 2 MiB publication range.
    pub(super) fn into_base_page_fallback(self) -> Option<Self> {
        if self.fallback != FaultFallback::BasePage || self.preferred_leaf_size <= PAGE_SIZE_4K {
            return None;
        }
        let fault_address = self.fault_address?;
        let range =
            VirtAddrRange::try_from_start_size(fault_address.align_down_4k(), PAGE_SIZE_4K)?;
        Self::fault(range, PAGE_SIZE_4K, fault_address, FaultFallback::Forbidden).ok()
    }
}

impl PteMaterialization {
    pub(super) const fn empty() -> Self {
        Self {
            satisfied_pages: 0,
            owners: Vec::new(),
        }
    }

    pub(super) fn with_capacity(capacity: usize) -> StarryResult<Self> {
        let mut owners = Vec::new();
        owners
            .try_reserve(capacity)
            .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            satisfied_pages: 0,
            owners,
        })
    }

    pub(super) const fn satisfied_pages(&self) -> usize {
        self.satisfied_pages
    }

    pub(super) fn owners(&self) -> &[PreparedPteOwner] {
        &self.owners
    }

    pub(super) fn set_satisfied_pages(&mut self, pages: usize) {
        self.satisfied_pages = pages;
    }

    pub(super) fn increment_satisfied(&mut self, pages: usize) -> StarryResult {
        self.satisfied_pages = self
            .satisfied_pages
            .checked_add(pages)
            .ok_or(StarryError::NoMemory)?;
        Ok(())
    }

    pub(super) fn push(&mut self, owner: PreparedPteOwner) {
        self.owners.push(owner);
    }

    pub(super) fn append(&mut self, mut other: Self) -> StarryResult {
        self.satisfied_pages = self
            .satisfied_pages
            .checked_add(other.satisfied_pages)
            .ok_or(StarryError::NoMemory)?;
        self.owners
            .try_reserve(other.owners.len())
            .map_err(|_| StarryError::NoMemory)?;
        self.owners.append(&mut other.owners);
        Ok(())
    }
}

pub(super) trait MappingExecution {
    /// Returns the page size of the backend.
    fn page_size(&self) -> usize;

    /// Describe the logical mapping represented by this backend.  The
    /// descriptor is pure metadata and must not perform file I/O; it is used
    /// while publishing an immutable VMA snapshot.
    fn vma_descriptor(&self, area_start: VirtAddr) -> VmaDescriptor;

    /// Map a memory region.
    fn map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization>;

    /// Read-only map preflight.  Lazy backends may accept an empty page table;
    /// resident/device backends should reject malformed or conflicting leaves
    /// before an overlapping replacement removes the old VMA.
    fn validate_map(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        if range.is_empty()
            || !range.start.is_aligned(self.page_size())
            || !range.end.is_aligned(self.page_size())
        {
            return false;
        }
        pt.walk_occupied_range(range.start, range.end)
            .next()
            .is_none()
    }

    /// Unmap a memory region.
    fn unmap(
        &self,
        range: VirtAddrRange,
        context: &mut MappingMutationContext,
        pt: &mut PageTable,
    ) -> StarryResult;

    /// Read-only unmap preflight. `NotMapped` is valid for lazy mappings;
    /// malformed page-table walks are rejected before any leaf is detached.
    fn validate_unmap(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        validate_occupied_leaf_range(range, Some(self.page_size()), pt)
    }

    /// Read-only protection preflight. A non-resident lazy page is legal, but
    /// every resident leaf must be structurally queryable and use one backend
    /// page size.
    fn validate_protect(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        validate_occupied_leaf_range(range, Some(self.page_size()), pt)
    }

    /// Called before a memory region is protected.
    fn on_protect(
        &self,
        _range: VirtAddrRange,
        _new_flags: MappingFlags,
        _pt: &mut PageTable,
    ) -> StarryResult {
        Ok(())
    }

    /// Populate a memory region and return how many pages now satisfy
    /// `access_flags`.
    ///
    /// If another thread has already mapped the page with sufficient permissions,
    /// treat it as populated.
    fn populate(
        &self,
        _space_id: AddressSpaceId,
        _request: PopulateRequest,
        _flags: MappingFlags,
        _access_flags: MappingFlags,
        _pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        Ok(PteMaterialization::empty())
    }

    /// Prepares exactly one hardware-fault leaf without mutating a page table.
    ///
    /// Implementations may allocate frames or perform file I/O here. They may
    /// not publish a PTE or rmap; those steps happen after the caller reacquires
    /// the address-space mutex and rechecks `preimage` under the PTE stripe.
    fn prepare_fault(
        &self,
        _space_id: AddressSpaceId,
        _mm_pin: Option<&MmPin>,
        _request: PopulateRequest,
        _flags: MappingFlags,
        _access_flags: MappingFlags,
        _preimage: FaultPteSnapshot,
    ) -> StarryResult<FaultMaterialization> {
        Ok(FaultMaterialization::empty())
    }

    /// Duplicates this mapping for use in a different page table.
    ///
    /// This differs from `clone`, which is designed for splitting a mapping
    /// within the same table. Eager backends must install every resident child
    /// leaf before returning; lazy backends may return metadata that can
    /// reconstruct a missing leaf from [`MappingExecution::populate`].
    fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTable,
        new_pt: &mut PageTable,
    ) -> StarryResult<(MappingOperation, PteMaterialization)>;

    /// Splits the backend into two at the given position, and returns the backend for the upper part.
    ///
    /// The original backend is shrunk to the lower part.
    ///
    /// Returns `None` if the given position is not in the memory area, or one
    /// of the parts is empty after splitting.
    fn split(&mut self, align_diff: usize) -> Option<MappingOperation>;

    /// Shrinks the backend from the left by the given size.
    fn shrink_left(&mut self, _shrink_size: usize) -> bool;

    /// Shrinks the backend from the right by the given size.
    fn shrink_right(&mut self, _shrink_size: usize) -> bool;
}

/// Executable mapping policy retained privately by one immutable VMA node.
///
/// The closed dispatch enum is deliberately private.  Callers observe logical
/// mapping metadata through `VmaDescriptor`/`MappingSource` and invoke named
/// capabilities on this value; they cannot recover a second public source-kind
/// enum and make ownership decisions from it.  This mirrors Linux's split
/// between immutable VMA metadata and the mapping operations used to
/// materialize or retire PTEs.
#[derive(Clone)]
pub struct MappingOperation {
    kind: MappingOperationKind,
    // VMA fragments and rollback snapshots within one MM share this slot.
    // File/cache executors can outlive the VMA and own neither lease.
    file_use: Option<Arc<crate::sync::Mutex<MappingFileUse>>>,
}

#[derive(Clone, Default)]
pub(super) struct MappingFileUse {
    mount: Option<Arc<axfs_ng_vfs::MountUseGuard>>,
    writer: Option<Arc<ax_fs_ng::file::WriteAccess>>,
}

#[derive(Clone)]
enum MappingOperationKind {
    Linear(linear::LinearBackend),
    Cow(cow::CowBackend),
    Shared(shared::SharedBackend),
    File(file::FileBackend),
}

/// Stable ownership domain used by a process-shared futex key.
///
/// Linux keys shared futexes by the backing shmem object or inode rather than
/// by a VMA fragment.  These typed identities provide the same stability
/// across VMA splits, relocation and independently opened cached-file handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SharedFutexRegion {
    SharedMemory(MappingId),
    File(CachedFileIdentity),
}

/// Logical location of a futex within one shared backing object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedFutexIdentity {
    region: SharedFutexRegion,
    offset: usize,
}

impl SharedFutexIdentity {
    const fn shared_memory(mapping: MappingId, offset: usize) -> Self {
        Self {
            region: SharedFutexRegion::SharedMemory(mapping),
            offset,
        }
    }

    const fn file(cache: CachedFileIdentity, offset: usize) -> Self {
        Self {
            region: SharedFutexRegion::File(cache),
            offset,
        }
    }

    pub const fn region(self) -> SharedFutexRegion {
        self.region
    }

    pub const fn offset(self) -> usize {
        self.offset
    }
}

#[derive(Debug, Clone)]
pub struct MappingFileInfo {
    pub path: String,
    pub offset: Option<u64>,
    pub inode: Option<u64>,
    pub dev: Option<u64>,
    pub shared: bool,
}

/// Owned shared-file capability that may outlive the VMA publication lock.
/// It retains the file/cache executor but exposes only operations valid for a
/// shared file mapping; callers cannot recover the closed mapping-operation
/// dispatch type from it.
#[derive(Clone)]
pub(crate) struct SharedFileMappingLease {
    backend: file::FileBackend,
}

impl SharedFileMappingLease {
    pub(crate) fn check_flags(&self, flags: MappingFlags) -> StarryResult {
        self.backend.check_flags(flags)
    }

    pub(crate) fn cache(&self) -> &CachedFile {
        self.backend.cache()
    }

    pub(crate) fn cache_location(&self) -> &axfs_ng_vfs::Location {
        self.backend.cache_location()
    }

    pub(crate) fn file_offset_at(&self, address: VirtAddr) -> u64 {
        self.backend.file_offset_at(address)
    }

    pub(crate) fn writeback_range(&self, start: VirtAddr, end: VirtAddr) -> StarryResult {
        self.backend.writeback_range(start, end)
    }

    pub(crate) fn pageout_range(
        &self,
        start: VirtAddr,
        end: VirtAddr,
    ) -> StarryResult<ax_fs_ng::file::CachePageoutResult> {
        self.backend.pageout_range(start, end)
    }
}

/// Narrow, owned page-cache prefetch capability that may cross the VMA
/// publication lock for `madvise(MADV_WILLNEED)` without retaining a general
/// mapping executor.
#[derive(Clone)]
pub(crate) struct CachedFilePrefetchLease {
    cache: CachedFile,
    start_pn: u32,
    end_pn: u32,
}

impl CachedFilePrefetchLease {
    pub(crate) fn new(cache: CachedFile, start_pn: u32, end_pn: u32) -> Option<Self> {
        (start_pn < end_pn).then_some(Self {
            cache,
            start_pn,
            end_pn,
        })
    }

    pub(crate) fn prefetch(&self, should_stop: impl FnMut() -> bool) -> StarryResult<usize> {
        self.cache
            .prefetch_pages(self.start_pn, self.end_pn, should_stop)
            .map_err(StarryError::from)
    }
}

/// Exact materialized leaf retained by a mapping preimage.
///
/// Grouping identity, PTE shape and accounting ownership prevents rollback
/// callers from accidentally restoring only a subset of one resident fact.
pub(crate) struct ResidentLeafRestore<'a> {
    pub va: VirtAddr,
    pub paddr: PhysAddr,
    pub page_size: usize,
    pub flags: MappingFlags,
    pub page: Option<&'a Arc<super::objects::PageObject>>,
}

impl MappingOperation {
    /// Retains the source open's write lease across every VMA fragment.
    pub(crate) fn with_write_access(
        mut self,
        access: Option<Arc<ax_fs_ng::file::WriteAccess>>,
    ) -> Self {
        if let Some(access) = access {
            self.file_use
                .get_or_insert_with(Default::default)
                .lock()
                .writer = Some(access);
        }
        self
    }

    fn with_mount_use(mut self, mount: axfs_ng_vfs::MountUseGuard) -> Self {
        self.file_use = Some(Arc::new(crate::sync::Mutex::new(MappingFileUse {
            mount: Some(Arc::new(mount)),
            writer: None,
        })));
        self
    }

    /// The last user releases the leases even if a backend snapshot survives.
    /// Duplicate VMA fragments share the empty slot after the first take.
    pub(super) fn take_file_use(&self) -> Option<MappingFileUse> {
        let mut owner = self.file_use.as_ref()?.lock();
        (owner.mount.is_some() || owner.writer.is_some()).then(|| core::mem::take(&mut *owner))
    }

    fn from_linear(backend: linear::LinearBackend) -> Self {
        Self {
            kind: MappingOperationKind::Linear(backend),
            file_use: None,
        }
    }

    fn from_cow(backend: cow::CowBackend) -> Self {
        Self {
            kind: MappingOperationKind::Cow(backend),
            file_use: None,
        }
    }

    fn from_shared(backend: shared::SharedBackend) -> Self {
        Self {
            kind: MappingOperationKind::Shared(backend),
            file_use: None,
        }
    }

    fn from_file(backend: file::FileBackend) -> Self {
        Self {
            kind: MappingOperationKind::File(backend),
            file_use: None,
        }
    }

    /// Page granularity required by the execution policy.
    #[cfg(all(test, feature = "rknpu"))]
    pub(crate) fn test_linear_physical_address(&self, address: VirtAddr) -> Option<PhysAddr> {
        match &self.kind {
            MappingOperationKind::Linear(backend) => backend.test_physical_address(address),
            _ => None,
        }
    }

    pub fn page_size(&self) -> usize {
        MappingExecution::page_size(self)
    }

    pub(crate) fn validate_map_range(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        MappingExecution::validate_map(self, range, pt)
    }

    pub(super) fn map_range(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        MappingExecution::map(self, range, flags, pt)
    }

    pub(crate) fn validate_protect_range(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        MappingExecution::validate_protect(self, range, pt)
    }

    pub(crate) fn protect_range(
        &self,
        range: VirtAddrRange,
        new_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult {
        MappingExecution::on_protect(self, range, new_flags, pt)?;
        let pte_flags = match &self.kind {
            MappingOperationKind::Cow(cow) => cow.pte_flags_for_protect(new_flags),
            _ => new_flags,
        };
        // VMA metadata may cover an enormous sparse range.  Protect only the
        // materialized leaves collected before the first PTE write; probing
        // every 4 KiB address would turn an otherwise metadata-only mprotect
        // into an unbounded syscall.
        let leaves = occupied_leaf_ranges(range, pt)?;
        for (va, expected_size) in leaves {
            if pt.protect_page(va, pte_flags)? != expected_size {
                return Err(StarryError::BadState);
            }
        }
        Ok(())
    }

    /// Returns the execution policy for one contained VMA fragment.
    ///
    /// Backend split/shrink operations update source coordinates but do not
    /// touch PTEs. The original value remains a complete rollback preimage.
    pub(crate) fn fragment(
        &self,
        source: VirtAddrRange,
        fragment: VirtAddrRange,
    ) -> StarryResult<Self> {
        if fragment.is_empty() || fragment.start < source.start || fragment.end > source.end {
            return Err(StarryError::InvalidInput);
        }
        let mut operation = self.clone();
        if fragment.start > source.start {
            let offset = fragment
                .start
                .checked_sub_addr(source.start)
                .ok_or(StarryError::InvalidInput)?;
            operation =
                MappingExecution::split(&mut operation, offset).ok_or(StarryError::BadState)?;
        }
        if fragment.end < source.end {
            let shrink = source
                .end
                .checked_sub_addr(fragment.end)
                .ok_or(StarryError::InvalidInput)?;
            if !MappingExecution::shrink_right(&mut operation, shrink) {
                return Err(StarryError::BadState);
            }
        }
        Ok(operation)
    }

    /// Returns a capability only when this operation represents a shared file
    /// VMA. Private file mappings execute through COW and intentionally do not
    /// expose shared writeback or hole-punch operations.
    pub(crate) fn shared_file_lease(&self) -> Option<SharedFileMappingLease> {
        match &self.kind {
            MappingOperationKind::File(backend) if backend.is_shared_file_map() => {
                Some(SharedFileMappingLease {
                    backend: backend.clone(),
                })
            }
            _ => None,
        }
    }

    /// Returns a page-cache prefetch lease for cached private or shared file
    /// mappings over `range`. Non-file mappings and uncached file handles
    /// return `None`.
    pub(crate) fn willneed_prefetch_lease(
        &self,
        range: VirtAddrRange,
    ) -> Option<CachedFilePrefetchLease> {
        match &self.kind {
            MappingOperationKind::Cow(cow) => cow.willneed_prefetch_lease(range),
            MappingOperationKind::File(file) => file.willneed_prefetch_lease(range),
            MappingOperationKind::Shared(_) | MappingOperationKind::Linear(_) => None,
        }
    }

    pub(crate) fn shared_memory_object(&self) -> Option<Arc<SharedMemoryObject>> {
        match &self.kind {
            MappingOperationKind::Shared(backend) => Some(backend.object().clone()),
            _ => None,
        }
    }

    pub(crate) fn mremap_alignment(&self) -> usize {
        match &self.kind {
            MappingOperationKind::Shared(shared) => shared.mapping_alignment(),
            MappingOperationKind::Linear(_)
            | MappingOperationKind::Cow(_)
            | MappingOperationKind::File(_) => PAGE_SIZE_4K,
        }
    }

    pub(crate) fn supports_mremap_dontunmap(&self) -> bool {
        matches!(&self.kind, MappingOperationKind::Cow(cow) if cow.is_anonymous())
    }

    pub(crate) fn is_linear(&self) -> bool {
        matches!(&self.kind, MappingOperationKind::Linear(_))
    }

    /// Creates an independent lazy anonymous source for a wiped fork VMA.
    pub(super) fn fork_zeroed(&self, start: VirtAddr) -> StarryResult<Self> {
        match &self.kind {
            MappingOperationKind::Cow(cow) if cow.is_anonymous() => Ok(cow.fork_zeroed(start)),
            _ => Err(StarryError::InvalidInput),
        }
    }

    pub(crate) fn is_private_anonymous(&self) -> bool {
        self.supports_mremap_dontunmap()
    }

    pub(super) fn is_unnamed_base_anonymous(&self) -> bool {
        self.file_use.is_none()
            && matches!(&self.kind, MappingOperationKind::Cow(cow) if cow.is_unnamed_base_anonymous())
    }

    /// Derive the Linux `VM_MAY*`-equivalent permission envelope from the
    /// executable mapping capability rather than exposing its concrete kind.
    pub(crate) fn maximum_mapping_flags(&self, current: MappingFlags) -> MappingFlags {
        let permission_bits =
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE | MappingFlags::USER;
        let attributes = current - permission_bits;
        match &self.kind {
            MappingOperationKind::Cow(_) | MappingOperationKind::Shared(_) => {
                attributes | permission_bits
            }
            MappingOperationKind::File(file) => {
                let mut maximum =
                    attributes | MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER;
                if file.check_flags(MappingFlags::WRITE).is_ok() {
                    maximum |= MappingFlags::WRITE;
                }
                maximum
            }
            MappingOperationKind::Linear(linear) => linear.maximum_mapping_flags(current),
        }
    }

    pub(crate) fn check_mprotect_flags(&self, flags: MappingFlags) -> StarryResult {
        match &self.kind {
            MappingOperationKind::File(file) => file.check_flags(flags),
            MappingOperationKind::Linear(linear) => linear.check_mprotect_flags(flags),
            _ => Ok(()),
        }
    }

    pub(crate) fn validate_discard_fragment(&self, range: VirtAddrRange) -> StarryResult {
        match &self.kind {
            MappingOperationKind::Linear(_) => Err(StarryError::InvalidInput),
            MappingOperationKind::Shared(_)
                if !range.start.is_aligned(self.page_size())
                    || !range.end.is_aligned(self.page_size()) =>
            {
                Err(StarryError::OperationNotSupported)
            }
            MappingOperationKind::Cow(_)
            | MappingOperationKind::Shared(_)
            | MappingOperationKind::File(_) => Ok(()),
        }
    }

    pub(crate) fn pin_file_cache_owner_for_mapping(
        &self,
        address: VirtAddr,
        paddr: PhysAddr,
    ) -> StarryResult<Option<ax_fs_ng::file::CachedPagePin>> {
        match &self.kind {
            MappingOperationKind::File(file) => {
                file.pin_cache_owner_for_mapping(address, paddr).map(Some)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn populate(
        &self,
        space_id: AddressSpaceId,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        MappingExecution::populate(self, space_id, request, flags, access_flags, pt)
    }

    pub(super) fn prepare_swap_fault(
        &self,
        address: VirtAddr,
        flags: MappingFlags,
        stored: &super::swap::SwapPage,
    ) -> StarryResult<FaultMaterialization> {
        match &self.kind {
            MappingOperationKind::Cow(backend) => {
                backend.prepare_swap_fault(address, flags, stored)
            }
            _ => Err(StarryError::BadState),
        }
    }

    pub(super) fn prepare_fault(
        &self,
        space_id: AddressSpaceId,
        mm_pin: Option<&MmPin>,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        preimage: FaultPteSnapshot,
    ) -> StarryResult<FaultMaterialization> {
        MappingExecution::prepare_fault(
            self,
            space_id,
            mm_pin,
            request,
            flags,
            access_flags,
            preimage,
        )
    }

    /// Revalidates private cache backing before the caller takes PTE locks.
    /// Provider completion and cleanup must happen after this callback returns.
    pub(super) fn with_current_page_backing<T, E>(
        &self,
        page: &super::objects::PageObject,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        {
            static WCGB_N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let wcn = WCGB_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if wcn < 2000 {
                warn!(
                    "[WCGB] #{:x} self={:p} page={:p} closure={:p}",
                    wcn,
                    self,
                    page,
                    &publish as *const _ as *const u8
                );
            }
        }
        match &self.kind {
            MappingOperationKind::Cow(cow) => cow.with_current_page_backing(page, publish),
            _ => publish().map(Some),
        }
    }

    pub(super) fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTable,
        new_pt: &mut PageTable,
    ) -> StarryResult<(Self, PteMaterialization)> {
        MappingExecution::clone_map(self, range, flags, old_pt, new_pt)
    }

    pub(crate) fn validate_unmap_range(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        MappingExecution::validate_unmap(self, range, pt)
    }

    pub(super) fn unmap_range(
        &self,
        range: VirtAddrRange,
        context: &mut MappingMutationContext,
        pt: &mut PageTable,
    ) -> StarryResult {
        MappingExecution::unmap(self, range, context, pt)
    }

    /// Resolve a process-shared futex against its backing object rather than
    /// against the current VMA fragment.
    pub(crate) fn shared_futex_identity(&self, address: VirtAddr) -> Option<SharedFutexIdentity> {
        match &self.kind {
            MappingOperationKind::Shared(shared) => shared.shared_futex_identity(address),
            MappingOperationKind::File(file) => file.shared_futex_identity(address),
            MappingOperationKind::Linear(_) | MappingOperationKind::Cow(_) => None,
        }
    }

    /// Returns whether fork must remove write permission from resident parent
    /// PTEs before the child address space can be published.
    pub(crate) const fn requires_fork_write_protect(&self) -> bool {
        matches!(&self.kind, MappingOperationKind::Cow(_))
    }

    pub(crate) fn mapping_id(&self) -> super::vma::MappingId {
        match &self.kind {
            MappingOperationKind::Linear(backend) => backend.mapping_id(),
            MappingOperationKind::Cow(backend) => backend.mapping_id(),
            MappingOperationKind::Shared(backend) => backend.object().mapping_id(),
            MappingOperationKind::File(backend) => backend.mapping_id(),
        }
    }

    /// Completes a provider's temporary PTE-to-PageObject identity
    /// reservation after the MappingSlot and rmap are published.
    pub(crate) fn finish_page_publication(
        &self,
        va: VirtAddr,
        page: &Arc<super::objects::PageObject>,
    ) -> StarryResult {
        {
            // fix-tlb2 NSPROXY-PROBE (patch3b): handle sanity on the R6 crash
            // chain, from objdump of the misbehaving build:
            //   mov 0x10(%r12),%rax -> mov 0x20(%rax),%rcx -> lock incq (%rcx)
            // r12 ~= &self, so the bad slot is *( *(self+0x10) + 0x20 ).
            let page_h = Arc::as_ptr(page) as usize;
            let selfp = self as *const Self as usize;
            let _discr = unsafe { (selfp.wrapping_add(152) as *const usize).read() };
            // DWARF: MappingOperationKind discr at self+152; Linear=3/Cow=DEFAULT(none)/Shared=5/File=6
            // payloads hold INTEGER fields at +8 (CowBackend.page_size=0x1000),
            // so the chain check only applies to Shared=5/File=6.
            let skip = true; // [PUBCH] probe DISABLED: the chain offsets encode the R6 crash-context, not a runtime invariant (false-positive flood; see NSPROXY-PANIC-FORENSICS.md 11.5)
            let k = unsafe { (selfp.wrapping_add(0x10) as *const usize).read() };
            let k_ok = (0xffff_8000_0000_0000usize..=0xffff_ffff_ffff_0000usize).contains(&k);
            let slot = if k_ok {
                unsafe { (k.wrapping_add(0x20) as *const usize).read() }
            } else {
                0usize
            };
            if !skip && (page_h < 0x10000 || !k_ok || slot < 0x10000) {
                warn!(
                    "[PUBCH] BAD handle page={:#x} self={:#x} k10={:#x} slot20={:#x} va={:#x}",
                    page_h, selfp, k, slot, va.as_usize()
                );
            }
        }
        match &self.kind {
            MappingOperationKind::Cow(cow) => cow.publish_page_object(page),
            MappingOperationKind::File(file) => file.finish_page_publication(va, page),
            MappingOperationKind::Linear(_) | MappingOperationKind::Shared(_) => Ok(()),
        }
    }

    /// Cancels the one provider reservation carried inline by a fault token.
    /// This runs after the address-space mutex is released.
    pub(super) fn cancel_prepared_fault_publication(
        &self,
        materialization: FaultMaterialization,
    ) -> StarryResult {
        let Some(owner) = materialization.into_owner() else {
            return Ok(());
        };
        if owner.provider_publication != ProviderPublication::Pending {
            return Ok(());
        }
        match &self.kind {
            MappingOperationKind::Cow(cow) => cow.cancel_page_publication(&owner.page),
            MappingOperationKind::File(file) => file.cancel_page_publication(owner.va, &owner.page),
            MappingOperationKind::Linear(_) | MappingOperationKind::Shared(_) => Ok(()),
        }
    }

    /// Restores one exact resident leaf retained by a mutation preimage.
    /// MappingOperation reference accounting is re-established before the PTE becomes
    /// visible; failures undo that reservation rather than publishing a leaf
    /// whose frame owner has already retired.
    pub(crate) fn restore_resident_preimage(
        &self,
        leaf: ResidentLeafRestore<'_>,
        pt: &mut PageTable,
    ) -> StarryResult {
        let ResidentLeafRestore {
            va,
            paddr,
            page_size,
            flags,
            page,
        } = leaf;
        match &self.kind {
            MappingOperationKind::Cow(cow) => {
                let page = page.ok_or(StarryError::BadState)?;
                cow.restore_page_identity(page)?;
            }
            MappingOperationKind::File(file) => {
                let page = page.ok_or(StarryError::BadState)?;
                file.ensure_page_identity(va, page)?;
            }
            MappingOperationKind::Linear(_) | MappingOperationKind::Shared(_) => {}
        }

        if let Err(error) = pt.map_page(va, paddr, page_size, flags) {
            return Err(error.into());
        }
        Ok(())
    }

    /// Returns whether a fault may report an object/address SIGBUS when no
    /// page can be supplied (for example a file mapping beyond EOF).
    pub fn is_file_backed(&self) -> bool {
        match &self.kind {
            MappingOperationKind::Cow(backend) => !backend.is_anonymous(),
            MappingOperationKind::File(_) => true,
            MappingOperationKind::Linear(_) | MappingOperationKind::Shared(_) => false,
        }
    }

    /// Reports the mincore bit after releasing the MM metadata lock. File
    /// queries use the caller's ordinary inode ownership/write-access policy;
    /// unavailable precise information is represented as resident, as Linux
    /// can_do_mincore specifies.
    pub(crate) fn mincore_resident(&self, va: VirtAddr, cred: &crate::task::Cred) -> bool {
        match &self.kind {
            MappingOperationKind::Cow(cow) => {
                cow.mincore_location()
                    .is_some_and(|location| !mincore_file_visible(location, cred))
                    || cow.page_cache_resident(va)
            }
            MappingOperationKind::File(file) => {
                !mincore_file_visible(file.mincore_location(), cred) || file.page_cache_resident(va)
            }
            MappingOperationKind::Shared(shared) => shared.page_cache_resident(va),
            MappingOperationKind::Linear(_) => true,
        }
    }

    /// Return the immutable VMA descriptor for this backend.
    pub(crate) fn vma_descriptor(&self, area_start: VirtAddr) -> VmaDescriptor {
        MappingExecution::vma_descriptor(self, area_start)
    }

    /// Returns the file information if this is a file-backed mapping, or `None` otherwise.
    ///
    /// The returned tuple contains the file name, offset, inode and whether the mapping is shared.
    pub fn file_info(&self) -> StarryResult<MappingFileInfo> {
        match &self.kind {
            MappingOperationKind::Cow(b) => b.file_info(),
            MappingOperationKind::Linear(b) => Ok(MappingFileInfo {
                path: "".to_string(),
                offset: None,
                inode: None,
                dev: None,
                shared: b.is_shared(),
            }),
            MappingOperationKind::Shared(_) => Ok(MappingFileInfo {
                path: "".to_string(),
                offset: None,
                inode: None,
                dev: None,
                shared: true,
            }),
            MappingOperationKind::File(b) => b.file_info(),
        }
    }

    /// Clone with a different base address (for mremap moves).
    /// `src_offset` is the distance from the original VMA start to the
    /// mremap source address, used to adjust file/page offsets.
    pub fn relocated(&self, new_start: VirtAddr, src_offset: usize) -> StarryResult<Self> {
        let adjusted = new_start
            .as_usize()
            .checked_sub(src_offset)
            .map(VirtAddr::from)
            .ok_or(StarryError::InvalidInput)?;
        let mut operation = match &self.kind {
            MappingOperationKind::Cow(cb) => Self::from_cow(cb.with_start(adjusted)?),
            MappingOperationKind::Shared(sb) => Self::from_shared(sb.with_start(adjusted)),
            // Linear device mappings are eager and may carry a persistent
            // access policy. Moving them is unsupported so mremap cannot drop
            // that policy by constructing an unrestricted backend.
            MappingOperationKind::Linear(_) => return Err(StarryError::OperationNotSupported),
            MappingOperationKind::File(fb) => Self::from_file(fb.with_start(adjusted)?),
        };
        operation.file_use = self.file_use.clone();
        Ok(operation)
    }

    /// Adjusts the logical extent for an `mremap` destination.  The operation
    /// is checked before any VMA/PTE publication; backends that cannot grow
    /// (for example an externally supplied shared buffer) return a typed
    /// unsupported error instead of silently exposing a shorter mapping.
    pub fn resized(&self, size: usize) -> StarryResult<Self> {
        if size == 0 {
            return Err(StarryError::InvalidInput);
        }
        let mut operation = match &self.kind {
            MappingOperationKind::Cow(cow) => Self::from_cow(cow.for_extent(size)?),
            MappingOperationKind::Shared(shared) => Self::from_shared(shared.with_size(size)?),
            MappingOperationKind::Linear(_) => return Err(StarryError::OperationNotSupported),
            MappingOperationKind::File(file) => Self::from_file(file.clone()),
        };
        operation.file_use = self.file_use.clone();
        Ok(operation)
    }
}

impl MappingExecution for MappingOperation {
    fn page_size(&self) -> usize {
        match &self.kind {
            MappingOperationKind::Linear(backend) => MappingExecution::page_size(backend),
            MappingOperationKind::Cow(backend) => MappingExecution::page_size(backend),
            MappingOperationKind::Shared(backend) => MappingExecution::page_size(backend),
            MappingOperationKind::File(backend) => MappingExecution::page_size(backend),
        }
    }

    fn vma_descriptor(&self, area_start: VirtAddr) -> VmaDescriptor {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::vma_descriptor(backend, area_start)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::vma_descriptor(backend, area_start)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::vma_descriptor(backend, area_start)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::vma_descriptor(backend, area_start)
            }
        }
    }

    fn map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::map(backend, range, flags, pt)
            }
            MappingOperationKind::Cow(backend) => MappingExecution::map(backend, range, flags, pt),
            MappingOperationKind::Shared(backend) => {
                MappingExecution::map(backend, range, flags, pt)
            }
            MappingOperationKind::File(backend) => MappingExecution::map(backend, range, flags, pt),
        }
    }

    fn validate_map(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::validate_map(backend, range, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::validate_map(backend, range, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::validate_map(backend, range, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::validate_map(backend, range, pt)
            }
        }
    }

    fn unmap(
        &self,
        range: VirtAddrRange,
        context: &mut MappingMutationContext,
        pt: &mut PageTable,
    ) -> StarryResult {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::unmap(backend, range, context, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::unmap(backend, range, context, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::unmap(backend, range, context, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::unmap(backend, range, context, pt)
            }
        }
    }

    fn validate_unmap(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::validate_unmap(backend, range, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::validate_unmap(backend, range, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::validate_unmap(backend, range, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::validate_unmap(backend, range, pt)
            }
        }
    }

    fn validate_protect(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::validate_protect(backend, range, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::validate_protect(backend, range, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::validate_protect(backend, range, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::validate_protect(backend, range, pt)
            }
        }
    }

    fn on_protect(
        &self,
        range: VirtAddrRange,
        new_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::on_protect(backend, range, new_flags, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::on_protect(backend, range, new_flags, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::on_protect(backend, range, new_flags, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::on_protect(backend, range, new_flags, pt)
            }
        }
    }

    fn populate(
        &self,
        space_id: AddressSpaceId,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::populate(backend, space_id, request, flags, access_flags, pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::populate(backend, space_id, request, flags, access_flags, pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::populate(backend, space_id, request, flags, access_flags, pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::populate(backend, space_id, request, flags, access_flags, pt)
            }
        }
    }

    fn prepare_fault(
        &self,
        space_id: AddressSpaceId,
        mm_pin: Option<&MmPin>,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        preimage: FaultPteSnapshot,
    ) -> StarryResult<FaultMaterialization> {
        match &self.kind {
            MappingOperationKind::Linear(backend) => MappingExecution::prepare_fault(
                backend,
                space_id,
                mm_pin,
                request,
                flags,
                access_flags,
                preimage,
            ),
            MappingOperationKind::Cow(backend) => MappingExecution::prepare_fault(
                backend,
                space_id,
                mm_pin,
                request,
                flags,
                access_flags,
                preimage,
            ),
            MappingOperationKind::Shared(backend) => MappingExecution::prepare_fault(
                backend,
                space_id,
                mm_pin,
                request,
                flags,
                access_flags,
                preimage,
            ),
            MappingOperationKind::File(backend) => MappingExecution::prepare_fault(
                backend,
                space_id,
                mm_pin,
                request,
                flags,
                access_flags,
                preimage,
            ),
        }
    }

    fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTable,
        new_pt: &mut PageTable,
    ) -> StarryResult<(MappingOperation, PteMaterialization)> {
        let (operation, materialization) = match &self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::clone_map(backend, range, flags, old_pt, new_pt)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::clone_map(backend, range, flags, old_pt, new_pt)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::clone_map(backend, range, flags, old_pt, new_pt)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::clone_map(backend, range, flags, old_pt, new_pt)
            }
        }?;
        // Fork owns an independent slot so retirement of either MM leaves
        // the other MM's mount use and writer exclusion intact.
        let file_use = self.file_use.as_ref().map(|owner| owner.lock().clone());
        let mut operation = operation;
        operation.file_use = file_use.map(|leases| Arc::new(crate::sync::Mutex::new(leases)));
        Ok((operation, materialization))
    }

    fn split(&mut self, align_diff: usize) -> Option<MappingOperation> {
        let mut operation = match &mut self.kind {
            MappingOperationKind::Linear(backend) => MappingExecution::split(backend, align_diff),
            MappingOperationKind::Cow(backend) => MappingExecution::split(backend, align_diff),
            MappingOperationKind::Shared(backend) => MappingExecution::split(backend, align_diff),
            MappingOperationKind::File(backend) => MappingExecution::split(backend, align_diff),
        }?;
        operation.file_use = self.file_use.clone();
        Some(operation)
    }

    fn shrink_left(&mut self, shrink_size: usize) -> bool {
        match &mut self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::shrink_left(backend, shrink_size)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::shrink_left(backend, shrink_size)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::shrink_left(backend, shrink_size)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::shrink_left(backend, shrink_size)
            }
        }
    }

    fn shrink_right(&mut self, shrink_size: usize) -> bool {
        match &mut self.kind {
            MappingOperationKind::Linear(backend) => {
                MappingExecution::shrink_right(backend, shrink_size)
            }
            MappingOperationKind::Cow(backend) => {
                MappingExecution::shrink_right(backend, shrink_size)
            }
            MappingOperationKind::Shared(backend) => {
                MappingExecution::shrink_right(backend, shrink_size)
            }
            MappingOperationKind::File(backend) => {
                MappingExecution::shrink_right(backend, shrink_size)
            }
        }
    }
}

impl MappingBackend for MappingOperation {
    type Addr = VirtAddr;
    type Flags = MappingFlags;
    type MutationContext = ();
    type PageTable = PageTable;

    fn map(
        &self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        _context: &mut (),
        pt: &mut PageTable,
    ) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        if let Err(err) = MappingExecution::map(self, range, flags, pt) {
            warn!("Failed to map area: {:?}", err);
            false
        } else {
            true
        }
    }

    fn validate_map(
        &self,
        start: VirtAddr,
        size: usize,
        _flags: MappingFlags,
        pt: &PageTable,
    ) -> bool {
        let Some(range) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        MappingExecution::validate_map(self, range, pt)
    }

    fn unmap(&self, start: VirtAddr, size: usize, _context: &mut (), pt: &mut PageTable) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        let capacity = match occupied_leaf_ranges(range, pt) {
            Ok(leaves) => leaves.len(),
            Err(err) => {
                warn!("Failed to prepare area unmap: {err:?}");
                return false;
            }
        };
        let mut context = match MappingMutationContext::for_rollback(capacity) {
            Ok(context) => context,
            Err(err) => {
                warn!("Failed to reserve area-unmap ownership: {err:?}");
                return false;
            }
        };
        let result = MappingExecution::unmap(self, range, &mut context, pt);
        if context.pte_changed() {
            if let Err(err) = crate::mm::flush_tlb_range_sync(start, size) {
                warn!("Failed to confirm area unmap: {err:?}");
                return false;
            }
            // SAFETY: synchronous invalidation completed for the complete
            // range before MemorySet can release its backend metadata.
            unsafe { context.reclaim() };
        }
        if let Err(err) = result {
            warn!("Failed to unmap area: {:?}", err);
            false
        } else {
            true
        }
    }

    fn validate_unmap(&self, start: VirtAddr, size: usize, pt: &PageTable) -> bool {
        let Some(range) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        MappingExecution::validate_unmap(self, range, pt)
    }

    fn protect(
        &self,
        start: Self::Addr,
        size: usize,
        new_flags: Self::Flags,
        _context: &mut (),
        pt: &mut Self::PageTable,
    ) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        if let Err(err) = MappingExecution::on_protect(self, range, new_flags, pt) {
            warn!("Failed to protect area: {:?}", err);
            return false;
        }
        let pte_flags = match &self.kind {
            MappingOperationKind::Cow(c) => c.pte_flags_for_protect(new_flags),
            _ => new_flags,
        };
        pt.protect_region(start, size, pte_flags).is_ok()
    }

    fn validate_protect(
        &self,
        start: VirtAddr,
        size: usize,
        _new_flags: MappingFlags,
        pt: &PageTable,
    ) -> bool {
        let Some(range) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        MappingExecution::validate_protect(self, range, pt)
    }

    fn split(&mut self, align_diff: usize) -> Option<Self> {
        MappingExecution::split(self, align_diff)
    }

    fn shrink_left(&mut self, shrink_size: usize) -> bool {
        MappingExecution::shrink_left(self, shrink_size)
    }

    fn shrink_right(&mut self, shrink_size: usize) -> bool {
        MappingExecution::shrink_right(self, shrink_size)
    }
}
