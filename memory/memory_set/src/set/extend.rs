use super::*;

#[cfg(verus_only)]
verus! {
use crate::area_size;
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use ax_memory_addr::verification::{
    addr_laws, addr_ordering_consistent, addr_to_usize, checked_add_matches, checked_sub_matches,
    usize_max_as_int,
};
use vstd::map::Map;
use vstd::std_specs::cmp::OrdSpec;

/// States that a single published area containing `addr` has its right end
/// extended by `additional_size`, with all other areas unchanged.
pub open spec fn extend_area_applied<B: MappingBackend>(
    before_areas: Map<B::Addr, MemoryArea<B>>,
    after_areas: Map<B::Addr, MemoryArea<B>>,
    addr: B::Addr,
    additional_size: usize,
) -> bool {
    exists|key: B::Addr| {
        &&& before_areas.dom().contains(key)
        &&& after_areas.dom() == before_areas.dom()
        &&& area_covers_value(&before_areas[key], addr_to_usize(addr))
        &&& additional_size > 0
        &&& crate::area::area_grow_right_request(&before_areas[key], additional_size)
        &&& area_end_value(&before_areas[key]) + additional_size as int
            <= usize_max_as_int()
        &&& !areas_overlap_range(
            before_areas,
            area_end_value(&before_areas[key]),
            area_end_value(&before_areas[key]) + additional_size as int,
        )
        &&& area_start_value(&after_areas[key]) == area_start_value(&before_areas[key])
        &&& area_end_value(&after_areas[key])
            == area_end_value(&before_areas[key]) + additional_size as int
        &&& area_size(&after_areas[key]) as int
            == area_size(&before_areas[key]) as int + additional_size as int
        &&& crate::area_flags(&after_areas[key]) == crate::area_flags(&before_areas[key])
        &&& crate::area_reported_flags(&after_areas[key])
            == crate::area_reported_flags(&before_areas[key])
        &&& crate::area_max_flags(&after_areas[key])
            == crate::area_max_flags(&before_areas[key])
        &&& forall|other: B::Addr|
            #[trigger] before_areas.dom().contains(other) && other != key
            ==> after_areas[other] == before_areas[other]
    }
}

/// States that the single area containing `addr` has its right end shrunk
/// back by `additional_size`, with all other areas unchanged.
pub open spec fn rollback_extend_applied<B: MappingBackend>(
    before_areas: Map<B::Addr, MemoryArea<B>>,
    after_areas: Map<B::Addr, MemoryArea<B>>,
    addr: B::Addr,
    additional_size: usize,
) -> bool {
    additional_size > 0
        && exists|key: B::Addr| {
            &&& before_areas.dom().contains(key)
            &&& after_areas.dom() == before_areas.dom()
            &&& area_covers_value(&before_areas[key], addr_to_usize(addr))
            &&& additional_size < area_size(&before_areas[key])
            &&& area_start_value(&before_areas[key])
                < area_end_value(&before_areas[key]) - additional_size as int
            &&& area_start_value(&after_areas[key])
                == area_start_value(&before_areas[key])
            &&& area_end_value(&after_areas[key])
                == area_end_value(&before_areas[key]) - additional_size as int
            &&& area_size(&after_areas[key]) as int
                == area_size(&before_areas[key]) as int - additional_size as int
            &&& crate::area_flags(&after_areas[key]) == crate::area_flags(&before_areas[key])
            &&& crate::area_reported_flags(&after_areas[key])
                == crate::area_reported_flags(&before_areas[key])
            &&& crate::area_max_flags(&after_areas[key])
                == crate::area_max_flags(&before_areas[key])
            &&& forall|other: B::Addr|
                #[trigger] before_areas.dom().contains(other) && other != key
                ==> after_areas[other] == before_areas[other]
        }
}

/// States that every area key in `before_areas` remains present in
/// `after_areas` with the same address range and permission metadata.
pub open spec fn areas_metadata_preserved<B: MappingBackend>(
    before_areas: Map<B::Addr, MemoryArea<B>>,
    after_areas: Map<B::Addr, MemoryArea<B>>,
) -> bool {
    after_areas.dom() == before_areas.dom()
        && forall|key: B::Addr| #[trigger] before_areas.dom().contains(key)
            ==> crate::area_same_metadata(&before_areas[key], &after_areas[key])
}

/// A lookup key at an exact `BTreeMap` address must denote the queried key.
pub proof fn lemma_btree_lookup_key_matches<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    query: B::Addr,
    stored: B::Addr,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        vstd::std_specs::btree::btree_map_inv(areas),
        areas@.contains_key(query),
        areas@.contains_key(stored),
        query.cmp_spec(&stored) == core::cmp::Ordering::Equal,
    ensures
        query == stored,
        addr_to_usize(query) == addr_to_usize(stored),
{
    assert(addr_ordering_consistent::<B::Addr>());
    assert(match query.cmp_spec(&stored) {
        core::cmp::Ordering::Less => addr_to_usize(query) < addr_to_usize(stored),
        core::cmp::Ordering::Equal => addr_to_usize(query) == addr_to_usize(stored),
        core::cmp::Ordering::Greater => addr_to_usize(query) > addr_to_usize(stored),
    });
    assert(addr_to_usize(query) == addr_to_usize(stored));
    if query != stored {
        assert(match stored.cmp_spec(&query) {
            core::cmp::Ordering::Less => addr_to_usize(stored) < addr_to_usize(query),
            core::cmp::Ordering::Equal => addr_to_usize(stored) == addr_to_usize(query),
            core::cmp::Ordering::Greater => addr_to_usize(stored) > addr_to_usize(query),
        });
        assert(stored.cmp_spec(&query) == core::cmp::Ordering::Equal);
        assert(vstd::std_specs::btree::btree_map_inv(areas));
        assert(false);
    }
}

/// Distinct keys in a well-formed map have distinct numeric address views.
pub proof fn lemma_distinct_keys_distinct_addr<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    a: B::Addr,
    b: B::Addr,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        vstd::std_specs::btree::btree_map_inv(areas),
        areas@.contains_key(a),
        areas@.contains_key(b),
        a != b,
    ensures
        addr_to_usize(a) != addr_to_usize(b),
{
    assert(addr_ordering_consistent::<B::Addr>());
    if addr_to_usize(a) == addr_to_usize(b) {
        assert(match a.cmp_spec(&b) {
            core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
            core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
            core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
        });
        assert(a.cmp_spec(&b) == core::cmp::Ordering::Equal);
        assert(vstd::std_specs::btree::btree_map_inv(areas));
        assert(false);
    }
}

/// No published area overlaps the suffix once `[old_end, new_end)` has no
/// published start.
pub proof fn lemma_no_overlap_from_first_in_range<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    before_areas: Map<B::Addr, MemoryArea<B>>,
    target: B::Addr,
    old_end: int,
    new_end: int,
)
    requires
        addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        vstd::std_specs::btree::btree_map_inv(areas),
        areas@ == before_areas,
        areas_well_formed(before_areas),
        before_areas.dom().contains(target),
        area_end_value(&before_areas[target]) == old_end,
        old_end < new_end,
        forall|other: B::Addr|
            #[trigger] before_areas.dom().contains(other)
            ==> !(old_end <= addr_to_usize(other)
                && addr_to_usize(other) < new_end),
    ensures
        !areas_overlap_range(before_areas, old_end, new_end),
{
    if areas_overlap_range(before_areas, old_end, new_end) {
        let k = choose|k: B::Addr|
            before_areas.dom().contains(k)
            && area_overlaps_range(&before_areas[k], old_end, new_end);
        assert(before_areas.dom().contains(k));
        assert(area_overlaps_range(&before_areas[k], old_end, new_end));
        assert(area_start_value(&before_areas[k]) == addr_to_usize(k));
        assert(area_nonempty(&before_areas[k]));
        assert(area_nonempty(&before_areas[target]));
        if k == target {
            assert(area_end_value(&before_areas[k]) == old_end);
        } else if addr_to_usize(k) < addr_to_usize(target) {
            assert(area_end_value(&before_areas[k])
                <= area_start_value(&before_areas[target]));
            assert(area_start_value(&before_areas[target]) < old_end);
            assert(area_end_value(&before_areas[k]) < old_end);
        } else if addr_to_usize(target) < addr_to_usize(k) {
            assert(area_end_value(&before_areas[target])
                <= area_start_value(&before_areas[k]));
            assert(old_end <= addr_to_usize(k));
            if addr_to_usize(k) < new_end {
                assert(false);
            }
            assert(new_end <= addr_to_usize(k));
        } else {
            lemma_distinct_keys_distinct_addr::<B>(areas, target, k);
            assert(k == target);
        }
        assert(false);
    }
}
}

