#![cfg(not(target_os = "none"))]

mod mocks;

use mocks::{MappingFlags, *};
use page_table_generic::*;

const PAGE_SIZE: usize = 0x1000;
const ROOT_ENTRY_SIZE: usize = 1 << 39;
const SV39_ROOT_BLOCK_SIZE: usize = 1 << 30;
#[cfg(feature = "copy-from")]
const KERNEL_SPACE_BASE: usize = 0xffff_8000_0000_0000;
#[cfg(feature = "copy-from")]
const KERNEL_IMAGE_BASE: usize = 0xffff_ffff_8000_0000;

#[derive(Debug, Clone, Copy)]
struct T4kL3RootBlocks;

impl TableMeta for T4kL3RootBlocks {
    type P = PteImpl;

    const PAGE_SIZE: usize = PAGE_SIZE;
    const LEVEL_BITS: &[usize] = &[9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}
}

fn map_page<A: FrameAllocator>(page_table: &mut PageTable<T4kL4, A>, vaddr: usize, paddr: usize) {
    page_table
        .map_page(
            VirtAddr::from_usize(vaddr),
            PhysAddr::from_usize(paddr),
            0x1000,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
        )
        .unwrap();
}

#[cfg(feature = "copy-from")]
#[test]
fn copies_canonical_high_root_entries() {
    const KERNEL_BASE: usize = 0xffff_8000_0000_0000;
    const KERNEL_PAGE: usize = KERNEL_BASE + 0x20_0000;
    const PHYS_PAGE: usize = 0x40_0000;

    let mut source = PageTable::<T4kL4, Fram4k>::new(Fram4k).unwrap();
    let mut target = PageTable::<T4kL4, Fram4k>::new(Fram4k).unwrap();
    map_page(&mut source, KERNEL_PAGE, PHYS_PAGE);

    unsafe {
        target.share_root_entries_from(&source, VirtAddr::from_usize(KERNEL_BASE), ROOT_ENTRY_SIZE)
    }
    .unwrap();

    assert_eq!(
        target.translate_phys(VirtAddr::from_usize(KERNEL_PAGE)),
        Ok(PhysAddr::from_usize(PHYS_PAGE))
    );
}

#[cfg(feature = "copy-from")]
#[test]
fn copied_root_entries_remain_shared_and_borrowed() {
    const FIRST_PAGE: usize = 0x20_0000;
    const SECOND_PAGE: usize = FIRST_PAGE + PAGE_SIZE;

    let allocator = TrackedFram4k::new();
    let mut source = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    map_page(&mut source, FIRST_PAGE, 0x40_0000);
    let source_frames = allocator.allocated_count();

    {
        let mut target = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
        unsafe {
            target.share_root_entries_from(&source, VirtAddr::from_usize(0), ROOT_ENTRY_SIZE)
        }
        .unwrap();

        assert_eq!(allocator.allocated_count(), source_frames + 1);

        map_page(&mut source, SECOND_PAGE, 0x80_0000);
        assert_eq!(
            target.translate_phys(VirtAddr::from_usize(SECOND_PAGE)),
            Ok(PhysAddr::from_usize(0x80_0000))
        );
    }

    assert_eq!(allocator.allocated_count(), source_frames);
    assert_eq!(
        source.translate_phys(VirtAddr::from_usize(SECOND_PAGE)),
        Ok(PhysAddr::from_usize(0x80_0000))
    );
}

#[cfg(feature = "copy-from")]
#[test]
fn detaching_borrower_reclaims_only_its_owned_root() {
    const FIRST_PAGE: usize = 0x20_0000;
    const SECOND_PAGE: usize = FIRST_PAGE + PAGE_SIZE;

    let allocator = TrackedFram4k::new();
    let mut source = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    map_page(&mut source, FIRST_PAGE, 0x40_0000);
    let source_frames = allocator.allocated_count();

    let mut target = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    unsafe { target.share_root_entries_from(&source, VirtAddr::from_usize(0), ROOT_ENTRY_SIZE) }
        .unwrap();
    assert_eq!(allocator.allocated_count(), source_frames + 1);

    let mut detached = Vec::new();
    // SAFETY: this test owns `target` exclusively and never installs its root
    // in hardware. Reclaiming the returned tokens is therefore immediately
    // safe and must not touch the root entries borrowed from `source`.
    unsafe {
        target.detach(|token| detached.push(token));
    }
    assert_eq!(detached.len(), 1, "only the target root is owned");
    for token in detached {
        token.reclaim();
    }
    assert_eq!(allocator.allocated_count(), source_frames);

    map_page(&mut source, SECOND_PAGE, 0x80_0000);
    assert_eq!(
        source.translate_phys(VirtAddr::from_usize(SECOND_PAGE)),
        Ok(PhysAddr::from_usize(0x80_0000))
    );
}

