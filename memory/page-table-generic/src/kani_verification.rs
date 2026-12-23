//! Bounded Kani checks for mapping validation and one-level chunk planning.

use crate::{
    FrameAllocator, MapConfig, MapRecursiveConfig, PageTableEntry, PageTableRef, PagingError,
    PhysAddr, TableMeta, VirtAddr, map::MapChunk,
};

#[derive(Clone, Copy, Debug)]
struct KaniPte(u64);

impl PageTableEntry for KaniPte {
    type PteConfig = ();

    fn new_page(_paddr: PhysAddr, _config: Self::PteConfig, _is_huge: bool) -> Self {
        Self(0)
    }

    fn new_table(_paddr: PhysAddr) -> Self {
        Self(0)
    }

    fn paddr(&self, _is_dir: bool) -> PhysAddr {
        PhysAddr::from_usize(0)
    }

    fn config(&self, _is_dir: bool) -> Self::PteConfig {}

    fn present(&self) -> bool {
        false
    }

    fn huge(&self, _is_dir: bool) -> bool {
        false
    }

    fn unused(&self) -> bool {
        true
    }

    fn clear(&mut self) {}
}

#[derive(Clone, Copy)]
struct Meta4kL3;

impl TableMeta for Meta4kL3 {
    type P = KaniPte;

    const PAGE_SIZE: usize = 4096;
    const LEVEL_BITS: &[usize] = &[9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 2;

    fn flush(_vaddr: Option<VirtAddr>) {}
}

#[derive(Clone, Copy)]
struct Meta16kL4;

impl TableMeta for Meta16kL4 {
    type P = KaniPte;

    const PAGE_SIZE: usize = 16384;
    const LEVEL_BITS: &[usize] = &[11, 11, 11, 11];
    const MAX_BLOCK_LEVEL: usize = 3;

    fn flush(_vaddr: Option<VirtAddr>) {}
}

#[derive(Clone, Copy)]
struct KaniAllocator;

impl FrameAllocator for KaniAllocator {
    fn alloc_frame(&self) -> Option<PhysAddr> {
        None
    }

    fn dealloc_frame(&self, _frame: PhysAddr) {}

