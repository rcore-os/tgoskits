use super::*;

#[cfg(verus_only)]
verus! {
use crate::area_valid;
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::seq::Seq;
use vstd::std_specs::cmp::{OrdSpec, PartialOrdSpec};
use vstd::std_specs::iter::IteratorSpec;
use super::unmap::unmap_range_covers;

broadcast use {
    vstd::std_specs::btree::group_btree_axioms,
    vstd::std_specs::iter::group_iter_axioms,
};

pub open spec fn remaining_has_key<B: MappingBackend>(
    remaining: Seq<(&B::Addr, &MemoryArea<B>)>,
    key: B::Addr,
) -> bool {
    exists|i: int|
        0 <= i && i < remaining.len() && *remaining[i].0 == key
}

pub proof fn lemma_distinct_key_numeric<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    k1: B::Addr,
    k2: B::Addr,
) requires
    ax_memory_addr::verification::addr_laws::<B::Addr>(),
    vstd::laws_cmp::obeys_cmp::<B::Addr>(),
    vstd::std_specs::btree::btree_map_inv(areas),
    areas@.dom().contains(k1),
    areas@.dom().contains(k2),
    k1 != k2,
ensures
    addr_to_usize(k1) != addr_to_usize(k2),
{
    assert(ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>());
    let ord = k1.cmp_spec(&k2);
    assert(ord == core::cmp::Ordering::Less
        || ord == core::cmp::Ordering::Equal
        || ord == core::cmp::Ordering::Greater);
    if ord == core::cmp::Ordering::Less {
        assert(addr_to_usize(k1) < addr_to_usize(k2));
    } else if ord == core::cmp::Ordering::Equal {
        assert(!(k1.cmp_spec(&k2) == core::cmp::Ordering::Equal));
        assert(false);
    } else {
        assert(addr_to_usize(k1) > addr_to_usize(k2));
    }
}
}

