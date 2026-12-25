//! Mathematical views, invariants, and lemmas for the free-gap index.
//!
//! These predicates describe the tree shape, its ordered interval set, and the
//! implicit free tail. They are compiled only with the `verus` feature and do
//! not add runtime fields or branches.

use core::ops::Range;

#[cfg(verus_only)]
use vstd::arithmetic::div_mod::lemma_div_minus_one;
#[cfg(verus_only)]
use vstd::arithmetic::power::lemma_pow0;
#[cfg(verus_only)]
use vstd::arithmetic::power2::{
    lemma_pow2, lemma_pow2_strictly_increases, lemma_pow2_unfold, lemma2_to64,
};
use vstd::{arithmetic::power2::pow2, prelude::*};

use super::tree::{GapNode, Link};

verus! {

// ---------------------------------------------------------------------------
// Tree structure and summaries
// ---------------------------------------------------------------------------

pub(crate) open spec fn node_len(node: &GapNode) -> int {
    node.range.end as int - node.range.start as int
}

pub(crate) open spec fn max_int(a: int, b: int) -> int {
    if a >= b { a } else { b }
}

pub(crate) open spec fn max_nat(a: nat, b: nat) -> nat {
    if a >= b { a } else { b }
}

pub(crate) open spec fn node_height(node: &GapNode) -> nat
    decreases node,
{
    1 + max_nat(link_height(&node.left), link_height(&node.right))
}

pub(crate) open spec fn link_height(link: &Link) -> nat
    decreases link,
{
    match link {
        None => 0,
        Some(node) => node_height(node),
    }
}

pub(crate) open spec fn node_max_length(node: &GapNode) -> int
    decreases node,
{
    max_int(
        node_len(node),
        max_int(link_max_length(&node.left), link_max_length(&node.right)),
    )
}

pub(crate) open spec fn link_max_length(link: &Link) -> int
    decreases link,
{
    match link {
        None => 0,
        Some(node) => node_max_length(node),
    }
}

pub(crate) open spec fn node_count(node: &GapNode) -> nat
    decreases node,
{
    1 + link_count(&node.left) + link_count(&node.right)
}

pub(crate) open spec fn link_count(link: &Link) -> nat
    decreases link,
{
    match link {
        None => 0,
        Some(node) => node_count(node),
    }
}

// ---------------------------------------------------------------------------
// Ordered intervals
// ---------------------------------------------------------------------------

pub(crate) open spec fn link_points_below(link: &Link, bound: int) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => ((node.range.end as int) < bound && link_points_below(&node.left, bound) && link_points_below(&node.right, bound)),
    }
}

pub(crate) open spec fn link_points_above(link: &Link, bound: int) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => ((node.range.start as int) > bound && link_points_above(&node.left, bound) && link_points_above(&node.right, bound)),
    }
}

pub(crate) open spec fn node_ordered(node: &GapNode) -> bool
    decreases node,
{
    node.range.start < node.range.end && link_ordered(&node.left) && link_ordered(&node.right) && link_points_below(&node.left, node.range.start as int) && link_points_above(&node.right, node.range.end as int)
}

pub(crate) open spec fn link_ordered(link: &Link) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => node_ordered(node),
    }
}

pub(crate) open spec fn link_contains_interval(link: &Link, start: int, end: int) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => node_contains_interval(node, start, end),
    }
}

pub(crate) open spec fn node_contains_interval(node: &GapNode, start: int, end: int) -> bool
    decreases node,
{
    (node.range.start as int == start && node.range.end as int == end) || link_contains_interval(&node.left, start, end) || link_contains_interval(&node.right, start, end)
}

// ---------------------------------------------------------------------------
// Summaries and balance
// ---------------------------------------------------------------------------

pub(crate) open spec fn node_summary_ok(node: &GapNode) -> bool
    decreases node,
{
    node.height as nat == node_height(node) && node.max_length as int == node_max_length(node) && link_summary_ok(&node.left) && link_summary_ok(&node.right)
}

pub(crate) open spec fn link_summary_ok(link: &Link) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => node_summary_ok(node),
    }
}

pub(crate) open spec fn node_balanced(node: &GapNode) -> bool
    decreases node,
{
    link_balanced(&node.left) && link_balanced(&node.right) && link_height(&node.left) <= link_height(&node.right) + 1 && link_height(&node.right) <= link_height(&node.left) + 1
}

pub(crate) open spec fn link_balanced(link: &Link) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => node_balanced(node),
    }
}

pub(crate) open spec fn node_ok(node: &GapNode) -> bool {
    node_ordered(node) && node_summary_ok(node) && node_balanced(node)
}

pub(crate) open spec fn link_ok(link: &Link) -> bool {
    link_ordered(link) && link_summary_ok(link) && link_balanced(link)
}

pub(crate) open spec fn opt_ok(root: Option<&GapNode>) -> bool {
    match root {
        None => true,
        Some(node) => node_ok(node),
    }
}

pub(crate) open spec fn link_is_some(link: &Link) -> bool {
    match link {
        None => false,
        Some(_) => true,
    }
}

pub(crate) open spec fn link_stored_height(link: &Link) -> nat {
    match link {
        None => 0,
        Some(node) => node.height as nat,
    }
}

pub(crate) open spec fn link_left_height(link: &Link) -> nat {
    match link {
        None => 0,
        Some(node) => link_height(&node.left),
    }
}

pub(crate) open spec fn link_right_height(link: &Link) -> nat {
    match link {
        None => 0,
        Some(node) => link_height(&node.right),
    }
}

pub(crate) open spec fn link_left_balanced(link: &Link) -> bool {
    match link {
        None => true,
        Some(node) => link_balanced(&node.left),
    }
}

pub(crate) open spec fn link_right_balanced(link: &Link) -> bool {
    match link {
        None => true,
        Some(node) => link_balanced(&node.right),
    }
}

pub(crate) open spec fn node_points_below(node: &GapNode, bound: int) -> bool {
    (node.range.end as int) < bound && link_points_below(&node.left, bound) && link_points_below(&node.right, bound)
}

pub(crate) open spec fn node_points_above(node: &GapNode, bound: int) -> bool {
    (node.range.start as int) > bound && link_points_above(&node.left, bound) && link_points_above(&node.right, bound)
}

pub(crate) open spec fn rotation_left_balanced_result(node: &GapNode) -> bool {
    match node.right {
        None => false,
        Some(right) => {
            let l = link_height(&node.left);
            let a = link_height(&right.left);
            let b = link_height(&right.right);
            &&& link_balanced(&node.left)
            &&& link_balanced(&right.left)
            &&& link_balanced(&right.right)
            &&& l <= a + 1
            &&& a <= l + 1
            &&& 1 + max_nat(l, a) <= b + 1
            &&& b <= (1 + max_nat(l, a)) + 1
        }
    }
}

pub(crate) open spec fn rotation_right_balanced_result(node: &GapNode) -> bool {
    match node.left {
        None => false,
        Some(left) => {
            let a = link_height(&left.left);
            let b = link_height(&left.right);
            let r = link_height(&node.right);
            &&& link_balanced(&left.left)
            &&& link_balanced(&left.right)
            &&& link_balanced(&node.right)
            &&& b <= r + 1
            &&& r <= b + 1
            &&& a <= (1 + max_nat(b, r)) + 1
            &&& 1 + max_nat(b, r) <= a + 1
        }
    }
}

// ---------------------------------------------------------------------------
// Point coverage and update semantics
// ---------------------------------------------------------------------------

pub(crate) open spec fn range_covers(start: int, end: int, x: int) -> bool {
    start <= x && x < end
}

pub(crate) open spec fn node_covers(node: &GapNode, x: int) -> bool
    decreases node,
{
    range_covers(node.range.start as int, node.range.end as int, x) || link_covers(&node.left, x) || link_covers(&node.right, x)
}

pub(crate) open spec fn link_covers(link: &Link, x: int) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => node_covers(node, x),
    }
}

pub(crate) open spec fn opt_covers(root: Option<&GapNode>, x: int) -> bool {
    match root {
        None => false,
        Some(node) => node_covers(node, x),
    }
}

pub(crate) open spec fn link_disjoint_from(link: &Link, start: int, end: int) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => (((node.range.end as int) < start || end < node.range.start as int) && link_disjoint_from(&node.left, start, end) && link_disjoint_from(&node.right, start, end)),
    }
}

pub(crate) open spec fn node_covers_with_start(node: &GapNode, start: int, x: int) -> bool
    decreases node,
{
    (node.range.start as int == start && range_covers(node.range.start as int, node.range.end as int, x)) || link_covers_with_start(&node.left, start, x) || link_covers_with_start(&node.right, start, x)
}

pub(crate) open spec fn link_covers_with_start(link: &Link, start: int, x: int) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => node_covers_with_start(node, start, x),
    }
}

pub(crate) open spec fn index_ok(root: &Link, tail_start: usize) -> bool {
    link_ok(root) && link_points_below(root, tail_start as int)
}

pub(crate) open spec fn index_free(root: &Link, tail_start: usize, x: int) -> bool {
    link_covers(root, x) || (tail_start as int <= x && x < usize::MAX as int)
}

// ---------------------------------------------------------------------------
// Search specs
// ---------------------------------------------------------------------------

pub(crate) open spec fn node_candidate(
    node: &GapNode,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
) -> bool {
    super::verification::in_gap_candidate(
        lower, upper, node.range.start, node.range.end, size, align, x,
    )
}

