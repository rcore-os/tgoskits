//! TLB flush behavior for range operations.

#![cfg(not(target_os = "none"))]

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use page_table_generic::*;

mod mocks;

use mocks::{Fram4k, MappingFlags, PteConfig, PteImpl, TrackedFram4k};

static FULL_FLUSHES: AtomicUsize = AtomicUsize::new(0);
static ADDRESS_FLUSHES: AtomicUsize = AtomicUsize::new(0);
static FLUSH_TEST_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct CountingMeta;

impl TableMeta for CountingMeta {
    type P = PteImpl;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(vaddr: Option<VirtAddr>) {
        if vaddr.is_some() {
            ADDRESS_FLUSHES.fetch_add(1, Ordering::Relaxed);
        } else {
            FULL_FLUSHES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn map_region_batches_tlb_flushes() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    FULL_FLUSHES.store(0, Ordering::Relaxed);
    ADDRESS_FLUSHES.store(0, Ordering::Relaxed);

    let mut page_table = PageTable::<CountingMeta, Fram4k>::new(Fram4k).unwrap();
    page_table
        .map_region(
            VirtAddr::from_usize(0x20_0000),
            |vaddr| PhysAddr::from_usize(vaddr.as_usize() + 0x20_0000),
            2 * CountingMeta::PAGE_SIZE,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
        )
        .unwrap();

    assert_eq!(ADDRESS_FLUSHES.load(Ordering::Relaxed), 2);
    assert_eq!(FULL_FLUSHES.load(Ordering::Relaxed), 0);

    FULL_FLUSHES.store(0, Ordering::Relaxed);
    ADDRESS_FLUSHES.store(0, Ordering::Relaxed);

    let mut page_table = PageTable::<CountingMeta, Fram4k>::new(Fram4k).unwrap();
    page_table
        .map_region(
            VirtAddr::from_usize(0x40_0000),
            |vaddr| PhysAddr::from_usize(vaddr.as_usize() + 0x20_0000),
            128 * CountingMeta::PAGE_SIZE,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
        )
        .unwrap();

    assert_eq!(ADDRESS_FLUSHES.load(Ordering::Relaxed), 0);
    assert_eq!(FULL_FLUSHES.load(Ordering::Relaxed), 1);
}

static LEAF_COMPLETIONS: AtomicUsize = AtomicUsize::new(0);
static TABLE_COMPLETIONS: AtomicUsize = AtomicUsize::new(0);
static BREAK_BEFORE_MAKE_COMPLETIONS: AtomicUsize = AtomicUsize::new(0);
static REPLACEMENT_COMPLETIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct RoutedMeta;

impl TableMeta for RoutedMeta {
    type P = PteImpl;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}

    fn flush_batch(_vaddrs: &[VirtAddr]) {
        TABLE_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
    }

    fn flush_leaf_batch(vaddrs: &[VirtAddr]) {
        LEAF_COMPLETIONS.fetch_add(vaddrs.len(), Ordering::Relaxed);
    }

    fn flush_before_make(_vaddr: VirtAddr, _page_size: usize) -> page_table_generic::PagingResult {
        BREAK_BEFORE_MAKE_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn complete_replaced_leaf(_vaddr: VirtAddr) {
        REPLACEMENT_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn leaf_updates_and_retained_paths_use_leaf_completion() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    let mut page_table = PageTable::<RoutedMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(0x20_0000);
    let second = first + RoutedMeta::PAGE_SIZE;
    let original = PhysAddr::from_usize(0x40_0000);
    let replacement = PhysAddr::from_usize(0x50_0000);
    let read = MappingFlags::READ.into();

    page_table
        .map_page(first, original, RoutedMeta::PAGE_SIZE, read)
        .unwrap();
    page_table
        .map_page(
            second,
            original + RoutedMeta::PAGE_SIZE,
            RoutedMeta::PAGE_SIZE,
            read,
        )
        .unwrap();
    LEAF_COMPLETIONS.store(0, Ordering::Relaxed);
    TABLE_COMPLETIONS.store(0, Ordering::Relaxed);
    BREAK_BEFORE_MAKE_COMPLETIONS.store(0, Ordering::Relaxed);
    REPLACEMENT_COMPLETIONS.store(0, Ordering::Relaxed);

    page_table.protect_page(first, read).unwrap();
    assert_eq!(BREAK_BEFORE_MAKE_COMPLETIONS.load(Ordering::Relaxed), 0);
    page_table.remap_page(first, original, read).unwrap();
    assert_eq!(BREAK_BEFORE_MAKE_COMPLETIONS.load(Ordering::Relaxed), 0);
    assert_eq!(LEAF_COMPLETIONS.load(Ordering::Relaxed), 2);
    assert_eq!(TABLE_COMPLETIONS.load(Ordering::Relaxed), 0);

    page_table.remap_page(first, replacement, read).unwrap();
    assert_eq!(LEAF_COMPLETIONS.load(Ordering::Relaxed), 2);
    assert_eq!(BREAK_BEFORE_MAKE_COMPLETIONS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACEMENT_COMPLETIONS.load(Ordering::Relaxed), 1);

    page_table.unmap_page(first).unwrap();
    assert_eq!(LEAF_COMPLETIONS.load(Ordering::Relaxed), 3);
    assert_eq!(TABLE_COMPLETIONS.load(Ordering::Relaxed), 0);

    page_table.unmap_page(second).unwrap();
    assert_eq!(LEAF_COMPLETIONS.load(Ordering::Relaxed), 4);
    assert_eq!(TABLE_COMPLETIONS.load(Ordering::Relaxed), 0);
}

#[test]
fn memory_attribute_change_breaks_the_old_mapping_before_make() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    let mut page_table = PageTable::<RoutedMeta, Fram4k>::new(Fram4k).unwrap();
    let address = VirtAddr::from_usize(0x20_0000);
    let physical = PhysAddr::from_usize(0x40_0000);
    page_table
        .map_page(
            address,
            physical,
            RoutedMeta::PAGE_SIZE,
            MappingFlags::READ.into(),
        )
        .unwrap();
    BREAK_BEFORE_MAKE_COMPLETIONS.store(0, Ordering::Relaxed);
    REPLACEMENT_COMPLETIONS.store(0, Ordering::Relaxed);
    LEAF_COMPLETIONS.store(0, Ordering::Relaxed);

    page_table
        .protect_page(
            address,
            (MappingFlags::READ | MappingFlags::UNCACHED).into(),
        )
        .unwrap();

    assert_eq!(BREAK_BEFORE_MAKE_COMPLETIONS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACEMENT_COMPLETIONS.load(Ordering::Relaxed), 1);
    assert_eq!(LEAF_COMPLETIONS.load(Ordering::Relaxed), 0);
    assert_eq!(page_table.query(address).unwrap().0, physical);
}

#[derive(Clone, Copy)]
struct FailedPreMakeMeta;

static FAILED_PRE_MAKE_RESTORES: AtomicUsize = AtomicUsize::new(0);

impl TableMeta for FailedPreMakeMeta {
    type P = PteImpl;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}

    fn flush_before_make(_vaddr: VirtAddr, _page_size: usize) -> PagingResult {
        Err(PagingError::BreakBeforeMakeShootdownFailed)
    }

    fn publish_new_mapping(_vaddr: VirtAddr, _config: PteConfigOf<Self>) {
        FAILED_PRE_MAKE_RESTORES.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn failed_pre_make_sync_republishes_the_old_mapping() {
    let mut page_table = PageTable::<FailedPreMakeMeta, Fram4k>::new(Fram4k).unwrap();
    let address = VirtAddr::from_usize(0x20_0000);
    let original = PhysAddr::from_usize(0x40_0000);
    let read = MappingFlags::READ.into();
    page_table
        .map_page(address, original, FailedPreMakeMeta::PAGE_SIZE, read)
        .unwrap();
    let original_mapping = page_table.query(address).unwrap();
    FAILED_PRE_MAKE_RESTORES.store(0, Ordering::Relaxed);

    assert!(matches!(
        page_table.remap_page(address, PhysAddr::from_usize(0x50_0000), read),
        Err(PagingError::BreakBeforeMakeShootdownFailed)
    ));
    assert_eq!(page_table.query(address).unwrap(), original_mapping);
    assert_eq!(FAILED_PRE_MAKE_RESTORES.load(Ordering::Relaxed), 1);

    assert!(matches!(
        page_table.protect_page(
            address,
            (MappingFlags::READ | MappingFlags::UNCACHED).into()
        ),
        Err(PagingError::BreakBeforeMakeShootdownFailed)
    ));
    assert_eq!(page_table.query(address).unwrap(), original_mapping);
    assert_eq!(FAILED_PRE_MAKE_RESTORES.load(Ordering::Relaxed), 2);
}

// ---------------------------------------------------------------------------
// Whole-leaf attribute replacement.
//
// One bounded transaction: preflight every leaf, break with one metadata-wide
// invalidation over the batch, publish through the same hook. These tests pin
// the AArch64 EL1 kernel-half geometry, the necessary rejection boundaries and
// both unconfirmed outcomes.
// ---------------------------------------------------------------------------

const REPLACE_PAGE: usize = 0x1000;
const REPLACE_BLOCK: usize = 0x20_0000;
/// A canonical AArch64 EL1 kernel-half address under 4 KiB, 4-level metadata.
const REPLACE_KERNEL_VA: usize = 0xffff_8000_4000_0000;

static REPLACE_PREPARES: AtomicUsize = AtomicUsize::new(0);
static REPLACE_BREAKS: AtomicUsize = AtomicUsize::new(0);
static REPLACE_PUBLICATIONS: AtomicUsize = AtomicUsize::new(0);
static REPLACE_HOOKS: AtomicUsize = AtomicUsize::new(0);
static REPLACE_REPLACEMENTS: AtomicUsize = AtomicUsize::new(0);
static REPLACE_FAIL_AT: AtomicUsize = AtomicUsize::new(usize::MAX);
static REPLACE_PUBLISH_FAILS: AtomicBool = AtomicBool::new(false);

/// 4 KiB pages with nine index bits per level: the AArch64 EL1 48-bit geometry.
/// Records the transaction's preflight, break and publication phases separately,
/// and can fail either of the last two on demand.
#[derive(Clone, Copy)]
struct ReplaceMeta;

impl TableMeta for ReplaceMeta {
    type P = PteImpl;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}

    fn prepare_break_before_make() -> page_table_generic::PagingResult {
        REPLACE_PREPARES.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn flush_before_make(_vaddr: VirtAddr, _page_size: usize) -> page_table_generic::PagingResult {
        let call = REPLACE_BREAKS.fetch_add(1, Ordering::Relaxed) + 1;
        if call == REPLACE_FAIL_AT.load(Ordering::Relaxed) {
            Err(PagingError::BreakBeforeMakeShootdownFailed)
        } else {
            Ok(())
        }
    }

    fn flush_after_make(_vaddr: VirtAddr, _page_size: usize) -> page_table_generic::PagingResult {
        REPLACE_PUBLICATIONS.fetch_add(1, Ordering::Relaxed);
        if REPLACE_PUBLISH_FAILS.load(Ordering::Relaxed) {
            Err(PagingError::BreakBeforeMakeShootdownFailed)
        } else {
            Ok(())
        }
    }
}

/// Metadata whose architecture cannot confirm the break-before-make domain.
#[derive(Clone, Copy)]
struct UnavailableBreakBeforeMakeMeta;

impl TableMeta for UnavailableBreakBeforeMakeMeta {
    type P = PteImpl;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &[usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}

    fn prepare_break_before_make() -> page_table_generic::PagingResult {
        Err(PagingError::BreakBeforeMakeDomainUnavailable)
    }

    fn flush_before_make(_vaddr: VirtAddr, _page_size: usize) -> page_table_generic::PagingResult {
        REPLACE_BREAKS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn reset_replace_state() {
    REPLACE_PREPARES.store(0, Ordering::Relaxed);
    REPLACE_BREAKS.store(0, Ordering::Relaxed);
    REPLACE_PUBLICATIONS.store(0, Ordering::Relaxed);
    REPLACE_HOOKS.store(0, Ordering::Relaxed);
    REPLACE_REPLACEMENTS.store(0, Ordering::Relaxed);
    REPLACE_FAIL_AT.store(usize::MAX, Ordering::Relaxed);
    REPLACE_PUBLISH_FAILS.store(false, Ordering::Relaxed);
}

/// Counts one replacement decision and keeps the observed configuration.
fn assume_replacement(config: PteConfig) -> PagingResult<PteConfig> {
    REPLACE_REPLACEMENTS.fetch_add(1, Ordering::Relaxed);
    Ok(config)
}

/// Maps two adjacent base pages that no block leaf covers.
fn map_two_pages<A: FrameAllocator>(
    page_table: &mut PageTable<ReplaceMeta, A>,
    first: VirtAddr,
    physical: PhysAddr,
) {
    let read_write: PteConfig = (MappingFlags::READ | MappingFlags::WRITE).into();
    page_table
        .map_page(first, physical, REPLACE_PAGE, read_write)
        .unwrap();
    page_table
        .map_page(
            first + REPLACE_PAGE,
            physical + REPLACE_PAGE,
            REPLACE_PAGE,
            read_write,
        )
        .unwrap();
}

#[test]
fn leaf_replacement_publication_keeps_the_metadata_default_scope() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    let address = VirtAddr::from_usize(0x20_0000);
    let physical = PhysAddr::from_usize(0x40_0000);
    let read: PteConfig = MappingFlags::READ.into();
    let mut scratch = LeafReplacementScratch::<CountingMeta>::new();
    scratch.try_reserve(2).unwrap();

    // One base page: neither phase may widen the metadata's address-scoped
    // invalidation, which is what the transaction used before the phases had
    // separate hooks.
    let mut page_table = PageTable::<CountingMeta, Fram4k>::new(Fram4k).unwrap();
    page_table
        .map_page(address, physical, CountingMeta::PAGE_SIZE, read)
        .unwrap();
    FULL_FLUSHES.store(0, Ordering::Relaxed);
    ADDRESS_FLUSHES.store(0, Ordering::Relaxed);
    unsafe {
        page_table.replace_whole_leaf_attributes(
            address,
            physical,
            CountingMeta::PAGE_SIZE,
            &mut scratch,
            |config| Ok(config),
            || {},
        )
    }
    .unwrap();
    assert_eq!(page_table.query(address).unwrap().0, physical);
    assert_eq!(ADDRESS_FLUSHES.load(Ordering::Relaxed), 2);
    assert_eq!(FULL_FLUSHES.load(Ordering::Relaxed), 0);

    // A wider request keeps the metadata-wide scope in both phases.
    let mut wide_table = PageTable::<CountingMeta, Fram4k>::new(Fram4k).unwrap();
    wide_table
        .map_page(address, physical, CountingMeta::PAGE_SIZE, read)
        .unwrap();
    wide_table
        .map_page(
            address + CountingMeta::PAGE_SIZE,
            physical + CountingMeta::PAGE_SIZE,
            CountingMeta::PAGE_SIZE,
            read,
        )
        .unwrap();
    FULL_FLUSHES.store(0, Ordering::Relaxed);
    ADDRESS_FLUSHES.store(0, Ordering::Relaxed);
    unsafe {
        wide_table.replace_whole_leaf_attributes(
            address,
            physical,
            2 * CountingMeta::PAGE_SIZE,
            &mut scratch,
            |config| Ok(config),
            || {},
        )
    }
    .unwrap();
    assert_eq!(FULL_FLUSHES.load(Ordering::Relaxed), 2);
    assert_eq!(ADDRESS_FLUSHES.load(Ordering::Relaxed), 0);
}

#[test]
fn leaf_replacement_clears_the_scratch_when_a_leaf_decision_unwinds() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    let originals = [
        page_table.query(first).unwrap(),
        page_table.query(first + REPLACE_PAGE).unwrap(),
    ];
    reset_replace_state();

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        page_table.replace_whole_leaf_attributes(
            first,
            physical,
            2 * REPLACE_PAGE,
            &mut scratch,
            |config| {
                // The first leaf is captured; the second decision unwinds.
                if REPLACE_REPLACEMENTS.fetch_add(1, Ordering::Relaxed) == 1 {
                    panic!("leaf decision unwinds");
                }
                Ok(config)
            },
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    }));

    assert!(unwound.is_err(), "the decision must unwind");
    // The guard empties the caller-owned buffer on the way out, so no captured
    // writer handle survives the panic.
    assert!(scratch.is_empty());
    // Capture runs before any descriptor changes, so both leaves stay intact and
    // no phase ran.
    assert_eq!(
        [
            page_table.query(first).unwrap(),
            page_table.query(first + REPLACE_PAGE).unwrap()
        ],
        originals
    );
    assert_eq!(REPLACE_PREPARES.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_HOOKS.load(Ordering::Relaxed), 0);
}

#[test]
fn leaf_replacement_walks_the_aarch64_el1_kernel_half() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let second = first + REPLACE_PAGE;
    let physical = PhysAddr::from_usize(0x40_0000);
    // A hardware walk indexes the low 48 bits only. Rebuilding entry addresses
    // from zero -- what this call must never do -- would compare this low alias
    // against the request and reject a legitimate kernel-half replacement.
    assert_ne!(
        VirtAddr::from_usize(REPLACE_KERNEL_VA & 0x0000_ffff_ffff_ffff),
        first
    );
    map_two_pages(&mut page_table, first, physical);
    let first_original = page_table.query(first).unwrap();
    let second_original = page_table.query(second).unwrap();
    reset_replace_state();

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    unsafe {
        page_table
            .replace_whole_leaf_attributes(
                first,
                physical,
                2 * REPLACE_PAGE,
                &mut scratch,
                |config| {
                    Ok(PteConfig {
                        writable: false,
                        dirty: false,
                        ..config
                    })
                },
                || {
                    // Every old leaf is still live; nothing was invalidated yet.
                    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 0);
                    REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
                },
            )
            .unwrap();
    }

    assert_eq!(REPLACE_HOOKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PREPARES.load(Ordering::Relaxed), 1);
    // One batch-wide break and one publication, reported by different hooks.
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 1);
    assert!(scratch.is_empty());
    for (vaddr, original) in [(first, first_original), (second, second_original)] {
        let (paddr, config, size) = page_table.query(vaddr).unwrap();
        assert_eq!(paddr, original.0);
        assert_eq!(size, original.2);
        assert_eq!(size, REPLACE_PAGE);
        assert!(config.read);
        assert!(!config.writable);
    }
}