    fn phys_to_virt(&self, _paddr: PhysAddr) -> *mut u8 {
        core::ptr::null_mut()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectedError {
    ZeroSize,
    Alignment,
    Overflow,
    Other,
}

fn error_kind(error: &PagingError) -> ExpectedError {
    match error {
        PagingError::InvalidSize { .. } => ExpectedError::ZeroSize,
        PagingError::AlignmentError { .. } => ExpectedError::Alignment,
        PagingError::AddressOverflow { .. } => ExpectedError::Overflow,
        _ => ExpectedError::Other,
    }
}

#[derive(Clone, Copy)]
struct ExpectedMapping {
    end_vaddr: u128,
}

fn expected_mapping(
    page_size: usize,
    vaddr: usize,
    paddr: usize,
    size: usize,
) -> Result<ExpectedMapping, ExpectedError> {
    let page = page_size as u128;
    let vaddr = vaddr as u128;
    let paddr = paddr as u128;
    let size = size as u128;
    let max = usize::MAX as u128;
    if size == 0 {
        return Err(ExpectedError::ZeroSize);
    }
    if vaddr % page != 0 || paddr % page != 0 {
        return Err(ExpectedError::Alignment);
    }
    let mapped_size = ((size + page - 1) / page) * page;
    if mapped_size > max || vaddr + mapped_size > max || paddr + mapped_size > max {
        return Err(ExpectedError::Overflow);
    }
    Ok(ExpectedMapping {
        end_vaddr: vaddr + size,
    })
}

#[inline(always)]
fn check_mapping_config<
    T: TableMeta<P = KaniPte>,
    A: FrameAllocator,
    const PAGE: usize,
    const LEVELS: usize,
>() {
    let vaddr: usize = kani::any();
    let paddr: usize = kani::any();
    let size: usize = kani::any();
    let allow_huge: bool = kani::any();
    let flush: bool = kani::any();
    let config = MapConfig {
        vaddr: VirtAddr::from_usize(vaddr),
        paddr: PhysAddr::from_usize(paddr),
        size,
        pte: (),
        allow_huge,
        flush,
    };
    let expected = expected_mapping(PAGE, vaddr, paddr, size);
    let page = PAGE as u128;
    let size128 = size as u128;
    let max = usize::MAX as u128;
    let rounded = ((size128 + page - 1) / page) * page;

    match PageTableRef::<T, A>::mapping_config(&config) {
        Ok(mapping) => {
            let expected = match expected {
                Ok(expected) => expected,
                Err(_) => {
                    assert!(false, "accepted an invalid mapping request");
                    return;
                }
            };
            assert!(mapping.start_vaddr.as_usize() as u128 == vaddr as u128);
            assert!(mapping.start_paddr.as_usize() as u128 == paddr as u128);
            assert!(mapping.end_vaddr.as_usize() as u128 == expected.end_vaddr);
            assert!(mapping.level == LEVELS);
            assert!(mapping.allow_huge == allow_huge);
            assert!(mapping.flush == flush);
            kani::cover!(size % PAGE != 0, "accepts_partial_page");
        }
        Err(error) => {
            let expected_error = match expected {
                Err(error) => error,
                Ok(_) => {
                    assert!(false, "rejected a valid mapping request");
                    return;
                }
            };
            assert!(error_kind(&error) == expected_error);
            kani::cover!(
                expected_error == ExpectedError::Overflow && rounded > max,
                "rounded_size_overflow"
            );
            kani::cover!(
                expected_error == ExpectedError::Overflow
                    && rounded <= max
                    && ((vaddr as u128) + rounded > max || (paddr as u128) + rounded > max),
                "rounded_end_overflow"
            );
        }
    }
}

#[kani::proof]
fn mapping_config_4k_l3() {
    check_mapping_config::<Meta4kL3, KaniAllocator, 4096, 3>();
}

#[kani::proof]
fn mapping_config_16k_l4() {
    check_mapping_config::<Meta16kL4, KaniAllocator, 16384, 4>();
}

#[derive(Clone, Copy)]
struct ExpectedChunk {
    vaddr: u128,
    paddr: u128,
    covered: u128,
    huge: bool,
    leaf: bool,
    advance: u128,
    table_end: u128,
}

fn expected_chunk(
    level: usize,
    level_size: usize,
    max_block_level: usize,
    allow_huge: bool,
    vaddr: u128,
    paddr: u128,
    end_vaddr: u128,
) -> ExpectedChunk {
    let level_size = level_size as u128;
    let remaining = end_vaddr - vaddr;
    let entry_remaining = level_size - vaddr % level_size;
    let covered = if remaining < entry_remaining {
        remaining
    } else {
        entry_remaining
    };
    let huge = level > 1
        && allow_huge
        && level <= max_block_level
        && covered == level_size
        && paddr % level_size == 0;
    let leaf = level == 1 || huge;
    let advance = if leaf { level_size } else { covered };
    ExpectedChunk {
        vaddr,
        paddr,
        covered,
        huge,
        leaf,
        advance,
        table_end: if leaf { vaddr } else { vaddr + covered },
    }
}

#[derive(Clone, Copy)]
struct Seen {
    captured: bool,
    vaddr: usize,
    paddr: usize,
    huge: bool,
    leaf: bool,
    table_end: usize,
}

impl Seen {
    const fn empty() -> Self {
        Self {
            captured: false,
            vaddr: 0,
            paddr: 0,
            huge: false,
            leaf: false,
            table_end: 0,
        }
    }
}

#[inline(always)]
fn assert_seen_matches(seen: Seen, expected: ExpectedChunk) {
    assert!(seen.captured);
    assert!(seen.leaf == expected.leaf);
    assert!(seen.huge == expected.huge);
    assert!(seen.vaddr as u128 == expected.vaddr);
    assert!(seen.paddr as u128 == expected.paddr);
    if !expected.leaf {
        assert!(seen.table_end as u128 == expected.table_end);
        assert!(expected.table_end - expected.vaddr == expected.covered);
    }
}

#[inline(always)]
fn check_single_level<
    T: TableMeta,
    const PAGE: usize,
    const LEVEL_SIZE: usize,
    const LEVEL: usize,
    const MAX_BLOCK: usize,
>(
    start_vaddr: usize,
    start_paddr: usize,
    size: usize,
    allow_huge: bool,
    fail_at: u8,
) {
    let end_vaddr = start_vaddr + size;
    let config = MapRecursiveConfig::<()> {
        start_vaddr: VirtAddr::from_usize(start_vaddr),
        start_paddr: PhysAddr::from_usize(start_paddr),
        end_vaddr: VirtAddr::from_usize(end_vaddr),
        level: LEVEL,
        allow_huge,
        flush: false,
        pte_template: (),
    };

    let first = expected_chunk(
        LEVEL,
        LEVEL_SIZE,
        MAX_BLOCK,
        allow_huge,
        start_vaddr as u128,
        start_paddr as u128,
        end_vaddr as u128,
    );
    let expected_count = if first.advance < size as u128 { 2 } else { 1 };
    assert!(expected_count <= 2);
    let second = if expected_count == 2 {
        expected_chunk(
            LEVEL,
            LEVEL_SIZE,
            MAX_BLOCK,
            allow_huge,
            first.vaddr + first.advance,
            first.paddr + first.advance,
            end_vaddr as u128,
        )
    } else {
        first
    };
    assert!(
        first.advance
            + (if expected_count == 2 {
                second.advance
            } else {
                0
            })
            == size as u128
    );

    let mut seen0 = Seen::empty();
    let mut seen1 = Seen::empty();
    let mut calls = 0usize;
    let result = config.for_each_chunk::<T>(|chunk| {
        let call = calls;
        calls += 1;
        assert!(call < 2);
        let seen = match chunk {
            MapChunk::Leaf { vaddr, paddr, huge } => Seen {
                captured: true,
                vaddr: vaddr.as_usize(),
                paddr: paddr.as_usize(),
                huge,
                leaf: true,
                table_end: 0,
            },
            MapChunk::Table(child) => {
                assert!(child.level == LEVEL - 1);
                assert!(child.allow_huge == allow_huge);
                assert!(!child.flush);
                Seen {
                    captured: true,
                    vaddr: child.start_vaddr.as_usize(),
                    paddr: child.start_paddr.as_usize(),
                    huge: false,
                    leaf: false,
                    table_end: child.end_vaddr.as_usize(),
                }
            }
        };
        if call == 0 {
            seen0 = seen;
        } else {
            seen1 = seen;
        }
        if fail_at as usize == call {
            kani::cover!(calls == fail_at as usize + 1, "callback_failure_stops");
            return Err(PagingError::NoMemory);
        }
        Ok(())
    });

    let fail_index = fail_at as usize;
    let should_fail = fail_index < expected_count;
    let expected_calls = if should_fail {
        fail_index + 1
    } else {
        expected_count
    };
    assert!(calls == expected_calls);
    if should_fail {
        assert!(matches!(result, Err(PagingError::NoMemory)));
    } else {
        assert!(result.is_ok());
    }
    assert!(calls >= 1 && calls <= expected_count);
    assert_seen_matches(seen0, first);
    if calls == 2 {
        assert_seen_matches(seen1, second);
    }
    kani::cover!(expected_count == 2, "crosses_entry");
    kani::cover!(
        allow_huge
            && LEVEL > 1
            && LEVEL <= MAX_BLOCK
            && first.covered == LEVEL_SIZE as u128
            && (start_paddr as u128) % LEVEL_SIZE as u128 != 0,
        "physical_misaligned_block_not_promoted"
    );
    kani::cover!(
        allow_huge
            && LEVEL > 1
            && LEVEL <= MAX_BLOCK
            && start_vaddr % LEVEL_SIZE == 0
            && size == LEVEL_SIZE - 1,
        "raw_length_below_block"
    );
}

#[kani::proof]
#[kani::unwind(4)]
fn single_level_traversal_4k_l3() {
    let start_vaddr: usize = kani::any();
    let start_paddr: usize = kani::any();
    let size: usize = kani::any();
    let allow_huge: bool = kani::any();
    let fail_at: u8 = kani::any();
    kani::assume(start_vaddr % 4096 == 0);
    kani::assume(start_paddr % 4096 == 0);
    kani::assume(size > 0 && size <= 2097152);
    kani::assume(start_vaddr <= usize::MAX - 2097152);
    kani::assume(start_paddr <= usize::MAX - 2097152);
    kani::assume(fail_at <= 2);
    check_single_level::<Meta4kL3, 4096, 2097152, 2, 2>(
        start_vaddr,
        start_paddr,
        size,
        allow_huge,
        fail_at,
    );
}

#[kani::proof]
#[kani::unwind(4)]
fn single_level_traversal_16k_l4() {
    let start_vaddr: usize = kani::any();
    let start_paddr: usize = kani::any();
    let size: usize = kani::any();
    let allow_huge: bool = kani::any();
    let fail_at: u8 = kani::any();
    kani::assume(start_vaddr % 16384 == 0);
    kani::assume(start_paddr % 16384 == 0);
    kani::assume(size > 0 && size <= 68719476736);
    kani::assume(start_vaddr <= usize::MAX - 68719476736);
    kani::assume(start_paddr <= usize::MAX - 68719476736);
    kani::assume(fail_at <= 2);
    check_single_level::<Meta16kL4, 16384, 68719476736, 3, 3>(
        start_vaddr,
        start_paddr,
        size,
        allow_huge,
        fail_at,
    );
}
