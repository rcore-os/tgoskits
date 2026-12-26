//! Pure mathematical views for published memory areas and their free coverage.

use vstd::prelude::*;

use crate::{MappingBackend, MemoryArea};

verus! {

use ax_memory_addr::verification::{addr_to_usize, addr_usize};
use vstd::map::Map;
use vstd::std_specs::cmp::{OrdSpec, PartialEqSpec, PartialOrdSpec};

use crate::gaps::{
    GapIndex, gap_index_free, gap_index_ok, index_verification as iv, request_is_valid,
};

broadcast use {
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
};

pub use crate::{area_end_value, area_start_value};

/// Minimal proof-only backend used to instantiate specification-level
/// scenarios without claiming any page-table behavior.
#[derive(Clone)]
pub struct WitnessBackend;

impl MappingBackend for WitnessBackend {
    type Addr = usize;
    type Flags = usize;
    type MutationContext = ();
    type PageTable = ();

    fn map(
        &self,
        _start: usize,
        _size: usize,
        _flags: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn unmap(
        &self,
        _start: usize,
        _size: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn protect(
        &self,
        _start: usize,
        _size: usize,
        _new_flags: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn split(&mut self, _align_diff: usize) -> Option<Self> {
        None
    }
}

pub open spec fn witness_area(start: usize, end: usize) -> MemoryArea<WitnessBackend> {
    crate::area::memory_area_spec(
        ax_memory_addr::AddrRange { start, end },
        0usize,
        0usize,
        0usize,
        WitnessBackend,
    )
}

/// Minimal proof-only backend whose address type is the concrete 64-bit
/// `ax_memory_addr::VirtAddr` instance used by the transaction contracts.
#[derive(Clone)]
pub struct VirtAddrWitnessBackend;

impl MappingBackend for VirtAddrWitnessBackend {
    type Addr = ax_memory_addr::VirtAddr;
    type Flags = usize;
    type MutationContext = ();
    type PageTable = ();

    fn map(
        &self,
        _start: ax_memory_addr::VirtAddr,
        _size: usize,
        _flags: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn unmap(
        &self,
        _start: ax_memory_addr::VirtAddr,
        _size: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn protect(
        &self,
        _start: ax_memory_addr::VirtAddr,
        _size: usize,
        _new_flags: usize,
        _context: &mut (),
        _page_table: &mut (),
    ) -> bool {
        false
    }

    fn split(&mut self, _align_diff: usize) -> Option<Self> {
        None
    }
}

proof fn lemma_witness_area_props(start: usize, end: usize)
    ensures
        area_start_value(&witness_area(start, end)) == start as int,
        area_end_value(&witness_area(start, end)) == end as int,
        crate::area_flags(&witness_area(start, end)) == 0usize,
        crate::area_reported_flags(&witness_area(start, end)) == 0usize,
        crate::area_max_flags(&witness_area(start, end)) == 0usize,
{
    crate::area::lemma_memory_area_spec(
        ax_memory_addr::AddrRange { start, end },
        0usize,
        0usize,
        0usize,
        WitnessBackend,
    );
    assert(witness_area(start, end) == crate::area::memory_area_spec(
        ax_memory_addr::AddrRange { start, end },
        0usize,
        0usize,
        0usize,
        WitnessBackend,
    ));
}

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

/// Placement of a valid request. Mathematical addition keeps overflow from
/// making an out-of-domain suffix look empty.
pub open spec fn areas_free_candidate<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    start: int,
) -> bool {
    &&& lower as int <= start
    &&& start + size as int <= upper as int
    &&& start % (align as int) == 0
    &&& forall|x: int| #![trigger areas_cover(areas, x)]
        start <= x < start + size as int ==> !areas_cover(areas, x)
}

/// First fit in the complement of the published areas, independently of the gap index.
pub open spec fn find_free_area_matches_areas<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    hint: B::Addr,
    size: usize,
    limit: ax_memory_addr::AddrRange<B::Addr>,
    align: usize,
    ret: Option<B::Addr>,
) -> bool {
    let lower = numeric_max_addr(hint, limit.start);
    let upper = addr_usize(limit.end);
    if request_is_valid(lower, upper, size, align) {
        match ret {
            Some(addr) => {
                let start = addr_to_usize(addr);
                &&& areas_free_candidate(areas, lower, upper, size, align, start)
                &&& forall|y: int| #[trigger] areas_free_candidate(areas, lower, upper, size, align, y)
                    ==> start <= y
            },
            None => forall|y: int| #![trigger areas_free_candidate(areas, lower, upper, size, align, y)]
                !areas_free_candidate(areas, lower, upper, size, align, y),
        }
    } else {
        ret is None
    }
}

pub(crate) proof fn lemma_find_free_area_matches_areas<B: MappingBackend>(
    gaps: &GapIndex,
    areas: Map<B::Addr, MemoryArea<B>>,
    hint: B::Addr,
    size: usize,
    limit: ax_memory_addr::AddrRange<B::Addr>,
    align: usize,
    ret: Option<B::Addr>,
)
    requires
        gap_index_ok(gaps),
        forall|x: int| 0 <= x < usize::MAX as int ==> (
            #[trigger] gap_index_free(gaps, x) <==> !areas_cover(areas, x)
        ),
        find_free_area_matches_gap_index::<B>(gaps, hint, size, limit, align, ret),
    ensures
        find_free_area_matches_areas(areas, hint, size, limit, align, ret),
{
    let lower = numeric_max_addr(hint, limit.start);
    let upper = addr_usize(limit.end);
    if !request_is_valid(lower, upper, size, align) {
        assert(ret is None);
        return;
    }

    let root = &gaps.root;
    let tail = gaps.tail_start;
    assert forall|y: int| #[trigger] areas_free_candidate(areas, lower, upper, size, align, y)
        <==> iv::index_candidate(root, tail, lower, upper, size, align, y)
    by {
        iv::lemma_index_candidate_matches_pointwise_free(root, tail, lower, upper, size, align, y);
        if iv::index_pointwise_candidate(root, tail, lower, upper, size, align, y) {
            assert forall|x: int| #![trigger areas_cover(areas, x)]
                y <= x < y + size as int implies !areas_cover(areas, x)
            by {
                assert(0 <= x < usize::MAX as int);
                assert(iv::range_covers(y, y + size as int, x));
                assert(iv::index_free(root, tail, x));
                assert(gap_index_free(gaps, x));
            };
        }
        if areas_free_candidate(areas, lower, upper, size, align, y) {
            assert forall|x: int| iv::range_covers(y, y + size as int, x)
                implies #[trigger] iv::index_free(root, tail, x)
            by {
                assert(0 <= x < usize::MAX as int);
                assert(!areas_cover(areas, x));
                assert(gap_index_free(gaps, x));
            };
        }
    };

    match ret {
        Some(addr) => {
            let start = addr_to_usize(addr);
            assert(iv::index_candidate(root, tail, lower, upper, size, align, start));
            assert(areas_free_candidate(areas, lower, upper, size, align, start));
            assert forall|y: int| #[trigger] areas_free_candidate(areas, lower, upper, size, align, y)
                implies start <= y
            by {
                assert(iv::index_candidate(root, tail, lower, upper, size, align, y));
            };
        },
        None => {
            assert forall|y: int| #[trigger] areas_free_candidate(areas, lower, upper, size, align, y)
                implies false
            by {
                assert(iv::index_candidate(root, tail, lower, upper, size, align, y));
            };
        },
    }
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
    lemma_witness_area_props(1, 5);
    lemma_witness_area_props(7, 10);
    lemma_witness_area_props(1, 3);
    lemma_witness_area_props(8, 10);
    let a1 = witness_area(1, 5);
    let a7 = witness_area(7, 10);
    let b1 = witness_area(1, 3);
    let b8 = witness_area(8, 10);
    let m1 = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(1usize, a1);
    let old = m1.insert(7usize, a7);
    let m2 = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(1usize, b1);
    let new = m2.insert(8usize, b8);
    assert(old.dom().contains(1usize));
    assert(old.dom().contains(7usize));
    assert(old[1usize] == a1);
    assert(old[7usize] == a7);
    assert(new.dom().contains(1usize));
    assert(new.dom().contains(8usize));
    assert(new[1usize] == b1);
    assert(new[8usize] == b8);
    assert(area_start_value(&old[1usize]) == 1);
    assert(area_end_value(&old[1usize]) == 5);
    assert(area_start_value(&old[7usize]) == 7);
    assert(area_end_value(&old[7usize]) == 10);
    assert(area_start_value(&new[1usize]) == 1);
    assert(area_end_value(&new[1usize]) == 3);
    assert(area_start_value(&new[8usize]) == 8);
    assert(area_end_value(&new[8usize]) == 10);
    assert(areas_well_formed(old));
    assert(areas_well_formed(new));
    assert(areas_cover(old, 4)) by {
        assert(old.dom().contains(1usize));
        assert(area_covers_value(&old[1usize], 4));
    };
    assert(!areas_cover(new, 4));
    assert(areas_cover(new, 1)) by {
        assert(new.dom().contains(1usize));
        assert(area_covers_value(&new[1usize], 1));
    };
    assert(areas_cover(new, 9)) by {
        assert(new.dom().contains(8usize));
        assert(area_covers_value(&new[8usize], 9));
    };
    assert(crate::set::unmap_areas_result(old, new, 3, 8));
    let limit = ax_memory_addr::AddrRange { start: 1usize, end: 10usize };
    // The old hole and both released fragments must form one five-byte fit.
    assert(request_is_valid(1, 10, 5, 1)) by (compute);
    assert(areas_free_candidate(new, 1, 10, 5, 1, 3));
    assert forall|y: int| #[trigger] areas_free_candidate(new, 1, 10, 5, 1, y)
        implies 3 <= y
    by {
        if y < 3 {
            assert(area_covers_value(&new[1usize], y));
            assert(areas_cover(new, y));
            assert(!areas_cover(new, y));
        }
    };
    assert(find_free_area_matches_areas::<WitnessBackend>(new, 1usize, 5, limit, 1, Some(3usize)));
}

pub proof fn witness_extend_rollback_boundary() {
    lemma_witness_area_props(0x1000, 0x3000);
    lemma_witness_area_props(0x5000, 0x7000);
    lemma_witness_area_props(0x1000, 0x5000);
    let a1 = witness_area(0x1000, 0x3000);
    let a5 = witness_area(0x5000, 0x7000);
    let e1 = witness_area(0x1000, 0x5000);
    let b1 = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(0x1000usize, a1);
    let before = b1.insert(0x5000usize, a5);
    let e_map = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(0x1000usize, e1);
    let extended = e_map.insert(0x5000usize, a5);
    let rb1 = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(0x1000usize, a1);
    let rolled_back = rb1.insert(0x5000usize, a5);
    assert(before.dom().contains(0x1000usize));
    assert(before[0x1000usize] == a1);
    assert(extended.dom().contains(0x1000usize));
    assert(extended[0x1000usize] == e1);
    assert(rolled_back.dom().contains(0x1000usize));
    assert(rolled_back[0x1000usize] == a1);
    assert(area_end_value(&a1) == 0x3000);
    assert(area_end_value(&e1) == 0x5000);
    assert(crate::area_size(&a1) == 0x2000);
    assert(crate::area_size(&e1) == 0x4000);
    assert(crate::set::extend_area_applied(
        before,
        extended,
        0x1000usize,
        0x2000,
    ));
    assert(crate::set::rollback_extend_applied(
        extended,
        rolled_back,
        0x1000usize,
        0x2000,
    ));
    assert(areas_well_formed(before));
    assert(areas_well_formed(extended));
    assert(areas_well_formed(rolled_back));
    // Growing a third page would overlap the next area instead of just touching it.
    assert(before.dom().contains(0x5000usize));
    assert(before[0x5000usize] == a5);
    assert(area_overlaps_range(&before[0x5000usize], 0x3000, 0x6000));
    assert(areas_overlap_range(before, 0x3000, 0x6000));
    let limit = ax_memory_addr::AddrRange { start: 0x1000usize, end: 0x7000usize };
    assert(request_is_valid(0x1000, 0x7000, 0x2000, 0x1000)) by (compute);
    assert forall|y: int| #[trigger] areas_free_candidate(
        extended, 0x1000, 0x7000, 0x2000, 0x1000, y,
    ) implies false by {
        if y < 0x5000 {
            assert(extended.dom().contains(0x1000usize));
            assert(area_covers_value(&extended[0x1000usize], y));
            assert(areas_cover(extended, y));
        } else {
            assert(extended.dom().contains(0x5000usize));
            assert(extended[0x5000usize] == a5);
            assert(area_covers_value(&extended[0x5000usize], y));
            assert(areas_cover(extended, y));
        }
        assert(!areas_cover(extended, y));
    };
    assert(find_free_area_matches_areas::<WitnessBackend>(
        extended, 0x1000usize, 0x2000, limit, 0x1000, None,
    ));
    assert(areas_free_candidate(rolled_back, 0x1000, 0x7000, 0x2000, 0x1000, 0x3000));
    assert forall|y: int| #[trigger] areas_free_candidate(
        rolled_back, 0x1000, 0x7000, 0x2000, 0x1000, y,
    ) implies 0x3000 <= y by {
        if y < 0x3000 {
            assert(area_covers_value(&rolled_back[0x1000usize], y));
            assert(areas_cover(rolled_back, y));
            assert(!areas_cover(rolled_back, y));
        }
    };
    assert(find_free_area_matches_areas::<WitnessBackend>(
        rolled_back, 0x1000usize, 0x2000, limit, 0x1000, Some(0x3000usize),
    ));
}

pub proof fn witness_metadata_middle_replacement() {
    lemma_witness_area_props(1, 7);
    lemma_witness_area_props(3, 5);
    lemma_witness_area_props(1, 3);
    lemma_witness_area_props(5, 7);
    let before = Map::<usize, MemoryArea<WitnessBackend>>::empty()
        .insert(1usize, witness_area(1, 7));
    let replacement = witness_area(3, 5);
    let after = Map::<usize, MemoryArea<WitnessBackend>>::empty()
        .insert(1usize, witness_area(1, 3))
        .insert(3usize, witness_area(3, 5))
        .insert(5usize, witness_area(5, 7));
    assert(crate::set::metadata_replacement_result(
        before, after, replacement, 1usize,
    ));
    assert(areas_well_formed(before));
    assert(areas_well_formed(after));
    assert(witness_interval_covers(1, 3, 1));
    assert(witness_interval_covers(5, 7, 6));
}

pub proof fn witness_protect_intersection_clips() {
    lemma_witness_area_props(1, 7);
    let old = Map::<usize, MemoryArea<WitnessBackend>>::empty()
        .insert(1usize, witness_area(1, 7));
    assert(crate::set::protect_op_valid(
        old,
        1usize,
        1usize,
        7usize,
        0usize,
        0,
        10,
    ));
    assert(crate::set::protect_op_valid(
        old,
        1usize,
        3usize,
        5usize,
        0usize,
        3,
        5,
    ));
    assert(witness_interval_covers(3, 5, 4));
    assert(!witness_interval_covers(3, 5, 5));
}

pub proof fn witness_clear_success_empty() {
    let empty = Map::<usize, MemoryArea<WitnessBackend>>::empty();
    assert(empty.dom().len() == 0);
    assert(empty.dom().is_empty());
    assert(!areas_cover(empty, 0));
    assert(!areas_cover(empty, 0x1000));
}

pub proof fn witness_map_rejects_overlap_without_force() {
    lemma_witness_area_props(1, 5);
    let a1 = witness_area(1, 5);
    let old = Map::<usize, MemoryArea<WitnessBackend>>::empty().insert(1usize, a1);
    assert(old.dom().contains(1usize));
    assert(old[1usize] == a1);
    assert(area_start_value(&old[1usize]) == 1);
    assert(area_end_value(&old[1usize]) == 5);
    assert(areas_overlap_range(old, 3, 8)) by {
        assert(old.dom().contains(1usize));
        assert(area_overlaps_range(&old[1usize], 3, 8));
    };
    assert(areas_overlap_range(old, 1, 5)) by {
        assert(old.dom().contains(1usize));
        assert(area_overlaps_range(&old[1usize], 1, 5));
    };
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

/// The configured verification target is 64-bit `x86_64-unknown-linux-gnu`,
/// where `usize::MAX == 2^64 - 1`.  The concrete address instance also
/// supplies the alignment and checked arithmetic witnesses consumed through
/// the generic `MemoryAddr` contracts by `MemorySet`.
pub proof fn witness_concrete_virt_addr_memory_set_contracts()
    ensures
        virt_addr_memory_set_contracts(),
        ax_memory_addr::verification::addr_laws::<ax_memory_addr::VirtAddr>(),
        vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>(),
        vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>(),
        vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>(),
{
    let _backend = VirtAddrWitnessBackend;
    lemma_virt_addr_memory_set_laws();
    ax_memory_addr::verification::witness_virt_addr_checked_arithmetic();
    ax_memory_addr::verification::witness_virt_addr_alignment();
    assert(virt_addr_memory_set_contracts());
}

pub proof fn witness_empty_coverage_complement<B: MappingBackend>() {
    let areas = Map::<B::Addr, MemoryArea<B>>::empty();
    assert(areas.dom().is_empty());
    assert(areas.dom().len() == 0);
    assert forall|x: int| !areas_cover(areas, x) by {
        if areas_cover(areas, x) {
            let key = choose|key: B::Addr|
                areas.dom().contains(key)
                    && area_covers_value(&areas[key], x);
            assert(areas.dom().contains(key));
            assert(false);
        }
    };
}

} // verus!

/// Executable witness for the concrete `VirtAddr` address instance: it
/// instantiates `MemorySet` with a backend whose `Addr` is `VirtAddr`, calls
/// the real constructor, and exercises the metadata-only publication entry.
#[cfg(verus_only)]
#[cfg_attr(feature = "verus", verus_verify)]
pub fn witness_concrete_virt_addr_memory_set_instance() {
    proof! {
        lemma_virt_addr_memory_set_laws();
        ax_memory_addr::verification::witness_virt_addr_checked_arithmetic();
        ax_memory_addr::verification::witness_virt_addr_alignment();
        assert(virt_addr_memory_set_contracts());
        assert(ax_memory_addr::verification::addr_laws::<ax_memory_addr::VirtAddr>());
        assert(vstd::laws_cmp::obeys_cmp::<ax_memory_addr::VirtAddr>());
        assert(vstd::std_specs::btree::key_obeys_cmp_spec::<ax_memory_addr::VirtAddr>());
        assert(vstd::pervasive::obeys_clone_eq::<ax_memory_addr::VirtAddr>());
        assert(vstd::pervasive::obeys_clone_eq::<usize>());
        assert(vstd::pervasive::obeys_clone_eq::<ax_memory_addr::AddrRange<ax_memory_addr::VirtAddr>>());
        assert(vstd::pervasive::obeys_clone_eq::<VirtAddrWitnessBackend>()) by {
            assert forall|a: VirtAddrWitnessBackend, b: VirtAddrWitnessBackend|
                #[trigger] vstd::pervasive::cloned(a, b) implies a == b
            by {};
        };
        crate::area::lemma_memory_area_obeys_clone_eq::<VirtAddrWitnessBackend>();
    }
    let set = crate::set::MemorySet::<VirtAddrWitnessBackend>::new();
    proof! {
        crate::set::lemma_new_set_contract_view_ok(&set);
        assert(set.view_ok());
        assert(set.view_is_empty());
    }
    let hint = ax_memory_addr::VirtAddr::from_usize(0x1000);
    let limit = ax_memory_addr::AddrRange {
        start: hint,
        end: ax_memory_addr::VirtAddr::from_usize(0x2000),
    };
    let _ = set.find_free_area(hint, 0x1000, limit, 0x1000);
}