#[test]
fn detaching_owner_reclaims_leaf_tables_and_root() {
    let allocator = TrackedFram4k::new();
    let mut table = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    map_page(&mut table, 0x20_0000, 0x40_0000);
    map_page(&mut table, 0x40_0000, 0x80_0000);
    let owned_frames = allocator.allocated_count();
    assert!(owned_frames >= 4);

    let mut detached = Vec::new();
    // SAFETY: no other user can access this table and it was never installed
    // in hardware, so each detached frame can be reclaimed immediately.
    unsafe { table.detach(|token| detached.push(token)) };
    assert_eq!(detached.len(), owned_frames);
    for token in detached {
        token.reclaim();
    }
    assert_eq!(allocator.allocated_count(), 0);
}

#[cfg(feature = "copy-from")]
#[test]
fn preallocated_root_entry_survives_empty_unmap_and_later_publication() {
    const FIRST_PAGE: usize = 0x20_0000;
    const SECOND_PAGE: usize = 0x40_0000;

    let allocator = TrackedFram4k::new();
    let mut source = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    source
        .preallocate_shared_root_entries(VirtAddr::from_usize(0), ROOT_ENTRY_SIZE)
        .unwrap();

    let mut target = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    unsafe { target.share_root_entries_from(&source, VirtAddr::from_usize(0), ROOT_ENTRY_SIZE) }
        .unwrap();

    map_page(&mut source, FIRST_PAGE, 0x40_0000);
    assert_eq!(
        target.translate_phys(VirtAddr::from_usize(FIRST_PAGE)),
        Ok(PhysAddr::from_usize(0x40_0000))
    );

    source.unmap_page(VirtAddr::from_usize(FIRST_PAGE)).unwrap();
    map_page(&mut source, SECOND_PAGE, 0x80_0000);
    assert_eq!(
        target.translate_phys(VirtAddr::from_usize(SECOND_PAGE)),
        Ok(PhysAddr::from_usize(0x80_0000))
    );
}

#[cfg(feature = "copy-from")]
#[test]
fn preallocated_root_entry_splits_existing_root_block() {
    const REPLACED_PAGE: usize = 0x20_0000;
    const ROOT_BLOCK_PADDR: usize = 0x4000_0000;
    const REPLACEMENT_PADDR: usize = 0x9000_0000;

    let allocator = TrackedFram4k::new();
    let mut source = PageTable::<T4kL3RootBlocks, TrackedFram4k>::new(allocator).unwrap();
    source
        .map_linear_pages(
            VirtAddr::from_usize(0),
            PhysAddr::from_usize(ROOT_BLOCK_PADDR),
            SV39_ROOT_BLOCK_SIZE,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
            true,
        )
        .unwrap();
    assert_eq!(
        source.query(VirtAddr::from_usize(REPLACED_PAGE)).unwrap().2,
        SV39_ROOT_BLOCK_SIZE
    );

    let start = VirtAddr::from_usize(0);
    assert!(
        !source
            .shares_root_tables(&source, start, SV39_ROOT_BLOCK_SIZE)
            .unwrap()
    );

    source
        .preallocate_shared_root_entries(VirtAddr::from_usize(0), SV39_ROOT_BLOCK_SIZE)
        .unwrap();
    let (split_paddr, split_config, split_size) =
        source.query(VirtAddr::from_usize(REPLACED_PAGE)).unwrap();
    assert_eq!(
        split_paddr,
        PhysAddr::from_usize(ROOT_BLOCK_PADDR + REPLACED_PAGE)
    );
    assert_eq!(split_config, MappingFlags::READ | MappingFlags::WRITE);
    assert_eq!(split_size, 0x20_0000);

    let mut target = PageTable::<T4kL3RootBlocks, TrackedFram4k>::new(allocator).unwrap();
    unsafe {
        target.share_root_entries_from(&source, VirtAddr::from_usize(0), SV39_ROOT_BLOCK_SIZE)
    }
    .unwrap();

    assert!(
        source
            .shares_root_tables(&target, start, SV39_ROOT_BLOCK_SIZE)
            .unwrap()
    );
    assert!(
        !source
            .shares_root_tables(&target, start, SV39_ROOT_BLOCK_SIZE + PAGE_SIZE)
            .unwrap()
    );

    source
        .unmap_page(VirtAddr::from_usize(REPLACED_PAGE))
        .unwrap();
    source
        .map_page(
            VirtAddr::from_usize(REPLACED_PAGE),
            PhysAddr::from_usize(REPLACEMENT_PADDR),
            PAGE_SIZE,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
        )
        .unwrap();
    assert_eq!(
        target.translate_phys(VirtAddr::from_usize(REPLACED_PAGE)),
        Ok(PhysAddr::from_usize(REPLACEMENT_PADDR))
    );
}

