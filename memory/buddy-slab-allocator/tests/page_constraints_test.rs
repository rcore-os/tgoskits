//! Tests for constrained page-block placement: physical ranges, independent
//! physical and virtual alignment, periodic physical boundaries, section
//! preference, and block release.

extern crate buddy_slab_allocator;

mod common;

use core::num::NonZeroUsize;

use buddy_slab_allocator::{
    AllocError, BuddyAllocator, GlobalAllocator, ManagedSection, PageConstraints, PhysicalBoundary,
    PlacementPreference,
};
use common::{HostRegion, buddy_section_in, init_global, virt_to_phys};

const PAGE_SIZE: usize = 0x1000;
const ALIGN_2M: usize = 2 * 1024 * 1024;
/// Physical remainder grid of the offset tests: one page out of four.
const OFFSET_ALIGN: usize = 4 * PAGE_SIZE;
/// Requested remainder inside `OFFSET_ALIGN`.
const OFFSET: usize = PAGE_SIZE;
/// Period of the periodic-boundary tests: eight pages.
const PERIOD_PAGES: usize = 8;
/// Bytes the boundary test transfers from a block start: four pages.
const TRANSFER_PAGES: usize = 4;
/// Sub-page translation residue, so the accepted pages of a period are not
/// period-aligned starts and a page remainder has to be carried through.
const TRANSLATION_RESIDUE: usize = 1234;

fn region_size(heap_size: usize) -> usize {
    heap_size + BuddyAllocator::<PAGE_SIZE>::required_meta_size(heap_size) + PAGE_SIZE * 4
}

/// Register `region` as the only section and return its summary plus physical base.
fn init_buddy(
    buddy: &mut BuddyAllocator<PAGE_SIZE>,
    region: &mut HostRegion,
) -> (ManagedSection, usize) {
    unsafe { buddy.init(region.as_mut_slice()).unwrap() };
    let section = buddy.section(0).unwrap();
    (section, virt_to_phys(section.start))
}

fn constraints(range: Option<core::ops::Range<usize>>) -> PageConstraints {
    PageConstraints {
        physical_range: range,
        physical_alignment: PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: None,
        virtual_alignment: PAGE_SIZE,
    }
}

/// Boundary whose period begins `phase` bytes after `physical_base + page * PAGE_SIZE`.
fn boundary_with_phase_at(physical_base: usize, page: usize, phase: usize) -> PhysicalBoundary {
    let address = physical_base + page * PAGE_SIZE;
    PhysicalBoundary {
        period: NonZeroUsize::new(PERIOD_PAGES * PAGE_SIZE).expect("the period is not zero"),
        // The translation is chosen so `address` sits at `phase` in its period.
        // Subtracting through the mask is exact because the period is a power of
        // two, so the offset also stays below the period.
        offset: phase.wrapping_sub(address) & (PERIOD_PAGES * PAGE_SIZE - 1),
        length: NonZeroUsize::new(TRANSFER_PAGES * PAGE_SIZE).expect("the transfer is not zero"),
    }
}