/// Reinstalls the portions of a preimage that were removed by an overlapping
/// map.  This is deliberately backend-driven: `MemorySet` does not assume
/// that physical pages are contiguous or that a page-table clone is
/// available.  A `false` result means the materialized state is indeterminate
/// and callers must quarantine/repair the range.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(old),
            areas_well_formed(old@),
            ax_memory_addr::verification::addr_to_usize(range.start)
                < ax_memory_addr::verification::addr_to_usize(range.end),
        ensures
            #[verifier::proof_note("memory_set_restore_overlapped_mappings")]
            match ret {
                restored => (forall|key: B::Addr| old@.dom().contains(key)
                    ==> !area_overlaps_range(
                        &old@[key],
                        ax_memory_addr::verification::addr_to_usize(range.start),
                        ax_memory_addr::verification::addr_to_usize(range.end),
                    )) ==> restored,
            },
    )
)]
fn restore_overlapped_mappings<B: MappingBackend>(
    old: &BTreeMap<B::Addr, MemoryArea<B>>,
    range: AddrRange<B::Addr>,
    context: &mut B::MutationContext,
    page_table: &mut B::PageTable,
) -> bool {
    #[cfg(verus_only)]
    proof! {
        assert(ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>());
        assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
        assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
        assert(vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>());
        assert(vstd::std_specs::btree::btree_map_inv(old));
        assert(areas_well_formed(old@));
    }
    let mut iter = old.iter();
    #[cfg_attr(
        verus_only,
        verus_spec(
            invariant
                iter.obeys_prophetic_iter_laws(),
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
                ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
                vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                areas_well_formed(old@),
                addr_to_usize(range.start) < addr_to_usize(range.end),
                forall|i: int| 0 <= i && i < iter.remaining().len() ==> (
                    old@.dom().contains(*iter.remaining()[i].0)
                        && old@[*iter.remaining()[i].0]
                            == *iter.remaining()[i].1
                ),
            decreases
                iter.remaining().len(),
        )
    )]
    loop {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_remaining = iter.remaining();
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_remaining == iter.remaining());
            assert(iter.obeys_prophetic_iter_laws());
            assert forall|i: int| 0 <= i && i < before_remaining.len() implies (
                old@.dom().contains(*before_remaining[i].0)
                    && old@[*before_remaining[i].0] == *before_remaining[i].1
            ) by {};
        }
        let next = iter.next();
        match next {
            None => break,
            Some((key, area)) => {
                let _ = key;
                #[cfg(verus_only)]
                proof! {
                    assert(before_remaining.len() > 0);
                    assert(iter.remaining() == before_remaining.drop_first());
                    assert(*key == *before_remaining[0].0);
                    assert(old@.dom().contains(*key));
                    assert(old@[*key] == *area);
                    assert(iter.obeys_prophetic_iter_laws());
                }
                if area.start() >= range.end {
                    break;
                }
                if area.end() <= range.start {
                    continue;
                }
                let start = area.start().max(range.start);
                let end = area.end().min(range.end);
                #[cfg(verus_only)]
                proof! {
                    assert(crate::area_start(area).partial_cmp_spec(&range.end)
                        == Some(core::cmp::Ordering::Less));
                    assert(crate::area_end(area).partial_cmp_spec(&range.start)
                        != Some(core::cmp::Ordering::Less));
                    ax_memory_addr::verification::lemma_addr_lt_matches(
                        crate::area_start(area), range.end
                    );
                    ax_memory_addr::verification::lemma_addr_le_matches(
                        crate::area_end(area), range.start
                    );
                    assert(addr_to_usize(crate::area_start(area))
                        < addr_to_usize(range.end));
                    assert(addr_to_usize(crate::area_end(area))
                        > addr_to_usize(range.start));
                    assert(addr_to_usize(range.start)
                        <= addr_to_usize(range.end));
                    assert(areas_well_formed(old@));
                    assert(area_start_value(area) < area_end_value(area));
                    assert(addr_to_usize(start) == vstd::math::max(
                        addr_to_usize(crate::area_start(area)),
                        addr_to_usize(range.start),
                    ));
                    assert(addr_to_usize(end) == vstd::math::min(
                        addr_to_usize(crate::area_end(area)),
                        addr_to_usize(range.end),
                    ));
                    assert(addr_to_usize(start) < addr_to_usize(end));
                    assert(area_overlaps_range(
                        area,
                        addr_to_usize(range.start),
                        addr_to_usize(range.end),
                    ));
                    assert(area_overlaps_range(
                        &old@[*key],
                        addr_to_usize(range.start),
                        addr_to_usize(range.end),
                    ));
                    assert(exists|k: B::Addr| old@.dom().contains(k)
                        && area_overlaps_range(
                            &old@[k],
                            addr_to_usize(range.start),
                            addr_to_usize(range.end),
                        ));
                }
                let Some(fragment) = AddrRange::try_new(start, end) else {
                    return false;
                };
                if !area.backend().map(
                    fragment.start,
                    fragment.size(),
                    area.flags(),
                    context,
                    page_table,
                ) {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(areas),
            areas_well_formed(areas@),
        ensures
            #[verifier::proof_note("memory_set_rebuild_gaps_from_areas")]
            crate::gaps::gap_index_ok(&ret),
            forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                crate::gaps::gap_index_free(&ret, x) <==> !areas_cover(areas@, x)
            ),
    )
)]
fn rebuild_gaps_from_areas<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
) -> GapIndex {
    let mut gaps = GapIndex::new();
    let mut iter = areas.iter();
    #[cfg(verus_only)]
    proof_decl! {
        let ghost processed: Set<B::Addr> = Set::empty();
    }
    #[cfg(verus_only)]
    proof! {
        assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
        assert(ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>());
        assert(ax_memory_addr::verification::addr_conversion_consistent::<B::Addr>());
        assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
        assert(vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>());
        assert(vstd::std_specs::btree::btree_map_inv(areas));
        assert(areas_well_formed(areas@));
        assert(iter.obeys_prophetic_iter_laws());
        assert(iter.remaining().len() == areas@.dom().len());
        assert(iter.remaining().no_duplicates());
        assert forall|i: int, j: int|
            0 <= i && i < j && j < iter.remaining().len()
            implies addr_to_usize(*iter.remaining()[i].0)
                < addr_to_usize(*iter.remaining()[j].0)
        by {
            let key_seq = iter.remaining().map_values(
                |kv: (&B::Addr, &MemoryArea<B>)| *kv.0,
            );
            assert(key_seq[i].cmp_spec(&key_seq[j]) == core::cmp::Ordering::Less);
        };
        assert forall|i: int| 0 <= i && i < iter.remaining().len() implies (
            areas@.dom().contains(*iter.remaining()[i].0)
                && areas@[*iter.remaining()[i].0] == *iter.remaining()[i].1
        ) by {};
        assert forall|k: B::Addr| areas@.dom().contains(k)
            implies remaining_has_key(iter.remaining(), k) by {
            assert(iter.remaining().contains((&k, &areas@[k])));
        };
        assert(processed.subset_of(areas@.dom()));
        assert(forall|k: B::Addr| processed.contains(k)
            ==> !remaining_has_key(iter.remaining(), k));
        assert(forall|k: B::Addr|
            areas@.dom().contains(k) && !processed.contains(k)
                ==> remaining_has_key(iter.remaining(), k));
        assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
            crate::gaps::gap_index_free(&gaps, x)
                <==> !exists|k: B::Addr| processed.contains(k)
                    && area_covers_value(&areas@[k], x)
        ) by {};
    }
    #[cfg_attr(
        verus_only,
        verus_spec(
            invariant
                iter.obeys_prophetic_iter_laws(),
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
                ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
                ax_memory_addr::verification::addr_conversion_consistent::<B::Addr>(),
                ax_memory_addr::verification::into_usize_obeys::<B::Addr>(),
                vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
                vstd::std_specs::btree::btree_map_inv(areas),
                areas_well_formed(areas@),
                crate::gaps::gap_index_ok(&gaps),
                processed.subset_of(areas@.dom()),
                iter.remaining().no_duplicates(),
                forall|i: int, j: int|
                    0 <= i && i < j && j < iter.remaining().len()
                    ==> addr_to_usize(*iter.remaining()[i].0)
                        < addr_to_usize(*iter.remaining()[j].0),
                forall|i: int| 0 <= i && i < iter.remaining().len() ==> (
                    areas@.dom().contains(*iter.remaining()[i].0)
                        && areas@[*iter.remaining()[i].0]
                            == *iter.remaining()[i].1
                ),
                forall|k: B::Addr| processed.contains(k)
                    ==> !remaining_has_key(iter.remaining(), k),
                forall|k: B::Addr|
                    areas@.dom().contains(k) && !processed.contains(k)
                        ==> remaining_has_key(iter.remaining(), k),
                forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                    crate::gaps::gap_index_free(&gaps, x)
                        <==> !exists|k: B::Addr|
                            #[trigger] processed.contains(k)
                                && area_covers_value(&areas@[k], x)
                ),
            ensures
                iter.remaining().len() == 0,
                crate::gaps::gap_index_ok(&gaps),
                forall|k: B::Addr|
                    areas@.dom().contains(k) ==> processed.contains(k),
                forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                    crate::gaps::gap_index_free(&gaps, x)
                        <==> !areas_cover(areas@, x)
                ),
            decreases
                iter.remaining().len(),
        )
    )]
    loop {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_remaining = iter.remaining();
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_remaining == iter.remaining());
            assert(before_remaining.no_duplicates());
            assert forall|i: int, j: int|
                0 <= i && i < j && j < before_remaining.len()
                implies addr_to_usize(*before_remaining[i].0)
                    < addr_to_usize(*before_remaining[j].0)
            by {};
            assert forall|i: int| 0 <= i && i < before_remaining.len()
                implies (
                    areas@.dom().contains(*before_remaining[i].0)
                        && areas@[*before_remaining[i].0]
                            == *before_remaining[i].1
                )
            by {};
            assert forall|k: B::Addr| processed.contains(k)
                implies !remaining_has_key(before_remaining, k)
            by {};
            assert forall|k: B::Addr|
                areas@.dom().contains(k) && !processed.contains(k)
                implies remaining_has_key(before_remaining, k)
            by {};
        }
        let next = iter.next();
        match next {
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(before_remaining.len() == 0);
                    assert(iter.remaining().len() == 0);
                    assert forall|k: B::Addr|
                        areas@.dom().contains(k) implies processed.contains(k)
                    by {
                        if areas@.dom().contains(k) && !processed.contains(k) {
                            assert(remaining_has_key(before_remaining, k));
                        }
                    };
                    assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                        crate::gaps::gap_index_free(&gaps, x)
                            <==> !areas_cover(areas@, x)
                    ) by {
                        assert(crate::gaps::gap_index_free(&gaps, x)
                            <==> !exists|k: B::Addr| processed.contains(k)
                                && area_covers_value(&areas@[k], x));
                        if areas_cover(areas@, x) {
                            let k = choose|k: B::Addr|
                                areas@.dom().contains(k)
                                    && area_covers_value(&areas@[k], x);
                            assert(processed.contains(k));
                            assert(exists|j: B::Addr| processed.contains(j)
                                && area_covers_value(&areas@[j], x));
                        } else {
                            assert forall|k: B::Addr| processed.contains(k)
                                implies !area_covers_value(&areas@[k], x)
                            by {
                                if processed.contains(k) && area_covers_value(&areas@[k], x) {
                                    assert(areas@.dom().contains(k));
                                    assert(false);
                                }
                            };
                        }
                    };
                }
                break;
            }
            Some((key, area)) => {
                let _ = key;
                #[cfg(verus_only)]
                proof! {
                    assert(before_remaining.len() > 0);
                    assert(iter.remaining() == before_remaining.drop_first());
                    assert(*key == *before_remaining[0].0);
                    assert(areas@.dom().contains(*key));
                    assert(areas@[*key] == *area);
                    assert(!processed.contains(*key));
                    assert(iter.obeys_prophetic_iter_laws());
                }
                let start: usize = area.start().into();
                let end: usize = area.end().into();
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_processed: Set<B::Addr> = processed;
                    let ghost before_gaps: GapIndex = gaps;
                }
                #[cfg(verus_only)]
                proof! {
                    assert(ax_memory_addr::verification::into_usize_obeys::<B::Addr>());
                    assert(ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>());
                    assert(start as int
                        == addr_to_usize(crate::area_start(area)));
                    assert(end as int
                        == addr_to_usize(crate::area_end(area)));
                    assert(area_start_value(area) == start as int);
                    assert(area_end_value(area) == end as int);
                    assert(areas@[*key] == *area);
                    assert(area_start_value(&areas@[*key]) == start as int);
                    assert(area_end_value(&areas@[*key]) == end as int);
                    assert(area_nonempty(&areas@[*key]));
                    assert(area_nonempty(area));
                    assert(start < end);
                    assert(start as int >= 0);
                    assert(end as int <= usize::MAX as int);
                    assert(start as int <= area_start_value(&areas@[*key]));
                    assert(area_end_value(&areas@[*key]) == end as int);
                    assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                        crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !exists|k: B::Addr| before_processed.contains(k)
                                && area_covers_value(&areas@[k], x)
                    ) by {};
                    assert forall|x: int| start as int <= x && x < end as int
                        implies #[trigger] crate::gaps::gap_index_free(&before_gaps, x)
                    by {
                        if exists|k: B::Addr| before_processed.contains(k)
                            && area_covers_value(&areas@[k], x) {
                            let k = choose|k: B::Addr| before_processed.contains(k)
                                && area_covers_value(&areas@[k], x);
                            assert(before_processed.subset_of(areas@.dom()));
                            assert(areas@.dom().contains(k));
                            assert(k != *key);
                            lemma_distinct_key_numeric(areas, k, *key);
                            assert(addr_to_usize(k) != addr_to_usize(*key));
                            if addr_to_usize(k) < addr_to_usize(*key) {
                                assert(area_end_value(&areas@[k])
                                    <= area_start_value(&areas@[*key]));
                                assert(x < area_end_value(&areas@[k]));
                                assert(false);
                            } else {
                                assert(area_end_value(&areas@[*key])
                                    <= area_start_value(&areas@[k]));
                                assert(x < end as int);
                                assert(x >= area_start_value(&areas@[k]));
                                assert(false);
                            }
                        }
                    };
                    assert(crate::gaps::index_verification::occupy_range_is_free(
                        &before_gaps.root,
                        before_gaps.tail_start,
                        start,
                        end,
                    )) by {
                        assert forall|x: int| start as int <= x && x < end as int
                            implies crate::gaps::index_verification::index_free(
                                &before_gaps.root,
                                before_gaps.tail_start,
                                x,
                            )
                        by {
                            assert(0 <= x && x < usize::MAX as int);
                            assert(crate::gaps::gap_index_free(&before_gaps, x));
                        };
                    };
                }
                gaps.occupy(start..end);
                #[cfg(verus_only)]
                proof! {
                    assert(crate::gaps::index_verification::occupy_updates_coverage(
                        &before_gaps.root,
                        before_gaps.tail_start,
                        &gaps.root,
                        gaps.tail_start,
                        start,
                        end,
                    ));
                    processed = before_processed.insert(*key);
                    assert(processed == before_processed.insert(*key));
                    assert(crate::gaps::gap_index_ok(&gaps));
                    assert(processed.subset_of(areas@.dom()));
                    assert forall|i: int, j: int|
                        0 <= i && i < j && j < iter.remaining().len()
                        implies addr_to_usize(*iter.remaining()[i].0)
                            < addr_to_usize(*iter.remaining()[j].0)
                    by {
                        assert(iter.remaining()[i] == before_remaining[i + 1]);
                        assert(iter.remaining()[j] == before_remaining[j + 1]);
                    };
                    assert forall|i: int| 0 <= i && i < iter.remaining().len()
                        implies (
                            areas@.dom().contains(*iter.remaining()[i].0)
                                && areas@[*iter.remaining()[i].0]
                                    == *iter.remaining()[i].1
                        )
                    by {
                        assert(iter.remaining()[i] == before_remaining[i + 1]);
                    };
                    assert(iter.remaining().no_duplicates());
                    assert forall|k: B::Addr| processed.contains(k)
                        implies !remaining_has_key(iter.remaining(), k)
                    by {
                        if k == *key {
                            assert forall|i: int| 0 <= i && i < iter.remaining().len()
                                implies *iter.remaining()[i].0 != *key
                            by {
                                assert(iter.remaining()[i] == before_remaining[i + 1]);
                                assert(addr_to_usize(*iter.remaining()[i].0)
                                    > addr_to_usize(*key));
                            };
                        } else {
                            assert(before_processed.contains(k));
                            assert forall|i: int| 0 <= i && i < iter.remaining().len()
                                implies *iter.remaining()[i].0 != k
                            by {
                                assert(iter.remaining()[i] == before_remaining[i + 1]);
                                assert(!remaining_has_key(before_remaining, k));
                            };
                        }
                    };
                    assert forall|k: B::Addr|
                        areas@.dom().contains(k) && !processed.contains(k)
                        implies remaining_has_key(iter.remaining(), k)
                    by {
                        assert(k != *key);
                        assert(!before_processed.contains(k));
                        assert(remaining_has_key(before_remaining, k));
                        let i = choose|i: int| 0 <= i && i < before_remaining.len()
                            && *before_remaining[i].0 == k;
                        assert(i > 0);
                        assert(iter.remaining()[i - 1] == before_remaining[i]);
                        assert(*iter.remaining()[i - 1].0 == k);
                    };
                    assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                        crate::gaps::gap_index_free(&gaps, x)
                            <==> !exists|k: B::Addr|
                                #[trigger] processed.contains(k)
                                    && area_covers_value(&areas@[k], x)
                    ) by {
                        assert(crate::gaps::gap_index_free(&gaps, x)
                            <==> crate::gaps::gap_index_free(&before_gaps, x)
                                && !(start as int <= x && x < end as int));
                        assert(crate::gaps::gap_index_free(&before_gaps, x)
                            <==> !exists|k: B::Addr| before_processed.contains(k)
                                && area_covers_value(&areas@[k], x));
                        assert(area_covers_value(&areas@[*key], x)
                            <==> (start as int <= x && x < end as int));
                        assert forall|k: B::Addr| processed.contains(k) <==> (
                            before_processed.contains(k) || k == *key
                        ) by {};
                        if exists|k: B::Addr| processed.contains(k)
                            && area_covers_value(&areas@[k], x) {
                            let k = choose|k: B::Addr| processed.contains(k)
                                && area_covers_value(&areas@[k], x);
                            if k == *key {
                                assert(start as int <= x && x < end as int);
                                assert(!crate::gaps::gap_index_free(&gaps, x));
                            } else {
                                assert(before_processed.contains(k));
                                assert(exists|j: B::Addr| before_processed.contains(j)
                                    && area_covers_value(&areas@[j], x));
                                assert(!crate::gaps::gap_index_free(&before_gaps, x));
                                assert(!crate::gaps::gap_index_free(&gaps, x));
                            }
                        } else {
                            assert forall|k: B::Addr| before_processed.contains(k)
                                implies !area_covers_value(&areas@[k], x)
                            by {
                                if before_processed.contains(k)
                                    && area_covers_value(&areas@[k], x) {
                                    assert(processed.contains(k));
                                    assert(exists|j: B::Addr| processed.contains(j)
                                        && area_covers_value(&areas@[j], x));
                                    assert(false);
                                }
                            };
                            assert(crate::gaps::gap_index_free(&before_gaps, x));
                            assert(!(start as int <= x && x < end as int));
                            assert(crate::gaps::gap_index_free(&gaps, x));
                        }
                    };
                }
            }
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(crate::gaps::gap_index_ok(&gaps));
        assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
            crate::gaps::gap_index_free(&gaps, x)
                <==> !areas_cover(areas@, x)
        ) by {};
    }
    gaps
}

