use super::*;

#[cfg(verus_only)]
verus! {
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use crate::{area_flags, area_max_flags, area_reported_flags, area_subrange, area_valid};
use core::cmp::Ordering::{Equal, Greater, Less};
use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::std_specs::cmp::{OrdSpec, PartialEqSpec, PartialOrdSpec};
pub proof fn lemma_addr_cmp_law_components<B: MappingBackend>()
    requires
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
    ensures
        <B::Addr as PartialEqSpec>::obeys_eq_spec(),
        <B::Addr as PartialOrdSpec>::obeys_partial_cmp_spec(),
        <B::Addr as OrdSpec>::obeys_cmp_spec(),
{
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    assert(vstd::laws_eq::obeys_eq::<B::Addr>());
}

pub proof fn lemma_addr_eq_spec_matches_value<B: MappingBackend>(
    a: B::Addr,
    b: B::Addr,
)
    requires
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
    ensures
        <B::Addr as PartialEqSpec>::obeys_eq_spec(),
        a.eq_spec(&b) <==> (
            ax_memory_addr::verification::addr_to_usize(a)
                == ax_memory_addr::verification::addr_to_usize(b)
        ),
{
    lemma_addr_cmp_law_components::<B>();
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    let p = a.partial_cmp_spec(&b);
    let c = a.cmp_spec(&b);
    assert(p == Some(c));
    assert(a.eq_spec(&b) <==> (p == Some(Equal)));
    assert(match c {
        core::cmp::Ordering::Less => ax_memory_addr::verification::addr_to_usize(a)
            < ax_memory_addr::verification::addr_to_usize(b),
        core::cmp::Ordering::Equal => ax_memory_addr::verification::addr_to_usize(a)
            == ax_memory_addr::verification::addr_to_usize(b),
        core::cmp::Ordering::Greater => ax_memory_addr::verification::addr_to_usize(a)
            > ax_memory_addr::verification::addr_to_usize(b),
    });
    match c {
        core::cmp::Ordering::Less => {
            assert(!a.eq_spec(&b));
            assert(ax_memory_addr::verification::addr_to_usize(a)
                != ax_memory_addr::verification::addr_to_usize(b));
        },
        core::cmp::Ordering::Equal => {
            assert(a.eq_spec(&b));
            assert(ax_memory_addr::verification::addr_to_usize(a)
                == ax_memory_addr::verification::addr_to_usize(b));
        },
        core::cmp::Ordering::Greater => {
            assert(!a.eq_spec(&b));
            assert(ax_memory_addr::verification::addr_to_usize(a)
                != ax_memory_addr::verification::addr_to_usize(b));
        },
    }
}

pub open spec fn unmap_range_covers(start: int, end: int, x: int) -> bool {
    start <= x && x < end
}

pub open spec fn area_intersects_unmap_range<B: MappingBackend>(
    area: &MemoryArea<B>,
    s: int,
    e: int,
) -> bool {
    area_start_value(area) < e && s < area_end_value(area)
}

pub open spec fn clipped_unmap_args<B: MappingBackend>(
    area: &MemoryArea<B>,
    s: int,
    e: int,
    unmap_start: B::Addr,
    unmap_size: usize,
) -> bool {
    let a_start = area_start_value(area);
    let a_end = area_end_value(area);
    &&& a_start < e && s < a_end
    &&& ax_memory_addr::verification::addr_to_usize(unmap_start)
        == vstd::math::max(a_start, s)
    &&& unmap_size as int
        == vstd::math::min(a_end, e) - vstd::math::max(a_start, s)
}

pub open spec fn visited_key_args<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    visited: Set<B::Addr>,
    s: int,
    e: int,
) -> bool {
    forall|v: B::Addr| #[trigger] visited.contains(v) ==> {
        areas.dom().contains(v)
            && exists|us: B::Addr, sz: usize| {
                clipped_unmap_args(&areas[v], s, e, us, sz)
            }
    }
}

pub open spec fn no_intersecting_before_start<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
) -> bool {
    forall|v: B::Addr|
        (#[trigger] areas.dom().contains(v)
            && area_intersects_unmap_range(&areas[v], s, e))
            ==> s <= ax_memory_addr::verification::addr_to_usize(v)
}

pub open spec fn first_intersecting_key_ensures<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    range_start: B::Addr,
    range_end: B::Addr,
    ret: Option<B::Addr>,
) -> bool {
    let s: int = ax_memory_addr::verification::addr_to_usize(range_start);
    let e: int = ax_memory_addr::verification::addr_to_usize(range_end);
    match ret {
        Some(k) => {
            &&& areas.dom().contains(k)
            &&& area_intersects_unmap_range(&areas[k], s, e)
            &&& forall|v: B::Addr|
                (#[trigger] areas.dom().contains(v)
                    && area_intersects_unmap_range(&areas[v], s, e))
                    ==> ax_memory_addr::verification::addr_to_usize(k)
                        <= ax_memory_addr::verification::addr_to_usize(v)
        },
        None => forall|v: B::Addr|
            (#[trigger] areas.dom().contains(v)
                && area_intersects_unmap_range(&areas[v], s, e))
                ==> false,
    }
}

pub open spec fn earlier_intersecting_keys_ok<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    failed_key: B::Addr,
    s: int,
    e: int,
    visit_ok: spec_fn(B::Addr) -> bool,
) -> bool {
    forall|prev: B::Addr|
        (#[trigger] areas.dom().contains(prev)
            && ax_memory_addr::verification::addr_to_usize(prev)
                < ax_memory_addr::verification::addr_to_usize(failed_key)
            && area_intersects_unmap_range(&areas[prev], s, e))
            ==> visit_ok(prev)
}

pub proof fn lemma_addr_same_value_cmp_equal<B: MappingBackend>(
    a: B::Addr,
    b: B::Addr,
)
    requires
        ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
        ax_memory_addr::verification::addr_to_usize(a)
            == ax_memory_addr::verification::addr_to_usize(b),
    ensures
        a.cmp_spec(&b) is Equal,
{
    let c = a.cmp_spec(&b);
    assert(match c {
        core::cmp::Ordering::Less => ax_memory_addr::verification::addr_to_usize(a)
            < ax_memory_addr::verification::addr_to_usize(b),
        core::cmp::Ordering::Equal => ax_memory_addr::verification::addr_to_usize(a)
            == ax_memory_addr::verification::addr_to_usize(b),
        core::cmp::Ordering::Greater => ax_memory_addr::verification::addr_to_usize(a)
            > ax_memory_addr::verification::addr_to_usize(b),
    });
    match c {
        core::cmp::Ordering::Less => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                < ax_memory_addr::verification::addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
        core::cmp::Ordering::Greater => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                > ax_memory_addr::verification::addr_to_usize(b));
            assert(false);
        },
    }
}

pub proof fn lemma_addr_cmp_self_equal<B: MappingBackend>(a: B::Addr)
    requires
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
    ensures
        a.cmp_spec(&a) is Equal,
{
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_partial_cmp_spec_properties);
    assert(a.partial_cmp_spec(&a) == Some(a.cmp_spec(&a)));
    match a.cmp_spec(&a) {
        core::cmp::Ordering::Less => {
            assert(a.partial_cmp_spec(&a) == Some(Less));
            assert(a.partial_cmp_spec(&a) == Some(Greater));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
        core::cmp::Ordering::Greater => {
            assert(a.partial_cmp_spec(&a) == Some(Greater));
            assert(a.partial_cmp_spec(&a) == Some(Less));
            assert(false);
        },
    }
}

pub proof fn lemma_addr_not_lt_ge<B: MappingBackend>(
    a: B::Addr,
    b: B::Addr,
)
    requires
        ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        !ax_memory_addr::verification::ordering_is_lt(a.partial_cmp_spec(&b)),
    ensures
        ax_memory_addr::verification::addr_to_usize(a)
            >= ax_memory_addr::verification::addr_to_usize(b),
{
    assert(a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b)));
    match a.cmp_spec(&b) {
        core::cmp::Ordering::Less => {
            assert(a.partial_cmp_spec(&b) == Some(Less));
            assert(ax_memory_addr::verification::ordering_is_lt(
                a.partial_cmp_spec(&b),
            ));
            assert(false);
        },
        core::cmp::Ordering::Equal => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                == ax_memory_addr::verification::addr_to_usize(b));
        },
        core::cmp::Ordering::Greater => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                > ax_memory_addr::verification::addr_to_usize(b));
        },
    }
}

pub proof fn lemma_fast_path_unique<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    map: Map<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    other: B::Addr,
    s: int,
    e: int,
)
    requires
        map == areas@,
        vstd::std_specs::btree::btree_map_inv(areas),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
        areas_well_formed(map),
        map.dom().contains(key),
        map.dom().contains(other),
        area_start_value(&map[key]) <= s,
        e <= area_end_value(&map[key]),
        area_intersects_unmap_range(&map[other], s, e),
    ensures
        other == key,
{
    let a = map[key];
    let b = map[other];
    assert(area_start_value(&a) == addr_to_usize(key));
    assert(area_start_value(&b) == addr_to_usize(other));
    let kv = addr_to_usize(key);
    let ov = addr_to_usize(other);
    if ov < kv {
        assert(area_end_value(&b) <= area_start_value(&a));
        assert(area_end_value(&b) <= s);
        assert(s < area_end_value(&b));
        assert(false);
    } else if kv < ov {
        assert(area_end_value(&a) <= area_start_value(&b));
        assert(e <= area_end_value(&a));
        assert(area_start_value(&b) < e);
        assert(false);
    } else {
        lemma_addr_same_value_cmp_equal::<B>(other, key);
        lemma_btree_keys_unique_cmp::<B>(areas, other, key);
    }
}

pub proof fn lemma_btree_keys_unique_cmp<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    k1: B::Addr,
    k2: B::Addr,
)
    requires
        vstd::std_specs::btree::btree_map_inv(areas),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        areas@.dom().contains(k1),
        areas@.dom().contains(k2),
        k1.cmp_spec(&k2) is Equal,
    ensures
        k1 == k2,
{
    if k1 != k2 {
        assert(areas@.contains_key(k1));
        assert(areas@.contains_key(k2));
        assert(false);
    }
}

pub open spec fn area_fragment_flags_preserved<B: MappingBackend>(
    original: &MemoryArea<B>,
    fragment: &MemoryArea<B>,
) -> bool {
    &&& area_flags(fragment) == area_flags(original)
    &&& area_reported_flags(fragment) == area_reported_flags(original)
    &&& area_max_flags(fragment) == area_max_flags(original)
}

pub open spec fn unmap_old_entry_ok<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    k: B::Addr,
    s: int,
    e: int,
) -> bool {
    let area = old_areas[k];
    let a_start = area_start_value(&area);
    let a_end = area_end_value(&area);
    if a_end <= s || e <= a_start {
        new_areas.dom().contains(k) && new_areas[k] == area
    } else {
        &&& (if a_start < s {
            new_areas.dom().contains(k)
                && area_start_value(&new_areas[k]) == a_start
                && area_end_value(&new_areas[k]) == s
                && area_fragment_flags_preserved(&area, &new_areas[k])
        } else {
            !new_areas.dom().contains(k)
        })
        &&& (if e < a_end {
            exists|right_key: B::Addr| {
                #[trigger] new_areas.dom().contains(right_key)
                    && addr_to_usize(right_key) == e
                    && area_start_value(&new_areas[right_key]) == e
                    && area_end_value(&new_areas[right_key]) == a_end
                    && area_fragment_flags_preserved(&area, &new_areas[right_key])
            }
        } else {
            true
        })
    }
}