#[test]
fn physical_range_confines_block_to_window() {
    let mut region = HostRegion::new(region_size(128 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    // A four-page window can only hold a four-page block at its own start.
    let quad_window = physical_base + 4 * PAGE_SIZE..physical_base + 8 * PAGE_SIZE;
    let quad = buddy
        .alloc_block(
            2,
            constraints(Some(quad_window.clone())),
            PlacementPreference::HighestPhysical,
        )
        .unwrap();
    assert_eq!(quad.order(), 2);
    assert_eq!(quad.physical_start(), quad_window.start);
    // The linear map relates both addresses through the section's own offset.
    assert_eq!(
        quad.virtual_start(),
        section.start + (quad.physical_start() - physical_base)
    );

    // A later request stays inside the pages that are still free.
    let single_window = physical_base + 16 * PAGE_SIZE..physical_base + 20 * PAGE_SIZE;
    let single = buddy
        .alloc_block(
            0,
            constraints(Some(single_window)),
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert_eq!(single.order(), 0);
    assert_eq!(single.physical_start(), physical_base + 16 * PAGE_SIZE);

    unsafe {
        buddy.dealloc_block(quad);
        buddy.dealloc_block(single);
    }
    assert_eq!(buddy.free_pages(), section.free_pages);
}

#[test]
fn partial_pages_in_window_are_rounded_inwards() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    // Only pages 3 and 4 hold a fully contained page: page 2 starts before the
    // window and page 5 ends after it.
    let window = physical_base + 2 * PAGE_SIZE + 123..physical_base + 5 * PAGE_SIZE + 7;
    let block = buddy
        .alloc_block(
            0,
            constraints(Some(window)),
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert_eq!(block.physical_start(), physical_base + 3 * PAGE_SIZE);

    unsafe { buddy.dealloc_block(block) };
    assert_eq!(buddy.free_pages(), section.free_pages);
}

#[test]
fn later_start_inside_one_free_block_is_used() {
    let mut region = HostRegion::new(region_size(128 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (_section, physical_base) = init_buddy(&mut buddy, &mut region);

    // A fresh section is served by one large free block; the request only fits
    // at its sixth page, so the search cannot stop at the block's first page.
    let window = physical_base + 5 * PAGE_SIZE..physical_base + 6 * PAGE_SIZE;
    let block = buddy
        .alloc_block(
            0,
            constraints(Some(window)),
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert_eq!(block.physical_start(), physical_base + 5 * PAGE_SIZE);
    unsafe { buddy.dealloc_block(block) };
}

#[test]
fn physical_and_virtual_alignment_are_independent() {
    let heap_pages = 4 * 1024;
    let mut region = HostRegion::new(region_size(heap_pages * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    let physical_only = buddy
        .alloc_block(
            0,
            PageConstraints {
                physical_range: None,
                physical_alignment: ALIGN_2M,
                physical_alignment_offset: 0,
                physical_boundary: None,
                virtual_alignment: PAGE_SIZE,
            },
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert!(physical_only.physical_start().is_multiple_of(ALIGN_2M));
    // The fixture maps virtual to physical with an offset that is not 2 MiB
    // aligned, so the two address spaces cannot be treated as identical.
    assert!(!physical_only.virtual_start().is_multiple_of(ALIGN_2M));

    let virtual_only = buddy
        .alloc_block(
            0,
            PageConstraints {
                physical_range: None,
                physical_alignment: PAGE_SIZE,
                physical_alignment_offset: 0,
                physical_boundary: None,
                virtual_alignment: ALIGN_2M,
            },
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert!(virtual_only.virtual_start().is_multiple_of(ALIGN_2M));
    assert!(!virtual_only.physical_start().is_multiple_of(ALIGN_2M));
    // Both requests landed inside the only section.
    assert!(physical_base <= physical_only.physical_start());
    assert!(physical_only.physical_start() < physical_base + section.size);

    unsafe {
        buddy.dealloc_block(physical_only);
        buddy.dealloc_block(virtual_only);
    }
}

#[test]
fn contradictory_range_and_alignment_report_no_memory() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    // A four-page physical alignment only accepts one page offset in every four;
    // a one-page window that excludes it is unsatisfiable.
    let physical_pages = physical_base / PAGE_SIZE;
    let aligned_offset = (4 - physical_pages % 4) % 4;
    let rejected_offset = (aligned_offset + 1) % 4;
    let window = physical_base + rejected_offset * PAGE_SIZE
        ..physical_base + (rejected_offset + 1) * PAGE_SIZE;
    let result = buddy.alloc_block(
        0,
        PageConstraints {
            physical_range: Some(window),
            physical_alignment: 4 * PAGE_SIZE,
            physical_alignment_offset: 0,
            physical_boundary: None,
            virtual_alignment: PAGE_SIZE,
        },
        PlacementPreference::LowestPhysical,
    );
    assert_eq!(result.err(), Some(AllocError::NoMemory));
    assert_eq!(buddy.free_pages(), section.free_pages);
}

#[test]
fn invalid_requests_leave_the_allocator_untouched() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    let mut invalid = PageConstraints {
        physical_range: None,
        physical_alignment: 3 * PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: None,
        virtual_alignment: PAGE_SIZE,
    };
    assert_eq!(
        buddy
            .alloc_block(0, invalid.clone(), PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );
    invalid.physical_alignment = PAGE_SIZE;
    invalid.virtual_alignment = PAGE_SIZE / 2;
    assert_eq!(
        buddy
            .alloc_block(0, invalid.clone(), PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );
    invalid.virtual_alignment = PAGE_SIZE;

    // A physical remainder is only representable as whole pages below its own
    // alignment; anything else would be silently rounded onto another grid.
    invalid.physical_alignment = OFFSET_ALIGN;
    invalid.physical_alignment_offset = OFFSET_ALIGN;
    assert_eq!(
        buddy
            .alloc_block(0, invalid.clone(), PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );
    invalid.physical_alignment_offset = PAGE_SIZE / 2;
    assert_eq!(
        buddy
            .alloc_block(0, invalid.clone(), PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );
    invalid.physical_alignment = PAGE_SIZE;
    invalid.physical_alignment_offset = 0;

    let mut empty_range = invalid.clone();
    empty_range.physical_range = Some(physical_base..physical_base);
    assert_eq!(
        buddy
            .alloc_block(0, empty_range, PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );
    let mut inverted_range = invalid;
    inverted_range.physical_range = Some(physical_base + PAGE_SIZE..physical_base);
    assert_eq!(
        buddy
            .alloc_block(0, inverted_range, PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::InvalidParam)
    );

    // A periodic boundary has to name a power-of-two period with its offset
    // inside it, and it may not describe more bytes than the period and the
    // two-page block hold.
    let boundary_with = |period: usize, offset: usize, length: usize| PhysicalBoundary {
        period: NonZeroUsize::new(period).expect("the period is not zero"),
        offset,
        length: NonZeroUsize::new(length).expect("the transfer is not zero"),
    };
    let mut bounded = constraints(None);
    // The closure holds a `&mut buddy`, so invoking it needs a mutable binding.
    let mut rejected = |constraints: PageConstraints| {
        buddy
            .alloc_block(1, constraints, PlacementPreference::LowestPhysical)
            .err()
    };
    // A period that is not a power of two has no exact mask.
    bounded.physical_boundary = Some(boundary_with(3 * PAGE_SIZE, 0, PAGE_SIZE));
    assert_eq!(rejected(bounded.clone()), Some(AllocError::InvalidParam));
    // An offset of one whole period only names the same window again.
    bounded.physical_boundary = Some(boundary_with(4 * PAGE_SIZE, 4 * PAGE_SIZE, PAGE_SIZE));
    assert_eq!(rejected(bounded.clone()), Some(AllocError::InvalidParam));
    // A transfer longer than the period cannot stay inside one period.
    bounded.physical_boundary = Some(boundary_with(PAGE_SIZE, 0, 2 * PAGE_SIZE));
    assert_eq!(rejected(bounded.clone()), Some(AllocError::InvalidParam));
    // A transfer longer than the block would promise bytes the block does not own.
    bounded.physical_boundary = Some(boundary_with(4 * PAGE_SIZE, 0, 3 * PAGE_SIZE));
    assert_eq!(rejected(bounded), Some(AllocError::InvalidParam));

    let oversized = PageConstraints {
        physical_range: None,
        physical_alignment: PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: None,
        virtual_alignment: PAGE_SIZE,
    };
    assert_eq!(
        buddy
            .alloc_block(
                buddy_slab_allocator::buddy::MAX_ORDER + 1,
                oversized,
                PlacementPreference::LowestPhysical,
            )
            .err(),
        Some(AllocError::InvalidParam)
    );
    assert_eq!(
        buddy.alloc_pages(usize::MAX, PAGE_SIZE).err(),
        Some(AllocError::InvalidParam)
    );
    assert_eq!(
        buddy.alloc_pages(0, PAGE_SIZE).err(),
        Some(AllocError::InvalidParam)
    );

    assert_eq!(buddy.free_pages(), section.free_pages);
    assert_eq!(buddy.allocated_bytes(), 0);
}

#[test]
fn preference_selects_section_and_skips_disjoint_ranges() {
    let mut first = HostRegion::new(region_size(32 * PAGE_SIZE), PAGE_SIZE);
    let mut second = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (first_section, first_physical) = init_buddy(&mut buddy, &mut first);
    // SAFETY: the second host region is disjoint from the first and outlives the
    // allocator.
    unsafe { buddy.add_region(second.as_mut_slice()).unwrap() };
    let second_section = buddy_section_in(&buddy, &second);
    let second_physical = virt_to_phys(second_section.start);
    // Registration order does not decide placement: the fixture keeps the two
    // host allocations apart, so one section owns the lower physical span.
    let (lower, upper) = if first_physical < second_physical {
        (first_section, second_section)
    } else {
        (second_section, first_section)
    };
    // `section(index)` reports physical order, not registration order.
    assert_eq!(buddy.section(0).unwrap().start, lower.start);
    assert_eq!(buddy.section(1).unwrap().start, upper.start);

    let from_low = buddy
        .alloc_block(0, constraints(None), PlacementPreference::LowestPhysical)
        .unwrap();
    assert!(lower.start <= from_low.virtual_start());
    assert!(from_low.virtual_start() < lower.start + lower.size);

    let from_high = buddy
        .alloc_block(0, constraints(None), PlacementPreference::HighestPhysical)
        .unwrap();
    assert!(upper.start <= from_high.virtual_start());
    assert!(from_high.virtual_start() < upper.start + upper.size);

    // A range that touches no section must not silently widen to the others,
    // and a walk that has passed the range stops instead of scanning the rest.
    let orphan = 0x1000..0x2000;
    assert_eq!(
        buddy
            .alloc_block(
                0,
                constraints(Some(orphan)),
                PlacementPreference::LowestPhysical
            )
            .err(),
        Some(AllocError::NoMemory)
    );

    unsafe {
        buddy.dealloc_block(from_low);
        buddy.dealloc_block(from_high);
    }
}

#[test]
fn released_blocks_coalesce_for_larger_requests() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (_section, physical_base) = init_buddy(&mut buddy, &mut region);

    let window = physical_base + 8 * PAGE_SIZE..physical_base + 16 * PAGE_SIZE;
    let mut blocks = Vec::new();
    while let Ok(block) = buddy.alloc_block(
        0,
        constraints(Some(window.clone())),
        PlacementPreference::LowestPhysical,
    ) {
        blocks.push(block);
    }
    assert_eq!(blocks.len(), 8);

    let mut held = Vec::new();
    for (index, block) in blocks.into_iter().enumerate() {
        if index % 2 == 0 {
            // SAFETY: a freshly allocated block is released exactly once here.
            unsafe { buddy.dealloc_block(block) };
        } else {
            held.push(block);
        }
    }
    // Only isolated pages are free, so no two of them can serve one order-1 block.
    assert_eq!(
        buddy
            .alloc_block(
                1,
                constraints(Some(window.clone())),
                PlacementPreference::LowestPhysical
            )
            .err(),
        Some(AllocError::NoMemory)
    );

    for block in held {
        // SAFETY: the remaining blocks are still allocated and released once.
        unsafe { buddy.dealloc_block(block) };
    }
    let pair = buddy
        .alloc_block(
            1,
            constraints(Some(window.clone())),
            PlacementPreference::HighestPhysical,
        )
        .unwrap();
    assert_eq!(pair.order(), 1);
    assert!(window.start <= pair.physical_start());
    assert!(pair.physical_start() + 2 * PAGE_SIZE <= window.end);
    unsafe { buddy.dealloc_block(pair) };
}

#[test]
fn unreachable_residue_inside_a_one_page_window_reports_no_memory() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);

    // Smallest power-of-two page alignment that the section's physical base does
    // not already satisfy: the first page then carries a non-zero residue, while
    // a one-page window leaves no room to reach the next congruent page.
    let physical_pages = physical_base / PAGE_SIZE;
    let alignment_pages = 1usize
        .checked_shl(physical_pages.trailing_zeros() + 1)
        .expect("physical base must not be aligned to every power of two");
    let window = physical_base..physical_base + PAGE_SIZE;

    // The highest preference measures the distance back to the previous
    // congruent page from the last legal start; that distance is larger than the
    // start itself, so the search must report "no candidate" instead of wrapping.
    let highest = buddy.alloc_block(
        0,
        PageConstraints {
            physical_range: Some(window.clone()),
            physical_alignment: alignment_pages * PAGE_SIZE,
            physical_alignment_offset: 0,
            physical_boundary: None,
            virtual_alignment: PAGE_SIZE,
        },
        PlacementPreference::HighestPhysical,
    );
    assert_eq!(highest.err(), Some(AllocError::NoMemory));

    // The lowest direction must agree rather than step past the window.
    let lowest = buddy.alloc_block(
        0,
        PageConstraints {
            physical_range: Some(window),
            physical_alignment: alignment_pages * PAGE_SIZE,
            physical_alignment_offset: 0,
            physical_boundary: None,
            virtual_alignment: PAGE_SIZE,
        },
        PlacementPreference::LowestPhysical,
    );
    assert_eq!(lowest.err(), Some(AllocError::NoMemory));

    assert_eq!(buddy.free_pages(), section.free_pages);
    assert_eq!(buddy.allocated_bytes(), 0);
}

#[test]
fn full_heap_range_keeps_the_order_head_fast_path() {
    let mut region = HostRegion::new(region_size(128 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);
    assert!(section.total_pages >= 8, "test needs at least eight pages");

    // Leave exactly one free block: eight consecutive pages at the section
    // start, everything else stays allocated.
    while buddy.alloc_pages(1, PAGE_SIZE).is_ok() {}
    for page in 0..8 {
        buddy.dealloc_pages(section.start + page * PAGE_SIZE, 1);
    }
    assert_eq!(buddy.free_pages(), 8);

    // A range that contains the whole heap cannot exclude any block, so the
    // request keeps the order-head fast path instead of walking the free list.
    let full_heap = physical_base..physical_base + section.size;
    let head = buddy
        .alloc_block(
            0,
            constraints(Some(full_heap)),
            PlacementPreference::HighestPhysical,
        )
        .unwrap();
    assert_eq!(head.physical_start(), physical_base);
    // SAFETY: the block was just allocated by this allocator and is released once.
    unsafe { buddy.dealloc_block(head) };

    // A range that only clips the heap must fall back to the general candidate
    // and take the last page that still fits.
    let clipped = physical_base..physical_base + 4 * PAGE_SIZE;
    let clipped_block = buddy
        .alloc_block(
            0,
            constraints(Some(clipped)),
            PlacementPreference::HighestPhysical,
        )
        .unwrap();
    assert_eq!(
        clipped_block.physical_start(),
        physical_base + 3 * PAGE_SIZE
    );
    // SAFETY: the block was just allocated by this allocator and is released once.
    unsafe { buddy.dealloc_block(clipped_block) };

    assert_eq!(buddy.free_pages(), 8);
}

#[test]
fn global_allocator_serves_and_releases_constrained_blocks() {
    let _ctx;
    const TEST_HEAP_SIZE: usize = 16 * 1024 * 1024;
    let mut region = HostRegion::new(TEST_HEAP_SIZE, PAGE_SIZE * 4);
    let allocator = GlobalAllocator::<PAGE_SIZE>::new();
    _ctx = init_global(&allocator, &mut region, 1);

    let section = allocator.managed_section(0).unwrap();
    let physical_base = virt_to_phys(section.start);
    let window = physical_base + 16 * PAGE_SIZE..physical_base + 32 * PAGE_SIZE;
    let block = allocator
        .alloc_block(
            2,
            PageConstraints {
                physical_range: Some(window.clone()),
                physical_alignment: PAGE_SIZE,
                physical_alignment_offset: 0,
                physical_boundary: None,
                virtual_alignment: 2 * PAGE_SIZE,
            },
            PlacementPreference::HighestPhysical,
        )
        .unwrap();
    assert_eq!(block.order(), 2);
    assert!(block.virtual_start().is_multiple_of(2 * PAGE_SIZE));
    assert!(window.start <= block.physical_start());
    assert!(block.physical_start() + 4 * PAGE_SIZE <= window.end);

    // SAFETY: the block came from this allocator and is released once.
    unsafe { allocator.dealloc_block(block) };
    assert_eq!(
        allocator.managed_section(0).unwrap().free_pages,
        section.free_pages
    );
}

#[test]
fn physical_offset_selects_a_shifted_grid_start() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);
    let free_pages = buddy.free_pages();

    // A page offset inside a four-page alignment leaves only one page in four as
    // a legal start, and the same request still demands a two-page virtual
    // start. The fixture relates the two spaces by an odd number of pages, so
    // the shifted physical grid and the virtual grid stay satisfiable while
    // remaining two different checks.
    let block = buddy
        .alloc_block(
            0,
            PageConstraints {
                physical_range: None,
                physical_alignment: OFFSET_ALIGN,
                physical_alignment_offset: OFFSET,
                physical_boundary: None,
                virtual_alignment: 2 * PAGE_SIZE,
            },
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert_eq!(block.physical_start() % OFFSET_ALIGN, OFFSET);
    assert!(block.virtual_start().is_multiple_of(2 * PAGE_SIZE));
    // SAFETY: the block was just allocated by this allocator and is released once.
    unsafe { buddy.dealloc_block(block) };

    // Only one page of a three-page window carries the requested remainder, so
    // the shifted grid has to be reached by the candidate arithmetic instead of
    // by taking the first page that fits the range.
    let align_pages = OFFSET_ALIGN / PAGE_SIZE;
    let first_congruent = (OFFSET / PAGE_SIZE + align_pages
        - (physical_base / PAGE_SIZE) % align_pages)
        % align_pages;
    let window_start = physical_base + first_congruent.saturating_sub(1) * PAGE_SIZE;
    let window = window_start..window_start + 3 * PAGE_SIZE;
    let windowed = buddy
        .alloc_block(
            0,
            PageConstraints {
                physical_range: Some(window),
                physical_alignment: OFFSET_ALIGN,
                physical_alignment_offset: OFFSET,
                physical_boundary: None,
                virtual_alignment: PAGE_SIZE,
            },
            PlacementPreference::LowestPhysical,
        )
        .unwrap();
    assert_eq!(
        windowed.physical_start(),
        physical_base + first_congruent * PAGE_SIZE
    );
    // The linear map relates both addresses through the section's own offset.
    assert_eq!(
        windowed.virtual_start(),
        section.start + first_congruent * PAGE_SIZE
    );
    // SAFETY: the block was just allocated by this allocator and is released once.
    unsafe { buddy.dealloc_block(windowed) };
    assert_eq!(buddy.free_pages(), free_pages);
}

#[test]
fn window_whose_offset_page_fails_virtual_alignment_reports_no_memory() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);
    let free_pages = buddy.free_pages();

    // The only page of this one-page window carries the requested physical
    // remainder, so the virtual requirement decides the request. Deriving the
    // virtual alignment from that page's own address makes the pair
    // unsatisfiable without depending on the fixture's numeric map offset: the
    // next power of two above the page's largest aligned divisor cannot divide
    // it and is still a legal alignment of at least one base page.
    let align_pages = OFFSET_ALIGN / PAGE_SIZE;
    let first_congruent = (OFFSET / PAGE_SIZE + align_pages
        - (physical_base / PAGE_SIZE) % align_pages)
        % align_pages;
    let physical_start = physical_base + first_congruent * PAGE_SIZE;
    let virtual_start = section.start + first_congruent * PAGE_SIZE;
    let virtual_alignment = 1usize
        .checked_shl(virtual_start.trailing_zeros() + 1)
        .expect("a window page must not be aligned to every power of two");
    assert!(
        !virtual_start.is_multiple_of(virtual_alignment),
        "the window page must fail the virtual requirement",
    );

    let window = physical_start..physical_start + PAGE_SIZE;
    // Both search directions have to agree, and neither may touch the heap.
    for preference in [
        PlacementPreference::LowestPhysical,
        PlacementPreference::HighestPhysical,
    ] {
        let result = buddy.alloc_block(
            0,
            PageConstraints {
                physical_range: Some(window.clone()),
                physical_alignment: OFFSET_ALIGN,
                physical_alignment_offset: OFFSET,
                physical_boundary: None,
                virtual_alignment,
            },
            preference,
        );
        assert_eq!(result.err(), Some(AllocError::NoMemory));
    }
    assert_eq!(buddy.free_pages(), free_pages);
    assert_eq!(buddy.allocated_bytes(), 0);
}

#[test]
fn physical_boundary_moves_both_ends_onto_accepted_starts() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (section, physical_base) = init_buddy(&mut buddy, &mut region);
    let free_pages = buddy.free_pages();

    // A fresh section holds one large free block, so both preferences start at an
    // end of the window instead of at a page an earlier split left free. Its page
    // 8 sits six pages and 1234 bytes into a period, which the boundary refuses:
    // the four-page transfer would cross the next period. A four-page block is
    // the carrier that transfer needs, so every accepted block starts 1234 bytes
    // into a period and the next four-page step repeats the refused phase.
    let boundary = boundary_with_phase_at(physical_base, 8, 6 * PAGE_SIZE + TRANSLATION_RESIDUE);
    let window = physical_base + 8 * PAGE_SIZE..physical_base + 28 * PAGE_SIZE;
    let request = || PageConstraints {
        physical_range: Some(window.clone()),
        physical_alignment: PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: Some(boundary),
        virtual_alignment: PAGE_SIZE,
    };

    // The lowest accepted start is page 12: page 8 is refused, and the next
    // four-page step lands on the accepted phase.
    let low = buddy
        .alloc_block(2, request(), PlacementPreference::LowestPhysical)
        .unwrap();
    assert_eq!(low.order(), 2);
    assert_eq!(low.physical_start(), physical_base + 12 * PAGE_SIZE);
    // The linear map relates both addresses through the section's own offset.
    assert_eq!(low.virtual_start(), section.start + 12 * PAGE_SIZE);

    // The highest four-page start of the window is page 24, which is refused as
    // well, so the search steps down to the accepted phase at page 20 instead of
    // reporting no memory.
    let high = buddy
        .alloc_block(2, request(), PlacementPreference::HighestPhysical)
        .unwrap();
    assert_eq!(high.order(), 2);
    assert_eq!(high.physical_start(), physical_base + 20 * PAGE_SIZE);
    assert_eq!(high.virtual_start(), section.start + 20 * PAGE_SIZE);

    unsafe {
        buddy.dealloc_block(low);
        buddy.dealloc_block(high);
    }
    assert_eq!(buddy.free_pages(), free_pages);
}

#[test]
fn unsatisfiable_physical_boundary_reports_no_memory() {
    let mut region = HostRegion::new(region_size(64 * PAGE_SIZE), PAGE_SIZE);
    let mut buddy = BuddyAllocator::<PAGE_SIZE>::new();
    let (_section, physical_base) = init_buddy(&mut buddy, &mut region);
    let free_pages = buddy.free_pages();

    // A two-page block advances the phase by a whole period, so every accepted
    // page of this section repeats the refused phase: no start is legal even
    // though a one-page transfer would have fitted most of them.
    let period = 2 * PAGE_SIZE;
    // The phase is compared against `usize` addresses below, so it must carry a
    // concrete width instead of an inferred integer literal.
    let repeated_phase: usize = 6000;
    let repeated = PageConstraints {
        physical_range: None,
        physical_alignment: PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: Some(PhysicalBoundary {
            period: NonZeroUsize::new(period).expect("the period is not zero"),
            // `physical_base` sits at `repeated_phase` in its period.
            offset: repeated_phase.wrapping_sub(physical_base) & (period - 1),
            length: NonZeroUsize::new(PAGE_SIZE).expect("the transfer is not zero"),
        }),
        virtual_alignment: PAGE_SIZE,
    };
    assert!(
        repeated_phase > period - PAGE_SIZE,
        "the refused phase must sit in the transfer-sized tail"
    );
    assert_eq!(
        buddy
            .alloc_block(1, repeated, PlacementPreference::LowestPhysical)
            .err(),
        Some(AllocError::NoMemory)
    );

    // The accepted start can also lie outside the requested window: page 8 is the
    // only four-page start the window holds and it is refused, while the next
    // candidate (page 12) already sits outside it, so neither direction may widen
    // the window.
    let boundary = boundary_with_phase_at(physical_base, 8, 4 * PAGE_SIZE + TRANSLATION_RESIDUE);
    let refused = PageConstraints {
        physical_range: Some(physical_base + 8 * PAGE_SIZE..physical_base + 12 * PAGE_SIZE),
        physical_alignment: PAGE_SIZE,
        physical_alignment_offset: 0,
        physical_boundary: Some(boundary),
        virtual_alignment: PAGE_SIZE,
    };
    for preference in [
        PlacementPreference::LowestPhysical,
        PlacementPreference::HighestPhysical,
    ] {
        assert_eq!(
            buddy.alloc_block(2, refused.clone(), preference).err(),
            Some(AllocError::NoMemory)
        );
    }

    // The refused requests leave the heap, its free lists and the page metadata
    // exactly as they were.
    assert_eq!(buddy.free_pages(), free_pages);
    assert_eq!(buddy.allocated_bytes(), 0);
}
