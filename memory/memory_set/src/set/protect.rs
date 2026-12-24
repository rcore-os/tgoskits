use super::*;

type ProtectOperation<Addr, Flags> = (Addr, Addr, Addr, Flags, Flags, Flags);

#[cfg(verus_only)]
verus! {
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use crate::{
    area_end, area_flags, area_max_flags, area_reported_flags, area_same_metadata,
    area_start, area_subrange, area_valid,
};
use ax_memory_addr::verification::{
    addr_laws, addr_ordering_consistent, addr_to_usize, checked_add_matches,
    lemma_addr_le_matches, lemma_addr_lt_matches, ordering_is_le, ordering_is_lt, sub_addr_matches,
    usize_max_as_int,
};
use vstd::map::Map;
use vstd::set::Set;
use vstd::std_specs::btree::{
    btree_map_get_ensures, btree_map_inv, btree_map_wf, key_obeys_cmp_spec,
};
use vstd::std_specs::cmp::{OrdSpec, PartialEqSpec, PartialOrdSpec};

// ---------------------------------------------------------------------------
// Audited map-cursor and unique-key helpers (shared proof idioms).
// ---------------------------------------------------------------------------

/// The outcome of the audited first-key query, mirroring the trait contract.
pub open spec fn protect_traversal_first_contract<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    first: Option<B::Addr>,
) -> bool {
    match first {
        Some(found) => {
            &&& areas@.contains_key(found)
            &&& forall|other: B::Addr| #[trigger] areas@.contains_key(other)
                ==> addr_to_usize(found) <= addr_to_usize(other)
        },
        None => forall|other: B::Addr| #[trigger] areas@.contains_key(other) ==> false,
    }
}

/// The outcome of the audited successor query, mirroring the trait contract.
pub open spec fn protect_traversal_successor_contract<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    successor: Option<B::Addr>,
) -> bool {
    match successor {
        Some(found) => {
            &&& areas@.contains_key(found)
            &&& addr_to_usize(key) < addr_to_usize(found)
            &&& forall|other: B::Addr| #[trigger] areas@.contains_key(other)
                && addr_to_usize(key) < addr_to_usize(other)
                ==> addr_to_usize(found) <= addr_to_usize(other)
        },
        None => forall|other: B::Addr| #[trigger] areas@.contains_key(other)
            ==> addr_to_usize(other) <= addr_to_usize(key),
    }
}

/// Traversal state shared by the protect passes: `visited` is the ascending
/// sequence of keys already inspected, and `next` is the cursor key.
pub open spec fn protect_traversal_ok<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    visited: Seq<B::Addr>,
    next: Option<B::Addr>,
) -> bool {
    &&& forall|i: int| 0 <= i < visited.len()
        ==> #[trigger] areas.dom().contains(visited[i])
    &&& forall|i: int, j: int| 0 <= i < j < visited.len()
        ==> addr_to_usize(visited[i]) < addr_to_usize(visited[j])
    &&& match next {
        Some(n) => {
            &&& areas.dom().contains(n)
            &&& forall|k: B::Addr| #[trigger] areas.dom().contains(k)
                && addr_to_usize(k) < addr_to_usize(n)
                ==> visited.contains(k)
            &&& forall|i: int| 0 <= i < visited.len()
                ==> #[trigger] addr_to_usize(visited[i]) < addr_to_usize(n)
        },
        None => {
            &&& forall|k: B::Addr| #[trigger] areas.dom().contains(k)
                ==> visited.contains(k)
        },
    }
}

/// A strictly decreasing measure for the cursor walk.
pub open spec fn protect_remaining_measure<B: MappingBackend>(
    next: Option<B::Addr>,
) -> int {
    match next {
        Some(k) => {
            if addr_to_usize(k) <= usize::MAX as int {
                (usize::MAX as int) + 1 - addr_to_usize(k)
            } else {
                0
            }
        },
        None => 0,
    }
}

proof fn lemma_protect_same_addr_cmp_equal<B: MappingBackend>(
    a: B::Addr,
    b: B::Addr,
)
    requires
        addr_laws::<B::Addr>(),
        addr_to_usize(a) == addr_to_usize(b),
    ensures
        a.cmp_spec(&b) == core::cmp::Ordering::Equal,
{
    match a.cmp_spec(&b) {
        core::cmp::Ordering::Less => {
            assert(addr_to_usize(a) < addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
        core::cmp::Ordering::Greater => {
            assert(addr_to_usize(a) > addr_to_usize(b));
            assert(false);
        },
    }
}

proof fn lemma_protect_same_addr_keys_equal<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    a: B::Addr,
    b: B::Addr,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        btree_map_inv(areas),
        areas@.contains_key(a),
        areas@.contains_key(b),
        addr_to_usize(a) == addr_to_usize(b),
    ensures
        a == b,
{
    lemma_protect_same_addr_cmp_equal::<B>(a, b);
    assert(a.cmp_spec(&b) == core::cmp::Ordering::Equal);
    if a != b {
        assert(areas@.contains_key(a));
        assert(areas@.contains_key(b));
        assert(a.cmp_spec(&b) == core::cmp::Ordering::Equal);
        assert(false);
    }
}

proof fn lemma_protect_get_area<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    result: Option<&MemoryArea<B>>,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        btree_map_inv(areas),
        areas_well_formed(areas@),
        areas@.contains_key(key),
        btree_map_get_ensures(areas, &key, result),
    ensures
        result is Some,
        *result->0 == areas@[key],
        area_start_value(result->0) == addr_to_usize(key),
        area_nonempty(result->0),
        area_valid(result->0),
{
    assert(vstd::laws_cmp::obeys_cmp::<&B::Addr>());
    assert(<B::Addr as vstd::std_specs::borrow::BorrowSpec<B::Addr>>::obeys_borrow_spec());
    assert(btree_map_inv(areas));
    match result {
        Some(value) => {
            let other = choose|other: B::Addr|
                areas@.contains_key(other)
                    && key.cmp_spec(&other) == core::cmp::Ordering::Equal
                    && areas@[other] == *value;
            assert(areas@.contains_key(other));
            assert(key.cmp_spec(&other) == core::cmp::Ordering::Equal);
            if other != key {
                assert(areas@.contains_key(key));
                assert(areas@.contains_key(other));
                assert(key.cmp_spec(&other) == core::cmp::Ordering::Equal);
                assert(false);
            }
            assert(other == key);
            assert(*value == areas@[key]);
            assert(area_start_value(&areas@[key]) == addr_to_usize(key));
            assert(area_nonempty(&areas@[key]));
            assert(area_start_value(value) == addr_to_usize(key));
            assert(area_nonempty(value));
            assert(addr_laws::<B::Addr>());
            assert(area_start_value(value) < area_end_value(value));
            assert(area_valid(value));
        },
        None => {
            assert(areas@.contains_key(key));
            lemma_protect_same_addr_cmp_equal::<B>(key, key);
            assert(key.cmp_spec(&key) == core::cmp::Ordering::Equal);
            assert(false);
        },
    }
}

proof fn lemma_protect_area_subrange<B: MappingBackend>(
    area: &MemoryArea<B>,
    start: B::Addr,
    size: usize,
)
    requires
        area_valid(area),
        area_start_value(area) <= addr_to_usize(start),
        addr_to_usize(start) + size as int <= area_end_value(area),
    ensures
        area_subrange(area, start, size),
{
    assert(addr_laws::<B::Addr>());
    assert(area_subrange(area, start, size));
}

proof fn lemma_protect_traversal_start<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    first: Option<B::Addr>,
)
    requires
        protect_traversal_first_contract(areas, first),
    ensures
        protect_traversal_ok(areas@, Seq::empty(), first),
{
    let empty = Seq::<B::Addr>::empty();
    assert forall|i: int| 0 <= i < empty.len()
        implies areas@.dom().contains(empty[i]) by {};
    assert forall|i: int, j: int| 0 <= i < j < empty.len()
        implies addr_to_usize(empty[i]) < addr_to_usize(empty[j]) by {};
    match first {
        Some(n) => {
            assert(areas@.dom().contains(n));
            assert forall|k: B::Addr| areas@.dom().contains(k)
                && addr_to_usize(k) < addr_to_usize(n)
                implies empty.contains(k) by {
                assert(false);
            };
            assert forall|i: int| 0 <= i < empty.len()
                implies addr_to_usize(empty[i]) < addr_to_usize(n) by {};
        },
        None => {
            assert forall|k: B::Addr| areas@.dom().contains(k)
                implies empty.contains(k) by {
                assert(false);
            };
        },
    }
}

proof fn lemma_protect_traversal_step<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    visited: Seq<B::Addr>,
    key: B::Addr,
    successor: Option<B::Addr>,
)
    requires
        protect_traversal_ok(areas@, visited, Some(key)),
        protect_traversal_successor_contract(areas, key, successor),
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        btree_map_inv(areas),
    ensures
        protect_traversal_ok(areas@, visited.push(key), successor),
        protect_remaining_measure::<B>(successor)
            < protect_remaining_measure::<B>(Some(key)),
{
    assert(areas@.dom().contains(key));
    assert forall|i: int| 0 <= i < visited.len()
        implies areas@.dom().contains(visited[i]) by {};
    assert forall|i: int, j: int|
        0 <= i < j < visited.push(key).len()
        implies addr_to_usize(visited.push(key)[i])
            < addr_to_usize(visited.push(key)[j])
    by {
        if j < visited.len() {
            assert(visited.push(key)[i] == visited[i]);
            assert(visited.push(key)[j] == visited[j]);
        } else {
            assert(visited.push(key)[j] == key);
            if i < visited.len() {
                assert(visited.push(key)[i] == visited[i]);
                assert(addr_to_usize(visited[i]) < addr_to_usize(key));
            }
        }
    };
    match successor {
        Some(found) => {
            assert(areas@.dom().contains(found));
            assert(addr_to_usize(key) < addr_to_usize(found));
            assert forall|k: B::Addr| areas@.dom().contains(k)
                && addr_to_usize(k) < addr_to_usize(found)
                implies visited.push(key).contains(k)
            by {
                if addr_to_usize(k) < addr_to_usize(key) {
                    assert(visited.contains(k));
                    vstd::seq_lib::lemma_seq_contains_after_push(visited, key, k);
                    assert(visited.push(key).contains(k));
                } else if addr_to_usize(k) == addr_to_usize(key) {
                    lemma_protect_same_addr_keys_equal::<B>(areas, key, k);
                    assert(k == key);
                    vstd::seq_lib::lemma_seq_contains_after_push(visited, key, key);
                    assert(visited.push(key).contains(key));
                } else {
                    assert(addr_to_usize(key) < addr_to_usize(k));
                    assert(addr_to_usize(found) <= addr_to_usize(k));
                    assert(false);
                }
            };
            assert forall|i: int| 0 <= i < visited.push(key).len()
                implies addr_to_usize(visited.push(key)[i])
                    < addr_to_usize(found)
            by {
                if i < visited.len() {
                    assert(visited.push(key)[i] == visited[i]);
                    assert(addr_to_usize(visited[i]) < addr_to_usize(key));
                    assert(addr_to_usize(key) < addr_to_usize(found));
                } else {
                    assert(visited.push(key)[i] == key);
                }
            };
            assert(protect_traversal_ok(areas@, visited.push(key), Some(found)));
        },
        None => {
            assert forall|k: B::Addr| areas@.dom().contains(k)
                implies visited.push(key).contains(k)
            by {
                if addr_to_usize(k) < addr_to_usize(key) {
                    assert(visited.contains(k));
                    vstd::seq_lib::lemma_seq_contains_after_push(visited, key, k);
                    assert(visited.push(key).contains(k));
                } else if addr_to_usize(k) == addr_to_usize(key) {
                    lemma_protect_same_addr_keys_equal::<B>(areas, key, k);
                    assert(k == key);
                    vstd::seq_lib::lemma_seq_contains_after_push(visited, key, key);
                    assert(visited.push(key).contains(key));
                } else {
                    assert(addr_to_usize(key) < addr_to_usize(k));
                    assert(addr_to_usize(k) <= addr_to_usize(key));
                    assert(false);
                }
            };
            assert(protect_traversal_ok(areas@, visited.push(key), None));
        },
    }
    assert(protect_remaining_measure::<B>(successor)
        < protect_remaining_measure::<B>(Some(key)));
}

proof fn lemma_cmp_equal_self<A: core::cmp::Ord>(x: A)
    requires
        vstd::laws_cmp::obeys_cmp::<A>(),
    ensures
        x.cmp_spec(&x) == core::cmp::Ordering::Equal,
{
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    reveal(vstd::laws_cmp::obeys_partial_cmp_spec_properties);
    assert(x.partial_cmp_spec(&x) == Some(x.cmp_spec(&x)));
    match x.cmp_spec(&x) {
        core::cmp::Ordering::Less => {
            assert(x.partial_cmp_spec(&x) == Some(core::cmp::Ordering::Less));
            assert(x.partial_cmp_spec(&x) == Some(core::cmp::Ordering::Greater));
            assert(false);
        },
        core::cmp::Ordering::Greater => {
            assert(x.partial_cmp_spec(&x) == Some(core::cmp::Ordering::Greater));
            assert(x.partial_cmp_spec(&x) == Some(core::cmp::Ordering::Less));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
    }
}

proof fn lemma_cmp_equal_symmetric<A: core::cmp::Ord>(a: A, b: A)
    requires
        vstd::laws_cmp::obeys_cmp::<A>(),
        a.cmp_spec(&b) == core::cmp::Ordering::Equal,
    ensures
        b.cmp_spec(&a) == core::cmp::Ordering::Equal,
{
    reveal(vstd::laws_cmp::obeys_cmp_partial_ord);
    reveal(vstd::laws_cmp::obeys_cmp_ord);
    reveal(vstd::laws_cmp::obeys_partial_cmp_spec_properties);
    reveal(vstd::laws_eq::obeys_eq_spec_properties);
    assert(a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b)));
    assert(a.partial_cmp_spec(&b) == Some(core::cmp::Ordering::Equal));
    assert(a.eq_spec(&b));
    assert(b.eq_spec(&a));
    assert(b.partial_cmp_spec(&a) == Some(core::cmp::Ordering::Equal));
    assert(b.partial_cmp_spec(&a) == Some(b.cmp_spec(&a)));
    assert(b.cmp_spec(&a) == core::cmp::Ordering::Equal);
}

proof fn lemma_addr_equal_numeric<A: core::convert::Into<usize> + core::cmp::Ord>(
    a: A,
    b: A,
)
    requires
        addr_ordering_consistent::<A>(),
        addr_to_usize(a) == addr_to_usize(b),
    ensures
        a.cmp_spec(&b) == core::cmp::Ordering::Equal,
{
    match a.cmp_spec(&b) {
        core::cmp::Ordering::Less => {
            assert(addr_to_usize(a) < addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Greater => {
            assert(addr_to_usize(a) > addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
    }
}

proof fn lemma_addr_cmp_ne_from_values<A: core::convert::Into<usize> + core::cmp::Ord>(
    a: A,
    b: A,
)
    requires
        addr_ordering_consistent::<A>(),
        addr_to_usize(a) != addr_to_usize(b),
    ensures
        !(a.cmp_spec(&b) == core::cmp::Ordering::Equal),
{
    match a.cmp_spec(&b) {
        core::cmp::Ordering::Less => {
            assert(addr_to_usize(a) < addr_to_usize(b));
        },
        core::cmp::Ordering::Greater => {
            assert(addr_to_usize(a) > addr_to_usize(b));
        },
        core::cmp::Ordering::Equal => {
            assert(addr_to_usize(a) == addr_to_usize(b));
            assert(false);
        },
    }
}

proof fn lemma_addr_ne_from_values<A: core::convert::Into<usize>>(a: A, b: A)
    requires
        addr_to_usize(a) != addr_to_usize(b),
    ensures
        a != b,
{
    if a == b {
        assert(addr_to_usize(a) == addr_to_usize(b));
        assert(false);
    }
}

// ---------------------------------------------------------------------------
// Protect transaction views.
// ---------------------------------------------------------------------------

/// Clipped left boundary of the intersection of `area` with `[start_v, end_v)`.
pub open spec fn protect_clip_start<B: MappingBackend>(
    area: &MemoryArea<B>,
    start_v: int,
) -> int {
    vstd::math::max(area_start_value(area), start_v)
}

/// Clipped right boundary of the intersection of `area` with `[start_v, end_v)`.
pub open spec fn protect_clip_end<B: MappingBackend>(
    area: &MemoryArea<B>,
    end_v: int,
) -> int {
    vstd::math::min(area_end_value(area), end_v)
}

/// Left fragment retained with the old flags.
pub open spec fn protect_piece_left<B: MappingBackend>(
    new_area: &MemoryArea<B>,
    old_area: &MemoryArea<B>,
    start_v: int,
    end_v: int,
) -> bool {
    let sv = area_start_value(old_area);
    let psv = protect_clip_start(old_area, start_v);
    &&& area_max_flags(new_area) == area_max_flags(old_area)
    &&& area_start_value(new_area) == sv
    &&& area_end_value(new_area) == psv
    &&& sv < psv
    &&& area_flags(new_area) == area_flags(old_area)
    &&& area_reported_flags(new_area) == area_reported_flags(old_area)
}

/// Middle fragment carrying the callback's new flags.
pub open spec fn protect_piece_middle<B: MappingBackend>(
    new_area: &MemoryArea<B>,
    old_area: &MemoryArea<B>,
    start_v: int,
    end_v: int,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
) -> bool {
    let psv = protect_clip_start(old_area, start_v);
    let pev = protect_clip_end(old_area, end_v);
    &&& area_max_flags(new_area) == area_max_flags(old_area)
    &&& area_start_value(new_area) == psv
    &&& area_end_value(new_area) == pev
    &&& psv < pev
    &&& area_flags(new_area) == new_flags
    &&& area_reported_flags(new_area) == new_reported_flags
}

/// Right fragment retained with the old flags.
pub open spec fn protect_piece_right<B: MappingBackend>(
    new_area: &MemoryArea<B>,
    old_area: &MemoryArea<B>,
    start_v: int,
    end_v: int,
) -> bool {
    let ev = area_end_value(old_area);
    let pev = protect_clip_end(old_area, end_v);
    &&& area_max_flags(new_area) == area_max_flags(old_area)
    &&& area_start_value(new_area) == pev
    &&& area_end_value(new_area) == ev
    &&& pev < ev
    &&& area_flags(new_area) == area_flags(old_area)
    &&& area_reported_flags(new_area) == area_reported_flags(old_area)
}

/// Whether `new_area` is one of the split/updated pieces produced from
/// `old_area` by protecting with `new_flags` / `new_reported_flags`.
pub open spec fn protect_piece_matches<B: MappingBackend>(
    new_area: &MemoryArea<B>,
    old_area: &MemoryArea<B>,
    start_v: int,
    end_v: int,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
) -> bool {
    protect_piece_left(new_area, old_area, start_v, end_v)
        || protect_piece_middle(
            new_area, old_area, start_v, end_v, new_flags, new_reported_flags,
        )
        || protect_piece_right(new_area, old_area, start_v, end_v)
}

/// Whether `areas` has some entry spanning `[ps, pe)` with the given metadata.
pub open spec fn protect_span_exists<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    ps: int,
    pe: int,
    flags: B::Flags,
    reported_flags: B::Flags,
    max_flags: B::Flags,
) -> bool {
    exists|k: B::Addr|
        #[trigger] areas.dom().contains(k)
        && area_start_value(&areas[k]) == ps
        && area_end_value(&areas[k]) == pe
        && area_flags(&areas[k]) == flags
        && area_reported_flags(&areas[k]) == reported_flags
        && area_max_flags(&areas[k]) == max_flags
}

/// Validity of the ghost table of callback-selected old areas.
pub open spec fn protect_updates_valid<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    start_v: int,
    end_v: int,
) -> bool {
    forall|k: B::Addr| #[trigger] updates.dom().contains(k) ==> {
        let a = old_areas[k];
        &&& old_areas.dom().contains(k)
        &&& area_overlaps_range(&a, start_v, end_v)
        &&& area_start_value(&a) <= protect_clip_start(&a, start_v)
        &&& protect_clip_start(&a, start_v) < protect_clip_end(&a, end_v)
        &&& protect_clip_end(&a, end_v) <= area_end_value(&a)
    }
}

/// Exact metadata-view relation between the preimage and the result of a
/// successful protect transaction.
pub open spec fn protect_result_areas<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
) -> bool {
    &&& protect_updates_valid(old_areas, updates, start_v, end_v)
    &&& forall|k: B::Addr| #[trigger] old_areas.dom().contains(k) ==> {
        if updates.dom().contains(k) {
            let a = old_areas[k];
            let sv = area_start_value(&a);
            let ev = area_end_value(&a);
            let psv = protect_clip_start(&a, start_v);
            let pev = protect_clip_end(&a, end_v);
            let nf = updates[k].0;
            let nr = updates[k].1;
            &&& (sv < psv ==> protect_span_exists(
                new_areas, sv, psv,
                area_flags(&a), area_reported_flags(&a), area_max_flags(&a),
            ))
            &&& protect_span_exists(
                new_areas, psv, pev, nf, nr, area_max_flags(&a),
            )
            &&& (pev < ev ==> protect_span_exists(
                new_areas, pev, ev,
                area_flags(&a), area_reported_flags(&a), area_max_flags(&a),
            ))
        } else {
            new_areas.dom().contains(k) && new_areas[k] == old_areas[k]
        }
    }
    &&& forall|k: B::Addr| #[trigger] new_areas.dom().contains(k) ==> {
        &&& addr_to_usize(k) == area_start_value(&new_areas[k])
        &&& (
            (old_areas.dom().contains(k)
                && !updates.dom().contains(k)
                && new_areas[k] == old_areas[k])
            || exists|ok: B::Addr| #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[k],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                )
        )
    }
}