#[test]
fn leaf_replacement_rejects_incomplete_requests_before_any_change() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let hook = || {
        REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
    };
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    let originals = [
        page_table.query(first).unwrap(),
        page_table.query(first + REPLACE_PAGE).unwrap(),
    ];
    reset_replace_state();
    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();

    // The second page's frame claimed for the first leaf.
    let result = unsafe {
        page_table.replace_whole_leaf_attributes(
            first,
            PhysAddr::from_usize(physical.as_usize() + REPLACE_PAGE),
            2 * REPLACE_PAGE,
            &mut scratch,
            assume_replacement,
            hook,
        )
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::InvalidRange { .. }
        ))
    ));

    assert_eq!(
        [
            page_table.query(first).unwrap(),
            page_table.query(first + REPLACE_PAGE).unwrap()
        ],
        originals
    );
    // The physical-address mismatch is rejected before any leaf decision.
    assert_eq!(REPLACE_REPLACEMENTS.load(Ordering::Relaxed), 0);

    // The last base page of a 2 MiB block is not a whole leaf.
    let mut block_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let block_paddr = PhysAddr::from_usize(0x1000_0000);
    block_table
        .map(&MapConfig {
            vaddr: first,
            paddr: block_paddr,
            size: REPLACE_BLOCK,
            pte: MappingFlags::READ.into(),
            allow_huge: true,
            flush: false,
        })
        .unwrap();
    let block_original = block_table.query(first).unwrap();
    let mut block_scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    block_scratch.try_reserve(1).unwrap();
    let result = unsafe {
        block_table.replace_whole_leaf_attributes(
            first + (REPLACE_BLOCK - REPLACE_PAGE),
            PhysAddr::from_usize(block_paddr.as_usize() + REPLACE_BLOCK - REPLACE_PAGE),
            REPLACE_PAGE,
            &mut block_scratch,
            assume_replacement,
            hook,
        )
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::InvalidRange { .. }
        ))
    ));
    assert_eq!(block_table.query(first).unwrap(), block_original);
    assert_eq!(REPLACE_REPLACEMENTS.load(Ordering::Relaxed), 0);

    // An architecture that cannot confirm the break-before-make domain.
    let mut unavailable = PageTable::<UnavailableBreakBeforeMakeMeta, Fram4k>::new(Fram4k).unwrap();
    unavailable
        .map_page(first, physical, REPLACE_PAGE, MappingFlags::READ.into())
        .unwrap();
    let unavailable_original = unavailable.query(first).unwrap();
    let mut unavailable_scratch = LeafReplacementScratch::<UnavailableBreakBeforeMakeMeta>::new();
    unavailable_scratch.try_reserve(1).unwrap();
    let result = unsafe {
        unavailable.replace_whole_leaf_attributes(
            first,
            physical,
            REPLACE_PAGE,
            &mut unavailable_scratch,
            assume_replacement,
            hook,
        )
    };
    assert_eq!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::BreakBeforeMakeDomainUnavailable
        ))
    );
    assert_eq!(unavailable.query(first).unwrap(), unavailable_original);

    // A reservation smaller than the live leaf count cannot cover the request.
    // `try_reserve` follows `Vec`'s amortized growth, so the capacity it actually
    // obtained is read back instead of being assumed: the request then covers one
    // leaf more than the reservation holds.
    let mut short = LeafReplacementScratch::<ReplaceMeta>::new();
    short.try_reserve(1).unwrap();
    let reserved = short.capacity();
    assert!(reserved >= 1, "the reservation must hold at least one leaf");
    let leaves = reserved + 1;
    let mut short_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let read_write: PteConfig = (MappingFlags::READ | MappingFlags::WRITE).into();
    for page in 0..leaves {
        short_table
            .map_page(
                first + page * REPLACE_PAGE,
                physical + page * REPLACE_PAGE,
                REPLACE_PAGE,
                read_write,
            )
            .unwrap();
    }
    let short_originals: Vec<_> = (0..leaves)
        .map(|page| short_table.query(first + page * REPLACE_PAGE).unwrap())
        .collect();
    reset_replace_state();
    let result = unsafe {
        short_table.replace_whole_leaf_attributes(
            first,
            physical,
            leaves * REPLACE_PAGE,
            &mut short,
            assume_replacement,
            hook,
        )
    };
    assert_eq!(
        result,
        Err(LeafReplacementError::NotStarted(PagingError::NoMemory))
    );
    // Every leaf was already decided, including the one that no longer fits the
    // reservation: the decision runs before the push that refuses it. The
    // exhausted slot still leaves all of them unrecorded and unpublished.
    assert_eq!(REPLACE_REPLACEMENTS.load(Ordering::Relaxed), leaves);
    for (page, original) in short_originals.iter().enumerate() {
        assert_eq!(
            short_table.query(first + page * REPLACE_PAGE).unwrap(),
            *original
        );
    }
    assert!(short.is_empty());

    // Nothing was invalidated or published by any rejection.
    assert_eq!(REPLACE_HOOKS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert!(scratch.is_empty() && short.is_empty() && block_scratch.is_empty());
}

