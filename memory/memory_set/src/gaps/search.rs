//! First-fit lookup with checked half-open bounds and subtree-size pruning.

use core::ops::Range;

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use super::index_verification as iv;
use super::tree::Link;

#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures ret == ax_memory_addr::verification::is_power_of_two(value))
)]
fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & (value - 1)) == 0
}

#[cfg_attr(feature = "verus", verus_verify)]
pub(super) struct GapSearch {
    pub(super) lower: usize,
    pub(super) upper: usize,
    pub(super) size: usize,
    pub(super) align: usize,
    #[cfg(test)]
    pub(super) visited: core::cell::Cell<usize>,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl GapSearch {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("gap_search_request_validation")]
                super::verification::gap_search_new_accepts_exactly_valid_requests(
                    lower, upper, size, align, ret is Some
                ),
                ret is Some ==> {
                    let s = ret->0;
                    &&& s.lower == lower
                    &&& s.upper == upper
                    &&& s.size == size
                    &&& s.align == align
                },
                ret is Some ==> super::verification::request_is_valid(
                    ret->0.lower, ret->0.upper, ret->0.size, ret->0.align
                )
        )
    )]
    pub(super) fn new(lower: usize, upper: usize, size: usize, align: usize) -> Option<Self> {
        if size == 0 || !is_power_of_two(align) || !size.is_multiple_of(align) {
            return None;
        }
        if lower.checked_add(size)? > upper {
            return None;
        }
        Some(Self {
            lower,
            upper,
            size,
            align,
            #[cfg(test)]
            visited: core::cell::Cell::new(0),
        })
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                super::verification::request_is_valid(
                    self.lower, self.upper, self.size, self.align
                ),
                iv::link_ok(root),
            ensures
                #[verifier::proof_note("gap_tree_search_returns_lowest_candidate")]
                iv::gap_tree_search_returns_lowest_candidate(
                    root,
                    self.lower,
                    self.upper,
                    self.size,
                    self.align,
                    ret,
                ),
                #[verifier::proof_note("gap_tree_search_none_implies_no_candidate")]
                iv::gap_tree_search_none_implies_no_candidate(
                    root,
                    self.lower,
                    self.upper,
                    self.size,
                    self.align,
                    ret,
                ),
            decreases
                root,
        )
    )]
    pub(super) fn in_tree(&self, root: &Link) -> Option<usize> {
        let node = match root {
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::gap_tree_search_returns_lowest_candidate(
                        root,
                        self.lower,
                        self.upper,
                        self.size,
                        self.align,
                        None,
                    ));
                    assert(iv::gap_tree_search_none_implies_no_candidate(
                        root,
                        self.lower,
                        self.upper,
                        self.size,
                        self.align,
                        None,
                    ));
                }
                return None;
            }
            Some(node) => &**node,
        };
        #[cfg(verus_only)]
        proof! {
            assert(self.size > 0);
            assert(iv::link_ok(root));
            assert(iv::node_ok(node));
            assert(iv::node_ordered(node));
            assert(iv::node_summary_ok(node));
            assert(iv::node_balanced(node));
            assert(iv::link_ok(&node.left));
            assert(iv::link_ok(&node.right));
            assert(iv::link_ordered(&node.left));
            assert(iv::link_ordered(&node.right));
            assert(iv::link_summary_ok(&node.left));
            assert(iv::link_summary_ok(&node.right));
            assert(iv::link_balanced(&node.left));
            assert(iv::link_balanced(&node.right));
            assert(iv::link_points_below(&node.left, node.range.start as int));
            assert(iv::link_points_above(&node.right, node.range.end as int));
            assert((node.range.start as int) < (node.range.end as int));
            assert(node.max_length as int == iv::node_max_length(node));
            assert(iv::link_max_length(root) == iv::node_max_length(node));
        }
        #[cfg(test)]
        self.visited.set(self.visited.get() + 1);

        if node.max_length < self.size {
            #[cfg(verus_only)]
            proof! {
                assert forall|y: int| iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) implies false by {
                    if iv::link_candidate(
                        root, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_link_candidate_width(
                            root, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(iv::link_max_length(root) >= self.size as int);
                        assert(false);
                    }
                };
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    root, self.lower, self.upper, self.size, self.align, None
                ));
                assert(iv::gap_tree_search_none_implies_no_candidate(
                    root, self.lower, self.upper, self.size, self.align, None
                ));
            }
            return None;
        }
        if node.range.end <= self.lower {
            #[cfg(verus_only)]
            proof! {
                assert forall|y: int| iv::node_candidate(
                    node, self.lower, self.upper, self.size, self.align, y
                ) implies false by {
                    if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_node_candidate_false_if_end_le_lower(
                            node, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(false);
                    }
                };
                iv::lemma_points_below_to_ends(&node.left, node.range.start as int);
                assert((node.range.start as int - 1) < self.lower as int);
                assert forall|y: int| iv::link_candidate(
                    &node.left, self.lower, self.upper, self.size, self.align, y
                ) implies false by {
                    if iv::link_candidate(
                        &node.left, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_link_candidate_ge_lower(
                            &node.left, self.lower, self.upper, self.size, self.align, y
                        );
                        iv::lemma_link_candidate_lt(
                            &node.left,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.start as int - 1,
                        );
                        assert(false);
                    }
                };
                assert forall|y: int| #[trigger] iv::link_candidate(
                    &node.right, self.lower, self.upper, self.size, self.align, y
                ) implies iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) by {};
                assert forall|y: int| #[trigger] iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) implies iv::link_candidate(
                    &node.right, self.lower, self.upper, self.size, self.align, y
                ) by {
                    if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_node_candidate_false_if_end_le_lower(
                            node, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(false);
                    } else if iv::link_candidate(
                        &node.left, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_link_candidate_ge_lower(
                            &node.left, self.lower, self.upper, self.size, self.align, y
                        );
                        iv::lemma_link_candidate_lt(
                            &node.left,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.start as int - 1,
                        );
                        assert(false);
                    } else {
                        assert(iv::link_candidate(
                            &node.right, self.lower, self.upper, self.size, self.align, y
                        ));
                    }
                };
            }
            let result = self.in_tree(&node.right);
            #[cfg(verus_only)]
            proof! {
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    root, self.lower, self.upper, self.size, self.align, result
                ));
                assert(iv::gap_tree_search_none_implies_no_candidate(
                    root, self.lower, self.upper, self.size, self.align, result
                ));
            }
            return result;
        }
        if node.range.start >= self.upper {
            #[cfg(verus_only)]
            proof! {
                assert forall|y: int| iv::node_candidate(
                    node, self.lower, self.upper, self.size, self.align, y
                ) implies false by {
                    if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_node_candidate_false_if_start_ge_upper(
                            node, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(false);
                    }
                };
                iv::lemma_points_above_to_starts(&node.right, node.range.end as int);
                assert((node.range.end as int + 1) > self.upper as int);
                assert forall|y: int| iv::link_candidate(
                    &node.right, self.lower, self.upper, self.size, self.align, y
                ) implies false by {
                    if iv::link_candidate(
                        &node.right, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_link_candidate_lt_upper(
                            &node.right, self.lower, self.upper, self.size, self.align, y
                        );
                        iv::lemma_link_candidate_ge(
                            &node.right,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.end as int + 1,
                        );
                        assert(false);
                    }
                };
                assert forall|y: int| #[trigger] iv::link_candidate(
                    &node.left, self.lower, self.upper, self.size, self.align, y
                ) implies iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) by {};
                assert forall|y: int| #[trigger] iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) implies iv::link_candidate(
                    &node.left, self.lower, self.upper, self.size, self.align, y
                ) by {
                    if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_node_candidate_false_if_start_ge_upper(
                            node, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(false);
                    } else if iv::link_candidate(
                        &node.right, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_link_candidate_lt_upper(
                            &node.right, self.lower, self.upper, self.size, self.align, y
                        );
                        iv::lemma_link_candidate_ge(
                            &node.right,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.end as int + 1,
                        );
                        assert(false);
                    } else {
                        assert(iv::link_candidate(
                            &node.left, self.lower, self.upper, self.size, self.align, y
                        ));
                    }
                };
            }
            let result = self.in_tree(&node.left);
            #[cfg(verus_only)]
            proof! {
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    root, self.lower, self.upper, self.size, self.align, result
                ));
                assert(iv::gap_tree_search_none_implies_no_candidate(
                    root, self.lower, self.upper, self.size, self.align, result
                ));
            }
            return result;
        }

        let left_result = self.in_tree(&node.left);
        if let Some(found) = left_result {
            #[cfg(verus_only)]
            proof! {
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    &node.left, self.lower, self.upper, self.size, self.align, Some(found)
                ));
                assert(iv::link_candidate(
                    &node.left, self.lower, self.upper, self.size, self.align, found as int
                ));
                assert(iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, found as int
                ));
                iv::lemma_points_below_to_ends(&node.left, node.range.start as int);
                iv::lemma_link_candidate_lt(
                    &node.left,
                    self.lower,
                    self.upper,
                    self.size,
                    self.align,
                    found as int,
                    node.range.start as int - 1,
                );
                assert((found as int) < node.range.start as int);
                iv::lemma_points_above_to_starts(&node.right, node.range.end as int);
                assert forall|y: int| iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) implies (found as int) <= y by {
                    if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        iv::lemma_node_candidate_bounds(
                            node, self.lower, self.upper, self.size, self.align, y
                        );
                        assert(y >= node.range.start as int);
                    } else if iv::link_candidate(
                        &node.left, self.lower, self.upper, self.size, self.align, y
                    ) {
                        assert((found as int) <= y);
                    } else {
                        iv::lemma_link_candidate_ge(
                            &node.right,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.end as int + 1,
                        );
                        assert(y >= node.range.end as int + 1);
                        assert(y > found as int);
                    }
                };
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    root, self.lower, self.upper, self.size, self.align, Some(found)
                ));
                assert(iv::gap_tree_search_none_implies_no_candidate(
                    root, self.lower, self.upper, self.size, self.align, Some(found)
                ));
            }
            return Some(found);
        }
        #[cfg(verus_only)]
        proof! {
            assert(left_result == None);
            assert forall|y: int| #[trigger] iv::link_candidate(
                &node.left, self.lower, self.upper, self.size, self.align, y
            ) implies false by {};
        }
        let middle_result = self.in_gap(node.range.start..node.range.end);
        if let Some(found) = middle_result {
            #[cfg(verus_only)]
            proof! {
                assert(middle_result == Some(found));
                assert(middle_result is Some);
                assert(super::verification::gap_search_returns_lowest_candidate(
                    self.lower,
                    self.upper,
                    node.range.start,
                    node.range.end,
                    self.size,
                    self.align,
                    Some(found),
                ));
                assert(super::verification::in_gap_candidate(
                    self.lower,
                    self.upper,
                    node.range.start,
                    node.range.end,
                    self.size,
                    self.align,
                    found as int,
                ));
                assert(iv::node_candidate(
                    node, self.lower, self.upper, self.size, self.align, found as int
                ));
                assert(iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, found as int
                ));
                iv::lemma_node_candidate_bounds(
                    node, self.lower, self.upper, self.size, self.align, found as int
                );
                iv::lemma_points_above_to_starts(&node.right, node.range.end as int);
                assert forall|y: int| iv::link_candidate(
                    root, self.lower, self.upper, self.size, self.align, y
                ) implies (found as int) <= y by {
                    if iv::link_candidate(
                        &node.left, self.lower, self.upper, self.size, self.align, y
                    ) {
                        assert(false);
                    } else if iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) {
                        assert(iv::link_candidate(
                            root, self.lower, self.upper, self.size, self.align, y
                        ));
                        // middle ensures gives minimum for node candidates
                        assert(super::verification::in_gap_candidate(
                            self.lower,
                            self.upper,
                            node.range.start,
                            node.range.end,
                            self.size,
                            self.align,
                            y,
                        ));
                        assert((found as int) <= y);
                    } else {
                        assert(iv::link_candidate(
                            &node.right, self.lower, self.upper, self.size, self.align, y
                        ));
                        iv::lemma_link_candidate_ge(
                            &node.right,
                            self.lower,
                            self.upper,
                            self.size,
                            self.align,
                            y,
                            node.range.end as int + 1,
                        );
                        assert(y >= node.range.end as int + 1);
                        assert((found as int) < node.range.end as int);
                    }
                };
                assert(iv::gap_tree_search_returns_lowest_candidate(
                    root, self.lower, self.upper, self.size, self.align, Some(found)
                ));
                assert(iv::gap_tree_search_none_implies_no_candidate(
                    root, self.lower, self.upper, self.size, self.align, Some(found)
                ));
            }
            return Some(found);
        }
        #[cfg(verus_only)]
        proof! {
            assert(middle_result == None);
                    assert(super::verification::gap_search_none_implies_no_candidate(
                        self.lower,
                        self.upper,
                        node.range.start,
                        node.range.end,
                        self.size,
                        self.align,
                        None,
                    ));
                    assert forall|y: int| iv::node_candidate(
                        node, self.lower, self.upper, self.size, self.align, y
                    ) implies false by {
                        if iv::node_candidate(
                            node, self.lower, self.upper, self.size, self.align, y
                        ) {
                            assert(super::verification::in_gap_candidate(
                                self.lower,
                                self.upper,
                                node.range.start,
                                node.range.end,
                                self.size,
                                self.align,
                                y,
                            ));
                            assert(false);
                        }
                    };
                    assert forall|y: int| #[trigger] iv::link_candidate(
                        &node.right, self.lower, self.upper, self.size, self.align, y
                    ) implies iv::link_candidate(
                        root, self.lower, self.upper, self.size, self.align, y
                    ) by {};
                    assert forall|y: int| #[trigger] iv::link_candidate(
                        root, self.lower, self.upper, self.size, self.align, y
                    ) implies iv::link_candidate(
                        &node.right, self.lower, self.upper, self.size, self.align, y
                    ) by {
                        if iv::node_candidate(
                            node, self.lower, self.upper, self.size, self.align, y
                        ) {
                            assert(super::verification::in_gap_candidate(
                                self.lower,
                                self.upper,
                                node.range.start,
                                node.range.end,
                                self.size,
                                self.align,
                                y,
                            ));
                            assert(false);
                        } else if iv::link_candidate(
                            &node.left, self.lower, self.upper, self.size, self.align, y
                        ) {
                            assert(iv::gap_tree_search_none_implies_no_candidate(
                                &node.left,
                                self.lower,
                                self.upper,
                                self.size,
                                self.align,
                                None,
                            ));
                            assert(false);
                        } else {
                            assert(iv::link_candidate(
                                &node.right, self.lower, self.upper, self.size, self.align, y
                            ));
                        }
                    };
        }
        let result = self.in_tree(&node.right);
        #[cfg(verus_only)]
        proof! {
            assert(iv::gap_tree_search_returns_lowest_candidate(
                root, self.lower, self.upper, self.size, self.align, result
            ));
            assert(iv::gap_tree_search_none_implies_no_candidate(
                root, self.lower, self.upper, self.size, self.align, result
            ));
        }
        result
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                super::verification::request_is_valid(
                    self.lower, self.upper, self.size, self.align
                ),
            ensures
                #[verifier::proof_note("gap_search_returns_lowest_candidate")]
                super::verification::gap_search_returns_lowest_candidate(
                    self.lower,
                    self.upper,
                    range.start,
                    range.end,
                    self.size,
                    self.align,
                    ret,
                ),
                #[verifier::proof_note("gap_search_none_implies_no_candidate")]
                super::verification::gap_search_none_implies_no_candidate(
                    self.lower,
                    self.upper,
                    range.start,
                    range.end,
                    self.size,
                    self.align,
                    ret,
                ),
        )
    )]
    pub(super) fn in_gap(&self, range: Range<usize>) -> Option<usize> {
        #[cfg(verus_only)]
        proof! {
            let l: int = vstd::math::max(self.lower as int, range.start as int);
            assert(0 < self.align as int);
            assert(ax_memory_addr::verification::is_power_of_two(self.align));
            super::verification::lemma_next_multiple_props(l, self.align as int);
        }
        // For a power-of-two alignment, checked_next_multiple_of matches
        // `(x + align - 1) & !(align - 1)` and rejects unrepresentable results.
        let start = range
            .start
            .max(self.lower)
            .checked_next_multiple_of(self.align)?;
        let limit = range.end.min(self.upper);
        #[cfg(verus_only)]
        proof! {
            let l: int = vstd::math::max(self.lower as int, range.start as int);
            assert(start as int == vstd::std_specs::num::next_multiple_of(l, self.align as int));
            assert(l <= start as int);
            assert(start as int % (self.align as int) == 0);
        }
        let end = start.checked_add(self.size)?;
        if end <= limit {
            #[cfg(verus_only)]
            proof! {
                let l: int = vstd::math::max(self.lower as int, range.start as int);
                assert(super::verification::in_gap_candidate(
                    self.lower, self.upper, range.start, range.end, self.size, self.align, start as int
                ));
                assert forall|y: int|
                    super::verification::in_gap_candidate(
                        self.lower, self.upper, range.start, range.end, self.size, self.align, y
                    ) implies (start as int) <= y by {
                    super::verification::lemma_next_multiple_props(l, self.align as int);
                }
            }
            Some(start)
        } else {
            #[cfg(verus_only)]
            proof! {
                let l: int = vstd::math::max(self.lower as int, range.start as int);
                assert forall|y: int|
                    super::verification::in_gap_candidate(
                        self.lower, self.upper, range.start, range.end, self.size, self.align, y
                    ) implies false by {
                    super::verification::lemma_next_multiple_props(l, self.align as int);
                }
            }
            None
        }
    }
}