/// Validity of one collected operation tuple.
pub open spec fn protect_op_valid<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    area_start: B::Addr,
    protect_start: B::Addr,
    protect_end: B::Addr,
    old_flags: B::Flags,
    start_v: int,
    end_v: int,
) -> bool {
    &&& old_areas.dom().contains(area_start)
    &&& old_flags == area_flags(&old_areas[area_start])
    &&& area_overlaps_range(&old_areas[area_start], start_v, end_v)
    &&& addr_to_usize(protect_start)
        == protect_clip_start(&old_areas[area_start], start_v)
    &&& addr_to_usize(protect_end)
        == protect_clip_end(&old_areas[area_start], end_v)
}

/// Successful protect result relation in terms of the two addresses derived
/// from `start` and `size`.
pub open spec fn protect_ok_relation<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start: B::Addr,
    size: usize,
) -> bool {
    exists|end_addr: B::Addr, updates: Map<B::Addr, (B::Flags, B::Flags)>| {
        &&& checked_add_matches(start, size, Some(end_addr))
        &&& protect_result_areas(
            old_areas,
            new_areas,
            addr_to_usize(start),
            addr_to_usize(end_addr),
            updates,
        )
    }
}

#[verifier::prophetic]
pub open spec fn protect_callback_updates<
    B: MappingBackend,
    F: Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)>,
>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    start_v: int,
    end_v: int,
    update_flags: F,
) -> bool {
    forall|k: B::Addr|
        #[trigger] old_areas.dom().contains(k)
            && area_overlaps_range(&old_areas[k], start_v, end_v)
        ==> if updates.dom().contains(k) {
            update_flags.ensures(
                (
                    area_flags(&old_areas[k]),
                    area_reported_flags(&old_areas[k]),
                ),
                Some((updates[k].0, updates[k].1)),
            )
        } else {
            update_flags.ensures(
                (
                    area_flags(&old_areas[k]),
                    area_reported_flags(&old_areas[k]),
                ),
                None::<(B::Flags, B::Flags)>,
            )
        }
}

#[verifier::prophetic]
pub open spec fn protect_callback_map_ok<
    B: MappingBackend,
    F: Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)>,
>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
    start_v: int,
    end_v: int,
    update_flags: F,
) -> bool {
    forall|k: B::Addr| #[trigger] callbacks.dom().contains(k) ==> {
        &&& old_areas.dom().contains(k)
        &&& area_overlaps_range(&old_areas[k], start_v, end_v)
        &&& update_flags.requires((
            area_flags(&old_areas[k]),
            area_reported_flags(&old_areas[k]),
        ))
        &&& update_flags.ensures(
            (
                area_flags(&old_areas[k]),
                area_reported_flags(&old_areas[k]),
            ),
            callbacks[k],
        )
    }
}

pub open spec fn protect_callbacks_subset_visited<B: MappingBackend>(
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
    visited: Seq<B::Addr>,
) -> bool {
    forall|k: B::Addr| #[trigger] callbacks.dom().contains(k)
        ==> visited.contains(k)
}

pub open spec fn protect_callbacks_cover_visited<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
    visited: Seq<B::Addr>,
    start_v: int,
    end_v: int,
) -> bool {
    forall|k: B::Addr|
        #[trigger] old_areas.dom().contains(k)
            && area_overlaps_range(&old_areas[k], start_v, end_v)
            && visited.contains(k)
        ==> callbacks.dom().contains(k)
}

pub open spec fn protect_callbacks_cover_all<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
    start_v: int,
    end_v: int,
) -> bool {
    forall|k: B::Addr|
        #[trigger] old_areas.dom().contains(k)
            && area_overlaps_range(&old_areas[k], start_v, end_v)
        ==> callbacks.dom().contains(k)
}

pub open spec fn protect_ops_callbacks_link<B: MappingBackend>(
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
) -> bool {
    forall|i: int| 0 <= i < operations.len() ==> {
        &&& callbacks.dom().contains(operations[i].0)
        &&& callbacks[operations[i].0]
            == Some((operations[i].4, operations[i].5))
    }
}

pub open spec fn protect_callbacks_some_in_ops<B: MappingBackend>(
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
) -> bool {
    forall|k: B::Addr| #[trigger] callbacks.dom().contains(k)
        && callbacks[k] is Some
        ==> exists|i: int|
            0 <= i < operations.len()
                && operations[i].0 == k
                && callbacks[k] == Some((operations[i].4, operations[i].5))
}

#[verifier::prophetic]
pub open spec fn protect_callback_relation<
    B: MappingBackend,
    F: Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)>,
>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start: B::Addr,
    size: usize,
    update_flags: F,
) -> bool {
    exists|end_addr: B::Addr, updates: Map<B::Addr, (B::Flags, B::Flags)>| {
        &&& checked_add_matches(start, size, Some(end_addr))
        &&& protect_result_areas(
            old_areas,
            new_areas,
            addr_to_usize(start),
            addr_to_usize(end_addr),
            updates,
        )
        &&& protect_callback_updates(
            old_areas,
            updates,
            addr_to_usize(start),
            addr_to_usize(end_addr),
            update_flags,
        )
    }
}

#[verifier::prophetic]
pub open spec fn protect_single_callback_updates<
    B: MappingBackend,
    F: Fn(B::Flags) -> Option<B::Flags>,
>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    start_v: int,
    end_v: int,
    update_flags: F,
) -> bool {
    forall|k: B::Addr|
        #[trigger] old_areas.dom().contains(k)
            && area_overlaps_range(&old_areas[k], start_v, end_v)
        ==> if updates.dom().contains(k) {
            &&& updates[k].0 == updates[k].1
            &&& update_flags.ensures(
                (area_flags(&old_areas[k]),),
                Some(updates[k].0),
            )
        } else {
            update_flags.ensures(
                (area_flags(&old_areas[k]),),
                None::<B::Flags>,
            )
        }
}

#[verifier::prophetic]
pub open spec fn protect_single_callback_relation<
    B: MappingBackend,
    F: Fn(B::Flags) -> Option<B::Flags>,
>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start: B::Addr,
    size: usize,
    update_flags: F,
) -> bool {
    exists|end_addr: B::Addr, updates: Map<B::Addr, (B::Flags, B::Flags)>| {
        &&& checked_add_matches(start, size, Some(end_addr))
        &&& protect_result_areas(
            old_areas,
            new_areas,
            addr_to_usize(start),
            addr_to_usize(end_addr),
            updates,
        )
        &&& protect_single_callback_updates(
            old_areas,
            updates,
            addr_to_usize(start),
            addr_to_usize(end_addr),
            update_flags,
        )
    }
}

/// Distinct map keys denote distinct numeric addresses.
pub open spec fn distinct_key_values<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
) -> bool {
    forall|k1: B::Addr, k2: B::Addr|
        #[trigger] areas.dom().contains(k1)
            && #[trigger] areas.dom().contains(k2)
            && k1 != k2
        ==> addr_to_usize(k1) != addr_to_usize(k2)
}

proof fn lemma_btree_inv_distinct_values<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
)
    requires
        addr_laws::<B::Addr>(),
        btree_map_inv(areas),
    ensures
        distinct_key_values(areas@),
{
    assert forall|k1: B::Addr, k2: B::Addr|
        areas@.dom().contains(k1) && areas@.dom().contains(k2) && k1 != k2
        implies addr_to_usize(k1) != addr_to_usize(k2)
    by {
        if addr_to_usize(k1) == addr_to_usize(k2) {
            lemma_addr_equal_numeric::<B::Addr>(k1, k2);
            assert(k1.cmp_spec(&k2) == core::cmp::Ordering::Equal);
            assert(false);
        }
    };
}

proof fn lemma_protect_piece_bounds<B: MappingBackend>(
    new_area: &MemoryArea<B>,
    old_area: &MemoryArea<B>,
    start_v: int,
    end_v: int,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
)
    requires
        protect_piece_matches(
            new_area, old_area, start_v, end_v, new_flags, new_reported_flags,
        ),
        area_start_value(old_area) <= protect_clip_start(old_area, start_v),
        protect_clip_start(old_area, start_v)
            < protect_clip_end(old_area, end_v),
        protect_clip_end(old_area, end_v) <= area_end_value(old_area),
    ensures
        area_start_value(old_area) <= area_start_value(new_area),
        area_start_value(new_area) < area_end_value(new_area),
        area_end_value(new_area) <= area_end_value(old_area),
        area_start_value(new_area) < area_end_value(old_area),
{
    let sv = area_start_value(old_area);
    let ev = area_end_value(old_area);
    let psv = protect_clip_start(old_area, start_v);
    let pev = protect_clip_end(old_area, end_v);
    let ns = area_start_value(new_area);
    let ne = area_end_value(new_area);
    if ns == sv && ne == psv {
        assert(sv <= ns);
        assert(ns < ne);
        assert(ne <= ev);
    } else if ns == psv && ne == pev {
        assert(sv <= psv);
        assert(psv < pev);
        assert(pev <= ev);
        assert(sv <= ns);
        assert(ns < ne);
        assert(ne <= ev);
    } else {
        assert(ns == pev && ne == ev);
        assert(sv <= psv);
        assert(psv < pev);
        assert(pev <= ev);
        assert(sv <= ns);
        assert(ns < ne);
        assert(ne <= ev);
    }
    assert(sv <= ns);
    assert(ns < ne);
    assert(ne <= ev);
    assert(ns < ev);
}

proof fn lemma_same_old_pieces_order<B: MappingBackend>(
    old_area: &MemoryArea<B>,
    left_new: &MemoryArea<B>,
    right_new: &MemoryArea<B>,
    start_v: int,
    end_v: int,
    flags1: B::Flags,
    reported1: B::Flags,
    flags2: B::Flags,
    reported2: B::Flags,
)
    requires
        protect_piece_matches(
            left_new, old_area, start_v, end_v, flags1, reported1,
        ),
        protect_piece_matches(
            right_new, old_area, start_v, end_v, flags2, reported2,
        ),
        protect_clip_start(old_area, start_v)
            < protect_clip_end(old_area, end_v),
        area_start_value(left_new) < area_start_value(right_new),
    ensures
        area_end_value(left_new) <= area_start_value(right_new),
{
    let sv = area_start_value(old_area);
    let ev = area_end_value(old_area);
    let psv = protect_clip_start(old_area, start_v);
    let pev = protect_clip_end(old_area, end_v);
    let ls = area_start_value(left_new);
    let le = area_end_value(left_new);
    let rs = area_start_value(right_new);
    let re = area_end_value(right_new);
    assert(sv <= psv);
    assert(psv < pev);
    assert(pev <= ev) by {
        // Clip bounds are monotonic; the caller supplies the overlap bound.
    };
    if protect_piece_left(left_new, old_area, start_v, end_v) {
        assert(ls == sv && le == psv && sv < psv);
        if protect_piece_middle(
            right_new, old_area, start_v, end_v, flags2, reported2,
        ) {
            assert(rs == psv && re == pev);
            assert(le == rs);
        } else if protect_piece_right(right_new, old_area, start_v, end_v) {
            assert(rs == pev && re == ev);
            assert(le <= rs);
        } else {
            assert(false);
        }
    } else if protect_piece_middle(
        left_new, old_area, start_v, end_v, flags1, reported1,
    ) {
        assert(ls == psv && le == pev);
        if protect_piece_right(right_new, old_area, start_v, end_v) {
            assert(rs == pev && re == ev);
            assert(le == rs);
        } else {
            assert(false);
        }
    } else {
        assert(protect_piece_right(left_new, old_area, start_v, end_v));
        assert(ls == pev && le == ev);
        assert(false);
    }
}

proof fn lemma_protect_result_nonempty<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
)
    requires
        addr_laws::<B::Addr>(),
        areas_well_formed(old_areas),
        protect_result_areas(old_areas, new_areas, start_v, end_v, updates),
    ensures
        forall|key: B::Addr| #[trigger] new_areas.dom().contains(key) ==> {
            &&& area_start_value(&new_areas[key]) == addr_to_usize(key)
            &&& area_nonempty(&new_areas[key])
        },
{
    assert(protect_updates_valid(old_areas, updates, start_v, end_v));
    assert forall|key: B::Addr| #[trigger] new_areas.dom().contains(key) implies {
        &&& area_start_value(&new_areas[key]) == addr_to_usize(key)
        &&& area_nonempty(&new_areas[key])
    } by {
        assert(new_areas.dom().contains(key));
        if old_areas.dom().contains(key) && !updates.dom().contains(key) {
            assert(new_areas[key] == old_areas[key]);
            assert(area_nonempty(&old_areas[key]));
            assert(area_nonempty(&new_areas[key]));
        } else {
            let ok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[key],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            assert(old_areas.dom().contains(ok));
            assert(area_start_value(&old_areas[ok])
                <= protect_clip_start(&old_areas[ok], start_v));
            assert(protect_clip_start(&old_areas[ok], start_v)
                < protect_clip_end(&old_areas[ok], end_v));
            assert(protect_clip_end(&old_areas[ok], end_v)
                <= area_end_value(&old_areas[ok]));
            lemma_protect_piece_bounds(
                &new_areas[key],
                &old_areas[ok],
                start_v,
                end_v,
                updates[ok].0,
                updates[ok].1,
            );
            assert(area_start_value(&new_areas[key])
                < area_end_value(&new_areas[key]));
            assert(area_nonempty(&new_areas[key]));
        }
    };
}

proof fn lemma_protect_result_ordered<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
)
    requires
        addr_laws::<B::Addr>(),
        areas_well_formed(old_areas),
        distinct_key_values(old_areas),
        distinct_key_values(new_areas),
        protect_result_areas(old_areas, new_areas, start_v, end_v, updates),
    ensures
        forall|left: B::Addr, right: B::Addr|
            #[trigger] new_areas.dom().contains(left)
            && #[trigger] new_areas.dom().contains(right)
            && addr_to_usize(left) < addr_to_usize(right)
            ==> area_end_value(&new_areas[left])
                <= area_start_value(&new_areas[right]),
{
    assert(protect_updates_valid(old_areas, updates, start_v, end_v));
    assert forall|left: B::Addr, right: B::Addr|
        #[trigger] new_areas.dom().contains(left)
        && #[trigger] new_areas.dom().contains(right)
        && addr_to_usize(left) < addr_to_usize(right)
        implies area_end_value(&new_areas[left])
            <= area_start_value(&new_areas[right])
    by {
        let lv = addr_to_usize(left);
        let rv = addr_to_usize(right);
        assert(lv == area_start_value(&new_areas[left]));
        assert(rv == area_start_value(&new_areas[right]));
        assert(new_areas.dom().contains(left));
        assert(new_areas.dom().contains(right));
        let left_old = old_areas.dom().contains(left)
            && !updates.dom().contains(left);
        let right_old = old_areas.dom().contains(right)
            && !updates.dom().contains(right);
        if left_old && right_old {
            assert(new_areas[left] == old_areas[left]);
            assert(new_areas[right] == old_areas[right]);
            assert(area_end_value(&old_areas[left])
                <= area_start_value(&old_areas[right]));
        } else if left_old {
            assert(new_areas[left] == old_areas[left]);
            let rok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[right],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            assert(old_areas.dom().contains(rok));
            assert(area_start_value(&old_areas[left]) == lv);
            assert(area_end_value(&old_areas[left])
                == area_end_value(&new_areas[left]));
            lemma_protect_piece_bounds(
                &new_areas[right],
                &old_areas[rok],
                start_v,
                end_v,
                updates[rok].0,
                updates[rok].1,
            );
            assert(area_start_value(&old_areas[rok])
                <= area_start_value(&new_areas[right]));
            assert(area_start_value(&new_areas[right])
                < area_end_value(&new_areas[right]));
            assert(area_end_value(&new_areas[right])
                <= area_end_value(&old_areas[rok]));
            assert(area_start_value(&old_areas[rok]) == addr_to_usize(rok));
            assert(addr_to_usize(left) != addr_to_usize(rok)) by {
                if addr_to_usize(left) == addr_to_usize(rok) {
                    assert(false);
                }
            };
            if addr_to_usize(left) < addr_to_usize(rok) {
                assert(area_end_value(&old_areas[left])
                    <= area_start_value(&old_areas[rok]));
                assert(area_end_value(&new_areas[left])
                    <= area_start_value(&old_areas[rok]));
                assert(area_end_value(&new_areas[left])
                    <= area_start_value(&new_areas[right]));
            } else {
                assert(addr_to_usize(rok) < addr_to_usize(left));
                assert(area_end_value(&old_areas[rok])
                    <= area_start_value(&old_areas[left]));
                assert(area_start_value(&new_areas[right])
                    < area_end_value(&new_areas[right]));
                assert(area_start_value(&new_areas[right])
                    < area_end_value(&old_areas[rok]));
                assert(rv < lv);
                assert(false);
            }
        } else if right_old {
            assert(new_areas[right] == old_areas[right]);
            let lok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[left],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            assert(old_areas.dom().contains(lok));
            assert(area_start_value(&old_areas[right]) == rv);
            assert(area_start_value(&old_areas[right])
                == area_start_value(&new_areas[right]));
            lemma_protect_piece_bounds(
                &new_areas[left],
                &old_areas[lok],
                start_v,
                end_v,
                updates[lok].0,
                updates[lok].1,
            );
            assert(area_start_value(&old_areas[lok])
                <= area_start_value(&new_areas[left]));
            assert(area_start_value(&new_areas[left])
                < area_end_value(&new_areas[left]));
            assert(area_end_value(&new_areas[left])
                <= area_end_value(&old_areas[lok]));
            assert(area_start_value(&old_areas[lok]) == addr_to_usize(lok));
            assert(addr_to_usize(lok) != addr_to_usize(right)) by {
                if addr_to_usize(lok) == addr_to_usize(right) {
                    assert(false);
                }
            };
            if addr_to_usize(lok) < addr_to_usize(right) {
                assert(area_end_value(&old_areas[lok])
                    <= area_start_value(&old_areas[right]));
                assert(area_end_value(&new_areas[left])
                    <= area_start_value(&new_areas[right]));
            } else {
                assert(addr_to_usize(right) < addr_to_usize(lok));
                assert(area_end_value(&old_areas[right])
                    <= area_start_value(&old_areas[lok]));
                assert(area_end_value(&new_areas[right])
                    == addr_to_usize(right));
                assert(area_end_value(&new_areas[right])
                    <= area_start_value(&old_areas[lok]));
                assert(area_start_value(&old_areas[lok])
                    <= area_start_value(&new_areas[left]));
                assert(rv < lv);
                assert(false);
            }
        } else {
            let lok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[left],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            let rok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &new_areas[right],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            assert(old_areas.dom().contains(lok));
            assert(old_areas.dom().contains(rok));
            if lok == rok {
                assert(protect_clip_start(&old_areas[lok], start_v)
                    < protect_clip_end(&old_areas[lok], end_v));
                lemma_same_old_pieces_order(
                    &old_areas[lok],
                    &new_areas[left],
                    &new_areas[right],
                    start_v,
                    end_v,
                    updates[lok].0,
                    updates[lok].1,
                    updates[lok].0,
                    updates[lok].1,
                );
            } else {
                lemma_protect_piece_bounds(
                    &new_areas[left],
                    &old_areas[lok],
                    start_v,
                    end_v,
                    updates[lok].0,
                    updates[lok].1,
                );
                lemma_protect_piece_bounds(
                    &new_areas[right],
                    &old_areas[rok],
                    start_v,
                    end_v,
                    updates[rok].0,
                    updates[rok].1,
                );
                assert(area_start_value(&old_areas[lok]) == addr_to_usize(lok));
                assert(area_start_value(&old_areas[rok]) == addr_to_usize(rok));
                assert(addr_to_usize(lok) != addr_to_usize(rok)) by {
                    if addr_to_usize(lok) == addr_to_usize(rok) {
                        assert(false);
                    }
                };
                if addr_to_usize(lok) < addr_to_usize(rok) {
                    assert(area_end_value(&old_areas[lok])
                        <= area_start_value(&old_areas[rok]));
                    assert(area_end_value(&new_areas[left])
                        <= area_end_value(&old_areas[lok]));
                    assert(area_start_value(&old_areas[rok])
                        <= area_start_value(&new_areas[right]));
                    assert(area_end_value(&new_areas[left])
                        <= area_start_value(&new_areas[right]));
                } else {
                    assert(addr_to_usize(rok) < addr_to_usize(lok));
                    assert(area_end_value(&old_areas[rok])
                        <= area_start_value(&old_areas[lok]));
                    assert(area_start_value(&new_areas[left])
                        < area_end_value(&new_areas[left]));
                    assert(area_start_value(&new_areas[left])
                        < area_end_value(&old_areas[lok]));
                    assert(area_end_value(&new_areas[right])
                        <= area_end_value(&old_areas[rok]));
                    assert(area_end_value(&new_areas[right])
                        <= area_start_value(&old_areas[lok]));
                    assert(area_end_value(&new_areas[right]) <= lv);
                    assert(rv < lv);
                    assert(false);
                }
            }
        }
    };
}