impl<B: MappingBackend> MemorySet<B> {
    /// Finds the key of the unique published area containing `addr`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_containing_area_lookup")]
                match ret {
                    Some(found) => {
                        &&& self.view_areas().dom().contains(found)
                        &&& crate::verification::area_covers_value(
                            &self.view_areas()[found],
                            ax_memory_addr::verification::addr_to_usize(addr),
                        )
                        &&& self.view_contains(addr)
                    },
                    None => !self.view_contains(addr),
                },
        )
    )]
    fn containing_area_start(&self, addr: B::Addr) -> Option<B::Addr> {
        if let Some(start) = predecessor_le_key(&self.areas, addr) {
            let candidate_opt = self.areas.get(&start);
            if let Some(area) = candidate_opt {
                let contains = area.va_range().contains(addr);
                if contains {
                    #[cfg(verus_only)]
                    proof! {
                        assert(contains);
                        assert(crate::verification::area_covers_value(
                            area,
                            ax_memory_addr::verification::addr_to_usize(addr),
                        ));
                        assert(self.view_contains(addr));
                    }
                    return Some(start);
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(!self.view_contains(addr));
        }
        None
    }

    /// Grows the area containing `addr` by `additional_size` at its end.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_extend_area_transaction")]
                match ret {
                    Ok(()) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& (additional_size == 0 ==> {
                            &&& new_areas == old_areas
                            &&& forall|x: int|
                                old(self).view_gap_free(x)
                                    <==> final(self).view_gap_free(x)
                        })
                        &&& (additional_size > 0 ==> {
                            &&& extend_area_applied(
                                old_areas, new_areas, addr, additional_size,
                            )
                            &&& exists|key: B::Addr| {
                                &&& old_areas.dom().contains(key)
                                &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                                &&& forall|x: int|
                                    0 <= x && x < usize::MAX as int ==> (
                                        final(self).view_gap_free(x) <==>
                                            old(self).view_gap_free(x)
                                            && !(area_end_value(&old_areas[key]) <= x
                                                && x < area_end_value(&old_areas[key])
                                                    + additional_size as int)
                                    )
                            }
                        })
                    },
                    Err(MappingError::InvalidParam) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& areas_metadata_preserved(old_areas, new_areas)
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& (
                            !areas_cover(old_areas, addr_to_usize(addr))
                            || exists|key: B::Addr| {
                                &&& old_areas.dom().contains(key)
                                &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                                &&& (
                                    area_end_value(&old_areas[key]) + additional_size as int
                                        > usize_max_as_int()
                                    || !crate::area::area_grow_right_request(
                                        &old_areas[key],
                                        additional_size,
                                    )
                                )
                            }
                        )
                    },
                    Err(MappingError::AlreadyExists) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& new_areas == old_areas
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                            &&& additional_size > 0
                            &&& area_end_value(&old_areas[key]) + additional_size as int
                                <= usize_max_as_int()
                            &&& areas_overlap_range(
                                old_areas,
                                area_end_value(&old_areas[key]),
                                area_end_value(&old_areas[key]) + additional_size as int,
                            )
                        }
                    },
                    Err(MappingError::BadState) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& areas_metadata_preserved(old_areas, new_areas)
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                            &&& additional_size > 0
                            &&& area_end_value(&old_areas[key]) + additional_size as int
                                <= usize_max_as_int()
                            &&& !areas_overlap_range(
                                old_areas,
                                area_end_value(&old_areas[key]),
                                area_end_value(&old_areas[key]) + additional_size as int,
                            )
                        }
                    },
                    Err(MappingError::NeedsRepair) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& areas_metadata_preserved(old_areas, new_areas)
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                            &&& additional_size > 0
                            &&& crate::area::area_grow_right_request(
                                &old_areas[key], additional_size,
                            )
                            &&& area_end_value(&old_areas[key]) + additional_size as int
                                <= usize_max_as_int()
                            &&& !areas_overlap_range(
                                old_areas,
                                area_end_value(&old_areas[key]),
                                area_end_value(&old_areas[key]) + additional_size as int,
                            )
                        }
                    },
                }
        )
    )]
    pub fn extend_area(
        &mut self,
        addr: B::Addr,
        additional_size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost before_gaps: crate::gaps::GapIndex = self.gaps;
        }
        if additional_size == 0 {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == before_areas);
                assert(self.gaps.root == before_gaps.root);
                assert(self.gaps.tail_start == before_gaps.tail_start);
                assert(self.view_ok());
            }
            return Ok(());
        }

        // Find the area containing addr.
        let area_start = match self.containing_area_start(addr) {
            Some(area_start) => area_start,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(!self.view_contains(addr));
                    assert(!areas_cover(before_areas, addr_to_usize(addr)));
                    assert(self.view_areas() == before_areas);
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(self.view_areas() == before_areas);
            assert(before_areas.dom().contains(area_start));
            assert(area_covers_value(&before_areas[area_start], addr_to_usize(addr)));
            assert(self.view_contains(addr));
        }

        // Only the next area can conflict with a rightward extension.
        let area = self.areas.get(&area_start).ok_or(MappingError::BadState)?;
        #[cfg(verus_only)]
        proof_decl! {
            let ghost lookup_key: B::Addr = choose|key: B::Addr|
                before_areas.dom().contains(key)
                && area_start.cmp_spec(&key) == core::cmp::Ordering::Equal;
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_areas() == before_areas);
            assert(before_areas.dom().contains(lookup_key));
            assert(area_start.cmp_spec(&lookup_key) == core::cmp::Ordering::Equal);
            crate::set::extend::lemma_btree_lookup_key_matches::<B>(
                &self.areas,
                area_start,
                lookup_key,
            );
            assert(lookup_key == area_start);
            assert(area_start_value(area) == area_start_value(&before_areas[area_start]));
            assert(area_end_value(area) == area_end_value(&before_areas[area_start]));
            assert(area_nonempty(&before_areas[area_start]));
            assert forall|other: B::Addr|
                before_areas.dom().contains(other)
                && area_start.cmp_spec(&other) == core::cmp::Ordering::Equal
                implies other == area_start
            by {
                assert(self.areas@ == before_areas);
                crate::set::extend::lemma_btree_lookup_key_matches::<B>(
                    &self.areas,
                    area_start,
                    other,
                );
            };
        }
        let area_end = area.end();
        #[cfg(verus_only)]
        proof! {
            assert(addr_to_usize(area_end) == area_end_value(&before_areas[area_start]));
        }
        let new_end = match area_end.checked_add(additional_size) {
            Some(new_end) => new_end,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(checked_add_matches(area_end, additional_size, None));
                    assert(area_end_value(&before_areas[area_start])
                        + additional_size as int > usize_max_as_int());
                    assert(self.view_areas() == before_areas);
                    assert(area_covers_value(
                        &before_areas[area_start],
                        addr_to_usize(addr),
                    ));
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(checked_add_matches(area_end, additional_size, Some(new_end)));
            assert(addr_to_usize(new_end)
                == addr_to_usize(area_end) + additional_size as int);
            assert(addr_to_usize(new_end)
                == area_end_value(&before_areas[area_start]) + additional_size as int);
            assert(addr_to_usize(area_end) < addr_to_usize(new_end));
            assert(addr_to_usize(new_end) <= usize_max_as_int());
        }
        if let Some(next_start) = first_in_range_key_audit(&self.areas, area_end, new_end) {
            let _ = &next_start;
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == before_areas);
                assert(before_areas.dom().contains(next_start));
                assert(addr_to_usize(area_end) <= addr_to_usize(next_start));
                assert(addr_to_usize(next_start) < addr_to_usize(new_end));
                assert(area_end_value(&before_areas[area_start])
                    <= addr_to_usize(next_start));
                assert(addr_to_usize(next_start)
                    < area_end_value(&before_areas[area_start])
                        + additional_size as int);
                assert(area_overlaps_range(
                    &before_areas[next_start],
                    area_end_value(&before_areas[area_start]),
                    area_end_value(&before_areas[area_start])
                        + additional_size as int,
                ));
                assert(areas_overlap_range(
                    before_areas,
                    area_end_value(&before_areas[area_start]),
                    area_end_value(&before_areas[area_start])
                        + additional_size as int,
                ));
                assert(self.view_ok());
            }
            return Err(MappingError::AlreadyExists);
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_areas() == before_areas);
            assert(forall|other: B::Addr|
                #[trigger] before_areas.dom().contains(other)
                ==> !(addr_to_usize(area_end) <= addr_to_usize(other)
                    && addr_to_usize(other) < addr_to_usize(new_end)));
            crate::set::extend::lemma_no_overlap_from_first_in_range::<B>(
                &self.areas,
                before_areas,
                area_start,
                area_end_value(&before_areas[area_start]),
                area_end_value(&before_areas[area_start]) + additional_size as int,
            );
            assert(!areas_overlap_range(
                before_areas,
                area_end_value(&before_areas[area_start]),
                area_end_value(&before_areas[area_start]) + additional_size as int,
            ));
        }

        let occ_start: usize = area_end.into();
        let occ_end: usize = new_end.into();
        #[cfg(verus_only)]
        proof! {
            assert(occ_start == ax_memory_addr::verification::addr_usize(area_end));
            assert(occ_end == ax_memory_addr::verification::addr_usize(new_end));
            assert(occ_start as int == area_end_value(&before_areas[area_start]));
            assert(occ_end as int
                == area_end_value(&before_areas[area_start]) + additional_size as int);
            assert(occ_start < occ_end);
            assert(occ_end as int <= usize_max_as_int());
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert(self.gaps.root == before_gaps.root);
            assert(self.gaps.tail_start == before_gaps.tail_start);
            assert(crate::gaps::index_verification::occupy_range_is_free(
                &self.gaps.root,
                self.gaps.tail_start,
                occ_start,
                occ_end,
            )) by {
                assert forall|x: int|
                    occ_start <= x && x < occ_end
                    implies crate::gaps::index_verification::index_free(
                        &self.gaps.root,
                        self.gaps.tail_start,
                        x,
                    )
                by {
                    assert(0 <= x && x < usize_max_as_int());
                    assert(self.view_gap_free(x));
                    assert(crate::gaps::gap_index_free(&self.gaps, x));
                    assert(!areas_cover(before_areas, x)) by {
                        if areas_cover(before_areas, x) {
                            let k = choose|k: B::Addr|
                                before_areas.dom().contains(k)
                                && area_covers_value(&before_areas[k], x);
                            assert(before_areas.dom().contains(k));
                            assert(area_start_value(&before_areas[k])
                                == addr_to_usize(k));
                            assert(area_nonempty(&before_areas[k]));
                            if k == area_start {
                                assert(area_end_value(&before_areas[k])
                                    == area_end_value(&before_areas[area_start]));
                            } else if addr_to_usize(k) < addr_to_usize(area_start) {
                                assert(area_end_value(&before_areas[k])
                                    <= area_start_value(&before_areas[area_start]));
                                assert(area_start_value(&before_areas[area_start])
                                    < area_end_value(&before_areas[area_start]));
                                assert(area_end_value(&before_areas[k])
                                    < area_end_value(&before_areas[area_start]));
                            } else if addr_to_usize(area_start) < addr_to_usize(k) {
                                assert(area_end_value(&before_areas[area_start])
                                    <= area_start_value(&before_areas[k]));
                                assert(occ_start as int <= addr_to_usize(k));
                                assert(addr_to_usize(k) <= x);
                                assert(addr_to_usize(k) < occ_end as int);
                                assert(false);
                            } else {
                                crate::set::extend::lemma_distinct_keys_distinct_addr::<B>(
                                    &self.areas,
                                    area_start,
                                    k,
                                );
                                assert(k == area_start);
                            }
                            assert(false);
                        }
                    };
                };
            };
        }
        let area = match self.areas.get_mut(&area_start) {
            Some(area) => area,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == before_areas);
                    assert(self.view_ok());
                }
                let outcome = MappingError::BadState;
                #[cfg(verus_only)]
                proof! {
                    assert(outcome == MappingError::BadState);
                }
                return Err(outcome);
            }
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost update_key: B::Addr = choose|key: B::Addr|
                before_areas.dom().contains(key)
                && area_start.cmp_spec(&key) == core::cmp::Ordering::Equal;
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_areas.dom().contains(update_key));
            assert(area_start.cmp_spec(&update_key) == core::cmp::Ordering::Equal);
            assert(update_key == area_start);
            assert(area_start_value(area) == area_start_value(&before_areas[area_start]));
            assert(area_end_value(area) == area_end_value(&before_areas[area_start]));
            assert(area_start_value(area) < area_end_value(area));
            assert(addr_laws::<B::Addr>());
        }
        let grow_result = area.grow_right(additional_size, context, page_table);
        match grow_result {
            Ok(()) => {
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(final_areas.dom() == before_areas.dom());
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert(area_start_value(&final_areas[area_start])
                        == area_start_value(&before_areas[area_start]));
                    assert(area_end_value(&final_areas[area_start])
                        == area_end_value(&before_areas[area_start])
                            + additional_size as int);
                    assert(area_size(&final_areas[area_start]) as int
                        == area_size(&before_areas[area_start]) as int
                            + additional_size as int);
                    assert(crate::area_flags(&final_areas[area_start])
                        == crate::area_flags(&before_areas[area_start]));
                    assert(crate::area_reported_flags(&final_areas[area_start])
                        == crate::area_reported_flags(&before_areas[area_start]));
                    assert(crate::area_max_flags(&final_areas[area_start])
                        == crate::area_max_flags(&before_areas[area_start]));
                    assert(crate::area::area_grow_right_request(
                        &before_areas[area_start], additional_size));
                    assert(area_end_value(&before_areas[area_start])
                        + additional_size as int <= usize_max_as_int());
                }
                self.gaps.occupy(occ_start..occ_end);
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert(crate::gaps::index_verification::occupy_updates_coverage(
                        &before_gaps.root,
                        before_gaps.tail_start,
                        &self.gaps.root,
                        self.gaps.tail_start,
                        occ_start,
                        occ_end,
                    ));
                    assert(crate::gaps::index_verification::index_ok(
                        &self.gaps.root,
                        self.gaps.tail_start,
                    ));
                    assert(crate::gaps::gap_index_ok(&self.gaps));
                    assert(areas_well_formed(final_areas)) by {
                        assert forall|key: B::Addr|
                            #[trigger] final_areas.dom().contains(key)
                            implies {
                                &&& area_start_value(&final_areas[key])
                                    == addr_to_usize(key)
                                &&& area_nonempty(&final_areas[key])
                            }
                        by {
                            if key == area_start {
                                assert(area_start_value(&final_areas[key])
                                    == area_start_value(&before_areas[area_start]));
                                assert(area_start_value(&before_areas[area_start])
                                    == addr_to_usize(area_start));
                                assert(area_end_value(&final_areas[key])
                                    == area_end_value(&before_areas[area_start])
                                        + additional_size as int);
                                assert(area_end_value(&before_areas[area_start])
                                    > area_start_value(&before_areas[area_start]));
                            } else {
                                assert(before_areas.dom().contains(key));
                                assert(final_areas[key] == before_areas[key]);
                            }
                        };
                        assert forall|left: B::Addr, right: B::Addr|
                            #[trigger] final_areas.dom().contains(left)
                                && #[trigger] final_areas.dom().contains(right)
                                && addr_to_usize(left) < addr_to_usize(right)
                            implies area_end_value(&final_areas[left])
                                <= area_start_value(&final_areas[right])
                        by {
                            if left == area_start {
                                if right != area_start {
                                    assert(before_areas.dom().contains(right));
                                    assert(final_areas[right] == before_areas[right]);
                                    assert(area_end_value(&before_areas[area_start])
                                        <= addr_to_usize(right));
                                    if addr_to_usize(right)
                                        < area_end_value(&before_areas[area_start])
                                            + additional_size as int
                                    {
                                        assert(false);
                                    }
                                }
                            } else if right == area_start {
                                assert(before_areas.dom().contains(left));
                                assert(final_areas[left] == before_areas[left]);
                                assert(area_end_value(&before_areas[left])
                                    <= area_start_value(&before_areas[area_start]));
                            } else {
                                assert(before_areas.dom().contains(left));
                                assert(before_areas.dom().contains(right));
                                assert(final_areas[left] == before_areas[left]);
                                assert(final_areas[right] == before_areas[right]);
                            }
                        };
                    };
                    assert forall|x: int|
                        0 <= x && x < usize::MAX as int
                        implies (
                            crate::gaps::gap_index_free(&self.gaps, x)
                                <==> !areas_cover(final_areas, x)
                        )
                    by {
                        assert(crate::gaps::gap_index_free(&self.gaps, x) <==> (
                            crate::gaps::gap_index_free(&before_gaps, x)
                                && !(occ_start <= x && x < occ_end)
                        ));
                        assert(crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !areas_cover(before_areas, x));
                        assert(areas_cover(final_areas, x) <==> (
                            areas_cover(before_areas, x)
                                || (occ_start <= x && x < occ_end)
                        )) by {
                            if areas_cover(final_areas, x) {
                                let k = choose|k: B::Addr|
                                    final_areas.dom().contains(k)
                                    && area_covers_value(&final_areas[k], x);
                                if k == area_start {
                                    if !area_covers_value(&before_areas[area_start], x) {
                                        assert(occ_start <= x && x < occ_end);
                                    }
                                } else {
                                    assert(before_areas.dom().contains(k));
                                    assert(final_areas[k] == before_areas[k]);
                                    assert(areas_cover(before_areas, x));
                                }
                            }
                            if areas_cover(before_areas, x) {
                                let k = choose|k: B::Addr|
                                    before_areas.dom().contains(k)
                                    && area_covers_value(&before_areas[k], x);
                                assert(final_areas.dom().contains(k));
                                if k == area_start {
                                    assert(area_covers_value(&final_areas[k], x));
                                } else {
                                    assert(final_areas[k] == before_areas[k]);
                                    assert(area_covers_value(&final_areas[k], x));
                                }
                                assert(areas_cover(final_areas, x));
                            }
                            if occ_start <= x && x < occ_end {
                                assert(final_areas.dom().contains(area_start));
                                assert(area_covers_value(&final_areas[area_start], x));
                                assert(areas_cover(final_areas, x));
                            }
                        };
                    };
                    assert(final(self).view_ok());
                }
                Ok(())
            }
            Err(error) => {
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(crate::area_same_metadata(
                        &before_areas[area_start],
                        &final_areas[area_start],
                    ));
                    assert(final_areas.dom() == before_areas.dom());
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert forall|other: B::Addr|
                        before_areas.dom().contains(other) && other != area_start
                        implies final_areas[other] == before_areas[other]
                    by {};
                    assert(areas_metadata_preserved(before_areas, final_areas));
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_well_formed(final_areas)) by {
                        assert forall|key: B::Addr|
                            #[trigger] final_areas.dom().contains(key)
                            implies {
                                &&& area_start_value(&final_areas[key])
                                    == addr_to_usize(key)
                                &&& area_nonempty(&final_areas[key])
                            }
                        by {
                            assert(crate::area_same_metadata(
                                &before_areas[key],
                                &final_areas[key],
                            ));
                        };
                        assert forall|left: B::Addr, right: B::Addr|
                            #[trigger] final_areas.dom().contains(left)
                                && #[trigger] final_areas.dom().contains(right)
                                && addr_to_usize(left) < addr_to_usize(right)
                            implies area_end_value(&final_areas[left])
                                <= area_start_value(&final_areas[right])
                        by {
                            assert(crate::area_same_metadata(
                                &before_areas[left],
                                &final_areas[left],
                            ));
                            assert(crate::area_same_metadata(
                                &before_areas[right],
                                &final_areas[right],
                            ));
                        };
                    };
                    assert forall|x: int|
                        0 <= x && x < usize::MAX as int
                        implies (
                            crate::gaps::gap_index_free(&self.gaps, x)
                                <==> !areas_cover(final_areas, x)
                        )
                    by {
                        assert(crate::gaps::gap_index_free(&self.gaps, x)
                            <==> crate::gaps::gap_index_free(&before_gaps, x));
                        assert(crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !areas_cover(before_areas, x));
                        assert(areas_cover(final_areas, x)
                            <==> areas_cover(before_areas, x));
                    };
                    assert(self.view_ok());
                }
                let outcome = error;
                #[cfg(verus_only)]
                proof! {
                    assert(outcome == error);
                }
                Err(outcome)
            }
        }
    }

    /// Reverts a successful [`Self::extend_area`] before its surrounding
    /// mutation is published.  The newly materialized suffix is unmapped
    /// first, then the metadata is shortened.  A backend is allowed to report
    /// that only a prefix was unmapped; in that case the caller receives
    /// `NeedsRepair` and must not pretend that the preimage was restored.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_rollback_extend_area_transaction")]
                match ret {
                    Ok(()) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& (additional_size == 0 ==> {
                            &&& new_areas == old_areas
                            &&& forall|x: int|
                                old(self).view_gap_free(x)
                                    <==> final(self).view_gap_free(x)
                        })
                        &&& (additional_size > 0 ==> {
                            &&& rollback_extend_applied(
                                old_areas, new_areas, addr, additional_size,
                            )
                            &&& exists|key: B::Addr| {
                                &&& old_areas.dom().contains(key)
                                &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                                &&& forall|x: int|
                                    0 <= x && x < usize::MAX as int ==> (
                                        final(self).view_gap_free(x) <==>
                                            old(self).view_gap_free(x)
                                            || (area_end_value(&old_areas[key])
                                                    - additional_size as int <= x
                                                && x < area_end_value(&old_areas[key]))
                                    )
                            }
                        })
                    },
                    Err(MappingError::InvalidParam) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& new_areas == old_areas
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& (
                            !areas_cover(old_areas, addr_to_usize(addr))
                            || exists|key: B::Addr| {
                                &&& old_areas.dom().contains(key)
                                &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                                &&& (
                                    additional_size >= area_size(&old_areas[key])
                                    || area_end_value(&old_areas[key])
                                        < additional_size as int
                                )
                            }
                        )
                    },
                    Err(MappingError::AlreadyExists) => false,
                    Err(MappingError::BadState) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& areas_metadata_preserved(old_areas, new_areas)
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                            &&& additional_size > 0
                            &&& additional_size < area_size(&old_areas[key])
                            &&& area_start_value(&old_areas[key])
                                < area_end_value(&old_areas[key])
                                    - additional_size as int
                        }
                    },
                    Err(MappingError::NeedsRepair) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& new_areas == old_areas
                        &&& forall|x: int|
                            old(self).view_gap_free(x)
                                <==> final(self).view_gap_free(x)
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& area_covers_value(&old_areas[key], addr_to_usize(addr))
                            &&& additional_size > 0
                            &&& additional_size < area_size(&old_areas[key])
                            &&& area_start_value(&old_areas[key])
                                < area_end_value(&old_areas[key])
                                    - additional_size as int
                        }
                    },
                }
        )
    )]
    pub fn rollback_extend_area(
        &mut self,
        addr: B::Addr,
        additional_size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost before_gaps: crate::gaps::GapIndex = self.gaps;
        }
        if additional_size == 0 {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == before_areas);
                assert(self.gaps.root == before_gaps.root);
                assert(self.gaps.tail_start == before_gaps.tail_start);
                assert(self.view_ok());
            }
            return Ok(());
        }
        let area_start = match self.containing_area_start(addr) {
            Some(area_start) => area_start,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(!self.view_contains(addr));
                    assert(!areas_cover(before_areas, addr_to_usize(addr)));
                    assert(self.view_areas() == before_areas);
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        let area = match self.areas.get(&area_start) {
            Some(area) => area,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == before_areas);
                    assert(before_areas.dom().contains(area_start));
                    assert(area_covers_value(&before_areas[area_start], addr_to_usize(addr)));
                    assert(additional_size > 0);
                    assert(area_end_value(&before_areas[area_start])
                        < additional_size as int
                        || additional_size >= area_size(&before_areas[area_start]));
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                return Err(MappingError::BadState);
            }
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost lookup_key: B::Addr = choose|key: B::Addr|
                before_areas.dom().contains(key)
                && area_start.cmp_spec(&key) == core::cmp::Ordering::Equal;
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_areas() == before_areas);
            assert(before_areas.dom().contains(area_start));
            assert(before_areas.dom().contains(lookup_key));
            assert(area_start.cmp_spec(&lookup_key) == core::cmp::Ordering::Equal);
            crate::set::extend::lemma_btree_lookup_key_matches::<B>(
                &self.areas,
                area_start,
                lookup_key,
            );
            assert(lookup_key == area_start);
            assert(area_start_value(area) == area_start_value(&before_areas[area_start]));
            assert(area_end_value(area) == area_end_value(&before_areas[area_start]));
            assert(area_nonempty(&before_areas[area_start]));
            assert(area_start_value(&before_areas[area_start]) == addr_to_usize(area_start));
            assert forall|other: B::Addr|
                before_areas.dom().contains(other)
                && area_start.cmp_spec(&other) == core::cmp::Ordering::Equal
                implies other == area_start
            by {};
            assert(addr_laws::<B::Addr>());
            assert(area_start_value(area) <= area_end_value(area));
            assert(crate::area_size(&before_areas[area_start]) == area_size(area));
            assert(area_size(&before_areas[area_start]) as int
                == area_end_value(&before_areas[area_start])
                    - area_start_value(&before_areas[area_start]));
        }
        if additional_size >= area.size() {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == before_areas);
                assert(additional_size >= area_size(&before_areas[area_start]));
                assert(self.gaps.root == before_gaps.root);
                assert(self.gaps.tail_start == before_gaps.tail_start);
                assert(areas_metadata_preserved(before_areas, self.view_areas()));
                assert(self.view_ok());
            }
            return Err(MappingError::InvalidParam);
        }
        #[cfg(verus_only)]
        proof! {
            assert(additional_size < area_size(&before_areas[area_start]));
            assert((additional_size as int) < (area_size(&before_areas[area_start]) as int));
            assert((area_size(&before_areas[area_start]) as int)
                == area_end_value(&before_areas[area_start])
                    - area_start_value(&before_areas[area_start]));
        }
        let end_addr = area.end();
        let suffix_opt = end_addr.checked_sub(additional_size);
        #[cfg(verus_only)]
        proof! {
            assert(addr_to_usize(end_addr) == area_end_value(&before_areas[area_start]));
            assert(checked_sub_matches(end_addr, additional_size, suffix_opt));
        }
        let suffix_start = match suffix_opt {
            Some(suffix_start) => suffix_start,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(addr_to_usize(end_addr) < additional_size as int);
                    assert(area_end_value(&before_areas[area_start])
                        < additional_size as int);
                    assert(self.view_areas() == before_areas);
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(checked_sub_matches(end_addr, additional_size, Some(suffix_start)));
            assert(addr_to_usize(suffix_start)
                == addr_to_usize(end_addr) - additional_size as int);
            assert(addr_to_usize(suffix_start)
                == area_end_value(&before_areas[area_start]) - additional_size as int);
            assert(area_start_value(&before_areas[area_start])
                < addr_to_usize(suffix_start));
            assert(area_start_value(area) <= addr_to_usize(suffix_start));
            assert(addr_to_usize(suffix_start) + additional_size as int
                == area_end_value(area));
            assert(area_start_value(area) < area_end_value(area));
            assert(crate::area_subrange(area, suffix_start, additional_size));
            assert(crate::area_valid(area));
        }
        let backend = area.backend().clone();
        if area
            .validate_unmap_range(suffix_start, additional_size, page_table)
            .is_err()
        {
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == before_areas);
                assert(additional_size > 0);
                assert(additional_size < area_size(&before_areas[area_start]));
                assert(area_start_value(&before_areas[area_start])
                    < area_end_value(&before_areas[area_start])
                        - additional_size as int);
                assert(self.gaps.root == before_gaps.root);
                assert(self.gaps.tail_start == before_gaps.tail_start);
                assert(areas_metadata_preserved(before_areas, self.view_areas()));
                assert(self.view_ok());
            }
            let outcome = MappingError::BadState;
            #[cfg(verus_only)]
            proof! {
                assert(outcome == MappingError::BadState);
            }
            return Err(outcome);
        }
        if !backend.unmap(suffix_start, additional_size, context, page_table) {
            let outcome = MappingError::NeedsRepair;
            #[cfg(verus_only)]
            proof! {
                assert(outcome == MappingError::NeedsRepair);
                assert(self.view_areas() == before_areas);
                assert(additional_size > 0);
                assert(additional_size < area_size(&before_areas[area_start]));
                assert(area_start_value(&before_areas[area_start])
                    < area_end_value(&before_areas[area_start])
                        - additional_size as int);
                assert(self.gaps.root == before_gaps.root);
                assert(self.gaps.tail_start == before_gaps.tail_start);
                assert(self.view_ok());
            }
            return Err(outcome);
        }
        let area = match self.areas.get_mut(&area_start) {
            Some(area) => area,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == before_areas);
                    assert(additional_size > 0);
                    assert(additional_size < area_size(&before_areas[area_start]));
                    assert(area_start_value(&before_areas[area_start])
                        < area_end_value(&before_areas[area_start])
                            - additional_size as int);
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_metadata_preserved(before_areas, self.view_areas()));
                    assert(self.view_ok());
                }
                let outcome = MappingError::BadState;
                #[cfg(verus_only)]
                proof! {
                    assert(outcome == MappingError::BadState);
                }
                return Err(outcome);
            }
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost update_key: B::Addr = choose|key: B::Addr|
                before_areas.dom().contains(key)
                && area_start.cmp_spec(&key) == core::cmp::Ordering::Equal;
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_areas.dom().contains(update_key));
            assert(area_start.cmp_spec(&update_key) == core::cmp::Ordering::Equal);
            assert(update_key == area_start);
            assert(area_start_value(area) == area_start_value(&before_areas[area_start]));
            assert(area_end_value(area) == area_end_value(&before_areas[area_start]));
            assert(area_start_value(area) < area_end_value(area));
            assert(crate::area_valid(area));
            assert(addr_laws::<B::Addr>());
        }
        let old_size = area.size();
        let old_end = area.end();
        #[cfg(verus_only)]
        proof! {
            assert(old_size as int
                == area_end_value(&before_areas[area_start])
                    - area_start_value(&before_areas[area_start]));
            assert(old_size as int == area_size(&before_areas[area_start]) as int);
            assert((additional_size as int) < (old_size as int));
            assert(addr_to_usize(old_end) == area_end_value(&before_areas[area_start]));
            assert(addr_to_usize(old_end)
                == addr_to_usize(suffix_start) + additional_size as int);
        }
        let new_size = old_size - additional_size;
        #[cfg(verus_only)]
        proof! {
            assert(new_size as int == old_size as int - additional_size as int);
            assert(new_size > 0);
            assert((new_size as int) < (old_size as int));
            assert(new_size as int
                == area_size(&before_areas[area_start]) as int - additional_size as int);
        }
        match area.shrink_right_metadata(new_size) {
            Ok(()) => {
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(final_areas.dom() == before_areas.dom());
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert(area_start_value(&final_areas[area_start])
                        == area_start_value(&before_areas[area_start]));
                    assert(area_end_value(&final_areas[area_start])
                        == area_start_value(&before_areas[area_start])
                            + new_size as int);
                    assert(area_size(&final_areas[area_start]) == new_size);
                    assert(crate::area_flags(&final_areas[area_start])
                        == crate::area_flags(&before_areas[area_start]));
                    assert(crate::area_reported_flags(&final_areas[area_start])
                        == crate::area_reported_flags(&before_areas[area_start]));
                    assert(crate::area_max_flags(&final_areas[area_start])
                        == crate::area_max_flags(&before_areas[area_start]));
                    assert(area_end_value(&final_areas[area_start])
                        == area_end_value(&before_areas[area_start])
                            - additional_size as int);
                    assert(area_start_value(&before_areas[area_start])
                        < area_end_value(&final_areas[area_start]));
                }
                let rel_start: usize = suffix_start.into();
                let rel_end: usize = old_end.into();
                #[cfg(verus_only)]
                proof! {
                    assert(rel_start
                        == ax_memory_addr::verification::addr_usize(suffix_start));
                    assert(rel_end == ax_memory_addr::verification::addr_usize(old_end));
                    assert(rel_start as int
                        == area_end_value(&before_areas[area_start])
                            - additional_size as int);
                    assert(rel_end as int
                        == area_end_value(&before_areas[area_start]));
                    assert(rel_start < rel_end);
                    assert(rel_end as int <= usize_max_as_int());
                    assert(crate::gaps::gap_index_ok(&self.gaps));
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                }
                self.gaps.release(rel_start..rel_end);
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert(crate::gaps::index_verification::release_updates_coverage(
                        &before_gaps.root,
                        before_gaps.tail_start,
                        &self.gaps.root,
                        self.gaps.tail_start,
                        rel_start,
                        rel_end,
                    ));
                    assert(crate::gaps::index_verification::index_ok(
                        &self.gaps.root,
                        self.gaps.tail_start,
                    ));
                    assert(crate::gaps::gap_index_ok(&self.gaps));
                    assert(areas_well_formed(final_areas)) by {
                        assert forall|key: B::Addr|
                            #[trigger] final_areas.dom().contains(key)
                            implies {
                                &&& area_start_value(&final_areas[key])
                                    == addr_to_usize(key)
                                &&& area_nonempty(&final_areas[key])
                            }
                        by {
                            if key == area_start {
                                assert(area_start_value(&final_areas[key])
                                    == area_start_value(&before_areas[area_start]));
                                assert(area_start_value(&before_areas[area_start])
                                    == addr_to_usize(area_start));
                                assert(area_end_value(&final_areas[key])
                                    == area_start_value(&before_areas[area_start])
                                        + new_size as int);
                                assert(new_size > 0);
                            } else {
                                assert(before_areas.dom().contains(key));
                                assert(final_areas[key] == before_areas[key]);
                            }
                        };
                        assert forall|left: B::Addr, right: B::Addr|
                            #[trigger] final_areas.dom().contains(left)
                                && #[trigger] final_areas.dom().contains(right)
                                && addr_to_usize(left) < addr_to_usize(right)
                            implies area_end_value(&final_areas[left])
                                <= area_start_value(&final_areas[right])
                        by {
                            if left == area_start {
                                if right != area_start {
                                    assert(before_areas.dom().contains(right));
                                    assert(final_areas[right] == before_areas[right]);
                                    assert(area_end_value(&before_areas[area_start])
                                        <= addr_to_usize(right));
                                    assert(area_end_value(&final_areas[left])
                                        <= area_end_value(&before_areas[area_start]));
                                }
                            } else if right == area_start {
                                assert(before_areas.dom().contains(left));
                                assert(final_areas[left] == before_areas[left]);
                                assert(area_start_value(&final_areas[right])
                                    == area_start_value(&before_areas[area_start]));
                            } else {
                                assert(before_areas.dom().contains(left));
                                assert(before_areas.dom().contains(right));
                                assert(final_areas[left] == before_areas[left]);
                                assert(final_areas[right] == before_areas[right]);
                            }
                        };
                    };
                    assert forall|x: int|
                        0 <= x && x < usize::MAX as int
                        implies (
                            crate::gaps::gap_index_free(&self.gaps, x)
                                <==> !areas_cover(final_areas, x)
                        )
                    by {
                        assert(crate::gaps::gap_index_free(&self.gaps, x) <==> (
                            crate::gaps::gap_index_free(&before_gaps, x)
                                || (rel_start <= x && x < rel_end)
                        ));
                        assert(crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !areas_cover(before_areas, x));
                        assert(areas_cover(final_areas, x) <==> (
                            areas_cover(before_areas, x)
                                && !(rel_start <= x && x < rel_end)
                        )) by {
                            if areas_cover(final_areas, x) {
                                let k = choose|k: B::Addr|
                                    final_areas.dom().contains(k)
                                    && area_covers_value(&final_areas[k], x);
                                if k == area_start {
                                    assert(x < area_end_value(&final_areas[k]));
                                    assert(area_covers_value(&before_areas[k], x));
                                } else {
                                    assert(before_areas.dom().contains(k));
                                    assert(final_areas[k] == before_areas[k]);
                                    assert(areas_cover(before_areas, x));
                                }
                                if rel_start <= x && x < rel_end {
                                    assert(final_areas.dom().contains(area_start));
                                    assert(area_covers_value(&before_areas[area_start], x));
                                    assert(areas_cover(before_areas, x));
                                    if k != area_start {
                                        assert(before_areas.dom().contains(area_start));
                                        assert(before_areas.dom().contains(k));
                                        assert(area_start_value(&before_areas[k])
                                            == addr_to_usize(k));
                                        assert(area_end_value(&before_areas[k])
                                            <= addr_to_usize(area_start)
                                            || area_end_value(&before_areas[area_start])
                                                <= addr_to_usize(k));
                                        if addr_to_usize(k) < addr_to_usize(area_start) {
                                            assert(area_end_value(&before_areas[k])
                                                <= addr_to_usize(area_start));
                                            assert(false);
                                        } else if addr_to_usize(area_start)
                                            < addr_to_usize(k)
                                        {
                                            assert(area_end_value(&before_areas[area_start])
                                                <= addr_to_usize(k));
                                            assert(false);
                                        } else {
                                            crate::set::extend::lemma_distinct_keys_distinct_addr::<B>(
                                                &self.areas,
                                                area_start,
                                                k,
                                            );
                                            assert(false);
                                        }
                                    }
                                    assert(false);
                                }
                            }
                            if areas_cover(before_areas, x)
                                && !(rel_start <= x && x < rel_end)
                            {
                                let k = choose|k: B::Addr|
                                    before_areas.dom().contains(k)
                                    && area_covers_value(&before_areas[k], x);
                                assert(final_areas.dom().contains(k));
                                if k == area_start {
                                    assert(x < area_end_value(&before_areas[k]));
                                    assert(x < area_end_value(&before_areas[area_start])
                                        - additional_size as int);
                                    assert(area_covers_value(&final_areas[k], x));
                                } else {
                                    assert(final_areas[k] == before_areas[k]);
                                    assert(area_covers_value(&final_areas[k], x));
                                }
                                assert(areas_cover(final_areas, x));
                            }
                        };
                    };
                    assert(final(self).view_ok());
                }
                Ok(())
            }
            Err(MappingError::BadState) => {
                #[cfg(verus_only)]
                proof! {
                    let ghost final_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
                    assert(crate::area_same_metadata(
                        &before_areas[area_start],
                        &final_areas[area_start],
                    ));
                    assert(final_areas.dom() == before_areas.dom());
                    assert(final_areas == before_areas.insert(
                        area_start,
                        final_areas[area_start],
                    ));
                    assert forall|other: B::Addr|
                        before_areas.dom().contains(other) && other != area_start
                        implies final_areas[other] == before_areas[other]
                    by {};
                    assert(areas_metadata_preserved(before_areas, final_areas));
                    assert(additional_size > 0);
                    assert(additional_size < area_size(&before_areas[area_start]));
                    assert(area_start_value(&before_areas[area_start])
                        < area_end_value(&before_areas[area_start])
                            - additional_size as int);
                    assert(self.gaps.root == before_gaps.root);
                    assert(self.gaps.tail_start == before_gaps.tail_start);
                    assert(areas_well_formed(final_areas)) by {
                        assert forall|key: B::Addr|
                            #[trigger] final_areas.dom().contains(key)
                            implies {
                                &&& area_start_value(&final_areas[key])
                                    == addr_to_usize(key)
                                &&& area_nonempty(&final_areas[key])
                            }
                        by {
                            assert(crate::area_same_metadata(
                                &before_areas[key],
                                &final_areas[key],
                            ));
                        };
                        assert forall|left: B::Addr, right: B::Addr|
                            #[trigger] final_areas.dom().contains(left)
                                && #[trigger] final_areas.dom().contains(right)
                                && addr_to_usize(left) < addr_to_usize(right)
                            implies area_end_value(&final_areas[left])
                                <= area_start_value(&final_areas[right])
                        by {
                            assert(crate::area_same_metadata(
                                &before_areas[left],
                                &final_areas[left],
                            ));
                            assert(crate::area_same_metadata(
                                &before_areas[right],
                                &final_areas[right],
                            ));
                        };
                    };
                    assert forall|x: int|
                        0 <= x && x < usize::MAX as int
                        implies (
                            crate::gaps::gap_index_free(&self.gaps, x)
                                <==> !areas_cover(final_areas, x)
                        )
                    by {
                        assert(crate::gaps::gap_index_free(&self.gaps, x)
                            <==> crate::gaps::gap_index_free(&before_gaps, x));
                        assert(crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !areas_cover(before_areas, x));
                        assert(areas_cover(final_areas, x)
                            <==> areas_cover(before_areas, x));
                    };
                    assert(self.view_ok());
                }
                Err(MappingError::BadState)
            }
            Err(MappingError::InvalidParam) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                Err(MappingError::InvalidParam)
            }
            Err(MappingError::AlreadyExists) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                Err(MappingError::AlreadyExists)
            }
            Err(MappingError::NeedsRepair) => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                Err(MappingError::NeedsRepair)
            }
        }
    }
}
