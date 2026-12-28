use alloc::collections::BTreeMap;

use super::*;

#[cfg(verus_only)]
verus! {
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use crate::area_valid;
use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::set::Set;
use vstd::std_specs::btree::{btree_map_inv, btree_map_wf};
use vstd::std_specs::cmp::{OrdSpec, PartialEqSpec, PartialOrdSpec};

/// Numeric range containment between two areas.
pub open spec fn metadata_area_contains<B: MappingBackend>(
    container: &MemoryArea<B>,
    contained: &MemoryArea<B>,
) -> bool {
    area_start_value(container) <= area_start_value(contained)
        && area_end_value(contained) <= area_end_value(container)
}

/// Whether some published area contains the supplied replacement range.
pub open spec fn metadata_areas_contain<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    area: &MemoryArea<B>,
) -> bool {
    exists|key: B::Addr| #[trigger] areas.dom().contains(key)
        && metadata_area_contains(&areas[key], area)
}

/// Preconditions for the in-place metadata replacement step.
pub open spec fn metadata_replacement_required<B: MappingBackend>(
    areas: Map<B::Addr, MemoryArea<B>>,
    area: &MemoryArea<B>,
    old_start: B::Addr,
) -> bool {
    &&& areas.dom().contains(old_start)
    &&& metadata_area_contains(&areas[old_start], area)
    &&& area_start_value(area) < area_end_value(area)
}

/// `obeys_cmp` also gives reflexivity and symmetry of equality in the
/// ordering specification.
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
        ax_memory_addr::verification::addr_ordering_consistent::<A>(),
        ax_memory_addr::verification::addr_to_usize(a)
            == ax_memory_addr::verification::addr_to_usize(b),
    ensures
        a.cmp_spec(&b) == core::cmp::Ordering::Equal,
{
    match a.cmp_spec(&b) {
        core::cmp::Ordering::Less => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                < ax_memory_addr::verification::addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Greater => {
            assert(ax_memory_addr::verification::addr_to_usize(a)
                > ax_memory_addr::verification::addr_to_usize(b));
            assert(false);
        },
        core::cmp::Ordering::Equal => {},
    }
}

proof fn lemma_expected_key_in_before<B: MappingBackend>(
    before_dom: Set<B::Addr>,
    after_dom: Set<B::Addr>,
    old_start: B::Addr,
    start_key: B::Addr,
    end_key: B::Addr,
    left_created: bool,
    right_created: bool,
    key: B::Addr,
)
    requires
        after_dom == {
            let base = before_dom.remove(old_start);
            let with_left = if left_created {
                base.insert(old_start)
            } else {
                base
            };
            let with_start = with_left.insert(start_key);
            if right_created {
                with_start.insert(end_key)
            } else {
                with_start
            }
        },
        after_dom.contains(key),
        key != start_key,
        !(right_created && key == end_key),
        !(left_created && key == old_start),
    ensures
        before_dom.contains(key),
        key != old_start,
{
    let base = before_dom.remove(old_start);
    let with_left = if left_created { base.insert(old_start) } else { base };
    let with_start = with_left.insert(start_key);
    if right_created {
        assert(with_start.contains(key));
    }
    assert(with_left.contains(key));
    if left_created && key == old_start {
        assert(false);
    }
    assert(base.contains(key));
    assert(before_dom.contains(key));
    assert(key != old_start);
}

/// Exact published partition after replacing one contained metadata range.
pub open spec fn metadata_replacement_result<B: MappingBackend>(
    before: Map<B::Addr, MemoryArea<B>>,
    after: Map<B::Addr, MemoryArea<B>>,
    replacement: MemoryArea<B>,
    old_start: B::Addr,
) -> bool {
    let old_area = before[old_start];
    let old_s = area_start_value(&old_area);
    let old_e = area_end_value(&old_area);
    let new_s = area_start_value(&replacement);
    let new_e = area_end_value(&replacement);
    let start_key = crate::area_start(&replacement);
    let end_key = crate::area_end(&replacement);
    let keep_left = old_s < new_s;
    let keep_right = new_e < old_e;
    let base = before.dom().remove(old_start);
    let with_left = if keep_left { base.insert(old_start) } else { base };
    let with_start = with_left.insert(start_key);
    let expected_dom = if keep_right { with_start.insert(end_key) } else { with_start };
    &&& before.dom().contains(old_start)
    &&& new_s < new_e
    &&& old_s <= new_s
    &&& new_e <= old_e
    &&& after.dom() == expected_dom
    &&& after.dom().contains(start_key)
    &&& after[start_key] == replacement
    &&& forall|key: B::Addr|
        #[trigger] before.dom().contains(key) && key != old_start
        ==> after.dom().contains(key) && after[key] == before[key]
    &&& (keep_left ==> {
        &&& after.dom().contains(old_start)
        &&& area_start_value(&after[old_start]) == old_s
        &&& area_end_value(&after[old_start]) == new_s
        &&& crate::area_flags(&after[old_start])
            == crate::area_flags(&old_area)
        &&& crate::area_reported_flags(&after[old_start])
            == crate::area_reported_flags(&old_area)
        &&& crate::area_max_flags(&after[old_start])
            == crate::area_max_flags(&old_area)
    })
    &&& (keep_right ==> {
        &&& after.dom().contains(end_key)
        &&& area_start_value(&after[end_key]) == new_e
        &&& area_end_value(&after[end_key]) == old_e
        &&& crate::area_flags(&after[end_key])
            == crate::area_flags(&old_area)
        &&& crate::area_reported_flags(&after[end_key])
            == crate::area_reported_flags(&old_area)
        &&& crate::area_max_flags(&after[end_key])
            == crate::area_max_flags(&old_area)
    })
    &&& forall|x: int|
        areas_cover(before, x) <==> areas_cover(after, x)
}
}