proof fn lemma_protect_result_well_formed<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
)
    requires
        addr_laws::<B::Addr>(),
        areas_well_formed(old_areas),
        distinct_key_values(old_areas),
        distinct_key_values(new_areas),
        protect_result_areas(old_areas, new_areas, start_v, end_v, updates),
    ensures
        areas_well_formed(new_areas),
{
    lemma_protect_result_nonempty(
        old_areas, new_areas, start_v, end_v, updates,
    );
    lemma_protect_result_ordered(
        old_areas, new_areas, start_v, end_v, updates,
    );
}

/// Map expression matching the order of metadata tree mutations for one
/// protected old area: remove the original key, insert optional left and right
/// split fragments, then insert the reflagged middle fragment.
pub open spec fn protect_apply_map<B: MappingBackend>(
    cur: Map<B::Addr, MemoryArea<B>>,
    k: B::Addr,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
) -> Map<B::Addr, MemoryArea<B>> {
    let m0 = cur.remove(k);
    let m1 = if has_left {
        m0.insert(left_key, left_area)
    } else {
        m0
    };
    let m2 = if has_right {
        m1.insert(right_key, right_area)
    } else {
        m1
    };
    m2.insert(mid_key, mid_area)
}

/// Combined preconditions for applying one protected-area update to the
/// metadata view.
pub open spec fn protect_apply_pre<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
) -> bool {
    &&& addr_laws::<B::Addr>()
    &&& vstd::laws_cmp::obeys_cmp::<B::Addr>()
    &&& areas_well_formed(old_areas)
    &&& distinct_key_values(old_areas)
    &&& protect_result_areas(old_areas, cur_map, start_v, end_v, updates)
    &&& old_areas.dom().contains(k)
    &&& !updates.dom().contains(k)
    &&& area_overlaps_range(&old_areas[k], start_v, end_v)
    &&& area_start_value(&old_areas[k])
        <= protect_clip_start(&old_areas[k], start_v)
    &&& protect_clip_start(&old_areas[k], start_v)
        < protect_clip_end(&old_areas[k], end_v)
    &&& protect_clip_end(&old_areas[k], end_v)
        <= area_end_value(&old_areas[k])
    &&& cur_map.dom().contains(k)
    &&& cur_map[k] == old_areas[k]
    &&& forall|other: B::Addr|
        #[trigger] cur_map.dom().contains(other) && other != k
        ==> addr_to_usize(other) < area_start_value(&old_areas[k])
            || area_end_value(&old_areas[k]) <= addr_to_usize(other)
    &&& (has_left <==> area_start_value(&old_areas[k])
        < protect_clip_start(&old_areas[k], start_v))
    &&& (has_right <==> protect_clip_end(&old_areas[k], end_v)
        < area_end_value(&old_areas[k]))
    &&& (has_left ==> {
        &&& left_key == k
        &&& area_start_value(&left_area)
            == area_start_value(&old_areas[k])
        &&& area_end_value(&left_area)
            == protect_clip_start(&old_areas[k], start_v)
        &&& area_flags(&left_area) == area_flags(&old_areas[k])
        &&& area_reported_flags(&left_area)
            == area_reported_flags(&old_areas[k])
        &&& area_max_flags(&left_area) == area_max_flags(&old_areas[k])
        &&& addr_to_usize(left_key) == area_start_value(&left_area)
    })
    &&& {
        &&& area_start_value(&mid_area)
            == protect_clip_start(&old_areas[k], start_v)
        &&& area_end_value(&mid_area)
            == protect_clip_end(&old_areas[k], end_v)
        &&& area_flags(&mid_area) == new_flags
        &&& area_reported_flags(&mid_area) == new_reported_flags
        &&& area_max_flags(&mid_area) == area_max_flags(&old_areas[k])
        &&& addr_to_usize(mid_key) == area_start_value(&mid_area)
    }
    &&& (has_right ==> {
        &&& area_start_value(&right_area)
            == protect_clip_end(&old_areas[k], end_v)
        &&& area_end_value(&right_area)
            == area_end_value(&old_areas[k])
        &&& area_flags(&right_area) == area_flags(&old_areas[k])
        &&& area_reported_flags(&right_area)
            == area_reported_flags(&old_areas[k])
        &&& area_max_flags(&right_area) == area_max_flags(&old_areas[k])
        &&& addr_to_usize(right_key) == area_start_value(&right_area)
    })
    &&& next_map == protect_apply_map(
        cur_map,
        k,
        has_left,
        left_key,
        left_area,
        has_right,
        right_key,
        right_area,
        mid_key,
        mid_area,
    )
}

#[verifier::spinoff_prover]
proof fn lemma_protect_apply_preserved_key<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
    other: B::Addr,
)
    requires
        protect_apply_pre(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area,
        ),
        cur_map.dom().contains(other),
        other != k,
    ensures
        next_map.dom().contains(other),
        next_map[other] == cur_map[other],
{
    let a = old_areas[k];
    let sv = area_start_value(&a);
    let ev = area_end_value(&a);
    let psv = protect_clip_start(&a, start_v);
    let pev = protect_clip_end(&a, end_v);
    let m0 = cur_map.remove(k);
    let m1 = if has_left { m0.insert(left_key, left_area) } else { m0 };
    let m2 = if has_right { m1.insert(right_key, right_area) } else { m1 };
    let nm = m2.insert(mid_key, mid_area);
    assert(next_map == nm);
    assert(addr_to_usize(other) < sv || ev <= addr_to_usize(other));
    assert(addr_to_usize(other) != sv);
    assert(addr_to_usize(other) != psv) by {
        if addr_to_usize(other) == psv {
            assert(addr_to_usize(other) < sv || ev <= psv);
            assert(false);
        }
    };
    if has_left {
        assert(other != left_key) by {
            lemma_addr_ne_from_values(other, left_key);
        }
    }
    if has_right {
        assert(addr_to_usize(other) != pev) by {
            if addr_to_usize(other) == pev {
                assert(addr_to_usize(other) < sv || ev <= pev);
                assert(false);
            }
        };
        assert(other != right_key) by {
            lemma_addr_ne_from_values(other, right_key);
        }
    }
    assert(other != mid_key) by {
        lemma_addr_ne_from_values(other, mid_key);
    }
    assert(other != k);
    assert(next_map.dom().contains(other));
    assert(next_map[other] == cur_map[other]);
}

#[verifier::spinoff_prover]
proof fn lemma_protect_apply_origin_key<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
    q: B::Addr,
)
    requires
        protect_apply_pre(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area,
        ),
        next_map.dom().contains(q),
    ensures
        (cur_map.dom().contains(q) && q != k)
            || (has_left && q == k)
            || q == mid_key
            || (has_right && q == right_key),
{
    let m0 = cur_map.remove(k);
    let m1 = if has_left { m0.insert(left_key, left_area) } else { m0 };
    let m2 = if has_right { m1.insert(right_key, right_area) } else { m1 };
    let nm = m2.insert(mid_key, mid_area);
    assert(next_map == nm);
    if q == mid_key {
    } else if has_right && q == right_key {
    } else if has_left && q == k {
    } else {
        assert(q != mid_key);
        if has_right {
            assert(q != right_key);
        }
        if has_left {
            assert(q != left_key);
        }
        assert(cur_map.dom().contains(q) && q != k) by {
            if q == k {
                assert(!m2.dom().contains(q));
                assert(false);
            }
            assert(m1.dom().contains(q));
            if has_left {
                assert(q != left_key);
            }
            assert(m0.dom().contains(q));
        };
    }
}

#[verifier::spinoff_prover]
proof fn lemma_protect_apply_old_keys<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
)
    requires
        protect_apply_pre(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area,
        ),
    ensures
        forall|q: B::Addr| #[trigger] old_areas.dom().contains(q) ==> {
            let next_updates = updates.insert(k, (new_flags, new_reported_flags));
            if next_updates.dom().contains(q) {
                let oa = old_areas[q];
                let osv = area_start_value(&oa);
                let oev = area_end_value(&oa);
                let opsv = protect_clip_start(&oa, start_v);
                let opev = protect_clip_end(&oa, end_v);
                let nf = next_updates[q].0;
                let nr = next_updates[q].1;
                &&& (osv < opsv ==> protect_span_exists(
                    next_map, osv, opsv,
                    area_flags(&oa), area_reported_flags(&oa),
                    area_max_flags(&oa),
                ))
                &&& protect_span_exists(
                    next_map, opsv, opev, nf, nr, area_max_flags(&oa),
                )
                &&& (opev < oev ==> protect_span_exists(
                    next_map, opev, oev,
                    area_flags(&oa), area_reported_flags(&oa),
                    area_max_flags(&oa),
                ))
            } else {
                next_map.dom().contains(q) && next_map[q] == old_areas[q]
            }
        },
{
    let a = old_areas[k];
    let sv = area_start_value(&a);
    let ev = area_end_value(&a);
    let psv = protect_clip_start(&a, start_v);
    let pev = protect_clip_end(&a, end_v);
    let next_updates = updates.insert(k, (new_flags, new_reported_flags));
    let m0 = cur_map.remove(k);
    let m1 = if has_left { m0.insert(left_key, left_area) } else { m0 };
    let m2 = if has_right { m1.insert(right_key, right_area) } else { m1 };
    let nm = m2.insert(mid_key, mid_area);
    assert(next_map == nm);
    assert(addr_to_usize(k) == sv);
    assert(sv <= psv);
    assert(psv < pev);
    assert(pev <= ev);
    assert(addr_to_usize(mid_key) == psv);
    assert(has_right ==> addr_to_usize(right_key) == pev);
    assert(has_left ==> addr_to_usize(left_key) == sv);
    if has_left {
        assert(next_map.dom().contains(k));
        assert(next_map[k] == left_area);
        assert(protect_piece_left(&left_area, &a, start_v, end_v));
    }
    assert(next_map.dom().contains(mid_key));
    assert(next_map[mid_key] == mid_area);
    assert(protect_piece_middle(
        &mid_area, &a, start_v, end_v, new_flags, new_reported_flags,
    ));
    if has_right {
        assert(next_map.dom().contains(right_key));
        assert(next_map[right_key] == right_area);
        assert(protect_piece_right(&right_area, &a, start_v, end_v));
    }
    assert(protect_updates_valid(old_areas, next_updates, start_v, end_v));
    assert(protect_result_areas(old_areas, cur_map, start_v, end_v, updates));
    assert forall|q: B::Addr| #[trigger] old_areas.dom().contains(q) implies {
        let next_updates = updates.insert(k, (new_flags, new_reported_flags));
        if next_updates.dom().contains(q) {
            let oa = old_areas[q];
            let osv = area_start_value(&oa);
            let oev = area_end_value(&oa);
            let opsv = protect_clip_start(&oa, start_v);
            let opev = protect_clip_end(&oa, end_v);
            let nf = next_updates[q].0;
            let nr = next_updates[q].1;
            &&& (osv < opsv ==> protect_span_exists(
                next_map, osv, opsv,
                area_flags(&oa), area_reported_flags(&oa),
                area_max_flags(&oa),
            ))
            &&& protect_span_exists(
                next_map, opsv, opev, nf, nr, area_max_flags(&oa),
            )
            &&& (opev < oev ==> protect_span_exists(
                next_map, opev, oev,
                area_flags(&oa), area_reported_flags(&oa),
                area_max_flags(&oa),
            ))
        } else {
            next_map.dom().contains(q) && next_map[q] == old_areas[q]
        }
    } by {
        if q == k {
            assert(next_updates.dom().contains(q));
            if sv < psv {
                assert(has_left);
                assert(next_map.dom().contains(k));
                assert(next_map[k] == left_area);
                assert(left_key == k);
                assert(protect_span_exists(
                    next_map, sv, psv,
                    area_flags(&a), area_reported_flags(&a),
                    area_max_flags(&a),
                ));
            }
            assert(protect_span_exists(
                next_map, psv, pev, new_flags, new_reported_flags,
                area_max_flags(&a),
            ));
            if pev < ev {
                assert(has_right);
                assert(protect_span_exists(
                    next_map, pev, ev,
                    area_flags(&a), area_reported_flags(&a),
                    area_max_flags(&a),
                ));
            }
        } else if updates.dom().contains(q) {
            let oa = old_areas[q];
            let osv = area_start_value(&oa);
            let oev = area_end_value(&oa);
            let opsv = protect_clip_start(&oa, start_v);
            let opev = protect_clip_end(&oa, end_v);
            assert(updates.dom().contains(q));
            assert(next_updates[q] == updates[q]);
            if osv < opsv {
                let q0 = choose|w: B::Addr|
                    #[trigger] cur_map.dom().contains(w)
                    && area_start_value(&cur_map[w]) == osv
                    && area_end_value(&cur_map[w]) == opsv
                    && area_flags(&cur_map[w]) == area_flags(&oa)
                    && area_reported_flags(&cur_map[w])
                        == area_reported_flags(&oa)
                    && area_max_flags(&cur_map[w]) == area_max_flags(&oa);
                assert(q0 != k) by {
                    if q0 == k {
                        assert(osv == sv);
                        assert(opsv == psv);
                        assert(cur_map[k] == a);
                        assert(false);
                    }
                };
                lemma_protect_apply_preserved_key(
                    old_areas, cur_map, next_map, start_v, end_v, updates,
                    k, new_flags, new_reported_flags, has_left, left_key,
                    left_area, has_right, right_key, right_area, mid_key,
                    mid_area, q0,
                );
                assert(protect_span_exists(
                    next_map, osv, opsv,
                    area_flags(&oa), area_reported_flags(&oa),
                    area_max_flags(&oa),
                ));
            }
            {
                let q0 = choose|w: B::Addr|
                    #[trigger] cur_map.dom().contains(w)
                    && area_start_value(&cur_map[w]) == opsv
                    && area_end_value(&cur_map[w]) == opev
                    && area_flags(&cur_map[w]) == updates[q].0
                    && area_reported_flags(&cur_map[w]) == updates[q].1
                    && area_max_flags(&cur_map[w]) == area_max_flags(&oa);
                assert(q0 != k) by {
                    if q0 == k {
                        assert(opsv == sv);
                        assert(opev == ev);
                        assert(cur_map[k] == a);
                        assert(false);
                    }
                };
                lemma_protect_apply_preserved_key(
                    old_areas, cur_map, next_map, start_v, end_v, updates,
                    k, new_flags, new_reported_flags, has_left, left_key,
                    left_area, has_right, right_key, right_area, mid_key,
                    mid_area, q0,
                );
                assert(protect_span_exists(
                    next_map, opsv, opev, updates[q].0, updates[q].1,
                    area_max_flags(&oa),
                ));
            }
            if opev < oev {
                let q0 = choose|w: B::Addr|
                    #[trigger] cur_map.dom().contains(w)
                    && area_start_value(&cur_map[w]) == opev
                    && area_end_value(&cur_map[w]) == oev
                    && area_flags(&cur_map[w]) == area_flags(&oa)
                    && area_reported_flags(&cur_map[w])
                        == area_reported_flags(&oa)
                    && area_max_flags(&cur_map[w]) == area_max_flags(&oa);
                assert(q0 != k) by {
                    if q0 == k {
                        assert(opev == sv);
                        assert(oev == ev);
                        assert(cur_map[k] == a);
                        assert(false);
                    }
                };
                lemma_protect_apply_preserved_key(
                    old_areas, cur_map, next_map, start_v, end_v, updates,
                    k, new_flags, new_reported_flags, has_left, left_key,
                    left_area, has_right, right_key, right_area, mid_key,
                    mid_area, q0,
                );
                assert(protect_span_exists(
                    next_map, opev, oev,
                    area_flags(&oa), area_reported_flags(&oa),
                    area_max_flags(&oa),
                ));
            }
        } else {
            assert(cur_map.dom().contains(q));
            assert(cur_map[q] == old_areas[q]);
            assert(q != k);
            lemma_protect_apply_preserved_key(
                old_areas, cur_map, next_map, start_v, end_v, updates,
                k, new_flags, new_reported_flags, has_left, left_key,
                left_area, has_right, right_key, right_area, mid_key,
                mid_area, q,
            );
            assert(next_map[q] == old_areas[q]);
        }
    };
}

#[verifier::spinoff_prover]
proof fn lemma_protect_apply_new_keys<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
)
    requires
        protect_apply_pre(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area,
        ),
    ensures
        forall|q: B::Addr| #[trigger] next_map.dom().contains(q) ==> {
            let next_updates = updates.insert(k, (new_flags, new_reported_flags));
            &&& addr_to_usize(q) == area_start_value(&next_map[q])
            &&& (
                (old_areas.dom().contains(q)
                    && !next_updates.dom().contains(q)
                    && next_map[q] == old_areas[q])
                || exists|ok: B::Addr| #[trigger] next_updates.dom().contains(ok)
                    && old_areas.dom().contains(ok)
                    && protect_piece_matches(
                        &next_map[q],
                        &old_areas[ok],
                        start_v,
                        end_v,
                        next_updates[ok].0,
                        next_updates[ok].1,
                    )
            )
        },
{
    let a = old_areas[k];
    let sv = area_start_value(&a);
    let ev = area_end_value(&a);
    let psv = protect_clip_start(&a, start_v);
    let pev = protect_clip_end(&a, end_v);
    let next_updates = updates.insert(k, (new_flags, new_reported_flags));
    let m0 = cur_map.remove(k);
    let m1 = if has_left { m0.insert(left_key, left_area) } else { m0 };
    let m2 = if has_right { m1.insert(right_key, right_area) } else { m1 };
    let nm = m2.insert(mid_key, mid_area);
    assert(next_map == nm);
    assert(addr_to_usize(mid_key) == psv);
    assert(has_right ==> addr_to_usize(right_key) == pev);
    assert(has_left ==> addr_to_usize(left_key) == sv);
    if has_left {
        assert(next_map.dom().contains(k));
        assert(next_map[k] == left_area);
        assert(protect_piece_left(&left_area, &a, start_v, end_v));
    }
    assert(next_map.dom().contains(mid_key));
    assert(next_map[mid_key] == mid_area);
    assert(protect_piece_middle(
        &mid_area, &a, start_v, end_v, new_flags, new_reported_flags,
    ));
    if has_right {
        assert(next_map.dom().contains(right_key));
        assert(next_map[right_key] == right_area);
        assert(protect_piece_right(&right_area, &a, start_v, end_v));
    }
    assert(protect_result_areas(old_areas, cur_map, start_v, end_v, updates));
    assert forall|q: B::Addr| #[trigger] next_map.dom().contains(q) implies {
        let next_updates = updates.insert(k, (new_flags, new_reported_flags));
        &&& addr_to_usize(q) == area_start_value(&next_map[q])
        &&& (
            (old_areas.dom().contains(q)
                && !next_updates.dom().contains(q)
                && next_map[q] == old_areas[q])
            || exists|ok: B::Addr| #[trigger] next_updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &next_map[q],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    next_updates[ok].0,
                    next_updates[ok].1,
                )
        )
    } by {
        lemma_protect_apply_origin_key(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area, q,
        );
        if q == mid_key {
            assert(next_map[q] == mid_area);
            assert(addr_to_usize(q) == area_start_value(&next_map[q]));
            assert(next_updates.dom().contains(k));
            assert(protect_piece_matches(
                &next_map[q], &old_areas[k], start_v, end_v,
                new_flags, new_reported_flags,
            ));
        } else if has_right && q == right_key {
            assert(next_map[q] == right_area);
            assert(addr_to_usize(q) == area_start_value(&next_map[q]));
            assert(next_updates.dom().contains(k));
            assert(protect_piece_matches(
                &next_map[q], &old_areas[k], start_v, end_v,
                new_flags, new_reported_flags,
            ));
        } else if has_left && q == k {
            assert(next_map[q] == left_area);
            assert(addr_to_usize(q) == area_start_value(&next_map[q]));
            assert(next_updates.dom().contains(k));
            assert(protect_piece_matches(
                &next_map[q], &old_areas[k], start_v, end_v,
                new_flags, new_reported_flags,
            ));
        } else {
            assert(cur_map.dom().contains(q) && q != k);
            assert(next_map[q] == cur_map[q]);
            assert(addr_to_usize(q) == area_start_value(&cur_map[q]));
            if old_areas.dom().contains(q) && !updates.dom().contains(q) {
                assert(next_map[q] == old_areas[q]);
                assert(!next_updates.dom().contains(q));
            } else {
                let ok = choose|ok: B::Addr|
                    #[trigger] updates.dom().contains(ok)
                    && old_areas.dom().contains(ok)
                    && protect_piece_matches(
                        &cur_map[q],
                        &old_areas[ok],
                        start_v,
                        end_v,
                        updates[ok].0,
                        updates[ok].1,
                    );
                assert(ok != k);
                assert(next_updates.dom().contains(ok));
                assert(next_updates[ok] == updates[ok]);
                assert(next_map[q] == cur_map[q]);
                assert(protect_piece_matches(
                    &next_map[q],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    next_updates[ok].0,
                    next_updates[ok].1,
                ));
            }
        }
    };
}