#[test]
fn leaf_replacement_keeps_leaves_invalid_when_the_break_flush_fails() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    reset_replace_state();
    REPLACE_FAIL_AT.store(1, Ordering::Relaxed);

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    let result = unsafe {
        page_table.replace_whole_leaf_attributes(
            first,
            physical,
            2 * REPLACE_PAGE,
            &mut scratch,
            |config| {
                Ok(PteConfig {
                    writable: false,
                    ..config
                })
            },
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    };

    assert_eq!(
        result,
        Err(LeafReplacementError::Unconfirmed(
            PagingError::BreakBeforeMakeShootdownFailed
        ))
    );
    // No replacement may be published after an incomplete invalidation, and the
    // old translation must not come back either.
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert!(!page_table.is_mapped(first));
    assert!(!page_table.is_mapped(first + REPLACE_PAGE));
    assert!(scratch.is_empty());
}

#[test]
fn leaf_replacement_is_unconfirmed_when_the_publication_cannot_be_confirmed() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    reset_replace_state();
    REPLACE_PUBLISH_FAILS.store(true, Ordering::Relaxed);

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    let result = unsafe {
        page_table.replace_whole_leaf_attributes(
            first,
            physical,
            2 * REPLACE_PAGE,
            &mut scratch,
            |config| {
                Ok(PteConfig {
                    writable: false,
                    ..config
                })
            },
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    };

    assert_eq!(
        result,
        Err(LeafReplacementError::Unconfirmed(
            PagingError::BreakBeforeMakeShootdownFailed
        ))
    );
    // The break completed before the publication was attempted, and the failure
    // is reported by the publication hook alone.
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 1);
    // The new descriptors are installed; only their publication is unconfirmed.
    let (paddr, config, size) = page_table.query(first).unwrap();
    assert_eq!(paddr, physical);
    assert_eq!(size, REPLACE_PAGE);
    assert!(!config.writable);
    let (paddr, config, size) = page_table.query(first + REPLACE_PAGE).unwrap();
    assert_eq!(
        paddr,
        PhysAddr::from_usize(physical.as_usize() + REPLACE_PAGE)
    );
    assert_eq!(size, REPLACE_PAGE);
    assert!(!config.writable);
    assert!(scratch.is_empty());
}

