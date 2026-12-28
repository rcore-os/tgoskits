//! Page table manipulation.

use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
#[doc(no_inline)]
pub use ax_cpu::paging::MappingFlags;
pub use ax_cpu::{PhysAddr, VirtAddr};
core::cfg_select! {
    all(target_arch = "aarch64", feature = "hv") => {
        type CpuPagingMeta = ax_cpu::paging::El2PagingMeta;
    }
    target_arch = "aarch64" => {
        type CpuPagingMeta = ax_cpu::paging::ArchPagingMeta;
    }
    _ => {
        pub use ax_cpu::paging::ArchPagingMeta;
    }
}
use ax_memory_addr::PAGE_SIZE_4K;
pub use page_table_generic::{
    FrameAllocator, LeafReplacementError, LeafReplacementScratch, MapConfig, PageTableEntry,
    PageTableOp, PagingError, PagingResult, RevokedLeafExtent, TableMeta,
};

use crate::mem::phys_to_virt;

/// Runtime stage-one metadata with a platform-owned AArch64 whole-leaf domain.
///
/// Ordinary invalidation remains local. Both the pre-make and the publication
/// transaction of a whole-leaf page-table change cover only CPUs in the platform's
/// Inner Shareable domain, and neither acknowledges owner retirement; that still
/// requires runtime shootdown.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub struct ArchPagingMeta;

/// Completes an inner-shareable stage-one invalidation for one whole-leaf phase.
///
/// The break and the publication phase share this domain: the platform either
/// guarantees it, or the transaction is refused before any descriptor changes.
#[cfg(target_arch = "aarch64")]
fn flush_stage_one_domain(vaddr: VirtAddr, page_size: usize) -> PagingResult {
    match ax_plat::mem::stage_one_tlb_domain() {
        ax_plat::mem::StageOneTlbDomain::InnerShareable => {
            let address = (page_size == ArchPagingMeta::PAGE_SIZE).then_some(vaddr);
            #[cfg(feature = "hv")]
            ax_cpu::mmu::El2::flush_tlb_inner_shareable(address);
            #[cfg(not(feature = "hv"))]
            ax_cpu::mmu::El1::flush_tlb_inner_shareable(address);
            Ok(())
        }
        ax_plat::mem::StageOneTlbDomain::Unavailable => {
            Err(PagingError::BreakBeforeMakeDomainUnavailable)
        }
    }
}

#[cfg(target_arch = "aarch64")]
impl TableMeta for ArchPagingMeta {
    type P = <CpuPagingMeta as TableMeta>::P;

    const PAGE_SIZE: usize = CpuPagingMeta::PAGE_SIZE;
    const LEVEL_BITS: &'static [usize] = CpuPagingMeta::LEVEL_BITS;
    const MAX_BLOCK_LEVEL: usize = CpuPagingMeta::MAX_BLOCK_LEVEL;
    const STRICT_ADDRESS_WIDTH: bool = CpuPagingMeta::STRICT_ADDRESS_WIDTH;

    fn canonicalize_vaddr(vaddr: VirtAddr) -> VirtAddr {
        CpuPagingMeta::canonicalize_vaddr(vaddr)
    }

    fn flush(vaddr: Option<VirtAddr>) {
        CpuPagingMeta::flush(vaddr);
    }

    fn flush_batch(vaddrs: &[VirtAddr]) {
        CpuPagingMeta::flush_batch(vaddrs);
    }

    fn flush_leaf_batch(vaddrs: &[VirtAddr]) {
        CpuPagingMeta::flush_leaf_batch(vaddrs);
    }

    fn prepare_break_before_make() -> PagingResult {
        match ax_plat::mem::stage_one_tlb_domain() {
            ax_plat::mem::StageOneTlbDomain::InnerShareable => Ok(()),
            ax_plat::mem::StageOneTlbDomain::Unavailable => {
                Err(PagingError::BreakBeforeMakeDomainUnavailable)
            }
        }
    }

    fn flush_before_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        flush_stage_one_domain(vaddr, page_size)
    }

    fn flush_after_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        flush_stage_one_domain(vaddr, page_size)
    }

    fn complete_replaced_leaf(vaddr: VirtAddr) {
        CpuPagingMeta::complete_replaced_leaf(vaddr);
    }

    fn publish_new_mapping(vaddr: VirtAddr, config: page_table_generic::PteConfigOf<Self>) {
        CpuPagingMeta::publish_new_mapping(vaddr, config);
    }
}

/// Page-table frame allocator backed by the global kernel allocator.
#[derive(Clone, Copy)]
pub struct PagingAllocator;

impl FrameAllocator for PagingAllocator {
    fn alloc_frame(&self) -> Option<PhysAddr> {
        self.alloc_frames(1, PAGE_SIZE_4K)
    }

