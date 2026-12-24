use super::*;

#[cfg(verus_only)]
verus! {
use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use crate::{area_start, area_subrange, area_valid};
use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::set::Set;
use vstd::std_specs::btree::{btree_map_get_ensures, btree_map_inv, key_obeys_cmp_spec};
use vstd::std_specs::cmp::OrdSpec;

/// The outcome of the audited first-key query, mirroring the trait contract.
pub open spec fn clear_first_contract<B: MappingBackend>(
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
pub open spec fn clear_successor_contract<B: MappingBackend>(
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

/// Traversal state shared by the validation and unmapping passes.
///
/// `visited` is the ascending sequence of keys already handled. `next` is the
/// key the audited first/successor cursor will present next. The invariant
/// says that every key below `next` has been visited, and that `None` means
/// every key in the map has been visited.
pub open spec fn clear_traversal_ok<B: MappingBackend>(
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

/// A strictly decreasing measure for the cursor walk: addresses increase
/// strictly along the walk, and `None` has measure zero.
pub open spec fn clear_remaining_measure<B: MappingBackend>(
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

proof fn lemma_clear_same_addr_cmp_equal<B: MappingBackend>(
    a: B::Addr,
    b: B::Addr,
)
    requires
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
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

proof fn lemma_clear_same_addr_keys_equal<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    a: B::Addr,
    b: B::Addr,
)
    requires
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        btree_map_inv(areas),
        areas@.contains_key(a),
        areas@.contains_key(b),
        addr_to_usize(a) == addr_to_usize(b),
    ensures
        a == b,
{
    lemma_clear_same_addr_cmp_equal::<B>(a, b);
    assert(a.cmp_spec(&b) == core::cmp::Ordering::Equal);
    if a != b {
        assert(areas@.contains_key(a));
        assert(areas@.contains_key(b));
        assert(a.cmp_spec(&b) == core::cmp::Ordering::Equal);
        assert(false);
    }
}

proof fn lemma_clear_get_area<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
    result: Option<&MemoryArea<B>>,
)
    requires
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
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
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(area_start_value(value) < area_end_value(value));
            assert(area_valid(value));
        },
        None => {
            assert(areas@.contains_key(key));
            lemma_clear_same_addr_cmp_equal::<B>(key, key);
            assert(key.cmp_spec(&key) == core::cmp::Ordering::Equal);
            assert(false);
        },
    }
}

proof fn lemma_clear_area_subrange<B: MappingBackend>(
    area: &MemoryArea<B>,
    start: B::Addr,
    size: usize,
)
    requires
        area_valid(area),
        start == area_start(area),
        size as int == area_end_value(area) - area_start_value(area),
    ensures
        area_subrange(area, start, size),
{
    assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
    assert(area_start_value(area) <= addr_to_usize(start));
    assert(addr_to_usize(start) + size as int <= area_end_value(area));
    assert(area_subrange(area, start, size));
}

proof fn lemma_clear_traversal_start<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    first: Option<B::Addr>,
)
    requires
        clear_first_contract(areas, first),
    ensures
        clear_traversal_ok(areas@, Seq::empty(), first),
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

proof fn lemma_clear_traversal_step<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    visited: Seq<B::Addr>,
    key: B::Addr,
    successor: Option<B::Addr>,
)
    requires
        clear_traversal_ok(areas@, visited, Some(key)),
        clear_successor_contract(areas, key, successor),
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
        vstd::laws_cmp::obeys_cmp::<B::Addr>(),
        key_obeys_cmp_spec::<B::Addr>(),
        btree_map_inv(areas),
    ensures
        clear_traversal_ok(areas@, visited.push(key), successor),
        clear_remaining_measure::<B>(successor)
            < clear_remaining_measure::<B>(Some(key)),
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
                    lemma_clear_same_addr_keys_equal::<B>(areas, key, k);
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
            assert(clear_traversal_ok(areas@, visited.push(key), Some(found)));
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
                    lemma_clear_same_addr_keys_equal::<B>(areas, key, k);
                    assert(k == key);
                    vstd::seq_lib::lemma_seq_contains_after_push(visited, key, key);
                    assert(visited.push(key).contains(key));
                } else {
                    assert(addr_to_usize(key) < addr_to_usize(k));
                    assert(addr_to_usize(k) <= addr_to_usize(key));
                    assert(false);
                }
            };
            assert(clear_traversal_ok(areas@, visited.push(key), None));
        },
    }
    assert(clear_remaining_measure::<B>(successor)
        < clear_remaining_measure::<B>(Some(key)));
}