// ---------------------------------------------------------------------------
// Whole-leaf revocation.
//
// The same break-before-make transaction, ending in a cleared descriptor instead
// of a replacement: preflight every leaf, run the maintenance hook with every old
// leaf still live, clear the whole batch, invalidate the range once and only then
// report the withdrawn extent. The layer keeps every directory linked and never
// releases a data frame, so the extent is only unusable, never reclaimed.
// ---------------------------------------------------------------------------

#[test]
fn whole_leaf_revocation_withdraws_the_whole_extent() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let allocator = TrackedFram4k::new();
    let mut page_table = PageTable::<ReplaceMeta, TrackedFram4k>::new(allocator).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let block_vaddr = first + REPLACE_BLOCK;
    let physical = PhysAddr::from_usize(0x40_0000);
    let block_paddr = PhysAddr::from_usize(0x1000_0000);
    map_two_pages(&mut page_table, first, physical);
    page_table
        .map(&MapConfig {
            vaddr: block_vaddr,
            paddr: block_paddr,
            size: REPLACE_BLOCK,
            pte: MappingFlags::READ.into(),
            allow_huge: true,
            flush: false,
        })
        .unwrap();
    let frames_before = allocator.allocated_count();
    reset_replace_state();

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    let revoked = unsafe {
        page_table.revoke_whole_leaves(first, physical, 2 * REPLACE_PAGE, &mut scratch, || {
            // The maintenance hook runs with every old leaf still live:
            // nothing has been invalidated at this point.
            assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 0);
            REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
        })
    }
    .unwrap();

    assert_eq!(revoked.root_paddr(), page_table.root_paddr());
    assert_eq!(revoked.vaddr(), first);
    assert_eq!(revoked.paddr(), physical);
    assert_eq!(revoked.size(), 2 * REPLACE_PAGE);
    assert_eq!(revoked.leaf_count(), 2);
    assert_eq!(REPLACE_HOOKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PREPARES.load(Ordering::Relaxed), 1);
    // Exactly one invalidation for the whole batch, and no publication: a
    // revocation has no make phase.
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert!(scratch.is_empty());

    assert!(!page_table.is_mapped(first));
    assert!(!page_table.is_mapped(first + REPLACE_PAGE));
    // Only the requested extent was withdrawn.
    assert_eq!(page_table.query(block_vaddr).unwrap().0, block_paddr);
    // The transaction released and allocated no page-table frame.
    assert_eq!(allocator.allocated_count(), frames_before);

    // SAFETY: this test owns the entire idle hierarchy and the simulated
    // frames have no users outside this table.
    unsafe {
        page_table.restore_whole_leaves(
            revoked,
            (MappingFlags::READ | MappingFlags::WRITE).into(),
            &mut scratch,
        )
    }
    .unwrap();
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert!(scratch.is_empty());
    assert_eq!(
        page_table.query(first + REPLACE_PAGE).unwrap().0,
        physical + REPLACE_PAGE
    );
    assert_eq!(allocator.allocated_count(), frames_before);
    assert_eq!(page_table.query(first).unwrap().0, physical);

    // A block leaf is withdrawn as a block, never split into base pages.
    reset_replace_state();
    let mut block_scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    block_scratch.try_reserve(1).unwrap();
    let block = unsafe {
        page_table.revoke_whole_leaves(
            block_vaddr,
            block_paddr,
            REPLACE_BLOCK,
            &mut block_scratch,
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    }
    .unwrap();
    assert_eq!(block.size(), REPLACE_BLOCK);
    assert_eq!(block.leaf_count(), 1);
    assert!(!page_table.is_mapped(block_vaddr));
    assert!(page_table.is_mapped(first));
    assert_eq!(allocator.allocated_count(), frames_before);

    // SAFETY: the block remains withdrawn under the same exclusive test root.
    unsafe {
        page_table.restore_whole_leaves(block, MappingFlags::READ.into(), &mut block_scratch)
    }
    .unwrap();
    assert_eq!(page_table.query(block_vaddr).unwrap().0, block_paddr);
    assert_eq!(allocator.allocated_count(), frames_before);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 1);
}

