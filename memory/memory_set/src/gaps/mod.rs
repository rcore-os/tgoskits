//! Derived free-range index. The owning MemorySet publishes area and gap changes
//! under the same mutable borrow; callers cannot mutate this index separately.

use core::ops::Range;

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use self::index_verification as iv;

#[cfg(verus_only)]
pub(crate) mod index_verification;
mod search;
mod tree;
#[cfg(feature = "verus")]
mod verification;

use search::GapSearch;
use tree::{GapNode, Link};
#[cfg(verus_only)]
pub(crate) use verification::request_is_valid;

#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone)]
pub(super) struct GapIndex {
    pub(crate) root: Link,
    // The unbounded free suffix needs no allocation, including for new sets.
    pub(crate) tail_start: usize,
}

#[cfg(verus_only)]
verus! {
pub(crate) open spec fn gap_index_ok(index: &GapIndex) -> bool {
    iv::index_ok(&index.root, index.tail_start)
}

pub(crate) open spec fn gap_index_free(index: &GapIndex, x: int) -> bool {
    iv::index_free(&index.root, index.tail_start, x)
}
}

#[cfg_attr(feature = "verus", verus_verify)]
impl GapIndex {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("gap_index_new_covers_domain")]
                iv::link_is_none(&ret.root),
                ret.tail_start == 0,
                iv::index_ok(&ret.root, ret.tail_start),
                forall|x: int| 0 <= x && x < (usize::MAX as int) ==> iv::index_free(
                    &ret.root,
                    ret.tail_start,
                    x,
                ),
        )
    )]
    pub(super) const fn new() -> Self {
        Self {
            root: None,
            tail_start: 0,
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::index_ok(&self.root, self.tail_start),
            ensures
                #[verifier::proof_note("gap_index_find_returns_lowest_candidate")]
                iv::gap_index_find_returns_lowest_candidate(
                    &self.root,
                    self.tail_start,
                    lower,
                    upper,
                    size,
                    align,
                    ret,
                ),
        )
    )]
    pub(super) fn find(
        &self,
        lower: usize,
        upper: usize,
        size: usize,
        align: usize,
    ) -> Option<usize> {
        let new_search = GapSearch::new(lower, upper, size, align);
        let Some(search) = new_search else {
            #[cfg(verus_only)]
            proof! {
                assert(!verification::request_is_valid(
                    lower, upper, size, align
                ));
                assert(iv::gap_index_find_returns_lowest_candidate(
                    &self.root,
                    self.tail_start,
                    lower,
                    upper,
                    size,
                    align,
                    None,
                ));
            }
            return None;
        };
        #[cfg(verus_only)]
        proof! {
            assert(verification::request_is_valid(lower, upper, size, align));
            assert(search.lower == lower);
            assert(search.upper == upper);
            assert(search.size == size);
            assert(search.align == align);
            assert(iv::link_ok(&self.root));
            assert(iv::link_points_below(&self.root, self.tail_start as int));
        }
        let tree_result = search.in_tree(&self.root);
        #[cfg(verus_only)]
        proof! {
            assert(iv::gap_tree_search_returns_lowest_candidate(
                &self.root,
                lower,
                upper,
                size,
                align,
                tree_result,
            ));
            assert(iv::gap_tree_search_none_implies_no_candidate(
                &self.root,
                lower,
                upper,
                size,
                align,
                tree_result,
            ));
        }
        match tree_result {
            Some(found) => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_candidate(
                        &self.root,
                        lower,
                        upper,
                        size,
                        align,
                        found as int,
                    ));
                    iv::lemma_points_below_to_ends(&self.root, self.tail_start as int);
                    iv::lemma_link_candidate_lt(
                        &self.root,
                        lower,
                        upper,
                        size,
                        align,
                        found as int,
                        self.tail_start as int - 1,
                    );
                    assert((found as int) < self.tail_start as int);
                    assert forall|y: int| iv::index_candidate(
                        &self.root,
                        self.tail_start,
                        lower,
                        upper,
                        size,
                        align,
                        y,
                    ) implies (found as int) <= y by {
                        if iv::link_candidate(
                            &self.root,
                            lower,
                            upper,
                            size,
                            align,
                            y,
                        ) {
                            assert((found as int) <= y);
                        } else {
                            assert(verification::in_gap_candidate(
                                lower,
                                upper,
                                self.tail_start,
                                usize::MAX,
                                size,
                                align,
                                y,
                            ));
                            iv::lemma_in_gap_candidate_bounds(
                                lower,
                                upper,
                                self.tail_start,
                                usize::MAX,
                                size,
                                align,
                                y,
                            );
                            assert(y >= self.tail_start as int);
                            assert((found as int) < y);
                        }
                    };
                    assert(iv::gap_index_find_returns_lowest_candidate(
                        &self.root,
                        self.tail_start,
                        lower,
                        upper,
                        size,
                        align,
                        Some(found),
                    ));
                }
                Some(found)
            }
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(tree_result == None);
                    assert forall|y: int| #[trigger] iv::link_candidate(
                        &self.root,
                        lower,
                        upper,
                        size,
                        align,
                        y,
                    ) implies false by {
                        assert(iv::gap_tree_search_none_implies_no_candidate(
                            &self.root,
                            lower,
                            upper,
                            size,
                            align,
                            None,
                        ));
                        assert(false);
                    };
                }
                let tail_result = search.in_gap(self.tail_start..usize::MAX);
                #[cfg(verus_only)]
                proof! {
                    assert(verification::gap_search_returns_lowest_candidate(
                        lower,
                        upper,
                        self.tail_start,
                        usize::MAX,
                        size,
                        align,
                        tail_result,
                    ));
                    assert(verification::gap_search_none_implies_no_candidate(
                        lower,
                        upper,
                        self.tail_start,
                        usize::MAX,
                        size,
                        align,
                        tail_result,
                    ));
                    match tail_result {
                        Some(found) => {
                            assert(verification::in_gap_candidate(
                                lower,
                                upper,
                                self.tail_start,
                                usize::MAX,
                                size,
                                align,
                                found as int,
                            ));
                            assert(iv::index_candidate(
                                &self.root,
                                self.tail_start,
                                lower,
                                upper,
                                size,
                                align,
                                found as int,
                            ));
                            assert forall|y: int| iv::index_candidate(
                                &self.root,
                                self.tail_start,
                                lower,
                                upper,
                                size,
                                align,
                                y,
                            ) implies (found as int) <= y by {
                                if iv::link_candidate(
                                    &self.root,
                                    lower,
                                    upper,
                                    size,
                                    align,
                                    y,
                                ) {
                                    assert(false);
                                } else {
                                    assert(verification::in_gap_candidate(
                                        lower,
                                        upper,
                                        self.tail_start,
                                        usize::MAX,
                                        size,
                                        align,
                                        y,
                                    ));
                                    assert((found as int) <= y);
                                }
                            };
                            assert(iv::gap_index_find_returns_lowest_candidate(
                                &self.root,
                                self.tail_start,
                                lower,
                                upper,
                                size,
                                align,
                                Some(found),
                            ));
                        }
                        None => {
                            assert(tail_result == None);
                            assert forall|y: int| iv::index_candidate(
                                &self.root,
                                self.tail_start,
                                lower,
                                upper,
                                size,
                                align,
                                y,
                            ) implies false by {
                                if iv::link_candidate(
                                    &self.root,
                                    lower,
                                    upper,
                                    size,
                                    align,
                                    y,
                                ) {
                                    assert(false);
                                } else {
                                    assert(verification::in_gap_candidate(
                                        lower,
                                        upper,
                                        self.tail_start,
                                        usize::MAX,
                                        size,
                                        align,
                                        y,
                                    ));
                                    assert(false);
                                }
                            };
                            assert(iv::gap_index_find_returns_lowest_candidate(
                                &self.root,
                                self.tail_start,
                                lower,
                                upper,
                                size,
                                align,
                                None,
                            ));
                        }
                    };
                }
                tail_result
            }
        }
    }

    /// Removes a successfully installed mapping from one free interval.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            requires
                range.start < range.end,
                iv::index_ok(&self.root, self.tail_start),
                iv::occupy_range_is_free(
                    &self.root,
                    self.tail_start,
                    range.start,
                    range.end,
                ),
            ensures
                #[verifier::proof_note("gap_index_occupy_updates_coverage")]
                iv::index_ok(&final(self).root, final(self).tail_start),
                iv::occupy_updates_coverage(
                    &old(self).root,
                    old(self).tail_start,
                    &final(self).root,
                    final(self).tail_start,
                    range.start,
                    range.end,
                ),
        )
    )]
    pub(super) fn occupy(&mut self, range: Range<usize>) {
        #[cfg(not(verus_only))]
        debug_assert!(range.start < range.end);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_root: Link = self.root;
            let ghost old_tail: usize = self.tail_start;
            let ghost occ_start: usize = range.start;
            let ghost occ_end: usize = range.end;
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == self.root);
            assert(old_tail == self.tail_start);
            assert(occ_start == range.start);
            assert(occ_end == range.end);
            assert(occ_start < occ_end);
            assert(iv::index_ok(&old_root, old_tail));
            assert(iv::link_ok(&old_root));
            assert(iv::link_ordered(&old_root));
            assert(iv::link_points_below(&old_root, old_tail as int));
            assert(iv::occupy_range_is_free(
                &old_root,
                old_tail,
                occ_start,
                occ_end,
            ));
        }
        if range.start >= self.tail_start {
            let insert_start = self.tail_start;
            #[cfg(verus_only)]
            proof! {
                assert(insert_start == old_tail);
                assert(insert_start <= occ_start);
                assert(self.root == old_root);
                assert(iv::link_ok(&self.root));
                if insert_start < occ_start {
                    iv::lemma_points_below_disjoint(
                        &old_root,
                        old_tail as int,
                        occ_start as int,
                    );
                    assert(iv::link_disjoint_from(
                        &self.root,
                        insert_start as int,
                        occ_start as int,
                    ));
                }
            }
            self.insert(insert_start..range.start);
            #[cfg(verus_only)]
            proof! {
                assert(self.tail_start == old_tail);
                assert(iv::insert_root_ok(
                    &old_root,
                    &self.root,
                    old_tail,
                    occ_start,
                ));
                assert(iv::link_ok(&self.root));
                assert(iv::link_ordered(&self.root));
            }
            self.tail_start = range.end;
            #[cfg(verus_only)]
            proof! {
                assert(self.tail_start == occ_end);
                assert(iv::link_ordered(&old_root));
                iv::lemma_points_below_weaken(
                    &old_root,
                    old_tail as int,
                    occ_end as int,
                );
                assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                    iv::link_covers(&old_root, x)
                        || iv::range_covers(old_tail as int, occ_start as int, x)
                ) by {};
                iv::lemma_points_below_union(
                    &old_root,
                    &self.root,
                    old_tail as int,
                    occ_start as int,
                    occ_end as int,
                );
                assert(iv::link_points_below(&self.root, occ_end as int));
                assert(iv::index_ok(&self.root, self.tail_start));
                assert forall|x: int| iv::index_free(&self.root, self.tail_start, x) <==> (
                    iv::index_free(&old_root, old_tail, x)
                        && !iv::range_covers(occ_start as int, occ_end as int, x)
                ) by {
                    assert(iv::link_covers(&self.root, x) <==> (
                        iv::link_covers(&old_root, x)
                            || (old_tail < occ_start
                                && iv::range_covers(old_tail as int, occ_start as int, x))
                    ));
                    if iv::link_covers(&old_root, x) {
                        iv::lemma_index_ok_tree_covers_lt_tail(&old_root, old_tail, x);
                        assert(x < old_tail as int);
                    }
                };
                assert(iv::occupy_updates_coverage(
                    &old_root,
                    old_tail,
                    &self.root,
                    self.tail_start,
                    occ_start,
                    occ_end,
                ));
            }
            return;
        }

        #[cfg(verus_only)]
        proof! {
            assert(range.start < self.tail_start);
            assert(self.root == old_root);
            assert(iv::range_covers(occ_start as int, occ_end as int, occ_start as int));
            assert(iv::index_free(&old_root, old_tail, occ_start as int));
            assert((old_tail as int) > (occ_start as int)
                || (occ_start as int) >= (usize::MAX as int));
            assert(iv::link_covers(&old_root, occ_start as int));
        }
        let pred = GapNode::predecessor(&self.root, range.start);
        #[cfg(verus_only)]
        proof! {
            assert(iv::predecessor_ok(&old_root, range.start, pred));
            match &pred {
                Some(_) => {}
                None => {
                    assert(pred is None);
                    let (s0, e0) = iv::lemma_covering_interval(&old_root, occ_start as int);
                    assert(s0 <= occ_start as int);
                    assert(s0 > range.start as int);
                    assert(false);
                }
            }
            assert(pred is Some);
        }
        let gap = pred.expect("installed area must belong to a free gap");
        #[cfg(verus_only)]
        proof! {
            assert(iv::predecessor_ok(&old_root, range.start, Some(gap.start..gap.end)));
            assert(iv::link_contains_interval(
                &old_root,
                gap.start as int,
                gap.end as int,
            ));
            assert((gap.start as int) <= (occ_start as int));
            let (s0, e0) = iv::lemma_covering_interval(&old_root, occ_start as int);
            assert(s0 <= (occ_start as int));
            assert((occ_start as int) < e0);
            assert(s0 <= gap.start as int);
            iv::lemma_ordered_intervals_relation(
                &old_root,
                s0,
                e0,
                gap.start as int,
                gap.end as int,
            );
            iv::lemma_ordered_member_nonempty(&old_root, gap.start as int, gap.end as int);
            assert((gap.start as int) < (gap.end as int));
            assert(s0 == (gap.start as int));
            assert(e0 == (gap.end as int));
            assert((gap.start as int) <= (occ_start as int));
            assert((occ_start as int) < (gap.end as int));
            if (gap.end as int) < (occ_end as int) {
                let x = gap.end as int;
                assert((occ_start as int) <= x);
                assert(x < (occ_end as int));
                assert(iv::range_covers(occ_start as int, occ_end as int, x));
                assert(iv::index_free(&old_root, old_tail, x));
                iv::lemma_points_below_member(
                    &old_root,
                    gap.start as int,
                    gap.end as int,
                    old_tail as int,
                );
                assert(x < old_tail as int);
                assert(iv::link_covers(&old_root, x));
                let (s1, e1) = iv::lemma_covering_interval(&old_root, x);
                assert(s1 <= x && x < e1);
                iv::lemma_ordered_intervals_relation(
                    &old_root,
                    s1,
                    e1,
                    gap.start as int,
                    gap.end as int,
                );
                assert(false);
            }
            assert((occ_end as int) <= (gap.end as int));
            iv::lemma_points_below_member(
                &old_root,
                gap.start as int,
                gap.end as int,
                old_tail as int,
            );
            assert((gap.end as int) < (old_tail as int));
            iv::lemma_interval_at_start_from_contained(
                &old_root,
                gap.start,
                gap.end,
            );
            assert(iv::interval_at_start(&old_root, gap.start) == Some(gap.start..gap.end));
        }
        assert!(
            range.end <= gap.end,
            "installed area crosses an occupied range"
        );
        let old_tree = self.root.take();
        #[cfg(verus_only)]
        proof! {
            assert(old_tree == old_root);
            assert(iv::link_ok(&old_tree));
            assert(iv::link_ordered(&old_tree));
        }
        let without_gap = GapNode::remove(old_tree, gap.start);
        self.root = without_gap;
        #[cfg(verus_only)]
        proof! {
            assert(iv::remove_call_ok(&old_root, &self.root, gap.start));
            assert(iv::link_ok(&self.root));
            assert(iv::link_ordered(&self.root));
            assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                iv::link_covers(&old_root, x)
                    && !iv::range_covers(gap.start as int, gap.end as int, x)
            ) by {
                assert(iv::interval_at_start_covers(&old_root, gap.start, x)
                    <==> iv::range_covers(gap.start as int, gap.end as int, x));
            };
            assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) implies
                iv::link_covers(&old_root, x) by {};
            iv::lemma_points_below_subset(&old_root, &self.root, old_tail as int);
            assert(iv::link_points_below(&self.root, old_tail as int));
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost root_removed: Link = self.root;
        }
        #[cfg(verus_only)]
        proof! {
            assert(root_removed == self.root);
            assert(iv::link_ordered(&self.root));
            assert(gap.start <= range.start);
            if gap.start < range.start {
                iv::lemma_removed_gap_disjoint(
                    &old_root,
                    &self.root,
                    gap.start as int,
                    gap.end as int,
                    gap.start as int,
                    range.start as int,
                );
                assert(iv::link_disjoint_from(
                    &self.root,
                    gap.start as int,
                    range.start as int,
                ));
            }
        }
        self.insert(gap.start..range.start);
        #[cfg(verus_only)]
        proof! {
            assert(self.tail_start == old_tail);
            assert(iv::insert_root_ok(
                &root_removed,
                &self.root,
                gap.start,
                range.start,
            ));
            assert(iv::link_ok(&self.root));
            assert(iv::link_ordered(&self.root));
            assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                (iv::link_covers(&old_root, x)
                    && !iv::range_covers(gap.start as int, gap.end as int, x))
                    || iv::range_covers(gap.start as int, range.start as int, x)
            ) by {
                assert(iv::link_covers(&self.root, x) <==> (
                    iv::link_covers(&root_removed, x)
                        || (gap.start < range.start
                            && iv::range_covers(gap.start as int, range.start as int, x))
                ));
                assert(iv::link_covers(&root_removed, x) <==> (
                    iv::link_covers(&old_root, x)
                        && !iv::range_covers(gap.start as int, gap.end as int, x)
                ));
            };
            assert(iv::link_ordered(&root_removed));
            iv::lemma_points_below_union(
                &root_removed,
                &self.root,
                gap.start as int,
                range.start as int,
                old_tail as int,
            );
            assert(iv::link_points_below(&self.root, old_tail as int));
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_right: Link = self.root;
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_right == self.root);
            assert((range.end as int) <= (gap.end as int));
            assert(iv::link_ordered(&self.root));
            if range.end < gap.end {
                iv::lemma_after_removed_interval_disjoint(
                    &old_root,
                    &self.root,
                    gap.start,
                    gap.end,
                    range.start,
                    range.end,
                );
                assert(iv::link_disjoint_from(
                    &self.root,
                    range.end as int,
                    gap.end as int,
                ));
            }
        }
        self.insert(range.end..gap.end);
        #[cfg(verus_only)]
        proof! {
            assert(self.tail_start == old_tail);
            assert(iv::insert_root_ok(
                &before_right,
                &self.root,
                range.end,
                gap.end,
            ));
            assert(iv::link_ok(&self.root));
            assert(iv::link_ordered(&self.root));
            assert(iv::link_points_below(&before_right, old_tail as int));
            iv::lemma_points_below_union(
                &before_right,
                &self.root,
                range.end as int,
                gap.end as int,
                old_tail as int,
            );
            assert(iv::link_points_below(&self.root, old_tail as int));
            assert(iv::index_ok(&self.root, self.tail_start));
            assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                iv::link_covers(&old_root, x)
                    && !iv::range_covers(occ_start as int, occ_end as int, x)
            ) by {
                assert(iv::link_covers(&self.root, x) <==> (
                    iv::link_covers(&before_right, x)
                        || (range.end < gap.end
                            && iv::range_covers(range.end as int, gap.end as int, x))
                ));
                assert(iv::link_covers(&before_right, x) <==> (
                    (iv::link_covers(&old_root, x)
                        && !iv::range_covers(gap.start as int, gap.end as int, x))
                        || iv::range_covers(gap.start as int, range.start as int, x)
                ));
                if iv::range_covers(gap.start as int, range.start as int, x) {
                    iv::lemma_contains_point_covered(
                        &old_root,
                        gap.start as int,
                        gap.end as int,
                        x,
                    );
                }
                if iv::range_covers(range.end as int, gap.end as int, x) {
                    iv::lemma_contains_point_covered(
                        &old_root,
                        gap.start as int,
                        gap.end as int,
                        x,
                    );
                }
                if iv::link_covers(&old_root, x)
                    && !iv::range_covers(occ_start as int, occ_end as int, x)
                {
                    if iv::range_covers(gap.start as int, gap.end as int, x) {
                        if x < occ_start as int {
                            assert(iv::range_covers(gap.start as int, range.start as int, x));
                        } else {
                            assert(x >= occ_end as int);
                            assert(iv::range_covers(range.end as int, gap.end as int, x));
                        }
                    }
                }
            };
            assert forall|x: int| iv::index_free(&self.root, self.tail_start, x) <==> (
                iv::index_free(&old_root, old_tail, x)
                    && !iv::range_covers(occ_start as int, occ_end as int, x)
            ) by {
                assert(self.tail_start == old_tail);
                assert((occ_end as int) < (old_tail as int));
            };
            assert(iv::occupy_updates_coverage(
                &old_root,
                old_tail,
                &self.root,
                self.tail_start,
                occ_start,
                occ_end,
            ));
        }
    }

    /// Adds free coverage, coalescing adjacent intervals and the implicit tail.
    /// Releasing an already free portion is allowed during range reconciliation.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            requires
                range.start < range.end,
                iv::index_ok(&self.root, self.tail_start),
            ensures
                #[verifier::proof_note("gap_index_release_updates_coverage")]
                iv::index_ok(&final(self).root, final(self).tail_start),
                iv::release_updates_coverage(
                    &old(self).root,
                    old(self).tail_start,
                    &final(self).root,
                    final(self).tail_start,
                    range.start,
                    range.end,
                ),
        )
    )]
    pub(super) fn release(&mut self, mut range: Range<usize>) {
        #[cfg(not(verus_only))]
        debug_assert!(range.start < range.end);
        #[cfg(verus_only)]
        proof_decl! {
            let ghost orig_root: Link = self.root;
            let ghost orig_tail: usize = self.tail_start;
            let ghost orig_start: usize = range.start;
            let ghost orig_end: usize = range.end;
            let ghost mut loop_separated: bool = false;
        }
        #[cfg(verus_only)]
        proof! {
            assert(orig_root == self.root);
            assert(orig_tail == self.tail_start);
            assert(orig_start == range.start);
            assert(orig_end == range.end);
            assert(range.start < range.end);
            assert(iv::index_ok(&orig_root, orig_tail));
            assert(iv::link_ok(&orig_root));
            assert(iv::link_ordered(&orig_root));
            assert(iv::link_points_below(&orig_root, orig_tail as int));
        }
        if range.end >= self.tail_start {
            range.start = range.start.min(self.tail_start);
            #[cfg(verus_only)]
            proof! {
                assert(self.tail_start == orig_tail);
                assert(self.root == orig_root);
                assert(range.start == orig_start || range.start == orig_tail);
                assert(range.start <= orig_start);
                assert(range.start <= self.tail_start);
                assert(range.start < range.end);
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(self.tail_start == orig_tail);
            assert(self.root == orig_root);
            assert(range.end == orig_end);
            assert(range.start < range.end);
            assert(range.start <= self.tail_start);
            if range.start < orig_start {
                assert(range.start == orig_tail);
                assert(orig_start > orig_tail);
                assert forall|x: int| (
                    iv::index_free(&self.root, self.tail_start, x)
                        || iv::range_covers(range.start as int, range.end as int, x)
                ) <==> (
                    iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                ) by {
                    assert(self.tail_start == orig_tail);
                    assert(self.root == orig_root);
                    assert(range.start == orig_tail);
                    assert(range.end == orig_end);
                    if iv::index_free(&self.root, self.tail_start, x)
                        || iv::range_covers(range.start as int, range.end as int, x)
                    {
                        if iv::link_covers(&self.root, x) {
                            assert(iv::link_covers(&orig_root, x));
                            assert(iv::index_free(&orig_root, orig_tail, x));
                        } else if (self.tail_start as int) <= x
                            && x < (usize::MAX as int)
                        {
                            assert(iv::index_free(&orig_root, orig_tail, x));
                        } else {
                            assert(iv::range_covers(range.start as int, range.end as int, x));
                            assert((self.tail_start as int) <= x);
                            assert(x < (usize::MAX as int));
                            assert(iv::index_free(&orig_root, orig_tail, x));
                        }
                    }
                    if iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                    {
                        if iv::link_covers(&orig_root, x) {
                            assert(iv::link_covers(&self.root, x));
                            assert(iv::index_free(&self.root, self.tail_start, x));
                        } else if (orig_tail as int) <= x
                            && x < (usize::MAX as int)
                        {
                            assert(iv::index_free(&self.root, self.tail_start, x));
                        } else {
                            assert(iv::range_covers(orig_start as int, orig_end as int, x));
                            assert((range.start as int) < (orig_start as int));
                            assert((range.start as int) <= x);
                            assert(x < (range.end as int));
                            assert(iv::range_covers(range.start as int, range.end as int, x));
                        }
                    }
                };
            } else {
                assert(range.start == orig_start);
                assert forall|x: int| (
                    iv::index_free(&self.root, self.tail_start, x)
                        || iv::range_covers(range.start as int, range.end as int, x)
                ) <==> (
                    iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                ) by {};
            }
        }
        let previous_opt = GapNode::predecessor(&self.root, range.start);
        #[cfg(verus_only)]
        proof! {
            assert(self.root == orig_root);
            assert(iv::link_ordered(&self.root));
            assert(iv::predecessor_ok(&self.root, range.start, previous_opt));
        }
        if let Some(previous) = previous_opt {
            #[cfg(verus_only)]
            proof! {
                assert(iv::predecessor_ok(
                    &self.root,
                    range.start,
                    Some(previous.start..previous.end),
                ));
                assert(iv::link_contains_interval(
                    &self.root,
                    previous.start as int,
                    previous.end as int,
                ));
                assert((previous.start as int) <= (range.start as int));
                iv::lemma_ordered_member_nonempty(
                    &self.root,
                    previous.start as int,
                    previous.end as int,
                );
                assert((previous.start as int) < (previous.end as int));
            }
            if previous.end >= range.start {
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_root: Link = self.root;
                    let ghost before_start: usize = range.start;
                    let ghost before_end: usize = range.end;
                }
                #[cfg(verus_only)]
                proof! {
                    assert(before_root == self.root);
                    assert(before_start == range.start);
                    assert(before_end == range.end);
                    assert(iv::link_ordered(&before_root));
                    assert((previous.start as int) <= (before_start as int));
                    assert((before_start as int) <= (previous.end as int));
                    assert((previous.start as int) <= (before_end as int));
                    iv::lemma_interval_at_start_from_contained(
                        &before_root,
                        previous.start,
                        previous.end,
                    );
                    assert(iv::interval_at_start(&before_root, previous.start)
                        == Some(previous.start..previous.end));
                }
                range.start = previous.start;
                range.end = range.end.max(previous.end);
                let old_tree = self.root.take();
                #[cfg(verus_only)]
                proof! {
                    assert(old_tree == before_root);
                    assert(iv::link_ok(&old_tree));
                    assert(iv::link_ordered(&old_tree));
                }
                let new_root = GapNode::remove(old_tree, previous.start);
                self.root = new_root;
                #[cfg(verus_only)]
                proof! {
                    assert(iv::remove_call_ok(&before_root, &self.root, previous.start));
                    assert(iv::link_ok(&self.root));
                    assert(iv::link_ordered(&self.root));
                    assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                        iv::link_covers(&before_root, x)
                            && !iv::range_covers(
                                previous.start as int,
                                previous.end as int,
                                x,
                            )
                    ) by {
                        assert(iv::interval_at_start_covers(&before_root, previous.start, x)
                            <==> iv::range_covers(
                                previous.start as int,
                                previous.end as int,
                                x,
                            ));
                    };
                    assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) implies
                        iv::link_covers(&before_root, x) by {};
                    assert forall|x: int| iv::range_covers(
                        previous.start as int,
                        previous.end as int,
                        x,
                    ) implies iv::link_covers(&before_root, x) by {
                        iv::lemma_contains_point_covered(
                            &before_root,
                            previous.start as int,
                            previous.end as int,
                            x,
                        );
                    };
                    iv::lemma_points_below_subset(
                        &before_root,
                        &self.root,
                        self.tail_start as int,
                    );
                    assert(iv::link_points_below(&self.root, self.tail_start as int));
                    assert(iv::index_ok(&self.root, self.tail_start));
                    assert(self.tail_start == orig_tail);
                    assert((range.start as int) == (previous.start as int));
                    assert(range.start < range.end);
                    assert(range.start <= self.tail_start);
                    assert((range.end as int) == (
                        if (before_end as int) > (previous.end as int) {
                            before_end as int
                        } else {
                            previous.end as int
                        }
                    ));
                    iv::lemma_release_union_step(
                        &before_root,
                        &self.root,
                        self.tail_start,
                        before_start,
                        before_end,
                        previous.start,
                        previous.end,
                        range.start,
                        range.end,
                        &orig_root,
                        orig_tail,
                        orig_start,
                        orig_end,
                    );
                    assert forall|s: int, e: int|
                        iv::link_contains_interval(&self.root, s, e) implies (
                            e < (range.start as int) || s > (range.start as int)
                        ) by {
                        let (a, b) = iv::lemma_new_interval_within_old(
                            &before_root,
                            &self.root,
                            s,
                            e,
                        );
                        assert(iv::link_contains_interval(&before_root, a, b));
                        iv::lemma_ordered_intervals_relation(
                            &before_root,
                            a,
                            b,
                            previous.start as int,
                            previous.end as int,
                        );
                        if a == (previous.start as int) && b == (previous.end as int) {
                            iv::lemma_ordered_member_nonempty(&self.root, s, e);
                            assert(s < e);
                            iv::lemma_contains_point_covered(&self.root, s, e, s);
                            assert(iv::link_covers(&self.root, s));
                            assert(iv::link_covers(&before_root, s));
                            assert(iv::range_covers(
                                previous.start as int,
                                previous.end as int,
                                s,
                            ));
                            assert(false);
                        }
                        assert(b < (previous.start as int)
                            || (previous.end as int) < a);
                        assert(a <= s);
                        assert(e <= b);
                        if b < (previous.start as int) {
                            assert((previous.start as int) == (range.start as int));
                            assert(e < (range.start as int));
                        } else {
                            assert((previous.end as int) < a);
                            assert((previous.start as int) == (range.start as int));
                            assert(s > (range.start as int));
                        }
                    };
                    assert(!loop_separated);
                }
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert((previous.end as int) < (range.start as int));
                    assert(self.tail_start == orig_tail);
                    assert(iv::index_ok(&self.root, self.tail_start));
                    assert(range.start < range.end);
                    assert(range.start <= self.tail_start);
                    assert forall|x: int| (
                        iv::index_free(&self.root, self.tail_start, x)
                            || iv::range_covers(range.start as int, range.end as int, x)
                    ) <==> (
                        iv::index_free(&orig_root, orig_tail, x)
                            || iv::range_covers(orig_start as int, orig_end as int, x)
                    ) by {};
                    assert forall|s: int, e: int|
                        iv::link_contains_interval(&self.root, s, e) implies (
                            e < (range.start as int) || s > (range.start as int)
                        ) by {
                        if s > range.start as int {
                        } else {
                            assert(s <= (range.start as int));
                            assert(iv::predecessor_ok(
                                &self.root,
                                range.start,
                                Some(previous.start..previous.end),
                            ));
                            assert(s <= (previous.start as int));
                            iv::lemma_ordered_intervals_relation(
                                &self.root,
                                previous.start as int,
                                previous.end as int,
                                s,
                                e,
                            );
                            assert(e < (previous.start as int) || e == (previous.end as int));
                            assert(e < (range.start as int));
                        }
                    };
                    assert(!loop_separated);
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            if previous_opt is None {
                assert(self.tail_start == orig_tail);
                assert(iv::index_ok(&self.root, self.tail_start));
                assert(range.start < range.end);
                assert(range.start <= self.tail_start);
                assert forall|x: int| (
                    iv::index_free(&self.root, self.tail_start, x)
                        || iv::range_covers(range.start as int, range.end as int, x)
                ) <==> (
                    iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                ) by {};
                assert(iv::predecessor_ok(&self.root, range.start, None));
                assert forall|s: int, e: int|
                    iv::link_contains_interval(&self.root, s, e) implies (
                        e < (range.start as int) || s > (range.start as int)
                    ) by {
                    assert(s > range.start as int);
                };
                assert(!loop_separated);
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(iv::index_ok(&self.root, self.tail_start));
            assert(self.tail_start == orig_tail);
            assert(range.start < range.end);
            assert(range.start <= self.tail_start);
            assert forall|x: int| (
                iv::index_free(&self.root, self.tail_start, x)
                    || iv::range_covers(range.start as int, range.end as int, x)
            ) <==> (
                iv::index_free(&orig_root, orig_tail, x)
                    || iv::range_covers(orig_start as int, orig_end as int, x)
            ) by {};
            assert forall|s: int, e: int|
                iv::link_contains_interval(&self.root, s, e) implies (
                    e < (range.start as int) || s > (range.start as int)
                ) by {};
        }
        #[cfg_attr(
            verus_only,
            verus_spec(
                invariant
                    iv::index_ok(&self.root, self.tail_start),
                    self.tail_start == orig_tail,
                    range.start < range.end,
                    range.start <= self.tail_start,
                    forall|x: int| (
                        iv::index_free(&self.root, self.tail_start, x)
                            || iv::range_covers(range.start as int, range.end as int, x)
                    ) <==> (
                        iv::index_free(&orig_root, orig_tail, x)
                            || iv::range_covers(orig_start as int, orig_end as int, x)
                    ),
                    forall|s: int, e: int|
                        iv::link_contains_interval(&self.root, s, e) ==> (
                            e < (range.start as int) || s > (range.start as int)
                        ),
                    loop_separated ==> forall|s: int, e: int|
                        iv::link_contains_interval(&self.root, s, e) ==> (
                            e < (range.start as int) || (range.end as int) < s
                        ),
                ensures
                    loop_separated,
                decreases
                    iv::link_count(&self.root),
            )
        )]
        loop {
            #[cfg(verus_only)]
            proof_decl! {
                let ghost loop_start_root: Link = self.root;
            }
            #[cfg(verus_only)]
            proof! {
                assert(loop_start_root == self.root);
            }
            let next_opt = GapNode::successor(&self.root, range.start);
            #[cfg(verus_only)]
            proof! {
                assert(iv::successor_ok(&self.root, range.start, next_opt));
            }
            match next_opt {
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(next_opt == None);
                        assert(iv::successor_ok(&self.root, range.start, None));
                        assert forall|s: int, e: int|
                            iv::link_contains_interval(&self.root, s, e) implies (
                                e < (range.start as int) || (range.end as int) < s
                            ) by {
                            assert(s < (range.start as int));
                            assert(e < (range.start as int) || s > (range.start as int));
                            assert(e < (range.start as int));
                        };
                        loop_separated = true;
                        assert(loop_separated);
                    }
                    break;
                }
                Some(next) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(iv::successor_ok(
                            &self.root,
                            range.start,
                            Some(next.start..next.end),
                        ));
                        assert((next.start as int) >= (range.start as int));
                        assert(iv::link_contains_interval(
                            &self.root,
                            next.start as int,
                            next.end as int,
                        ));
                        iv::lemma_ordered_member_nonempty(
                            &self.root,
                            next.start as int,
                            next.end as int,
                        );
                        assert((next.start as int) < (next.end as int));
                    }
                    if next.start > range.end {
                        #[cfg(verus_only)]
                        proof! {
                            assert forall|s: int, e: int|
                                iv::link_contains_interval(&self.root, s, e) implies (
                                    e < (range.start as int) || (range.end as int) < s
                                ) by {
                                if s > (range.start as int) {
                                    assert((next.start as int) <= s);
                                    assert((range.end as int) < s);
                                } else {
                                    assert(e < (range.start as int)
                                        || s > (range.start as int));
                                    assert(e < (range.start as int));
                                }
                            };
                            loop_separated = true;
                            assert(loop_separated);
                        }
                        break;
                    }
                    #[cfg(verus_only)]
                    proof! {
                        assert((next.start as int) <= (range.end as int));
                        assert((range.start as int) <= (next.start as int));
                    }
                    #[cfg(verus_only)]
                    proof_decl! {
                        let ghost before_root: Link = self.root;
                        let ghost before_end: usize = range.end;
                    }
                    #[cfg(verus_only)]
                    proof! {
                        assert(before_root == self.root);
                        assert(before_root == loop_start_root);
                        assert(before_end == range.end);
                        assert(iv::link_ordered(&before_root));
                        assert(iv::link_contains_interval(
                            &before_root,
                            next.start as int,
                            next.end as int,
                        ));
                        iv::lemma_interval_at_start_from_contained(
                            &before_root,
                            next.start,
                            next.end,
                        );
                        assert(iv::interval_at_start(&before_root, next.start)
                            == Some(next.start..next.end));
                    }
                    range.end = range.end.max(next.end);
                    let old_tree = self.root.take();
                    #[cfg(verus_only)]
                    proof! {
                        assert(old_tree == before_root);
                        assert(iv::link_ok(&old_tree));
                        assert(iv::link_ordered(&old_tree));
                    }
                    let new_root = GapNode::remove(old_tree, next.start);
                    self.root = new_root;
                    #[cfg(verus_only)]
                    proof! {
                        assert(iv::remove_call_ok(&before_root, &self.root, next.start));
                        assert(iv::remove_count_ok(&before_root, &self.root, next.start));
                        iv::lemma_interval_start_exists_option(&before_root, next.start);
                        assert(iv::interval_start_exists(&before_root, next.start));
                        assert(iv::link_count(&self.root) + 1 == iv::link_count(&before_root));
                        assert(iv::link_count(&self.root) < iv::link_count(&loop_start_root));
                        assert(iv::link_ok(&self.root));
                        assert(iv::link_ordered(&self.root));
                        assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) <==> (
                            iv::link_covers(&before_root, x)
                                && !iv::range_covers(next.start as int, next.end as int, x)
                        ) by {
                            assert(iv::interval_at_start_covers(&before_root, next.start, x)
                                <==> iv::range_covers(next.start as int, next.end as int, x));
                        };
                        assert forall|x: int| #[trigger] iv::link_covers(&self.root, x) implies
                            iv::link_covers(&before_root, x) by {};
                        assert forall|x: int| iv::range_covers(
                            next.start as int,
                            next.end as int,
                            x,
                        ) implies iv::link_covers(&before_root, x) by {
                            iv::lemma_contains_point_covered(
                                &before_root,
                                next.start as int,
                                next.end as int,
                                x,
                            );
                        };
                        iv::lemma_points_below_subset(
                            &before_root,
                            &self.root,
                            self.tail_start as int,
                        );
                        assert(iv::link_points_below(&self.root, self.tail_start as int));
                        assert(iv::index_ok(&self.root, self.tail_start));
                        assert(self.tail_start == orig_tail);
                        assert(range.start < range.end);
                        assert(range.start <= self.tail_start);
                        assert((range.end as int) == (
                            if (before_end as int) > (next.end as int) {
                                before_end as int
                            } else {
                                next.end as int
                            }
                        ));
                        iv::lemma_release_union_step(
                            &before_root,
                            &self.root,
                            self.tail_start,
                            range.start,
                            before_end,
                            next.start,
                            next.end,
                            range.start,
                            range.end,
                            &orig_root,
                            orig_tail,
                            orig_start,
                            orig_end,
                        );
                        assert forall|s: int, e: int|
                            iv::link_contains_interval(&self.root, s, e) implies (
                                e < (range.start as int) || s > (range.start as int)
                            ) by {
                            let (a, b) = iv::lemma_new_interval_within_old(
                                &before_root,
                                &self.root,
                                s,
                                e,
                            );
                            assert(iv::link_contains_interval(&before_root, a, b));
                            assert(b < (range.start as int) || a > (range.start as int));
                            assert(a <= s);
                            assert(e <= b);
                        };
                        loop_separated = false;
                        assert(!loop_separated);
                    }
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(loop_separated);
            assert forall|s: int, e: int| iv::link_contains_interval(&self.root, s, e) implies (
                e < (range.start as int) || (range.end as int) < s
            ) by {};
            assert(iv::link_ordered(&self.root));
            iv::lemma_disjoint_from_intervals(
                &self.root,
                range.start as int,
                range.end as int,
            );
            assert(iv::link_disjoint_from(
                &self.root,
                range.start as int,
                range.end as int,
            ));
        }
        if range.end >= self.tail_start {
            #[cfg(verus_only)]
            proof! {
                assert(self.tail_start == orig_tail);
                assert(iv::link_points_below(&self.root, orig_tail as int));
                assert forall|s: int, e: int|
                    iv::link_contains_interval(&self.root, s, e) implies (
                        e < (range.start as int)
                    ) by {
                    assert(e < (range.start as int) || (range.end as int) < s);
                    if (range.end as int) < s {
                        iv::lemma_points_below_member(
                            &self.root,
                            s,
                            e,
                            orig_tail as int,
                        );
                        assert(e < (orig_tail as int));
                        iv::lemma_ordered_member_nonempty(&self.root, s, e);
                        assert(s < e);
                        assert((range.end as int) >= (orig_tail as int));
                        assert(false);
                    }
                };
                iv::lemma_link_points_below_coverage(&self.root, range.start as int);
                assert forall|x: int| iv::link_covers(&self.root, x) implies (
                    x < (range.start as int) - 1
                ) by {
                    let (s, e) = iv::lemma_covering_interval(&self.root, x);
                    assert(iv::link_contains_interval(&self.root, s, e));
                    assert(e < (range.start as int));
                    assert(x < e);
                    assert(x < (range.start as int) - 1);
                };
                assert(iv::link_points_below(&self.root, range.start as int));
                assert((range.start as int) <= (orig_tail as int));
                assert((orig_tail as int) <= (range.end as int));
                assert forall|x: int| iv::index_free(&self.root, range.start, x) <==> (
                    iv::index_free(&self.root, orig_tail, x)
                        || iv::range_covers(range.start as int, range.end as int, x)
                ) by {
                    assert(iv::index_free(&self.root, orig_tail, x) <==> (
                        iv::link_covers(&self.root, x)
                            || ((orig_tail as int) <= x && x < (usize::MAX as int))
                    ));
                    assert(iv::index_free(&self.root, range.start, x) <==> (
                        iv::link_covers(&self.root, x)
                            || ((range.start as int) <= x && x < (usize::MAX as int))
                    ));
                };
            }
            self.tail_start = range.start;
            #[cfg(verus_only)]
            proof! {
                assert(self.tail_start == range.start);
                assert(iv::link_ok(&self.root));
                assert(iv::link_points_below(&self.root, self.tail_start as int));
                assert(iv::index_ok(&self.root, self.tail_start));
                assert((orig_tail as int) == (orig_tail as int));
                assert forall|x: int| iv::index_free(&self.root, self.tail_start, x) <==> (
                    iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                ) by {
                    assert(iv::index_free(&self.root, self.tail_start, x) <==> (
                        iv::index_free(&self.root, orig_tail, x)
                            || iv::range_covers(range.start as int, range.end as int, x)
                    ));
                    assert((
                        iv::index_free(&self.root, orig_tail, x)
                            || iv::range_covers(range.start as int, range.end as int, x)
                    ) <==> (
                        iv::index_free(&orig_root, orig_tail, x)
                            || iv::range_covers(orig_start as int, orig_end as int, x)
                    ));
                };
                assert(iv::release_updates_coverage(
                    &orig_root,
                    orig_tail,
                    &self.root,
                    self.tail_start,
                    orig_start,
                    orig_end,
                ));
            }
        } else {
            #[cfg(verus_only)]
            proof_decl! {
                let ghost before_insert: Link = self.root;
            }
            #[cfg(verus_only)]
            proof! {
                assert(before_insert == self.root);
                assert((range.end as int) < (self.tail_start as int));
                assert(range.start < range.end);
                assert(iv::link_ok(&self.root));
                assert(iv::link_disjoint_from(
                    &self.root,
                    range.start as int,
                    range.end as int,
                ));
                assert(iv::link_points_below(&before_insert, orig_tail as int));
            }
            self.insert(range);
            #[cfg(verus_only)]
            proof! {
                assert(iv::insert_root_ok(
                    &before_insert,
                    &self.root,
                    range.start,
                    range.end,
                ));
                assert(self.tail_start == orig_tail);
                assert(iv::link_ok(&self.root));
                assert(iv::link_ordered(&self.root));
                iv::lemma_points_below_union(
                    &before_insert,
                    &self.root,
                    range.start as int,
                    range.end as int,
                    orig_tail as int,
                );
                assert(iv::link_points_below(&self.root, self.tail_start as int));
                assert(iv::index_ok(&self.root, self.tail_start));
                assert forall|x: int| iv::index_free(&self.root, self.tail_start, x) <==> (
                    iv::index_free(&orig_root, orig_tail, x)
                        || iv::range_covers(orig_start as int, orig_end as int, x)
                ) by {
                    assert(iv::link_covers(&self.root, x) <==> (
                        iv::link_covers(&before_insert, x)
                            || (range.start < range.end
                                && iv::range_covers(range.start as int, range.end as int, x))
                    ));
                    assert((
                        iv::index_free(&before_insert, orig_tail, x)
                            || iv::range_covers(range.start as int, range.end as int, x)
                    ) <==> (
                        iv::index_free(&orig_root, orig_tail, x)
                            || iv::range_covers(orig_start as int, orig_end as int, x)
                    ));
                };
                assert(iv::release_updates_coverage(
                    &orig_root,
                    orig_tail,
                    &self.root,
                    self.tail_start,
                    orig_start,
                    orig_end,
                ));
            }
        }
    }
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            requires
                range.start <= range.end,
                iv::link_ok(&self.root),
                range.start < range.end ==> iv::link_disjoint_from(
                    &self.root,
                    range.start as int,
                    range.end as int,
                ),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::insert_root_ok(
                    &old(self).root,
                    &final(self).root,
                    range.start,
                    range.end,
                ),
                final(self).tail_start == old(self).tail_start,
        )
    )]
    fn insert(&mut self, range: Range<usize>) {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_root: Link = self.root;
            let ghost old_tail: usize = self.tail_start;
            let ghost range_start: usize = range.start;
            let ghost range_end: usize = range.end;
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == self.root);
            assert(old_tail == self.tail_start);
            assert(range_start == range.start);
            assert(range_end == range.end);
            assert(range_start <= range_end);
            assert(iv::link_ok(&old_root));
            assert(iv::link_ordered(&old_root));
            assert(iv::link_summary_ok(&old_root));
            assert(iv::link_balanced(&old_root));
        }
        if range.start < range.end {
            let previous_root = self.root.take();
            #[cfg(verus_only)]
            proof! {
                assert(previous_root == old_root);
                assert(iv::link_ok(&previous_root));
                assert(iv::link_disjoint_from(
                    &previous_root,
                    range_start as int,
                    range_end as int,
                ));
            }
            let new_root = GapNode::insert(previous_root, range);
            self.root = Some(new_root);
            #[cfg(verus_only)]
            proof! {
                assert(iv::insert_ok(
                    &old_root,
                    &self.root,
                    range_start,
                    range_end,
                ));
                assert(iv::insert_root_ok(
                    &old_root,
                    &self.root,
                    range_start,
                    range_end,
                ));
            }
        }
        #[cfg(verus_only)]
        proof! {
            if !(range_start < range_end) {
                assert(self.root == old_root);
                assert(iv::insert_root_ok(
                    &old_root,
                    &self.root,
                    range_start,
                    range_end,
                ));
            }
            assert(iv::insert_root_ok(
                &old_root,
                &self.root,
                range_start,
                range_end,
            ));
            assert(self.tail_start == old_tail);
        }
    }
}

#[cfg(test)]
mod tests;
