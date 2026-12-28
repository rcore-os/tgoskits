use alloc::{collections::BTreeMap, vec::Vec};
use core::fmt;

use ax_memory_addr::{AddrRange, MemoryAddr};
#[cfg(feature = "verus")]
use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::std_specs::iter::IteratorSpec;

use crate::{MappingBackend, MappingError, MappingResult, MemoryArea, gaps::GapIndex};

mod clear;
mod extend;
mod lookup;
mod map;
mod meta;
mod protect;
mod unmap;

pub(crate) use self::lookup::{
    clone_areas_audit, first_in_range_key_audit, first_key_audit, predecessor_le_key_audit,
    predecessor_lt_key_audit, successor_ge_key_audit, successor_gt_key_audit,
};
#[cfg(verus_only)]
pub(crate) use self::{
    extend::{extend_area_applied, rollback_extend_applied},
    meta::{metadata_areas_contain, metadata_replacement_result},
    protect::{protect_op_valid, protect_result_areas, protect_updates_valid},
    unmap::unmap_areas_result,
};

#[cfg(verus_only)]
verus! {

use crate::verification::{
    area_covers_value, area_end_value, area_nonempty, area_overlaps_range, area_start_value,
    areas_cover, areas_overlap_range, areas_well_formed,
};
use ax_memory_addr::verification::addr_to_usize;
use vstd::map::Map;
use vstd::std_specs::cmp::OrdSpec;

broadcast use vstd::std_specs::iter::group_iter_axioms;

pub closed spec fn set_areas<B: MappingBackend>(
    set: &MemorySet<B>,
) -> vstd::map::Map<B::Addr, MemoryArea<B>> {
    set.areas@
}

pub closed spec fn set_areas_wf<B: MappingBackend>(set: &MemorySet<B>) -> bool {
    vstd::std_specs::btree::btree_map_wf(&set.areas)
}

pub closed spec fn set_areas_inv<B: MappingBackend>(set: &MemorySet<B>) -> bool {
    vstd::std_specs::btree::btree_map_inv(&set.areas)
}

impl<B: MappingBackend> MemorySet<B> {
    pub closed spec fn view_areas(&self) -> Map<B::Addr, MemoryArea<B>> {
        self.areas@
    }

    pub closed spec fn view_len(&self) -> nat {
        self.areas@.dom().len()
    }

    pub closed spec fn view_is_empty(&self) -> bool {
        self.areas@.dom().is_empty()
    }

    pub closed spec fn view_contains(&self, addr: B::Addr) -> bool {
        areas_cover(self.areas@, ax_memory_addr::verification::addr_to_usize(addr))
    }

    #[verifier::prophetic]
    pub closed spec fn view_ok(&self) -> bool {
        &&& ax_memory_addr::verification::addr_laws::<B::Addr>()
        &&& vstd::laws_cmp::obeys_cmp::<B::Addr>()
        &&& vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>()
        &&& vstd::pervasive::obeys_clone_eq::<B::Addr>()
        &&& vstd::pervasive::obeys_clone_eq::<MemoryArea<B>>()
        &&& vstd::std_specs::btree::btree_map_inv(&self.areas)
        &&& areas_well_formed(self.areas@)
        &&& crate::gaps::gap_index_ok(&self.gaps)
        &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> (
            crate::gaps::gap_index_free(&self.gaps, x) <==> !areas_cover(self.areas@, x)
        )
    }

    pub closed spec fn view_find_free_area_matches(
        &self,
        hint: B::Addr,
        size: usize,
        limit: AddrRange<B::Addr>,
        align: usize,
        ret: Option<B::Addr>,
    ) -> bool {
        crate::verification::find_free_area_matches_gap_index::<B>(
            &self.gaps, hint, size, limit, align, ret,
        )
    }

    pub closed spec fn view_gap_free(&self, x: int) -> bool {
        crate::gaps::gap_index_free(&self.gaps, x)
    }
}

#[verifier::prophetic]
pub closed spec fn new_set_contract<B: MappingBackend>(set: &MemorySet<B>) -> bool {
    &&& set.view_ok()
    &&& set.view_areas() == Map::<B::Addr, MemoryArea<B>>::empty()
    &&& set.view_is_empty()
    &&& forall|x: int| 0 <= x && x < usize::MAX as int ==> set.view_gap_free(x)
}

pub proof fn lemma_new_set_contract_view_ok<B: MappingBackend>(set: &MemorySet<B>)
    requires
        new_set_contract(set),
    ensures
        set.view_ok(),
        set.view_is_empty(),
{
}

} // verus!