#[test]
fn whole_leaf_revocation_rejects_incomplete_requests_before_any_change() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut page_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    let originals = [
        page_table.query(first).unwrap(),
        page_table.query(first + REPLACE_PAGE).unwrap(),
    ];
    reset_replace_state();
    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();

    // The second page's frame claimed for the first leaf. The walk rejects the
    // first leaf before it captures the second, so a request that misdescribes
    // the extent clears nothing at all.
    let result = unsafe {
        page_table.revoke_whole_leaves(
            first,
            PhysAddr::from_usize(physical.as_usize() + REPLACE_PAGE),
            2 * REPLACE_PAGE,
            &mut scratch,
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::InvalidRange { .. }
        ))
    ));
    assert_eq!(
        [
            page_table.query(first).unwrap(),
            page_table.query(first + REPLACE_PAGE).unwrap()
        ],
        originals
    );

    // The first leaf is legal and the second one is not: the request claims a
    // contiguous extent that the second leaf does not continue. Capture records
    // the first leaf and only then rejects the second, so the rejection must
    // still leave that already captured leaf untouched.
    let mut gap_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let read = MappingFlags::READ.into();
    gap_table
        .map_page(first, physical, REPLACE_PAGE, read)
        .unwrap();
    gap_table
        .map_page(
            first + REPLACE_PAGE,
            physical + 2 * REPLACE_PAGE,
            REPLACE_PAGE,
            read,
        )
        .unwrap();
    let gap_originals = [
        gap_table.query(first).unwrap(),
        gap_table.query(first + REPLACE_PAGE).unwrap(),
    ];
    let result = unsafe {
        gap_table.revoke_whole_leaves(first, physical, 2 * REPLACE_PAGE, &mut scratch, || {
            REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
        })
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::InvalidRange { .. }
        ))
    ));
    assert_eq!(
        [
            gap_table.query(first).unwrap(),
            gap_table.query(first + REPLACE_PAGE).unwrap()
        ],
        gap_originals
    );
    assert!(scratch.is_empty());

    // An architecture that cannot confirm the break-before-make domain.
    let mut unavailable = PageTable::<UnavailableBreakBeforeMakeMeta, Fram4k>::new(Fram4k).unwrap();
    unavailable
        .map_page(first, physical, REPLACE_PAGE, MappingFlags::READ.into())
        .unwrap();
    let unavailable_original = unavailable.query(first).unwrap();
    let mut unavailable_scratch = LeafReplacementScratch::<UnavailableBreakBeforeMakeMeta>::new();
    unavailable_scratch.try_reserve(1).unwrap();
    let result = unsafe {
        unavailable.revoke_whole_leaves(
            first,
            physical,
            REPLACE_PAGE,
            &mut unavailable_scratch,
            || {
                REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
            },
        )
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(
            PagingError::BreakBeforeMakeDomainUnavailable
        ))
    ));
    assert_eq!(unavailable.query(first).unwrap(), unavailable_original);

    // A reservation smaller than the live leaf count cannot cover the request.
    // `try_reserve` follows `Vec`'s amortized growth, so the capacity it actually
    // obtained is read back instead of being assumed.
    let mut short = LeafReplacementScratch::<ReplaceMeta>::new();
    short.try_reserve(1).unwrap();
    let reserved = short.capacity();
    assert!(reserved >= 1, "the reservation must hold at least one leaf");
    let leaves = reserved + 1;
    let mut short_table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let read_write: PteConfig = (MappingFlags::READ | MappingFlags::WRITE).into();
    for page in 0..leaves {
        short_table
            .map_page(
                first + page * REPLACE_PAGE,
                physical + page * REPLACE_PAGE,
                REPLACE_PAGE,
                read_write,
            )
            .unwrap();
    }
    let short_originals: Vec<_> = (0..leaves)
        .map(|page| short_table.query(first + page * REPLACE_PAGE).unwrap())
        .collect();
    let result = unsafe {
        short_table.revoke_whole_leaves(first, physical, leaves * REPLACE_PAGE, &mut short, || {
            REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
        })
    };
    assert!(matches!(
        result,
        Err(LeafReplacementError::NotStarted(PagingError::NoMemory))
    ));
    for (page, original) in short_originals.iter().enumerate() {
        assert_eq!(
            short_table.query(first + page * REPLACE_PAGE).unwrap(),
            *original
        );
    }
    assert!(short.is_empty());

    // No rejection ran the maintenance hook, the preflight or any invalidation.
    assert_eq!(REPLACE_HOOKS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_PREPARES.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 0);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert!(scratch.is_empty());
}