#[verifier::spinoff_prover]
proof fn lemma_protect_apply_update<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
)
    requires
        protect_apply_pre(
            old_areas, cur_map, next_map, start_v, end_v, updates, k,
            new_flags, new_reported_flags, has_left, left_key, left_area,
            has_right, right_key, right_area, mid_key, mid_area,
        ),
    ensures
        protect_result_areas(
            old_areas,
            next_map,
            start_v,
            end_v,
            updates.insert(k, (new_flags, new_reported_flags)),
        ),
{
    let next_updates = updates.insert(k, (new_flags, new_reported_flags));
    assert(protect_updates_valid(old_areas, next_updates, start_v, end_v)) by {
        assert forall|u: B::Addr| #[trigger] next_updates.dom().contains(u)
            implies {
                let oa = old_areas[u];
                &&& old_areas.dom().contains(u)
                &&& area_overlaps_range(&oa, start_v, end_v)
                &&& area_start_value(&oa)
                    <= protect_clip_start(&oa, start_v)
                &&& protect_clip_start(&oa, start_v)
                    < protect_clip_end(&oa, end_v)
                &&& protect_clip_end(&oa, end_v)
                    <= area_end_value(&oa)
            }
        by {
            if u == k {
                assert(next_updates.dom().contains(k));
            } else {
                assert(updates.dom().contains(u));
                assert(protect_updates_valid(
                    old_areas, updates, start_v, end_v,
                ));
            }
        };
    };
    lemma_protect_apply_old_keys(
        old_areas, cur_map, next_map, start_v, end_v, updates, k,
        new_flags, new_reported_flags, has_left, left_key, left_area,
        has_right, right_key, right_area, mid_key, mid_area,
    );
    lemma_protect_apply_new_keys(
        old_areas, cur_map, next_map, start_v, end_v, updates, k,
        new_flags, new_reported_flags, has_left, left_key, left_area,
        has_right, right_key, right_area, mid_key, mid_area,
    );
}

proof fn lemma_protect_result_coverage<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    new_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
)
    requires
        protect_result_areas(old_areas, new_areas, start_v, end_v, updates),
    ensures
        forall|x: int| areas_cover(new_areas, x) <==> areas_cover(old_areas, x),
{
    assert forall|x: int| areas_cover(new_areas, x) <==> areas_cover(old_areas, x) by {
        if areas_cover(old_areas, x) {
            let k = choose|k: B::Addr|
                old_areas.dom().contains(k) && area_covers_value(&old_areas[k], x);
            let a = old_areas[k];
            if updates.dom().contains(k) {
                let sv = area_start_value(&a);
                let ev = area_end_value(&a);
                let psv = protect_clip_start(&a, start_v);
                let pev = protect_clip_end(&a, end_v);
                assert(sv <= psv);
                assert(psv < pev);
                assert(pev <= ev);
                if x < psv {
                    assert(sv < psv);
                    let nk = choose|nk: B::Addr|
                        #[trigger] new_areas.dom().contains(nk)
                        && area_start_value(&new_areas[nk]) == sv
                        && area_end_value(&new_areas[nk]) == psv
                        && area_flags(&new_areas[nk]) == area_flags(&a)
                        && area_reported_flags(&new_areas[nk])
                            == area_reported_flags(&a)
                        && area_max_flags(&new_areas[nk]) == area_max_flags(&a);
                    assert(new_areas.dom().contains(nk));
                    assert(area_covers_value(&new_areas[nk], x));
                    assert(areas_cover(new_areas, x));
                } else if x < pev {
                    let nk = choose|nk: B::Addr|
                        #[trigger] new_areas.dom().contains(nk)
                        && area_start_value(&new_areas[nk]) == psv
                        && area_end_value(&new_areas[nk]) == pev
                        && area_flags(&new_areas[nk]) == updates[k].0
                        && area_reported_flags(&new_areas[nk]) == updates[k].1
                        && area_max_flags(&new_areas[nk]) == area_max_flags(&a);
                    assert(new_areas.dom().contains(nk));
                    assert(area_covers_value(&new_areas[nk], x));
                    assert(areas_cover(new_areas, x));
                } else {
                    assert(pev < ev);
                    let nk = choose|nk: B::Addr|
                        #[trigger] new_areas.dom().contains(nk)
                        && area_start_value(&new_areas[nk]) == pev
                        && area_end_value(&new_areas[nk]) == ev
                        && area_flags(&new_areas[nk]) == area_flags(&a)
                        && area_reported_flags(&new_areas[nk])
                            == area_reported_flags(&a)
                        && area_max_flags(&new_areas[nk]) == area_max_flags(&a);
                    assert(new_areas.dom().contains(nk));
                    assert(area_covers_value(&new_areas[nk], x));
                    assert(areas_cover(new_areas, x));
                }
            } else {
                assert(new_areas.dom().contains(k));
                assert(new_areas[k] == old_areas[k]);
                assert(area_covers_value(&new_areas[k], x));
                assert(areas_cover(new_areas, x));
            }
        }
        if areas_cover(new_areas, x) {
            let nk = choose|k: B::Addr|
                new_areas.dom().contains(k) && area_covers_value(&new_areas[k], x);
            assert(new_areas.dom().contains(nk));
            if old_areas.dom().contains(nk) && !updates.dom().contains(nk) {
                assert(new_areas[nk] == old_areas[nk]);
                assert(area_covers_value(&old_areas[nk], x));
                assert(areas_cover(old_areas, x));
            } else {
                let ok = choose|ok: B::Addr|
                    #[trigger] updates.dom().contains(ok)
                    && old_areas.dom().contains(ok)
                    && protect_piece_matches(
                        &new_areas[nk],
                        &old_areas[ok],
                        start_v,
                        end_v,
                        updates[ok].0,
                        updates[ok].1,
                    );
                let a = old_areas[ok];
                assert(protect_updates_valid(old_areas, updates, start_v, end_v));
                assert(old_areas.dom().contains(ok));
                assert(area_start_value(&a)
                    <= protect_clip_start(&a, start_v));
                assert(protect_clip_start(&a, start_v)
                    < protect_clip_end(&a, end_v));
                assert(protect_clip_end(&a, end_v)
                    <= area_end_value(&a));
                lemma_protect_piece_bounds(
                    &new_areas[nk],
                    &a,
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
                assert(area_start_value(&a) <= area_start_value(&new_areas[nk]));
                assert(area_end_value(&new_areas[nk]) <= area_end_value(&a));
                assert(area_start_value(&new_areas[nk])
                    <= x && x < area_end_value(&new_areas[nk]));
                assert(area_covers_value(&a, x));
                assert(areas_cover(old_areas, x));
            }
        }
    };
}

proof fn lemma_protect_unapplied_outside<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
)
    requires
        addr_laws::<B::Addr>(),
        areas_well_formed(old_areas),
        distinct_key_values(old_areas),
        protect_result_areas(old_areas, cur_map, start_v, end_v, updates),
        old_areas.dom().contains(k),
        !updates.dom().contains(k),
    ensures
        cur_map.dom().contains(k),
        cur_map[k] == old_areas[k],
        forall|other: B::Addr|
            #[trigger] cur_map.dom().contains(other) && other != k
            ==> addr_to_usize(other) < area_start_value(&old_areas[k])
                || area_end_value(&old_areas[k]) <= addr_to_usize(other),
{
    let a = old_areas[k];
    let sv = area_start_value(&a);
    let ev = area_end_value(&a);
    assert(areas_well_formed(old_areas));
    assert(area_start_value(&a) == addr_to_usize(k));
    assert(cur_map.dom().contains(k));
    assert(cur_map[k] == a);
    assert(protect_updates_valid(old_areas, updates, start_v, end_v));
    assert forall|other: B::Addr|
        #[trigger] cur_map.dom().contains(other) && other != k
        implies addr_to_usize(other) < sv || ev <= addr_to_usize(other)
    by {
        let na = cur_map[other];
        if old_areas.dom().contains(other) && !updates.dom().contains(other) {
            let oa = old_areas[other];
            assert(na == oa);
            assert(area_start_value(&oa) == addr_to_usize(other));
            assert(addr_to_usize(other) != addr_to_usize(k)) by {
                if addr_to_usize(other) == addr_to_usize(k) {
                    assert(false);
                }
            };
            if addr_to_usize(other) < addr_to_usize(k) {
                assert(area_end_value(&oa) <= area_start_value(&a));
                assert(addr_to_usize(other) < sv);
            } else {
                assert(addr_to_usize(k) < addr_to_usize(other));
                assert(ev <= area_start_value(&oa));
                assert(ev <= addr_to_usize(other));
            }
        } else {
            let ok = choose|ok: B::Addr|
                #[trigger] updates.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &na,
                    &old_areas[ok],
                    start_v,
                    end_v,
                    updates[ok].0,
                    updates[ok].1,
                );
            assert(updates.dom().contains(ok));
            assert(old_areas.dom().contains(ok));
            assert(ok != k);
            let oka = old_areas[ok];
            assert(area_start_value(&oka) == addr_to_usize(ok));
            assert(area_start_value(&oka)
                <= protect_clip_start(&oka, start_v));
            assert(protect_clip_start(&oka, start_v)
                < protect_clip_end(&oka, end_v));
            assert(protect_clip_end(&oka, end_v)
                <= area_end_value(&oka));
            lemma_protect_piece_bounds(
                &na,
                &oka,
                start_v,
                end_v,
                updates[ok].0,
                updates[ok].1,
            );
            assert(addr_to_usize(other) == area_start_value(&na));
            assert(area_start_value(&oka) <= area_start_value(&na));
            assert(area_start_value(&na) < area_end_value(&na));
            assert(area_end_value(&na) <= area_end_value(&oka));
            assert(addr_to_usize(ok) != addr_to_usize(k)) by {
                if addr_to_usize(ok) == addr_to_usize(k) {
                    assert(false);
                }
            };
            if addr_to_usize(ok) < addr_to_usize(k) {
                assert(area_end_value(&oka) <= area_start_value(&a));
                assert(area_start_value(&na) < area_end_value(&oka));
                assert(area_start_value(&na) < sv);
                assert(addr_to_usize(other) < sv);
            } else {
                assert(addr_to_usize(k) < addr_to_usize(ok));
                assert(ev <= area_start_value(&oka));
                assert(area_start_value(&oka) <= area_start_value(&na));
                assert(ev <= addr_to_usize(other));
            }
        }
    };
}

proof fn lemma_protect_result_empty_updates<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
)
    requires
        areas_well_formed(old_areas),
    ensures
        protect_result_areas(
            old_areas,
            old_areas,
            start_v,
            end_v,
            Map::empty(),
        ),
{
    let empty = Map::<B::Addr, (B::Flags, B::Flags)>::empty();
    assert forall|k: B::Addr| !empty.dom().contains(k) by {};
    assert(protect_updates_valid(old_areas, empty, start_v, end_v)) by {
        assert forall|k: B::Addr| empty.dom().contains(k) implies {
            let a = old_areas[k];
            &&& old_areas.dom().contains(k)
            &&& area_overlaps_range(&a, start_v, end_v)
            &&& area_start_value(&a) <= protect_clip_start(&a, start_v)
            &&& protect_clip_start(&a, start_v)
                < protect_clip_end(&a, end_v)
            &&& protect_clip_end(&a, end_v) <= area_end_value(&a)
        } by {
            assert(false);
        };
    };
    assert forall|k: B::Addr| old_areas.dom().contains(k) implies {
        if empty.dom().contains(k) {
            false
        } else {
            old_areas.dom().contains(k) && old_areas[k] == old_areas[k]
        }
    } by {
        assert(!empty.dom().contains(k));
    };
    assert forall|k: B::Addr| old_areas.dom().contains(k) implies {
        &&& addr_to_usize(k) == area_start_value(&old_areas[k])
        &&& (
            (old_areas.dom().contains(k)
                && !empty.dom().contains(k)
                && old_areas[k] == old_areas[k])
            || exists|ok: B::Addr| empty.dom().contains(ok)
                && old_areas.dom().contains(ok)
                && protect_piece_matches(
                    &old_areas[k],
                    &old_areas[ok],
                    start_v,
                    end_v,
                    empty[ok].0,
                    empty[ok].1,
                )
        )
    } by {
        assert(area_start_value(&old_areas[k]) == addr_to_usize(k));
        assert(!empty.dom().contains(k));
    };
}

proof fn lemma_protect_prepare_start<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    start_v: int,
    end_v: int,
    area_start: B::Addr,
    protect_start: B::Addr,
    protect_end: B::Addr,
    old_flags: B::Flags,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        areas_well_formed(old_areas),
        distinct_key_values(old_areas),
        protect_result_areas(old_areas, cur_map, start_v, end_v, updates),
        old_areas.dom().contains(area_start),
        !updates.dom().contains(area_start),
        protect_op_valid(
            old_areas,
            area_start,
            protect_start,
            protect_end,
            old_flags,
            start_v,
            end_v,
        ),
    ensures
        old_flags == area_flags(&old_areas[area_start]),
        area_overlaps_range(&old_areas[area_start], start_v, end_v),
        addr_to_usize(area_start)
            == area_start_value(&old_areas[area_start]),
        addr_to_usize(protect_start)
            == protect_clip_start(&old_areas[area_start], start_v),
        addr_to_usize(protect_end)
            == protect_clip_end(&old_areas[area_start], end_v),
        area_start_value(&old_areas[area_start])
            <= addr_to_usize(protect_start),
        addr_to_usize(protect_start) < addr_to_usize(protect_end),
        addr_to_usize(protect_end)
            <= area_end_value(&old_areas[area_start]),
        cur_map.dom().contains(area_start),
        cur_map[area_start] == old_areas[area_start],
        forall|other: B::Addr|
            #[trigger] cur_map.dom().contains(other)
                && other != area_start
            ==> addr_to_usize(other)
                    < area_start_value(&old_areas[area_start])
                || area_end_value(&old_areas[area_start])
                    <= addr_to_usize(other),
{
    let a = old_areas[area_start];
    let sv = area_start_value(&a);
    let ev = area_end_value(&a);
    let psv = protect_clip_start(&a, start_v);
    let pev = protect_clip_end(&a, end_v);
    assert(old_flags == area_flags(&a));
    assert(area_overlaps_range(&a, start_v, end_v));
    assert(psv < pev);
    assert(sv <= psv);
    assert(pev <= ev);
    assert(area_start_value(&a) == addr_to_usize(area_start));
    assert(area_start_value(&a) <= addr_to_usize(protect_start));
    assert(addr_to_usize(protect_start) < addr_to_usize(protect_end));
    assert(addr_to_usize(protect_end) <= area_end_value(&a));
    assert(addr_to_usize(protect_start) == psv);
    assert(addr_to_usize(protect_end) == pev);
    assert(protect_updates_valid(old_areas, updates, start_v, end_v));
    assert(cur_map.dom().contains(area_start));
    assert(cur_map[area_start] == a);
    lemma_protect_unapplied_outside(
        old_areas,
        cur_map,
        start_v,
        end_v,
        updates,
        area_start,
    );
    assert(forall|other: B::Addr|
        cur_map.dom().contains(other) && other != area_start
        ==> addr_to_usize(other) < area_start_value(&a)
            || area_end_value(&a) <= addr_to_usize(other));
}

proof fn lemma_protect_no_cmp_equal_for_numeric<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    target: int,
)
    requires
        addr_laws::<B::Addr>(),
        addr_to_usize(key) == target,
        forall|other: B::Addr|
            areas.dom().contains(other) ==> addr_to_usize(other) != target,
    ensures
        forall|other: B::Addr|
            areas.dom().contains(other)
                ==> !(other.cmp_spec(&key) == core::cmp::Ordering::Equal),
{
    assert(addr_ordering_consistent::<B::Addr>());
    assert forall|other: B::Addr| areas.dom().contains(other)
        implies !(other.cmp_spec(&key) == core::cmp::Ordering::Equal)
    by {
        assert(addr_to_usize(other) != target);
        assert(addr_to_usize(other) != addr_to_usize(key));
        lemma_addr_cmp_ne_from_values(other, key);
    };
}

proof fn lemma_protect_applied_update<B: MappingBackend>(
    prev_applied: Map<B::Addr, (B::Flags, B::Flags)>,
    applied: Map<B::Addr, (B::Flags, B::Flags)>,
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    op_index: int,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
)
    requires
        applied == prev_applied.insert(k, (new_flags, new_reported_flags)),
        0 <= op_index < operations.len(),
        operations[op_index].0 == k,
        operations[op_index].4 == new_flags,
        operations[op_index].5 == new_reported_flags,
        forall|i: int, j: int|
            0 <= i < j < operations.len()
            ==> addr_to_usize(operations[i].0)
                < addr_to_usize(operations[j].0),
        forall|i: int| 0 <= i < op_index
            ==> prev_applied.dom().contains(operations[i].0)
                && prev_applied[operations[i].0]
                    == (operations[i].4, operations[i].5),
        forall|i: int| op_index <= i < operations.len()
            ==> !prev_applied.dom().contains(operations[i].0),
    ensures
        forall|i: int| 0 <= i < op_index + 1
            ==> applied.dom().contains(operations[i].0)
                && applied[operations[i].0]
                    == (operations[i].4, operations[i].5),
        forall|i: int| op_index + 1 <= i < operations.len()
            ==> !applied.dom().contains(operations[i].0),
{
    assert forall|i: int| 0 <= i < op_index + 1
        implies applied.dom().contains(operations[i].0)
            && applied[operations[i].0]
                == (operations[i].4, operations[i].5)
    by {
        if i < op_index {
            assert(prev_applied.dom().contains(operations[i].0));
            assert(operations[i].0 != k) by {
                assert(addr_to_usize(operations[i].0)
                    < addr_to_usize(k));
            };
        } else {
            assert(i == op_index);
            assert(operations[i].0 == k);
            assert(applied.dom().contains(k));
            assert(applied[k] == (new_flags, new_reported_flags));
        }
    };
    assert forall|i: int| op_index + 1 <= i < operations.len()
        implies !applied.dom().contains(operations[i].0)
    by {
        assert(!prev_applied.dom().contains(operations[i].0));
        assert(addr_to_usize(k) < addr_to_usize(operations[i].0));
        assert(operations[i].0 != k);
    };
}

proof fn lemma_protect_apply_update_ready<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    cur_map: Map<B::Addr, MemoryArea<B>>,
    next_map: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    updates: Map<B::Addr, (B::Flags, B::Flags)>,
    k: B::Addr,
    new_flags: B::Flags,
    new_reported_flags: B::Flags,
    has_left: bool,
    left_key: B::Addr,
    left_area: MemoryArea<B>,
    has_right: bool,
    right_key: B::Addr,
    right_area: MemoryArea<B>,
    mid_key: B::Addr,
    mid_area: MemoryArea<B>,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        areas_well_formed(old_areas),
        distinct_key_values(old_areas),
        protect_result_areas(old_areas, cur_map, start_v, end_v, updates),
        old_areas.dom().contains(k),
        !updates.dom().contains(k),
        area_overlaps_range(&old_areas[k], start_v, end_v),
        has_left <==> area_start_value(&old_areas[k])
            < protect_clip_start(&old_areas[k], start_v),
        has_right <==> protect_clip_end(&old_areas[k], end_v)
            < area_end_value(&old_areas[k]),
        has_left ==> {
            &&& left_key == k
            &&& area_start_value(&left_area)
                == area_start_value(&old_areas[k])
            &&& area_end_value(&left_area)
                == protect_clip_start(&old_areas[k], start_v)
            &&& area_flags(&left_area) == area_flags(&old_areas[k])
            &&& area_reported_flags(&left_area)
                == area_reported_flags(&old_areas[k])
            &&& area_max_flags(&left_area) == area_max_flags(&old_areas[k])
            &&& addr_to_usize(left_key) == area_start_value(&left_area)
        },
        {
            &&& area_start_value(&mid_area)
                == protect_clip_start(&old_areas[k], start_v)
            &&& area_end_value(&mid_area)
                == protect_clip_end(&old_areas[k], end_v)
            &&& area_flags(&mid_area) == new_flags
            &&& area_reported_flags(&mid_area) == new_reported_flags
            &&& area_max_flags(&mid_area) == area_max_flags(&old_areas[k])
            &&& addr_to_usize(mid_key) == area_start_value(&mid_area)
        },
        has_right ==> {
            &&& area_start_value(&right_area)
                == protect_clip_end(&old_areas[k], end_v)
            &&& area_end_value(&right_area)
                == area_end_value(&old_areas[k])
            &&& area_flags(&right_area) == area_flags(&old_areas[k])
            &&& area_reported_flags(&right_area)
                == area_reported_flags(&old_areas[k])
            &&& area_max_flags(&right_area) == area_max_flags(&old_areas[k])
            &&& addr_to_usize(right_key) == area_start_value(&right_area)
        },
        next_map == protect_apply_map(
            cur_map,
            k,
            has_left,
            left_key,
            left_area,
            has_right,
            right_key,
            right_area,
            mid_key,
            mid_area,
        ),
    ensures
        protect_result_areas(
            old_areas,
            next_map,
            start_v,
            end_v,
            updates.insert(k, (new_flags, new_reported_flags)),
        ),
{
    let a = old_areas[k];
    let psv = protect_clip_start(&a, start_v);
    let pev = protect_clip_end(&a, end_v);
    assert(area_start_value(&a) <= psv);
    assert(psv < pev) by {
        assert(area_overlaps_range(&a, start_v, end_v));
    };
    assert(pev <= area_end_value(&a));
    assert(protect_updates_valid(old_areas, updates, start_v, end_v));
    assert(protect_result_areas(old_areas, cur_map, start_v, end_v, updates));
    assert(cur_map.dom().contains(k));
    assert(cur_map[k] == a);
    lemma_protect_unapplied_outside(
        old_areas, cur_map, start_v, end_v, updates, k,
    );
    assert(protect_apply_pre(
        old_areas,
        cur_map,
        next_map,
        start_v,
        end_v,
        updates,
        k,
        new_flags,
        new_reported_flags,
        has_left,
        left_key,
        left_area,
        has_right,
        right_key,
        right_area,
        mid_key,
        mid_area,
    ));
    lemma_protect_apply_update(
        old_areas,
        cur_map,
        next_map,
        start_v,
        end_v,
        updates,
        k,
        new_flags,
        new_reported_flags,
        has_left,
        left_key,
        left_area,
        has_right,
        right_key,
        right_area,
        mid_key,
        mid_area,
    );
}
}