pub open spec fn unmap_new_entry_ok<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    k: B::Addr,
    s: int,
    e: int,
) -> bool {
    let area = new_areas[k];
    let a_start = area_start_value(&area);
    let a_end = area_end_value(&area);
    if old_areas.dom().contains(k) {
        let orig = old_areas[k];
        let o_start = area_start_value(&orig);
        let o_end = area_end_value(&orig);
        (area == orig && (o_end <= s || e <= o_start))
            || (o_start < s && s < o_end
                && a_start == o_start && a_end == s
                && area_fragment_flags_preserved(&orig, &area))
    } else {
        &&& addr_to_usize(k) == e
        &&& a_start == e
        &&& exists|old_key: B::Addr| {
            #[trigger] old_areas.dom().contains(old_key)
                && area_start_value(&old_areas[old_key]) < e
                && e < area_end_value(&old_areas[old_key])
                && area_end_value(&old_areas[old_key]) == a_end
                && area_fragment_flags_preserved(&old_areas[old_key], &area)
        }
    }
}

pub open spec fn unmap_removed_stage<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    mid_areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
) -> bool {
    &&& forall|k: B::Addr| #[trigger] mid_areas.dom().contains(k)
        ==> old_areas.dom().contains(k) && mid_areas[k] == old_areas[k]
    &&& forall|k: B::Addr| #[trigger] old_areas.dom().contains(k) ==> {
        let k_start = addr_to_usize(k);
        let old_end = area_end_value(&old_areas[k]);
        if s <= k_start && k_start < e && old_end <= e {
            !mid_areas.dom().contains(k)
        } else {
            mid_areas.dom().contains(k) && mid_areas[k] == old_areas[k]
        }
    }
}

pub open spec fn unmap_areas_result<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
) -> bool {
    &&& s < e
    &&& forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
        ==> unmap_old_entry_ok(old_areas, new_areas, k, s, e)
    &&& forall|k: B::Addr| #[trigger] new_areas.dom().contains(k)
        ==> unmap_new_entry_ok(old_areas, new_areas, k, s, e)
}

pub proof fn lemma_unmap_areas_result_no_overlap<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
)
    requires
        s < e,
        areas_well_formed(old_areas),
        !areas_overlap_range(old_areas, s, e),
    ensures
        unmap_areas_result(old_areas, old_areas, s, e),
{
    assert forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
        implies unmap_old_entry_ok(old_areas, old_areas, k, s, e)
    by {
        let area = old_areas[k];
        assert(area_start_value(&area) < area_end_value(&area));
        assert(!area_intersects_unmap_range(&area, s, e));
        if !(area_end_value(&area) <= s || e <= area_start_value(&area)) {
            assert(area_start_value(&area) < e);
            assert(s < area_end_value(&area));
            assert(area_overlaps_range(&area, s, e));
            assert(areas_overlap_range(old_areas, s, e));
            assert(false);
        }
        assert(area_end_value(&area) <= s || e <= area_start_value(&area));
    };
    assert forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
        implies unmap_new_entry_ok(old_areas, old_areas, k, s, e)
    by {
        let area = old_areas[k];
        assert(area_start_value(&area) < area_end_value(&area));
        assert(!area_intersects_unmap_range(&area, s, e));
        if !(area_end_value(&area) <= s || e <= area_start_value(&area)) {
            assert(area_start_value(&area) < e);
            assert(s < area_end_value(&area));
            assert(area_overlaps_range(&area, s, e));
            assert(areas_overlap_range(old_areas, s, e));
            assert(false);
        }
        assert(area_end_value(&area) <= s || e <= area_start_value(&area));
    };
}

proof fn lemma_unmap_old_entry_cover<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    k: B::Addr,
    s: int,
    e: int,
    x: int,
)
    requires
        old_areas.dom().contains(k),
        unmap_old_entry_ok(old_areas, new_areas, k, s, e),
        area_covers_value(&old_areas[k], x),
        !unmap_range_covers(s, e, x),
    ensures
        areas_cover(new_areas, x),
{
    let area = old_areas[k];
    let o_start = area_start_value(&area);
    let o_end = area_end_value(&area);
    if o_end <= s || e <= o_start {
        assert(new_areas.dom().contains(k));
        assert(new_areas[k] == area);
        assert(area_covers_value(&new_areas[k], x));
        assert(areas_cover(new_areas, x));
    } else {
        if x < s {
            assert(o_start < s);
            assert(new_areas.dom().contains(k));
            assert(area_start_value(&new_areas[k]) == o_start);
            assert(area_end_value(&new_areas[k]) == s);
            assert(area_covers_value(&new_areas[k], x));
            assert(areas_cover(new_areas, x));
        } else {
            assert(e <= x);
            assert(e < o_end);
            let right_key = choose|right_key: B::Addr| {
                new_areas.dom().contains(right_key)
                    && addr_to_usize(right_key) == e
                    && area_start_value(&new_areas[right_key]) == e
                    && area_end_value(&new_areas[right_key]) == o_end
                    && area_fragment_flags_preserved(&area, &new_areas[right_key])
            };
            assert(new_areas.dom().contains(right_key));
            assert(area_covers_value(&new_areas[right_key], x));
            assert(areas_cover(new_areas, x));
        }
    }
}

proof fn lemma_unmap_areas_cover<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
)
    requires
        unmap_areas_result(old_areas, new_areas, s, e),
    ensures
        forall|x: int| areas_cover(new_areas, x) <==> (
            areas_cover(old_areas, x) && !unmap_range_covers(s, e, x)
        ),
{
    assert forall|x: int| areas_cover(new_areas, x) <==> (
        areas_cover(old_areas, x) && !unmap_range_covers(s, e, x)
    ) by {
        if areas_cover(new_areas, x) {
            let k = choose|k: B::Addr|
                new_areas.dom().contains(k) && area_covers_value(&new_areas[k], x);
            assert(new_areas.dom().contains(k));
            assert(area_covers_value(&new_areas[k], x));
            assert(unmap_new_entry_ok(old_areas, new_areas, k, s, e));
            let area = new_areas[k];
            let a_start = area_start_value(&area);
            let a_end = area_end_value(&area);
            if old_areas.dom().contains(k) {
                let orig = old_areas[k];
                let o_start = area_start_value(&orig);
                let o_end = area_end_value(&orig);
                if area == orig && (o_end <= s || e <= o_start) {
                    assert(area_covers_value(&orig, x));
                    assert(areas_cover(old_areas, x));
                    if o_end <= s {
                        assert(x < s);
                    } else {
                        assert(e <= o_start);
                        assert(e <= x);
                    }
                } else {
                    assert(o_start < s && s < o_end);
                    assert(a_start == o_start && a_end == s);
                    assert(o_start <= x && x < o_end);
                    assert(areas_cover(old_areas, x));
                    assert(x < s);
                }
            } else {
                assert(addr_to_usize(k) == e);
                assert(a_start == e);
                let old_key = choose|old_key: B::Addr| {
                    old_areas.dom().contains(old_key)
                        && area_start_value(&old_areas[old_key]) < e
                        && e < area_end_value(&old_areas[old_key])
                        && area_end_value(&old_areas[old_key]) == a_end
                        && area_fragment_flags_preserved(&old_areas[old_key], &area)
                };
                assert(old_areas.dom().contains(old_key));
                assert(area_start_value(&old_areas[old_key]) < e);
                assert(area_end_value(&old_areas[old_key]) == a_end);
                assert(area_covers_value(&old_areas[old_key], x));
                assert(areas_cover(old_areas, x));
                assert(e <= x);
            }
            assert(!unmap_range_covers(s, e, x));
        }
        if areas_cover(old_areas, x) && !unmap_range_covers(s, e, x) {
            let k = choose|k: B::Addr|
                old_areas.dom().contains(k) && area_covers_value(&old_areas[k], x);
            assert(old_areas.dom().contains(k));
            assert(area_covers_value(&old_areas[k], x));
            assert(unmap_old_entry_ok(old_areas, new_areas, k, s, e));
            lemma_unmap_old_entry_cover(old_areas, new_areas, k, s, e, x);
        }
    }
}
}

#[cfg(verus_only)]
verus! {
pub open spec fn keys_have_unique_numeric_values<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
) -> bool {
    forall|a: B::Addr, b: B::Addr|
        (#[trigger] areas.dom().contains(a)
            && #[trigger] areas.dom().contains(b)
            && ax_memory_addr::verification::addr_to_usize(a)
                == ax_memory_addr::verification::addr_to_usize(b))
            ==> a == b
}

pub proof fn lemma_unmap_areas_well_formed<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    s: int,
    e: int,
)
    requires
        areas_well_formed(old_areas),
        keys_have_unique_numeric_values(old_areas),
        unmap_areas_result(old_areas, new_areas, s, e),
    ensures
        areas_well_formed(new_areas),
{
    assert forall|k: B::Addr|
        #[trigger] new_areas.dom().contains(k)
        implies area_start_value(&new_areas[k]) == addr_to_usize(k)
            && area_nonempty(&new_areas[k])
    by {
        assert(unmap_new_entry_ok(old_areas, new_areas, k, s, e));
        if old_areas.dom().contains(k) {
            let orig = old_areas[k];
            assert(area_start_value(&orig) == addr_to_usize(k));
            assert(area_nonempty(&orig));
            assert(
                new_areas[k] == orig
                    && (area_end_value(&orig) <= s || e <= area_start_value(&orig))
                    || (area_start_value(&orig) < s && s < area_end_value(&orig)
                        && area_start_value(&new_areas[k]) == area_start_value(&orig)
                        && area_end_value(&new_areas[k]) == s
                        && area_fragment_flags_preserved(&orig, &new_areas[k]))
            );
        } else {
            assert(addr_to_usize(k) == e);
            assert(area_start_value(&new_areas[k]) == e);
            let old_key = choose|old_key: B::Addr| {
                old_areas.dom().contains(old_key)
                    && area_start_value(&old_areas[old_key]) < e
                    && e < area_end_value(&old_areas[old_key])
                    && area_end_value(&old_areas[old_key]) == area_end_value(&new_areas[k])
                    && area_fragment_flags_preserved(&old_areas[old_key], &new_areas[k])
            };
            assert(old_areas.dom().contains(old_key));
            assert(area_start_value(&old_areas[old_key]) < e);
            assert(e < area_end_value(&old_areas[old_key]));
            assert(area_end_value(&old_areas[old_key]) == area_end_value(&new_areas[k]));
            assert(area_start_value(&new_areas[k]) < area_end_value(&new_areas[k]));
        }
    };
    assert forall|left: B::Addr, right: B::Addr|
        #[trigger] new_areas.dom().contains(left)
            && #[trigger] new_areas.dom().contains(right)
            && addr_to_usize(left) < addr_to_usize(right)
        implies area_end_value(&new_areas[left]) <= area_start_value(&new_areas[right])
    by {
        assert(unmap_new_entry_ok(old_areas, new_areas, left, s, e));
        assert(unmap_new_entry_ok(old_areas, new_areas, right, s, e));
        assert(area_start_value(&new_areas[left]) == addr_to_usize(left));
        assert(area_end_value(&new_areas[left]) > area_start_value(&new_areas[left]));
        assert(area_start_value(&new_areas[right]) == addr_to_usize(right));
        assert(area_end_value(&new_areas[right]) > area_start_value(&new_areas[right]));
        if old_areas.dom().contains(left) && old_areas.dom().contains(right) {
            assert(area_end_value(&old_areas[left]) <= area_start_value(&old_areas[right]));
            assert(area_end_value(&new_areas[left]) <= area_end_value(&old_areas[left]));
            assert(area_start_value(&old_areas[right]) <= area_start_value(&new_areas[right]));
        } else if old_areas.dom().contains(left) && !old_areas.dom().contains(right) {
            assert(addr_to_usize(right) == e);
            assert(area_start_value(&new_areas[right]) == e);
            let rsrc = choose|old_key: B::Addr| {
                old_areas.dom().contains(old_key)
                    && area_start_value(&old_areas[old_key]) < e
                    && e < area_end_value(&old_areas[old_key])
                    && area_end_value(&old_areas[old_key]) == area_end_value(&new_areas[right])
                    && area_fragment_flags_preserved(&old_areas[old_key], &new_areas[right])
            };
            assert(old_areas.dom().contains(rsrc));
            assert(e < area_end_value(&old_areas[rsrc]));
            assert(area_end_value(&old_areas[rsrc]) == area_end_value(&new_areas[right]));
            if left == rsrc {
                assert(area_end_value(&new_areas[left]) <= e);
            } else if addr_to_usize(left) < addr_to_usize(rsrc) {
                assert(area_end_value(&old_areas[left]) <= area_start_value(&old_areas[rsrc]));
                assert(area_start_value(&old_areas[rsrc]) < e);
                assert(area_end_value(&new_areas[left]) <= area_end_value(&old_areas[left]));
                assert(area_end_value(&new_areas[left]) <= e);
            } else {
                assert(left != rsrc);
                assert(addr_to_usize(rsrc) != addr_to_usize(left)) by {
                    if addr_to_usize(rsrc) == addr_to_usize(left) {
                        assert(old_areas.dom().contains(rsrc));
                        assert(old_areas.dom().contains(left));
                        assert(false);
                    }
                };
                assert(addr_to_usize(rsrc) < addr_to_usize(left));
                assert(area_end_value(&old_areas[rsrc]) <= area_start_value(&old_areas[left]));
                assert(area_start_value(&old_areas[left]) == addr_to_usize(left));
                assert(addr_to_usize(left) < e);
                assert(e < area_end_value(&old_areas[rsrc]));
                assert(false);
            }
        } else if !old_areas.dom().contains(left) && old_areas.dom().contains(right) {
            assert(addr_to_usize(left) == e);
            assert(area_start_value(&new_areas[left]) == e);
            let lsrc = choose|old_key: B::Addr| {
                old_areas.dom().contains(old_key)
                    && area_start_value(&old_areas[old_key]) < e
                    && e < area_end_value(&old_areas[old_key])
                    && area_end_value(&old_areas[old_key]) == area_end_value(&new_areas[left])
                    && area_fragment_flags_preserved(&old_areas[old_key], &new_areas[left])
            };
            assert(old_areas.dom().contains(lsrc));
            assert(area_start_value(&old_areas[lsrc]) < e);
            assert(e < area_end_value(&old_areas[lsrc]));
            assert(area_end_value(&old_areas[lsrc]) == area_end_value(&new_areas[left]));
            assert(area_start_value(&old_areas[lsrc]) < addr_to_usize(right));
            assert(area_end_value(&old_areas[lsrc]) <= area_start_value(&old_areas[right]));
            assert(area_start_value(&old_areas[right]) == addr_to_usize(right));
            assert(area_start_value(&old_areas[right]) <= area_start_value(&new_areas[right]));
        } else {
            assert(addr_to_usize(left) == e);
            assert(addr_to_usize(right) == e);
            assert(false);
        }
    };
}
}