/// Restores a saved area map and rebuilds the derived free-gap index from it.
///
/// This is the deterministic metadata rollback used after a backend failure.
/// The rebuilt gap index has the same observable free coverage as the saved
/// preimage; only its internal balanced-tree shape may differ.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::pervasive::obeys_clone_eq::<B::Addr>(),
            vstd::pervasive::obeys_clone_eq::<MemoryArea<B>>(),
            backup is Some ==> (
                vstd::std_specs::btree::btree_map_inv(&backup->0)
                    && areas_well_formed(backup->0@)
            ),
            backup is None ==> set.view_ok(),
        ensures
            #[verifier::proof_note("memory_set_restore_map_backup")]
            final(set).view_ok(),
            match backup {
                Some(areas) => {
                    &&& final(set).view_areas() == areas@
                    &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                        final(set).view_gap_free(x) <==> !areas_cover(areas@, x)
                    )
                },
                None => {
                    &&& final(set).view_areas() == old(set).view_areas()
                    &&& forall|x: int| final(set).view_gap_free(x)
                        <==> old(set).view_gap_free(x)
                },
            },
    )
)]
fn restore_map_backup<B: MappingBackend>(
    set: &mut MemorySet<B>,
    backup: Option<BTreeMap<B::Addr, MemoryArea<B>>>,
) {
    if let Some(old_areas) = backup {
        set.areas = old_areas;
        set.gaps = rebuild_gaps_from_areas(&set.areas);
        #[cfg(verus_only)]
        proof! {
            assert(vstd::std_specs::btree::btree_map_inv(&set.areas));
            assert(areas_well_formed(set.view_areas()));
            assert(crate::gaps::gap_index_ok(&set.gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                set.view_gap_free(x) <==> !areas_cover(set.view_areas(), x)
            ) by {};
            assert(set.view_ok());
        }
    } else {
        #[cfg(verus_only)]
        proof! {
            assert(set.view_ok());
        }
    }
}

impl<B: MappingBackend> MemorySet<B> {
    /// Add a new memory mapping.
    ///
    /// The mapping is represented by a [`MemoryArea`].
    ///
    /// If the new area overlaps with any existing area, the behavior is
    /// determined by the `unmap_overlap` parameter. If it is `true`, the
    /// overlapped regions will be unmapped first. Otherwise, it returns an
    /// error.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_map_transactional_metadata")]
                match ret {
                    Ok(()) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        let new_key = crate::area_start(&area);
                        &&& final(self).view_ok()
                        &&& new_areas.dom().contains(new_key)
                        &&& new_areas[new_key] == area
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            areas_cover(new_areas, x) <==> (
                                areas_cover(old_areas, x)
                                    || area_covers_value(&area, x)
                            )
                        )
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            final(self).view_gap_free(x) <==> (
                                old(self).view_gap_free(x)
                                    && !area_covers_value(&area, x)
                            )
                        )
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        )
                    },
                    Err(MappingError::AlreadyExists) => {
                        &&& crate::area_start_value(&area)
                            < crate::area_end_value(&area)
                        &&& areas_overlap_range(
                            old(self).view_areas(),
                            crate::area_start_value(&area),
                            crate::area_end_value(&area),
                        )
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        )
                    },
                    Err(MappingError::BadState) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        )
                    },
                    Err(MappingError::NeedsRepair) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                        )
                    },
                },
                crate::area_start_value(&area) >= crate::area_end_value(&area)
                    ==> ret == Err(MappingError::InvalidParam),
                areas_overlap_range(
                    old(self).view_areas(),
                    crate::area_start_value(&area),
                    crate::area_end_value(&area),
                ) && !unmap_overlap
                    ==> ret == Err(MappingError::AlreadyExists),
        )
    )]
    pub fn map(
        &mut self,
        area: MemoryArea<B>,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
        unmap_overlap: bool,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost old_gaps: GapIndex = self.gaps;
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(crate::gaps::gap_index_ok(&old_gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                crate::gaps::gap_index_free(&old_gaps, x)
                    <==> self.view_gap_free(x)
            ) by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                crate::gaps::gap_index_free(&old_gaps, x)
                    <==> !areas_cover(old_areas, x)
            ) by {};
            assert(old_areas == old(self).view_areas());
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                crate::gaps::gap_index_free(&old_gaps, x)
                    <==> old(self).view_gap_free(x)
            ) by {};
        }
        if area.va_range().is_empty() {
            #[cfg(verus_only)]
            proof! {
                assert(crate::area_start_value(&area)
                    >= crate::area_end_value(&area));
                assert(self.view_ok());
                assert(self.view_areas() == old(self).view_areas());
                assert forall|x: int| self.view_gap_free(x)
                    <==> old(self).view_gap_free(x) by {};
            }
            return Err(MappingError::InvalidParam);
        }
        let area_start = area.start();
        let area_size = area.size();
        let area_range = area.va_range();
        #[cfg(verus_only)]
        proof! {
            assert(area_start == crate::area_start(&area));
            assert(area_start_value(&area) < area_end_value(&area));
            assert(area_size as int
                == area_end_value(&area) - area_start_value(&area));
            assert(area_size > 0);
            assert(area_start_value(&area) == addr_to_usize(area_start));
            assert(area_end_value(&area) == area_start_value(&area)
                + area_size as int);
            assert(area_valid(&area));
        }
        let overlaps = self.overlaps(area.va_range());
        #[cfg(verus_only)]
        proof! {
            assert(overlaps == areas_overlap_range(
                old_areas,
                area_start_value(&area),
                area_end_value(&area),
            ));
        }
        let backup = if overlaps {
            Some(super::clone_areas_audit(&self.areas))
        } else {
            None
        };
        #[cfg(verus_only)]
        proof! {
            assert(backup is Some ==> backup->0@ == old_areas);
            assert(backup is Some ==>
                vstd::std_specs::btree::btree_map_inv(&backup->0));
            assert(backup is Some ==> backup->0@ == old(self).view_areas());
        }
        if overlaps {
            if unmap_overlap {
                self.unmap(area_start, area_size, context, page_table)?;
                #[cfg(verus_only)]
                proof! {
                    let ghost s = addr_to_usize(area_start);
                    let ghost e = s + area_size as int;
                    assert(s == area_start_value(&area));
                    assert(e == area_end_value(&area));
                    assert(s < e);
                    assert(e <= usize::MAX as int);
                    assert(self.view_ok());
                    assert forall|k: B::Addr|
                        self.view_areas().dom().contains(k)
                        implies !area_overlaps_range(&self.view_areas()[k], s, e)
                    by {
                        assert(!(area_start_value(&self.view_areas()[k]) < e
                            && s < area_end_value(&self.view_areas()[k])));
                        if area_overlaps_range(&self.view_areas()[k], s, e) {
                            assert(vstd::math::max(
                                area_start_value(&self.view_areas()[k]), s
                            ) < vstd::math::min(
                                area_end_value(&self.view_areas()[k]), e
                            ));
                            assert(false);
                        }
                    };
                    assert(!areas_overlap_range(self.view_areas(), s, e)) by {
                        if areas_overlap_range(self.view_areas(), s, e) {
                            let k = choose|k: B::Addr|
                                self.view_areas().dom().contains(k)
                                    && area_overlaps_range(
                                        &self.view_areas()[k], s, e
                                    );
                            assert(false);
                        }
                    };
                    assert forall|x: int| 0 <= x && x < usize::MAX as int
                        && s <= x && x < e
                        implies self.view_gap_free(x)
                    by {};
                    assert forall|x: int| 0 <= x && x < usize::MAX as int
                        implies (
                            self.view_gap_free(x) <==> (
                                crate::gaps::gap_index_free(&old_gaps, x)
                                    || (s <= x && x < e)
                            )
                        )
                    by {
                        assert(unmap_range_covers(s, e, x)
                            <==> (s <= x && x < e));
                        assert(self.view_gap_free(x) <==> (
                            crate::gaps::gap_index_free(&old_gaps, x)
                                || unmap_range_covers(s, e, x)
                        ));
                    };
                    assert forall|x: int| 0 <= x && x < usize::MAX as int
                        implies (
                            areas_cover(self.view_areas(), x) <==> (
                                areas_cover(old_areas, x)
                                    && !(s <= x && x < e)
                            )
                        )
                    by {
                        assert(areas_cover(self.view_areas(), x) <==> (
                            !self.view_gap_free(x)
                        ));
                        assert(areas_cover(old_areas, x) <==> (
                            !crate::gaps::gap_index_free(&old_gaps, x)
                        ));
                    };
                    assert forall|x: int| 0 <= x && x < usize::MAX as int
                        implies (
                            self.view_gap_free(x) <==> (
                                crate::gaps::gap_index_free(&old_gaps, x)
                                    || (area_start_value(&area) <= x
                                        && x < area_end_value(&area))
                            )
                        )
                    by {};
                    assert forall|x: int| 0 <= x && x < usize::MAX as int
                        implies (
                            areas_cover(self.view_areas(), x) <==> (
                                areas_cover(old_areas, x)
                                    && !(area_start_value(&area) <= x
                                        && x < area_end_value(&area))
                            )
                        )
                    by {};
                }
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert(overlaps);
                    assert(areas_overlap_range(
                        old_areas,
                        area_start_value(&area),
                        area_end_value(&area),
                    ));
                }
                return Err(MappingError::AlreadyExists);
            }
        } else {
            // Give the backend a read-only chance to reject a fresh mapping
            // before any PTE is written.  Overlapping MAP_FIXED replacement
            // intentionally skips this check because the existing leaves are
            // expected to be present until the unmap phase above completes.
            area.validate_map(page_table)?;
            #[cfg(verus_only)]
            proof! {
                assert(self.view_areas() == old_areas);
                assert(!areas_overlap_range(
                    old_areas,
                    area_start_value(&area),
                    area_end_value(&area),
                ));
                assert(self.view_ok());
                assert forall|x: int| 0 <= x && x < usize::MAX as int
                    && area_start_value(&area) <= x
                    && x < area_end_value(&area)
                    implies self.view_gap_free(x)
                by {
                    if areas_cover(old_areas, x) {
                        let k = choose|k: B::Addr|
                            old_areas.dom().contains(k)
                                && area_covers_value(&old_areas[k], x);
                        assert(area_overlaps_range(
                            &old_areas[k],
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        assert(areas_overlap_range(
                            old_areas,
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        assert(false);
                    }
                };
                assert forall|x: int| 0 <= x && x < usize::MAX as int
                    implies (
                        self.view_gap_free(x) <==> (
                            crate::gaps::gap_index_free(&old_gaps, x)
                                || (area_start_value(&area) <= x
                                    && x < area_end_value(&area))
                        )
                    )
                by {
                    if area_start_value(&area) <= x
                        && x < area_end_value(&area)
                    {
                        assert(self.view_gap_free(x));
                    } else {
                        assert(self.view_gap_free(x) <==> (
                            crate::gaps::gap_index_free(&old_gaps, x)
                        ));
                    }
                };
                assert forall|x: int| 0 <= x && x < usize::MAX as int
                    implies (
                        areas_cover(self.view_areas(), x) <==> (
                            areas_cover(old_areas, x)
                                && !(area_start_value(&area) <= x
                                    && x < area_end_value(&area))
                        )
                    )
                by {
                    if area_start_value(&area) <= x
                        && x < area_end_value(&area)
                    {
                        if areas_cover(old_areas, x) {
                            let k = choose|k: B::Addr|
                                old_areas.dom().contains(k)
                                    && area_covers_value(&old_areas[k], x);
                            assert(area_overlaps_range(
                                &old_areas[k],
                                area_start_value(&area),
                                area_end_value(&area),
                            ));
                            assert(areas_overlap_range(
                                old_areas,
                                area_start_value(&area),
                                area_end_value(&area),
                            ));
                            assert(false);
                        }
                    }
                };
            }
        }

        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(!areas_overlap_range(
                self.view_areas(),
                area_start_value(&area),
                area_end_value(&area),
            ));
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                && area_start_value(&area) <= x
                && x < area_end_value(&area)
                implies self.view_gap_free(x)
            by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies (
                    self.view_gap_free(x) <==> (
                        crate::gaps::gap_index_free(&old_gaps, x)
                            || (area_start_value(&area) <= x
                                && x < area_end_value(&area))
                    )
                )
            by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies (
                    areas_cover(self.view_areas(), x) <==> (
                        areas_cover(old_areas, x)
                            && !(area_start_value(&area) <= x
                                && x < area_end_value(&area))
                    )
                )
            by {};
        }

        let area_backend = area.backend().clone();
        if let Err(error) = area.map_area(context, page_table) {
            #[cfg(verus_only)]
            proof! {
                assert(error == MappingError::BadState);
            }
            // `map` is allowed to fail after writing a prefix.  Try the
            // backend's inverse first; if that cannot prove a complete
            // rollback, preserve the explicit NeedsRepair state instead of
            // returning an ordinary error with a dangling PTE.
            let reverted_new = area_backend.unmap(area_start, area_size, context, page_table);
            let restored_old = match backup.as_ref() {
                Some(old_areas) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(old_areas@ == old(self).view_areas());
                        assert(areas_well_formed(old_areas@));
                        assert(area_range.start == crate::area_start(&area));
                        assert(area_range.end == crate::area_end(&area));
                        assert(addr_to_usize(area_range.start)
                            < addr_to_usize(area_range.end));
                    }
                    restore_overlapped_mappings(old_areas, area_range, context, page_table)
                }
                None => true,
            };
            let needs_repair = !reverted_new || !restored_old;
            restore_map_backup(self, backup);
            #[cfg(verus_only)]
            proof! {
                assert(self.view_ok());
                assert(self.view_areas() == old_areas);
                assert(old_areas == old(self).view_areas());
                assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                    crate::gaps::gap_index_free(&old_gaps, x)
                        <==> old(self).view_gap_free(x)
                ) by {};
                assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                    self.view_gap_free(x) <==> old(self).view_gap_free(x)
                ) by {
                    assert(self.view_gap_free(x) <==> !areas_cover(old_areas, x));
                    assert(old(self).view_gap_free(x) <==> !areas_cover(old_areas, x));
                };
                assert(self.view_areas() == old(self).view_areas());
                assert(final(self).view_ok());
                assert(final(self).view_areas() == old(self).view_areas());
                assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                    final(self).view_gap_free(x) <==> old(self).view_gap_free(x)
                ) by {};
            }
            return Err(if needs_repair {
                MappingError::NeedsRepair
            } else {
                error
            });
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.view_ok());
            assert(!areas_overlap_range(
                self.view_areas(),
                area_start_value(&area),
                area_end_value(&area),
            ));
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                && area_start_value(&area) <= x
                && x < area_end_value(&area)
                implies self.view_gap_free(x)
            by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies (
                    self.view_gap_free(x) <==> (
                        crate::gaps::gap_index_free(&old_gaps, x)
                            || (area_start_value(&area) <= x
                                && x < area_end_value(&area))
                    )
                )
            by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies (
                    areas_cover(self.view_areas(), x) <==> (
                        areas_cover(old_areas, x)
                            && !(area_start_value(&area) <= x
                                && x < area_end_value(&area))
                    )
                )
            by {};
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost pre_insert_areas: Map<B::Addr, MemoryArea<B>>
                = self.view_areas();
            let ghost pre_occupy_gaps: GapIndex = self.gaps;
        }
        #[cfg(verus_only)]
        proof! {
            assert(pre_insert_areas == self.view_areas());
            assert(!areas_overlap_range(
                pre_insert_areas,
                area_start_value(&area),
                area_end_value(&area),
            ));
            assert(areas_well_formed(pre_insert_areas));
            assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                crate::gaps::gap_index_free(&pre_occupy_gaps, x)
                    <==> !areas_cover(pre_insert_areas, x)
            ) by {};
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                && area_start_value(&area) <= x
                && x < area_end_value(&area)
                implies crate::gaps::gap_index_free(&pre_occupy_gaps, x)
            by {};
        }
        let insert_result = self.areas.insert(area_start, area);
        if insert_result.is_some() {
            // This should be impossible after the overlap removal, but avoid
            // an assertion in a recovery path.  Restore both the newly mapped
            // range and the old metadata if an allocator/tree invariant is
            // violated.
            #[cfg(verus_only)]
            proof! {
                let stored_key = choose|k: B::Addr|
                    pre_insert_areas.dom().contains(k)
                        && area_start.cmp_spec(&k) == core::cmp::Ordering::Equal;
                assert(pre_insert_areas.dom().contains(stored_key));
                assert(area_start.cmp_spec(&stored_key) == core::cmp::Ordering::Equal);
                assert(addr_to_usize(area_start) == addr_to_usize(stored_key));
                assert(area_start_value(&pre_insert_areas[stored_key])
                    == addr_to_usize(stored_key));
                assert(area_nonempty(&pre_insert_areas[stored_key]));
                assert(area_start_value(&pre_insert_areas[stored_key])
                    == area_start_value(&area));
                assert(area_overlaps_range(
                    &pre_insert_areas[stored_key],
                    area_start_value(&area),
                    area_end_value(&area),
                ));
                assert(areas_overlap_range(
                    pre_insert_areas,
                    area_start_value(&area),
                    area_end_value(&area),
                ));
                assert(false);
            }
            let reverted_new = area_backend.unmap(area_start, area_size, context, page_table);
            let restored_old = match backup.as_ref() {
                Some(old_areas) => {
                    restore_overlapped_mappings(old_areas, area_range, context, page_table)
                }
                None => true,
            };
            let needs_repair = !(reverted_new && restored_old);
            restore_map_backup(self, backup);
            return Err(if needs_repair {
                MappingError::NeedsRepair
            } else {
                MappingError::BadState
            });
        }
        #[cfg(verus_only)]
        proof! {
            assert(insert_result is None);
            assert(self.view_areas() == pre_insert_areas.insert(area_start, area));
            assert(vstd::std_specs::btree::btree_map_inv(&self.areas));
            assert(!pre_insert_areas.dom().contains(area_start));
            assert(area_start_value(&self.view_areas()[area_start])
                == addr_to_usize(area_start));
            assert(crate::gaps::gap_index_ok(&self.gaps));
        }
        let occ_start: usize = area_start.into();
        let occ_end_opt = area_start.checked_add(area_size);
        #[cfg(verus_only)]
        proof! {
            assert(occ_start as int == area_start_value(&area));
            assert(occ_start as int == addr_to_usize(area_start));
            assert(addr_to_usize(area_start) + area_size as int
                == area_end_value(&area));
            assert(addr_to_usize(area_start) + area_size as int
                <= usize::MAX as int);
            assert(occ_end_opt is Some);
        }
        let occ_end_addr = occ_end_opt.ok_or(MappingError::InvalidParam)?;
        let occ_end: usize = occ_end_addr.into();
        #[cfg(verus_only)]
        proof! {
            assert(occ_end as int == area_end_value(&area));
            assert(occ_start < occ_end);
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert forall|x: int| occ_start as int <= x && x < occ_end as int
                implies crate::gaps::gap_index_free(&self.gaps, x)
            by {
                assert(area_start_value(&area) <= x
                    && x < area_end_value(&area));
                assert(crate::gaps::gap_index_free(&pre_occupy_gaps, x));
            };
            assert(crate::gaps::index_verification::occupy_range_is_free(
                &self.gaps.root,
                self.gaps.tail_start,
                occ_start,
                occ_end,
            )) by {
                assert forall|x: int| occ_start as int <= x && x < occ_end as int
                    implies crate::gaps::index_verification::index_free(
                        &self.gaps.root,
                        self.gaps.tail_start,
                        x,
                    )
                by {
                    assert(crate::gaps::gap_index_free(&self.gaps, x));
                };
            };
        }
        self.gaps.occupy(occ_start..occ_end);
        #[cfg(verus_only)]
        proof! {
            let final_areas = final(self).view_areas();
            assert(final_areas == pre_insert_areas.insert(area_start, area));
            assert(insert_result is None);
            assert(!pre_insert_areas.dom().contains(area_start));
            assert(crate::gaps::index_verification::occupy_updates_coverage(
                &pre_occupy_gaps.root,
                pre_occupy_gaps.tail_start,
                &final(self).gaps.root,
                final(self).gaps.tail_start,
                occ_start,
                occ_end,
            ));
            assert(crate::gaps::gap_index_ok(&final(self).gaps));
            assert(area_start_value(&final_areas[area_start])
                == addr_to_usize(area_start));
            assert(area_nonempty(&final_areas[area_start]));
            assert(areas_well_formed(final_areas)) by {
                assert forall|key: B::Addr|
                    #[trigger] final_areas.dom().contains(key)
                    implies (
                        area_start_value(&final_areas[key]) == addr_to_usize(key)
                        && area_nonempty(&final_areas[key])
                    )
                by {
                    if key == area_start {
                        assert(final_areas[key] == area);
                    } else {
                        assert(pre_insert_areas.dom().contains(key));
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
                        assert(right != area_start);
                        assert(pre_insert_areas.dom().contains(right));
                        let right_area = pre_insert_areas[right];
                        assert(final_areas[right] == right_area);
                        assert(!areas_overlap_range(
                            pre_insert_areas,
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        if area_end_value(&area) > area_start_value(&right_area) {
                            assert(area_overlaps_range(
                                &right_area,
                                area_start_value(&area),
                                area_end_value(&area),
                            ));
                            assert(false);
                        }
                    } else if right == area_start {
                        assert(pre_insert_areas.dom().contains(left));
                        let left_area = pre_insert_areas[left];
                        assert(final_areas[left] == left_area);
                        assert(!areas_overlap_range(
                            pre_insert_areas,
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        if area_start_value(&area) < area_end_value(&left_area) {
                            assert(area_overlaps_range(
                                &left_area,
                                area_start_value(&area),
                                area_end_value(&area),
                            ));
                            assert(false);
                        }
                    } else {
                        assert(pre_insert_areas.dom().contains(left));
                        assert(pre_insert_areas.dom().contains(right));
                    }
                };
            };
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                areas_cover(final_areas, x) <==> (
                    areas_cover(pre_insert_areas, x)
                        || area_covers_value(&area, x)
                )
            ) by {
                if area_covers_value(&area, x) {
                    assert(final_areas.dom().contains(area_start));
                    assert(final_areas[area_start] == area);
                    assert(areas_cover(final_areas, x));
                }
                if areas_cover(final_areas, x) {
                    let k = choose|k: B::Addr|
                        final_areas.dom().contains(k)
                            && area_covers_value(&final_areas[k], x);
                    if k == area_start {
                        assert(final_areas[k] == area);
                        assert(area_covers_value(&area, x));
                    } else {
                        assert(pre_insert_areas.dom().contains(k));
                        assert(final_areas[k] == pre_insert_areas[k]);
                        assert(areas_cover(pre_insert_areas, x));
                    }
                }
                if areas_cover(pre_insert_areas, x) {
                    let k = choose|k: B::Addr|
                        pre_insert_areas.dom().contains(k)
                            && area_covers_value(&pre_insert_areas[k], x);
                    assert(k != area_start);
                    assert(final_areas.dom().contains(k));
                    assert(final_areas[k] == pre_insert_areas[k]);
                    assert(areas_cover(final_areas, x));
                }
            };
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                final(self).view_gap_free(x) <==> (
                    !areas_cover(final_areas, x)
                )
            ) by {
                assert(final(self).view_gap_free(x)
                    <==> crate::gaps::gap_index_free(&pre_occupy_gaps, x)
                        && !(occ_start as int <= x && x < occ_end as int));
                assert(crate::gaps::gap_index_free(&pre_occupy_gaps, x)
                    <==> !areas_cover(pre_insert_areas, x));
                assert(area_covers_value(&area, x)
                    <==> (occ_start as int <= x && x < occ_end as int));
            };
            assert(final(self).view_ok());
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                areas_cover(final_areas, x) <==> (
                    areas_cover(old_areas, x)
                        || area_covers_value(&area, x)
                )
            ) by {
                assert(areas_cover(pre_insert_areas, x) <==> (
                    areas_cover(old_areas, x)
                        && !area_covers_value(&area, x)
                ));
            };
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                final(self).view_gap_free(x) <==> (
                    old(self).view_gap_free(x)
                        && !area_covers_value(&area, x)
                )
            ) by {
                assert(final(self).view_gap_free(x)
                    <==> !areas_cover(final_areas, x));
                assert(old(self).view_gap_free(x)
                    <==> !areas_cover(old_areas, x));
            };
            assert(final_areas.dom().contains(crate::area_start(&area)));
            assert(final_areas[crate::area_start(&area)] == area);
        }
        Ok(())
    }
}