pub(crate) open spec fn link_candidate(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => (node_candidate(node, lower, upper, size, align, x) || link_candidate(&node.left, lower, upper, size, align, x) || link_candidate(&node.right, lower, upper, size, align, x)),
    }
}

pub(crate) open spec fn opt_candidate(
    root: Option<&GapNode>,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
) -> bool {
    match root {
        None => false,
        Some(node) => (node_candidate(node, lower, upper, size, align, x) || link_candidate(&node.left, lower, upper, size, align, x) || link_candidate(&node.right, lower, upper, size, align, x)),
    }
}

pub(crate) open spec fn index_candidate(
    root: &Link,
    tail_start: usize,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
) -> bool {
    link_candidate(root, lower, upper, size, align, x) || super::verification::in_gap_candidate(
            lower, upper, tail_start, usize::MAX, size, align, x,
        )
}

pub(crate) open spec fn gap_tree_search_returns_lowest_candidate(
    root: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    result: Option<usize>,
) -> bool {
    result is Some ==> {
        &&& link_candidate(root, lower, upper, size, align, result->0 as int)
        &&& forall|y: int|
            #[trigger] link_candidate(root, lower, upper, size, align, y) ==> (result->0 as int) <= y
    }
}

pub(crate) open spec fn gap_tree_search_none_implies_no_candidate(
    root: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    result: Option<usize>,
) -> bool {
    result is None ==> forall|y: int|
        #[trigger] link_candidate(root, lower, upper, size, align, y) ==> false
}

pub(crate) open spec fn gap_index_find_returns_lowest_candidate(
    root: &Link,
    tail_start: usize,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    result: Option<usize>,
) -> bool {
    if super::verification::request_is_valid(lower, upper, size, align) {
        (result is Some ==> {
            &&& index_candidate(root, tail_start, lower, upper, size, align, result->0 as int)
            &&& forall|y: int|
                #[trigger] index_candidate(root, tail_start, lower, upper, size, align, y)
                    ==> (result->0 as int) <= y
        }) && (result is None ==> forall|y: int|
            #[trigger] index_candidate(root, tail_start, lower, upper, size, align, y)
                ==> false)
    } else {
        result is None
    }
}

pub(crate) open spec fn index_pointwise_candidate(
    root: &Link,
    tail_start: usize,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    start: int,
) -> bool {
    &&& lower as int <= start
    &&& start + size as int <= upper as int
    &&& start % (align as int) == 0
    &&& forall|x: int| range_covers(start, start + size as int, x)
        ==> #[trigger] index_free(root, tail_start, x)
}

// ---------------------------------------------------------------------------
// Update semantics and preconditions
// ---------------------------------------------------------------------------

pub(crate) open spec fn occupy_updates_coverage(
    old_root: &Link,
    old_tail: usize,
    new_root: &Link,
    new_tail: usize,
    range_start: usize,
    range_end: usize,
) -> bool {
    forall|x: int| #[trigger] index_free(new_root, new_tail, x) <==> (
        index_free(old_root, old_tail, x) && !range_covers(range_start as int, range_end as int, x)
    )
}

pub(crate) open spec fn release_updates_coverage(
    old_root: &Link,
    old_tail: usize,
    new_root: &Link,
    new_tail: usize,
    range_start: usize,
    range_end: usize,
) -> bool {
    forall|x: int| #[trigger] index_free(new_root, new_tail, x) <==> (
        index_free(old_root, old_tail, x) || range_covers(range_start as int, range_end as int, x)
    )
}

pub(crate) open spec fn occupy_range_is_free(
    root: &Link,
    tail_start: usize,
    range_start: usize,
    range_end: usize,
) -> bool {
    forall|x: int|
        range_covers(range_start as int, range_end as int, x) ==> index_free(root, tail_start, x)
}

pub(crate) open spec fn link_contains_covering_range(
    link: &Link,
    range_start: usize,
    range_end: usize,
) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => ((node.range.start as int) <= range_start as int && (range_end as int) <= node.range.end as int) || link_contains_covering_range(&node.left, range_start, range_end) || link_contains_covering_range(&node.right, range_start, range_end),
    }
}

pub(crate) open spec fn predecessor_ok(link: &Link, start: usize, result: Option<Range<usize>>) -> bool {
    match result {
        None => forall|s: int, e: int|
            link_contains_interval(link, s, e) ==> s > start as int,
        Some(range) => link_contains_interval(link, range.start as int, range.end as int) && (range.start as int) <= start as int && forall|s: int, e: int|
                link_contains_interval(link, s, e) && s <= start as int ==> s <= range.start as int,
    }
}

pub(crate) open spec fn successor_ok(link: &Link, start: usize, result: Option<Range<usize>>) -> bool {
    match result {
        None => forall|s: int, e: int|
            link_contains_interval(link, s, e) ==> s < start as int,
        Some(range) => link_contains_interval(link, range.start as int, range.end as int) && (range.start as int) >= start as int && forall|s: int, e: int|
                link_contains_interval(link, s, e) && s >= start as int ==> (range.start as int) <= s,
    }
}

pub(crate) open spec fn link_is_none(link: &Link) -> bool {
    match link {
        None => true,
        Some(_) => false,
    }
}

pub(crate) open spec fn insert_ok(
    old_root: &Link,
    new_link: &Link,
    range_start: usize,
    range_end: usize,
) -> bool {
    &&& link_ok(new_link)
    &&& forall|x: int| #[trigger] link_covers(new_link, x) <==> (
        link_covers(old_root, x) || range_covers(range_start as int, range_end as int, x)
    )
    &&& (link_height(new_link) as int) <= (link_height(old_root) as int) + 1
    &&& (link_height(new_link) as int) >= (link_height(old_root) as int)
}

pub(crate) open spec fn insert_root_ok(
    old_link: &Link,
    new_link: &Link,
    range_start: usize,
    range_end: usize,
) -> bool {
    &&& link_ok(new_link)
    &&& forall|x: int| #[trigger] link_covers(new_link, x) <==> (
        link_covers(old_link, x)
            || (range_start < range_end
                && range_covers(range_start as int, range_end as int, x))
    )
    &&& (link_height(new_link) as int) <= (link_height(old_link) as int) + 1
    &&& (link_height(new_link) as int) >= (link_height(old_link) as int)
}

pub(crate) open spec fn interval_at_start(link: &Link, start: usize) -> Option<Range<usize>>
    decreases link,
{
    match link {
        None => None,
        Some(node) => {
            if node.range.start == start {
                Some(node.range.start..node.range.end)
            } else if start < node.range.start {
                interval_at_start(&node.left, start)
            } else {
                interval_at_start(&node.right, start)
            }
        }
    }
}

pub(crate) open spec fn interval_start_exists(
    link: &Link,
    start: usize,
) -> bool
    decreases link,
{
    match link {
        None => false,
        Some(node) => {
            if node.range.start == start {
                true
            } else if start < node.range.start {
                interval_start_exists(&node.left, start)
            } else {
                interval_start_exists(&node.right, start)
            }
        }
    }
}

pub(crate) open spec fn remove_count_ok(
    old_root: &Link,
    new_link: &Link,
    start: usize,
) -> bool {
    if interval_start_exists(old_root, start) {
        (link_count(new_link) as nat) + 1 == link_count(old_root)
    } else {
        link_count(new_link) == link_count(old_root)
    }
}

pub(crate) open spec fn interval_at_start_covers(
    link: &Link,
    start: usize,
    x: int,
) -> bool {
    match interval_at_start(link, start) {
        Some(range) => range_covers(range.start as int, range.end as int, x),
        None => false,
    }
}

pub(crate) open spec fn remove_call_ok(
    old_root: &Link,
    new_link: &Link,
    start: usize,
) -> bool {
    &&& link_ok(new_link)
    &&& forall|x: int| #[trigger] link_covers(new_link, x) <==> (
        link_covers(old_root, x) && !interval_at_start_covers(old_root, start, x)
    )
    &&& (link_height(new_link) as int) <= (link_height(old_root) as int)
    &&& (link_height(new_link) as int) >= (link_height(old_root) as int) - 1
}

pub(crate) open spec fn take_first_ok(
    old_link: &Link,
    rest: &Link,
    first: &GapNode,
) -> bool {
    &&& link_ok(old_link)
    &&& link_ok(rest)
    &&& link_is_none(&first.left)
    &&& link_is_none(&first.right)
    &&& (first.range.start as int) < (first.range.end as int)
    &&& link_contains_interval(old_link, first.range.start as int, first.range.end as int)
    &&& forall|s: int, e: int|
        link_contains_interval(old_link, s, e) ==> s >= first.range.start as int
    &&& forall|x: int| #[trigger] link_covers(old_link, x) <==> (
        link_covers(rest, x)
            || range_covers(first.range.start as int, first.range.end as int, x)
    )
    &&& link_points_above(rest, first.range.end as int)
    &&& (link_height(rest) as int) <= (link_height(old_link) as int)
    &&& (link_height(rest) as int) + 1 >= (link_height(old_link) as int)
    &&& link_count(rest) + 1 == link_count(old_link)
}

// ---------------------------------------------------------------------------
// Bounds and cardinality lemmas
// ---------------------------------------------------------------------------

pub(crate) open spec fn link_starts_at_least(link: &Link, lo: int) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => (node.range.start as int) >= lo && link_starts_at_least(&node.left, lo) && link_starts_at_least(&node.right, lo),
    }
}