/// Removes the exact stored key from the area map while exposing the ordering
/// uniqueness needed by metadata replacement.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(areas),
            areas@.dom().contains(key),
            forall|other: B::Addr|
                #[trigger] areas@.dom().contains(other)
                    && other.cmp_spec(&key) == core::cmp::Ordering::Equal
                ==> other == key,
        ensures
            #[verifier::proof_note("metadata_replacement_remove_exact_key")]
            match ret {
                Some(value) => {
                    &&& value == old(areas)@[key]
                    &&& final(areas)@ == old(areas)@.remove(key)
                    &&& vstd::std_specs::btree::btree_map_inv(final(areas))
                    &&& vstd::std_specs::btree::btree_map_wf(final(areas))
                    &&& forall|other: B::Addr|
                        #[trigger] final(areas)@.dom().contains(other)
                        ==> !(other.cmp_spec(&key)
                            == core::cmp::Ordering::Equal)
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
        assert(forall|other: B::Addr|
            #[trigger] final(areas)@.dom().contains(other)
            ==> !(other.cmp_spec(&key) == core::cmp::Ordering::Equal)) by {
            assert forall|other: B::Addr|
                #[trigger] final(areas)@.dom().contains(other)
                implies !(other.cmp_spec(&key) == core::cmp::Ordering::Equal)
            by {
                assert(old(areas)@.dom().contains(other));
                if other.cmp_spec(&key) == core::cmp::Ordering::Equal {
                    assert(other == key);
                    assert(!final(areas)@.dom().contains(key));
                    assert(false);
                }
            };
        };
    }
    removed
}

/// Inserts a new key after checking that no equal key is published.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(areas),
            forall|other: B::Addr|
                #[trigger] areas@.dom().contains(other)
                ==> !(other.cmp_spec(&key) == core::cmp::Ordering::Equal),
        ensures
            #[verifier::proof_note("metadata_replacement_insert_fresh_key")]
            match ret {
                Some(_) => false,
                None => {
                    &&& final(areas)@ == old(areas)@.insert(key, value)
                    &&& vstd::std_specs::btree::btree_map_inv(final(areas))
                    &&& vstd::std_specs::btree::btree_map_wf(final(areas))
                    &&& forall|other: B::Addr|
                        #[trigger] final(areas)@.dom().contains(other)
                            && other.cmp_spec(&key)
                                == core::cmp::Ordering::Equal
                        ==> other == key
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
                assert(!(stored_key.cmp_spec(&key)
                    == core::cmp::Ordering::Equal));
                assert(false);
            }
        };
        assert(final(areas)@ == old(areas)@.insert(key, value));
        assert(forall|other: B::Addr|
            #[trigger] final(areas)@.dom().contains(other)
                && other.cmp_spec(&key) == core::cmp::Ordering::Equal
            ==> other == key) by {
            assert forall|other: B::Addr|
                #[trigger] final(areas)@.dom().contains(other)
                    && other.cmp_spec(&key) == core::cmp::Ordering::Equal
                implies other == key
            by {
                if other != key {
                    assert(old(areas)@.dom().contains(other));
                    assert(!(other.cmp_spec(&key)
                        == core::cmp::Ordering::Equal));
                    assert(false);
                }
            };
        };
    }
    inserted
}