proof fn lemma_clear_traversal_complete<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    visited: Seq<B::Addr>,
    next: Option<B::Addr>,
)
    requires
        clear_traversal_ok(areas@, visited, next),
        next is None,
    ensures
        forall|k: B::Addr| #[trigger] areas@.contains_key(k)
            ==> visited.contains(k),
{
    assert forall|k: B::Addr| areas@.contains_key(k)
        implies visited.contains(k) by {};
}

proof fn lemma_clear_set_len_two<A>(s: Set<A>, a: A, b: A)
    requires
        s.contains(a),
        s.contains(b),
        a != b,
    ensures
        s.len() >= 2,
{
    let s2 = s.remove(a);
    assert(s2.contains(b));
    vstd::set::lemma_set_remove_len(s, a);
    vstd::set::lemma_set_contains_len(s2, b);
}
}

impl<B: MappingBackend> MemorySet<B> {
    /// Remove all memory areas and the underlying mappings.
    ///
    /// All backends are preflighted in ascending area order before the first
    /// unmap.  The unmap pass likewise runs in ascending area order; a failure
    /// before any unmap succeeds returns the backend error, while a failure
    /// after an earlier unmap succeeded reports [`MappingError::NeedsRepair`].
    /// In both failure cases the published area/gap metadata stays intact even
    /// though earlier backend unmaps may already have executed.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_clear_transaction_outcome")]
                match ret {
                    Ok(()) => {
                        &&& final(self).view_ok()
                        &&& final(self).view_areas()
                            == Map::<B::Addr, MemoryArea<B>>::empty()
                        &&& forall|x: int|
                            0 <= x && x < usize::MAX as int
                            ==> final(self).view_gap_free(x)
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
                        &&& old(self).view_areas().dom().len() >= 2
                    },
                    Err(_) => false,
                },
        )
    )]
    pub fn clear(
        &mut self,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof! {
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            assert(btree_map_inv(&self.areas));
            assert(areas_well_formed(self.view_areas()));
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert(self.view_ok());
        }
        // Preflight every area in ascending key order before any PTE change.
        let mut next = first_key_audit(&self.areas);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost mut visited: Seq<B::Addr> = Seq::empty();
        }
        #[cfg(verus_only)]
        proof! {
            assert(clear_first_contract(&self.areas, next));
            lemma_clear_traversal_start(&self.areas, next);
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    clear_traversal_ok(self.view_areas(), visited, next),
                ensures
                    next is None,
                    clear_traversal_ok(self.view_areas(), visited, next),
                decreases
                    clear_remaining_measure::<B>(next),
            )
        )]
        while let Some(key) = next {
            #[cfg(verus_only)]
            proof! {
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(key_obeys_cmp_spec::<B::Addr>());
                assert(btree_map_inv(&self.areas));
                assert(areas_well_formed(self.view_areas()));
                assert(self.view_ok());
            }
            #[cfg(verus_only)]
            proof_decl! {
                let ghost prev_visited = visited;
            }
            #[cfg(verus_only)]
            proof! {
                assert(next == Some(key));
                assert(self.view_areas().dom().contains(key));
            }
            let area_opt = self.areas.get(&key);
            #[cfg(verus_only)]
            proof! {
                assert(btree_map_get_ensures(&self.areas, &key, area_opt));
            }
            let Some(area) = area_opt else {
                #[cfg(verus_only)]
                proof! {
                    lemma_clear_get_area(&self.areas, key, area_opt);
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                lemma_clear_get_area(&self.areas, key, area_opt);
                assert(area_start_value(area) <= area_end_value(area));
            }
            let start = area.start();
            let size = area.size();
            #[cfg(verus_only)]
            proof! {
                assert(start == area_start(area));
                assert(size as int == area_end_value(area) - area_start_value(area));
                assert(area_valid(area));
                lemma_clear_area_subrange(area, start, size);
            }
            area.validate_unmap_range(start, size, page_table)?;

            let successor = successor_gt_key_audit(&self.areas, key);
            #[cfg(verus_only)]
            proof! {
                assert(clear_successor_contract(&self.areas, key, successor));
                lemma_clear_traversal_step(&self.areas, prev_visited, key, successor);
                visited = prev_visited.push(key);
                assert(clear_traversal_ok(self.view_areas(), visited, successor));
            }
            next = successor;
        }
        #[cfg(verus_only)]
        proof! {
            assert(next is None);
            assert(clear_traversal_ok(self.view_areas(), visited, next));
            lemma_clear_traversal_complete(&self.areas, visited, next);
            assert forall|k: B::Addr|
                self.view_areas().dom().contains(k)
                implies visited.contains(k) by {};
        }

        // Commit the unmaps in the same ascending key order.
        let mut next = first_key_audit(&self.areas);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost mut visited: Seq<B::Addr> = Seq::empty();
        }
        let mut completed_any = false;
        #[cfg(verus_only)]
        proof! {
            assert(clear_first_contract(&self.areas, next));
            lemma_clear_traversal_start(&self.areas, next);
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    self.view_ok(),
                    clear_traversal_ok(self.view_areas(), visited, next),
                    completed_any == (visited.len() > 0),
                ensures
                    next is None,
                    clear_traversal_ok(self.view_areas(), visited, next),
                decreases
                    clear_remaining_measure::<B>(next),
            )
        )]
        while let Some(key) = next {
            #[cfg(verus_only)]
            proof! {
                assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
                assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
                assert(key_obeys_cmp_spec::<B::Addr>());
                assert(btree_map_inv(&self.areas));
                assert(areas_well_formed(self.view_areas()));
                assert(self.view_ok());
            }
            #[cfg(verus_only)]
            proof_decl! {
                let ghost prev_visited = visited;
            }
            #[cfg(verus_only)]
            proof! {
                assert(next == Some(key));
                assert(self.view_areas().dom().contains(key));
            }
            let area_opt = self.areas.get(&key);
            #[cfg(verus_only)]
            proof! {
                assert(btree_map_get_ensures(&self.areas, &key, area_opt));
            }
            let Some(area) = area_opt else {
                #[cfg(verus_only)]
                proof! {
                    lemma_clear_get_area(&self.areas, key, area_opt);
                    assert(false);
                }
                return Err(MappingError::BadState);
            };
            #[cfg(verus_only)]
            proof! {
                lemma_clear_get_area(&self.areas, key, area_opt);
            }
            if let Err(error) = area.unmap_area(context, page_table) {
                #[cfg(verus_only)]
                proof! {
                    assert(error == MappingError::BadState);
                }
                if !completed_any {
                    let outcome = error;
                    #[cfg(verus_only)]
                    proof! {
                        assert(!completed_any);
                        assert(outcome == MappingError::BadState);
                        assert(final(self).view_areas() == old(self).view_areas());
                        assert(final(self).view_ok());
                        assert forall|x: int| final(self).view_gap_free(x)
                            <==> old(self).view_gap_free(x) by {};
                    }
                    return Err(outcome);
                }
                let outcome = MappingError::NeedsRepair;
                #[cfg(verus_only)]
                proof! {
                    assert(completed_any);
                    assert(outcome == MappingError::NeedsRepair);
                    assert(visited.len() > 0);
                    let ghost first_key: B::Addr = visited[0];
                    let ghost current_key: B::Addr = key;
                    assert(self.view_areas().dom().contains(first_key));
                    assert(self.view_areas().dom().contains(current_key));
                    assert(addr_to_usize(first_key) < addr_to_usize(current_key));
                    assert(first_key != current_key) by {
                        if first_key == current_key {
                            assert(false);
                        }
                    };
                    lemma_clear_set_len_two(
                        self.view_areas().dom(),
                        first_key,
                        current_key,
                    );
                    assert(self.view_areas().dom().len() >= 2);
                    assert(final(self).view_areas() == old(self).view_areas());
                    assert(final(self).view_ok());
                    assert forall|x: int| final(self).view_gap_free(x)
                        <==> old(self).view_gap_free(x) by {};
                }
                return Err(outcome);
            }
            let successor = successor_gt_key_audit(&self.areas, key);
            #[cfg(verus_only)]
            proof! {
                assert(clear_successor_contract(&self.areas, key, successor));
                lemma_clear_traversal_step(&self.areas, prev_visited, key, successor);
                visited = prev_visited.push(key);
                assert(clear_traversal_ok(self.view_areas(), visited, successor));
            }
            completed_any = true;
            next = successor;
        }
        #[cfg(verus_only)]
        proof! {
            assert(next is None);
            assert(clear_traversal_ok(self.view_areas(), visited, next));
            lemma_clear_traversal_complete(&self.areas, visited, next);
            assert forall|k: B::Addr|
                self.view_areas().dom().contains(k)
                implies visited.contains(k) by {};
        }

        let new_gaps = GapIndex::new();
        #[cfg(verus_only)]
        proof! {
            assert(crate::gaps::gap_index_ok(&new_gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies crate::gaps::gap_index_free(&new_gaps, x) by {};
        }
        self.areas.clear();
        self.gaps = new_gaps;
        #[cfg(verus_only)]
        proof! {
            let final_areas = final(self).view_areas();
            assert(final_areas == Map::<B::Addr, MemoryArea<B>>::empty());
            assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
            assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
            assert(key_obeys_cmp_spec::<B::Addr>());
            assert(areas_well_formed(final_areas)) by {
                assert forall|key: B::Addr| #[trigger] final_areas.dom().contains(key)
                    implies {
                        &&& area_start_value(&final_areas[key]) == addr_to_usize(key)
                        &&& area_nonempty(&final_areas[key])
                    }
                by {
                    assert(!final_areas.dom().contains(key));
                };
                assert forall|left: B::Addr, right: B::Addr|
                    #[trigger] final_areas.dom().contains(left)
                        && #[trigger] final_areas.dom().contains(right)
                        && addr_to_usize(left) < addr_to_usize(right)
                    implies area_end_value(&final_areas[left])
                        <= area_start_value(&final_areas[right])
                by {
                    assert(!final_areas.dom().contains(left));
                };
            };
            assert(vstd::std_specs::btree::btree_map_inv(&final(self).areas)) by {
                assert(vstd::std_specs::btree::btree_map_wf(&final(self).areas));
                assert forall|k1: B::Addr, k2: B::Addr|
                    {
                        &&& #[trigger] final_areas.dom().contains(k1)
                        &&& #[trigger] final_areas.dom().contains(k2)
                        &&& k1 != k2
                    } implies !(k1.cmp_spec(&k2) == core::cmp::Ordering::Equal)
                by {
                    assert(!final_areas.dom().contains(k1));
                };
            };
            assert(crate::gaps::gap_index_ok(&final(self).gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies (
                    final(self).view_gap_free(x)
                        <==> !areas_cover(final_areas, x)
                )
            by {
                assert(crate::gaps::index_verification::index_free(
                    &final(self).gaps.root,
                    final(self).gaps.tail_start,
                    x,
                ));
                if areas_cover(final_areas, x) {
                    let key = choose|key: B::Addr|
                        final_areas.dom().contains(key)
                            && area_covers_value(&final_areas[key], x);
                    assert(false);
                }
            };
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies final(self).view_gap_free(x) by {
                assert(crate::gaps::index_verification::index_free(
                    &final(self).gaps.root,
                    final(self).gaps.tail_start,
                    x,
                ));
            };
            assert(final(self).view_ok());
        }
        Ok(())
    }
}