pub(crate) open spec fn link_ends_at_most(link: &Link, hi: int) -> bool
    decreases link,
{
    match link {
        None => true,
        Some(node) => (node.range.end as int) <= hi && link_ends_at_most(&node.left, hi) && link_ends_at_most(&node.right, hi),
    }
}

pub(crate) open spec fn node_starts_at_least(node: &GapNode, lo: int) -> bool {
    (node.range.start as int) >= lo && link_starts_at_least(&node.left, lo) && link_starts_at_least(&node.right, lo)
}

pub(crate) open spec fn node_ends_at_most(node: &GapNode, hi: int) -> bool {
    (node.range.end as int) <= hi && link_ends_at_most(&node.left, hi) && link_ends_at_most(&node.right, hi)
}

pub(crate) proof fn lemma_points_below_to_ends(link: &Link, bound: int)
    requires
        link_points_below(link, bound),
    ensures
        link_ends_at_most(link, bound - 1),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            lemma_points_below_to_ends(&node.left, bound);
            lemma_points_below_to_ends(&node.right, bound);
        }
    }
}

pub(crate) proof fn lemma_points_above_to_starts(link: &Link, bound: int)
    requires
        link_points_above(link, bound),
    ensures
        link_starts_at_least(link, bound + 1),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            lemma_points_above_to_starts(&node.left, bound);
            lemma_points_above_to_starts(&node.right, bound);
        }
    }
}

pub(crate) proof fn lemma_usize_link_bounds(link: &Link)
    ensures
        link_starts_at_least(link, 0),
        link_ends_at_most(link, usize::MAX as int),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            lemma_usize_link_bounds(&node.left);
            lemma_usize_link_bounds(&node.right);
            assert((node.range.start as int) >= 0);
            assert((node.range.end as int) <= usize::MAX as int);
        }
    }
}

pub(crate) proof fn lemma_usize_node_bounds(node: &GapNode)
    ensures
        node_starts_at_least(node, 0),
        node_ends_at_most(node, usize::MAX as int),
{
    lemma_usize_link_bounds(&node.left);
    lemma_usize_link_bounds(&node.right);
    assert((node.range.start as int) >= 0);
    assert((node.range.end as int) <= usize::MAX as int);
}

pub(crate) proof fn lemma_count_bound_link(link: &Link, lo: int, hi: int)
    requires
        link_ordered(link),
        link_starts_at_least(link, lo),
        link_ends_at_most(link, hi),
        lo <= hi + 1,
    ensures
        2 * (link_count(link) as int) <= hi - lo + 1,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            let s = node.range.start as int;
            let e = node.range.end as int;
            lemma_points_below_to_ends(&node.left, s);
            lemma_points_above_to_starts(&node.right, e);
            lemma_count_bound_link(&node.left, lo, s - 1);
            lemma_count_bound_link(&node.right, e + 1, hi);
            assert(node.range.start < node.range.end);
        }
    }
}

pub(crate) proof fn lemma_count_bound_node(node: &GapNode)
    requires
        node_ordered(node),
    ensures
        2 * (node_count(node) as int) <= usize::MAX as int + 1,
{
    let s = node.range.start as int;
    let e = node.range.end as int;
    lemma_usize_node_bounds(node);
    lemma_points_below_to_ends(&node.left, s);
    lemma_points_above_to_starts(&node.right, e);
    lemma_count_bound_link(&node.left, 0, s - 1);
    lemma_count_bound_link(&node.right, e + 1, usize::MAX as int);
    assert(node.range.start < node.range.end);
}

pub(crate) proof fn lemma_pow2_mono(a: nat, b: nat)
    requires
        a <= b,
    ensures
        pow2(a) <= pow2(b),
{
    if a < b {
        lemma_pow2_strictly_increases(a, b);
    }
}

pub(crate) proof fn lemma_avl_count_lower_link(link: &Link)
    requires
        link_balanced(link),
    ensures
        (link_count(link) as int) >= pow2((link_height(link) / 2nat) as nat) as int - 1,
    decreases link,
{
    match link {
        None => {
            lemma_pow0(2);
            lemma_pow2(0);
        }
        Some(node) => {
            lemma_avl_count_lower_node(node);
            assert(link_count(link) == node_count(node));
            assert(link_height(link) == node_height(node));
        }
    }
}

pub(crate) proof fn lemma_avl_count_lower_node(node: &GapNode)
    requires
        node_balanced(node),
    ensures
        (node_count(node) as int) >= pow2((node_height(node) / 2nat) as nat) as int - 1,
    decreases node,
{
    let hl: nat = link_height(&node.left);
    let hr: nat = link_height(&node.right);
    let h: nat = node_height(node);
    lemma_avl_count_lower_link(&node.left);
    lemma_avl_count_lower_link(&node.right);
    if h >= 2 {
        assert(hl >= h - 2);
        assert(hr >= h - 2);
        assert(h / 2nat >= 1);
        let k: nat = ((h - 2) as nat) / 2nat;
        lemma_div_minus_one(h as int, 2);
        assert(k == h / 2nat - 1);
        lemma_pow2_mono(k, hl / 2nat);
        lemma_pow2_mono(k, hr / 2nat);
        lemma_pow2_unfold(h / 2nat);
        assert((h / 2nat) as nat == k + 1);
    }
}

pub(crate) proof fn lemma_height_bound_link(link: &Link)
    requires
        link_ordered(link),
        link_balanced(link),
    ensures
        link_height(link) <= 127,
{
    match link {
        None => {}
        Some(node) => lemma_height_bound_node(node),
    }
}

pub(crate) proof fn lemma_height_bound_node(node: &GapNode)
    requires
        node_ordered(node),
        node_balanced(node),
    ensures
        node_height(node) <= 127,
{
    let h: nat = node_height(node);
    let c: nat = node_count(node);
    lemma_count_bound_node(node);
    lemma_avl_count_lower_node(node);
    lemma2_to64();
    assert(usize::MAX as int + 1 <= 0x1_0000_0000_0000_0000);
    assert(2 * (c as int) <= 0x1_0000_0000_0000_0000);
    assert(c as int <= 0x8000_0000_0000_0000);
    if h >= 128 {
        assert(h / 2nat >= 64);
        if h / 2nat == 64 {
            assert(pow2(64) == 0x1_0000_0000_0000_0000);
        } else {
            lemma_pow2_strictly_increases(64, h / 2nat);
        }
        assert(pow2(h / 2nat) >= 0x1_0000_0000_0000_0000);
        assert(c as int >= pow2(h / 2nat) as int - 1);
    }
}

pub(crate) proof fn lemma_rotate_left_height_range(l: nat, a: nat, b: nat)
    ensures
        {
            let old_h = 1 + max_nat(l, 1 + max_nat(a, b));
            let new_h = 1 + max_nat(1 + max_nat(l, a), b);
            &&& new_h <= old_h + 1
            &&& new_h >= old_h - 1
        },
{
    assert(1 + max_nat(a, b) >= a);
    assert(1 + max_nat(a, b) >= b);
}

pub(crate) proof fn lemma_rotate_right_height_range(a: nat, b: nat, r: nat)
    ensures
        {
            let old_h = 1 + max_nat(1 + max_nat(a, b), r);
            let new_h = 1 + max_nat(a, 1 + max_nat(b, r));
            &&& new_h <= old_h + 1
            &&& new_h >= old_h - 1
        },
{
    assert(1 + max_nat(a, b) >= a);
    assert(1 + max_nat(a, b) >= b);
}

pub(crate) proof fn lemma_height_positive_is_some(link: &Link)
    requires
        link_height(link) > 0,
    ensures
        link_is_some(link),
{
    match link {
        None => {}
        Some(_) => {}
    }
}

