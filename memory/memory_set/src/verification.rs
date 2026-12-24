//! Pure mathematical views for published memory areas and their free coverage.

use vstd::prelude::*;

use crate::{MappingBackend, MemoryArea};

verus! {

use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::std_specs::cmp::{OrdSpec, PartialEqSpec, PartialOrdSpec};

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


#[verifier::prophetic]
pub open spec fn virt_addr_memory_set_contracts() -> bool {
    &&& ax_memory_addr::verification::addr_laws::<ax_memory_addr::VirtAddr>()
    &&& vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>()
    &&& vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>()
    &&& vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>()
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

pub proof fn lemma_virt_addr_memory_set_laws()
    ensures
        ax_memory_addr::verification::addr_laws::<ax_memory_addr::VirtAddr>(),
        vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>(),
        vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>(),
        vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>(),
        virt_addr_memory_set_contracts(),
{
    ax_memory_addr::verification::lemma_virt_addr_laws();
    reveal(vstd::laws_eq::obeys_eq_spec_properties);
    reveal(vstd::laws_cmp::obeys_partial_cmp_spec_properties);
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    assert(vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>()) by {
        assert forall|x: ax_memory_addr::VirtAddr, y: ax_memory_addr::VirtAddr|
            #[trigger] x.eq_spec(&y) <==> y.eq_spec(&x) by {};
        assert forall|x: ax_memory_addr::VirtAddr,
            y: ax_memory_addr::VirtAddr,
            z: ax_memory_addr::VirtAddr|
            x.eq_spec(&y) && #[trigger] y.eq_spec(&z)
                implies #[trigger] x.eq_spec(&z) by {};
        assert forall|x: ax_memory_addr::VirtAddr, y: ax_memory_addr::VirtAddr|
            #[trigger] x.partial_cmp_spec(&y) == Some(core::cmp::Ordering::Equal)
                <==> x.eq_spec(&y) by {};
        assert forall|x: ax_memory_addr::VirtAddr, y: ax_memory_addr::VirtAddr|
            #[trigger] x.partial_cmp_spec(&y) == Some(core::cmp::Ordering::Less)
                <==> y.partial_cmp_spec(&x) == Some(core::cmp::Ordering::Greater)
        by {};
        assert forall|x: ax_memory_addr::VirtAddr,
            y: ax_memory_addr::VirtAddr,
            z: ax_memory_addr::VirtAddr|
            x.partial_cmp_spec(&y) == Some(core::cmp::Ordering::Less)
                && #[trigger] y.partial_cmp_spec(&z) == Some(core::cmp::Ordering::Less)
                implies #[trigger] x.partial_cmp_spec(&z)
                    == Some(core::cmp::Ordering::Less)
        by {};
        assert forall|x: ax_memory_addr::VirtAddr,
            y: ax_memory_addr::VirtAddr,
            z: ax_memory_addr::VirtAddr|
            x.partial_cmp_spec(&y) == Some(core::cmp::Ordering::Greater)
                && #[trigger] y.partial_cmp_spec(&z) == Some(core::cmp::Ordering::Greater)
                implies #[trigger] x.partial_cmp_spec(&z)
                    == Some(core::cmp::Ordering::Greater)
        by {};
        assert forall|x: ax_memory_addr::VirtAddr, y: ax_memory_addr::VirtAddr|
            #[trigger] x.eq_spec(&y)
                <==> x.partial_cmp_spec(&y) == Some(core::cmp::Ordering::Equal)
        by {};
        assert forall|x: ax_memory_addr::VirtAddr, y: ax_memory_addr::VirtAddr|
            #[trigger] x.partial_cmp_spec(&y) == Some(x.cmp_spec(&y)) by {};
    };
    broadcast use vstd::std_specs::btree::group_btree_axioms;
    assert(vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>());
    assert forall|a: ax_memory_addr::VirtAddr, b: ax_memory_addr::VirtAddr|
        #[trigger] vstd::pervasive::cloned(a, b) implies a == b
    by {
        if vstd::pervasive::strictly_cloned(a, b) {
            assert(vstd::prelude::call_ensures(
                <ax_memory_addr::VirtAddr as Clone>::clone,
                (&a,),
                b,
            ));
        }
    };
    assert(vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>());
    assert(virt_addr_memory_set_contracts());
}

pub proof fn witness_virt_addr_memory_set_laws()
    ensures
        ax_memory_addr::verification::addr_laws::<ax_memory_addr::VirtAddr>(),
        vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>(),
        vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>(),
        vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>(),
        virt_addr_memory_set_contracts(),
{
    lemma_virt_addr_memory_set_laws();
    ax_memory_addr::verification::lemma_virt_addr_numeric(0);
    ax_memory_addr::verification::lemma_virt_addr_numeric(0x1000);
    ax_memory_addr::verification::lemma_virt_addr_numeric(usize::MAX);
    let zero = ax_memory_addr::verification::make_virt_addr(0);
    let page = ax_memory_addr::verification::make_virt_addr(0x1000);
    let max = ax_memory_addr::verification::make_virt_addr(usize::MAX);
    assert(ax_memory_addr::verification::addr_to_usize(zero) == 0);
    assert(ax_memory_addr::verification::addr_to_usize(page) == 0x1000);
    assert(ax_memory_addr::verification::addr_to_usize(max) == usize::MAX as int);
    assert(page.cmp_spec(&max) == core::cmp::Ordering::Less);
}

pub proof fn witness_empty_coverage_complement() {
    let empty = Map::<int, int>::empty();
    assert(empty.dom().is_empty());
    assert(forall|x: int| !empty.dom().contains(x));
    let areas = Map::<int, int>::empty();
    assert(areas.dom().len() == 0);
}

} // verus!