    fn alloc_frames(&self, num: usize, align: usize) -> Option<PhysAddr> {
        let count = NonZeroUsize::new(num)?;
        // Hardware walks these frames, so the whole range must be physically
        // aligned to its own size; a caller that names no alignment keeps the
        // weakest legal request, one base page. The runtime direct map is
        // page-aligned, so the same byte alignment is also requested for the
        // virtual start that zeroing and PTE writes use.
        let alignment = align.max(PAGE_SIZE_4K);
        let request = PageRequest::contiguous(count, UsageKind::PageTable)
            .with_physical_alignment(alignment)
            .with_virtual_alignment(alignment);
        let pages = global_allocator().allocate_pages(request).ok()?;
        // A contiguous request is served by one real block, which is the only
        // shape `FrameAllocator` can express. The owner drops, and so releases
        // the block, if that ever stops holding.
        let Ok(segment) = pages.into_raw_contiguous() else {
            return None;
        };
        Some(segment.physical_start)
    }

    fn dealloc_frame(&self, paddr: PhysAddr) {
        self.dealloc_frames(paddr, 1, PAGE_SIZE_4K);
    }

    fn dealloc_frames(&self, paddr: PhysAddr, num: usize, _frame_size: usize) {
        let Some(page_count) = NonZeroUsize::new(num) else {
            return;
        };
        // `FrameAllocator` carries only physical addresses, so the raw segment
        // that `alloc_frames` transferred is restored from that address, its
        // permanent direct-map alias and the same requested page count.
        let segment = PageSegment {
            physical_start: paddr,
            virtual_start: phys_to_virt(paddr),
            page_count,
        };
        // SAFETY: `segment` restores exactly the single-block allocation that
        // `alloc_frames` handed out for this range: `paddr` is its physical
        // start, `phys_to_virt` is the frame's permanent direct-map virtual
        // start, and `page_count` is the count of that same request. Page-table
        // frames reach here only through `Frame::deallocate_recursive`,
        // `DetachedPageTableFrame::reclaim` or `DeferredPageTableFrames::reclaim`,
        // whose callers must already have cleared the parent entry and, for the
        // deferred forms, completed stage-1 invalidation, so neither a mapping
        // nor a page-walk reference into the range is left.
        unsafe {
            global_allocator().release_raw_contiguous(segment, UsageKind::PageTable);
        }
    }

    #[inline]
    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8 {
        phys_to_virt(paddr).as_mut_ptr()
    }
}

/// The architecture-specific page table.
pub type PageTable = page_table_generic::PageTable<ArchPagingMeta, PagingAllocator>;
/// A non-owning reference to an architecture-specific page table.
pub type PageTableRef = page_table_generic::PageTableRef<ArchPagingMeta, PagingAllocator>;
/// Detached intermediate table frames awaiting stage-1 TLB confirmation.
pub type DeferredPageTableFrames = page_table_generic::DeferredPageTableFrames<PagingAllocator>;
/// Allocation-free plan for preparing one architecture-specific page-table leaf.
pub type PageTableMapPlan = page_table_generic::PageTableMapPlan<ArchPagingMeta, PagingAllocator>;
/// Move-only, preallocated page-table suffix for one exact leaf.
pub type PageTableMapDeposit =
    page_table_generic::PageTableMapDeposit<ArchPagingMeta, PagingAllocator>;
/// Recoverable apply error that returns an uninstalled [`PageTableMapDeposit`].
pub type PageTableMapApplyError =
    page_table_generic::PageTableMapApplyError<ArchPagingMeta, PagingAllocator>;
/// Immutable identity of one architecture-specific occupied leaf.
pub type PageTableLeafPlan = page_table_generic::PageTableLeafPlan<ArchPagingMeta>;
/// Allocation-free plan for one architecture-specific PTE relocation.
pub type PageTableMovePlan = page_table_generic::PageTableMovePlan<ArchPagingMeta, PagingAllocator>;
/// Move-only ownership of an empty, detached page-table suffix.
pub type PageTablePathDeposit =
    page_table_generic::PageTablePathDeposit<ArchPagingMeta, PagingAllocator>;
/// Recoverable path-publication failure.
pub type PageTablePathApplyError =
    page_table_generic::PageTablePathApplyError<ArchPagingMeta, PagingAllocator>;
/// A pre-zeroed child table bound to one architecture-specific huge leaf.
pub type HugeSplitDeposit = page_table_generic::HugeSplitDeposit<ArchPagingMeta, PagingAllocator>;
/// Recoverable apply error that returns an uninstalled [`HugeSplitDeposit`].
pub type HugeSplitApplyError =
    page_table_generic::HugeSplitApplyError<ArchPagingMeta, PagingAllocator>;
/// Receipt for a child table installed by consuming a [`HugeSplitDeposit`].
pub type InstalledHugeSplit = page_table_generic::InstalledHugeSplit<ArchPagingMeta>;