pub(crate) proof fn lemma_link_points_below_coverage(link: &Link, bound: int)
    requires
        link_ordered(link),
    ensures
        link_points_below(link, bound) <==> (forall|x: int|
            #[trigger] link_covers(link, x) ==> x < bound - 1),
    decreases link,
{
    match link {
        None => {
            assert forall|x: int| link_covers(link, x) implies x < bound - 1 by {
                assert(!link_covers(link, x));
            };
            assert(link_points_below(link, bound));
        }
        Some(node) => {
            assert(node_ordered(node));
            lemma_link_points_below_coverage(&node.left, bound);
            lemma_link_points_below_coverage(&node.right, bound);
            let s = node.range.start as int;
            let e = node.range.end as int;
            assert(s < e);
            assert(s <= e - 1 && e - 1 < e);
            assert forall|x: int| link_covers(link, x) <==> (
                range_covers(s, e, x) || link_covers(&node.left, x) || link_covers(&node.right, x)
            ) by {};
            assert((forall|x: int| range_covers(s, e, x) ==> x < bound - 1) <==> e < bound) by {
                if e < bound {
                    assert forall|x: int| range_covers(s, e, x) implies x < bound - 1 by {};
                } else {
                    assert(range_covers(s, e, e - 1));
                    assert(!(e - 1 < bound - 1));
                }
            };
            assert((forall|x: int| link_covers(link, x) ==> x < bound - 1) <==>
                ((forall|x: int| range_covers(s, e, x) ==> x < bound - 1) &&
                 (forall|x: int| link_covers(&node.left, x) ==> x < bound - 1) &&
                 (forall|x: int| link_covers(&node.right, x) ==> x < bound - 1))) by {
                if (forall|x: int| range_covers(s, e, x) ==> x < bound - 1) &&
                   (forall|x: int| link_covers(&node.left, x) ==> x < bound - 1) &&
                   (forall|x: int| link_covers(&node.right, x) ==> x < bound - 1) {
                    assert forall|x: int| link_covers(link, x) implies x < bound - 1 by {};
                }
                if (forall|x: int| link_covers(link, x) ==> x < bound - 1) {
                    assert forall|x: int| range_covers(s, e, x) implies x < bound - 1 by {
                        assert(link_covers(link, x));
                    };
                    assert forall|x: int| link_covers(&node.left, x) implies x < bound - 1 by {
                        assert(link_covers(link, x));
                    };
                    assert forall|x: int| link_covers(&node.right, x) implies x < bound - 1 by {
                        assert(link_covers(link, x));
                    };
                }
            };
            assert(link_points_below(link, bound) <==> ((e as int) < bound &&
                link_points_below(&node.left, bound) && link_points_below(&node.right, bound))) by {};
        }
    }
}

pub(crate) proof fn lemma_link_points_above_coverage(link: &Link, bound: int)
    requires
        link_ordered(link),
    ensures
        link_points_above(link, bound) <==> (forall|x: int|
            #[trigger] link_covers(link, x) ==> x > bound),
    decreases link,
{
    match link {
        None => {
            assert forall|x: int| link_covers(link, x) implies x > bound by {
                assert(!link_covers(link, x));
            };
            assert(link_points_above(link, bound));
        }
        Some(node) => {
            assert(node_ordered(node));
            lemma_link_points_above_coverage(&node.left, bound);
            lemma_link_points_above_coverage(&node.right, bound);
            let s = node.range.start as int;
            let e = node.range.end as int;
            assert(s < e);
            assert forall|x: int| link_covers(link, x) <==> (
                range_covers(s, e, x) || link_covers(&node.left, x) || link_covers(&node.right, x)
            ) by {};
            assert((forall|x: int| range_covers(s, e, x) ==> x > bound) <==> s > bound) by {
                if s > bound {
                    assert forall|x: int| range_covers(s, e, x) implies x > bound by {};
                } else {
                    assert(range_covers(s, e, s));
                    assert(!(s > bound));
                }
            };
            assert((forall|x: int| link_covers(link, x) ==> x > bound) <==>
                ((forall|x: int| range_covers(s, e, x) ==> x > bound) &&
                 (forall|x: int| link_covers(&node.left, x) ==> x > bound) &&
                 (forall|x: int| link_covers(&node.right, x) ==> x > bound))) by {
                if (forall|x: int| range_covers(s, e, x) ==> x > bound) &&
                   (forall|x: int| link_covers(&node.left, x) ==> x > bound) &&
                   (forall|x: int| link_covers(&node.right, x) ==> x > bound) {
                    assert forall|x: int| link_covers(link, x) implies x > bound by {};
                }
                if (forall|x: int| link_covers(link, x) ==> x > bound) {
                    assert forall|x: int| range_covers(s, e, x) implies x > bound by {
                        assert(link_covers(link, x));
                    };
                    assert forall|x: int| link_covers(&node.left, x) implies x > bound by {
                        assert(link_covers(link, x));
                    };
                    assert forall|x: int| link_covers(&node.right, x) implies x > bound by {
                        assert(link_covers(link, x));
                    };
                }
            };
            assert(link_points_above(link, bound) <==> ((s as int) > bound &&
                link_points_above(&node.left, bound) && link_points_above(&node.right, bound))) by {};
        }
    }
}

pub(crate) proof fn lemma_node_points_below_coverage(node: &GapNode, bound: int)
    requires
        node_ordered(node),
    ensures
        node_points_below(node, bound) <==> (forall|x: int|
            #[trigger] node_covers(node, x) ==> x < bound - 1),
{
    lemma_link_points_below_coverage(&node.left, bound);
    lemma_link_points_below_coverage(&node.right, bound);
    let s = node.range.start as int;
    let e = node.range.end as int;
    assert(s < e);
    assert(s <= e - 1 && e - 1 < e);
    assert forall|x: int| node_covers(node, x) <==> (
        range_covers(s, e, x) || link_covers(&node.left, x) || link_covers(&node.right, x)
    ) by {};
    assert((forall|x: int| range_covers(s, e, x) ==> x < bound - 1) <==> e < bound) by {
        if e < bound {
            assert forall|x: int| range_covers(s, e, x) implies x < bound - 1 by {};
        } else {
            assert(range_covers(s, e, e - 1));
            assert(!(e - 1 < bound - 1));
        }
    };
    assert((forall|x: int| node_covers(node, x) ==> x < bound - 1) <==>
        ((forall|x: int| range_covers(s, e, x) ==> x < bound - 1) &&
         (forall|x: int| link_covers(&node.left, x) ==> x < bound - 1) &&
         (forall|x: int| link_covers(&node.right, x) ==> x < bound - 1))) by {
        if (forall|x: int| range_covers(s, e, x) ==> x < bound - 1) &&
           (forall|x: int| link_covers(&node.left, x) ==> x < bound - 1) &&
           (forall|x: int| link_covers(&node.right, x) ==> x < bound - 1) {
            assert forall|x: int| node_covers(node, x) implies x < bound - 1 by {};
        }
        if (forall|x: int| node_covers(node, x) ==> x < bound - 1) {
            assert forall|x: int| range_covers(s, e, x) implies x < bound - 1 by {
                assert(node_covers(node, x));
            };
            assert forall|x: int| link_covers(&node.left, x) implies x < bound - 1 by {
                assert(node_covers(node, x));
            };
            assert forall|x: int| link_covers(&node.right, x) implies x < bound - 1 by {
                assert(node_covers(node, x));
            };
        }
    };
    assert(node_points_below(node, bound) <==> ((e as int) < bound &&
        link_points_below(&node.left, bound) && link_points_below(&node.right, bound))) by {};
}

pub(crate) proof fn lemma_node_points_above_coverage(node: &GapNode, bound: int)
    requires
        node_ordered(node),
    ensures
        node_points_above(node, bound) <==> (forall|x: int|
            #[trigger] node_covers(node, x) ==> x > bound),
{
    lemma_link_points_above_coverage(&node.left, bound);
    lemma_link_points_above_coverage(&node.right, bound);
    let s = node.range.start as int;
    let e = node.range.end as int;
    assert(s < e);
    assert forall|x: int| node_covers(node, x) <==> (
        range_covers(s, e, x) || link_covers(&node.left, x) || link_covers(&node.right, x)
    ) by {};
    assert((forall|x: int| range_covers(s, e, x) ==> x > bound) <==> s > bound) by {
        if s > bound {
            assert forall|x: int| range_covers(s, e, x) implies x > bound by {};
        } else {
            assert(range_covers(s, e, s));
            assert(!(s > bound));
        }
    };
    assert((forall|x: int| node_covers(node, x) ==> x > bound) <==>
        ((forall|x: int| range_covers(s, e, x) ==> x > bound) &&
         (forall|x: int| link_covers(&node.left, x) ==> x > bound) &&
         (forall|x: int| link_covers(&node.right, x) ==> x > bound))) by {
        if (forall|x: int| range_covers(s, e, x) ==> x > bound) &&
           (forall|x: int| link_covers(&node.left, x) ==> x > bound) &&
           (forall|x: int| link_covers(&node.right, x) ==> x > bound) {
            assert forall|x: int| node_covers(node, x) implies x > bound by {};
        }
        if (forall|x: int| node_covers(node, x) ==> x > bound) {
            assert forall|x: int| range_covers(s, e, x) implies x > bound by {
                assert(node_covers(node, x));
            };
            assert forall|x: int| link_covers(&node.left, x) implies x > bound by {
                assert(node_covers(node, x));
            };
            assert forall|x: int| link_covers(&node.right, x) implies x > bound by {
                assert(node_covers(node, x));
            };
        }
    };
    assert(node_points_above(node, bound) <==> ((s as int) > bound &&
        link_points_above(&node.left, bound) && link_points_above(&node.right, bound))) by {};
}

pub(crate) proof fn lemma_balance_left_single(a: nat, b: nat, r: nat)
    requires
        1 + max_nat(a, b) == r + 2,
        a >= b,
        a <= b + 1,
    ensures
        b <= r + 1,
        r <= b + 1,
        a <= (1 + max_nat(b, r)) + 1,
        1 + max_nat(b, r) <= a + 1,
{
}

pub(crate) proof fn lemma_balance_left_double(r: nat, c: nat, d: nat)
    requires
        c <= r,
        r <= c + 1,
        d <= r,
        r <= d + 1,
    ensures
        d <= r + 1,
        r <= d + 1,
        1 + max_nat(r, c) <= (1 + max_nat(d, r)) + 1,
        1 + max_nat(d, r) <= (1 + max_nat(r, c)) + 1,
{
}

pub(crate) proof fn lemma_balance_right_single(a: nat, b: nat, l: nat)
    requires
        1 + max_nat(a, b) == l + 2,
        a <= b,
        b <= a + 1,
    ensures
        l <= a + 1,
        a <= l + 1,
        1 + max_nat(l, a) <= b + 1,
        b <= (1 + max_nat(l, a)) + 1,
{
}

pub(crate) proof fn lemma_balance_right_double(l: nat, c: nat)
    requires
        c <= l,
        l <= c + 1,
    ensures
        l <= c + 1,
        c <= l + 1,
        1 + max_nat(l, c) <= (l + 1) + 1,
        l + 1 <= 1 + max_nat(l, c) + 1,
{
}

pub(crate) proof fn lemma_rotate_left_balanced_height(l: nat, a: nat, b: nat)
    requires
        l <= a + 1,
        a <= l + 1,
        1 + max_nat(l, a) <= b + 1,
        b <= (1 + max_nat(l, a)) + 1,
    ensures
        1 + max_nat(1 + max_nat(l, a), b) <= 1 + max_nat(l, 1 + max_nat(a, b)),
{
}

pub(crate) proof fn lemma_rotate_right_balanced_height(a: nat, b: nat, r: nat)
    requires
        b <= r + 1,
        r <= b + 1,
        a <= (1 + max_nat(b, r)) + 1,
        1 + max_nat(b, r) <= a + 1,
    ensures
        1 + max_nat(a, 1 + max_nat(b, r)) <= 1 + max_nat(1 + max_nat(a, b), r),
{
}

pub(crate) proof fn lemma_points_below_member(link: &Link, s: int, e: int, bound: int)
    requires
        link_points_below(link, bound),
        link_contains_interval(link, s, e),
    ensures
        e < bound,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
            } else if link_contains_interval(&node.left, s, e) {
                lemma_points_below_member(&node.left, s, e, bound);
            } else {
                lemma_points_below_member(&node.right, s, e, bound);
            }
        }
    }
}