#[cfg(feature = "copy-from")]
#[test]
fn cloned_missing_root_entries_preserve_boot_only_kernel_mappings() {
    const DIRECT_PAGE: usize = KERNEL_SPACE_BASE + 0x20_0000;
    const KERNEL_IMAGE_PAGE: usize = KERNEL_IMAGE_BASE + 0x40_0000;

    let allocator = TrackedFram4k::new();
    let mut boot = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    map_page(&mut boot, DIRECT_PAGE, 0x20_0000);
    map_page(&mut boot, KERNEL_IMAGE_PAGE, 0x40_0000);

    let mut managed = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    map_page(&mut managed, DIRECT_PAGE, 0x20_0000);
    managed
        .clone_missing_root_entries_from(
            &boot,
            VirtAddr::from_usize(KERNEL_SPACE_BASE),
            usize::MAX - KERNEL_SPACE_BASE,
        )
        .unwrap();
    drop(boot);

    let mut user = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    unsafe {
        user.share_root_entries_from(
            &managed,
            VirtAddr::from_usize(KERNEL_SPACE_BASE),
            usize::MAX - KERNEL_SPACE_BASE,
        )
    }
    .unwrap();

    assert_eq!(
        user.translate_phys(VirtAddr::from_usize(KERNEL_IMAGE_PAGE)),
        Ok(PhysAddr::from_usize(0x40_0000))
    );
}

#[test]
fn cloned_root_entries_preserve_non_present_leaves() {
    const PAGE: usize = 0x20_0000;
    const PHYS_PAGE: usize = 0x40_0000;

    let allocator = TrackedFram4k::new();
    let mut source = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    source
        .map_page(
            VirtAddr::from_usize(PAGE),
            PhysAddr::from_usize(PHYS_PAGE),
            0x1000,
            MappingFlags::empty().into(),
        )
        .unwrap();

    let mut target = PageTable::<T4kL4, TrackedFram4k>::new(allocator).unwrap();
    target
        .clone_missing_root_entries_from(&source, VirtAddr::from_usize(0), ROOT_ENTRY_SIZE)
        .unwrap();
    target
        .protect_page(VirtAddr::from_usize(PAGE), MappingFlags::READ.into())
        .unwrap();

    assert_eq!(
        target.query(VirtAddr::from_usize(PAGE)).unwrap().0,
        PhysAddr::from_usize(PHYS_PAGE)
    );
}

#[derive(Clone, Copy, Debug)]
struct BoundedPte(PteImpl);

impl BoundedPte {
    const MAX_PADDR: usize = 1 << 59;
}

impl PageTableEntry for BoundedPte {
    type PteConfig = PteConfig;

    fn new_page(paddr: PhysAddr, config: Self::PteConfig, is_huge: bool) -> Self {
        Self(PteImpl::new_page(paddr, config, is_huge))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self(PteImpl::new_table(paddr))
    }

    fn paddr(&self, is_dir: bool) -> PhysAddr {
        self.0.paddr(is_dir)
    }

    fn validate_paddr(&self, is_dir: bool) -> PagingResult {
        if self.0.paddr(is_dir).as_usize() >= Self::MAX_PADDR {
            Err(PagingError::address_overflow(
                "bounded test physical address",
            ))
        } else {
            Ok(())
        }
    }

    fn requires_break_before_make(&self, replacement: &Self, is_dir: bool) -> bool {
        self.0.requires_break_before_make(&replacement.0, is_dir)
    }

    fn config(&self, is_dir: bool) -> Self::PteConfig {
        self.0.config(is_dir)
    }

    fn present(&self) -> bool {
        self.0.present()
    }

    fn huge(&self, is_dir: bool) -> bool {
        self.0.huge(is_dir)
    }