/// Audited boundary for the unsupported `BTreeMap::range` primitive used to
/// find the greatest published start not exceeding `key`.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(areas),
        ensures
            match ret {
                Some(found) => {
                    &&& areas@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(key)
                    &&& forall|other: B::Addr| #[trigger] areas@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            <= ax_memory_addr::verification::addr_to_usize(key)
                        ==> ax_memory_addr::verification::addr_to_usize(other)
                            <= ax_memory_addr::verification::addr_to_usize(found)
                },
                None => forall|other: B::Addr| #[trigger] areas@.contains_key(other)
                    ==> ax_memory_addr::verification::addr_to_usize(other)
                        > ax_memory_addr::verification::addr_to_usize(key),
            },
    )
)]
fn predecessor_le_key<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<B::Addr> {
    predecessor_le_key_audit(areas, key)
}

/// A container that maintains memory mappings ([`MemoryArea`]).
#[derive(Clone)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct MemorySet<B: MappingBackend> {
    areas: BTreeMap<B::Addr, MemoryArea<B>>,
    gaps: GapIndex,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<B: MappingBackend> MemorySet<B> {
    /// Creates a new memory set.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
                vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
                vstd::pervasive::obeys_clone_eq::<B::Addr>(),
                vstd::pervasive::obeys_clone_eq::<MemoryArea<B>>(),
            ensures
                #[verifier::proof_note("memory_set_new_publishes_empty")]
                new_set_contract(&ret),
                #[verifier::proof_note("memory_set_concrete_virt_addr_contracts")]
                crate::verification::virt_addr_memory_set_contracts(),
        )
    )]
    pub const fn new() -> Self {
        let result = Self {
            areas: BTreeMap::new(),
            gaps: GapIndex::new(),
        };
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_virt_addr_memory_set_laws();
            let empty_areas = Map::<B::Addr, MemoryArea<B>>::empty();
            assert(result.view_areas() == empty_areas);
            assert(vstd::std_specs::btree::btree_map_wf(&result.areas));
            assert(vstd::std_specs::btree::btree_map_inv(&result.areas));
            assert(areas_well_formed(empty_areas)) by {
                assert forall|key: B::Addr|
                    #[trigger] empty_areas.dom().contains(key)
                    implies {
                        &&& area_start_value(&empty_areas[key]) == addr_to_usize(key)
                        &&& area_nonempty(&empty_areas[key])
                    }
                by {};
                assert forall|left: B::Addr, right: B::Addr|
                    #[trigger] empty_areas.dom().contains(left)
                        && #[trigger] empty_areas.dom().contains(right)
                        && addr_to_usize(left) < addr_to_usize(right)
                    implies area_end_value(&empty_areas[left])
                        <= area_start_value(&empty_areas[right])
                by {};
            };
            assert(crate::gaps::gap_index_ok(&result.gaps));
            assert forall|x: int| 0 <= x && x < usize::MAX as int implies (
                crate::gaps::gap_index_free(&result.gaps, x)
                    <==> !areas_cover(empty_areas, x)
            ) by {
                assert(!areas_cover(empty_areas, x)) by {
                    if areas_cover(empty_areas, x) {
                        let k = choose|k: B::Addr|
                            empty_areas.dom().contains(k)
                                && area_covers_value(&empty_areas[k], x);
                        assert(false);
                    }
                };
            };
            assert(result.view_ok());
            assert(result.view_is_empty());
            assert forall|x: int| 0 <= x && x < usize::MAX as int
                implies result.view_gap_free(x)
            by {};
            assert(new_set_contract(&result));
            assert(crate::verification::virt_addr_memory_set_contracts());
        }
        result
    }
}