pub(crate) proof fn lemma_points_above_member(link: &Link, s: int, e: int, bound: int)
    requires
        link_points_above(link, bound),
        link_contains_interval(link, s, e),
    ensures
        s > bound,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
            } else if link_contains_interval(&node.left, s, e) {
                lemma_points_above_member(&node.left, s, e, bound);
            } else {
                lemma_points_above_member(&node.right, s, e, bound);
            }
        }
    }
}

pub(crate) proof fn lemma_ordered_left_interval(node: &GapNode, s: int, e: int)
    requires
        node_ordered(node),
        link_contains_interval(&node.left, s, e),
    ensures
        s < (node.range.start as int),
        e < (node.range.start as int),
{
    assert(link_points_below(&node.left, node.range.start as int));
    lemma_points_below_member(&node.left, s, e, node.range.start as int);
    lemma_ordered_member_nonempty(&node.left, s, e);
}

pub(crate) proof fn lemma_ordered_right_interval(node: &GapNode, s: int, e: int)
    requires
        node_ordered(node),
        link_contains_interval(&node.right, s, e),
    ensures
        s > (node.range.end as int),
{
    assert(link_points_above(&node.right, node.range.end as int));
    lemma_points_above_member(&node.right, s, e, node.range.end as int);
}

pub(crate) proof fn lemma_ordered_member_nonempty(link: &Link, s: int, e: int)
    requires
        link_ordered(link),
        link_contains_interval(link, s, e),
    ensures
        s < e,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
            } else if link_contains_interval(&node.left, s, e) {
                lemma_ordered_member_nonempty(&node.left, s, e);
            } else {
                lemma_ordered_member_nonempty(&node.right, s, e);
            }
        }
    }
}

pub(crate) proof fn lemma_points_below_weaken(link: &Link, strong: int, weak: int)
    requires
        link_points_below(link, strong),
        strong <= weak,
    ensures
        link_points_below(link, weak),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            lemma_points_below_weaken(&node.left, strong, weak);
            lemma_points_below_weaken(&node.right, strong, weak);
        }
    }
}

pub(crate) proof fn lemma_points_above_weaken(link: &Link, strong: int, weak: int)
    requires
        link_points_above(link, strong),
        weak <= strong,
    ensures
        link_points_above(link, weak),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            lemma_points_above_weaken(&node.left, strong, weak);
            lemma_points_above_weaken(&node.right, strong, weak);
        }
    }
}

pub(crate) proof fn lemma_points_below_subset(
    old_link: &Link,
    new_link: &Link,
    bound: int,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) ==> link_covers(old_link, x),
        link_points_below(old_link, bound),
    ensures
        link_points_below(new_link, bound),
{
    lemma_link_points_below_coverage(old_link, bound);
    lemma_link_points_below_coverage(new_link, bound);
    assert forall|x: int| link_covers(new_link, x) implies x < bound - 1 by {
        assert(link_covers(old_link, x));
    };
}

pub(crate) proof fn lemma_points_above_subset(
    old_link: &Link,
    new_link: &Link,
    bound: int,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) ==> link_covers(old_link, x),
        link_points_above(old_link, bound),
    ensures
        link_points_above(new_link, bound),
{
    lemma_link_points_above_coverage(old_link, bound);
    lemma_link_points_above_coverage(new_link, bound);
    assert forall|x: int| link_covers(new_link, x) implies x > bound by {
        assert(link_covers(old_link, x));
    };
}

pub(crate) proof fn lemma_points_below_union(
    old_link: &Link,
    new_link: &Link,
    range_start: int,
    range_end: int,
    bound: int,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) <==> (
            link_covers(old_link, x) || range_covers(range_start, range_end, x)
        ),
        link_points_below(old_link, bound),
        range_end < bound,
    ensures
        link_points_below(new_link, bound),
{
    lemma_link_points_below_coverage(old_link, bound);
    lemma_link_points_below_coverage(new_link, bound);
    assert forall|x: int| link_covers(new_link, x) implies x < bound - 1 by {
        assert(link_covers(old_link, x) || range_covers(range_start, range_end, x));
        if range_covers(range_start, range_end, x) {
            assert(x < range_end);
            assert(x <= range_end - 1);
            assert(range_end <= bound - 1);
            assert(x <= bound - 2);
        }
    };
}

pub(crate) proof fn lemma_points_above_union(
    old_link: &Link,
    new_link: &Link,
    range_start: int,
    range_end: int,
    bound: int,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) <==> (
            link_covers(old_link, x) || range_covers(range_start, range_end, x)
        ),
        link_points_above(old_link, bound),
        range_start > bound,
    ensures
        link_points_above(new_link, bound),
{
    lemma_link_points_above_coverage(old_link, bound);
    lemma_link_points_above_coverage(new_link, bound);
    assert forall|x: int| link_covers(new_link, x) implies x > bound by {
        assert(link_covers(old_link, x) || range_covers(range_start, range_end, x));
        if range_covers(range_start, range_end, x) {
            assert(x >= range_start);
        }
    };
}

pub(crate) proof fn lemma_contains_start_ge(
    link: &Link,
    s: int,
    e: int,
    lo: int,
)
    requires
        link_starts_at_least(link, lo),
        link_contains_interval(link, s, e),
    ensures
        s >= lo,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
            } else if link_contains_interval(&node.left, s, e) {
                lemma_contains_start_ge(&node.left, s, e, lo);
            } else {
                lemma_contains_start_ge(&node.right, s, e, lo);
            }
        }
    }
}

pub(crate) proof fn lemma_contains_end_le(
    link: &Link,
    s: int,
    e: int,
    hi: int,
)
    requires
        link_ends_at_most(link, hi),
        link_contains_interval(link, s, e),
    ensures
        e <= hi,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
            } else if link_contains_interval(&node.left, s, e) {
                lemma_contains_end_le(&node.left, s, e, hi);
            } else {
                lemma_contains_end_le(&node.right, s, e, hi);
            }
        }
    }
}

pub(crate) proof fn lemma_link_covers_ge(
    link: &Link,
    x: int,
    lo: int,
)
    requires
        link_covers(link, x),
        link_starts_at_least(link, lo),
    ensures
        x >= lo,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if range_covers(node.range.start as int, node.range.end as int, x) {
                assert(x >= node.range.start as int);
            } else if link_covers(&node.left, x) {
                lemma_link_covers_ge(&node.left, x, lo);
            } else {
                lemma_link_covers_ge(&node.right, x, lo);
            }
        }
    }
}

pub(crate) proof fn lemma_link_covers_le(
    link: &Link,
    x: int,
    hi: int,
)
    requires
        link_covers(link, x),
        link_ends_at_most(link, hi),
    ensures
        x < hi,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if range_covers(node.range.start as int, node.range.end as int, x) {
                assert(x < node.range.end as int);
                assert(node.range.end as int <= hi);
            } else if link_covers(&node.left, x) {
                lemma_link_covers_le(&node.left, x, hi);
            } else {
                lemma_link_covers_le(&node.right, x, hi);
            }
        }
    }
}

pub(crate) proof fn lemma_interval_at_start_contained(
    link: &Link,
    start: usize,
)
    ensures
        match interval_at_start(link, start) {
            Some(range) => link_contains_interval(
                link,
                range.start as int,
                range.end as int,
            ),
            None => true,
        },
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start == start {
            } else if start < node.range.start {
                lemma_interval_at_start_contained(&node.left, start);
            } else {
                lemma_interval_at_start_contained(&node.right, start);
            }
        }
    }
}

pub(crate) proof fn lemma_interval_at_start_covers_below(
    link: &Link,
    start: usize,
    x: int,
    bound: int,
)
    requires
        link_ordered(link),
        link_points_below(link, bound),
        interval_at_start_covers(link, start, x),
    ensures
        x < bound,
{
    lemma_interval_at_start_contained(link, start);
    match interval_at_start(link, start) {
        Some(range) => {
            lemma_points_below_member(link, range.start as int, range.end as int, bound);
            assert(x >= range.start as int);
            assert(x < range.end as int);
        }
        None => {}
    }
}