impl<B: MappingBackend> MemorySet<B> {
    /// Removes one exact area without constructing the general unmap
    /// operation vector.
    ///
    /// The exact form is useful in allocation-free retire paths whose owner
    /// already proved that the mapping cannot be split. Metadata is removed
    /// only after the backend has detached every materialized entry. The
    /// returned owner lets the caller release resources outside its lock.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_unmap_exact_owner_and_coverage")]
                match ret {
                    Ok(removed) => {
                        let s: int = ax_memory_addr::verification::addr_to_usize(start);
                        let e: int = s + size as int;
                        let old_areas: Map<B::Addr, MemoryArea<B>> = old(self).view_areas();
                        let new_areas: Map<B::Addr, MemoryArea<B>> = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& s < e
                        &&& e <= ax_memory_addr::verification::usize_max_as_int()
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& removed == old_areas[key]
                            &&& ax_memory_addr::verification::addr_to_usize(key) == s
                            &&& area_start_value(&old_areas[key]) == s
                            &&& area_end_value(&old_areas[key]) == e
                            &&& new_areas == old_areas.remove(key)
                        }
                        &&& forall|x: int|
                            final(self).view_gap_free(x) <==> (
                                old(self).view_gap_free(x)
                                    || unmap_range_covers(s, e, x)
                            )
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        &&& (
                            ax_memory_addr::verification::addr_to_usize(start)
                                    + size as int
                                > ax_memory_addr::verification::usize_max_as_int()
                            || !exists|key: B::Addr| {
                                &&& old(self).view_areas().dom().contains(key)
                                &&& ax_memory_addr::verification::addr_to_usize(key)
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                &&& area_end_value(&old(self).view_areas()[key])
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                        + size as int
                            }
                        )
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn unmap_exact(
        &mut self,
        start: B::Addr,
        size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult<MemoryArea<B>> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost old_s: int = ax_memory_addr::verification::addr_to_usize(start);
            let ghost req_e: int = old_s + size as int;
        }
        let end = start.checked_add(size).ok_or(MappingError::InvalidParam)?;
        #[cfg(verus_only)]
        proof! {
            assert(ax_memory_addr::verification::checked_add_matches(start, size, Some(end)));
            assert(ax_memory_addr::verification::addr_to_usize(end) == req_e);
            assert(req_e <= ax_memory_addr::verification::usize_max_as_int());
            assert(self.view_areas() == old_areas);
            assert(forall|x: int|
                self.view_gap_free(x) <==> old(self).view_gap_free(x));
        }
        let area = match self.areas.get(&start) {
            Some(area) => area,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == old_areas);
                    assert(forall|x: int|
                        self.view_gap_free(x) <==> old(self).view_gap_free(x));
                    assert(!exists|key: B::Addr| {
                        old_areas.dom().contains(key)
                            && ax_memory_addr::verification::addr_to_usize(key)
                                == ax_memory_addr::verification::addr_to_usize(start)
                            && area_end_value(&old_areas[key])
                                == ax_memory_addr::verification::addr_to_usize(start)
                                    + size as int
                    }) by {
                        if exists|key: B::Addr| {
                            old_areas.dom().contains(key)
                                && ax_memory_addr::verification::addr_to_usize(key)
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                && area_end_value(&old_areas[key])
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                        + size as int
                        } {
                            let key = choose|key: B::Addr| {
                                old_areas.dom().contains(key)
                                    && ax_memory_addr::verification::addr_to_usize(key)
                                        == ax_memory_addr::verification::addr_to_usize(start)
                                    && area_end_value(&old_areas[key])
                                        == ax_memory_addr::verification::addr_to_usize(start)
                                            + size as int
                            };
                            lemma_addr_same_value_cmp_equal::<B>(start, key);
                            assert(start.cmp_spec(&key) is Equal);
                            assert(false);
                        }
                    };
                }
                return Err(MappingError::InvalidParam);
            }
        };
        let area_end = area.end();
        #[cfg(verus_only)]
        proof! {
            lemma_addr_eq_spec_matches_value::<B>(area_end, end);
        }
        if area_end != end {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == old_areas);
                assert(forall|x: int|
                    self.view_gap_free(x) <==> old(self).view_gap_free(x));
                assert(!exists|key: B::Addr| {
                    old_areas.dom().contains(key)
                        && ax_memory_addr::verification::addr_to_usize(key)
                            == ax_memory_addr::verification::addr_to_usize(start)
                        && area_end_value(&old_areas[key])
                            == ax_memory_addr::verification::addr_to_usize(start)
                                + size as int
                }) by {
                    let stored = choose|key: B::Addr| {
                        old_areas.dom().contains(key)
                            && start.cmp_spec(&key) is Equal
                            && old_areas[key] == *area
                    };
                    assert(old_areas.dom().contains(stored));
                    assert(start.cmp_spec(&stored) is Equal);
                    assert(ax_memory_addr::verification::addr_to_usize(stored)
                        == ax_memory_addr::verification::addr_to_usize(start));
                    assert(area_end_value(&old_areas[stored])
                        == area_end_value(area));
                    assert(area_end_value(area)
                        == ax_memory_addr::verification::addr_to_usize(area_end));
                    assert(!area_end.eq_spec(&end));
                    assert(ax_memory_addr::verification::addr_to_usize(area_end)
                        != ax_memory_addr::verification::addr_to_usize(end));
                    if exists|key: B::Addr| {
                        old_areas.dom().contains(key)
                            && ax_memory_addr::verification::addr_to_usize(key)
                                == ax_memory_addr::verification::addr_to_usize(start)
                            && area_end_value(&old_areas[key])
                                == ax_memory_addr::verification::addr_to_usize(start)
                                    + size as int
                    } {
                        let key = choose|key: B::Addr| {
                            old_areas.dom().contains(key)
                                && ax_memory_addr::verification::addr_to_usize(key)
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                && area_end_value(&old_areas[key])
                                    == ax_memory_addr::verification::addr_to_usize(start)
                                        + size as int
                        };
                        lemma_addr_same_value_cmp_equal::<B>(key, stored);
                        lemma_btree_keys_unique_cmp::<B>(&self.areas, key, stored);
                        assert(key == stored);
                        assert(false);
                    }
                };
            }
            return Err(MappingError::InvalidParam);
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost stored_key: B::Addr = choose|key: B::Addr| {
                old_areas.dom().contains(key)
                    && start.cmp_spec(&key) is Equal
                    && old_areas[key] == *area
            };
        }
        #[cfg(verus_only)]
        proof! {
            lemma_addr_eq_spec_matches_value::<B>(area_end, end);
            assert(area_end.eq_spec(&end));
            assert(ax_memory_addr::verification::addr_to_usize(end) == req_e);
            assert(ax_memory_addr::verification::addr_to_usize(area_end)
                == ax_memory_addr::verification::addr_to_usize(end));
            assert(area_end_value(area) == ax_memory_addr::verification::addr_to_usize(area_end));
            assert(area_end_value(area) == req_e);
            assert(area_end_value(&old_areas[stored_key])
                == area_end_value(area));
            assert(ax_memory_addr::verification::addr_to_usize(stored_key) == old_s);
            assert(area_start_value(&old_areas[stored_key]) == old_s);
            assert(area_start_value(area) == old_s);
            assert(area_end_value(&old_areas[stored_key]) == req_e);
            assert(area_end_value(area) == req_e);
            assert(area_start_value(area) < area_end_value(area));
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(area_start_value(area) <= ax_memory_addr::verification::addr_to_usize(start));
            assert(ax_memory_addr::verification::addr_to_usize(start) + size as int
                <= area_end_value(area));
            assert(area_valid(area)) by {
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(area_start_value(area) < area_end_value(area));
            };
            assert(area_subrange(area, start, size)) by {
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(area_start_value(area)
                    <= ax_memory_addr::verification::addr_to_usize(start));
                assert(ax_memory_addr::verification::addr_to_usize(start) + size as int
                    <= area_end_value(area));
            };
        }
        match area.validate_unmap_range(start, size, page_table) {
            Ok(()) => {}
            Err(MappingError::BadState) => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == old_areas);
                    assert(forall|x: int|
                        self.view_gap_free(x) <==> old(self).view_gap_free(x));
                }
                return Err(MappingError::BadState);
            }
            Err(_) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                return Err(MappingError::BadState);
            }
        }
        let backend = area.backend().clone();
        if !backend.unmap(start, size, context, page_table) {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == old_areas);
                assert(forall|x: int|
                    self.view_gap_free(x) <==> old(self).view_gap_free(x));
            }
            return Err(MappingError::BadState);
        }
        let removed = self.areas.remove(&start).ok_or(MappingError::BadState)?;
        #[cfg(verus_only)]
        proof_decl! {
            let ghost removed_key: B::Addr = choose|key: B::Addr| {
                old_areas.dom().contains(key)
                    && start.cmp_spec(&key) is Equal
                    && old_areas[key] == removed
            };
        }
        #[cfg(verus_only)]
        proof! {
            assert(removed_key == stored_key);
            assert(self.view_areas() == old_areas.remove(stored_key));
            assert(removed == old_areas[stored_key]);
        }
        let start_usize: usize = start.into();
        let end_usize: usize = end.into();
        #[cfg(verus_only)]
        proof! {
            assert(start_usize as int == old_s);
            assert(end_usize as int == req_e);
            assert(old_s < req_e);
        }
        self.gaps.release(start_usize..end_usize);
        #[cfg(verus_only)]
        proof! {
            let new_areas = self.view_areas();
            assert(crate::gaps::index_verification::release_updates_coverage(
                &old(self).gaps.root,
                old(self).gaps.tail_start,
                &self.gaps.root,
                self.gaps.tail_start,
                start_usize,
                end_usize,
            ));
            assert(self.view_areas() == old_areas.remove(stored_key));
            assert(areas_well_formed(new_areas)) by {
                assert forall|k: B::Addr| #[trigger] new_areas.dom().contains(k)
                    implies area_start_value(&new_areas[k]) == addr_to_usize(k)
                        && area_nonempty(&new_areas[k])
                by {
                    assert(old_areas.dom().contains(k));
                    assert(k != stored_key);
                    assert(new_areas[k] == old_areas[k]);
                };
                assert forall|left: B::Addr, right: B::Addr|
                    #[trigger] new_areas.dom().contains(left)
                        && #[trigger] new_areas.dom().contains(right)
                        && addr_to_usize(left) < addr_to_usize(right)
                    implies area_end_value(&new_areas[left])
                        <= area_start_value(&new_areas[right])
                by {
                    assert(old_areas.dom().contains(left));
                    assert(old_areas.dom().contains(right));
                    assert(new_areas[left] == old_areas[left]);
                    assert(new_areas[right] == old_areas[right]);
                };
            };
            assert(forall|x: int|
                crate::gaps::gap_index_free(&self.gaps, x) <==> (
                    crate::gaps::gap_index_free(&old(self).gaps, x)
                        || (old_s <= x && x < req_e)
                ));
            assert forall|x: int|
                0 <= x && x < ax_memory_addr::verification::usize_max_as_int()
                implies (
                    self.view_gap_free(x) <==> !areas_cover(new_areas, x)
                )
            by {
                assert(self.view_gap_free(x)
                    <==> (old(self).view_gap_free(x)
                        || unmap_range_covers(old_s, req_e, x)));
                assert(old(self).view_gap_free(x)
                    <==> !areas_cover(old_areas, x));
                if old_s <= x && x < req_e {
                    assert(old_areas.dom().contains(stored_key));
                    assert(area_covers_value(&old_areas[stored_key], x));
                    assert(areas_cover(old_areas, x));
                    if areas_cover(new_areas, x) {
                        let k = choose|k: B::Addr|
                            new_areas.dom().contains(k)
                                && area_covers_value(&new_areas[k], x);
                        assert(old_areas.dom().contains(k));
                        assert(k != stored_key);
                        assert(new_areas[k] == old_areas[k]);
                        assert(area_covers_value(&old_areas[k], x));
                        assert(area_end_value(&old_areas[k])
                            <= area_start_value(&old_areas[stored_key]));
                        assert(area_start_value(&old_areas[stored_key]) == old_s);
                        assert(area_end_value(&old_areas[k]) <= old_s);
                        assert(false);
                    }
                } else {
                    assert(areas_cover(new_areas, x)
                        <==> areas_cover(old_areas, x)) by {
                        if areas_cover(new_areas, x) {
                            let k = choose|k: B::Addr|
                                new_areas.dom().contains(k)
                                    && area_covers_value(&new_areas[k], x);
                            assert(old_areas.dom().contains(k));
                            assert(new_areas[k] == old_areas[k]);
                            assert(areas_cover(old_areas, x));
                        }
                        if areas_cover(old_areas, x) {
                            let k = choose|k: B::Addr|
                                old_areas.dom().contains(k)
                                    && area_covers_value(&old_areas[k], x);
                            if k == stored_key {
                                assert(area_start_value(&old_areas[k]) <= x
                                    && x < area_end_value(&old_areas[k]));
                                assert(old_s <= x && x < req_e);
                                assert(false);
                            } else {
                                assert(new_areas.dom().contains(k));
                                assert(new_areas[k] == old_areas[k]);
                                assert(areas_cover(new_areas, x));
                            }
                        }
                    };
                }
            };
            assert(self.view_ok());
        }
        Ok(removed)
    }

    /// Remove memory mappings within the given address range.
    ///
    /// All memory areas that are fully contained in the range will be removed
    /// directly. If the area intersects with the boundary, it will be shrinked.
    /// If the unmapped range is in the middle of an existing area, it will be
    /// split into two areas.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_unmap_exact_transaction")]
                match ret {
                    Ok(()) => {
                        let s: int = ax_memory_addr::verification::addr_to_usize(start);
                        let e: int = s + size as int;
                        if size == 0 {
                            final(self).view_ok()
                                && final(self).view_areas() == old(self).view_areas()
                                && forall|x: int|
                                    final(self).view_gap_free(x)
                                        <==> old(self).view_gap_free(x)
                        } else {
                            &&& s < e
                            &&& e <= ax_memory_addr::verification::usize_max_as_int()
                            &&& final(self).view_ok()
                            &&& unmap_areas_result(
                                old(self).view_areas(),
                                final(self).view_areas(),
                                s,
                                e,
                            )
                            &&& forall|k: B::Addr|
                                #[trigger] final(self).view_areas().dom().contains(k)
                                ==> !(area_start_value(&final(self).view_areas()[k]) < e
                                    && s < area_end_value(&final(self).view_areas()[k]))
                            &&& forall|x: int|
                                unmap_range_covers(s, e, x)
                                    ==> !areas_cover(final(self).view_areas(), x)
                            &&& forall|x: int|
                                0 <= x
                                    && x < ax_memory_addr::verification::usize_max_as_int()
                                    && unmap_range_covers(s, e, x)
                                    ==> final(self).view_gap_free(x)
                            &&& forall|x: int|
                                final(self).view_gap_free(x) <==> (
                                    old(self).view_gap_free(x)
                                        || unmap_range_covers(s, e, x)
                                )
                        }
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        &&& ax_memory_addr::verification::addr_to_usize(start) + size as int
                            > ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn unmap(
        &mut self,
        start: B::Addr,
        size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        let range = match AddrRange::try_from_start_size(start, size) {
            Some(range) => range,
            None => return Err(MappingError::InvalidParam),
        };
        if range.is_empty() {
            return Ok(());
        }
        #[cfg(verus_only)]
        proof! {
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            assert(s < e);
            assert(s + size as int == e);
            assert(e <= ax_memory_addr::verification::usize_max_as_int());
        }
        match self.validate_unmap(start, size, page_table) {
            Ok(()) => {}
            Err(MappingError::BadState) => {
                #[cfg(verus_only)]
                proof! {
                    assert(final(self).view_ok());
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(forall|x: int|
                        final(self).view_gap_free(x) <==> old(self).view_gap_free(x));
                }
                return Err(MappingError::BadState);
            }
            Err(_) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                return Err(MappingError::BadState);
            }
        }
        let prepared = match self.prepare_unmap_metadata(range) {
            Ok(prepared) => prepared,
            Err(MappingError::BadState) => {
                #[cfg(verus_only)]
                proof! {
                    assert(final(self).view_ok());
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(forall|x: int|
                        final(self).view_gap_free(x) <==> old(self).view_gap_free(x));
                }
                return Err(MappingError::BadState);
            }
            Err(_) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                return Err(MappingError::BadState);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(unmap_areas_result(
                self.view_areas(),
                prepared@,
                ax_memory_addr::verification::addr_to_usize(range.start),
                ax_memory_addr::verification::addr_to_usize(range.end),
            ));
        }
        let backend_result = self.for_each_intersecting_area_unmap(range, context, page_table);
        match backend_result {
            Ok(()) => {}
            Err(_) => {
                #[cfg(verus_only)]
                proof! {
                    assert(final(self).view_ok());
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(forall|x: int|
                        final(self).view_gap_free(x) <==> old(self).view_gap_free(x));
                }
                return Err(MappingError::BadState);
            }
        }
        self.areas = prepared;
        let start_usize: usize = range.start.into();
        let end_usize: usize = range.end.into();
        #[cfg(verus_only)]
        proof! {
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = s + size as int;
            assert(start_usize as int == s);
            assert(end_usize as int == e);
            let old_areas: Map<B::Addr, MemoryArea<B>> = old(self).view_areas();
            let new_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            assert(unmap_areas_result(old_areas, new_areas, s, e));
            assert(areas_well_formed(new_areas));
            lemma_unmap_areas_cover::<B>(old_areas, new_areas, s, e);
        }
        self.gaps.release(start_usize..end_usize);
        #[cfg(verus_only)]
        proof! {
            let old_areas: Map<B::Addr, MemoryArea<B>> = old(self).view_areas();
            let new_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = s + size as int;
            assert(crate::gaps::index_verification::release_updates_coverage(
                &old(self).gaps.root,
                old(self).gaps.tail_start,
                &self.gaps.root,
                self.gaps.tail_start,
                start_usize,
                end_usize,
            ));
            assert forall|x: int|
                self.view_gap_free(x) <==> (
                    old(self).view_gap_free(x) || unmap_range_covers(s, e, x)
                )
            by {};
            assert forall|x: int|
                0 <= x && x < ax_memory_addr::verification::usize_max_as_int()
                implies (self.view_gap_free(x) <==> !areas_cover(new_areas, x))
            by {
                assert(areas_cover(new_areas, x) <==> (
                    areas_cover(old_areas, x) && !unmap_range_covers(s, e, x)
                ));
                assert(old(self).view_gap_free(x) <==> !areas_cover(old_areas, x));
            };
            assert forall|k: B::Addr|
                #[trigger] new_areas.dom().contains(k)
                implies !(area_start_value(&new_areas[k]) < e
                    && s < area_end_value(&new_areas[k]))
            by {
                if area_start_value(&new_areas[k]) < e
                    && s < area_end_value(&new_areas[k])
                {
                    assert(unmap_new_entry_ok(old_areas, new_areas, k, s, e));
                }
            };
            assert forall|x: int|
                0 <= x && x < ax_memory_addr::verification::usize_max_as_int()
                && unmap_range_covers(s, e, x)
                implies self.view_gap_free(x)
            by {
                assert(!areas_cover(new_areas, x));
            };
            assert(final(self).view_ok());
        }
        Ok(())
    }

    /// Preflights every backend touched by an unmap without changing state.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_validate_unmap_preflight_only")]
                match ret {
                    Ok(()) => {
                        let s: int = ax_memory_addr::verification::addr_to_usize(start);
                        size == 0 || (s + size as int
                            <= ax_memory_addr::verification::usize_max_as_int())
                    },
                    Err(MappingError::InvalidParam) => {
                        ax_memory_addr::verification::addr_to_usize(start) + size as int
                            > ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(MappingError::BadState) => {
                        size != 0
                            && ax_memory_addr::verification::addr_to_usize(start) + size as int
                                <= ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn validate_unmap(
        &self,
        start: B::Addr,
        size: usize,
        page_table: &B::PageTable,
    ) -> MappingResult {
        let range = match AddrRange::try_from_start_size(start, size) {
            Some(range) => range,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(ax_memory_addr::verification::addr_to_usize(start) + size as int
                        > ax_memory_addr::verification::usize_max_as_int());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        if range.is_empty() {
            return Ok(());
        }
        #[cfg(verus_only)]
        proof! {
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            assert(s < e);
            assert(e <= ax_memory_addr::verification::usize_max_as_int());
            assert(s + size as int == e);
        }
        let result = self.for_each_intersecting_area_validate(range, page_table);
        match result {
            Ok(()) => Ok(()),
            Err(MappingError::BadState) => Err(MappingError::BadState),
            Err(_) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                Err(MappingError::BadState)
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    < ax_memory_addr::verification::addr_to_usize(range.end),
                no_intersecting_before_start(
                    self.view_areas(),
                    ax_memory_addr::verification::addr_to_usize(range.start),
                    ax_memory_addr::verification::addr_to_usize(range.end),
                ),
            ensures
                #[verifier::proof_note("memory_set_first_intersecting_key_from_successor")]
                first_intersecting_key_ensures(
                    self.view_areas(),
                    range.start,
                    range.end,
                    ret,
                ),
        )
    )]
    fn first_intersecting_key_from_successor(&self, range: AddrRange<B::Addr>) -> Option<B::Addr> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost s: int = ax_memory_addr::verification::addr_to_usize(range.start);
            let ghost e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            let ghost view: Map<B::Addr, MemoryArea<B>> = self.view_areas();
        }
        let successor = successor_ge_key_audit(&self.areas, range.start);
        match successor {
            Some(key) => {
                let before_end = key < range.end;
                if before_end {
                    #[cfg(verus_only)]
                    proof! {
                        ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                        assert(ax_memory_addr::verification::ordering_is_lt(
                            key.partial_cmp_spec(&range.end)));
                        assert(ax_memory_addr::verification::addr_to_usize(key) < e);
                        assert(view.dom().contains(key));
                        assert(area_start_value(&view[key]) == addr_to_usize(key));
                        assert(area_start_value(&view[key])
                            < area_end_value(&view[key]));
                        assert(s <= addr_to_usize(key));
                        assert(area_intersects_unmap_range(&view[key], s, e));
                        assert forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                            implies addr_to_usize(key) <= addr_to_usize(v)
                        by {
                            assert(s <= addr_to_usize(v));
                            assert(addr_to_usize(key) <= addr_to_usize(v));
                        };
                    }
                    Some(key)
                } else {
                    #[cfg(verus_only)]
                    proof! {
                        ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                        assert(!ax_memory_addr::verification::ordering_is_lt(
                            key.partial_cmp_spec(&range.end)));
                        assert(ax_memory_addr::verification::addr_to_usize(key) >= e);
                        assert forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                            implies false
                        by {
                            assert(s <= addr_to_usize(v));
                            assert(addr_to_usize(key) <= addr_to_usize(v));
                            assert(area_start_value(&view[v]) == addr_to_usize(v));
                            assert(area_start_value(&view[v]) < e);
                            assert(addr_to_usize(v) < e);
                            assert(false);
                        };
                    }
                    None
                }
            }
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert forall|v: B::Addr|
                        (#[trigger] view.dom().contains(v)
                            && area_intersects_unmap_range(&view[v], s, e))
                        implies false
                    by {
                        assert(s <= addr_to_usize(v));
                        assert(addr_to_usize(v) < s);
                        assert(false);
                    };
                }
                None
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    < ax_memory_addr::verification::addr_to_usize(range.end),
            ensures
                #[verifier::proof_note("memory_set_first_intersecting_key")]
                first_intersecting_key_ensures(
                    self.view_areas(),
                    range.start,
                    range.end,
                    ret,
                ),
        )
    )]
    fn first_intersecting_key(&self, range: AddrRange<B::Addr>) -> Option<B::Addr> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost s: int = ax_memory_addr::verification::addr_to_usize(range.start);
            let ghost e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            let ghost view: Map<B::Addr, MemoryArea<B>> = self.view_areas();
        }
        let predecessor = predecessor_le_key_audit(&self.areas, range.start);
        match predecessor {
            Some(key) => {
                let area = match self.areas.get(&key) {
                    Some(area) => area,
                    None => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(view.dom().contains(key));
                            lemma_addr_cmp_self_equal::<B>(key);
                            assert(false);
                        }
                        return None;
                    }
                };
                #[cfg(verus_only)]
                proof! {
                    assert(view.dom().contains(key));
                    lemma_addr_cmp_self_equal::<B>(key);
                    let stored = choose|k: B::Addr| {
                        view.dom().contains(k)
                            && key.cmp_spec(&k) is Equal
                            && view[k] == *area
                    };
                    assert(key.cmp_spec(&stored) is Equal);
                    lemma_btree_keys_unique_cmp::<B>(&self.areas, key, stored);
                    assert(stored == key);
                    assert(view[key] == *area);
                }
                let va_range = area.va_range();
                let covers_start = va_range.contains(range.start);
                if covers_start {
                    #[cfg(verus_only)]
                    proof! {
                        assert(area_start_value(&view[key]) <= s
                            && s < area_end_value(&view[key]));
                        assert(area_intersects_unmap_range(&view[key], s, e));
                        assert(addr_to_usize(key) <= s);
                        assert forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                            implies addr_to_usize(key) <= addr_to_usize(v)
                        by {
                            if addr_to_usize(v) < addr_to_usize(key) {
                                assert(addr_to_usize(v) <= s);
                                assert(area_end_value(&view[v])
                                    <= area_start_value(&view[key]));
                                assert(area_end_value(&view[v])
                                    <= addr_to_usize(key));
                                assert(addr_to_usize(key) <= s);
                                assert(s < area_end_value(&view[v]));
                                assert(false);
                            }
                        };
                    }
                    Some(key)
                } else {
                    #[cfg(verus_only)]
                    proof! {
                        assert(area_start_value(&view[key]) <= s);
                        assert(!(area_start_value(&view[key]) <= s
                            && s < area_end_value(&view[key])));
                        assert(area_end_value(&view[key]) <= s);
                        assert(addr_to_usize(key) <= s);
                        assert(no_intersecting_before_start(view, s, e)) by {
                            assert forall|v: B::Addr|
                                (#[trigger] view.dom().contains(v)
                                    && area_intersects_unmap_range(&view[v], s, e))
                                implies s <= addr_to_usize(v)
                            by {
                                if addr_to_usize(v) < s {
                                    if addr_to_usize(v) < addr_to_usize(key) {
                                        assert(area_end_value(&view[v])
                                            <= area_start_value(&view[key]));
                                        assert(area_end_value(&view[v])
                                            <= addr_to_usize(key));
                                        assert(addr_to_usize(key) <= s);
                                        assert(s < area_end_value(&view[v]));
                                        assert(false);
                                    } else if addr_to_usize(key) < addr_to_usize(v) {
                                        assert(false);
                                    } else {
                                        lemma_addr_same_value_cmp_equal::<B>(v, key);
                                        lemma_btree_keys_unique_cmp::<B>(
                                            &self.areas,
                                            v,
                                            key,
                                        );
                                        assert(v == key);
                                        assert(s < area_end_value(&view[v]));
                                        assert(area_end_value(&view[v]) <= s);
                                        assert(false);
                                    }
                                }
                            }
                        };
                    }
                    self.first_intersecting_key_from_successor(range)
                }
            }
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(no_intersecting_before_start(view, s, e)) by {
                        assert forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                            implies s <= addr_to_usize(v)
                        by {
                            assert(s < addr_to_usize(v));
                        }
                    };
                }
                self.first_intersecting_key_from_successor(range)
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    < ax_memory_addr::verification::addr_to_usize(range.end),
            ensures
                #[verifier::proof_note("memory_set_for_each_intersecting_area_unmap_order")]
                match ret {
                    Ok(()) => true,
                    Err(MappingError::BadState) => true,
                    Err(_) => false,
                },
        )
    )]
    fn for_each_intersecting_area_unmap(
        &self,
        range: AddrRange<B::Addr>,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost s: int = ax_memory_addr::verification::addr_to_usize(range.start);
            let ghost e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            let ghost view: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost mut visited: Set<B::Addr> = Set::empty();
        }
        let mut next_key = self.first_intersecting_key(range);
        let mut running = true;
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
            assert(self.view_areas() == view);
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>());
            assert(visited.subset_of(view.dom()));
            assert(first_intersecting_key_ensures(
                view,
                range.start,
                range.end,
                next_key,
            ));
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    vstd::std_specs::btree::btree_map_inv(&self.areas),
                    self.view_areas() == view,
                    ax_memory_addr::verification::addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
                    s == ax_memory_addr::verification::addr_to_usize(range.start),
                    e == ax_memory_addr::verification::addr_to_usize(range.end),
                    s < e,
                    visited.subset_of(view.dom()),
                    forall|v: B::Addr| #[trigger] visited.contains(v)
                        ==> match next_key {
                            Some(k) => ax_memory_addr::verification::addr_to_usize(v)
                                < ax_memory_addr::verification::addr_to_usize(k),
                            None => true,
                        },
                    running ==> match next_key {
                        Some(k) => {
                            &&& view.dom().contains(k)
                            &&& (ax_memory_addr::verification::addr_to_usize(k) < e
                                ==> area_intersects_unmap_range(&view[k], s, e))
                            &&& forall|v: B::Addr|
                                (#[trigger] view.dom().contains(v)
                                    && area_intersects_unmap_range(&view[v], s, e)
                                    && !visited.contains(v))
                                    ==> ax_memory_addr::verification::addr_to_usize(k)
                                        <= ax_memory_addr::verification::addr_to_usize(v)
                        },
                        None => forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                                ==> visited.contains(v),
                    },
                    !running ==> forall|v: B::Addr|
                        (#[trigger] view.dom().contains(v)
                            && area_intersects_unmap_range(&view[v], s, e))
                            ==> visited.contains(v),
                decreases
                    if running { view.dom().difference(visited).len() + 1 } else { 0 },
            )
        )]
        while running {
            let key = match next_key {
                Some(key) => key,
                None => {
                    running = false;
                    continue;
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(next_key == Some(key));
            }
            let before_end = key < range.end;
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                assert(before_end <==> ax_memory_addr::verification::ordering_is_lt(
                    key.partial_cmp_spec(&range.end),
                ));
            }
            if !before_end {
                #[cfg(verus_only)]
                proof! {
                    ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                    assert(!ax_memory_addr::verification::ordering_is_lt(
                        key.partial_cmp_spec(&range.end),
                    ));
                    lemma_addr_not_lt_ge::<B>(key, range.end);
                    assert(ax_memory_addr::verification::addr_to_usize(key) >= e);
                    assert forall|v: B::Addr|
                        (#[trigger] view.dom().contains(v)
                            && area_intersects_unmap_range(&view[v], s, e))
                        implies visited.contains(v)
                    by {
                        if !visited.contains(v) {
                            assert(ax_memory_addr::verification::addr_to_usize(key)
                                <= ax_memory_addr::verification::addr_to_usize(v));
                            assert(area_start_value(&view[v])
                                == ax_memory_addr::verification::addr_to_usize(v));
                            assert(area_start_value(&view[v]) < e);
                            assert(false);
                        }
                    };
                }
                running = false;
                continue;
            }
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                assert(ax_memory_addr::verification::ordering_is_lt(
                    key.partial_cmp_spec(&range.end),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(key) < e);
                assert(view.dom().contains(key));
                assert(area_intersects_unmap_range(&view[key], s, e));
            }
            let area = match self.areas.get(&key) {
                Some(area) => area,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(view.dom().contains(key));
                        lemma_addr_cmp_self_equal::<B>(key);
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(view.dom().contains(key));
                lemma_addr_cmp_self_equal::<B>(key);
                let stored = choose|k: B::Addr| {
                    view.dom().contains(k)
                        && key.cmp_spec(&k) is Equal
                        && view[k] == *area
                };
                assert(key.cmp_spec(&stored) is Equal);
                lemma_btree_keys_unique_cmp::<B>(&self.areas, key, stored);
                assert(stored == key);
                assert(view[key] == *area);
                assert(area_valid(area));
            }
            let area_start = area.start();
            let area_end = area.end();
            let start_before_area = range.start < area_start;
            let unmap_start = if start_before_area {
                area_start
            } else {
                range.start
            };
            let end_before_area = range.end < area_end;
            let unmap_end = if end_before_area { range.end } else { area_end };
            #[cfg(verus_only)]
            proof! {
                assert(view[key] == *area);
                assert(view.dom().contains(key));
                assert(area_start_value(&view[key]) == addr_to_usize(key));
                assert(area_start_value(&view[key]) < area_end_value(&view[key]));
                assert(area_start_value(&view[key]) < e);
                assert(s < area_end_value(&view[key]));
                assert(s < e);
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    range.start,
                    area_start,
                );
                assert(start_before_area
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        range.start.partial_cmp_spec(&area_start),
                    ));
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    range.end,
                    area_end,
                );
                assert(end_before_area
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        range.end.partial_cmp_spec(&area_end),
                    ));
                if start_before_area {
                    assert(s < area_start_value(area));
                    assert(addr_to_usize(unmap_start) == area_start_value(area));
                    assert(vstd::math::max(area_start_value(area), s)
                        == area_start_value(area));
                } else {
                    lemma_addr_not_lt_ge::<B>(range.start, area_start);
                    assert(area_start_value(area) <= s);
                    assert(addr_to_usize(unmap_start) == s);
                    assert(vstd::math::max(area_start_value(area), s) == s);
                }
                if end_before_area {
                    assert(e < area_end_value(area));
                    assert(addr_to_usize(unmap_end) == e);
                    assert(vstd::math::min(area_end_value(area), e) == e);
                } else {
                    lemma_addr_not_lt_ge::<B>(range.end, area_end);
                    assert(area_end_value(area) <= e);
                    assert(addr_to_usize(unmap_end) == area_end_value(area));
                    assert(vstd::math::min(area_end_value(area), e)
                        == area_end_value(area));
                }
                assert(addr_to_usize(unmap_start)
                    == vstd::math::max(area_start_value(area), s));
                assert(addr_to_usize(unmap_end)
                    == vstd::math::min(area_end_value(area), e));
                assert(addr_to_usize(unmap_end) >= addr_to_usize(unmap_start));
            }
            let unmap_size = unmap_end.sub_addr(unmap_start);
            #[cfg(verus_only)]
            proof! {
                assert(unmap_size as int
                    == addr_to_usize(unmap_end) - addr_to_usize(unmap_start));
                assert(area_subrange(area, unmap_start, unmap_size));
                assert(area_valid(area));
            }
            let result = area.unmap_range(unmap_start, unmap_size, context, page_table);
            match result {
                Ok(()) => {
                    #[cfg(verus_only)]
                    proof! {
                        let visited_pre = visited;
                        assert(view.dom().contains(key));
                        assert(!visited_pre.contains(key));
                        self.view_areas().dom().lemma_set_insert_diff_decreases(
                            visited_pre,
                            key,
                        );
                        visited = visited_pre.insert(key);
                    }
                    next_key = successor_gt_key_audit(&self.areas, key);
                    #[cfg(verus_only)]
                    proof! {
                        match next_key {
                            Some(next) => {
                                assert(view.dom().contains(next));
                                assert(ax_memory_addr::verification::addr_to_usize(key)
                                    < ax_memory_addr::verification::addr_to_usize(next));
                                assert forall|v: B::Addr|
                                    #[trigger] visited.contains(v)
                                    implies ax_memory_addr::verification::addr_to_usize(v)
                                        < ax_memory_addr::verification::addr_to_usize(next)
                                by {
                                    if v != key {
                                        assert(visited.contains(v) == false || true);
                                    }
                                };
                                assert forall|v: B::Addr|
                                    (#[trigger] view.dom().contains(v)
                                        && area_intersects_unmap_range(&view[v], s, e)
                                        && !visited.contains(v))
                                    implies ax_memory_addr::verification::addr_to_usize(next)
                                        <= ax_memory_addr::verification::addr_to_usize(v)
                                by {
                                    assert(ax_memory_addr::verification::addr_to_usize(key)
                                        < ax_memory_addr::verification::addr_to_usize(v));
                                };
                                if ax_memory_addr::verification::addr_to_usize(next) < e {
                                    assert(area_intersects_unmap_range(&view[next], s, e)) by {
                                        if ax_memory_addr::verification::addr_to_usize(key) < s {
                                            assert(s < area_end_value(&view[key]));
                                            assert(area_end_value(&view[key])
                                                <= area_start_value(&view[next]));
                                            assert(area_start_value(&view[next])
                                                == ax_memory_addr::verification::addr_to_usize(next));
                                            assert(s < ax_memory_addr::verification::addr_to_usize(next));
                                        }
                                        assert(area_start_value(&view[next])
                                            == ax_memory_addr::verification::addr_to_usize(next));
                                        assert(ax_memory_addr::verification::addr_to_usize(next) < e);
                                        assert(area_end_value(&view[next])
                                            > area_start_value(&view[next]));
                                        assert(s < ax_memory_addr::verification::addr_to_usize(next)
                                            || ax_memory_addr::verification::addr_to_usize(next) <= s);
                                        if !(s < ax_memory_addr::verification::addr_to_usize(next)) {
                                            assert(ax_memory_addr::verification::addr_to_usize(next) == s);
                                            assert(s < area_end_value(&view[next]));
                                        }
                                        assert(area_start_value(&view[next]) < e);
                                        assert(s < area_end_value(&view[next]));
                                    };
                                }
                            },
                            None => {
                                assert forall|v: B::Addr|
                                    (#[trigger] view.dom().contains(v)
                                        && area_intersects_unmap_range(&view[v], s, e))
                                    implies visited.contains(v)
                                by {
                                    if !visited.contains(v) {
                                        assert(ax_memory_addr::verification::addr_to_usize(key)
                                            < ax_memory_addr::verification::addr_to_usize(v));
                                        assert(ax_memory_addr::verification::addr_to_usize(v)
                                            <= ax_memory_addr::verification::addr_to_usize(key));
                                        assert(false);
                                    }
                                };
                            },
                        }
                    }
                }
                Err(MappingError::BadState) => {
                    return Err(MappingError::BadState);
                }
                Err(_) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    < ax_memory_addr::verification::addr_to_usize(range.end),
            ensures
                #[verifier::proof_note("memory_set_for_each_intersecting_area_validate_order")]
                match ret {
                    Ok(()) => true,
                    Err(MappingError::BadState) => true,
                    Err(_) => false,
                },
        )
    )]
    fn for_each_intersecting_area_validate(
        &self,
        range: AddrRange<B::Addr>,
        page_table: &B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost s: int = ax_memory_addr::verification::addr_to_usize(range.start);
            let ghost e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            let ghost view: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost mut visited: Set<B::Addr> = Set::empty();
        }
        let mut next_key = self.first_intersecting_key(range);
        let mut running = true;
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
            assert(self.view_areas() == view);
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>());
            assert(visited.subset_of(view.dom()));
            assert(first_intersecting_key_ensures(
                view,
                range.start,
                range.end,
                next_key,
            ));
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    vstd::std_specs::btree::btree_map_inv(&self.areas),
                    self.view_areas() == view,
                    ax_memory_addr::verification::addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
                    s == ax_memory_addr::verification::addr_to_usize(range.start),
                    e == ax_memory_addr::verification::addr_to_usize(range.end),
                    s < e,
                    visited.subset_of(view.dom()),
                    forall|v: B::Addr| #[trigger] visited.contains(v)
                        ==> match next_key {
                            Some(k) => ax_memory_addr::verification::addr_to_usize(v)
                                < ax_memory_addr::verification::addr_to_usize(k),
                            None => true,
                        },
                    running ==> match next_key {
                        Some(k) => {
                            &&& view.dom().contains(k)
                            &&& (ax_memory_addr::verification::addr_to_usize(k) < e
                                ==> area_intersects_unmap_range(&view[k], s, e))
                            &&& forall|v: B::Addr|
                                (#[trigger] view.dom().contains(v)
                                    && area_intersects_unmap_range(&view[v], s, e)
                                    && !visited.contains(v))
                                    ==> ax_memory_addr::verification::addr_to_usize(k)
                                        <= ax_memory_addr::verification::addr_to_usize(v)
                        },
                        None => forall|v: B::Addr|
                            (#[trigger] view.dom().contains(v)
                                && area_intersects_unmap_range(&view[v], s, e))
                                ==> visited.contains(v),
                    },
                    !running ==> forall|v: B::Addr|
                        (#[trigger] view.dom().contains(v)
                            && area_intersects_unmap_range(&view[v], s, e))
                            ==> visited.contains(v),
                decreases
                    if running { view.dom().difference(visited).len() + 1 } else { 0 },
            )
        )]
        while running {
            let key = match next_key {
                Some(key) => key,
                None => {
                    running = false;
                    continue;
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(next_key == Some(key));
            }
            let before_end = key < range.end;
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                assert(before_end <==> ax_memory_addr::verification::ordering_is_lt(
                    key.partial_cmp_spec(&range.end),
                ));
            }
            if !before_end {
                #[cfg(verus_only)]
                proof! {
                    ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                    assert(!ax_memory_addr::verification::ordering_is_lt(
                        key.partial_cmp_spec(&range.end),
                    ));
                    lemma_addr_not_lt_ge::<B>(key, range.end);
                    assert(ax_memory_addr::verification::addr_to_usize(key) >= e);
                    assert forall|v: B::Addr|
                        (#[trigger] view.dom().contains(v)
                            && area_intersects_unmap_range(&view[v], s, e))
                        implies visited.contains(v)
                    by {
                        if !visited.contains(v) {
                            assert(ax_memory_addr::verification::addr_to_usize(key)
                                <= ax_memory_addr::verification::addr_to_usize(v));
                            assert(area_start_value(&view[v])
                                == ax_memory_addr::verification::addr_to_usize(v));
                            assert(area_start_value(&view[v]) < e);
                            assert(false);
                        }
                    };
                }
                running = false;
                continue;
            }
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(key, range.end);
                assert(ax_memory_addr::verification::ordering_is_lt(
                    key.partial_cmp_spec(&range.end),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(key) < e);
                assert(view.dom().contains(key));
                assert(area_intersects_unmap_range(&view[key], s, e));
            }
            let area = match self.areas.get(&key) {
                Some(area) => area,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(view.dom().contains(key));
                        lemma_addr_cmp_self_equal::<B>(key);
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(view.dom().contains(key));
                lemma_addr_cmp_self_equal::<B>(key);
                let stored = choose|k: B::Addr| {
                    view.dom().contains(k)
                        && key.cmp_spec(&k) is Equal
                        && view[k] == *area
                };
                assert(key.cmp_spec(&stored) is Equal);
                lemma_btree_keys_unique_cmp::<B>(&self.areas, key, stored);
                assert(stored == key);
                assert(view[key] == *area);
                assert(area_valid(area));
            }
            let area_start = area.start();
            let area_end = area.end();
            let start_before_area = range.start < area_start;
            let unmap_start = if start_before_area {
                area_start
            } else {
                range.start
            };
            let end_before_area = range.end < area_end;
            let unmap_end = if end_before_area { range.end } else { area_end };
            #[cfg(verus_only)]
            proof! {
                assert(view[key] == *area);
                assert(view.dom().contains(key));
                assert(area_start_value(&view[key]) == addr_to_usize(key));
                assert(area_start_value(&view[key]) < area_end_value(&view[key]));
                assert(area_start_value(&view[key]) < e);
                assert(s < area_end_value(&view[key]));
                assert(s < e);
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    range.start,
                    area_start,
                );
                assert(start_before_area
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        range.start.partial_cmp_spec(&area_start),
                    ));
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    range.end,
                    area_end,
                );
                assert(end_before_area
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        range.end.partial_cmp_spec(&area_end),
                    ));
                if start_before_area {
                    assert(s < area_start_value(area));
                    assert(addr_to_usize(unmap_start) == area_start_value(area));
                    assert(vstd::math::max(area_start_value(area), s)
                        == area_start_value(area));
                } else {
                    lemma_addr_not_lt_ge::<B>(range.start, area_start);
                    assert(area_start_value(area) <= s);
                    assert(addr_to_usize(unmap_start) == s);
                    assert(vstd::math::max(area_start_value(area), s) == s);
                }
                if end_before_area {
                    assert(e < area_end_value(area));
                    assert(addr_to_usize(unmap_end) == e);
                    assert(vstd::math::min(area_end_value(area), e) == e);
                } else {
                    lemma_addr_not_lt_ge::<B>(range.end, area_end);
                    assert(area_end_value(area) <= e);
                    assert(addr_to_usize(unmap_end) == area_end_value(area));
                    assert(vstd::math::min(area_end_value(area), e)
                        == area_end_value(area));
                }
                assert(addr_to_usize(unmap_start)
                    == vstd::math::max(area_start_value(area), s));
                assert(addr_to_usize(unmap_end)
                    == vstd::math::min(area_end_value(area), e));
                assert(addr_to_usize(unmap_end) >= addr_to_usize(unmap_start));
            }
            let unmap_size = unmap_end.sub_addr(unmap_start);
            #[cfg(verus_only)]
            proof! {
                assert(unmap_size as int
                    == addr_to_usize(unmap_end) - addr_to_usize(unmap_start));
                assert(area_subrange(area, unmap_start, unmap_size));
                assert(area_valid(area));
            }
            let result = area.validate_unmap_range(unmap_start, unmap_size, page_table);
            match result {
                Ok(()) => {
                    #[cfg(verus_only)]
                    proof! {
                        let visited_pre = visited;
                        assert(view.dom().contains(key));
                        assert(!visited_pre.contains(key));
                        self.view_areas().dom().lemma_set_insert_diff_decreases(
                            visited_pre,
                            key,
                        );
                        visited = visited_pre.insert(key);
                    }
                    next_key = successor_gt_key_audit(&self.areas, key);
                    #[cfg(verus_only)]
                    proof! {
                        match next_key {
                            Some(next) => {
                                assert(view.dom().contains(next));
                                assert(ax_memory_addr::verification::addr_to_usize(key)
                                    < ax_memory_addr::verification::addr_to_usize(next));
                                assert forall|v: B::Addr|
                                    #[trigger] visited.contains(v)
                                    implies ax_memory_addr::verification::addr_to_usize(v)
                                        < ax_memory_addr::verification::addr_to_usize(next)
                                by {
                                    if v != key {
                                        assert(visited.contains(v) == false || true);
                                    }
                                };
                                assert forall|v: B::Addr|
                                    (#[trigger] view.dom().contains(v)
                                        && area_intersects_unmap_range(&view[v], s, e)
                                        && !visited.contains(v))
                                    implies ax_memory_addr::verification::addr_to_usize(next)
                                        <= ax_memory_addr::verification::addr_to_usize(v)
                                by {
                                    assert(ax_memory_addr::verification::addr_to_usize(key)
                                        < ax_memory_addr::verification::addr_to_usize(v));
                                };
                                if ax_memory_addr::verification::addr_to_usize(next) < e {
                                    assert(area_intersects_unmap_range(&view[next], s, e)) by {
                                        if ax_memory_addr::verification::addr_to_usize(key) < s {
                                            assert(s < area_end_value(&view[key]));
                                            assert(area_end_value(&view[key])
                                                <= area_start_value(&view[next]));
                                            assert(area_start_value(&view[next])
                                                == ax_memory_addr::verification::addr_to_usize(next));
                                            assert(s < ax_memory_addr::verification::addr_to_usize(next));
                                        }
                                        assert(area_start_value(&view[next])
                                            == ax_memory_addr::verification::addr_to_usize(next));
                                        assert(ax_memory_addr::verification::addr_to_usize(next) < e);
                                        assert(area_end_value(&view[next])
                                            > area_start_value(&view[next]));
                                        assert(s < ax_memory_addr::verification::addr_to_usize(next)
                                            || ax_memory_addr::verification::addr_to_usize(next) <= s);
                                        if !(s < ax_memory_addr::verification::addr_to_usize(next)) {
                                            assert(ax_memory_addr::verification::addr_to_usize(next) == s);
                                            assert(s < area_end_value(&view[next]));
                                        }
                                        assert(area_start_value(&view[next]) < e);
                                        assert(s < area_end_value(&view[next]));
                                    };
                                }
                            },
                            None => {
                                assert forall|v: B::Addr|
                                    (#[trigger] view.dom().contains(v)
                                        && area_intersects_unmap_range(&view[v], s, e))
                                    implies visited.contains(v)
                                by {
                                    if !visited.contains(v) {
                                        assert(ax_memory_addr::verification::addr_to_usize(key)
                                            < ax_memory_addr::verification::addr_to_usize(v));
                                        assert(ax_memory_addr::verification::addr_to_usize(v)
                                            <= ax_memory_addr::verification::addr_to_usize(key));
                                        assert(false);
                                    }
                                };
                            },
                        }
                    }
                }
                Err(MappingError::BadState) => {
                    return Err(MappingError::BadState);
                }
                Err(_) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            }
        }
        Ok(())
    }

    /// Remove memory area metadata without calling the backend's unmap hook.
    ///
    /// This is intended for callers that have already moved or detached the
    /// affected page-table entries and only need to update VMA bookkeeping.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_unmap_metadata_exact_coverage")]
                match ret {
                    Ok(()) => {
                        let s: int = ax_memory_addr::verification::addr_to_usize(start);
                        let e: int = s + size as int;
                        if size == 0 {
                            final(self).view_ok()
                                && final(self).view_areas() == old(self).view_areas()
                                && forall|x: int|
                                    final(self).view_gap_free(x)
                                        <==> old(self).view_gap_free(x)
                        } else {
                            &&& s < e
                            &&& e <= ax_memory_addr::verification::usize_max_as_int()
                            &&& final(self).view_ok()
                            &&& unmap_areas_result(
                                old(self).view_areas(),
                                final(self).view_areas(),
                                s,
                                e,
                            )
                            &&& forall|k: B::Addr|
                                #[trigger] final(self).view_areas().dom().contains(k)
                                ==> !(area_start_value(&final(self).view_areas()[k]) < e
                                    && s < area_end_value(&final(self).view_areas()[k]))
                            &&& forall|x: int|
                                unmap_range_covers(s, e, x)
                                    ==> !areas_cover(final(self).view_areas(), x)
                            &&& forall|x: int|
                                0 <= x
                                    && x < ax_memory_addr::verification::usize_max_as_int()
                                    && unmap_range_covers(s, e, x)
                                    ==> final(self).view_gap_free(x)
                            &&& forall|x: int|
                                final(self).view_gap_free(x) <==> (
                                    old(self).view_gap_free(x)
                                        || unmap_range_covers(s, e, x)
                                )
                        }
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        &&& ax_memory_addr::verification::addr_to_usize(start) + size as int
                            > ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn unmap_metadata(&mut self, start: B::Addr, size: usize) -> MappingResult {
        let range =
            AddrRange::try_from_start_size(start, size).ok_or(MappingError::InvalidParam)?;
        if range.is_empty() {
            return Ok(());
        }
        let prepared = self.prepare_unmap_metadata(range)?;
        self.areas = prepared;
        let start_usize: usize = range.start.into();
        let end_usize: usize = range.end.into();
        #[cfg(verus_only)]
        proof! {
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = s + size as int;
            assert(start_usize as int == s);
            assert(end_usize as int == e);
            assert(s < e);
            let old_areas: Map<B::Addr, MemoryArea<B>> = old(self).view_areas();
            let new_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            assert(unmap_areas_result(old_areas, new_areas, s, e));
            assert(areas_well_formed(new_areas));
            lemma_unmap_areas_cover::<B>(old_areas, new_areas, s, e);
        }
        self.gaps.release(start_usize..end_usize);
        #[cfg(verus_only)]
        proof! {
            let old_areas: Map<B::Addr, MemoryArea<B>> = old(self).view_areas();
            let new_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let s: int = ax_memory_addr::verification::addr_to_usize(start);
            let e: int = s + size as int;
            assert(crate::gaps::index_verification::release_updates_coverage(
                &old(self).gaps.root,
                old(self).gaps.tail_start,
                &self.gaps.root,
                self.gaps.tail_start,
                start_usize,
                end_usize,
            ));
            assert forall|x: int|
                self.view_gap_free(x) <==> (
                    old(self).view_gap_free(x) || unmap_range_covers(s, e, x)
                )
            by {
                assert(crate::gaps::gap_index_free(&self.gaps, x)
                    <==> (crate::gaps::gap_index_free(&old(self).gaps, x)
                        || (start_usize as int <= x && x < end_usize as int)));
                assert(start_usize as int == s && end_usize as int == e);
            };
            assert forall|x: int|
                0 <= x && x < ax_memory_addr::verification::usize_max_as_int()
                implies (self.view_gap_free(x) <==> !areas_cover(new_areas, x))
            by {
                assert(areas_cover(new_areas, x) <==> (
                    areas_cover(old_areas, x) && !unmap_range_covers(s, e, x)
                ));
                assert(old(self).view_gap_free(x) <==> !areas_cover(old_areas, x));
            };
            assert(final(self).view_ok());
        }
        Ok(())
    }

    /// Stages fallible splits in an unpublished tree, retaining the complete
    /// preimage until the page-table operation has committed.
    #[cfg_attr(verus_only, verifier::rlimit(120))]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    < ax_memory_addr::verification::addr_to_usize(range.end),
            ensures
                #[verifier::proof_note("memory_set_prepare_unmap_metadata_exact_staging")]
                match ret {
                    Ok(prepared) => {
                        let s: int = ax_memory_addr::verification::addr_to_usize(range.start);
                        let e: int = ax_memory_addr::verification::addr_to_usize(range.end);
                        &&& unmap_areas_result(self.view_areas(), prepared@, s, e)
                        &&& areas_well_formed(prepared@)
                        &&& vstd::std_specs::btree::btree_map_inv(&prepared)
                    },
                    Err(MappingError::BadState) => true,
                    Err(_) => false,
                }
        )
    )]
    fn prepare_unmap_metadata(
        &self,
        range: AddrRange<B::Addr>,
    ) -> MappingResult<BTreeMap<B::Addr, MemoryArea<B>>> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost s: int = ax_memory_addr::verification::addr_to_usize(range.start);
            let ghost e: int = ax_memory_addr::verification::addr_to_usize(range.end);
            let ghost mut stop_wide_key: Option<B::Addr> = None;
        }
        let mut areas = super::clone_areas_audit(&self.areas);
        let start = range.start;
        let end = range.end;
        #[cfg(verus_only)]
        proof! {
            assert(areas@ == old_areas);
            assert(vstd::std_specs::btree::btree_map_inv(&areas));
            assert(areas_well_formed(areas@));
            assert(s < e);
        }
        let mut removing = true;
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    vstd::std_specs::btree::btree_map_inv(&areas),
                    areas_well_formed(areas@),
                    s == ax_memory_addr::verification::addr_to_usize(start),
                    e == ax_memory_addr::verification::addr_to_usize(end),
                    s < e,
                    forall|k: B::Addr| #[trigger] areas@.dom().contains(k)
                        ==> old_areas.dom().contains(k)
                            && areas@[k] == old_areas[k],
                    forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                        && !(s <= ax_memory_addr::verification::addr_to_usize(k)
                            && ax_memory_addr::verification::addr_to_usize(k) < e
                            && area_end_value(&old_areas[k]) <= e)
                        ==> areas@.dom().contains(k)
                            && areas@[k] == old_areas[k],
                    forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                        && s <= ax_memory_addr::verification::addr_to_usize(k)
                        && ax_memory_addr::verification::addr_to_usize(k) < e
                        && area_end_value(&old_areas[k]) <= e
                        ==> !areas@.dom().contains(k) || areas@[k] == old_areas[k],
                    !removing ==> match stop_wide_key {
                        Some(w) => {
                            &&& areas@.dom().contains(w)
                            &&& s <= ax_memory_addr::verification::addr_to_usize(w)
                            &&& ax_memory_addr::verification::addr_to_usize(w) < e
                            &&& e < area_end_value(&old_areas[w])
                            &&& areas@[w] == old_areas[w]
                            &&& forall|v: B::Addr|
                                #[trigger] areas@.dom().contains(v)
                                    && s <= ax_memory_addr::verification::addr_to_usize(v)
                                    && ax_memory_addr::verification::addr_to_usize(v) < e
                                    ==> ax_memory_addr::verification::addr_to_usize(w)
                                        <= ax_memory_addr::verification::addr_to_usize(v)
                        },
                        None => forall|v: B::Addr|
                            #[trigger] areas@.dom().contains(v)
                                ==> !(s <= ax_memory_addr::verification::addr_to_usize(v)
                                    && ax_memory_addr::verification::addr_to_usize(v) < e),
                    },
                decreases
                    if removing { areas@.dom().len() + 1 } else { 0 },
            )
        )]
        while removing {
            let first_opt = first_in_range_key_audit(&areas, start, end);
            match first_opt {
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert forall|v: B::Addr|
                            #[trigger] areas@.dom().contains(v)
                            implies !(s <= ax_memory_addr::verification::addr_to_usize(v)
                                && ax_memory_addr::verification::addr_to_usize(v) < e)
                        by {};
                        stop_wide_key = None;
                    }
                    removing = false;
                }
                Some(area_start) => {
                    let area = match areas.get(&area_start) {
                        Some(area) => area,
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                lemma_addr_cmp_self_equal::<B>(area_start);
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    };
                    let area_end = area.end();
                    let before_end_lt = end < area_end;
                    if !before_end_lt {
                        #[cfg(verus_only)]
                        proof! {
                            ax_memory_addr::verification::lemma_addr_lt_matches(end, area_end);
                            assert(!ax_memory_addr::verification::ordering_is_lt(
                                end.partial_cmp_spec(&area_end),
                            ));
                            lemma_addr_not_lt_ge::<B>(end, area_end);
                            assert(e >= area_end_value(area));
                            assert(areas@[area_start] == old_areas[area_start]);
                            assert(area_end_value(&old_areas[area_start]) <= e);
                            assert(s <= ax_memory_addr::verification::addr_to_usize(area_start));
                            assert(ax_memory_addr::verification::addr_to_usize(area_start) < e);
                        }
                        let removed = areas.remove(&area_start);
                        match removed {
                            Some(_) => {}
                            None => {
                                #[cfg(verus_only)]
                                proof! {
                                    lemma_addr_cmp_self_equal::<B>(area_start);
                                    assert(false);
                                }
                                return Err(MappingError::BadState);
                            }
                        }
                    } else {
                        #[cfg(verus_only)]
                        proof! {
                            ax_memory_addr::verification::lemma_addr_lt_matches(end, area_end);
                            assert(ax_memory_addr::verification::ordering_is_lt(
                                end.partial_cmp_spec(&area_end),
                            ));
                            assert(e < area_end_value(area));
                            assert(areas@[area_start] == old_areas[area_start]);
                            assert(e < area_end_value(&old_areas[area_start]));
                            stop_wide_key = Some(area_start);
                            assert(areas@.dom().contains(area_start));
                            assert(s <= ax_memory_addr::verification::addr_to_usize(area_start));
                            assert(ax_memory_addr::verification::addr_to_usize(area_start) < e);
                            assert(e < area_end_value(&old_areas[area_start]));
                            assert(areas@[area_start] == old_areas[area_start]);
                            assert forall|v: B::Addr|
                                #[trigger] areas@.dom().contains(v)
                                    && s <= ax_memory_addr::verification::addr_to_usize(v)
                                    && ax_memory_addr::verification::addr_to_usize(v) < e
                                implies ax_memory_addr::verification::addr_to_usize(area_start)
                                    <= ax_memory_addr::verification::addr_to_usize(v)
                            by {};
                        }
                        removing = false;
                    }
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(unmap_removed_stage::<B>(old_areas, areas@, s, e));
        }

        let before_opt = predecessor_lt_key_audit(&areas, start);
        if let Some(before_key) = before_opt {
            let before = match areas.get(&before_key) {
                Some(area) => area,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        lemma_addr_cmp_self_equal::<B>(before_key);
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            };
            let before_end = before.end();
            let start_before_before_end = start < before_end;
            if start_before_before_end {
                let end_before_before_end = end < before_end;
                if !end_before_before_end {
                    let mut before_area = match areas.remove(&before_key) {
                        Some(area) => area,
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                lemma_addr_cmp_self_equal::<B>(before_key);
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    };
                    let shrink_size = start.sub_addr(before_key);
                    match before_area.shrink_right_metadata(shrink_size) {
                        Ok(()) => {}
                        Err(MappingError::BadState) => {
                            return Err(MappingError::BadState);
                        }
                        Err(_) => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    }
                    let replaced = areas.insert(before_key, before_area);
                    if replaced.is_some() {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                } else {
                    let mut before_area = match areas.remove(&before_key) {
                        Some(area) => area,
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                lemma_addr_cmp_self_equal::<B>(before_key);
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    };
                    let right_part = match before_area.split(end) {
                        Ok(Some(right_part)) => right_part,
                        Ok(None) => return Err(MappingError::BadState),
                        Err(MappingError::BadState) => return Err(MappingError::BadState),
                        Err(_) => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    };
                    let shrink_size = start.sub_addr(before_key);
                    match before_area.shrink_right_metadata(shrink_size) {
                        Ok(()) => {}
                        Err(MappingError::BadState) => {
                            return Err(MappingError::BadState);
                        }
                        Err(_) => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(false);
                            }
                            return Err(MappingError::BadState);
                        }
                    }
                    let right_start = right_part.start();
                    #[cfg(verus_only)]
                    proof! {
                        assert(area_start_value(&right_part)
                            == ax_memory_addr::verification::addr_to_usize(end));
                        lemma_addr_eq_spec_matches_value::<B>(right_start, end);
                        assert(right_start.eq_spec(&end));
                    }
                    if right_start != end {
                        return Err(MappingError::BadState);
                    }
                    let replaced_before = areas.insert(before_key, before_area);
                    if replaced_before.is_some() {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                    let replaced_right = areas.insert(end, right_part);
                    if replaced_right.is_some() {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                }
            }
        }

        let after_opt = successor_ge_key_audit(&areas, start);
        if let Some(after_start) = after_opt {
            let start_lt_after_end = after_start < end;
            if start_lt_after_end {
                let mut new_area = match areas.remove(&after_start) {
                    Some(area) => area,
                    None => {
                        #[cfg(verus_only)]
                        proof! {
                            lemma_addr_cmp_self_equal::<B>(after_start);
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                };
                let after_end = new_area.end();
                let shrink_size = after_end.sub_addr(end);
                match new_area.shrink_left_metadata(shrink_size) {
                    Ok(()) => {}
                    Err(MappingError::BadState) => {
                        return Err(MappingError::BadState);
                    }
                    Err(_) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                }
                let new_start = new_area.start();
                #[cfg(verus_only)]
                proof! {
                    assert(area_start_value(&new_area)
                        == ax_memory_addr::verification::addr_to_usize(end));
                    lemma_addr_eq_spec_matches_value::<B>(new_start, end);
                    assert(new_start.eq_spec(&end));
                }
                if new_start != end {
                    return Err(MappingError::BadState);
                }
                let replaced = areas.insert(end, new_area);
                if replaced.is_some() {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(s == ax_memory_addr::verification::addr_to_usize(range.start));
            assert(e == ax_memory_addr::verification::addr_to_usize(range.end));
            assert(keys_have_unique_numeric_values::<B>(old_areas)) by {
                assert(self.view_areas() == old_areas);
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
                assert forall|a: B::Addr, b: B::Addr|
                    #[trigger] old_areas.dom().contains(a)
                        && #[trigger] old_areas.dom().contains(b)
                        && ax_memory_addr::verification::addr_to_usize(a)
                            == ax_memory_addr::verification::addr_to_usize(b)
                    implies a == b
                by {
                    lemma_addr_same_value_cmp_equal::<B>(a, b);
                    assert(self.areas@.dom().contains(a));
                    assert(self.areas@.dom().contains(b));
                    lemma_btree_keys_unique_cmp::<B>(&self.areas, a, b);
                };
            };
            assert(areas_well_formed(areas@));
            assert(forall|k: B::Addr| #[trigger] areas@.dom().contains(k)
                ==> old_areas.dom().contains(k)
                    || ax_memory_addr::verification::addr_to_usize(k) == e);
            assert(forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                && (area_end_value(&old_areas[k]) <= s
                    || e <= area_start_value(&old_areas[k]))
                ==> areas@.dom().contains(k) && areas@[k] == old_areas[k]);
            assert(forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                && s <= ax_memory_addr::verification::addr_to_usize(k)
                && ax_memory_addr::verification::addr_to_usize(k) < e
                && area_end_value(&old_areas[k]) <= e
                ==> !areas@.dom().contains(k));
            assert forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                && area_start_value(&old_areas[k]) < s
                && s < area_end_value(&old_areas[k])
                implies areas@.dom().contains(k)
                    && area_start_value(&areas@[k]) == area_start_value(&old_areas[k])
                    && area_end_value(&areas@[k]) == s
                    && area_flags(&areas@[k]) == area_flags(&old_areas[k])
                    && area_reported_flags(&areas@[k]) == area_reported_flags(&old_areas[k])
                    && area_max_flags(&areas@[k]) == area_max_flags(&old_areas[k])
            by {};
            assert forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                && s < area_end_value(&old_areas[k])
                && area_start_value(&old_areas[k]) < e
                && e < area_end_value(&old_areas[k])
                implies areas@.dom().contains(end)
                    && ax_memory_addr::verification::addr_to_usize(end) == e
                    && area_start_value(&areas@[end]) == e
                    && area_end_value(&areas@[end]) == area_end_value(&old_areas[k])
                    && area_flags(&areas@[end]) == area_flags(&old_areas[k])
                    && area_reported_flags(&areas@[end])
                        == area_reported_flags(&old_areas[k])
                    && area_max_flags(&areas@[end]) == area_max_flags(&old_areas[k])
            by {};
            assert forall|k: B::Addr| #[trigger] old_areas.dom().contains(k)
                && area_start_value(&old_areas[k]) < s
                && s < area_end_value(&old_areas[k])
                && !(e < area_end_value(&old_areas[k]))
                implies true
            by {};
            assert(unmap_areas_result::<B>(old_areas, areas@, s, e));
            lemma_unmap_areas_well_formed::<B>(old_areas, areas@, s, e);
        }
        Ok(areas)
    }
}
