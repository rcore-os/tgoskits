//! Pure mathematical views for published memory areas and their free coverage.

use vstd::prelude::*;

use crate::{MappingBackend, MemoryArea};

verus! {

use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;

pub use crate::{area_end_value, area_start_value};

pub open spec fn area_nonempty<B: MappingBackend>(area: &MemoryArea<B>) -> bool {
    area_start_value(area) < area_end_value(area)
}

pub open spec fn area_covers_value<B: MappingBackend>(area: &MemoryArea<B>, x: int) -> bool {
    area_start_value(area) <= x && x < area_end_value(area)
}

pub open spec fn areas_cover<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    x: int,
) -> bool {
    exists|key: B::Addr|
        #[trigger] areas.dom().contains(key) && area_covers_value(&areas[key], x)
}

pub open spec fn areas_well_formed<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
) -> bool {
    &&& forall|key: B::Addr| #[trigger] areas.dom().contains(key) ==> {
        &&& area_start_value(&areas[key]) == addr_to_usize(key)
        &&& area_nonempty(&areas[key])
    }
    &&& forall|left: B::Addr, right: B::Addr|
        #[trigger] areas.dom().contains(left) && #[trigger] areas.dom().contains(right)
            && addr_to_usize(left) < addr_to_usize(right)
            ==> area_end_value(&areas[left]) <= area_start_value(&areas[right])
}

pub open spec fn area_overlaps_range<B: MappingBackend>(
    area: &MemoryArea<B>,
    range_start: int,
    range_end: int,
) -> bool {
    vstd::math::max(area_start_value(area), range_start)
        < vstd::math::min(area_end_value(area), range_end)
}

pub open spec fn areas_overlap_range<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    range_start: int,
    range_end: int,
) -> bool {
    exists|key: B::Addr| #[trigger] areas.dom().contains(key)
        && area_overlaps_range(&areas[key], range_start, range_end)
}

pub open spec fn area_range_covers<B: MappingBackend>(
    area: &MemoryArea<B>,
    range_start: int,
    range_end: int,
    x: int,
) -> bool {
    area_covers_value(area, x)
        && area_start_value(area) <= range_start
        && range_end <= area_end_value(area)
}

pub open spec fn areas_cover_interval<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    range_start: int,
    range_end: int,
    x: int,
) -> bool {
    exists|key: B::Addr| #[trigger] areas.dom().contains(key)
        && area_range_covers(&areas[key], range_start, range_end, x)
}

pub open spec fn numeric_max_addr<A: core::convert::Into<usize>>(a: A, b: A) -> usize {
    if ax_memory_addr::verification::addr_to_usize(a)
        >= ax_memory_addr::verification::addr_to_usize(b)
    {
        ax_memory_addr::verification::addr_usize(a)
    } else {
        ax_memory_addr::verification::addr_usize(b)
    }
}

pub(crate) open spec fn find_free_area_matches_gap_index<B: MappingBackend>(
    gaps: &crate::gaps::GapIndex,
    hint: B::Addr,
    size: usize,
    limit: ax_memory_addr::AddrRange<B::Addr>,
    align: usize,
    ret: Option<B::Addr>,
) -> bool {
    crate::gaps::index_verification::gap_index_find_returns_lowest_candidate(
        &gaps.root,
        gaps.tail_start,
        numeric_max_addr(hint, limit.start),
        ax_memory_addr::verification::addr_usize(limit.end),
        size,
        align,
        match ret {
            Some(addr) => Some(ax_memory_addr::verification::addr_usize(addr)),
            None => None,
        },
    )
}


pub open spec fn witness_interval_covers(start: int, end: int, x: int) -> bool {
    start <= x && x < end
}

pub proof fn witness_unmap_crosses_gap_contiguous() {
    let _left_start: int = 1;
    let _left_end: int = 5;
    let _right_start: int = 7;
    let _right_end: int = 10;
    let unmap_start: int = 3;
    let unmap_end: int = 8;
    assert(witness_interval_covers(_left_start, _left_end, 1));
    assert(witness_interval_covers(_right_start, _right_end, 9));
    assert(witness_interval_covers(unmap_start, unmap_end, 5));
    assert(witness_interval_covers(unmap_start, unmap_end, 7));
    assert(!witness_interval_covers(unmap_start, unmap_end, unmap_end));
    assert(unmap_end - unmap_start == 5);
}

pub proof fn witness_extend_rollback_boundary() {
    let old_end: int = 3;
    let additional: int = 2;
    let new_end: int = old_end + additional;
    let next_start: int = 5;
    assert(new_end == next_start);
    assert(witness_interval_covers(old_end, new_end, old_end));
    assert(!witness_interval_covers(old_end, new_end, new_end));
    assert(witness_interval_covers(next_start, 7, next_start));
    assert(!witness_interval_covers(old_end, new_end, next_start));
}

pub proof fn witness_metadata_middle_replacement() {
    let old_start: int = 1;
    let old_end: int = 7;
    let middle_start: int = 3;
    let middle_end: int = 5;
    assert(old_start <= middle_start && middle_start < middle_end
        && middle_end <= old_end);
    assert(witness_interval_covers(old_start, middle_start, 2));
    assert(witness_interval_covers(middle_end, old_end, 6));
    assert(!witness_interval_covers(middle_start, middle_end, 1));
    assert(witness_interval_covers(middle_start, middle_end, 4));
}

pub proof fn witness_protect_intersection_clips() {
    let area_start: int = 1;
    let area_end: int = 7;
    let range_start: int = 3;
    let range_end: int = 5;
    assert(vstd::math::max(area_start, range_start) == 3);
    assert(vstd::math::min(area_end, range_end) == 5);
    assert(witness_interval_covers(3, 5, 4));
    assert(!witness_interval_covers(3, 5, 5));
}

pub proof fn witness_clear_success_empty() {
    let empty: Map<int, int> = Map::empty();
    assert(empty.dom().len() == 0);
    assert(empty.dom().is_empty());
}

pub proof fn witness_map_rejects_overlap_without_force() {
    assert(witness_interval_covers(1, 5, 3));
    assert(witness_interval_covers(3, 8, 4));
    assert(witness_interval_covers(1, 5, 4));
}

} // verus!