pub(crate) proof fn lemma_interval_at_start_covers_above(
    link: &Link,
    start: usize,
    x: int,
    bound: int,
)
    requires
        link_ordered(link),
        link_points_above(link, bound),
        interval_at_start_covers(link, start, x),
    ensures
        x > bound,
{
    lemma_interval_at_start_contained(link, start);
    match interval_at_start(link, start) {
        Some(range) => {
            lemma_points_above_member(link, range.start as int, range.end as int, bound);
            assert(x >= range.start as int);
        }
        None => {}
    }
}

pub(crate) proof fn lemma_max_int_ge_left(a: int, b: int)
    ensures
        max_int(a, b) >= a,
{
    if a >= b {
    } else {
    }
}

pub(crate) proof fn lemma_max_int_ge_right(a: int, b: int)
    ensures
        max_int(a, b) >= b,
{
    if a >= b {
    } else {
    }
}

pub(crate) proof fn lemma_in_gap_candidate_bounds(
    lower: usize,
    upper: usize,
    range_start: usize,
    range_end: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        super::verification::in_gap_candidate(
            lower, upper, range_start, range_end, size, align, x
        ),
        size > 0,
    ensures
        x >= lower as int,
        x >= range_start as int,
        x + size as int <= upper as int,
        x + size as int <= range_end as int,
        x < range_end as int,
        x < upper as int,
{
    let l = vstd::math::max(lower as int, range_start as int);
    let u = vstd::math::min(upper as int, range_end as int);
    assert(l <= x && x + size as int <= u);
    assert(l >= lower as int);
    assert(l >= range_start as int);
    assert(u <= upper as int);
    assert(u <= range_end as int);
    assert(x + size as int > x);
    assert(x < range_end as int);
    assert(x < upper as int);
}

pub(crate) proof fn lemma_node_candidate_bounds(
    node: &GapNode,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        node_candidate(node, lower, upper, size, align, x),
        size > 0,
    ensures
        x >= lower as int,
        x >= node.range.start as int,
        x + size as int <= upper as int,
        x + size as int <= node.range.end as int,
        x < node.range.end as int,
{
    lemma_in_gap_candidate_bounds(
        lower,
        upper,
        node.range.start,
        node.range.end,
        size,
        align,
        x,
    );
}

pub(crate) proof fn lemma_node_candidate_width(
    node: &GapNode,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        node_candidate(node, lower, upper, size, align, x),
    ensures
        node_max_length(node) >= size as int,
{
    assert(node.range.start as int <= x);
    assert(x + size as int <= node.range.end as int);
    assert(node_len(node) >= size as int);
    lemma_max_int_ge_left(
        node_len(node),
        max_int(link_max_length(&node.left), link_max_length(&node.right)),
    );
    assert(node_max_length(node) >= node_len(node));
}

pub(crate) proof fn lemma_link_candidate_width(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        link_candidate(link, lower, upper, size, align, x),
    ensures
        link_max_length(link) >= size as int,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, x) {
                lemma_node_candidate_width(node, lower, upper, size, align, x);
            } else if link_candidate(&node.left, lower, upper, size, align, x) {
                lemma_link_candidate_width(&node.left, lower, upper, size, align, x);
                lemma_max_int_ge_right(
                    node_len(node),
                    max_int(link_max_length(&node.left), link_max_length(&node.right)),
                );
                lemma_max_int_ge_left(
                    link_max_length(&node.left),
                    link_max_length(&node.right),
                );
                assert(node_max_length(node) >= link_max_length(&node.left));
            } else {
                lemma_link_candidate_width(&node.right, lower, upper, size, align, x);
                lemma_max_int_ge_right(
                    node_len(node),
                    max_int(link_max_length(&node.left), link_max_length(&node.right)),
                );
                lemma_max_int_ge_right(
                    link_max_length(&node.left),
                    link_max_length(&node.right),
                );
                assert(node_max_length(node) >= link_max_length(&node.right));
            }
        }
    }
}

pub(crate) proof fn lemma_link_candidate_ge_lower(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        link_candidate(link, lower, upper, size, align, x),
    ensures
        x >= lower as int,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, x) {
                let l = vstd::math::max(lower as int, node.range.start as int);
                assert(l <= x);
            } else if link_candidate(&node.left, lower, upper, size, align, x) {
                lemma_link_candidate_ge_lower(&node.left, lower, upper, size, align, x);
            } else {
                lemma_link_candidate_ge_lower(&node.right, lower, upper, size, align, x);
            }
        }
    }
}

pub(crate) proof fn lemma_link_candidate_lt_upper(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        link_candidate(link, lower, upper, size, align, x),
        size > 0,
    ensures
        x < upper as int,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, x) {
                lemma_node_candidate_bounds(node, lower, upper, size, align, x);
            } else if link_candidate(&node.left, lower, upper, size, align, x) {
                lemma_link_candidate_lt_upper(&node.left, lower, upper, size, align, x);
            } else {
                lemma_link_candidate_lt_upper(&node.right, lower, upper, size, align, x);
            }
        }
    }
}

pub(crate) proof fn lemma_link_candidate_lt(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
    bound: int,
)
    requires
        link_candidate(link, lower, upper, size, align, x),
        link_ends_at_most(link, bound),
        size > 0,
    ensures
        x < bound,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, x) {
                lemma_node_candidate_bounds(node, lower, upper, size, align, x);
                assert(node.range.end as int <= bound);
            } else if link_candidate(&node.left, lower, upper, size, align, x) {
                lemma_link_candidate_lt(&node.left, lower, upper, size, align, x, bound);
            } else {
                lemma_link_candidate_lt(&node.right, lower, upper, size, align, x, bound);
            }
        }
    }
}

pub(crate) proof fn lemma_link_candidate_ge(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
    bound: int,
)
    requires
        link_candidate(link, lower, upper, size, align, x),
        link_starts_at_least(link, bound),
    ensures
        x >= bound,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, x) {
                let l = vstd::math::max(lower as int, node.range.start as int);
                assert(l <= x);
                assert(node.range.start as int >= bound);
            } else if link_candidate(&node.left, lower, upper, size, align, x) {
                lemma_link_candidate_ge(&node.left, lower, upper, size, align, x, bound);
            } else {
                lemma_link_candidate_ge(&node.right, lower, upper, size, align, x, bound);
            }
        }
    }
}

pub(crate) proof fn lemma_node_candidate_false_if_end_le_lower(
    node: &GapNode,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        node_candidate(node, lower, upper, size, align, x),
        node.range.end <= lower,
        size > 0,
    ensures
        false,
{
    lemma_node_candidate_bounds(node, lower, upper, size, align, x);
    assert(x >= lower as int);
    assert(x + size as int <= node.range.end as int);
    assert(x + size as int > x);
}

pub(crate) proof fn lemma_node_candidate_false_if_start_ge_upper(
    node: &GapNode,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    x: int,
)
    requires
        node_candidate(node, lower, upper, size, align, x),
        node.range.start >= upper,
        size > 0,
    ensures
        false,
{
    lemma_node_candidate_bounds(node, lower, upper, size, align, x);
    assert(x >= node.range.start as int);
    assert(x < upper as int);
}

pub(crate) proof fn lemma_ordered_intervals_relation(
    link: &Link,
    s1: int,
    e1: int,
    s2: int,
    e2: int,
)
    requires
        link_ordered(link),
        link_contains_interval(link, s1, e1),
        link_contains_interval(link, s2, e2),
    ensures
        (s1 == s2 && e1 == e2) || e1 < s2 || e2 < s1,
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            let ns = node.range.start as int;
            let ne = node.range.end as int;
            assert(ns < ne);
            assert(link_points_below(&node.left, ns));
            assert(link_points_above(&node.right, ne));
            if s1 == ns && e1 == ne {
                if s2 == ns && e2 == ne {
                } else if link_contains_interval(&node.left, s2, e2) {
                    lemma_points_below_member(&node.left, s2, e2, ns);
                } else {
                    assert(link_contains_interval(&node.right, s2, e2));
                    lemma_points_above_member(&node.right, s2, e2, ne);
                }
            } else if link_contains_interval(&node.left, s1, e1) {
                if s2 == ns && e2 == ne {
                    lemma_points_below_member(&node.left, s1, e1, ns);
                } else if link_contains_interval(&node.left, s2, e2) {
                    lemma_ordered_intervals_relation(&node.left, s1, e1, s2, e2);
                } else {
                    assert(link_contains_interval(&node.right, s2, e2));
                    lemma_points_below_member(&node.left, s1, e1, ns);
                    lemma_points_above_member(&node.right, s2, e2, ne);
                }
            } else {
                assert(link_contains_interval(&node.right, s1, e1));
                if s2 == ns && e2 == ne {
                    lemma_points_above_member(&node.right, s1, e1, ne);
                } else if link_contains_interval(&node.left, s2, e2) {
                    lemma_points_below_member(&node.left, s2, e2, ns);
                    lemma_points_above_member(&node.right, s1, e1, ne);
                } else {
                    assert(link_contains_interval(&node.right, s2, e2));
                    lemma_ordered_intervals_relation(&node.right, s1, e1, s2, e2);
                }
            }
        }
    }
}

