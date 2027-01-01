//! Page table manipulation.

use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use ax_lazyinit::LazyLock;
use ax_memory_addr::PAGE_SIZE_4K;
pub use ax_memory_addr::{PhysAddr, VirtAddr};
use ax_plat::{
    arch::{
        paging::{
            StageOneGeometry, stage_one_descriptors as descriptors,
            stage_one_invalidation as invalidation,
        },
        trap::PageFaultFlags,
    },
    mem::phys_to_virt,
};
pub use page_table_generic::{
    FrameAllocator, LeafReplacementError, LeafReplacementScratch, MapConfig, MappingFlags,
    PageTableEntry, PageTableOp, PagingError, PagingResult, RevokedLeafExtent, TableMeta,
};

/// Converts the access requested by a page fault to mapping permissions.
pub fn page_fault_mapping_flags(access_flags: PageFaultFlags) -> MappingFlags {
    let mut required = MappingFlags::empty();
    required.set(
        MappingFlags::READ,
        access_flags.contains(PageFaultFlags::READ),
    );
    required.set(
        MappingFlags::WRITE,
        access_flags.contains(PageFaultFlags::WRITE),
    );
    required.set(
        MappingFlags::EXECUTE,
        access_flags.contains(PageFaultFlags::EXECUTE),
    );
    required.set(
        MappingFlags::USER,
        access_flags.contains(PageFaultFlags::USER),
    );
    required
}

/// Metadata of the stage-one format selected by the image's processor backend.
#[derive(Clone, Copy)]
pub struct ArchPagingMeta;

static GEOMETRY: LazyLock<StageOneGeometry> = LazyLock::new(|| {
    let geometry = descriptors::geometry();
    let levels = geometry.level_bits;
    let page_bits = PAGE_SIZE_4K.trailing_zeros() as usize;
    let entry_bits =
        (PAGE_SIZE_4K / core::mem::size_of::<StageOneEntry>()).trailing_zeros() as usize;
    assert!(
        levels
            .iter()
            .all(|&bits| bits != 0 && bits < usize::BITS as usize)
    );
    assert!(!levels.is_empty() && levels.len() <= 8);
    assert!(levels[1..].iter().all(|&bits| bits <= entry_bits));
    assert!(page_bits + levels.iter().sum::<usize>() <= usize::BITS as usize);
    assert!(geometry.max_block_level <= levels.len());
    geometry
});

impl TableMeta for ArchPagingMeta {
    type P = StageOneEntry;

    const PAGE_SIZE: usize = PAGE_SIZE_4K;

    fn level_bits() -> &'static [usize] {
        GEOMETRY.level_bits
    }

    fn max_block_level() -> usize {
        GEOMETRY.max_block_level
    }

    fn strict_address_width() -> bool {
        GEOMETRY.strict_address_width
    }

    fn canonicalize_vaddr(vaddr: VirtAddr) -> VirtAddr {
        descriptors::canonicalize_vaddr(vaddr)
    }

    fn flush(vaddr: Option<VirtAddr>) {
        invalidation::flush(vaddr);
    }

    fn flush_batch(vaddrs: &[VirtAddr]) {
        invalidation::flush_batch(vaddrs);
    }

    fn flush_leaf_batch(vaddrs: &[VirtAddr]) {
        invalidation::flush_leaf_batch(vaddrs);
    }

    fn prepare_break_before_make() -> PagingResult {
        invalidation::prepare_break_before_make()
    }

    fn flush_before_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        invalidation::flush_before_make(vaddr, page_size)
    }

    fn flush_after_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        invalidation::flush_after_make(vaddr, page_size)
    }

    fn complete_replaced_leaf(vaddr: VirtAddr) {
        invalidation::complete_replaced_leaf(vaddr);
    }

    fn publish_new_mapping(vaddr: VirtAddr) {
        invalidation::publish_new_mapping(vaddr);
    }
}

/// Returns the attributes this build can read back from an encoded leaf.
///
/// Some architectures normalize attributes (for example, x86 encodes DEVICE
/// and UNCACHED identically, and RISC-V without MAE has no cache field). A
/// mapping comparison must use the same round-trip as an actual PTE query.
pub(crate) fn normalized_leaf_flags(flags: MappingFlags, huge: bool) -> MappingFlags {
    StageOneEntry::new_page(PhysAddr::from_usize(0), flags, huge).config(huge)
}

/// One hardware descriptor interpreted only by the linked stage-one backend.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct StageOneEntry(usize);

impl PageTableEntry for StageOneEntry {
    type PteConfig = MappingFlags;

    fn new_page(paddr: PhysAddr, flags: MappingFlags, huge: bool) -> Self {
        Self(descriptors::new_page(paddr, flags, huge))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self(descriptors::new_table(paddr))
    }

    fn paddr(&self, is_dir: bool) -> PhysAddr {
        descriptors::paddr(self.0, is_dir)
    }

    fn validate_paddr(&self, is_dir: bool) -> PagingResult {
        descriptors::validate_paddr(self.0, is_dir)
    }

    fn requires_break_before_make(&self, replacement: &Self, is_dir: bool) -> bool {
        descriptors::requires_break_before_make(self.0, replacement.0, is_dir)
    }

    fn config(&self, is_dir: bool) -> MappingFlags {
        descriptors::config(self.0, is_dir)
    }

    fn present(&self) -> bool {
        descriptors::present(self.0)
    }

    fn huge(&self, is_dir: bool) -> bool {
        descriptors::huge(self.0, is_dir)
    }

    fn unused(&self) -> bool {
        descriptors::unused(self.0)
    }

    fn clear(&mut self) {
        self.0 = 0;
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