impl<B: MappingBackend> MemorySet<B> {
    /// Returns the number of memory areas in the memory set.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_metadata_view")]
                match ret {
                    result => result as nat == self.view_len(),
                },
        )
    )]
    pub fn len(&self) -> usize {
        self.areas.len()
    }

    /// Returns `true` if the memory set contains no memory areas.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_metadata_view")]
                match ret {
                    result => result == self.view_is_empty(),
                },
        )
    )]
    pub fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }

    /// Returns the iterator over all memory areas.
    pub fn iter(&self) -> impl Iterator<Item = &MemoryArea<B>> {
        self.areas.values()
    }

    /// Iterates over whole areas overlapping a half-open range in address order.
    pub fn iter_overlapping(
        &self,
        range: AddrRange<B::Addr>,
    ) -> impl Iterator<Item = &MemoryArea<B>> {
        let first = if range.is_empty() {
            range.start
        } else {
            self.areas
                .range(..range.start)
                .next_back()
                .filter(|(_, area)| area.end() > range.start)
                .map_or(range.start, |(&start, _)| start)
        };
        self.areas.range(first..range.end).map(|(_, area)| area)
    }

    /// Restores a metadata preimage after the caller has reverted every
    /// materialized PTE and backend ownership change.
    ///
    /// This method intentionally does not touch the page table: callers must
    /// first prove that the current mapping was detached and that every old
    /// leaf/frame reference was restored.  Keeping that ordering explicit
    /// prevents a metadata rollback from masquerading as a complete rollback.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            requires
                preimage.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_restore_preimage")]
                final(self).view_ok(),
                final(self).view_areas() == preimage.view_areas(),
        )
    )]
    pub fn restore_metadata_preimage(&mut self, preimage: Self) {
        *self = preimage;
    }

    /// Returns whether the given address range overlaps with any existing area.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
                ax_memory_addr::verification::addr_to_usize(range.start)
                    <= ax_memory_addr::verification::addr_to_usize(range.end),
            ensures
                #[verifier::proof_note("memory_set_metadata_view")]
                match ret {
                    result => result == crate::verification::areas_overlap_range(
                        self.view_areas(),
                        ax_memory_addr::verification::addr_to_usize(range.start),
                        ax_memory_addr::verification::addr_to_usize(range.end),
                    ),
                },
        )
    )]
    pub fn overlaps(&self, range: AddrRange<B::Addr>) -> bool {
        if let Some(start) = predecessor_lt_key_audit(&self.areas, range.start) {
            let before_opt = self.areas.get(&start);
            if let Some(before) = before_opt {
                let overlaps = before.va_range().overlaps(range);
                if overlaps {
                    #[cfg(verus_only)]
                    proof! {
                        assert(overlaps);
                        assert(crate::verification::areas_overlap_range(
                            self.view_areas(),
                            ax_memory_addr::verification::addr_to_usize(range.start),
                            ax_memory_addr::verification::addr_to_usize(range.end),
                        ));
                    }
                    return true;
                }
            }
        }
        if let Some(start) = successor_ge_key_audit(&self.areas, range.start) {
            let after_opt = self.areas.get(&start);
            if let Some(after) = after_opt {
                let overlaps = after.va_range().overlaps(range);
                if overlaps {
                    #[cfg(verus_only)]
                    proof! {
                        assert(overlaps);
                        assert(crate::verification::areas_overlap_range(
                            self.view_areas(),
                            ax_memory_addr::verification::addr_to_usize(range.start),
                            ax_memory_addr::verification::addr_to_usize(range.end),
                        ));
                    }
                    return true;
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::areas_overlap_range(
                self.view_areas(),
                ax_memory_addr::verification::addr_to_usize(range.start),
                ax_memory_addr::verification::addr_to_usize(range.end),
            ));
        }
        false
    }

    /// Finds the memory area that contains the given address.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_metadata_view")]
                match ret {
                    Some(area) => {
                        &&& self.view_contains(addr)
                        &&& crate::verification::area_covers_value(
                            area,
                            ax_memory_addr::verification::addr_to_usize(addr),
                        )
                    },
                    None => !self.view_contains(addr),
                },
        )
    )]
    pub fn find(&self, addr: B::Addr) -> Option<&MemoryArea<B>> {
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
                    return Some(area);
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(!self.view_contains(addr));
        }
        None
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts at `max(hint, limit.start)` and treats `limit.end`
    /// as exclusive. `align` must be a nonzero power of two, and `size` must
    /// be a positive multiple of `align`.
    ///
    /// # Returns
    /// Returns the lowest aligned start whose entire range is outside the
    /// published areas. Returns `None` if the request is invalid or no range
    /// fits.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_find_free_area_matches_gap_index")]
                self.view_find_free_area_matches(hint, size, limit, align, ret),
                #[verifier::proof_note("memory_set_find_free_area_matches_direct_enumeration")]
                crate::verification::find_free_area_matches_areas(
                    self.view_areas(), hint, size, limit, align, ret,
                ),
        )
    )]
    pub fn find_free_area(
        &self,
        hint: B::Addr,
        size: usize,
        limit: AddrRange<B::Addr>,
        align: usize,
    ) -> Option<B::Addr> {
        #[cfg(verus_only)]
        proof! {
            assert(crate::gaps::gap_index_ok(&self.gaps));
        }
        let found = self
            .gaps
            .find(hint.max(limit.start).into(), limit.end.into(), size, align);
        #[cfg(verus_only)]
        proof! {
            assert(crate::gaps::index_verification::gap_index_find_returns_lowest_candidate(
                &self.gaps.root,
                self.gaps.tail_start,
                crate::verification::numeric_max_addr(hint, limit.start),
                ax_memory_addr::verification::addr_usize(limit.end),
                size,
                align,
                found,
            ));
        }
        let result = match found {
            Some(offset) => {
                let addr = B::Addr::from(offset);
                #[cfg(verus_only)]
                proof! {
                    assert(addr == ax_memory_addr::verification::usize_to_addr::<B::Addr>(offset));
                    assert(ax_memory_addr::verification::addr_to_usize(addr) == offset as int);
                    assert(ax_memory_addr::verification::addr_usize(addr) == offset);
                }
                Some(addr)
            }
            None => None,
        };
        #[cfg(verus_only)]
        proof! {
            assert(match result {
                Some(addr) => Some(ax_memory_addr::verification::addr_usize(addr)),
                None => None,
            } == found);
            assert(self.view_find_free_area_matches(hint, size, limit, align, result));
            crate::verification::lemma_find_free_area_matches_areas(
                &self.gaps, self.view_areas(), hint, size, limit, align, result,
            );
        }
        result
    }

    /// Publishes metadata without invoking the backend's mapping operation.
    ///
    /// The caller either owns an unpublished address space with prepared PTEs,
    /// or retains a reservation token that retires partially installed leaves
    /// if the subsequent page-table apply fails.
    ///
    /// This is intentionally separate from [`Self::map`]: replaying `map`
    /// after a fork clone has installed child PTEs would reject those exact
    /// leaves as an overlap, while silently skipping the normal map preflight
    /// would weaken every ordinary caller. The caller must retain rollback
    /// ownership for the prepared backend state until this insertion and its
    /// surrounding address-space publication complete.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_insert_prepared_area")]
                match ret {
                    Ok(()) => {
                        let s: int = area_start_value(&area);
                        let e: int = area_end_value(&area);
                        &&& final(self).view_ok()
                        &&& s < e
                        &&& !areas_overlap_range(
                            old(self).view_areas(),
                            s,
                            e,
                        )
                        &&& final(self).view_areas()
                            == old(self).view_areas().insert(
                                crate::area_start(&area),
                                area,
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
                        &&& area_start_value(&area) >= area_end_value(&area)
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x) <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::AlreadyExists) => {
                        &&& final(self).view_ok()
                        &&& area_start_value(&area) < area_end_value(&area)
                        &&& areas_overlap_range(
                            old(self).view_areas(),
                            area_start_value(&area),
                            area_end_value(&area),
                        )
                        &&& final(self).view_areas() == old(self).view_areas()
                        &&& forall|x: int|
                            final(self).view_gap_free(x) <==> old(self).view_gap_free(x)
                    },
                    Err(_) => false,
                }
        )
    )]
    pub fn insert_prepared_area(&mut self, area: MemoryArea<B>) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
            let ghost before_gaps: GapIndex = self.gaps;
        }
        if area.va_range().is_empty() {
            #[cfg(verus_only)]
            proof! {
                assert(area_start_value(&area) >= area_end_value(&area));
            }
            return Err(MappingError::InvalidParam);
        }
        if self.overlaps(area.va_range()) {
            #[cfg(verus_only)]
            proof! {
                assert(areas_overlap_range(
                    self.view_areas(),
                    area_start_value(&area),
                    area_end_value(&area),
                ));
            }
            return Err(MappingError::AlreadyExists);
        }
        let range = area.va_range();
        #[cfg(verus_only)]
        proof! {
            assert(area_start_value(&area) < area_end_value(&area));
            assert(!areas_overlap_range(
                self.view_areas(),
                area_start_value(&area),
                area_end_value(&area),
            ));
            assert(forall|x: int|
                area_start_value(&area) <= x && x < area_end_value(&area)
                ==> self.view_gap_free(x));
        }
        let insert_result = self.areas.insert(area.start(), area);
        if insert_result.is_some() {
            #[cfg(verus_only)]
            proof! {
                let key = crate::area_start(&area);
                assert(before_areas.dom().contains(key));
                assert(area_start_value(&before_areas[key])
                    == area_start_value(&area));
                assert(area_end_value(&before_areas[key])
                    > area_start_value(&before_areas[key]));
                assert(areas_overlap_range(
                    before_areas,
                    area_start_value(&area),
                    area_end_value(&area),
                ));
                assert(false);
            }
            return Err(MappingError::BadState);
        }
        let occ_start: usize = range.start.into();
        let occ_end: usize = range.end.into();
        #[cfg(verus_only)]
        proof! {
            assert(occ_start as int == area_start_value(&area));
            assert(occ_end as int == area_end_value(&area));
            assert(occ_start < occ_end);
            assert(crate::gaps::gap_index_ok(&self.gaps));
            assert forall|x: int|
                occ_start <= x && x < occ_end
                implies crate::gaps::gap_index_free(&self.gaps, x)
            by {
                assert(area_start_value(&area) <= x && x < area_end_value(&area));
                if areas_cover(before_areas, x) {
                    let k = choose|k: B::Addr|
                        before_areas.dom().contains(k)
                            && area_covers_value(&before_areas[k], x);
                    assert(area_start_value(&before_areas[k]) <= x
                        && x < area_end_value(&before_areas[k]));
                    assert(area_overlaps_range(
                        &before_areas[k],
                        area_start_value(&area),
                        area_end_value(&area),
                    ));
                    assert(areas_overlap_range(
                        before_areas,
                        area_start_value(&area),
                        area_end_value(&area),
                    ));
                    assert(false);
                }
                assert(!areas_cover(before_areas, x));
                assert(0 <= x && x < usize::MAX as int);
                assert(self.view_gap_free(x));
                assert(crate::gaps::gap_index_free(&self.gaps, x));
            };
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
                    assert(0 <= x && x < usize::MAX as int);
                    assert(self.view_gap_free(x));
                    assert(crate::gaps::gap_index_free(&self.gaps, x));
                };
            };
        }
        self.gaps.occupy(occ_start..occ_end);
        #[cfg(verus_only)]
        proof! {
            let new_key = crate::area_start(&area);
            let final_areas = final(self).view_areas();
            assert(final_areas == before_areas.insert(new_key, area));
            assert(insert_result is None);
            assert(!before_areas.dom().contains(new_key));
            assert(crate::gaps::index_verification::occupy_updates_coverage(
                &before_gaps.root,
                before_gaps.tail_start,
                &final(self).gaps.root,
                final(self).gaps.tail_start,
                occ_start,
                occ_end,
            ));
            assert(crate::gaps::index_verification::index_ok(
                &final(self).gaps.root,
                final(self).gaps.tail_start,
            ));
            assert(crate::gaps::gap_index_ok(&final(self).gaps));
            assert(area_start_value(&final_areas[new_key])
                == ax_memory_addr::verification::addr_to_usize(new_key));
            assert(area_nonempty(&final_areas[new_key]));
            assert(areas_well_formed(final_areas)) by {
                assert forall|key: B::Addr|
                    #[trigger] final_areas.dom().contains(key)
                    implies (
                        area_start_value(&final_areas[key])
                            == ax_memory_addr::verification::addr_to_usize(key)
                        && area_nonempty(&final_areas[key])
                    )
                by {
                    if key == new_key {
                        assert(final_areas[key] == area);
                    } else {
                        assert(before_areas.dom().contains(key));
                    }
                };
                assert forall|left: B::Addr, right: B::Addr|
                    #[trigger] final_areas.dom().contains(left)
                        && #[trigger] final_areas.dom().contains(right)
                        && addr_to_usize(left) < addr_to_usize(right)
                    implies area_end_value(&final_areas[left])
                        <= area_start_value(&final_areas[right])
                by {
                    if left == new_key {
                        assert(right != new_key);
                        assert(before_areas.dom().contains(right));
                        let right_area = before_areas[right];
                        assert(final_areas[right] == right_area);
                        assert(area_start_value(&right_area)
                            == ax_memory_addr::verification::addr_to_usize(right));
                        assert(area_nonempty(&right_area));
                        assert(!area_overlaps_range(
                            &right_area,
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        if area_end_value(&area) > area_start_value(&right_area) {
                            assert(vstd::math::max(
                                area_start_value(&area),
                                area_start_value(&right_area),
                            ) == area_start_value(&right_area));
                            assert(vstd::math::min(
                                area_end_value(&area),
                                area_end_value(&right_area),
                            ) > area_start_value(&right_area));
                            assert(false);
                        }
                    } else if right == new_key {
                        assert(before_areas.dom().contains(left));
                        let left_area = before_areas[left];
                        assert(final_areas[left] == left_area);
                        assert(area_start_value(&left_area)
                            == ax_memory_addr::verification::addr_to_usize(left));
                        assert(area_nonempty(&left_area));
                        assert(!area_overlaps_range(
                            &left_area,
                            area_start_value(&area),
                            area_end_value(&area),
                        ));
                        if area_start_value(&area) < area_end_value(&left_area) {
                            assert(vstd::math::max(
                                area_start_value(&left_area),
                                area_start_value(&area),
                            ) == area_start_value(&area));
                            assert(vstd::math::min(
                                area_end_value(&left_area),
                                area_end_value(&area),
                            ) > area_start_value(&area));
                            assert(false);
                        }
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
                    final(self).view_gap_free(x) <==> !areas_cover(final_areas, x)
                )
            by {
                assert(crate::gaps::gap_index_free(&final(self).gaps, x)
                    <==> (
                        crate::gaps::gap_index_free(&before_gaps, x)
                        && !(occ_start <= x && x < occ_end)
                    ));
                assert(crate::gaps::gap_index_free(&before_gaps, x)
                    <==> !areas_cover(before_areas, x));
                if areas_cover(final_areas, x) {
                    let k = choose|k: B::Addr|
                        final_areas.dom().contains(k)
                            && area_covers_value(&final_areas[k], x);
                    if k == new_key {
                        assert(final_areas[k] == area);
                        assert(area_start_value(&area) <= x
                            && x < area_end_value(&area));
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
                    assert(k != new_key);
                    assert(final_areas.dom().contains(k));
                    assert(final_areas[k] == before_areas[k]);
                    assert(areas_cover(final_areas, x));
                }
                if area_start_value(&area) <= x && x < area_end_value(&area) {
                    assert(final_areas.dom().contains(new_key));
                    assert(final_areas[new_key] == area);
                    assert(areas_cover(final_areas, x));
                }
                assert(areas_cover(final_areas, x)
                    <==> (areas_cover(before_areas, x)
                        || (area_start_value(&area) <= x
                            && x < area_end_value(&area))));
            };
            assert(final(self).view_ok());
            assert(final(self).view_ok());
        }
        Ok(())
    }

    /// Replaces the backend of one exact area without allocating or touching
    /// its materialized page-table state.
    ///
    /// This is used by typed owners that need to publish a lifecycle state
    /// transition (for example `Present -> Quarantined`) before a TLB
    /// acknowledgement. Requiring an exact range prevents a backend that does
    /// not support split ownership from being installed on a fragment.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                self.view_ok(),
            ensures
                #[verifier::proof_note("memory_set_replace_exact_backend")]
                match ret {
                    Ok(previous) => {
                        let old_areas = old(self).view_areas();
                        let new_areas = final(self).view_areas();
                        &&& final(self).view_ok()
                        &&& exists|key: B::Addr| {
                            &&& old_areas.dom().contains(key)
                            &&& ax_memory_addr::verification::addr_to_usize(key)
                                == ax_memory_addr::verification::addr_to_usize(start)
                            &&& previous == crate::area_backend(&old_areas[key])
                            &&& new_areas.dom() == old_areas.dom()
                            &&& crate::area_backend(&new_areas[key]) == backend
                            &&& area_start_value(&new_areas[key])
                                == area_start_value(&old_areas[key])
                            &&& area_end_value(&new_areas[key])
                                == area_end_value(&old_areas[key])
                            &&& crate::area_flags(&new_areas[key])
                                == crate::area_flags(&old_areas[key])
                            &&& crate::area_reported_flags(&new_areas[key])
                                == crate::area_reported_flags(&old_areas[key])
                            &&& crate::area_max_flags(&new_areas[key])
                                == crate::area_max_flags(&old_areas[key])
                            &&& forall|other: B::Addr|
                                #[trigger] old_areas.dom().contains(other)
                                    && other != key
                                ==> new_areas[other] == old_areas[other]
                        }
                        &&& forall|x: int|
                            final(self).view_gap_free(x)
                                <==> old(self).view_gap_free(x)
                    },
                    Err(MappingError::InvalidParam) => {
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
    pub fn replace_exact_backend(
        &mut self,
        start: B::Addr,
        size: usize,
        backend: B,
    ) -> MappingResult<B> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_areas: Map<B::Addr, MemoryArea<B>> = self.view_areas();
        }
        let end = start.checked_add(size).ok_or(MappingError::InvalidParam)?;
        let area = match self.areas.get_mut(&start) {
            Some(area) if area.end() == end => area,
            _ => {
                #[cfg(verus_only)]
                proof! {
                    assert(self.view_areas() == before_areas);
                    assert(final(self).view_ok());
                }
                return Err(MappingError::InvalidParam);
            }
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost stored_key: B::Addr = choose|key: B::Addr|
                before_areas.dom().contains(key)
                    && start.cmp_spec(&key) == core::cmp::Ordering::Equal;
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_areas.dom().contains(stored_key));
            assert(start.cmp_spec(&stored_key) == core::cmp::Ordering::Equal);
            assert(ax_memory_addr::verification::addr_to_usize(stored_key)
                == ax_memory_addr::verification::addr_to_usize(start));
            assert(area_start_value(&before_areas[stored_key])
                == ax_memory_addr::verification::addr_to_usize(stored_key));
            assert(area_end_value(&before_areas[stored_key])
                == area_end_value(area));
        }
        let previous = area.replace_backend(backend);
        #[cfg(verus_only)]
        proof! {
            let final_areas = final(self).view_areas();
            assert(previous == crate::area_backend(&before_areas[stored_key]));
            assert(final_areas.dom() == before_areas.dom());
            assert(crate::area_backend(&final_areas[stored_key]) == backend);
            assert(area_start_value(&final_areas[stored_key])
                == area_start_value(&before_areas[stored_key]));
            assert(area_end_value(&final_areas[stored_key])
                == area_end_value(&before_areas[stored_key]));
            assert(crate::area_flags(&final_areas[stored_key])
                == crate::area_flags(&before_areas[stored_key]));
            assert(crate::area_reported_flags(&final_areas[stored_key])
                == crate::area_reported_flags(&before_areas[stored_key]));
            assert(crate::area_max_flags(&final_areas[stored_key])
                == crate::area_max_flags(&before_areas[stored_key]));
            assert forall|other: B::Addr|
                #[trigger] before_areas.dom().contains(other)
                    && other != stored_key
                implies final_areas[other] == before_areas[other]
            by {
                assert(before_areas.dom().contains(other));
                assert(final_areas[other] == before_areas[other]);
            };
            assert(areas_well_formed(final_areas)) by {
                assert forall|k: B::Addr|
                    #[trigger] final_areas.dom().contains(k)
                    implies {
                        &&& area_start_value(&final_areas[k])
                            == addr_to_usize(k)
                        &&& area_nonempty(&final_areas[k])
                    }
                by {
                    assert(before_areas.dom().contains(k));
                    if k == stored_key {
                        assert(area_start_value(&final_areas[k])
                            == area_start_value(&before_areas[k]));
                        assert(area_end_value(&final_areas[k])
                            == area_end_value(&before_areas[k]));
                    } else {
                        assert(final_areas[k] == before_areas[k]);
                    }
                };
                assert forall|left: B::Addr, right: B::Addr|
                    #[trigger] final_areas.dom().contains(left)
                        && #[trigger] final_areas.dom().contains(right)
                        && addr_to_usize(left) < addr_to_usize(right)
                    implies area_end_value(&final_areas[left])
                        <= area_start_value(&final_areas[right])
                by {
                    assert(before_areas.dom().contains(left));
                    assert(before_areas.dom().contains(right));
                    if left == stored_key {
                        assert(area_end_value(&final_areas[left])
                            == area_end_value(&before_areas[left]));
                    } else {
                        assert(final_areas[left] == before_areas[left]);
                    }
                    if right == stored_key {
                        assert(area_start_value(&final_areas[right])
                            == area_start_value(&before_areas[right]));
                    } else {
                        assert(final_areas[right] == before_areas[right]);
                    }
                };
            };
            assert forall|x: int|
                areas_cover(final_areas, x) <==> areas_cover(before_areas, x)
            by {
                if areas_cover(final_areas, x) {
                    let k = choose|k: B::Addr|
                        final_areas.dom().contains(k)
                            && area_covers_value(&final_areas[k], x);
                    assert(before_areas.dom().contains(k));
                    if k == stored_key {
                        assert(area_start_value(&final_areas[k])
                            == area_start_value(&before_areas[k]));
                        assert(area_end_value(&final_areas[k])
                            == area_end_value(&before_areas[k]));
                    } else {
                        assert(final_areas[k] == before_areas[k]);
                    }
                    assert(area_covers_value(&before_areas[k], x));
                    assert(areas_cover(before_areas, x));
                }
                if areas_cover(before_areas, x) {
                    let k = choose|k: B::Addr|
                        before_areas.dom().contains(k)
                            && area_covers_value(&before_areas[k], x);
                    assert(final_areas.dom().contains(k));
                    if k == stored_key {
                        assert(area_start_value(&final_areas[k])
                            == area_start_value(&before_areas[k]));
                        assert(area_end_value(&final_areas[k])
                            == area_end_value(&before_areas[k]));
                    } else {
                        assert(final_areas[k] == before_areas[k]);
                    }
                    assert(area_covers_value(&final_areas[k], x));
                    assert(areas_cover(final_areas, x));
                }
            };
            assert forall|x: int|
                final(self).view_gap_free(x)
                    <==> old(self).view_gap_free(x)
            by {};
            assert(final(self).view_ok());
        }
        Ok(previous)
    }
}

impl<B: MappingBackend> Default for MemorySet<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: MappingBackend> fmt::Debug for MemorySet<B>
where
    B::Addr: fmt::Debug,
    B::Flags: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.areas.values()).finish()
    }
}