#[test]
fn restoring_a_withdrawn_range_checks_the_last_slot_before_publishing() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let mut table = PageTable::<ReplaceMeta, Fram4k>::new(Fram4k).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut table, first, physical);
    let mut scratch = LeafReplacementScratch::new();
    scratch.try_reserve(2).unwrap();
    // SAFETY: the synthetic hierarchy is exclusive, with no translation users.
    let extent = unsafe {
        table.revoke_whole_leaves(first, physical, 2 * REPLACE_PAGE, &mut scratch, || {})
    }
    .unwrap();
    let second = first + REPLACE_PAGE;
    let other = physical + 3 * REPLACE_PAGE;
    table
        .map_page(second, other, REPLACE_PAGE, MappingFlags::READ.into())
        .unwrap();
    reset_replace_state();
    // SAFETY: the same directories remain exclusive. The second leaf is
    // occupied, but no page is active and the withdrawn frames have no aliases.
    let result =
        unsafe { table.restore_whole_leaves(extent, MappingFlags::READ.into(), &mut scratch) };
    assert!(matches!(result, Err(LeafReplacementError::NotStarted(_))));
    assert!(!table.is_mapped(first));
    assert_eq!(table.query(second).unwrap().0, other);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    assert!(scratch.is_empty());
}

#[test]
fn whole_leaf_revocation_is_unconfirmed_when_the_break_flush_fails() {
    let _lock = FLUSH_TEST_LOCK.lock().unwrap();
    reset_replace_state();
    let allocator = TrackedFram4k::new();
    let mut page_table = PageTable::<ReplaceMeta, TrackedFram4k>::new(allocator).unwrap();
    let first = VirtAddr::from_usize(REPLACE_KERNEL_VA);
    let physical = PhysAddr::from_usize(0x40_0000);
    map_two_pages(&mut page_table, first, physical);
    let frames_before = allocator.allocated_count();
    reset_replace_state();
    REPLACE_FAIL_AT.store(1, Ordering::Relaxed);

    let mut scratch = LeafReplacementScratch::<ReplaceMeta>::new();
    scratch.try_reserve(2).unwrap();
    let result = unsafe {
        page_table.revoke_whole_leaves(first, physical, 2 * REPLACE_PAGE, &mut scratch, || {
            REPLACE_HOOKS.fetch_add(1, Ordering::Relaxed);
        })
    };

    assert!(matches!(
        result,
        Err(LeafReplacementError::Unconfirmed(
            PagingError::BreakBeforeMakeShootdownFailed
        ))
    ));
    assert_eq!(REPLACE_BREAKS.load(Ordering::Relaxed), 1);
    assert_eq!(REPLACE_PUBLICATIONS.load(Ordering::Relaxed), 0);
    // The descriptors are already withdrawn, so the old translation can neither
    // come back nor be reported as a usable revocation.
    assert!(!page_table.is_mapped(first));
    assert!(!page_table.is_mapped(first + REPLACE_PAGE));
    // Withdrawing a descriptor still releases no page-table frame.
    assert_eq!(allocator.allocated_count(), frames_before);
    assert!(scratch.is_empty());
}