pub(crate) proof fn lemma_covering_interval(
    link: &Link,
    x: int,
) -> (result: (int, int))
    requires
        link_covers(link, x),
    ensures
        link_contains_interval(link, result.0, result.1),
        result.0 <= x,
        x < result.1,
    decreases link,
{
    match link {
        None => {
            assert(false);
            (0, 0)
        }
        Some(node) => {
            if range_covers(node.range.start as int, node.range.end as int, x) {
                let s = node.range.start as int;
                let e = node.range.end as int;
                assert(link_contains_interval(link, s, e));
                (s, e)
            } else if link_covers(&node.left, x) {
                let (s, e) = lemma_covering_interval(&node.left, x);
                assert(link_contains_interval(link, s, e));
                (s, e)
            } else {
                assert(link_covers(&node.right, x));
                let (s, e) = lemma_covering_interval(&node.right, x);
                assert(link_contains_interval(link, s, e));
                (s, e)
            }
        }
    }
}

pub(crate) proof fn lemma_index_ok_tree_covers_lt_tail(
    root: &Link,
    tail_start: usize,
    x: int,
)
    requires
        index_ok(root, tail_start),
        link_covers(root, x),
    ensures
        x < tail_start as int,
{
    assert(link_ordered(root));
    assert(link_points_below(root, tail_start as int));
    lemma_points_below_to_ends(root, tail_start as int);
    lemma_link_covers_le(root, x, tail_start as int - 1);
    assert(x < tail_start as int - 1);
}

pub(crate) proof fn lemma_contains_point_covered(
    link: &Link,
    s: int,
    e: int,
    x: int,
)
    requires
        link_contains_interval(link, s, e),
        s <= x,
        x < e,
    ensures
        link_covers(link, x),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start as int == s && node.range.end as int == e {
                assert(range_covers(node.range.start as int, node.range.end as int, x));
            } else if link_contains_interval(&node.left, s, e) {
                lemma_contains_point_covered(&node.left, s, e, x);
            } else {
                lemma_contains_point_covered(&node.right, s, e, x);
            }
        }
    }
}

proof fn lemma_link_candidate_interval(
    link: &Link,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    start: int,
) -> (interval: (int, int))
    requires
        size > 0,
        link_candidate(link, lower, upper, size, align, start),
    ensures
        link_contains_interval(link, interval.0, interval.1),
        lower as int <= start,
        start + size as int <= upper as int,
        start % (align as int) == 0,
        interval.0 <= start,
        start + size as int <= interval.1,
    decreases link,
{
    match link {
        None => {
            assert(false);
            (0, 0)
        }
        Some(node) => {
            if node_candidate(node, lower, upper, size, align, start) {
                lemma_node_candidate_bounds(node, lower, upper, size, align, start);
                (node.range.start as int, node.range.end as int)
            } else if link_candidate(&node.left, lower, upper, size, align, start) {
                lemma_link_candidate_interval(&node.left, lower, upper, size, align, start)
            } else {
                lemma_link_candidate_interval(&node.right, lower, upper, size, align, start)
            }
        }
    }
}

proof fn lemma_link_interval_is_candidate(
    link: &Link,
    interval_start: int,
    interval_end: int,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    start: int,
)
    requires
        link_contains_interval(link, interval_start, interval_end),
        lower as int <= start,
        start + size as int <= upper as int,
        start % (align as int) == 0,
        interval_start <= start,
        start + size as int <= interval_end,
    ensures
        link_candidate(link, lower, upper, size, align, start),
    decreases link,
{
    match link {
        None => {},
        Some(node) => {
            if node.range.start as int == interval_start && node.range.end as int == interval_end {
                assert(node_candidate(node, lower, upper, size, align, start));
            } else if link_contains_interval(&node.left, interval_start, interval_end) {
                lemma_link_interval_is_candidate(
                    &node.left, interval_start, interval_end, lower, upper, size, align, start,
                );
            } else {
                lemma_link_interval_is_candidate(
                    &node.right, interval_start, interval_end, lower, upper, size, align, start,
                );
            }
        }
    }
}

/// The stored intervals describe every contiguous free span, not just its individual bytes.
pub(crate) proof fn lemma_index_candidate_matches_pointwise_free(
    root: &Link,
    tail_start: usize,
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    start: int,
)
    requires
        index_ok(root, tail_start),
        size > 0,
    ensures
        index_candidate(root, tail_start, lower, upper, size, align, start)
            <==> index_pointwise_candidate(root, tail_start, lower, upper, size, align, start),
{
    let end = start + size as int;
    if index_candidate(root, tail_start, lower, upper, size, align, start) {
        if link_candidate(root, lower, upper, size, align, start) {
            let (s, e) = lemma_link_candidate_interval(root, lower, upper, size, align, start);
            assert forall|x: int| range_covers(start, end, x)
                implies #[trigger] index_free(root, tail_start, x)
            by {
                lemma_contains_point_covered(root, s, e, x);
            };
        } else {
            assert forall|x: int| range_covers(start, end, x)
                implies #[trigger] index_free(root, tail_start, x)
            by {};
        }
        assert(index_pointwise_candidate(root, tail_start, lower, upper, size, align, start));
    }

    if index_pointwise_candidate(root, tail_start, lower, upper, size, align, start) {
        assert(range_covers(start, end, start));
        assert(index_free(root, tail_start, start));
        if tail_start as int <= start {
            assert(super::verification::in_gap_candidate(
                lower, upper, tail_start, usize::MAX, size, align, start,
            ));
        } else {
            assert(link_covers(root, start));
            let (s, e) = lemma_covering_interval(root, start);
            if e < end {
                // The right endpoint is not in this gap, in any other gap,
                // or in the strictly separated tail.
                lemma_points_below_member(root, s, e, tail_start as int);
                assert(range_covers(start, end, e));
                assert(index_free(root, tail_start, e));
                assert(link_covers(root, e));
                let (other_s, other_e) = lemma_covering_interval(root, e);
                lemma_ordered_intervals_relation(root, s, e, other_s, other_e);
                assert(false);
            }
            lemma_link_interval_is_candidate(root, s, e, lower, upper, size, align, start);
        }
        assert(index_candidate(root, tail_start, lower, upper, size, align, start));
    }
}

pub(crate) proof fn lemma_new_interval_within_old(
    old_link: &Link,
    new_link: &Link,
    s: int,
    e: int,
) -> (result: (int, int))
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) ==> link_covers(old_link, x),
        link_contains_interval(new_link, s, e),
    ensures
        link_contains_interval(old_link, result.0, result.1),
        result.0 <= s,
        e <= result.1,
{
    lemma_ordered_member_nonempty(new_link, s, e);
    assert(s < e);
    lemma_contains_point_covered(new_link, s, e, s);
    assert(link_covers(new_link, s));
    assert(link_covers(old_link, s));
    let (a, b) = lemma_covering_interval(old_link, s);
    assert(a <= s && s < b);
    if e > b {
        assert(s <= b && b < e);
        lemma_contains_point_covered(new_link, s, e, b);
        assert(link_covers(new_link, b));
        assert(link_covers(old_link, b));
        let (c, d) = lemma_covering_interval(old_link, b);
        assert(c <= b && b < d);
        lemma_ordered_intervals_relation(old_link, a, b, c, d);
        assert(false);
    }
    assert(e <= b);
    (a, b)
}

pub(crate) proof fn lemma_disjoint_from_intervals(
    link: &Link,
    rs: int,
    re: int,
)
    requires
        link_ordered(link),
        forall|s: int, e: int|
            link_contains_interval(link, s, e) ==> (e < rs || re < s),
    ensures
        link_disjoint_from(link, rs, re),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            assert(link_contains_interval(link, node.range.start as int, node.range.end as int));
            assert((node.range.end as int) < rs || re < node.range.start as int);
            assert(link_ordered(&node.left));
            assert(link_ordered(&node.right));
            assert forall|s: int, e: int|
                link_contains_interval(&node.left, s, e) implies (e < rs || re < s) by {
                assert(link_contains_interval(link, s, e));
            };
            assert forall|s: int, e: int|
                link_contains_interval(&node.right, s, e) implies (e < rs || re < s) by {
                assert(link_contains_interval(link, s, e));
            };
            lemma_disjoint_from_intervals(&node.left, rs, re);
            lemma_disjoint_from_intervals(&node.right, rs, re);
        }
    }
}