    fn unused(&self) -> bool {
        self.0.unused()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

#[derive(Debug, Clone, Copy)]
struct BoundedMeta;

impl TableMeta for BoundedMeta {
    type P = BoundedPte;

    const PAGE_SIZE: usize = PAGE_SIZE;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}
}

#[test]
fn copying_unrepresentable_source_entries_reports_address_overflow() {
    type Table = PageTable<BoundedMeta, Fram4k>;
    let bad = PhysAddr::from_usize(BoundedPte::MAX_PADDR);

    let mut leaf_source = Table::new(Fram4k).unwrap();
    leaf_source
        .map_page(0.into(), bad, PAGE_SIZE, MappingFlags::READ.into())
        .unwrap();
    let mut block_source = Table::new(Fram4k).unwrap();
    block_source
        .map_page(
            0.into(),
            bad,
            SV39_ROOT_BLOCK_SIZE,
            MappingFlags::READ.into(),
        )
        .unwrap();

    for source in [&leaf_source, &block_source] {
        let mut target = Table::new(Fram4k).unwrap();
        assert!(matches!(
            target.copy_missing_leaves_from(source, 0.into(), PAGE_SIZE),
            Err(PagingError::AddressOverflow { .. })
        ));
        assert!(target.query(0.into()).is_err());
    }
}

#[test]
fn partial_block_copy_preserves_existing_leaves_and_source() {
    let mut source = PageTable::<T4kL3RootBlocks, Fram4k>::new(Fram4k).unwrap();
    source
        .map_linear_pages(
            0.into(),
            0x4000_0000.into(),
            SV39_ROOT_BLOCK_SIZE,
            MappingFlags::READ.into(),
            true,
        )
        .unwrap();
    let mut target = PageTable::<T4kL3RootBlocks, Fram4k>::new(Fram4k).unwrap();
    let old = PAGE_SIZE.into();
    let missing = (2 * PAGE_SIZE).into();
    let flags = MappingFlags::READ | MappingFlags::WRITE;
    target
        .map_page(old, 0x80_0000.into(), PAGE_SIZE, flags.into())
        .unwrap();
    target
        .copy_missing_leaves_from(&source, old, PAGE_SIZE * 2)
        .unwrap();

    let (pa, attrs, _) = target.query(old).unwrap();
    assert_eq!(pa, 0x80_0000.into());
    assert_eq!(attrs, flags);
    let (pa, attrs, size) = target.query(missing).unwrap();
    assert_eq!(pa, 0x4000_2000.into());
    assert_eq!(attrs, MappingFlags::READ);
    assert_eq!(size, PAGE_SIZE);
    assert!(target.query(0.into()).is_err());
    assert!(target.query((3 * PAGE_SIZE).into()).is_err());
    assert_eq!(source.query(missing).unwrap().2, SV39_ROOT_BLOCK_SIZE);
}

#[derive(Clone, Copy)]
struct LimitedFrames {
    frames: TrackedFram4k,
    limit: usize,
}

impl FrameAllocator for LimitedFrames {
    fn alloc_frame(&self) -> Option<PhysAddr> {
        if self.frames.allocated_count() >= self.limit {
            return None;
        }
        self.frames.alloc_frame()
    }