/// Removes the exact stored key from the area map, preserving map invariants.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            key_obeys_cmp_spec::<B::Addr>(),
            btree_map_inv(areas),
            areas@.dom().contains(key),
        ensures
            #[verifier::proof_note("memory_set_protect_remove_entry")]
            match ret {
                Some(value) => {
                    &&& value == old(areas)@[key]
                    &&& final(areas)@ == old(areas)@.remove(key)
                    &&& btree_map_inv(final(areas))
                    &&& btree_map_wf(final(areas))
                },
                None => false,
            },
    )
)]
fn remove_area_map_entry<B: MappingBackend>(
    areas: &mut BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<MemoryArea<B>> {
    let removed = areas.remove(&key);
    #[cfg(verus_only)]
    proof! {
        lemma_cmp_equal_self(key);
        assert(removed is Some) by {
            if removed is None {
                assert(!(key.cmp_spec(&key) == core::cmp::Ordering::Equal));
                assert(false);
            }
        };
        let removed_value = removed->0;
        let stored_key = choose|stored_key: B::Addr|
            old(areas)@.dom().contains(stored_key)
                && key.cmp_spec(&stored_key) == core::cmp::Ordering::Equal
                && old(areas)@[stored_key] == removed_value
                && final(areas)@ == old(areas)@.remove(stored_key);
        if stored_key != key {
            lemma_cmp_equal_symmetric(key, stored_key);
            assert(stored_key.cmp_spec(&key) == core::cmp::Ordering::Equal);
            assert(old(areas)@.dom().contains(stored_key));
            assert(stored_key == key);
            assert(false);
        }
        assert(stored_key == key);
        assert(removed->0 == old(areas)@[key]);
        assert(final(areas)@ == old(areas)@.remove(key));
    }
    removed
}

/// Inserts a new key after checking that no equal key is published.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            key_obeys_cmp_spec::<B::Addr>(),
            btree_map_inv(areas),
            forall|other: B::Addr|
                #[trigger] areas@.dom().contains(other)
                ==> !(other.cmp_spec(&key) == core::cmp::Ordering::Equal),
        ensures
            #[verifier::proof_note("memory_set_protect_insert_entry")]
            match ret {
                Some(_) => false,
                None => {
                    &&& final(areas)@ == old(areas)@.insert(key, value)
                    &&& btree_map_inv(final(areas))
                    &&& btree_map_wf(final(areas))
                },
            },
    )
)]
fn insert_area_map_entry<B: MappingBackend>(
    areas: &mut BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    value: MemoryArea<B>,
) -> Option<MemoryArea<B>> {
    let inserted = areas.insert(key, value);
    #[cfg(verus_only)]
    proof! {
        assert(inserted is None) by {
            if inserted is Some {
                let old_value = inserted->0;
                let stored_key = choose|stored_key: B::Addr|
                    old(areas)@.dom().contains(stored_key)
                        && key.cmp_spec(&stored_key) == core::cmp::Ordering::Equal
                        && old_value == old(areas)@[stored_key]
                        && final(areas)@ == old(areas)@.insert(stored_key, value);
                lemma_cmp_equal_symmetric(key, stored_key);
                assert(stored_key.cmp_spec(&key) == core::cmp::Ordering::Equal);
                assert(old(areas)@.dom().contains(stored_key));
                assert(false);
            }
        };
        assert(final(areas)@ == old(areas)@.insert(key, value));
    }
    inserted
}

#[cfg(verus_only)]
verus! {

pub open spec fn applied_keys_prefix<B: MappingBackend>(
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    applied: Map<B::Addr, (B::Flags, B::Flags)>,
    op_index: int,
) -> bool {
    forall|q: B::Addr| #[trigger] applied.dom().contains(q)
        ==> exists|i: int|
            0 <= i < op_index && operations[i].0 == q
}

proof fn lemma_applied_keys_prefix_step<B: MappingBackend>(
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    prev_applied: Map<B::Addr, (B::Flags, B::Flags)>,
    applied: Map<B::Addr, (B::Flags, B::Flags)>,
    op_index: int,
    k: B::Addr,
    flags: B::Flags,
    reported_flags: B::Flags,
)
    requires
        0 <= op_index < operations.len(),
        operations[op_index].0 == k,
        applied == prev_applied.insert(k, (flags, reported_flags)),
        applied_keys_prefix::<B>(operations, prev_applied, op_index),
    ensures
        applied_keys_prefix::<B>(operations, applied, op_index + 1),
{
    assert forall|q: B::Addr| applied.dom().contains(q)
        implies exists|i: int|
            0 <= i < op_index + 1 && operations[i].0 == q
    by {
        if q == k {
            assert(operations[op_index].0 == q);
        } else {
            assert(prev_applied.dom().contains(q));
            let i = choose|i: int|
                0 <= i < op_index && operations[i].0 == q;
            assert(0 <= i < op_index + 1);
        }
    };
}

proof fn lemma_visited_covers_overlaps<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    visited: Seq<B::Addr>,
    next: Option<B::Addr>,
    stopped_at_end: bool,
    start_v: int,
    end_v: int,
)
    requires
        areas_well_formed(old_areas),
        protect_traversal_ok(old_areas, visited, next),
        stopped_at_end ==> match next {
            Some(bound) => addr_to_usize(bound) >= end_v,
            None => false,
        },
        next is Some ==> stopped_at_end,
    ensures
        forall|q: B::Addr|
            #[trigger] old_areas.dom().contains(q)
                && area_overlaps_range(&old_areas[q], start_v, end_v)
            ==> visited.contains(q),
{
    assert forall|q: B::Addr|
        old_areas.dom().contains(q)
            && area_overlaps_range(&old_areas[q], start_v, end_v)
        implies visited.contains(q)
    by {
        if next is Some {
            assert(stopped_at_end);
            let bound = next->0;
            assert(addr_to_usize(bound) >= end_v);
            assert(old_areas.dom().contains(q));
            assert(area_start_value(&old_areas[q]) == addr_to_usize(q));
            assert(vstd::math::max(
                area_start_value(&old_areas[q]), start_v,
            ) < vstd::math::min(
                area_end_value(&old_areas[q]), end_v,
            ));
            assert(area_start_value(&old_areas[q])
                <= vstd::math::max(
                    area_start_value(&old_areas[q]), start_v,
                ));
            assert(vstd::math::min(
                area_end_value(&old_areas[q]), end_v,
            ) <= end_v);
            assert(area_start_value(&old_areas[q]) < end_v);
            assert(addr_to_usize(q) < addr_to_usize(bound));
            assert(visited.contains(q));
        } else {
            assert(forall|k: B::Addr|
                #[trigger] old_areas.dom().contains(k)
                ==> visited.contains(k));
        }
    };
}

proof fn lemma_protect_callback_final<B: MappingBackend, F>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    start_v: int,
    end_v: int,
    update_flags: F,
    callbacks: Map<B::Addr, Option<(B::Flags, B::Flags)>>,
    operations: Seq<(
        B::Addr,
        B::Addr,
        B::Addr,
        B::Flags,
        B::Flags,
        B::Flags,
    )>,
    applied: Map<B::Addr, (B::Flags, B::Flags)>,
)
    where
        F: Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)>,
    requires
        protect_callback_map_ok(
            old_areas,
            callbacks,
            start_v,
            end_v,
            update_flags,
        ),
        protect_callbacks_cover_all::<B>(
            old_areas,
            callbacks,
            start_v,
            end_v,
        ),
        protect_ops_callbacks_link::<B>(operations, callbacks),
        protect_callbacks_some_in_ops::<B>(operations, callbacks),
        forall|i: int| 0 <= i < operations.len() ==> {
            &&& applied.dom().contains(operations[i].0)
            &&& applied[operations[i].0]
                == (operations[i].4, operations[i].5)
        },
        applied_keys_prefix::<B>(operations, applied, operations.len() as int),
    ensures
        protect_callback_updates(old_areas, applied, start_v, end_v, update_flags),
{
    assert forall|q: B::Addr|
        old_areas.dom().contains(q)
            && area_overlaps_range(&old_areas[q], start_v, end_v)
        implies if applied.dom().contains(q) {
            update_flags.ensures(
                (
                    area_flags(&old_areas[q]),
                    area_reported_flags(&old_areas[q]),
                ),
                Some((applied[q].0, applied[q].1)),
            )
        } else {
            update_flags.ensures(
                (
                    area_flags(&old_areas[q]),
                    area_reported_flags(&old_areas[q]),
                ),
                None::<(B::Flags, B::Flags)>,
            )
        }
    by {
        assert(callbacks.dom().contains(q));
        assert(update_flags.requires((
            area_flags(&old_areas[q]),
            area_reported_flags(&old_areas[q]),
        )));
        assert(update_flags.ensures(
            (
                area_flags(&old_areas[q]),
                area_reported_flags(&old_areas[q]),
            ),
            callbacks[q],
        ));
        if applied.dom().contains(q) {
            let i = choose|i: int|
                0 <= i < operations.len() && operations[i].0 == q;
            assert(operations[i].0 == q);
            assert(applied[operations[i].0]
                == (operations[i].4, operations[i].5));
            assert(applied[q] == (operations[i].4, operations[i].5));
            assert(callbacks[q]
                == Some((operations[i].4, operations[i].5)));
            assert(callbacks[q] == Some((applied[q].0, applied[q].1)));
        } else {
            if callbacks[q] is Some {
                let i = choose|i: int|
                    0 <= i < operations.len()
                        && operations[i].0 == q
                        && callbacks[q]
                            == Some((operations[i].4, operations[i].5));
                assert(operations[i].0 == q);
                assert(applied.dom().contains(q));
                assert(false);
            }
            assert(callbacks[q] == None::<(B::Flags, B::Flags)>);
        }
    };
}

pub open spec fn protect_rollback_trace_ok<B: MappingBackend>(
    old_areas: Map<B::Addr, MemoryArea<B>>,
    trace: Seq<(B::Addr, int, int, bool)>,
    start_v: int,
    end_v: int,
) -> bool {
    forall|i: int| #![trigger trace[i]] 0 <= i < trace.len() ==> {
        let key = trace[i].0;
        &&& old_areas.dom().contains(key)
        &&& area_overlaps_range(&old_areas[key], start_v, end_v)
        &&& trace[i].1 < trace[i].2
    }
}

pub fn protect_single_callback<'a, B: MappingBackend + 'a, F>(
    update_flags: &'a F,
) -> (adapter: impl Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)> + 'a)
where
    F: Fn(B::Flags) -> Option<B::Flags>,
    requires
        forall|flags: B::Flags| update_flags.requires((flags,)),
    ensures
        forall|flags: B::Flags, reported_flags: B::Flags|
            adapter.requires((flags, reported_flags)),
        forall|flags: B::Flags,
            reported_flags: B::Flags,
            output: Option<(B::Flags, B::Flags)>|
            adapter.ensures((flags, reported_flags), output)
                ==> match output {
                    Some((new_flags, new_reported_flags)) => {
                        &&& new_flags == new_reported_flags
                        &&& update_flags.ensures((flags,), Some(new_flags))
                    },
                    None => update_flags.ensures((flags,), None),
                },
{
    move |flags: B::Flags, _reported_flags: B::Flags| -> (result: Option<(
        B::Flags,
        B::Flags,
    )>)
        requires
            update_flags.requires((flags,)),
        ensures
            match result {
                Some((new_flags, new_reported_flags)) => {
                    &&& new_flags == new_reported_flags
                    &&& update_flags.ensures((flags,), Some(new_flags))
                },
                None => update_flags.ensures((flags,), None),
            },
    {
        match update_flags(flags) {
            Some(new_flags) => Some((new_flags, new_flags)),
            None => None,
        }
    }
}

} // verus!