pub(crate) proof fn lemma_removed_gap_disjoint(
    old_link: &Link,
    new_link: &Link,
    gap_start: int,
    gap_end: int,
    rs: int,
    re: int,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        link_contains_interval(old_link, gap_start, gap_end),
        forall|x: int| link_covers(new_link, x) ==> (
            link_covers(old_link, x) && !range_covers(gap_start, gap_end, x)
        ),
        gap_start <= rs,
        re <= gap_end,
        rs < re,
    ensures
        link_disjoint_from(new_link, rs, re),
{
    assert forall|s: int, e: int| link_contains_interval(new_link, s, e) implies (
        e < rs || re < s
    ) by {
        let (a, b) = lemma_new_interval_within_old(old_link, new_link, s, e);
        lemma_ordered_intervals_relation(old_link, a, b, gap_start, gap_end);
        if a == gap_start && b == gap_end {
            lemma_ordered_member_nonempty(new_link, s, e);
            assert(s < e);
            lemma_contains_point_covered(new_link, s, e, s);
            assert(link_covers(new_link, s));
            assert(range_covers(gap_start, gap_end, s));
            assert(false);
        }
        assert(e <= b);
        assert(b < gap_start || gap_end < a);
    };
    lemma_disjoint_from_intervals(new_link, rs, re);
}

pub(crate) proof fn lemma_interval_at_start_from_contained(
    link: &Link,
    start: usize,
    end: usize,
)
    requires
        link_ordered(link),
        link_contains_interval(link, start as int, end as int),
    ensures
        interval_at_start(link, start) == Some(start..end),
    decreases link,
{
    lemma_ordered_member_nonempty(link, start as int, end as int);
    assert((start as int) < (end as int));
    match link {
        None => {}
        Some(node) => {
            let ns = node.range.start as int;
            let ne = node.range.end as int;
            assert(ns < ne);
            assert(link_contains_interval(link, ns, ne));
            assert(link_points_below(&node.left, ns));
            assert(link_points_above(&node.right, ne));
            if node.range.start == start {
                lemma_ordered_intervals_relation(link, ns, ne, start as int, end as int);
                assert(end as int == ne);
            } else if start < node.range.start {
                if link_contains_interval(&node.right, start as int, end as int) {
                    lemma_points_above_member(&node.right, start as int, end as int, ne);
                    assert((start as int) > ne);
                    assert(false);
                }
                assert(link_contains_interval(&node.left, start as int, end as int));
                lemma_interval_at_start_from_contained(&node.left, start, end);
            } else {
                if link_contains_interval(&node.left, start as int, end as int) {
                    lemma_points_below_member(&node.left, start as int, end as int, ns);
                    assert((end as int) < ns);
                    assert(false);
                }
                assert(link_contains_interval(&node.right, start as int, end as int));
                lemma_interval_at_start_from_contained(&node.right, start, end);
            }
        }
    }
}

pub(crate) proof fn lemma_points_below_disjoint(
    link: &Link,
    start: int,
    end: int,
)
    requires
        link_points_below(link, start),
    ensures
        link_disjoint_from(link, start, end),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            assert((node.range.end as int) < start);
            lemma_points_below_disjoint(&node.left, start, end);
            lemma_points_below_disjoint(&node.right, start, end);
        }
    }
}

pub(crate) proof fn lemma_after_removed_interval_disjoint(
    old_link: &Link,
    current_link: &Link,
    gap_start: usize,
    gap_end: usize,
    range_start: usize,
    range_end: usize,
)
    requires
        link_ordered(old_link),
        link_ordered(current_link),
        link_contains_interval(old_link, gap_start as int, gap_end as int),
        gap_start <= range_start,
        range_start < range_end,
        range_end <= gap_end,
        forall|x: int| link_covers(current_link, x) <==> (
            (link_covers(old_link, x)
                && !range_covers(gap_start as int, gap_end as int, x))
                || range_covers(gap_start as int, range_start as int, x)
        ),
    ensures
        link_disjoint_from(current_link, range_end as int, gap_end as int),
{
    assert forall|x: int| link_covers(current_link, x) implies link_covers(old_link, x) by {
        if range_covers(gap_start as int, range_start as int, x) {
            lemma_contains_point_covered(
                old_link,
                gap_start as int,
                gap_end as int,
                x,
            );
        }
    };
    assert forall|s: int, e: int| link_contains_interval(current_link, s, e) implies (
        e < (range_end as int) || (gap_end as int) < s
    ) by {
        let (a, b) = lemma_new_interval_within_old(old_link, current_link, s, e);
        lemma_ordered_intervals_relation(
            old_link,
            a,
            b,
            gap_start as int,
            gap_end as int,
        );
        if a == gap_start as int && b == gap_end as int {
            lemma_ordered_member_nonempty(current_link, s, e);
            assert(s < e);
            assert((gap_start as int) <= s);
            assert(s < (gap_end as int));
            lemma_contains_point_covered(current_link, s, e, s);
            assert(link_covers(current_link, s));
            assert(range_covers(gap_start as int, range_start as int, s));
            assert(s < range_start as int);
            if e > range_start as int {
                lemma_contains_point_covered(current_link, s, e, range_start as int);
                assert(link_covers(current_link, range_start as int));
                assert((range_start as int) < (gap_end as int));
                assert(false);
            }
            assert(e <= range_start as int);
            assert(e < range_end as int);
        } else {
            assert(b < (gap_start as int) || (gap_end as int) < a);
            assert(e <= b);
            assert(a <= s);
        }
    };
    lemma_disjoint_from_intervals(current_link, range_end as int, gap_end as int);
}

pub(crate) proof fn lemma_hull_range_covers(
    rs: int,
    re: int,
    is: int,
    ie: int,
    ns: int,
    ne: int,
)
    requires
        rs <= re,
        is <= ie,
        is <= re,
        rs <= ie,
        ns == if is < rs { is } else { rs },
        ne == if re > ie { re } else { ie },
    ensures
        forall|x: int| range_covers(ns, ne, x) <==> (
            range_covers(rs, re, x) || range_covers(is, ie, x)
        ),
{
    assert forall|x: int| range_covers(ns, ne, x) <==> (
        range_covers(rs, re, x) || range_covers(is, ie, x)
    ) by {
        if range_covers(ns, ne, x) {
            if x < rs {
                assert(ns == is);
                assert(x < ie);
                assert(range_covers(is, ie, x));
            } else if x < re {
                assert(range_covers(rs, re, x));
            } else {
                assert(x < ie);
                assert(range_covers(is, ie, x));
            }
            assert(range_covers(rs, re, x) || range_covers(is, ie, x));
        }
        if range_covers(rs, re, x) || range_covers(is, ie, x) {
            if range_covers(rs, re, x) {
                assert(ns <= x);
                assert(x < ne);
            } else {
                assert(range_covers(is, ie, x));
                assert(ns <= x);
                assert(x < ne);
            }
            assert(range_covers(ns, ne, x));
        }
    };
}

pub(crate) proof fn lemma_release_union_step(
    old_root: &Link,
    new_root: &Link,
    tail: usize,
    rs: usize,
    re: usize,
    is: usize,
    ie: usize,
    ns: usize,
    ne: usize,
    orig_root: &Link,
    orig_tail: usize,
    orig_s: usize,
    orig_e: usize,
)
    requires
        rs <= re,
        is < ie,
        is <= re,
        rs <= ie,
        ns == if is < rs { is } else { rs },
        ne == if re > ie { re } else { ie },
        forall|x: int| link_covers(new_root, x) <==> (
            link_covers(old_root, x) && !range_covers(is as int, ie as int, x)
        ),
        forall|x: int| range_covers(is as int, ie as int, x) ==> link_covers(old_root, x),
        forall|x: int| (
            index_free(old_root, tail, x) || range_covers(rs as int, re as int, x)
        ) <==> (
            index_free(orig_root, orig_tail, x)
                || range_covers(orig_s as int, orig_e as int, x)
        ),
    ensures
        forall|x: int| (
            index_free(new_root, tail, x) || range_covers(ns as int, ne as int, x)
        ) <==> (
            index_free(orig_root, orig_tail, x)
                || range_covers(orig_s as int, orig_e as int, x)
        ),
{
    lemma_hull_range_covers(
        rs as int,
        re as int,
        is as int,
        ie as int,
        ns as int,
        ne as int,
    );
    assert forall|x: int| (
        index_free(new_root, tail, x) || range_covers(ns as int, ne as int, x)
    ) <==> (
        index_free(orig_root, orig_tail, x)
            || range_covers(orig_s as int, orig_e as int, x)
    ) by {
        assert(range_covers(ns as int, ne as int, x) <==> (
            range_covers(rs as int, re as int, x)
                || range_covers(is as int, ie as int, x)
        ));
        assert(link_covers(new_root, x) <==> (
            link_covers(old_root, x) && !range_covers(is as int, ie as int, x)
        ));
        if range_covers(is as int, ie as int, x) {
            assert(link_covers(old_root, x));
        }
    };
}

pub(crate) proof fn lemma_interval_left_of_start_subset(
    old_link: &Link,
    new_link: &Link,
    start: usize,
)
    requires
        link_ordered(old_link),
        link_ordered(new_link),
        forall|x: int| link_covers(new_link, x) ==> link_covers(old_link, x),
        forall|s: int, e: int|
            link_contains_interval(old_link, s, e) ==> (e < start as int || s > start as int),
    ensures
        forall|s: int, e: int|
            link_contains_interval(new_link, s, e) ==> (e < start as int || s > start as int),
{
    assert forall|s: int, e: int|
        link_contains_interval(new_link, s, e) implies (e < start as int || s > start as int) by {
        let (a, b) = lemma_new_interval_within_old(old_link, new_link, s, e);
        assert(link_contains_interval(old_link, a, b));
        assert(b < start as int || a > start as int);
        assert(a <= s && e <= b);
    };
}

pub(crate) proof fn lemma_interval_start_exists_option(
    link: &Link,
    start: usize,
)
    ensures
        interval_start_exists(link, start) <==> (
            match interval_at_start(link, start) {
                Some(_) => true,
                None => false,
            }
        ),
    decreases link,
{
    match link {
        None => {}
        Some(node) => {
            if node.range.start == start {
                assert(interval_at_start(link, start) == Some(node.range.start..node.range.end));
            } else if start < node.range.start {
                lemma_interval_start_exists_option(&node.left, start);
            } else {
                lemma_interval_start_exists_option(&node.right, start);
            }
        }
    }
}

} // verus!