    fn dealloc_frame(&self, frame: PhysAddr) {
        self.frames.dealloc_frame(frame);
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8 {
        self.frames.phys_to_virt(paddr)
    }
}

#[derive(Clone, Copy)]
struct CopyMeta;

thread_local! {
    static FLUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl TableMeta for CopyMeta {
    type P = PteImpl;
    const PAGE_SIZE: usize = PAGE_SIZE;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(addr: Option<VirtAddr>) {
        if addr.is_none() {
            FLUSHES.set(FLUSHES.get() + 1);
        }
    }
}

#[test]
fn copy_rejects_a_wrapped_root_window_before_publishing_its_prefix() {
    type Table = PageTable<CopyMeta, Fram4k>;
    let mut source = Table::new(Fram4k).unwrap();
    let mut target = Table::new(Fram4k).unwrap();
    for page in [0, ROOT_ENTRY_SIZE] {
        source
            .map_page(
                page.into(),
                0x40_0000.into(),
                PAGE_SIZE,
                MappingFlags::READ.into(),
            )
            .unwrap();
    }
    FLUSHES.set(0);
    let bytes = (1usize << 48) + PAGE_SIZE;
    for copy in [
        Table::clone_missing_root_entries_from,
        Table::copy_missing_leaves_from,
    ] {
        assert!(matches!(
            copy(&mut target, &source, 0.into(), bytes),
            Err(PagingError::InvalidRange { .. })
        ));
        assert!(target.query(0.into()).is_err());
        assert_eq!(FLUSHES.get(), 0);
    }
}

#[cfg(feature = "copy-from")]
#[test]
fn an_overlapping_borrow_rejects_the_whole_copy_before_the_first_write() {
    type Table = PageTable<CopyMeta, Fram4k>;
    let mut source = Table::new(Fram4k).unwrap();
    let mut target = Table::new(Fram4k).unwrap();
    let flags = MappingFlags::READ.into();
    source
        .map_page(0.into(), 0x40_0000.into(), PAGE_SIZE, flags)
        .unwrap();
    source
        .map_page(ROOT_ENTRY_SIZE.into(), 0x80_0000.into(), PAGE_SIZE, flags)
        .unwrap();
    // SAFETY: source outlives target. Neither table mutates the shared
    // second root. The copy entry points must reject an overlapping range.
    unsafe { target.share_root_entries_from(&source, ROOT_ENTRY_SIZE.into(), ROOT_ENTRY_SIZE) }
        .unwrap();
    FLUSHES.set(0);
    for copy in [
        Table::clone_missing_root_entries_from,
        Table::copy_missing_leaves_from,
    ] {
        assert!(matches!(
            copy(&mut target, &source, 0.into(), ROOT_ENTRY_SIZE + PAGE_SIZE),
            Err(PagingError::InvalidRange { .. })
        ));
        assert!(target.query(0.into()).is_err());
        assert_eq!(
            target.translate_phys(ROOT_ENTRY_SIZE.into()),
            Ok(0x80_0000.into())
        );
        assert_eq!(FLUSHES.get(), 0);
    }
}

#[test]
fn failed_root_clone_flushes_the_installed_prefix() {
    // The first empty root needs three child frames.
    check_partial_copy(
        ROOT_ENTRY_SIZE,
        2 * ROOT_ENTRY_SIZE,
        3,
        PageTable::clone_missing_root_entries_from,
    );
}

#[test]
fn failed_leaf_merge_flushes_changes_under_an_existing_root() {
    // The first leaf goes into an already attached table. The next 1 GiB
    // branch needs two new frames under that same root.
    check_partial_copy(1 << 30, PAGE_SIZE, 0, PageTable::copy_missing_leaves_from);
}

type CopyTable = PageTable<CopyMeta, LimitedFrames>;

fn check_partial_copy(
    second: usize,
    old: usize,
    installed: usize,
    copy: impl Fn(
        &mut CopyTable,
        &PageTableRef<CopyMeta, LimitedFrames>,
        VirtAddr,
        usize,
    ) -> PagingResult,
) {
    let source_frames = TrackedFram4k::new();
    let mut source = CopyTable::new(LimitedFrames {
        frames: source_frames,
        limit: usize::MAX,
    })
    .unwrap();
    let read = MappingFlags::READ.into();
    source
        .map_page(0.into(), 0x20_0000.into(), PAGE_SIZE, read)
        .unwrap();
    source
        .map_page(second.into(), 0x40_0000.into(), PAGE_SIZE, read)
        .unwrap();
    let source_count = source_frames.allocated_count();

    let frames = TrackedFram4k::new();
    // One existing four-level path, the copied prefix and just one frame
    // for the next subtree. Allocation must fail before that subtree links.
    let mut target = CopyTable::new(LimitedFrames {
        frames,
        limit: 4 + installed + 1,
    })
    .unwrap();
    target
        .map_page(old.into(), 0x60_0000.into(), PAGE_SIZE, read)
        .unwrap();
    let before = frames.allocated_count();
    FLUSHES.set(0);
    assert_eq!(
        copy(&mut target, &source, 0.into(), second + PAGE_SIZE),
        Err(PagingError::NoMemory)
    );
    assert_eq!(target.translate_phys(0.into()), Ok(0x20_0000.into()));
    assert_eq!(target.translate_phys(old.into()), Ok(0x60_0000.into()));
    assert!(target.query(second.into()).is_err());
    assert_eq!(frames.allocated_count(), before + installed);
    assert_eq!(FLUSHES.get(), 1);

    // Retry with only the temporary subtree changing. No visible writes.
    FLUSHES.set(0);
    assert_eq!(
        copy(&mut target, &source, 0.into(), second + PAGE_SIZE),
        Err(PagingError::NoMemory)
    );
    assert_eq!(FLUSHES.get(), 0);
    drop(target);
    assert_eq!(frames.allocated_count(), 0);
    assert_eq!(source_frames.allocated_count(), source_count);
    assert_eq!(source.translate_phys(0.into()), Ok(0x20_0000.into()));
    assert_eq!(source.translate_phys(second.into()), Ok(0x40_0000.into()));
    drop(source);
    assert_eq!(source_frames.allocated_count(), 0);
}