impl<B: MappingBackend> MemorySet<B> {
    /// Finds the existing area that contains the replacement range.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("metadata_replacement_containing_area_unique")]
                match ret {
                    Ok(old_start) => {
                        &&& metadata_replacement_required(
                            self.view_areas(),
                            area,
                            old_start,
                        )
                        &&& ax_memory_addr::verification::addr_to_usize(old_start)
                            <= area_start_value(area)
                        &&& forall|other: B::Addr|
                            #[trigger] self.view_areas().dom().contains(other)
                                && ax_memory_addr::verification::addr_to_usize(other)
                                    <= area_start_value(area)
                            ==> ax_memory_addr::verification::addr_to_usize(other)
                                <= ax_memory_addr::verification::addr_to_usize(old_start)
                        &&& forall|other: B::Addr|
                            #[trigger] self.view_areas().dom().contains(other)
                                && metadata_area_contains(
                                    &self.view_areas()[other],
                                    area,
                                )
                            ==> other == old_start
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& (area_start_value(area) >= area_end_value(area)
                            || !metadata_areas_contain(self.view_areas(), area))
                    },
                    Err(_) => false,
                }
        )
    )]
    fn containing_area_for_metadata_replacement(
        &self,
        area: &MemoryArea<B>,
    ) -> MappingResult<B::Addr> {
        if area.va_range().is_empty() {
            #[cfg(verus_only)]
            proof! {
                assert(area_start_value(area) >= area_end_value(area));
            }
            return Err(MappingError::InvalidParam);
        }
        #[cfg(verus_only)]
        proof! {
            assert(area_start_value(area) < area_end_value(area));
        }

        let start = area.start();
        let end = area.end();
        #[cfg(verus_only)]
        proof! {
            assert(start == crate::area_start(area));
            assert(end == crate::area_end(area));
        }

        let Some(old_start) = predecessor_le_key_audit(&self.areas, start) else {
            #[cfg(verus_only)]
            proof! {
                assert(!metadata_areas_contain(self.view_areas(), area));
            }
            return Err(MappingError::InvalidParam);
        };
        let Some(old) = self.areas.get(&old_start) else {
            #[cfg(verus_only)]
            proof! {
                lemma_cmp_equal_self(old_start);
                assert(false);
            }
            return Err(MappingError::InvalidParam);
        };
        #[cfg(verus_only)]
        proof! {
            let before_areas = self.view_areas();
            let stored_key = choose|key: B::Addr|
                before_areas.dom().contains(key)
                    && old_start.cmp_spec(&key) == core::cmp::Ordering::Equal
                    && before_areas[key] == *old;
            assert(stored_key == old_start) by {
                if stored_key != old_start {
                    assert(before_areas.dom().contains(old_start));
                    assert(!(old_start.cmp_spec(&stored_key)
                        == core::cmp::Ordering::Equal));
                    assert(false);
                }
            };
            assert(*old == before_areas[old_start]);
            assert(area_start_value(old) == addr_to_usize(old_start));
            assert(area_start_value(old) <= area_start_value(area));
        }
        let after_start = old.start() <= start;
        let before_end = end <= old.end();
        if after_start && before_end {
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_le_matches(
                    crate::area_start(old),
                    start,
                );
                ax_memory_addr::verification::lemma_addr_le_matches(
                    end,
                    crate::area_end(old),
                );
                assert(after_start <==> ax_memory_addr::verification::ordering_is_le(
                    crate::area_start(old).partial_cmp_spec(&start),
                ));
                assert(before_end <==> ax_memory_addr::verification::ordering_is_le(
                    end.partial_cmp_spec(&crate::area_end(old)),
                ));
                assert(area_start_value(old) <= area_start_value(area));
                assert(area_end_value(area) <= area_end_value(old));
                assert(metadata_replacement_required(
                    self.view_areas(),
                    area,
                    old_start,
                ));
                assert forall|other: B::Addr|
                    #[trigger] self.view_areas().dom().contains(other)
                        && metadata_area_contains(&self.view_areas()[other], area)
                    implies other == old_start
                by {
                    let before = self.view_areas();
                    let other_area = before[other];
                    assert(area_start_value(&other_area) == addr_to_usize(other));
                    assert(area_start_value(&other_area) <= area_start_value(area));
                    assert(addr_to_usize(other) <= area_start_value(area));
                    assert(addr_to_usize(old_start) <= area_start_value(area));
                    assert(addr_to_usize(other) <= addr_to_usize(old_start));
                    if other != old_start {
                        if addr_to_usize(other) == addr_to_usize(old_start) {
                            assert(other.cmp_spec(&old_start)
                                == core::cmp::Ordering::Equal);
                            assert(false);
                        } else {
                            assert(addr_to_usize(other) < addr_to_usize(old_start));
                            assert(area_end_value(&other_area)
                                <= area_start_value(&before[old_start]));
                            assert(area_end_value(&other_area)
                                > area_start_value(area));
                            assert(area_start_value(area)
                                >= area_start_value(&before[old_start]));
                            assert(false);
                        }
                    }
                };
            }
            Ok(old_start)
        } else {
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_le_matches(
                    crate::area_start(old),
                    start,
                );
                ax_memory_addr::verification::lemma_addr_le_matches(
                    end,
                    crate::area_end(old),
                );
                assert(area_start_value(old) <= area_start_value(area));
                if !before_end {
                    assert(area_end_value(area) > area_end_value(old));
                }
                assert(!metadata_areas_contain(self.view_areas(), area)) by {
                    if metadata_areas_contain(self.view_areas(), area) {
                        let key = choose|key: B::Addr|
                            self.view_areas().dom().contains(key)
                                && metadata_area_contains(
                                    &self.view_areas()[key],
                                    area,
                                );
                        let other = self.view_areas()[key];
                        assert(area_start_value(&other) == addr_to_usize(key));
                        assert(area_start_value(&other) <= area_start_value(area));
                        assert(addr_to_usize(key) <= area_start_value(area));
                        assert(addr_to_usize(key) <= addr_to_usize(old_start));
                        if key == old_start {
                            assert(area_end_value(&other) == area_end_value(old));
                            assert(area_end_value(area) <= area_end_value(&other));
                            assert(false);
                        } else {
                            if addr_to_usize(key) == addr_to_usize(old_start) {
                                assert(key.cmp_spec(&old_start)
                                    == core::cmp::Ordering::Equal);
                                assert(false);
                            }
                            assert(addr_to_usize(key) < addr_to_usize(old_start));
                            assert(area_end_value(&other)
                                <= area_start_value(&self.view_areas()[old_start]));
                            assert(area_end_value(&other)
                                >= area_end_value(area));
                            assert(area_start_value(area)
                                >= area_start_value(&self.view_areas()[old_start]));
                            assert(false);
                        }
                    }
                };
            }
            Err(MappingError::InvalidParam)
        }
    }

    /// Validates that `area` can replace one contained metadata range.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("metadata_replacement_validation_matches_containment")]
                match ret {
                    Ok(()) => {
                        &&& area_start_value(area) < area_end_value(area)
                        &&& metadata_areas_contain(self.view_areas(), area)
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& (area_start_value(area) >= area_end_value(area)
                            || !metadata_areas_contain(self.view_areas(), area))
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn validate_area_metadata_replacement(&self, area: &MemoryArea<B>) -> MappingResult {
        match self.containing_area_for_metadata_replacement(area) {
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Replaces area metadata without touching page-table entries.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_metadata_replacement_partition_and_rollback")]
                match ret {
                    Ok(()) => {
                        &&& final(self).view_ok()
                        &&& exists|old_start: B::Addr| {
                            &&& metadata_replacement_required(
                                old(self).view_areas(),
                                &area,
                                old_start,
                            )
                            &&& metadata_replacement_result(
                                old(self).view_areas(),
                                final(self).view_areas(),
                                area,
                                old_start,
                            )
                        }
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        &&& forall|x: int|
                            areas_cover(final(self).view_areas(), x)
                                <==> areas_cover(old(self).view_areas(), x)
                    },
                    Err(_) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                },
                ret == Err(MappingError::InvalidParam) ==> {
                    area_start_value(&area) >= area_end_value(&area)
                        || !metadata_areas_contain(old(self).view_areas(), &area)
                },
                ret == Err(MappingError::BadState) ==> {
                    exists|old_start: B::Addr| {
                        metadata_replacement_required(
                            old(self).view_areas(),
                            &area,
                            old_start,
                        ) && (
                            area_start_value(&old(self).view_areas()[old_start])
                                < area_start_value(&area)
                            || area_end_value(&area)
                                < area_end_value(&old(self).view_areas()[old_start])
                        )
                    }
                },
        )
    )]
    pub fn replace_area_metadata(&mut self, area: MemoryArea<B>) -> MappingResult {
        let old_start = match self.containing_area_for_metadata_replacement(&area) {
            Ok(old_start) => old_start,
            Err(err) => {
                #[cfg(verus_only)]
                proof! {
                    assert(area_start_value(&area) >= area_end_value(&area)
                        || !metadata_areas_contain(
                            old(self).view_areas(),
                            &area,
                        ));
                    assert(final(self).view_areas() == old(self).view_areas());
                }
                return Err(err);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(metadata_replacement_required(
                self.view_areas(),
                &area,
                old_start,
            ));
            assert(self.view_areas() == old(self).view_areas());
        }
        let backup = clone_areas_audit(&self.areas);
        #[cfg(verus_only)]
        proof! {
            assert(backup@ == old(self).view_areas());
        }
        let result = self.replace_area_metadata_inner(area, old_start);
        if result.is_err() {
            self.areas = backup;
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == old(self).view_areas());
                assert(old(self).view_ok());
                assert(final(self).view_areas() == old(self).view_areas());
                assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
                assert(areas_well_formed(self.view_areas()));
                assert(crate::gaps::gap_index_ok(&self.gaps));
                assert forall|x: int|
                    final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x)
                by {
                    assert(final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x));
                };
                assert forall|x: int| 0 <= x && x < usize::MAX as int
                    implies (
                        crate::gaps::gap_index_free(&self.gaps, x)
                            <==> !areas_cover(self.view_areas(), x)
                    )
                by {
                    assert(crate::gaps::gap_index_free(
                        &old(self).gaps,
                        x,
                    ) <==> !areas_cover(old(self).view_areas(), x));
                    assert(crate::gaps::gap_index_free(&self.gaps, x)
                        <==> crate::gaps::gap_index_free(
                            &old(self).gaps,
                            x,
                        ));
                };
                assert(final(self).view_ok());
            }
        }
        result
    }

    /// Inner replacement step with the caller's backup available for rollback.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                metadata_replacement_required(self.view_areas(), &area, old_start),
            ensures
                #[verifier::proof_note("memory_set_metadata_replacement_step_partition")]
                forall|x: int|
                    final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x),
                forall|x: int|
                    crate::gaps::gap_index_free(&final(self).gaps, x)
                        <==> crate::gaps::gap_index_free(&old(self).gaps, x),
                crate::gaps::gap_index_ok(&final(self).gaps),
                match ret {
                    Ok(()) => {
                        &&& final(self).view_ok()
                        &&& metadata_replacement_result(
                            old(self).view_areas(),
                            final(self).view_areas(),
                            area,
                            old_start,
                        )
                        &&& forall|x: int|
                            areas_cover(final(self).view_areas(), x)
                                <==> areas_cover(old(self).view_areas(), x)
                    },
                    Err(MappingError::BadState) => {
                        &&& area_start_value(&old(self).view_areas()[old_start])
                                < area_start_value(&area)
                            || area_end_value(&area)
                                < area_end_value(&old(self).view_areas()[old_start])
                    },
                    Err(_) => false,
                },
        )
    )]
    fn replace_area_metadata_inner(
        &mut self,
        area: MemoryArea<B>,
        old_start: B::Addr,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost replacement_spec: MemoryArea<B> = area;
            let ghost old_area0: MemoryArea<B> = before[old_start];
            let ghost old_s: int = area_start_value(&old_area0);
            let ghost old_e: int = area_end_value(&old_area0);
            let ghost new_s: int = area_start_value(&replacement_spec);
            let ghost new_e: int = area_end_value(&replacement_spec);
            let ghost start_key: B::Addr = crate::area_start(&replacement_spec);
            let ghost end_key: B::Addr = crate::area_end(&replacement_spec);
            let ghost m0: Map<B::Addr, MemoryArea<B>> = before.remove(old_start);
            let ghost mut current_map: Map<B::Addr, MemoryArea<B>> = before;
            let ghost mut left_fragment: MemoryArea<B> = old_area0;
            let ghost mut right_fragment: MemoryArea<B> = old_area0;
            let ghost mut left_created: bool = false;
            let ghost mut right_created: bool = false;
        }
        let start = area.start();
        let end = area.end();
        #[cfg(verus_only)]
        proof! {
            assert(before == old(self).view_areas());
            assert(before == self.view_areas());
            assert(old(self).view_ok());
            assert(replacement_spec == area);
            assert(start == start_key);
            assert(end == end_key);
            assert(start == crate::area_start(&area));
            assert(end == crate::area_end(&area));
            assert(start == crate::area_start(&replacement_spec));
            assert(end == crate::area_end(&replacement_spec));
            assert(metadata_replacement_required(before, &replacement_spec, old_start));
            assert(before.dom().contains(old_start));
            assert(areas_well_formed(before));
            assert(area_nonempty(&before[old_start]));
            assert(old_s == addr_to_usize(old_start));
            assert(old_s <= new_s);
            assert(new_s < new_e);
            assert(new_e <= old_e);
            assert(old_s < old_e);
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(area_start_value(&old_area0) < area_end_value(&old_area0));
            assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
            assert(vstd::std_specs::btree::btree_map_wf(&self.areas));
            assert forall|k1: B::Addr, k2: B::Addr|
                #[trigger] before.dom().contains(k1)
                    && #[trigger] before.dom().contains(k2)
                    && addr_to_usize(k1) == addr_to_usize(k2)
                implies k1 == k2
            by {
                assert(self.areas@.dom().contains(k1));
                assert(self.areas@.dom().contains(k2));
                if k1 != k2 {
                    lemma_addr_equal_numeric(k1, k2);
                    assert(false);
                }
            };
            assert(forall|other: B::Addr|
                #[trigger] self.view_areas().dom().contains(other)
                    && other.cmp_spec(&old_start) == core::cmp::Ordering::Equal
                ==> other == old_start) by {
                assert forall|other: B::Addr|
                    #[trigger] self.view_areas().dom().contains(other)
                        && other.cmp_spec(&old_start) == core::cmp::Ordering::Equal
                    implies other == old_start
                by {
                    assert(self.areas@.dom().contains(other));
                    if other != old_start {
                        assert(false);
                    }
                };
            };
        }
        let removed = remove_area_map_entry(&mut self.areas, old_start);
        #[cfg(verus_only)]
        proof! {
            assert(removed is Some);
            assert(removed->0 == old_area0);
            assert(self.view_areas() == m0);
            current_map = m0;
            assert(btree_map_inv(&self.areas));
            assert(btree_map_wf(&self.areas));
            assert(forall|other: B::Addr|
                #[trigger] self.view_areas().dom().contains(other)
                ==> !(other.cmp_spec(&old_start) == core::cmp::Ordering::Equal));
        }
        let Some(mut old_area) = removed else {
            #[cfg(verus_only)]
            proof! {
                assert(false);
            }
            return Err(MappingError::BadState);
        };
        #[cfg(verus_only)]
        proof! {
            assert(old_area == old_area0);
            assert(area_start_value(&old_area) == old_s);
            assert(area_end_value(&old_area) == old_e);
            assert(area_valid(&old_area));
        }
        let need_left = old_start < start;
        #[cfg(verus_only)]
        proof! {
            ax_memory_addr::verification::lemma_addr_lt_matches(old_start, start);
            assert(need_left <==> ax_memory_addr::verification::ordering_is_lt(
                old_start.partial_cmp_spec(&start),
            ));
            assert(new_s == addr_to_usize(start));
            assert(need_left <==> old_s < new_s);
        }
        if need_left {
            #[cfg(verus_only)]
            proof! {
                left_created = true;
            }
            let split_left = old_area.split(start);
            let right_part = match split_left {
                Ok(Some(right_part)) => right_part,
                Ok(None) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
                Err(err) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(old_s < new_s);
                        assert(err == MappingError::BadState);
                    }
                    return Err(err);
                }
            };
            #[cfg(verus_only)]
            proof! {
                left_fragment = old_area;
                assert(area_start_value(&left_fragment) == old_s);
                assert(area_end_value(&left_fragment) == new_s);
                assert(crate::area_flags(&left_fragment)
                    == crate::area_flags(&old_area0));
                assert(crate::area_reported_flags(&left_fragment)
                    == crate::area_reported_flags(&old_area0));
                assert(crate::area_max_flags(&left_fragment)
                    == crate::area_max_flags(&old_area0));
                assert(area_start_value(&right_part) == new_s);
                assert(area_end_value(&right_part) == old_e);
                assert(crate::area_flags(&right_part)
                    == crate::area_flags(&old_area0));
                assert(crate::area_reported_flags(&right_part)
                    == crate::area_reported_flags(&old_area0));
                assert(crate::area_max_flags(&right_part)
                    == crate::area_max_flags(&old_area0));
                assert(new_s < old_e);
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(area_start_value(&right_part) < area_end_value(&right_part));
                assert(forall|other: B::Addr|
                    #[trigger] self.view_areas().dom().contains(other)
                    ==> !(other.cmp_spec(&old_start)
                        == core::cmp::Ordering::Equal));
            }
            let _left_insert = insert_area_map_entry(&mut self.areas, old_start, old_area);
            #[cfg(verus_only)]
            proof! {
                assert(_left_insert is None);
                assert(self.view_areas() == m0.insert(old_start, left_fragment));
                current_map = m0.insert(old_start, left_fragment);
                assert(btree_map_inv(&self.areas));
                assert(btree_map_wf(&self.areas));
            }
            old_area = right_part;
        }
        #[cfg(verus_only)]
        proof! {
            assert(left_created <==> need_left);
            assert(self.view_areas() == current_map);
            assert(area_end_value(&old_area) == old_e);
            assert(area_valid(&old_area));
        }
        let need_right = end < old_area.end();
        #[cfg(verus_only)]
        proof! {
            ax_memory_addr::verification::lemma_addr_lt_matches(
                end,
                crate::area_end(&old_area),
            );
            assert(need_right <==> ax_memory_addr::verification::ordering_is_lt(
                end.partial_cmp_spec(&crate::area_end(&old_area)),
            ));
            assert(new_e == addr_to_usize(end));
            assert(old_e == area_end_value(&old_area));
            assert(need_right <==> new_e < old_e);
        }
        if need_right {
            #[cfg(verus_only)]
            proof! {
                right_created = true;
            }
            let split_right = old_area.split(end);
            let right_part = match split_right {
                Ok(Some(right_part)) => right_part,
                Ok(None) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(MappingError::BadState);
                }
                Err(err) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(new_e < old_e);
                        assert(err == MappingError::BadState);
                    }
                    return Err(err);
                }
            };
            #[cfg(verus_only)]
            proof! {
                right_fragment = right_part;
                assert(area_start_value(&right_fragment) == new_e);
                assert(area_end_value(&right_fragment) == old_e);
                assert(crate::area_flags(&right_fragment)
                    == crate::area_flags(&old_area0));
                assert(crate::area_reported_flags(&right_fragment)
                    == crate::area_reported_flags(&old_area0));
                assert(crate::area_max_flags(&right_fragment)
                    == crate::area_max_flags(&old_area0));
                assert(forall|other: B::Addr|
                    #[trigger] self.view_areas().dom().contains(other)
                    ==> !(other.cmp_spec(&end)
                        == core::cmp::Ordering::Equal)) by {
                    assert(self.view_areas() == current_map);
                    assert(areas_well_formed(before));
                    assert forall|other: B::Addr|
                        #[trigger] self.view_areas().dom().contains(other)
                        implies !(other.cmp_spec(&end)
                            == core::cmp::Ordering::Equal)
                    by {
                        assert(current_map.dom().contains(other));
                        if left_created && other == old_start {
                            assert(addr_to_usize(other) == old_s);
                        } else {
                            assert(m0.dom().contains(other));
                            assert(before.dom().contains(other));
                            assert(other != old_start);
                            if addr_to_usize(other) < old_s {
                            } else if addr_to_usize(other) == old_s {
                            } else {
                                assert(area_end_value(&before[old_start])
                                    <= area_start_value(&before[other]));
                                assert(old_e <= addr_to_usize(other));
                            }
                        }
                        if other.cmp_spec(&end)
                            == core::cmp::Ordering::Equal
                        {
                            assert(addr_to_usize(other) == addr_to_usize(end));
                            assert(addr_to_usize(other) == new_e);
                            assert(false);
                        }
                    };
                };
            }
            let _right_insert = insert_area_map_entry(&mut self.areas, end, right_part);
            #[cfg(verus_only)]
            proof! {
                assert(_right_insert is None);
                assert(self.view_areas()
                    == current_map.insert(end_key, right_fragment));
                current_map = current_map.insert(end_key, right_fragment);
                assert(btree_map_inv(&self.areas));
                assert(btree_map_wf(&self.areas));
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(right_created <==> need_right);
            assert(self.view_areas() == current_map);
            assert(forall|other: B::Addr|
                #[trigger] self.view_areas().dom().contains(other)
                ==> !(other.cmp_spec(&start)
                    == core::cmp::Ordering::Equal)) by {
                assert(areas_well_formed(before));
                assert forall|other: B::Addr|
                    #[trigger] self.view_areas().dom().contains(other)
                    implies !(other.cmp_spec(&start)
                        == core::cmp::Ordering::Equal)
                by {
                    assert(current_map.dom().contains(other));
                    if (left_created && other == old_start)
                        || (right_created && other == end_key)
                    {
                        if other == old_start {
                            assert(addr_to_usize(other) == old_s);
                        } else {
                            assert(addr_to_usize(other) == new_e);
                        }
                    } else {
                        // Reach the map state before the conditional inserts.
                        if left_created {
                            assert(m0.dom().contains(other)
                                || other == old_start);
                        } else {
                            assert(m0.dom().contains(other));
                        }
                        if other != old_start && other != end_key {
                            assert(before.dom().contains(other));
                            if addr_to_usize(other) < old_s {
                            } else if addr_to_usize(other) == old_s {
                            } else {
                                assert(area_end_value(&before[old_start])
                                    <= area_start_value(&before[other]));
                                assert(old_e <= addr_to_usize(other));
                            }
                        }
                    }
                    if other.cmp_spec(&start)
                        == core::cmp::Ordering::Equal
                    {
                        assert(addr_to_usize(other) == addr_to_usize(start));
                        assert(addr_to_usize(other) == new_s);
                        assert(false);
                    }
                };
            };
        }
        let _final_insert = insert_area_map_entry(&mut self.areas, start, area);
        #[cfg(verus_only)]
        proof! {
            assert(_final_insert is None);
            assert(self.view_areas()
                == current_map.insert(start_key, replacement_spec));
            current_map = current_map.insert(start_key, replacement_spec);
            assert(self.view_areas() == current_map);
            assert(btree_map_inv(&self.areas));
            assert(btree_map_wf(&self.areas));
        }
        #[cfg(verus_only)]
        proof! {
            let after: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let base: Set<B::Addr> = before.dom().remove(old_start);
            let with_left: Set<B::Addr> = if left_created {
                base.insert(old_start)
            } else {
                base
            };
            let with_start: Set<B::Addr> = with_left.insert(start_key);
            let expected_dom: Set<B::Addr> = if right_created {
                with_start.insert(end_key)
            } else {
                with_start
            };
            assert(left_created <==> old_s < new_s);
            assert(right_created <==> new_e < old_e);
            assert(after.dom() == expected_dom);
            assert(after.dom().contains(start_key));
            assert(after[start_key] == replacement_spec);
            assert forall|key: B::Addr|
                #[trigger] before.dom().contains(key) && key != old_start
                implies after.dom().contains(key) && after[key] == before[key]
            by {
                if left_created {
                    if key == old_start {
                        assert(false);
                    }
                }
                assert(base.contains(key));
                assert(with_left.contains(key));
                assert(with_start.contains(key));
                assert(expected_dom.contains(key));
                assert(current_map[key] == before[key]);
            };
            if left_created {
                assert(after.dom().contains(old_start));
                assert(area_start_value(&after[old_start]) == old_s);
                assert(area_end_value(&after[old_start]) == new_s);
                assert(crate::area_flags(&after[old_start])
                    == crate::area_flags(&old_area0));
                assert(crate::area_reported_flags(&after[old_start])
                    == crate::area_reported_flags(&old_area0));
                assert(crate::area_max_flags(&after[old_start])
                    == crate::area_max_flags(&old_area0));
            }
            if right_created {
                assert(after.dom().contains(end_key));
                assert(area_start_value(&after[end_key]) == new_e);
                assert(area_end_value(&after[end_key]) == old_e);
                assert(crate::area_flags(&after[end_key])
                    == crate::area_flags(&old_area0));
                assert(crate::area_reported_flags(&after[end_key])
                    == crate::area_reported_flags(&old_area0));
                assert(crate::area_max_flags(&after[end_key])
                    == crate::area_max_flags(&old_area0));
            }
            assert(forall|x: int|
                areas_cover(before, x) <==> areas_cover(after, x)) by {
                let new_start_key = start_key;
                assert forall|x: int|
                    areas_cover(before, x) <==> areas_cover(after, x)
                by {
                    if areas_cover(before, x) {
                        let k = choose|k: B::Addr|
                            before.dom().contains(k)
                                && area_covers_value(&before[k], x);
                        if k == old_start {
                            assert(old_s <= x && x < old_e);
                            if x < new_s {
                                assert(left_created);
                                assert(after.dom().contains(old_start));
                                assert(area_covers_value(
                                    &after[old_start],
                                    x,
                                ));
                                assert(areas_cover(after, x));
                            } else if x < new_e {
                                assert(after.dom().contains(new_start_key));
                                assert(after[new_start_key]
                                    == replacement_spec);
                                assert(area_covers_value(
                                    &replacement_spec,
                                    x,
                                ));
                                assert(areas_cover(after, x));
                            } else {
                                assert(right_created);
                                assert(after.dom().contains(end_key));
                                assert(area_covers_value(
                                    &after[end_key],
                                    x,
                                ));
                                assert(areas_cover(after, x));
                            }
                        } else {
                            assert(after.dom().contains(k));
                            assert(after[k] == before[k]);
                            assert(areas_cover(after, x));
                        }
                    }
                    if areas_cover(after, x) {
                        let k = choose|k: B::Addr|
                            after.dom().contains(k)
                                && area_covers_value(&after[k], x);
                        if left_created && k == old_start {
                            assert(area_covers_value(&before[old_start], x));
                            assert(areas_cover(before, x));
                        } else if k == new_start_key {
                            assert(after[k] == replacement_spec);
                            assert(area_covers_value(&before[old_start], x));
                            assert(areas_cover(before, x));
                        } else if right_created && k == end_key {
                            assert(area_covers_value(&before[old_start], x));
                            assert(areas_cover(before, x));
                        } else {
                            if k == old_start {
                                assert(false);
                            }
                            assert(before.dom().contains(k));
                            assert(after[k] == before[k]);
                            assert(areas_cover(before, x));
                        }
                    }
                };
            };
            assert(metadata_replacement_result(
                before,
                after,
                replacement_spec,
                old_start,
            ));
            // Restore the public view of the map, which must be well formed.
            assert(areas_well_formed(after)) by {
                assert forall|key: B::Addr|
                    #[trigger] after.dom().contains(key)
                    implies {
                        &&& area_start_value(&after[key]) == addr_to_usize(key)
                        &&& area_nonempty(&after[key])
                    }
                by {
                    if key == start_key {
                        assert(after[key] == replacement_spec);
                        assert(area_start_value(&replacement_spec)
                            == addr_to_usize(start_key));
                        assert(area_nonempty(&replacement_spec));
                    } else if left_created && key == old_start {
                        assert(area_start_value(&after[key]) == old_s);
                        assert(area_start_value(&before[old_start]) == old_s);
                        assert(addr_to_usize(key) == old_s);
                        assert(area_end_value(&after[key]) == new_s);
                        assert(area_nonempty(&after[key]));
                    } else if right_created && key == end_key {
                        assert(area_start_value(&after[key]) == new_e);
                        assert(addr_to_usize(key) == new_e);
                        assert(area_end_value(&after[key]) == old_e);
                        assert(area_nonempty(&after[key]));
                    } else {
                        assert(before.dom().contains(key));
                        assert(after[key] == before[key]);
                    }
                };
                assert(after.dom() == {
                    let base = before.dom().remove(old_start);
                    let with_left = if left_created {
                        base.insert(old_start)
                    } else {
                        base
                    };
                    let with_start = with_left.insert(start_key);
                    if right_created {
                        with_start.insert(end_key)
                    } else {
                        with_start
                    }
                });
                assert forall|left_key: B::Addr, right_key: B::Addr|
                    #[trigger] after.dom().contains(left_key)
                        && #[trigger] after.dom().contains(right_key)
                        && addr_to_usize(left_key) < addr_to_usize(right_key)
                    implies area_end_value(&after[left_key])
                        <= area_start_value(&after[right_key])
                by {
                    let lv = after[left_key];
                    let rv = after[right_key];
                    assert(area_start_value(&lv) == addr_to_usize(left_key));
                    assert(area_start_value(&rv) == addr_to_usize(right_key));
                    assert(before.dom().contains(old_start));
                    assert(area_start_value(&before[old_start]) == old_s);
                    if left_key == start_key {
                        assert(lv == replacement_spec);
                        assert(area_end_value(&lv) == new_e);
                        if right_created && right_key == end_key {
                            assert(rv == right_fragment);
                            assert(area_start_value(&rv) == new_e);
                        } else if right_key == start_key {
                            assert(false);
                        } else if left_created && right_key == old_start {
                            assert(area_start_value(&rv) == old_s);
                            assert(addr_to_usize(left_key) == new_s);
                            assert(false);
                        } else {
                            lemma_expected_key_in_before::<B>(
                                before.dom(),
                                after.dom(),
                                old_start,
                                start_key,
                                end_key,
                                left_created,
                                right_created,
                                right_key,
                            );
                            assert(before.dom().contains(right_key));
                            assert(right_key != old_start);
                            assert(after[right_key] == before[right_key]);
                            assert(area_start_value(&before[right_key])
                                == addr_to_usize(right_key));
                            assert(addr_to_usize(left_key) == new_s);
                            assert(addr_to_usize(right_key) > new_s);
                            assert(addr_to_usize(right_key) > old_s);
                            assert(area_end_value(&before[old_start])
                                <= area_start_value(&before[right_key]));
                            assert(old_e <= addr_to_usize(right_key));
                            assert(new_e <= old_e);
                        }
                    } else if left_created && left_key == old_start {
                        assert(lv == left_fragment);
                        assert(area_end_value(&lv) == new_s);
                        if right_key == start_key {
                            assert(area_start_value(&rv) == new_s);
                        } else if right_created && right_key == end_key {
                            assert(area_start_value(&rv) == new_e);
                        } else {
                            lemma_expected_key_in_before::<B>(
                                before.dom(),
                                after.dom(),
                                old_start,
                                start_key,
                                end_key,
                                left_created,
                                right_created,
                                right_key,
                            );
                            assert(right_key != old_start);
                            assert(after[right_key] == before[right_key]);
                            assert(addr_to_usize(right_key) > old_s);
                            assert(area_end_value(&before[old_start])
                                <= area_start_value(&before[right_key]));
                            assert(old_e <= addr_to_usize(right_key));
                            assert(new_s < old_e);
                        }
                    } else if right_created && left_key == end_key {
                        assert(lv == right_fragment);
                        assert(area_end_value(&lv) == old_e);
                        if right_key == start_key {
                            assert(addr_to_usize(right_key) == new_s);
                            assert(addr_to_usize(left_key) == new_e);
                            assert(false);
                        } else if left_created && right_key == old_start {
                            assert(addr_to_usize(right_key) == old_s);
                            assert(addr_to_usize(left_key) == new_e);
                            assert(false);
                        } else {
                            lemma_expected_key_in_before::<B>(
                                before.dom(),
                                after.dom(),
                                old_start,
                                start_key,
                                end_key,
                                left_created,
                                right_created,
                                right_key,
                            );
                            assert(after[right_key] == before[right_key]);
                            assert(addr_to_usize(left_key) == new_e);
                            assert(addr_to_usize(right_key) > new_e);
                            assert(addr_to_usize(right_key) > old_s);
                            assert(area_end_value(&before[old_start])
                                <= area_start_value(&before[right_key]));
                            assert(old_e <= addr_to_usize(right_key));
                            assert(area_start_value(&rv)
                                == addr_to_usize(right_key));
                        }
                    } else {
                        lemma_expected_key_in_before::<B>(
                            before.dom(),
                            after.dom(),
                            old_start,
                            start_key,
                            end_key,
                            left_created,
                            right_created,
                            left_key,
                        );
                        assert(left_key != old_start);
                        assert(after[left_key] == before[left_key]);
                        assert(area_start_value(&before[left_key])
                            == addr_to_usize(left_key));
                        if left_created && right_key == old_start {
                            assert(addr_to_usize(left_key) < old_s);
                            assert(area_start_value(&rv) == old_s);
                            assert(area_end_value(&before[left_key])
                                <= area_start_value(&before[old_start]));
                        } else if right_key == start_key {
                            assert(area_start_value(&rv) == new_s);
                            assert(addr_to_usize(left_key) < new_s);
                            if addr_to_usize(left_key) < old_s {
                                assert(area_end_value(&before[left_key])
                                    <= area_start_value(&before[old_start]));
                                assert(area_end_value(&before[left_key])
                                    <= old_s);
                                assert(old_s <= new_s);
                            } else if addr_to_usize(left_key) == old_s {
                                assert(before.dom().contains(left_key));
                                assert(left_key == old_start);
                                assert(false);
                            } else {
                                assert(area_end_value(&before[old_start])
                                    <= area_start_value(&before[left_key]));
                                assert(old_e <= addr_to_usize(left_key));
                                assert(false);
                            }
                        } else if right_created && right_key == end_key {
                            assert(area_start_value(&rv) == new_e);
                            assert(addr_to_usize(left_key) < new_e);
                            if addr_to_usize(left_key) < old_s {
                                assert(area_end_value(&before[left_key])
                                    <= area_start_value(&before[old_start]));
                                assert(area_end_value(&before[left_key])
                                    <= old_s);
                                assert(old_s <= new_s);
                                assert(new_s < new_e);
                            } else if addr_to_usize(left_key) == old_s {
                                assert(before.dom().contains(left_key));
                                assert(left_key == old_start);
                                assert(false);
                            } else {
                                assert(area_end_value(&before[old_start])
                                    <= area_start_value(&before[left_key]));
                                assert(old_e <= addr_to_usize(left_key));
                                assert(false);
                            }
                        } else {
                            lemma_expected_key_in_before::<B>(
                                before.dom(),
                                after.dom(),
                                old_start,
                                start_key,
                                end_key,
                                left_created,
                                right_created,
                                right_key,
                            );
                            assert(right_key != old_start);
                            assert(after[right_key] == before[right_key]);
                            assert(area_start_value(&before[right_key])
                                == addr_to_usize(right_key));
                            assert(area_end_value(&before[left_key])
                                <= area_start_value(&before[right_key]));
                        }
                    }
                };
            };
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert(forall|x: int|
                0 <= x && x < usize::MAX as int ==> (
                    crate::gaps::gap_index_free(&self.gaps, x)
                        <==> !areas_cover(after, x)
                )
            ) by {
                assert forall|x: int|
                    0 <= x && x < usize::MAX as int
                    implies (
                        crate::gaps::gap_index_free(&self.gaps, x)
                            <==> !areas_cover(after, x)
                    )
                by {
                    assert(crate::gaps::gap_index_free(&self.gaps, x)
                        <==> !areas_cover(before, x));
                };
            };
            assert(final(self).view_ok());
        }
        Ok(())
    }
}
