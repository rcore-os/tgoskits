//! First-fit lookup with checked half-open bounds and subtree-size pruning.

use core::ops::Range;

#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::tree::GapNode;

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

    // Explicitly outside the single-gap proof scope; the checker records this exclusion.
    #[cfg_attr(all(feature = "verus", verus_only), verifier::external)]
    pub(super) fn in_tree(&self, root: Option<&GapNode>) -> Option<usize> {
        let node = root?;
        #[cfg(test)]
        self.visited.set(self.visited.get() + 1);

        if node.max_length < self.size {
            return None;
        }
        if node.range.end <= self.lower {
            return self.in_tree(node.right.as_deref());
        }
        if node.range.start >= self.upper {
            return self.in_tree(node.left.as_deref());
        }
        self.in_tree(node.left.as_deref())
            .or_else(|| self.in_gap(node.range.clone()))
            .or_else(|| self.in_tree(node.right.as_deref()))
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