impl<B: MappingBackend> MemorySet<B> {
    /// Change the flags of memory mappings within the given address range.
    ///
    /// `update_flags` is a function that receives old flags and processes
    /// new flags (e.g., some flags can not be changed through this interface).
    /// It returns [`None`] if there is no bit to change.
    ///
    /// Memory areas will be skipped according to `update_flags`. Memory areas
    /// that are fully contained in the range or contains the range or
    /// intersects with the boundary will be handled similarly to `munmap`.
    ///
    /// Failure boundary: `BadState` leaves published metadata unchanged but
    /// may represent either a preflight rejection or a partially executed
    /// update whose reverse-order protection rollback succeeded; `NeedsRepair`
    /// means at least one rollback segment failed. The rollback event trace is
    /// a proof-internal obligation bound to this package's verification
    /// metadata, not a returned value; callers must isolate the range on
    /// `NeedsRepair`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                forall|flags: B::Flags| update_flags.requires((flags,)),
            ensures
                #[verifier::proof_note("memory_set_protect_transaction")]
                match ret {
                    Ok(()) => {
                        &&& final(self).view_ok()
                        &&& protect_ok_relation(
                            old(self).view_areas(),
                            final(self).view_areas(),
                            start,
                            size,
                        )
                        &&& protect_single_callback_relation(
                            old(self).view_areas(),
                            final(self).view_areas(),
                            start,
                            size,
                            update_flags,
                        )
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& checked_add_matches(start, size, None::<B::Addr>)
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::NeedsRepair) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub fn protect(
        &mut self,
        start: B::Addr,
        size: usize,
        update_flags: impl Fn(B::Flags) -> Option<B::Flags>,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        let adapter = protect_single_callback::<B, _>(&update_flags);
        #[cfg(not(verus_only))]
        let adapter =
            |flags, _reported_flags| update_flags(flags).map(|new_flags| (new_flags, new_flags));
        self.protect_with_reported_flags(start, size, adapter, context, page_table)
    }

    /// Change backend/page-table flags and reported flags within the given range.
    ///
    /// `BadState` may be a preflight rejection or a compensated backend
    /// failure with unchanged metadata; `NeedsRepair` records a failed
    /// reverse-order rollback obligation in the internal proof trace. The
    /// public result only exposes the conservative error code.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                forall|flags: B::Flags, reported_flags: B::Flags|
                    update_flags.requires((flags, reported_flags)),
            ensures
                #[verifier::proof_note("memory_set_protect_with_reported_flags_transaction")]
                match ret {
                    Ok(()) => {
                        &&& final(self).view_ok()
                        &&& protect_ok_relation(
                            old(self).view_areas(),
                            final(self).view_areas(),
                            start,
                            size,
                        )
                        &&& protect_callback_relation(
                            old(self).view_areas(),
                            final(self).view_areas(),
                            start,
                            size,
                            update_flags,
                        )
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& checked_add_matches(start, size, None::<B::Addr>)
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::NeedsRepair) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub fn protect_with_reported_flags(
        &mut self,
        start: B::Addr,
        size: usize,
        update_flags: impl Fn(B::Flags, B::Flags) -> Option<(B::Flags, B::Flags)>,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        let end = start.checked_add(size).ok_or(MappingError::InvalidParam)?;
        if size == 0 {
            #[cfg(verus_only)]
            proof! {
                let old_areas = self.view_areas();
                let empty = Map::<B::Addr, (B::Flags, B::Flags)>::empty();
                assert(checked_add_matches(start, size, Some(end)));
                assert(addr_to_usize(end) == addr_to_usize(start));
                assert(self.view_ok());
                assert(areas_well_formed(old_areas));
                lemma_protect_result_empty_updates(
                    old_areas,
                    addr_to_usize(start),
                    addr_to_usize(end),
                );
                assert(protect_result_areas(
                    old_areas,
                    old_areas,
                    addr_to_usize(start),
                    addr_to_usize(end),
                    empty,
                ));
                assert(protect_ok_relation(
                    old_areas,
                    old_areas,
                    start,
                    size,
                ));
                let s = addr_to_usize(start);
                assert(s == addr_to_usize(end));
                assert forall|k: B::Addr|
                    old_areas.dom().contains(k)
                        && area_overlaps_range(&old_areas[k], s, s)
                    implies false
                by {
                    assert(vstd::math::max(area_start_value(&old_areas[k]), s) >= s);
                    assert(vstd::math::min(area_end_value(&old_areas[k]), s) <= s);
                };
                assert(protect_callback_updates(
                    old_areas,
                    empty,
                    s,
                    s,
                    update_flags,
                ));
                assert(protect_callback_relation(
                    old_areas,
                    old_areas,
                    start,
                    size,
                    update_flags,
                ));
            }
            return Ok(());
        }

        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost start_v: int = addr_to_usize(start);
            let ghost end_v: int = addr_to_usize(end);
            let ghost mut callbacks:
                Map<B::Addr, Option<(B::Flags, B::Flags)>> = Map::empty();
        }
        let mut operations: Vec<ProtectOperation<B::Addr, B::Flags>> = Vec::new();
        let mut next = first_key_audit(&self.areas);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost mut visited: Seq<B::Addr> = Seq::empty();
            let ghost mut stopped_at_end: bool = false;
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            assert(btree_map_inv(&self.areas));
            assert(btree_map_wf(&self.areas));
            assert(protect_traversal_first_contract(&self.areas, next));
            lemma_protect_traversal_start(&self.areas, next);
            assert(operations@.len() == 0);
            assert(protect_callback_map_ok(
                old_areas,
                callbacks,
                start_v,
                end_v,
                update_flags,
            ));
            assert(protect_callbacks_subset_visited::<B>(callbacks, visited));
            assert(protect_callbacks_cover_visited(
                old_areas,
                callbacks,
                visited,
                start_v,
                end_v,
            ));
            assert(protect_ops_callbacks_link::<B>(operations@, callbacks));
            assert(protect_callbacks_some_in_ops::<B>(operations@, callbacks));
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    checked_add_matches(start, size, Some(end)),
                    size > 0,
                    forall|flags: B::Flags, reported_flags: B::Flags|
                        update_flags.requires((flags, reported_flags)),
                    addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    key_obeys_cmp_spec::<B::Addr>(),
                    btree_map_inv(&self.areas),
                    btree_map_wf(&self.areas),
                    protect_traversal_ok(self.view_areas(), visited, next),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> protect_op_valid(
                            old_areas,
                            operations@[i].0,
                            operations@[i].1,
                            operations@[i].2,
                            operations@[i].3,
                            start_v,
                            end_v,
                        ),
                    forall|i: int, j: int|
                        0 <= i < j < operations@.len()
                        ==> addr_to_usize(operations@[i].0)
                            < addr_to_usize(operations@[j].0),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> visited.contains(operations@[i].0),
                    protect_traversal_ok(self.view_areas(), visited, next),
                    protect_callback_map_ok(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                        update_flags,
                    ),
                    protect_callbacks_subset_visited::<B>(callbacks, visited),
                    protect_callbacks_cover_visited(
                        old_areas,
                        callbacks,
                        visited,
                        start_v,
                        end_v,
                    ),
                    protect_ops_callbacks_link::<B>(operations@, callbacks),
                    protect_callbacks_some_in_ops::<B>(operations@, callbacks),
                    stopped_at_end ==> match next {
                        Some(bound) => addr_to_usize(bound) >= end_v,
                        None => false,
                    },
                ensures
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    checked_add_matches(start, size, Some(end)),
                    protect_traversal_ok(self.view_areas(), visited, next),
                    protect_callback_map_ok(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                        update_flags,
                    ),
                    protect_callbacks_subset_visited::<B>(callbacks, visited),
                    protect_callbacks_cover_visited(
                        old_areas,
                        callbacks,
                        visited,
                        start_v,
                        end_v,
                    ),
                    protect_ops_callbacks_link::<B>(operations@, callbacks),
                    protect_callbacks_some_in_ops::<B>(operations@, callbacks),
                    stopped_at_end ==> match next {
                        Some(bound) => addr_to_usize(bound) >= end_v,
                        None => false,
                    },
                    next is Some ==> stopped_at_end,
                    forall|i: int| 0 <= i < operations@.len()
                        ==> protect_op_valid(
                            old_areas,
                            operations@[i].0,
                            operations@[i].1,
                            operations@[i].2,
                            operations@[i].3,
                            start_v,
                            end_v,
                        ),
                    forall|i: int, j: int|
                        0 <= i < j < operations@.len()
                        ==> addr_to_usize(operations@[i].0)
                            < addr_to_usize(operations@[j].0),
                decreases protect_remaining_measure::<B>(next),
            )
        )]
        while let Some(key) = next {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_ok());
                assert(self.view_areas() == old_areas);
                assert(addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(key_obeys_cmp_spec::<B::Addr>());
                assert(btree_map_inv(&self.areas));
                assert(btree_map_wf(&self.areas));
            }
            #[cfg(verus_only)]
            proof_decl! {
                let ghost prev_visited: Seq<B::Addr> = visited;
                let ghost loop_ops: Seq<(
                    B::Addr,
                    B::Addr,
                    B::Addr,
                    B::Flags,
                    B::Flags,
                    B::Flags,
                )> = operations@;
                let ghost mut pushed_op: bool = false;
                let ghost mut callback_attempted: bool = false;
                let ghost prev_callbacks:
                    Map<B::Addr, Option<(B::Flags, B::Flags)>> = callbacks;
            }
            #[cfg(verus_only)]
            proof! {
                assert(callbacks == prev_callbacks);
                assert(protect_callback_map_ok(
                    old_areas,
                    prev_callbacks,
                    start_v,
                    end_v,
                    update_flags,
                ));
                assert(protect_callbacks_subset_visited::<B>(
                    prev_callbacks, visited,
                ));
                assert(protect_callbacks_cover_visited(
                    old_areas,
                    prev_callbacks,
                    visited,
                    start_v,
                    end_v,
                ));
                assert(protect_ops_callbacks_link::<B>(loop_ops, prev_callbacks));
                assert(protect_callbacks_some_in_ops::<B>(loop_ops, prev_callbacks));
                assert forall|i: int| 0 <= i < loop_ops.len()
                    implies protect_op_valid(
                        old_areas,
                        loop_ops[i].0,
                        loop_ops[i].1,
                        loop_ops[i].2,
                        loop_ops[i].3,
                        start_v,
                        end_v,
                    ) && visited.contains(loop_ops[i].0)
                by {
                    assert(operations@ == loop_ops);
                };
                assert forall|i: int, j: int|
                    0 <= i < j < loop_ops.len()
                    implies addr_to_usize(loop_ops[i].0)
                        < addr_to_usize(loop_ops[j].0)
                by {
                    assert(operations@ == loop_ops);
                };
            }
            #[cfg(verus_only)]
            proof! {
                assert(next == Some(key));
                assert(self.view_areas().dom().contains(key));
                assert(!visited.contains(key)) by {
                    if visited.contains(key) {
                        let i = choose|i: int|
                            0 <= i < visited.len() && visited[i] == key;
                        assert(addr_to_usize(visited[i]) < addr_to_usize(key));
                        assert(addr_to_usize(key) < addr_to_usize(key));
                        assert(false);
                    }
                };
            }
            let area_opt = self.areas.get(&key);
            #[cfg(verus_only)]
            proof! {
                assert(btree_map_get_ensures(&self.areas, &key, area_opt));
            }
            let Some(area) = area_opt else {
                #[cfg(verus_only)]
                proof! {
                    lemma_protect_get_area(&self.areas, key, area_opt);
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                lemma_protect_get_area(&self.areas, key, area_opt);
                assert(*area == old_areas[key]);
                assert(area_start_value(area) == addr_to_usize(key));
                assert(area_start_value(&old_areas[key]) == addr_to_usize(key));
                assert(area_nonempty(area));
                assert(area_valid(area));
            }
            let area_end = area.end();
            let at_or_after_end = key >= end;
            if at_or_after_end {
                #[cfg(verus_only)]
                proof! {
                    stopped_at_end = true;
                    assert(next == Some(key));
                    lemma_addr_le_matches(end, key);
                    assert(ordering_is_le(end.partial_cmp_spec(&key)));
                    assert(end_v <= addr_to_usize(key));
                    assert(match next {
                        Some(bound) => addr_to_usize(bound) >= end_v,
                        None => false,
                    });
                }
                break;
            }
            let before_start = area_end <= start;
            if before_start {
                #[cfg(verus_only)]
                proof! {
                    assert(area_end == crate::area_end(area));
                    assert(addr_to_usize(area_end)
                        == area_end_value(&old_areas[key]));
                    lemma_addr_le_matches(area_end, start);
                    assert(area_end_value(&old_areas[key]) <= start_v);
                    assert(vstd::math::max(
                        area_start_value(&old_areas[key]), start_v,
                    ) >= start_v);
                    assert(vstd::math::min(
                        area_end_value(&old_areas[key]), end_v,
                    ) <= area_end_value(&old_areas[key]));
                    assert(!area_overlaps_range(
                        &old_areas[key], start_v, end_v,
                    ));
                    assert(!callback_attempted);
                    assert(callbacks == prev_callbacks);
                }
            } else {
                let old_flags = area.flags();
                let old_reported_flags = area.reported_flags();
                #[cfg(verus_only)]
                proof! {
                    assert(start_v == addr_to_usize(start));
                    assert(end_v == addr_to_usize(end));
                    assert(start_v < end_v);
                    assert(addr_to_usize(key) < addr_to_usize(end));
                    assert(addr_to_usize(start) < addr_to_usize(area_end));
                    assert(area_end == crate::area_end(area));
                    assert(area_start_value(&old_areas[key]) == addr_to_usize(key));
                    assert(area_end_value(&old_areas[key]) == addr_to_usize(area_end));
                    assert(area_start_value(area) == addr_to_usize(key));
                    assert(area_end_value(area) == addr_to_usize(area_end));
                    assert(area_nonempty(area) <==> area_start_value(area) < area_end_value(area));
                    assert(area_start_value(&old_areas[key]) < area_end_value(&old_areas[key]));
                    assert(area_overlaps_range(&old_areas[key], start_v, end_v));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(update_flags.requires((old_flags, old_reported_flags)));
                }
                let callback_result = update_flags(old_flags, old_reported_flags);
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost callback_output:
                        Option<(B::Flags, B::Flags)> = callback_result;
                }
                #[cfg(verus_only)]
                proof! {
                    assert(callback_attempted == false);
                    callback_attempted = true;
                    assert(area_flags(&old_areas[key]) == old_flags);
                    assert(area_reported_flags(&old_areas[key])
                        == old_reported_flags);
                    assert(update_flags.ensures(
                        (old_flags, old_reported_flags),
                        callback_result,
                    ));
                }
                if let Some((new_flags, new_reported_flags)) = callback_result {
                    let protect_start = key.max(start);
                    let protect_end = area_end.min(end);
                    #[cfg(verus_only)]
                    proof! {
                        assert(addr_to_usize(key) == area_start_value(&old_areas[key]));
                        assert(addr_to_usize(area_end) == area_end_value(&old_areas[key]));
                        assert(addr_laws::<B::Addr>());
                        assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                        assert(addr_ordering_consistent::<B::Addr>());
                        let max_cmp = start.cmp_spec(&key);
                        assert(start.partial_cmp_spec(&key) == Some(max_cmp));
                        if max_cmp == core::cmp::Ordering::Less {
                            assert(addr_to_usize(start) < addr_to_usize(key));
                            assert(protect_start == key);
                            assert(addr_to_usize(protect_start)
                                == vstd::math::max(
                                    addr_to_usize(key),
                                    addr_to_usize(start),
                                ));
                        } else if max_cmp == core::cmp::Ordering::Equal {
                            assert(addr_to_usize(start) == addr_to_usize(key));
                            assert(protect_start == start);
                            assert(addr_to_usize(protect_start)
                                == vstd::math::max(
                                    addr_to_usize(key),
                                    addr_to_usize(start),
                                ));
                        } else {
                            assert(addr_to_usize(start) > addr_to_usize(key));
                            assert(protect_start == start);
                            assert(addr_to_usize(protect_start)
                                == vstd::math::max(
                                    addr_to_usize(key),
                                    addr_to_usize(start),
                                ));
                        }
                        let min_cmp = end.cmp_spec(&area_end);
                        assert(end.partial_cmp_spec(&area_end) == Some(min_cmp));
                        if min_cmp == core::cmp::Ordering::Less {
                            assert(addr_to_usize(end) < addr_to_usize(area_end));
                            assert(protect_end == end);
                            assert(addr_to_usize(protect_end)
                                == vstd::math::min(
                                    addr_to_usize(area_end),
                                    addr_to_usize(end),
                                ));
                        } else if min_cmp == core::cmp::Ordering::Equal {
                            assert(addr_to_usize(end) == addr_to_usize(area_end));
                            assert(protect_end == area_end);
                            assert(addr_to_usize(protect_end)
                                == vstd::math::min(
                                    addr_to_usize(area_end),
                                    addr_to_usize(end),
                                ));
                        } else {
                            assert(addr_to_usize(end) > addr_to_usize(area_end));
                            assert(protect_end == area_end);
                            assert(addr_to_usize(protect_end)
                                == vstd::math::min(
                                    addr_to_usize(area_end),
                                    addr_to_usize(end),
                                ));
                        }
                        assert(addr_to_usize(protect_start)
                            == protect_clip_start(&old_areas[key], start_v));
                        assert(addr_to_usize(protect_end)
                            == protect_clip_end(&old_areas[key], end_v));
                    }
                    operations.push((
                        key,
                        protect_start,
                        protect_end,
                        old_flags,
                        new_flags,
                        new_reported_flags,
                    ));
                    #[cfg(verus_only)]
                    proof! {
                        pushed_op = true;
                        let n = operations@.len() - 1;
                        assert(operations@ == loop_ops.push((
                            key,
                            protect_start,
                            protect_end,
                            old_flags,
                            new_flags,
                            new_reported_flags,
                        )));
                        assert(n == loop_ops.len());
                        assert(operations@[n] == (
                            key,
                            protect_start,
                            protect_end,
                            old_flags,
                            new_flags,
                            new_reported_flags,
                        ));
                        assert(protect_op_valid(
                            old_areas,
                            key,
                            protect_start,
                            protect_end,
                            old_flags,
                            start_v,
                            end_v,
                        ));
                        assert forall|i: int, j: int|
                            0 <= i < j < operations@.len()
                            implies addr_to_usize(operations@[i].0)
                                < addr_to_usize(operations@[j].0)
                        by {
                            if j < n {
                                assert(operations@[i] == loop_ops[i]);
                                assert(operations@[j] == loop_ops[j]);
                                assert(addr_to_usize(loop_ops[i].0)
                                    < addr_to_usize(loop_ops[j].0));
                            } else if j == n {
                                assert(operations@[i] == loop_ops[i]);
                                assert(operations@[j].0 == key);
                                assert(prev_visited.contains(loop_ops[i].0));
                                assert(visited.contains(loop_ops[i].0));
                                let vi = choose|t: int|
                                    0 <= t < visited.len()
                                    && visited[t] == loop_ops[i].0;
                                assert(addr_to_usize(visited[vi])
                                    < addr_to_usize(key));
                                assert(addr_to_usize(loop_ops[i].0)
                                    < addr_to_usize(key));
                            } else {
                                assert(j < n);
                            }
                        };
                        assert(callback_output
                            == Some((new_flags, new_reported_flags)));
                        let last = operations@.len() - 1;
                        assert(operations@[last].4 == new_flags);
                        assert(operations@[last].5 == new_reported_flags);
                    }
                } else {
                    #[cfg(verus_only)]
                    proof! {
                        assert(callback_output == callback_result);
                        assert(callback_output is None);
                        assert(!pushed_op);
                    }
                }
                #[cfg(verus_only)]
                proof! {
                    assert(callback_output == callback_result);
                    let new_callbacks = prev_callbacks.insert(key, callback_output);
                    assert(new_callbacks.dom().contains(key));
                    assert(new_callbacks[key] == callback_output);
                    assert(area_overlaps_range(&old_areas[key], start_v, end_v));
                    assert(area_flags(&old_areas[key]) == old_flags);
                    assert(area_reported_flags(&old_areas[key])
                        == old_reported_flags);
                    assert(update_flags.requires((old_flags, old_reported_flags)));
                    assert(update_flags.ensures(
                        (old_flags, old_reported_flags),
                        callback_output,
                    ));
                    assert(protect_callback_map_ok(
                        old_areas,
                        new_callbacks,
                        start_v,
                        end_v,
                        update_flags,
                    )) by {
                        assert forall|q: B::Addr|
                            new_callbacks.dom().contains(q)
                            implies {
                                &&& old_areas.dom().contains(q)
                                &&& area_overlaps_range(
                                    &old_areas[q], start_v, end_v,
                                )
                                &&& update_flags.requires((
                                    area_flags(&old_areas[q]),
                                    area_reported_flags(&old_areas[q]),
                                ))
                                &&& update_flags.ensures(
                                    (
                                        area_flags(&old_areas[q]),
                                        area_reported_flags(&old_areas[q]),
                                    ),
                                    new_callbacks[q],
                                )
                            }
                        by {
                            if q == key {
                                assert(new_callbacks[q] == callback_output);
                            } else {
                                assert(prev_callbacks.dom().contains(q));
                                assert(new_callbacks[q] == prev_callbacks[q]);
                            }
                        };
                    };
                    assert(protect_ops_callbacks_link::<B>(
                        operations@, new_callbacks,
                    )) by {
                        assert forall|i: int|
                            0 <= i < operations@.len()
                            implies {
                                &&& new_callbacks.dom().contains(
                                    operations@[i].0,
                                )
                                &&& new_callbacks[operations@[i].0]
                                    == Some((
                                        operations@[i].4,
                                        operations@[i].5,
                                    ))
                            }
                        by {
                            if i < loop_ops.len() {
                                assert(operations@[i] == loop_ops[i]);
                                assert(prev_callbacks.dom().contains(
                                    loop_ops[i].0,
                                ));
                                assert(prev_callbacks[loop_ops[i].0]
                                    == Some((
                                        loop_ops[i].4,
                                        loop_ops[i].5,
                                    )));
                                assert(loop_ops[i].0 != key) by {
                                    if loop_ops[i].0 == key {
                                        assert(visited.contains(key));
                                        assert(false);
                                    }
                                };
                                assert(new_callbacks[loop_ops[i].0]
                                    == prev_callbacks[loop_ops[i].0]);
                            } else {
                                assert(i == loop_ops.len());
                                assert(pushed_op);
                                assert(callback_output
                                    == Some((
                                        operations@[i].4,
                                        operations@[i].5,
                                    )));
                                assert(operations@[i].0 == key);
                                assert(new_callbacks[key] == callback_output);
                            }
                        };
                    };
                    assert(protect_callbacks_some_in_ops::<B>(
                        operations@, new_callbacks,
                    )) by {
                        assert forall|q: B::Addr|
                            new_callbacks.dom().contains(q)
                                && new_callbacks[q] is Some
                            implies exists|i: int|
                                0 <= i < operations@.len()
                                    && operations@[i].0 == q
                                    && new_callbacks[q]
                                        == Some((
                                            operations@[i].4,
                                            operations@[i].5,
                                        ))
                        by {
                            if q == key {
                                assert(pushed_op);
                                let i: int = loop_ops.len() as int;
                                assert(0 <= i < operations@.len());
                                assert(operations@[i].0 == key);
                                assert(callback_output
                                    == Some((
                                        operations@[i].4,
                                        operations@[i].5,
                                    )));
                                assert(new_callbacks[q] == callback_output);
                                assert(new_callbacks[q]
                                    == Some((
                                        operations@[i].4,
                                        operations@[i].5,
                                    )));
                            } else {
                                assert(prev_callbacks.dom().contains(q));
                                assert(prev_callbacks[q] is Some);
                                let i = choose|i: int|
                                    0 <= i < loop_ops.len()
                                        && loop_ops[i].0 == q
                                        && prev_callbacks[q]
                                            == Some((
                                                loop_ops[i].4,
                                                loop_ops[i].5,
                                            ));
                                assert(operations@[i] == loop_ops[i]);
                                assert(new_callbacks[q] == prev_callbacks[q]);
                                assert(0 <= i < operations@.len());
                                assert(operations@[i].0 == q);
                                assert(new_callbacks[q]
                                    == Some((
                                        operations@[i].4,
                                        operations@[i].5,
                                    )));
                            }
                        };
                    };
                    callbacks = new_callbacks;
                    assert(callbacks.dom().contains(key));
                    assert(callback_attempted);
                    assert forall|q: B::Addr| q != key implies (
                        callbacks.dom().contains(q)
                            <==> prev_callbacks.dom().contains(q)
                    ) && (
                        callbacks.dom().contains(q)
                            ==> callbacks[q] == prev_callbacks[q]
                    ) by {};
                }
            }
            #[cfg(verus_only)]
            proof! {
                assert(callback_attempted ==> callbacks.dom().contains(key));
                assert(!callback_attempted ==> !area_overlaps_range(
                    &old_areas[key], start_v, end_v,
                ));
                assert(!callback_attempted ==> callbacks == prev_callbacks);
            }
            let successor = successor_gt_key_audit(&self.areas, key);
            #[cfg(verus_only)]
            proof! {
                assert(protect_traversal_successor_contract(
                    &self.areas, key, successor,
                ));
                lemma_protect_traversal_step(
                    &self.areas, prev_visited, key, successor,
                );
                if pushed_op {
                    assert(operations@ == loop_ops.push((
                        key,
                        operations@[operations@.len() - 1].1,
                        operations@[operations@.len() - 1].2,
                        operations@[operations@.len() - 1].3,
                        operations@[operations@.len() - 1].4,
                        operations@[operations@.len() - 1].5,
                    )));
                } else {
                    assert(operations@ == loop_ops);
                }
                assert forall|i: int| 0 <= i < operations@.len()
                    implies prev_visited.push(key).contains(operations@[i].0)
                by {
                    if pushed_op
                        && i == operations@.len() - 1
                    {
                        assert(operations@[i].0 == key);
                        vstd::seq_lib::lemma_seq_contains_after_push(
                            prev_visited,
                            key,
                            key,
                        );
                    } else {
                        assert(i < loop_ops.len());
                        assert(operations@[i] == loop_ops[i]);
                        assert(prev_visited.contains(loop_ops[i].0));
                        vstd::seq_lib::lemma_seq_contains_after_push(
                            prev_visited,
                            key,
                            loop_ops[i].0,
                        );
                    }
                };
                visited = prev_visited.push(key);
                assert(protect_traversal_ok(self.view_areas(), visited, successor));
                assert(protect_callbacks_subset_visited::<B>(callbacks, visited)) by {
                    assert forall|q: B::Addr|
                        callbacks.dom().contains(q)
                        implies visited.contains(q)
                    by {
                        if q == key {
                            vstd::seq_lib::lemma_seq_contains_after_push(
                                prev_visited, key, key,
                            );
                            assert(visited.contains(q));
                        } else {
                            assert(prev_callbacks.dom().contains(q));
                            assert(prev_visited.contains(q));
                            vstd::seq_lib::lemma_seq_contains_after_push(
                                prev_visited, key, q,
                            );
                            assert(visited.contains(q));
                        }
                    };
                };
                assert(protect_callbacks_cover_visited(
                    old_areas, callbacks, visited, start_v, end_v,
                )) by {
                    assert forall|q: B::Addr|
                        old_areas.dom().contains(q)
                            && area_overlaps_range(&old_areas[q], start_v, end_v)
                            && visited.contains(q)
                        implies callbacks.dom().contains(q)
                    by {
                        if q == key {
                            assert(callback_attempted);
                            assert(callbacks.dom().contains(key));
                        } else {
                            assert(prev_visited.contains(q));
                            assert(prev_callbacks.dom().contains(q));
                            assert(callbacks.dom().contains(q));
                        }
                    };
                };
            }
            next = successor;
        }
        let mut prepared = clone_areas_audit(&self.areas);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost mut applied: Map<B::Addr, (B::Flags, B::Flags)> =
                Map::empty();
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(self.view_areas() == old_areas);
            assert(prepared@ == old_areas);
            assert(btree_map_inv(&prepared));
            assert(areas_well_formed(old_areas));
            assert(areas_well_formed(prepared@));
            assert(addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            lemma_btree_inv_distinct_values(&self.areas);
            lemma_btree_inv_distinct_values(&prepared);
            assert(distinct_key_values(old_areas));
            assert(distinct_key_values(prepared@));
            assert(start_v == addr_to_usize(start));
            assert(end_v == addr_to_usize(end));
            assert(checked_add_matches(start, size, Some(end)));
            assert(applied.dom().is_empty());
            assert forall|q: B::Addr|
                0 <= 0 && q == q
                implies !applied.dom().contains(q) by {};
            lemma_protect_result_empty_updates(old_areas, start_v, end_v);
            assert(protect_result_areas(
                old_areas, prepared@, start_v, end_v, applied,
            ));
            assert forall|i: int| 0 <= i < operations@.len()
                implies protect_op_valid(
                    old_areas,
                    operations@[i].0,
                    operations@[i].1,
                    operations@[i].2,
                    operations@[i].3,
                    start_v,
                    end_v,
                )
            by {};
            assert forall|i: int, j: int|
                0 <= i < j < operations@.len()
                implies addr_to_usize(operations@[i].0)
                    < addr_to_usize(operations@[j].0)
            by {};
        }
        let mut op_index: usize = 0;
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    key_obeys_cmp_spec::<B::Addr>(),
                    btree_map_inv(&prepared),
                    protect_result_areas(
                        old_areas, prepared@, start_v, end_v, applied,
                    ),
                    op_index <= operations@.len(),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> protect_op_valid(
                            old_areas,
                            operations@[i].0,
                            operations@[i].1,
                            operations@[i].2,
                            operations@[i].3,
                            start_v,
                            end_v,
                        ),
                    forall|i: int, j: int|
                        0 <= i < j < operations@.len()
                        ==> addr_to_usize(operations@[i].0)
                            < addr_to_usize(operations@[j].0),
                    forall|i: int| 0 <= i < op_index
                        ==> applied.dom().contains(operations@[i].0)
                            && applied[operations@[i].0]
                                == (operations@[i].4, operations@[i].5),
                    forall|i: int| op_index <= i < operations@.len()
                        ==> !applied.dom().contains(operations@[i].0),
                    applied_keys_prefix::<B>(
                        operations@, applied, op_index as int,
                    ),
                ensures
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    key_obeys_cmp_spec::<B::Addr>(),
                    btree_map_inv(&prepared),
                    protect_result_areas(
                        old_areas, prepared@, start_v, end_v, applied,
                    ),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> protect_op_valid(
                            old_areas,
                            operations@[i].0,
                            operations@[i].1,
                            operations@[i].2,
                            operations@[i].3,
                            start_v,
                            end_v,
                        ),
                    forall|i: int, j: int|
                        0 <= i < j < operations@.len()
                        ==> addr_to_usize(operations@[i].0)
                            < addr_to_usize(operations@[j].0),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> {
                            &&& applied.dom().contains(operations@[i].0)
                            &&& applied[operations@[i].0]
                                == (operations@[i].4, operations@[i].5)
                        },
                    applied_keys_prefix::<B>(
                        operations@, applied, operations@.len() as int,
                    ),
                decreases operations@.len() - op_index as int,
            )
        )]
        loop {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_ok());
                assert(self.view_areas() == old_areas);
                assert(operations.len() == operations@.len());
            }
            if op_index >= operations.len() {
                break;
            }
            #[cfg(verus_only)]
            proof! {
                assert(op_index < operations@.len());
            }
            let &(area_start, protect_start, protect_end, old_flags, new_flags, new_reported_flags) =
                &operations[op_index];
            let _ = old_flags;
            #[cfg(verus_only)]
            proof_decl! {
                let ghost prev_map: Map<B::Addr, MemoryArea<B>> = prepared@;
                let ghost mut cur_map: Map<B::Addr, MemoryArea<B>> = prepared@;
                let ghost prev_applied: Map<B::Addr, (B::Flags, B::Flags)> = applied;
                let ghost old_a: MemoryArea<B> = old_areas[area_start];
                let ghost sv: int = area_start_value(&old_a);
                let ghost ev: int = area_end_value(&old_a);
                let ghost psv: int = addr_to_usize(protect_start);
                let ghost pev: int = addr_to_usize(protect_end);
                let ghost mut g_has_left: bool = false;
                let ghost mut g_left_key: B::Addr = area_start;
                let ghost mut g_left_area: MemoryArea<B> = old_a;
                let ghost mut g_has_right: bool = false;
                let ghost mut g_right_key: B::Addr = area_start;
                let ghost mut g_right_area: MemoryArea<B> = old_a;
                let ghost mut g_mid_key: B::Addr = area_start;
                let ghost mut g_mid_area: MemoryArea<B> = old_a;
            }
            #[cfg(verus_only)]
            proof! {
                assert(prev_map == prepared@);
                assert(prev_applied == applied);
                assert(cur_map == prev_map);
                assert(old_a == old_areas[area_start]);
                assert(sv == area_start_value(&old_a));
                assert(ev == area_end_value(&old_a));
                assert(psv == addr_to_usize(protect_start));
                assert(pev == addr_to_usize(protect_end));
                assert(operations@[op_index as int] == (
                    area_start,
                    protect_start,
                    protect_end,
                    old_flags,
                    new_flags,
                    new_reported_flags,
                ));
                assert(protect_op_valid(
                    old_areas,
                    area_start,
                    protect_start,
                    protect_end,
                    old_flags,
                    start_v,
                    end_v,
                ));
                assert(old_areas.dom().contains(area_start));
                assert(!applied.dom().contains(area_start));
                assert(addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(key_obeys_cmp_spec::<B::Addr>());
                assert(self.view_ok());
                assert(self.view_areas() == old_areas);
                assert(areas_well_formed(old_areas));
                lemma_btree_inv_distinct_values(&self.areas);
                assert(distinct_key_values(old_areas));
                assert(protect_result_areas(
                    old_areas, prev_map, start_v, end_v, applied,
                ));
                lemma_protect_prepare_start(
                    old_areas,
                    prev_map,
                    applied,
                    start_v,
                    end_v,
                    area_start,
                    protect_start,
                    protect_end,
                    old_flags,
                );
                assert(old_flags == area_flags(&old_a));
                assert(area_overlaps_range(&old_a, start_v, end_v));
                assert(addr_to_usize(area_start)
                    == area_start_value(&old_a));
                assert(sv == addr_to_usize(area_start));
                assert(psv == protect_clip_start(&old_a, start_v));
                assert(pev == protect_clip_end(&old_a, end_v));
                assert(area_start_value(&old_a) <= psv);
                assert(psv < pev);
                assert(pev <= area_end_value(&old_a));
                assert(prev_map.dom().contains(area_start));
                assert(prev_map[area_start] == old_areas[area_start]);
                assert forall|other: B::Addr|
                    #[trigger] prev_map.dom().contains(other)
                        && other != area_start
                    implies addr_to_usize(other) < sv
                        || ev <= addr_to_usize(other)
                by {};
            }
            let original_opt = self.areas.get(&area_start);
            #[cfg(verus_only)]
            proof! {
                assert(btree_map_get_ensures(
                    &self.areas,
                    &area_start,
                    original_opt,
                ));
            }
            let Some(original) = original_opt else {
                #[cfg(verus_only)]
                proof! {
                    lemma_protect_get_area(&self.areas, area_start, original_opt);
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                lemma_protect_get_area(&self.areas, area_start, original_opt);
                assert(*original == old_areas[area_start]);
                assert(area_valid(&old_areas[area_start]));
                assert(addr_to_usize(protect_start)
                    < addr_to_usize(protect_end));
            }
            let protect_size = protect_end.sub_addr(protect_start);
            #[cfg(verus_only)]
            proof! {
                assert(protect_size as int == pev - psv);
                assert(area_start_value(&old_areas[area_start])
                    <= addr_to_usize(protect_start));
                assert(addr_to_usize(protect_start) + protect_size as int
                    <= area_end_value(&old_areas[area_start]));
                lemma_protect_area_subrange(
                    &old_areas[area_start],
                    protect_start,
                    protect_size,
                );
                assert(area_subrange(
                    &old_areas[area_start],
                    protect_start,
                    protect_size,
                ));
            }
            if !original.backend().validate_protect(
                protect_start,
                protect_size,
                new_flags,
                page_table,
            ) {
                #[cfg(verus_only)]
                proof! {
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(final(self).view_ok());
                    assert forall|x: int| final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x) by {};
                }
                return Err(MappingError::BadState);
            }
            #[cfg(verus_only)]
            proof! {
                assert(prepared@ == prev_map);
                assert(btree_map_inv(&prepared));
                assert(prepared@.dom().contains(area_start));
                assert forall|other: B::Addr|
                    prepared@.dom().contains(other)
                        && other.cmp_spec(&area_start)
                            == core::cmp::Ordering::Equal
                    implies other == area_start
                by {
                    if other != area_start {
                        assert(false);
                    }
                };
            }
            let removed = remove_area_map_entry(&mut prepared, area_start);
            let Some(mut middle) = removed else {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                assert(prepared@ == prev_map.remove(area_start));
                assert(btree_map_inv(&prepared));
                assert(middle == old_areas[area_start]);
                assert(middle == old_a);
                assert(area_valid(&middle));
                assert(area_start_value(&middle) == sv);
                assert(area_end_value(&middle) == ev);
                assert(area_flags(&middle) == area_flags(&old_a));
                assert(area_reported_flags(&middle)
                    == area_reported_flags(&old_a));
                assert(area_max_flags(&middle) == area_max_flags(&old_a));
                cur_map = prev_map.remove(area_start);
                assert(prepared@ == cur_map);
                assert forall|other: B::Addr|
                    #[trigger] prepared@.dom().contains(other)
                    implies addr_to_usize(other) < sv
                        || ev <= addr_to_usize(other)
                by {
                    assert(prev_map.dom().contains(other));
                    assert(other != area_start);
                    assert(addr_to_usize(other) < sv
                        || ev <= addr_to_usize(other));
                };
            }
            let need_left = area_start < protect_start;
            #[cfg(verus_only)]
            proof! {
                assert(addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(addr_ordering_consistent::<B::Addr>());
                lemma_addr_lt_matches(area_start, protect_start);
                assert(need_left <==> ordering_is_lt(
                    area_start.partial_cmp_spec(&protect_start),
                ));
                assert(need_left <==> sv < psv);
            }
            if need_left {
                #[cfg(verus_only)]
                proof! {
                    assert(area_valid(&middle));
                    assert(area_start_value(&middle)
                        < addr_to_usize(protect_start));
                    assert(addr_to_usize(protect_start)
                        < area_end_value(&middle));
                }
                let split_left = middle.split(protect_start);
                let right = match split_left {
                    Ok(Some(right)) => right,
                    Ok(None) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(area_start_value(&middle)
                                < addr_to_usize(protect_start));
                            assert(addr_to_usize(protect_start)
                                < area_end_value(&middle));
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                    Err(err) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(err == MappingError::BadState);
                            assert(final(self).view_areas()
                                == old(self).view_areas());
                            assert(final(self).view_ok());
                            assert forall|x: int|
                                final(self).view_gap_free(x)
                                    <==> old(self).view_gap_free(x) by {};
                        }
                        return Err(err);
                    }
                };
                #[cfg(verus_only)]
                proof! {
                    assert(area_start_value(&middle) == sv);
                    assert(area_end_value(&middle) == psv);
                    assert(area_flags(&middle) == area_flags(&old_a));
                    assert(area_reported_flags(&middle)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&middle) == area_max_flags(&old_a));
                    assert(area_start_value(&right) == psv);
                    assert(area_end_value(&right) == ev);
                    assert(area_flags(&right) == area_flags(&old_a));
                    assert(area_reported_flags(&right)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&right) == area_max_flags(&old_a));
                    assert(area_valid(&middle));
                    assert(area_valid(&right));
                    g_has_left = true;
                    g_left_key = area_start;
                    g_left_area = middle;
                    assert(g_has_left == need_left);
                    assert(g_left_key == area_start);
                    assert(g_left_area == middle);
                    assert(prepared@ == cur_map);
                    assert(addr_to_usize(area_start) == sv);
                    assert forall|other: B::Addr|
                        prepared@.dom().contains(other)
                        implies addr_to_usize(other) != sv
                    by {
                        assert(addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other));
                    };
                    lemma_protect_no_cmp_equal_for_numeric::<B>(
                        prepared@, area_start, sv,
                    );
                }
                let inserted_left = insert_area_map_entry(&mut prepared, area_start, middle);
                let _ = &inserted_left;
                #[cfg(verus_only)]
                proof! {
                    assert(inserted_left is None);
                    assert(prepared@ == cur_map.insert(area_start, g_left_area));
                    assert(btree_map_inv(&prepared));
                    cur_map = cur_map.insert(area_start, g_left_area);
                    assert(prepared@ == cur_map);
                    assert forall|other: B::Addr|
                        #[trigger] prepared@.dom().contains(other)
                        implies addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                            || (g_has_left && other == g_left_key)
                    by {
                        if other == area_start {
                            assert(g_has_left && other == g_left_key);
                        } else {
                            assert(prev_map.dom().contains(other));
                            assert(other != area_start);
                            assert(addr_to_usize(other) < sv
                                || ev <= addr_to_usize(other));
                        }
                    };
                }
                middle = right;
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert(sv == psv);
                    assert(!(sv < psv));
                    assert(area_start_value(&middle) == psv);
                    assert(area_end_value(&middle) == ev);
                    assert(area_flags(&middle) == area_flags(&old_a));
                    assert(area_reported_flags(&middle)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&middle) == area_max_flags(&old_a));
                    assert(g_has_left == false);
                    assert(!g_has_left);
                    assert(g_has_left == need_left);
                    assert(cur_map == prev_map.remove(area_start));
                    assert forall|other: B::Addr|
                        #[trigger] prepared@.dom().contains(other)
                        implies addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                            || (g_has_left && other == g_left_key)
                    by {
                        assert(addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other));
                    };
                }
            }
            let middle_end = middle.end();
            let need_right = protect_end < middle_end;
            #[cfg(verus_only)]
            proof! {
                assert(middle_end == crate::area_end(&middle));
                assert(area_start_value(&middle) == psv);
                assert(area_end_value(&middle) == ev);
                assert(addr_to_usize(protect_end) == pev);
                assert(addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(addr_ordering_consistent::<B::Addr>());
                lemma_addr_lt_matches(protect_end, middle_end);
                assert(need_right <==> ordering_is_lt(
                    protect_end.partial_cmp_spec(&middle_end),
                ));
                assert(need_right <==> pev < ev);
            }
            if need_right {
                #[cfg(verus_only)]
                proof! {
                    assert(area_valid(&middle));
                    assert(area_start_value(&middle)
                        < addr_to_usize(protect_end));
                    assert(addr_to_usize(protect_end)
                        < area_end_value(&middle));
                }
                let split_right = middle.split(protect_end);
                let right_part = match split_right {
                    Ok(Some(right_part)) => right_part,
                    Ok(None) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(area_start_value(&middle)
                                < addr_to_usize(protect_end));
                            assert(addr_to_usize(protect_end)
                                < area_end_value(&middle));
                            assert(false);
                        }
                        return Err(MappingError::BadState);
                    }
                    Err(err) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(err == MappingError::BadState);
                            assert(final(self).view_areas()
                                == old(self).view_areas());
                            assert(final(self).view_ok());
                            assert forall|x: int|
                                final(self).view_gap_free(x)
                                    <==> old(self).view_gap_free(x) by {};
                        }
                        return Err(err);
                    }
                };
                #[cfg(verus_only)]
                proof! {
                    assert(area_start_value(&middle) == psv);
                    assert(area_end_value(&middle) == pev);
                    assert(area_flags(&middle) == area_flags(&old_a));
                    assert(area_reported_flags(&middle)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&middle) == area_max_flags(&old_a));
                    assert(area_start_value(&right_part) == pev);
                    assert(area_end_value(&right_part) == ev);
                    assert(area_flags(&right_part) == area_flags(&old_a));
                    assert(area_reported_flags(&right_part)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&right_part)
                        == area_max_flags(&old_a));
                    assert(area_valid(&middle));
                    assert(area_valid(&right_part));
                }
                let right_key = right_part.start();
                #[cfg(verus_only)]
                proof! {
                    assert(right_key == crate::area_start(&right_part));
                    assert(addr_to_usize(right_key) == pev);
                    g_has_right = true;
                    g_right_key = right_key;
                    g_right_area = right_part;
                    assert(g_has_right == need_right);
                    assert(g_right_key == right_key);
                    assert(g_right_area == right_part);
                    assert(prepared@ == cur_map);
                    assert(sv <= psv);
                    assert(psv < pev);
                    assert(sv < pev);
                    assert(pev < ev);
                    assert(addr_to_usize(right_key) == pev);
                    assert forall|other: B::Addr|
                        prepared@.dom().contains(other)
                        implies addr_to_usize(other) != pev
                    by {
                        assert(addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                            || (g_has_left && other == g_left_key));
                        if addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                        {
                            assert(addr_to_usize(other) != pev);
                        } else {
                            assert(g_has_left);
                            assert(other == area_start);
                            assert(addr_to_usize(other) == sv);
                            assert(addr_to_usize(other) != pev);
                        }
                    };
                    lemma_protect_no_cmp_equal_for_numeric::<B>(
                        prepared@, right_key, pev,
                    );
                }
                let inserted_right = insert_area_map_entry(&mut prepared, right_key, right_part);
                let _ = &inserted_right;
                #[cfg(verus_only)]
                proof! {
                    assert(inserted_right is None);
                    assert(prepared@ == cur_map.insert(
                        right_key, g_right_area,
                    ));
                    assert(btree_map_inv(&prepared));
                    cur_map = cur_map.insert(right_key, g_right_area);
                    assert(prepared@ == cur_map);
                    assert forall|other: B::Addr|
                        #[trigger] prepared@.dom().contains(other)
                        implies addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                            || (g_has_left && other == g_left_key)
                            || (g_has_right && other == g_right_key)
                    by {
                        if other == right_key {
                            assert(g_has_right);
                            assert(other == g_right_key);
                            assert(addr_to_usize(other) == pev);
                            assert(addr_to_usize(other) < sv
                                || ev <= addr_to_usize(other)
                                || (g_has_left && other == g_left_key)
                                || (g_has_right && other == g_right_key));
                        } else {
                            assert(cur_map.dom().contains(other));
                            assert(addr_to_usize(other) < sv
                                || ev <= addr_to_usize(other)
                                || (g_has_left && other == g_left_key));
                        }
                    };
                }
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert(pev == ev);
                    assert(g_has_right == false);
                    assert(!g_has_right);
                    assert(g_has_right == need_right);
                    assert(area_start_value(&middle) == psv);
                    assert(area_end_value(&middle) == pev);
                    assert(area_flags(&middle) == area_flags(&old_a));
                    assert(area_reported_flags(&middle)
                        == area_reported_flags(&old_a));
                    assert(area_max_flags(&middle) == area_max_flags(&old_a));
                    assert(prepared@ == cur_map);
                    assert forall|other: B::Addr|
                        #[trigger] prepared@.dom().contains(other)
                        implies addr_to_usize(other) < sv
                            || ev <= addr_to_usize(other)
                            || (g_has_left && other == g_left_key)
                            || (g_has_right && other == g_right_key)
                    by {};
                }
            }
            middle.set_flags_with_reported_flags(new_flags, new_reported_flags);
            let middle_key = middle.start();
            #[cfg(verus_only)]
            proof! {
                assert(addr_laws::<B::Addr>());
                assert(area_start_value(&middle) == psv);
                assert(area_end_value(&middle) == pev);
                assert(area_flags(&middle) == new_flags);
                assert(area_reported_flags(&middle) == new_reported_flags);
                assert(area_max_flags(&middle) == area_max_flags(&old_a));
                assert(middle_key == crate::area_start(&middle));
                assert(addr_to_usize(middle_key) == psv);
                g_mid_key = middle_key;
                g_mid_area = middle;
                assert(g_mid_key == middle_key);
                assert(g_mid_area == middle);
                assert(prepared@ == cur_map);
                assert(sv <= psv);
                assert(psv < pev);
                assert(pev <= ev);
                assert(area_start_value(&old_a) == sv);
                assert(area_end_value(&old_a) == ev);
                assert forall|other: B::Addr|
                    prepared@.dom().contains(other)
                    implies addr_to_usize(other) != psv
                by {
                    if addr_to_usize(other) < sv
                        || ev <= addr_to_usize(other)
                    {
                        assert(addr_to_usize(other) != psv);
                    } else if g_has_left && other == g_left_key {
                        assert(addr_to_usize(other) == sv);
                        assert(sv < psv);
                        assert(addr_to_usize(other) != psv);
                    } else {
                        assert(g_has_right && other == g_right_key);
                        assert(addr_to_usize(other) == pev);
                        assert(psv < pev);
                        assert(addr_to_usize(other) != psv);
                    }
                };
                lemma_protect_no_cmp_equal_for_numeric::<B>(
                    prepared@, middle_key, psv,
                );
            }
            let inserted_mid = insert_area_map_entry(&mut prepared, middle_key, middle);
            let _ = &inserted_mid;
            #[cfg(verus_only)]
            proof! {
                assert(inserted_mid is None);
                assert(btree_map_inv(&prepared));
                assert(prepared@ == cur_map.insert(
                    middle_key, g_mid_area,
                ));
                cur_map = cur_map.insert(middle_key, g_mid_area);
                assert(prepared@ == cur_map);
                assert(prepared@ == protect_apply_map(
                    prev_map,
                    area_start,
                    g_has_left,
                    g_left_key,
                    g_left_area,
                    g_has_right,
                    g_right_key,
                    g_right_area,
                    g_mid_key,
                    g_mid_area,
                ));
                assert(g_has_left == need_left);
                assert(g_has_right == need_right);
                assert(g_left_key == area_start || !g_has_left);
                assert(addr_to_usize(g_left_key) == sv || !g_has_left);
                assert(addr_to_usize(g_mid_key) == psv);
                assert(addr_to_usize(g_right_key) == pev || !g_has_right);
                assert(area_start_value(&g_left_area) == sv
                    || !g_has_left);
                assert(area_end_value(&g_left_area) == psv
                    || !g_has_left);
                assert(area_flags(&g_left_area) == area_flags(&old_a)
                    || !g_has_left);
                assert(area_reported_flags(&g_left_area)
                    == area_reported_flags(&old_a) || !g_has_left);
                assert(area_max_flags(&g_left_area)
                    == area_max_flags(&old_a) || !g_has_left);
                assert(area_start_value(&g_mid_area) == psv);
                assert(area_end_value(&g_mid_area) == pev);
                assert(area_flags(&g_mid_area) == new_flags);
                assert(area_reported_flags(&g_mid_area)
                    == new_reported_flags);
                assert(area_max_flags(&g_mid_area)
                    == area_max_flags(&old_a));
                assert(area_start_value(&g_right_area) == pev
                    || !g_has_right);
                assert(area_end_value(&g_right_area) == ev
                    || !g_has_right);
                assert(area_flags(&g_right_area) == area_flags(&old_a)
                    || !g_has_right);
                assert(area_reported_flags(&g_right_area)
                    == area_reported_flags(&old_a) || !g_has_right);
                assert(area_max_flags(&g_right_area)
                    == area_max_flags(&old_a) || !g_has_right);
                lemma_protect_apply_update_ready(
                    old_areas,
                    prev_map,
                    prepared@,
                    start_v,
                    end_v,
                    applied,
                    area_start,
                    new_flags,
                    new_reported_flags,
                    g_has_left,
                    g_left_key,
                    g_left_area,
                    g_has_right,
                    g_right_key,
                    g_right_area,
                    g_mid_key,
                    g_mid_area,
                );
                let next_updates = prev_applied.insert(
                    area_start,
                    (new_flags, new_reported_flags),
                );
                assert(protect_result_areas(
                    old_areas,
                    prepared@,
                    start_v,
                    end_v,
                    next_updates,
                ));
                applied = next_updates;
                assert(applied == prev_applied.insert(
                    area_start,
                    (new_flags, new_reported_flags),
                ));
                lemma_applied_keys_prefix_step::<B>(
                    operations@,
                    prev_applied,
                    applied,
                    op_index as int,
                    area_start,
                    new_flags,
                    new_reported_flags,
                );
                assert(operations@[op_index as int].0 == area_start);
                assert(operations@[op_index as int].4 == new_flags);
                assert(operations@[op_index as int].5 == new_reported_flags);
                let ghost ops_seq: Seq<(
                    B::Addr,
                    B::Addr,
                    B::Addr,
                    B::Flags,
                    B::Flags,
                    B::Flags,
                )> = operations@;
                lemma_protect_applied_update::<B>(
                    prev_applied,
                    applied,
                    ops_seq,
                    op_index as int,
                    area_start,
                    new_flags,
                    new_reported_flags,
                );
            }
            op_index += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(self.view_areas() == old_areas);
            assert(protect_result_areas(
                old_areas, prepared@, start_v, end_v, applied,
            ));
            assert(btree_map_inv(&prepared));
            assert(btree_map_inv(&self.areas));
            assert(addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            lemma_btree_inv_distinct_values(&self.areas);
            assert(distinct_key_values(old_areas));
            lemma_btree_inv_distinct_values(&prepared);
            assert(distinct_key_values(prepared@));
            assert(areas_well_formed(old_areas));
            lemma_protect_result_well_formed(
                old_areas,
                prepared@,
                start_v,
                end_v,
                applied,
            );
            assert(areas_well_formed(prepared@));
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_areas() == old_areas);
            assert(areas_well_formed(old_areas));
            assert(protect_traversal_ok(self.view_areas(), visited, next));
            assert(protect_callback_map_ok(
                old_areas,
                callbacks,
                start_v,
                end_v,
                update_flags,
            ));
            assert(protect_callbacks_cover_visited::<B>(
                old_areas,
                callbacks,
                visited,
                start_v,
                end_v,
            ));
            assert(protect_ops_callbacks_link::<B>(operations@, callbacks));
            assert(protect_callbacks_some_in_ops::<B>(operations@, callbacks));
            lemma_visited_covers_overlaps::<B>(
                old_areas,
                visited,
                next,
                stopped_at_end,
                start_v,
                end_v,
            );
            assert(protect_callbacks_cover_all::<B>(
                old_areas,
                callbacks,
                start_v,
                end_v,
            )) by {};
            assert forall|i: int| 0 <= i < operations@.len()
                implies {
                    &&& applied.dom().contains(operations@[i].0)
                    &&& applied[operations@[i].0]
                        == (operations@[i].4, operations@[i].5)
                }
            by {};
            assert(applied_keys_prefix::<B>(
                operations@,
                applied,
                operations@.len() as int,
            ));
        }
        let mut index: usize = 0;
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    checked_add_matches(start, size, Some(end)),
                    addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    key_obeys_cmp_spec::<B::Addr>(),
                    btree_map_inv(&self.areas),
                    btree_map_inv(&prepared),
                    areas_well_formed(prepared@),
                    protect_result_areas(
                        old_areas, prepared@, start_v, end_v, applied,
                    ),
                    index <= operations@.len(),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> protect_op_valid(
                            old_areas,
                            operations@[i].0,
                            operations@[i].1,
                            operations@[i].2,
                            operations@[i].3,
                            start_v,
                            end_v,
                        ),
                    forall|i: int, j: int|
                        0 <= i < j < operations@.len()
                        ==> addr_to_usize(operations@[i].0)
                            < addr_to_usize(operations@[j].0),
                    protect_callback_map_ok(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                        update_flags,
                    ),
                    protect_callbacks_cover_all::<B>(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                    ),
                    protect_ops_callbacks_link::<B>(operations@, callbacks),
                    protect_callbacks_some_in_ops::<B>(operations@, callbacks),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> {
                            &&& applied.dom().contains(operations@[i].0)
                            &&& applied[operations@[i].0]
                                == (operations@[i].4, operations@[i].5)
                        },
                    applied_keys_prefix::<B>(
                        operations@,
                        applied,
                        operations@.len() as int,
                    ),
                ensures
                    self.view_ok(),
                    self.view_areas() == old_areas,
                    start_v == addr_to_usize(start),
                    end_v == addr_to_usize(end),
                    checked_add_matches(start, size, Some(end)),
                    addr_laws::<B::Addr>(),
                    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                    key_obeys_cmp_spec::<B::Addr>(),
                    btree_map_inv(&self.areas),
                    btree_map_inv(&prepared),
                    areas_well_formed(prepared@),
                    protect_result_areas(
                        old_areas, prepared@, start_v, end_v, applied,
                    ),
                    protect_callback_map_ok(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                        update_flags,
                    ),
                    protect_callbacks_cover_all::<B>(
                        old_areas,
                        callbacks,
                        start_v,
                        end_v,
                    ),
                    protect_ops_callbacks_link::<B>(operations@, callbacks),
                    protect_callbacks_some_in_ops::<B>(operations@, callbacks),
                    forall|i: int| 0 <= i < operations@.len()
                        ==> {
                            &&& applied.dom().contains(operations@[i].0)
                            &&& applied[operations@[i].0]
                                == (operations@[i].4, operations@[i].5)
                        },
                    applied_keys_prefix::<B>(
                        operations@,
                        applied,
                        operations@.len() as int,
                    ),
                decreases operations@.len() - index as int,
            )
        )]
        loop {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_ok());
                assert(self.view_areas() == old_areas);
                assert(operations.len() == operations@.len());
            }
            if index >= operations.len() {
                break;
            }
            #[cfg(verus_only)]
            proof! {
                assert(index < operations@.len());
            }
            let &(area_start, protect_start, protect_end, old_flags, new_flags, new_reported_flags) =
                &operations[index];
            let _ = (old_flags, new_reported_flags);
            #[cfg(verus_only)]
            proof! {
                assert(operations@[index as int] == (
                    area_start,
                    protect_start,
                    protect_end,
                    old_flags,
                    new_flags,
                    new_reported_flags,
                ));
                assert(protect_op_valid(
                    old_areas,
                    area_start,
                    protect_start,
                    protect_end,
                    old_flags,
                    start_v,
                    end_v,
                ));
                assert(old_areas.dom().contains(area_start));
                assert(addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(key_obeys_cmp_spec::<B::Addr>());
                assert(btree_map_inv(&self.areas));
                assert(areas_well_formed(old_areas));
                assert(area_valid(&old_areas[area_start]));
                assert(addr_to_usize(protect_start)
                    < addr_to_usize(protect_end));
            }
            let area_opt = self.areas.get(&area_start);
            #[cfg(verus_only)]
            proof! {
                assert(btree_map_get_ensures(&self.areas, &area_start, area_opt));
            }
            let Some(area) = area_opt else {
                #[cfg(verus_only)]
                proof! {
                    lemma_protect_get_area(&self.areas, area_start, area_opt);
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                lemma_protect_get_area(&self.areas, area_start, area_opt);
                assert(*area == old_areas[area_start]);
                assert(area_valid(area));
            }
            let protect_size = protect_end.sub_addr(protect_start);
            #[cfg(verus_only)]
            proof! {
                assert(protect_size as int
                    == addr_to_usize(protect_end)
                        - addr_to_usize(protect_start));
                assert(area_subrange(
                    &old_areas[area_start],
                    protect_start,
                    protect_size,
                ));
            }
            let result =
                area.protect_range(protect_start, protect_size, new_flags, context, page_table);
            if let Err(error) = result {
                #[cfg(verus_only)]
                proof! {
                    assert(error == MappingError::BadState);
                }
                let mut restored = true;
                let mut rollback_index: usize = index + 1;
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost mut rollback_attempts: int = 0;
                    let ghost mut rollback_failures: int = 0;
                    let ghost mut rollback_trace: Seq<(B::Addr, int, int, bool)>
                        = Seq::empty();
                }
                #[cfg(verus_only)]
                proof! {
                    assert(rollback_attempts + rollback_index as int
                        == index as int + 1);
                    assert(restored <==> rollback_failures == 0);
                    assert(rollback_trace.len() == 0);
                    assert(rollback_failures == 0 ==> forall|i: int|
                        0 <= i < rollback_trace.len() ==> rollback_trace[i].3);
                    assert(rollback_failures > 0 ==> exists|i: int|
                        0 <= i < rollback_trace.len() && !rollback_trace[i].3);
                }
                #[cfg_attr(
                    verus_only,
                    verus_spec(
                        invariant
                            rollback_index <= index + 1,
                            rollback_attempts + rollback_index as int
                                == index as int + 1,
                            rollback_attempts >= 0,
                            rollback_failures >= 0,
                            restored <==> rollback_failures == 0,
                            rollback_trace.len() == rollback_attempts,
                            forall|i: int| #![trigger rollback_trace[i]]
                                0 <= i < rollback_trace.len() ==> {
                                let event = rollback_trace[i];
                                &&& old_areas.dom().contains(event.0)
                                &&& area_overlaps_range(
                                    &old_areas[event.0], start_v, end_v,
                                )
                                &&& event.1 < event.2
                            },
                            rollback_failures == 0 ==> forall|i: int|
                                0 <= i < rollback_trace.len()
                                    ==> rollback_trace[i].3,
                            rollback_failures > 0 ==> exists|i: int|
                                0 <= i < rollback_trace.len()
                                    && !rollback_trace[i].3,
                            self.view_ok(),
                            self.view_areas() == old_areas,
                            addr_laws::<B::Addr>(),
                            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                            key_obeys_cmp_spec::<B::Addr>(),
                            btree_map_inv(&self.areas),
                            index < operations@.len(),
                            rollback_index <= operations@.len(),
                            forall|i: int| 0 <= i < operations@.len()
                                ==> protect_op_valid(
                                    old_areas,
                                    operations@[i].0,
                                    operations@[i].1,
                                    operations@[i].2,
                                    operations@[i].3,
                                    start_v,
                                    end_v,
                                ),
                        ensures
                            rollback_index == 0,
                            rollback_attempts == index as int + 1,
                            rollback_failures >= 0,
                            restored <==> rollback_failures == 0,
                            rollback_trace.len() == rollback_attempts,
                            forall|i: int| #![trigger rollback_trace[i]]
                                0 <= i < rollback_trace.len() ==> {
                                let event = rollback_trace[i];
                                &&& old_areas.dom().contains(event.0)
                                &&& area_overlaps_range(
                                    &old_areas[event.0], start_v, end_v,
                                )
                                &&& event.1 < event.2
                            },
                            rollback_failures == 0 ==> forall|i: int|
                                0 <= i < rollback_trace.len()
                                    ==> rollback_trace[i].3,
                            rollback_failures > 0 ==> exists|i: int|
                                0 <= i < rollback_trace.len()
                                    && !rollback_trace[i].3,
                        decreases rollback_index as int,
                    )
                )]
                loop {
                    if rollback_index == 0 {
                        break;
                    }
                    rollback_index -= 1;
                    let &(
                        rollback_area_start,
                        rollback_start,
                        rollback_end,
                        rollback_old_flags,
                        ..,
                    ) = &operations[rollback_index];
                    #[cfg(verus_only)]
                    proof! {
                        assert(rollback_index < operations@.len());
                        assert(protect_op_valid(
                            old_areas,
                            rollback_area_start,
                            rollback_start,
                            rollback_end,
                            rollback_old_flags,
                            start_v,
                            end_v,
                        ));
                        assert(old_areas.dom().contains(rollback_area_start));
                        assert(self.view_areas().dom().contains(
                            rollback_area_start,
                        ));
                        assert(area_valid(&old_areas[rollback_area_start]));
                        assert(addr_to_usize(rollback_start)
                            < addr_to_usize(rollback_end));
                    }
                    let rollback_opt = self.areas.get(&rollback_area_start);
                    #[cfg(verus_only)]
                    proof! {
                        assert(btree_map_get_ensures(
                            &self.areas,
                            &rollback_area_start,
                            rollback_opt,
                        ));
                    }
                    let rollback_size = rollback_end.sub_addr(rollback_start);
                    #[cfg(verus_only)]
                    proof! {
                        assert(rollback_size as int
                            == addr_to_usize(rollback_end)
                                - addr_to_usize(rollback_start));
                        assert(area_subrange(
                            &old_areas[rollback_area_start],
                            rollback_start,
                            rollback_size,
                        ));
                    }
                    let rollback_result = match rollback_opt {
                        Some(rollback_area) => {
                            #[cfg(verus_only)]
                            proof! {
                                lemma_protect_get_area(
                                    &self.areas,
                                    rollback_area_start,
                                    rollback_opt,
                                );
                                assert(*rollback_area
                                    == old_areas[rollback_area_start]);
                                assert(area_valid(rollback_area));
                            }
                            rollback_area.protect_range(
                                rollback_start,
                                rollback_size,
                                rollback_old_flags,
                                context,
                                page_table,
                            )
                        }
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                lemma_protect_get_area(
                                    &self.areas,
                                    rollback_area_start,
                                    rollback_opt,
                                );
                                assert(false);
                            }
                            Err(MappingError::BadState)
                        }
                    };
                    let rollback_ok = rollback_result.is_ok();
                    let before_restored = restored;
                    restored = before_restored && rollback_ok;
                    #[cfg(verus_only)]
                    proof! {
                        let ghost prev_trace = rollback_trace;
                        let ghost prev_len: int = prev_trace.len() as int;
                        let ghost event = (
                            rollback_area_start,
                            addr_to_usize(rollback_start),
                            addr_to_usize(rollback_end),
                            rollback_ok,
                        );
                        assert(old_areas.dom().contains(rollback_area_start));
                        assert(area_overlaps_range(
                            &old_areas[rollback_area_start], start_v, end_v,
                        ));
                        assert(event.1 < event.2);
                        rollback_trace = prev_trace.push(event);
                        assert(rollback_trace.len() == prev_trace.len() + 1);
                        assert(rollback_trace.len() as int == prev_len + 1);
                        assert(rollback_trace[prev_len] == event);
                        assert forall|i: int|
                            #![trigger rollback_trace[i]]
                            0 <= i < rollback_trace.len() implies {
                                let ev = rollback_trace[i];
                                &&& old_areas.dom().contains(ev.0)
                                &&& area_overlaps_range(
                                    &old_areas[ev.0], start_v, end_v,
                                )
                                &&& ev.1 < ev.2
                            }
                        by {
                            assert(0 <= i && i < rollback_trace.len());
                            assert(rollback_trace.len() as int == prev_len + 1);
                            if i < prev_len {
                                assert(rollback_trace[i] == prev_trace[i]);
                            } else {
                                assert(i >= prev_len);
                                assert(i < prev_len + 1);
                                assert(i == prev_len);
                            }
                        };
                        rollback_attempts = rollback_attempts + 1;
                        if rollback_ok {
                            assert(restored == before_restored);
                            assert(restored <==> rollback_failures == 0) by {
                                if restored {
                                    assert(rollback_failures == 0);
                                } else {
                                    assert(rollback_failures > 0);
                                }
                            };
                            if rollback_failures == 0 {
                                assert forall|i: int|
                                    #![trigger rollback_trace[i]]
                                    0 <= i < rollback_trace.len()
                                    implies rollback_trace[i].3
                                by {
                                    if i < prev_len {
                                        assert(prev_trace[i].3);
                                    } else {
                                        assert(i == prev_len);
                                    }
                                };
                            } else {
                                let ghost i = choose|i: int|
                                    0 <= i < prev_len && !prev_trace[i].3;
                                assert(0 <= i < rollback_trace.len()
                                    && !rollback_trace[i].3);
                                assert(exists|j: int|
                                    0 <= j < rollback_trace.len()
                                        && !rollback_trace[j].3);
                            }
                        } else {
                            rollback_failures = rollback_failures + 1;
                            assert(!restored);
                            assert(rollback_failures > 0);
                            assert(0 <= prev_len < rollback_trace.len()
                                && !rollback_trace[prev_len].3);
                            assert(exists|i: int|
                                0 <= i < rollback_trace.len()
                                    && !rollback_trace[i].3);
                        };
                        assert(restored <==> rollback_failures == 0);
                        assert(rollback_attempts + rollback_index as int
                            == index as int + 1);
                    }
                }
                let result_error = if restored {
                    error
                } else {
                    MappingError::NeedsRepair
                };
                #[cfg(verus_only)]
                proof! {
                    assert(rollback_index == 0);
                    assert(rollback_attempts == index as int + 1);
                    assert(restored <==> rollback_failures == 0);
                    assert(result_error == MappingError::BadState <==> restored);
                    assert(result_error == MappingError::NeedsRepair <==> !restored);
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(final(self).view_ok());
                    assert forall|x: int| final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x) by {};
                    if !restored {
                        assert(exists|i: int|
                            0 <= i < rollback_trace.len()
                                && !rollback_trace[i].3);
                        assert(protect_rollback_trace_ok::<B>(
                            old_areas,
                            rollback_trace,
                            start_v,
                            end_v,
                        )) by {
                            assert forall|i: int|
                                #![trigger rollback_trace[i]]
                                0 <= i < rollback_trace.len()
                                implies {
                                    let ev = rollback_trace[i];
                                    &&& old_areas.dom().contains(ev.0)
                                    &&& area_overlaps_range(
                                        &old_areas[ev.0], start_v, end_v,
                                    )
                                    &&& ev.1 < ev.2
                                }
                            by {};
                        };
                        assert(exists|trace: Seq<(B::Addr, int, int, bool)>|
                            #[trigger] protect_rollback_trace_ok::<B>(
                                old_areas,
                                trace,
                                start_v,
                                end_v,
                            )
                            && exists|i: int|
                                0 <= i < trace.len() && !trace[i].3);
                        assert(start_v == addr_to_usize(start));
                        assert(end_v == addr_to_usize(end));
                        assert(checked_add_matches(start, size, Some(end)));
                        assert(exists|end_addr: B::Addr,
                            trace: Seq<(B::Addr, int, int, bool)>| {
                            &&& checked_add_matches(start, size, Some(end_addr))
                            &&& #[trigger] protect_rollback_trace_ok::<B>(
                                old_areas,
                                trace,
                                addr_to_usize(start),
                                addr_to_usize(end_addr),
                            )
                            &&& exists|i: int|
                                0 <= i < trace.len() && !trace[i].3
                        });
                    }
                }
                return Err(result_error);
            }
            index += 1;
        }
        self.areas = prepared;
        #[cfg(verus_only)]
        proof! {
            assert(addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            assert(btree_map_inv(&self.areas));
            assert(areas_well_formed(self.view_areas()));
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert(checked_add_matches(start, size, Some(end)));
            assert(protect_result_areas(
                old_areas,
                self.view_areas(),
                start_v,
                end_v,
                applied,
            ));
            lemma_protect_result_coverage(
                old_areas,
                self.view_areas(),
                start_v,
                end_v,
                applied,
            );
            assert forall|x: int|
                0 <= x && x < usize::MAX as int
                implies (
                    self.view_gap_free(x)
                        <==> !areas_cover(self.view_areas(), x)
                )
            by {
                assert(old(self).view_ok());
                assert(self.view_gap_free(x)
                    <==> old(self).view_gap_free(x));
                assert(areas_cover(self.view_areas(), x)
                    <==> areas_cover(old_areas, x));
            };
            assert(final(self).view_ok());
            assert(protect_ok_relation(
                old(self).view_areas(),
                final(self).view_areas(),
                start,
                size,
            ));
            lemma_protect_callback_final::<B, _>(
                old_areas,
                start_v,
                end_v,
                update_flags,
                callbacks,
                operations@,
                applied,
            );
            assert(protect_callback_relation(
                old_areas,
                self.view_areas(),
                start,
                size,
                update_flags,
            ));
            assert forall|x: int|
                final(self).view_gap_free(x)
                    <==> old(self).view_gap_free(x)
            by {};
        }
        Ok(())
    }
}
