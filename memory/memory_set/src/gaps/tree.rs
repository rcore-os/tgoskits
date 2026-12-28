//! Address-ordered AVL nodes with maximum free-length summaries.

use alloc::boxed::Box;
use core::{cmp::Ordering, ops::Range};

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use super::index_verification as iv;

pub(crate) type Link = Option<Box<GapNode>>;

#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct GapNode {
    pub(crate) range: Range<usize>,
    pub(crate) left: Link,
    pub(crate) right: Link,
    pub(crate) max_length: usize,
    pub(crate) height: u8,
}

impl Clone for GapNode {
    fn clone(&self) -> Self {
        Self {
            range: self.range.clone(),
            left: self.left.clone(),
            right: self.right.clone(),
            max_length: self.max_length,
            height: self.height,
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl GapNode {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::link_ok(&root),
                range.start < range.end,
                iv::link_disjoint_from(&root, range.start as int, range.end as int),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::insert_ok(&root, &Some(ret), range.start, range.end),
            decreases
                root,
        )
    )]
    pub(super) fn insert(root: Link, range: Range<usize>) -> Box<Self> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_root: Link = root;
            let ghost range_start: usize = range.start;
            let ghost range_end: usize = range.end;
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == root);
            assert(range_start == range.start);
            assert(range_end == range.end);
            assert(range_start < range_end);
        }
        let Some(mut root) = root else {
            let node = Box::new(Self {
                max_length: range.end - range.start,
                range,
                left: None,
                right: None,
                height: 1,
            });
            #[cfg(verus_only)]
            proof! {
                assert(old_root == None);
                assert(node.range.start == range_start);
                assert(node.range.end == range_end);
                assert((node.max_length as int) == (range_end as int) - (range_start as int));
                assert(iv::link_is_none(&node.left));
                assert(iv::link_is_none(&node.right));
                assert(iv::node_ordered(&*node));
                assert(iv::node_summary_ok(&*node));
                assert(iv::node_balanced(&*node));
                assert(iv::link_ok(&Some(node)));
                assert(iv::link_height(&Some(node)) == 1);
                assert(iv::link_height(&old_root) == 0);
                assert forall|x: int| iv::link_covers(&Some(node), x) <==> (
                    iv::link_covers(&old_root, x)
                        || iv::range_covers(range_start as int, range_end as int, x)
                ) by {};
                assert(iv::insert_ok(&old_root, &Some(node), range_start, range_end));
            }
            return node;
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_left: Link = root.left;
            let ghost old_right: Link = root.right;
            let ghost old_start: usize = root.range.start;
            let ghost old_end: usize = root.range.end;
            let ghost old_height: nat = iv::node_height(&*root);
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == Some(root));
            assert(old_left == root.left);
            assert(old_right == root.right);
            assert(old_start == root.range.start);
            assert(old_end == root.range.end);
            assert(iv::link_ok(&old_root));
            assert(iv::node_ok(&*root));
            assert(iv::node_ordered(&*root));
            assert(iv::node_summary_ok(&*root));
            assert(iv::node_balanced(&*root));
            assert(iv::link_ok(&old_left));
            assert(iv::link_ok(&old_right));
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert((iv::link_height(&old_left) as int) <= (iv::link_height(&old_right) as int) + 1);
            assert((iv::link_height(&old_right) as int) <= (iv::link_height(&old_left) as int) + 1);
            assert(iv::link_height(&old_root) == old_height);
            assert(iv::node_height(&*root) == old_height);
            iv::lemma_height_bound_link(&old_root);
            assert(old_height <= 127);
            assert forall|x: int| iv::link_covers(&old_root, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x)
                    || iv::link_covers(&old_left, x)
                    || iv::link_covers(&old_right, x)
            ) by {};
        }
        match range.start.cmp(&root.range.start) {
            Ordering::Less => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_disjoint_from(&old_root, range_start as int, range_end as int));
                    assert(iv::link_disjoint_from(&old_left, range_start as int, range_end as int));
                    assert((range_end as int) < (old_start as int));
                }
                let new_left = Self::insert(root.left.take(), range);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::insert_ok(&old_left, &Some(new_left), range_start, range_end));
                    assert(iv::link_ok(&Some(new_left)));
                    assert((iv::link_height(&Some(new_left)) as int)
                        >= (iv::link_height(&old_left) as int));
                    assert((iv::link_height(&Some(new_left)) as int)
                        <= (iv::link_height(&old_left) as int) + 1);
                    iv::lemma_points_below_union(
                        &old_left,
                        &Some(new_left),
                        range_start as int,
                        range_end as int,
                        old_start as int,
                    );
                    assert(iv::link_points_below(&Some(new_left), old_start as int));
                }
                root.left = Some(new_left);
                #[cfg(verus_only)]
                proof! {
                    assert(root.left == Some(new_left));
                    assert(root.right == old_right);
                    assert(root.range.start == old_start);
                    assert(root.range.end == old_end);
                    assert(iv::link_ok(&root.left));
                    assert(iv::link_ok(&root.right));
                    assert(iv::link_ordered(&root.left));
                    assert(iv::link_ordered(&root.right));
                    assert(iv::link_points_below(&root.left, root.range.start as int));
                    assert(iv::link_points_above(&root.right, root.range.end as int));
                    assert(iv::node_ordered(&*root));
                    assert((iv::link_height(&root.left) as int)
                        <= (iv::link_height(&root.right) as int) + 2);
                    assert((iv::link_height(&root.right) as int)
                        <= (iv::link_height(&root.left) as int) + 2);
                    assert(iv::node_height(&*root) >= old_height);
                    assert(iv::node_height(&*root) <= old_height + 1);
                    assert(iv::node_height(&*root) <= 128);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost input_root: Link = Some(root);
                    let ghost input_height: nat = iv::node_height(&*root);
                    let ghost input_left_h: nat = iv::link_height(&root.left);
                    let ghost input_right_h: nat = iv::link_height(&root.right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(input_root == Some(root));
                    assert(input_height == 1 + iv::max_nat(input_left_h, input_right_h));
                    assert(input_height >= old_height);
                    assert(input_height <= old_height + 1);
                    if input_height == old_height {
                        assert(input_left_h <= input_right_h + 1);
                        assert(input_right_h <= input_left_h + 1);
                    }
                    assert forall|x: int| iv::node_covers(&*root, x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::link_covers(&input_root, x) <==> (
                        iv::link_covers(&old_root, x)
                            || iv::range_covers(range_start as int, range_end as int, x)
                    ) by {
                        assert(iv::link_covers(&root.left, x) <==> (
                            iv::link_covers(&old_left, x)
                                || iv::range_covers(range_start as int, range_end as int, x)
                        ));
                        assert(iv::link_covers(&root.right, x) <==> iv::link_covers(&old_right, x));
                    };
                }
                let result = root.balance();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert(iv::node_height(&*result) <= input_height);
                    assert((iv::node_height(&*result) as int) + 1 >= (input_height as int));
                    if input_height == old_height {
                        assert(iv::node_height(&*result) == old_height);
                    } else {
                        assert(input_height == old_height + 1);
                        assert(iv::node_height(&*result) >= old_height);
                    }
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| #[trigger] iv::link_covers(&Some(result), x) <==> (
                        iv::link_covers(&old_root, x)
                            || iv::range_covers(range_start as int, range_end as int, x)
                    ) by {};
                    assert(iv::link_height(&old_root) == old_height);
                    assert((iv::link_height(&Some(result)) as int) <= (iv::link_height(&old_root) as int) + 1);
                    assert((iv::link_height(&Some(result)) as int) >= (iv::link_height(&old_root) as int));
                    assert(iv::insert_ok(&old_root, &Some(result), range_start, range_end));
                }
                result
            }
            Ordering::Greater => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_disjoint_from(&old_root, range_start as int, range_end as int));
                    assert(iv::link_disjoint_from(&old_right, range_start as int, range_end as int));
                    assert((range_start as int) > (old_end as int));
                }
                let new_right = Self::insert(root.right.take(), range);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::insert_ok(&old_right, &Some(new_right), range_start, range_end));
                    assert(iv::link_ok(&Some(new_right)));
                    assert((iv::link_height(&Some(new_right)) as int)
                        >= (iv::link_height(&old_right) as int));
                    assert((iv::link_height(&Some(new_right)) as int)
                        <= (iv::link_height(&old_right) as int) + 1);
                    iv::lemma_points_above_union(
                        &old_right,
                        &Some(new_right),
                        range_start as int,
                        range_end as int,
                        old_end as int,
                    );
                    assert(iv::link_points_above(&Some(new_right), old_end as int));
                }
                root.right = Some(new_right);
                #[cfg(verus_only)]
                proof! {
                    assert(root.left == old_left);
                    assert(root.right == Some(new_right));
                    assert(root.range.start == old_start);
                    assert(root.range.end == old_end);
                    assert(iv::link_ok(&root.left));
                    assert(iv::link_ok(&root.right));
                    assert(iv::link_ordered(&root.left));
                    assert(iv::link_ordered(&root.right));
                    assert(iv::link_points_below(&root.left, root.range.start as int));
                    assert(iv::link_points_above(&root.right, root.range.end as int));
                    assert(iv::node_ordered(&*root));
                    assert((iv::link_height(&root.left) as int)
                        <= (iv::link_height(&root.right) as int) + 2);
                    assert((iv::link_height(&root.right) as int)
                        <= (iv::link_height(&root.left) as int) + 2);
                    assert(iv::node_height(&*root) >= old_height);
                    assert(iv::node_height(&*root) <= old_height + 1);
                    assert(iv::node_height(&*root) <= 128);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost input_root: Link = Some(root);
                    let ghost input_height: nat = iv::node_height(&*root);
                    let ghost input_left_h: nat = iv::link_height(&root.left);
                    let ghost input_right_h: nat = iv::link_height(&root.right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(input_root == Some(root));
                    assert(input_height == 1 + iv::max_nat(input_left_h, input_right_h));
                    assert(input_height >= old_height);
                    assert(input_height <= old_height + 1);
                    if input_height == old_height {
                        assert(input_left_h <= input_right_h + 1);
                        assert(input_right_h <= input_left_h + 1);
                    }
                    assert forall|x: int| iv::node_covers(&*root, x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::link_covers(&input_root, x) <==> (
                        iv::link_covers(&old_root, x)
                            || iv::range_covers(range_start as int, range_end as int, x)
                    ) by {
                        assert(iv::link_covers(&root.right, x) <==> (
                            iv::link_covers(&old_right, x)
                                || iv::range_covers(range_start as int, range_end as int, x)
                        ));
                        assert(iv::link_covers(&root.left, x) <==> iv::link_covers(&old_left, x));
                    };
                }
                let result = root.balance();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert(iv::node_height(&*result) <= input_height);
                    assert((iv::node_height(&*result) as int) + 1 >= (input_height as int));
                    if input_height == old_height {
                        assert(iv::node_height(&*result) == old_height);
                    } else {
                        assert(input_height == old_height + 1);
                        assert(iv::node_height(&*result) >= old_height);
                    }
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| #[trigger] iv::link_covers(&Some(result), x) <==> (
                        iv::link_covers(&old_root, x)
                            || iv::range_covers(range_start as int, range_end as int, x)
                    ) by {};
                    assert(iv::link_height(&old_root) == old_height);
                    assert((iv::link_height(&Some(result)) as int) <= (iv::link_height(&old_root) as int) + 1);
                    assert((iv::link_height(&Some(result)) as int) >= (iv::link_height(&old_root) as int));
                    assert(iv::insert_ok(&old_root, &Some(result), range_start, range_end));
                }
                result
            }
            Ordering::Equal => {
                #[cfg(verus_only)]
                proof! {
                    assert(range_start == old_start);
                    assert(old_start < old_end);
                    assert(old_end < range_start || range_end < old_start);
                    assert(false);
                }
                root.range = range;
                root.balance()
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::link_ok(&root),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::remove_call_ok(&root, &ret, start),
                iv::remove_count_ok(&root, &ret, start),
            decreases
                root,
        )
    )]
    pub(super) fn remove(root: Link, start: usize) -> Link {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_root: Link = root;
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == root);
            assert(iv::link_ok(&old_root));
        }
        let Some(mut root) = root else {
            #[cfg(verus_only)]
            proof! {
                assert(old_root == None);
                assert(iv::interval_at_start(&old_root, start) == None);
                assert(!iv::interval_start_exists(&old_root, start));
                assert(iv::remove_call_ok(&old_root, &None, start));
                assert(iv::remove_count_ok(&old_root, &None, start));
            }
            return None;
        };
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_left: Link = root.left;
            let ghost old_right: Link = root.right;
            let ghost old_start: usize = root.range.start;
            let ghost old_end: usize = root.range.end;
            let ghost old_height: nat = iv::node_height(&*root);
            let ghost old_left_h: nat = iv::link_height(&old_left);
            let ghost old_right_h: nat = iv::link_height(&old_right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_root == Some(root));
            assert(old_left == root.left);
            assert(old_right == root.right);
            assert(old_start == root.range.start);
            assert(old_end == root.range.end);
            assert(old_height == iv::node_height(&*root));
            assert(iv::node_ok(&*root));
            assert(iv::node_ordered(&*root));
            assert(iv::node_summary_ok(&*root));
            assert(iv::node_balanced(&*root));
            assert(iv::link_ok(&old_left));
            assert(iv::link_ok(&old_right));
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert(old_left_h == iv::link_left_height(&old_root));
            assert(old_right_h == iv::link_right_height(&old_root));
            assert(old_height == 1 + iv::max_nat(old_left_h, old_right_h));
            assert(old_height == iv::link_height(&old_root));
            assert((old_left_h as int) <= (old_right_h as int) + 1);
            assert((old_right_h as int) <= (old_left_h as int) + 1);
            assert((old_start as int) < (old_end as int));
            assert(iv::link_count(&old_root) == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
        }
        match start.cmp(&root.range.start) {
            Ordering::Less => {
                #[cfg(verus_only)]
                proof! {
                    assert(start < old_start);
                    assert(iv::interval_at_start(&old_root, start) == iv::interval_at_start(&old_left, start));
                }
                let new_left = Self::remove(root.left.take(), start);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::remove_call_ok(&old_left, &new_left, start));
                    assert(iv::remove_count_ok(&old_left, &new_left, start));
                    assert(iv::interval_start_exists(&old_root, start)
                        == iv::interval_start_exists(&old_left, start));
                    assert(iv::link_ok(&new_left));
                    assert((iv::link_height(&new_left) as int) <= (old_left_h as int));
                    assert((iv::link_height(&new_left) as int) + 1 >= (old_left_h as int));
                    iv::lemma_points_below_subset(&old_left, &new_left, old_start as int);
                    assert(iv::link_points_below(&new_left, old_start as int));
                }
                root.left = new_left;
                #[cfg(verus_only)]
                proof! {
                    assert(root.left == new_left);
                    assert(root.right == old_right);
                    assert(root.range.start == old_start);
                    assert(root.range.end == old_end);
                    assert(iv::link_ok(&root.left));
                    assert(iv::link_ok(&root.right));
                    assert(iv::link_ordered(&root.left));
                    assert(iv::link_ordered(&root.right));
                    assert(iv::link_points_below(&root.left, root.range.start as int));
                    assert(iv::link_points_above(&root.right, root.range.end as int));
                    assert(iv::node_ordered(&*root));
                    assert((iv::link_height(&root.left) as int) <= (iv::link_height(&root.right) as int) + 2);
                    assert((iv::link_height(&root.right) as int) <= (iv::link_height(&root.left) as int) + 2);
                    iv::lemma_height_bound_link(&old_root);
                    assert(old_height <= 127);
                    assert(iv::node_height(&*root) <= old_height);
                    assert(iv::node_height(&*root) <= 128);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost input_root: Link = Some(root);
                    let ghost input_height: nat = iv::node_height(&*root);
                    let ghost input_left_h: nat = iv::link_height(&root.left);
                    let ghost input_right_h: nat = iv::link_height(&root.right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(input_root == Some(root));
                    assert(input_height == 1 + iv::max_nat(input_left_h, input_right_h));
                    assert(input_right_h == old_right_h);
                    assert(input_left_h == iv::link_height(&new_left));
                    assert(iv::link_count(&input_root) == 1 + iv::link_count(&new_left) + iv::link_count(&old_right));
                    assert((input_height as int) <= (old_height as int));
                    assert((input_height as int) + 1 >= (old_height as int));
                    if (input_height as int) == (old_height as int) - 1 {
                        assert((input_left_h as int) == (old_left_h as int) - 1);
                        assert((old_left_h as int) == (old_right_h as int) + 1);
                        assert(input_left_h == input_right_h);
                        assert((input_left_h as int) <= (input_right_h as int) + 1);
                        assert((input_right_h as int) <= (input_left_h as int) + 1);
                    }
                    assert forall|x: int| iv::link_covers(&old_root, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                            || iv::link_covers(&old_left, x)
                            || iv::link_covers(&old_right, x)
                    ) by {};
                    assert forall|x: int| iv::node_covers(&*root, x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::link_covers(&input_root, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                            || iv::link_covers(&root.left, x)
                            || iv::link_covers(&root.right, x)
                    ) by {};
                }
                let result = root.balance();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::node_height(&*result) as int) <= (input_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (input_height as int));
                    if (input_height as int) == (old_height as int) - 1 {
                        assert(iv::node_height(&*result) == input_height);
                    } else {
                        assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    }
                    assert((iv::node_height(&*result) as int) <= (old_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::interval_at_start_covers(&old_left, start, x) implies (
                        x < old_start as int
                    ) by {
                        iv::lemma_interval_at_start_covers_below(
                            &old_left,
                            start,
                            x,
                            old_start as int,
                        );
                    };
                    iv::lemma_points_above_to_starts(&old_right, old_end as int);
                    assert forall|x: int| #[trigger] iv::link_covers(&Some(result), x) <==> (
                        iv::link_covers(&old_root, x)
                            && !iv::interval_at_start_covers(&old_root, start, x)
                    ) by {
                        assert(iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x));
                        assert(iv::interval_at_start(&old_root, start)
                            == iv::interval_at_start(&old_left, start));
                        assert(iv::interval_at_start_covers(&old_root, start, x)
                            == iv::interval_at_start_covers(&old_left, start, x));
                        assert(iv::link_covers(&old_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&old_left, x)
                                || iv::link_covers(&old_right, x)
                        ));
                        assert(iv::link_covers(&input_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&root.left, x)
                                || iv::link_covers(&root.right, x)
                        ));
                        assert(iv::link_covers(&new_left, x) <==> (
                            iv::link_covers(&old_left, x)
                                && !iv::interval_at_start_covers(&old_left, start, x)
                        ));
                        assert(iv::link_covers(&root.left, x) <==> iv::link_covers(&new_left, x));
                        assert(iv::link_covers(&root.right, x) <==> iv::link_covers(&old_right, x));
                        if iv::interval_at_start_covers(&old_left, start, x) {
                            assert(x < old_start as int);
                            assert(!iv::range_covers(old_start as int, old_end as int, x));
                            if iv::link_covers(&old_right, x) {
                                iv::lemma_link_covers_ge(&old_right, x, old_end as int + 1);
                                assert(false);
                            }
                        }
                    };
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::link_height(&Some(result)) as int) <= (iv::link_height(&old_root) as int));
                    assert((iv::link_height(&Some(result)) as int) + 1 >= (iv::link_height(&old_root) as int));
                    assert(iv::link_count(&Some(result)) == iv::link_count(&input_root));
                    assert(iv::link_count(&Some(result)) == iv::node_count(&*result));
                    assert(iv::remove_call_ok(&old_root, &Some(result), start));
                    if iv::interval_start_exists(&old_root, start) {
                        assert(iv::interval_start_exists(&old_left, start));
                        assert(iv::link_count(&new_left) + 1 == iv::link_count(&old_left));
                        assert(iv::link_count(&Some(result)) + 1 == iv::link_count(&old_root));
                    } else {
                        assert(!iv::interval_start_exists(&old_left, start));
                        assert(iv::link_count(&new_left) == iv::link_count(&old_left));
                        assert(iv::link_count(&Some(result)) == iv::link_count(&old_root));
                    }
                    assert(iv::remove_count_ok(&old_root, &Some(result), start));
                }
                Some(result)
            }
            Ordering::Greater => {
                #[cfg(verus_only)]
                proof! {
                    assert(start > old_start);
                    assert(iv::interval_at_start(&old_root, start) == iv::interval_at_start(&old_right, start));
                }
                let new_right = Self::remove(root.right.take(), start);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::remove_call_ok(&old_right, &new_right, start));
                    assert(iv::remove_count_ok(&old_right, &new_right, start));
                    assert(iv::interval_start_exists(&old_root, start)
                        == iv::interval_start_exists(&old_right, start));
                    assert(iv::link_ok(&new_right));
                    assert((iv::link_height(&new_right) as int) <= (old_right_h as int));
                    assert((iv::link_height(&new_right) as int) + 1 >= (old_right_h as int));
                    iv::lemma_points_above_subset(&old_right, &new_right, old_end as int);
                    assert(iv::link_points_above(&new_right, old_end as int));
                }
                root.right = new_right;
                #[cfg(verus_only)]
                proof! {
                    assert(root.left == old_left);
                    assert(root.right == new_right);
                    assert(root.range.start == old_start);
                    assert(root.range.end == old_end);
                    assert(iv::link_ok(&root.left));
                    assert(iv::link_ok(&root.right));
                    assert(iv::link_ordered(&root.left));
                    assert(iv::link_ordered(&root.right));
                    assert(iv::link_points_below(&root.left, root.range.start as int));
                    assert(iv::link_points_above(&root.right, root.range.end as int));
                    assert(iv::node_ordered(&*root));
                    assert((iv::link_height(&root.left) as int) <= (iv::link_height(&root.right) as int) + 2);
                    assert((iv::link_height(&root.right) as int) <= (iv::link_height(&root.left) as int) + 2);
                    iv::lemma_height_bound_link(&old_root);
                    assert(old_height <= 127);
                    assert(iv::node_height(&*root) <= old_height);
                    assert(iv::node_height(&*root) <= 128);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost input_root: Link = Some(root);
                    let ghost input_height: nat = iv::node_height(&*root);
                    let ghost input_left_h: nat = iv::link_height(&root.left);
                    let ghost input_right_h: nat = iv::link_height(&root.right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(input_root == Some(root));
                    assert(input_height == 1 + iv::max_nat(input_left_h, input_right_h));
                    assert(input_left_h == old_left_h);
                    assert(input_right_h == iv::link_height(&new_right));
                    assert(iv::link_count(&input_root) == 1 + iv::link_count(&old_left) + iv::link_count(&new_right));
                    assert((input_height as int) <= (old_height as int));
                    assert((input_height as int) + 1 >= (old_height as int));
                    if (input_height as int) == (old_height as int) - 1 {
                        assert((input_right_h as int) == (old_right_h as int) - 1);
                        assert((old_right_h as int) == (old_left_h as int) + 1);
                        assert(input_right_h == input_left_h);
                        assert((input_left_h as int) <= (input_right_h as int) + 1);
                        assert((input_right_h as int) <= (input_left_h as int) + 1);
                    }
                    assert forall|x: int| iv::link_covers(&old_root, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                            || iv::link_covers(&old_left, x)
                            || iv::link_covers(&old_right, x)
                    ) by {};
                    assert forall|x: int| iv::node_covers(&*root, x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::link_covers(&input_root, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                            || iv::link_covers(&root.left, x)
                            || iv::link_covers(&root.right, x)
                    ) by {};
                }
                let result = root.balance();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::node_height(&*result) as int) <= (input_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (input_height as int));
                    if (input_height as int) == (old_height as int) - 1 {
                        assert(iv::node_height(&*result) == input_height);
                    } else {
                        assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    }
                    assert((iv::node_height(&*result) as int) <= (old_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x) by {};
                    assert forall|x: int| iv::interval_at_start_covers(&old_right, start, x) implies (
                        x > old_end as int
                    ) by {
                        iv::lemma_interval_at_start_covers_above(
                            &old_right,
                            start,
                            x,
                            old_end as int,
                        );
                    };
                    iv::lemma_points_below_to_ends(&old_left, old_start as int);
                    assert forall|x: int| #[trigger] iv::link_covers(&Some(result), x) <==> (
                        iv::link_covers(&old_root, x)
                            && !iv::interval_at_start_covers(&old_root, start, x)
                    ) by {
                        assert(iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x));
                        assert(iv::interval_at_start(&old_root, start)
                            == iv::interval_at_start(&old_right, start));
                        assert(iv::interval_at_start_covers(&old_root, start, x)
                            == iv::interval_at_start_covers(&old_right, start, x));
                        assert(iv::link_covers(&old_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&old_left, x)
                                || iv::link_covers(&old_right, x)
                        ));
                        assert(iv::link_covers(&input_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&root.left, x)
                                || iv::link_covers(&root.right, x)
                        ));
                        assert(iv::link_covers(&new_right, x) <==> (
                            iv::link_covers(&old_right, x)
                                && !iv::interval_at_start_covers(&old_right, start, x)
                        ));
                        assert(iv::link_covers(&root.left, x) <==> iv::link_covers(&old_left, x));
                        assert(iv::link_covers(&root.right, x) <==> iv::link_covers(&new_right, x));
                        if iv::interval_at_start_covers(&old_right, start, x) {
                            assert(x > old_end as int);
                            assert(!iv::range_covers(old_start as int, old_end as int, x));
                            if iv::link_covers(&old_left, x) {
                                iv::lemma_link_covers_le(&old_left, x, old_start as int - 1);
                                assert(false);
                            }
                        }
                    };
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::link_height(&Some(result)) as int) <= (iv::link_height(&old_root) as int));
                    assert((iv::link_height(&Some(result)) as int) + 1 >= (iv::link_height(&old_root) as int));
                    assert(iv::link_count(&Some(result)) == iv::link_count(&input_root));
                    assert(iv::link_count(&Some(result)) == iv::node_count(&*result));
                    assert(iv::remove_call_ok(&old_root, &Some(result), start));
                    if iv::interval_start_exists(&old_root, start) {
                        assert(iv::interval_start_exists(&old_right, start));
                        assert(iv::link_count(&new_right) + 1 == iv::link_count(&old_right));
                        assert(iv::link_count(&Some(result)) + 1 == iv::link_count(&old_root));
                    } else {
                        assert(!iv::interval_start_exists(&old_right, start));
                        assert(iv::link_count(&new_right) == iv::link_count(&old_right));
                        assert(iv::link_count(&Some(result)) == iv::link_count(&old_root));
                    }
                    assert(iv::remove_count_ok(&old_root, &Some(result), start));
                }
                Some(result)
            }
            Ordering::Equal => {
                #[cfg(verus_only)]
                proof! {
                    assert(old_start == start);
                    assert(iv::interval_at_start(&old_root, start) == Some(old_start..old_end));
                    assert(iv::interval_start_exists(&old_root, start));
                }
                let Some(right) = root.right.take() else {
                    let rest = root.left;
                    #[cfg(verus_only)]
                    proof! {
                        assert(iv::link_is_none(&old_right));
                        assert(rest == old_left);
                        assert(iv::link_ok(&rest));
                        assert forall|x: int| iv::link_covers(&old_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&rest, x)
                        ) by {};
                        assert(old_right_h == 0);
                        assert(old_height == old_left_h + 1);
                        assert((iv::link_height(&rest) as int) <= (old_height as int));
                        assert((iv::link_height(&rest) as int) + 1 >= (old_height as int));
                        assert forall|x: int| #[trigger] iv::link_covers(&rest, x) <==> (
                            iv::link_covers(&old_root, x)
                                && !iv::interval_at_start_covers(&old_root, start, x)
                        ) by {
                            assert(iv::link_covers(&old_root, x) <==> (
                                iv::range_covers(old_start as int, old_end as int, x)
                                    || iv::link_covers(&rest, x)
                            ));
                            assert(iv::interval_at_start_covers(&old_root, start, x) <==> (
                                iv::range_covers(old_start as int, old_end as int, x)
                            ));
                            if iv::link_covers(&rest, x) {
                                iv::lemma_link_points_below_coverage(&old_left, old_start as int);
                                assert(x < old_start as int - 1);
                                assert(!iv::range_covers(old_start as int, old_end as int, x));
                            }
                        };
                        assert(iv::link_count(&old_root) == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
                        assert(iv::link_count(&rest) + 1 == iv::link_count(&old_root));
                        assert(iv::remove_call_ok(&old_root, &rest, start));
                        assert(iv::remove_count_ok(&old_root, &rest, start));
                    }
                    return rest;
                };
                #[cfg(verus_only)]
                proof! {
                    assert(Some(right) == old_right);
                    assert(iv::link_ok(&Some(right)));
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost right_link: Link = Some(right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(right_link == old_right);
                }
                let (right_rest, mut replacement) = Self::take_first(right);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::take_first_ok(&right_link, &right_rest, &replacement));
                    assert(iv::take_first_ok(&old_right, &right_rest, &replacement));
                    assert(iv::link_ok(&right_rest));
                    assert(iv::link_is_none(&replacement.left));
                    assert(iv::link_is_none(&replacement.right));
                    assert((replacement.range.start as int) < (replacement.range.end as int));
                    assert(iv::link_contains_interval(&old_right, replacement.range.start as int, replacement.range.end as int));
                    iv::lemma_points_above_to_starts(&old_right, old_end as int);
                    iv::lemma_contains_start_ge(
                        &old_right,
                        replacement.range.start as int,
                        replacement.range.end as int,
                        old_end as int + 1,
                    );
                    assert((replacement.range.start as int) > (old_end as int));
                    assert((replacement.range.start as int) > (old_start as int));
                    assert((iv::link_height(&right_rest) as int) <= (old_right_h as int));
                    assert((iv::link_height(&right_rest) as int) + 1 >= (old_right_h as int));
                    assert(iv::link_count(&right_rest) + 1 == iv::link_count(&old_right));
                    iv::lemma_points_below_weaken(
                        &old_left,
                        old_start as int,
                        replacement.range.start as int,
                    );
                    assert(iv::link_points_below(&old_left, replacement.range.start as int));
                    assert(iv::link_points_above(&right_rest, replacement.range.end as int));
                }
                replacement.left = root.left;
                replacement.right = right_rest;
                #[cfg(verus_only)]
                proof! {
                    assert(replacement.left == old_left);
                    assert(replacement.right == right_rest);
                    assert(iv::link_ok(&replacement.left));
                    assert(iv::link_ok(&replacement.right));
                    assert(iv::link_ordered(&replacement.left));
                    assert(iv::link_ordered(&replacement.right));
                    assert(iv::link_points_below(&replacement.left, replacement.range.start as int));
                    assert(iv::link_points_above(&replacement.right, replacement.range.end as int));
                    assert(iv::node_ordered(&*replacement));
                    assert((iv::link_height(&replacement.left) as int)
                        <= (iv::link_height(&replacement.right) as int) + 2);
                    assert((iv::link_height(&replacement.right) as int)
                        <= (iv::link_height(&replacement.left) as int) + 2);
                    iv::lemma_height_bound_link(&old_root);
                    assert(old_height <= 127);
                    assert(iv::node_height(&*replacement) <= old_height);
                    assert(iv::node_height(&*replacement) <= 128);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost replacement_root: Link = Some(replacement);
                    let ghost replacement_height: nat = iv::node_height(&*replacement);
                    let ghost replacement_left_h: nat = iv::link_height(&replacement.left);
                    let ghost replacement_right_h: nat = iv::link_height(&replacement.right);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(replacement_root == Some(replacement));
                    assert(replacement_height == 1 + iv::max_nat(replacement_left_h, replacement_right_h));
                    assert(replacement_left_h == old_left_h);
                    assert(replacement_right_h == iv::link_height(&right_rest));
                    assert(iv::link_count(&replacement_root) == 1 + iv::link_count(&old_left) + iv::link_count(&right_rest));
                    assert(iv::link_count(&replacement_root) + 1 == iv::link_count(&old_root));
                    assert((replacement_height as int) <= (old_height as int));
                    assert((replacement_height as int) + 1 >= (old_height as int));
                    if (replacement_height as int) == (old_height as int) - 1 {
                        assert((replacement_right_h as int) == (old_right_h as int) - 1);
                        assert((old_right_h as int) == (old_left_h as int) + 1);
                        assert(replacement_right_h == replacement_left_h);
                        assert((replacement_left_h as int) <= (replacement_right_h as int) + 1);
                        assert((replacement_right_h as int) <= (replacement_left_h as int) + 1);
                    }
                    assert forall|x: int| iv::link_covers(&old_root, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                            || iv::link_covers(&old_left, x)
                            || iv::link_covers(&old_right, x)
                    ) by {};
                    assert forall|x: int| iv::link_covers(&old_right, x) <==> (
                        iv::link_covers(&right_rest, x)
                            || iv::range_covers(replacement.range.start as int, replacement.range.end as int, x)
                    ) by {};
                    assert forall|x: int| iv::node_covers(&*replacement, x) <==> iv::link_covers(&replacement_root, x) by {};
                    assert forall|x: int| iv::link_covers(&replacement_root, x) <==> (
                        iv::link_covers(&old_left, x)
                            || iv::link_covers(&old_right, x)
                    ) by {
                        assert(iv::link_covers(&replacement_root, x) <==> (
                            iv::range_covers(replacement.range.start as int, replacement.range.end as int, x)
                                || iv::link_covers(&replacement.left, x)
                                || iv::link_covers(&replacement.right, x)
                        ));
                    };
                }
                let result = replacement.balance();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::node_height(&*result) as int) <= (replacement_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (replacement_height as int));
                    if (replacement_height as int) == (old_height as int) - 1 {
                        assert(iv::node_height(&*result) == replacement_height);
                    } else {
                        assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    }
                    assert((iv::node_height(&*result) as int) <= (old_height as int));
                    assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&replacement_root, x) by {};
                    assert(iv::interval_at_start(&old_root, start) == Some(old_start..old_end));
                    assert forall|x: int| iv::interval_at_start_covers(&old_root, start, x) <==> (
                        iv::range_covers(old_start as int, old_end as int, x)
                    ) by {};
                    assert forall|x: int| #[trigger] iv::link_covers(&Some(result), x) <==> (
                        iv::link_covers(&old_root, x)
                            && !iv::interval_at_start_covers(&old_root, start, x)
                    ) by {
                        assert(iv::link_covers(&Some(result), x) <==> iv::link_covers(&replacement_root, x));
                        assert(iv::link_covers(&replacement_root, x) <==> (
                            iv::link_covers(&old_left, x) || iv::link_covers(&old_right, x)
                        ));
                        assert(iv::link_covers(&old_root, x) <==> (
                            iv::range_covers(old_start as int, old_end as int, x)
                                || iv::link_covers(&old_left, x)
                                || iv::link_covers(&old_right, x)
                        ));
                        if iv::link_covers(&old_left, x) {
                            iv::lemma_link_points_below_coverage(&old_left, old_start as int);
                            assert(x < old_start as int - 1);
                            assert(!iv::range_covers(old_start as int, old_end as int, x));
                        }
                        if iv::link_covers(&old_right, x) {
                            iv::lemma_link_points_above_coverage(&old_right, old_end as int);
                            assert(x > old_end as int);
                            assert(!iv::range_covers(old_start as int, old_end as int, x));
                        }
                    };
                    assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
                    assert((iv::link_height(&Some(result)) as int) <= (iv::link_height(&old_root) as int));
                    assert((iv::link_height(&Some(result)) as int) + 1 >= (iv::link_height(&old_root) as int));
                    assert(iv::link_count(&Some(result)) == iv::link_count(&replacement_root));
                    assert(iv::link_count(&Some(result)) + 1 == iv::link_count(&old_root));
                    assert(iv::remove_call_ok(&old_root, &Some(result), start));
                    assert(iv::remove_count_ok(&old_root, &Some(result), start));
                }
                Some(result)
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::link_ordered(root),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::predecessor_ok(root, start, ret),
            decreases
                root,
        )
    )]
    pub(super) fn predecessor(root: &Link, start: usize) -> Option<Range<usize>> {
        match root {
            None => None,
            Some(node) => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(node));
                    assert(iv::link_ordered(&node.left));
                    assert(iv::link_ordered(&node.right));
                }
                if node.range.start <= start {
                    match Self::predecessor(&node.right, start) {
                        Some(range) => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(iv::predecessor_ok(&node.right, start, Some(range)));
                                assert(iv::link_contains_interval(root, range.start as int, range.end as int));
                                iv::lemma_ordered_right_interval(node, range.start as int, range.end as int);
                                assert forall|s: int, e: int|
                                    iv::link_contains_interval(root, s, e) && s <= start as int
                                        implies s <= range.start as int by
                                {
                                    if s == node.range.start as int && e == node.range.end as int {
                                    } else if iv::link_contains_interval(&node.left, s, e) {
                                        iv::lemma_ordered_left_interval(node, s, e);
                                    } else {
                                        assert(iv::link_contains_interval(&node.right, s, e));
                                    }
                                };
                            }
                            Some(range)
                        }
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(iv::predecessor_ok(&node.right, start, None));
                                assert(iv::link_contains_interval(root, node.range.start as int, node.range.end as int));
                                assert forall|s: int, e: int|
                                    iv::link_contains_interval(root, s, e) && s <= start as int
                                        implies s <= node.range.start as int by
                                {
                                    if s == node.range.start as int && e == node.range.end as int {
                                    } else if iv::link_contains_interval(&node.left, s, e) {
                                        iv::lemma_ordered_left_interval(node, s, e);
                                    } else {
                                        assert(iv::link_contains_interval(&node.right, s, e));
                                    }
                                };
                            }
                            Some(node.range.start..node.range.end)
                        }
                    }
                } else {
                    let result = Self::predecessor(&node.left, start);
                    if let Some(range) = result {
                        #[cfg(verus_only)]
                        proof! {
                            assert(iv::predecessor_ok(&node.left, start, Some(range)));
                            assert(iv::link_contains_interval(root, range.start as int, range.end as int));
                            assert forall|s: int, e: int|
                                iv::link_contains_interval(root, s, e) && s <= start as int
                                    implies s <= range.start as int by
                            {
                                if s == node.range.start as int && e == node.range.end as int {
                                    assert(false);
                                } else if iv::link_contains_interval(&node.left, s, e) {
                                } else {
                                    assert(iv::link_contains_interval(&node.right, s, e));
                                    iv::lemma_ordered_right_interval(node, s, e);
                                    assert(false);
                                }
                            };
                        }
                        return Some(range);
                    }
                    #[cfg(verus_only)]
                    proof! {
                        assert(result == None);
                        assert(iv::predecessor_ok(&node.left, start, None));
                        assert forall|s: int, e: int|
                            iv::link_contains_interval(root, s, e)
                                implies s > start as int by
                        {
                            if s == node.range.start as int && e == node.range.end as int {
                            } else if iv::link_contains_interval(&node.left, s, e) {
                            } else {
                                assert(iv::link_contains_interval(&node.right, s, e));
                                iv::lemma_ordered_right_interval(node, s, e);
                            }
                        };
                    }
                    None
                }
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::link_ordered(root),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::successor_ok(root, start, ret),
            decreases
                root,
        )
    )]
    pub(super) fn successor(root: &Link, start: usize) -> Option<Range<usize>> {
        match root {
            None => None,
            Some(node) => {
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(node));
                    assert(iv::link_ordered(&node.left));
                    assert(iv::link_ordered(&node.right));
                }
                if node.range.start >= start {
                    match Self::successor(&node.left, start) {
                        Some(range) => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(iv::successor_ok(&node.left, start, Some(range)));
                                assert(iv::link_contains_interval(root, range.start as int, range.end as int));
                                iv::lemma_ordered_left_interval(node, range.start as int, range.end as int);
                                assert((range.start as int) <= (node.range.start as int));
                                assert forall|s: int, e: int|
                                    iv::link_contains_interval(root, s, e) && s >= start as int
                                        implies s >= range.start as int by
                                {
                                    if s == node.range.start as int && e == node.range.end as int {
                                    } else if iv::link_contains_interval(&node.left, s, e) {
                                    } else {
                                        assert(iv::link_contains_interval(&node.right, s, e));
                                        iv::lemma_ordered_right_interval(node, s, e);
                                    }
                                };
                            }
                            Some(range)
                        }
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(iv::successor_ok(&node.left, start, None));
                                assert(iv::link_contains_interval(root, node.range.start as int, node.range.end as int));
                                assert forall|s: int, e: int|
                                    iv::link_contains_interval(root, s, e) && s >= start as int
                                        implies s >= node.range.start as int by
                                {
                                    if s == node.range.start as int && e == node.range.end as int {
                                    } else if iv::link_contains_interval(&node.left, s, e) {
                                    } else {
                                        assert(iv::link_contains_interval(&node.right, s, e));
                                        iv::lemma_ordered_right_interval(node, s, e);
                                    }
                                };
                            }
                            Some(node.range.start..node.range.end)
                        }
                    }
                } else {
                    let result = Self::successor(&node.right, start);
                    if let Some(range) = result {
                        #[cfg(verus_only)]
                        proof! {
                            assert(iv::successor_ok(&node.right, start, Some(range)));
                            assert(iv::link_contains_interval(root, range.start as int, range.end as int));
                            iv::lemma_ordered_right_interval(node, range.start as int, range.end as int);
                            assert forall|s: int, e: int|
                                iv::link_contains_interval(root, s, e) && s >= start as int
                                    implies s >= range.start as int by
                            {
                                if s == node.range.start as int && e == node.range.end as int {
                                    assert(false);
                                } else if iv::link_contains_interval(&node.left, s, e) {
                                    iv::lemma_ordered_left_interval(node, s, e);
                                    assert(false);
                                } else {
                                    assert(iv::link_contains_interval(&node.right, s, e));
                                }
                            };
                        }
                        return Some(range);
                    }
                    #[cfg(verus_only)]
                    proof! {
                        assert(result == None);
                        assert(iv::successor_ok(&node.right, start, None));
                        assert forall|s: int, e: int|
                            iv::link_contains_interval(root, s, e)
                                implies s < start as int by
                        {
                            if s == node.range.start as int && e == node.range.end as int {
                            } else if iv::link_contains_interval(&node.left, s, e) {
                                iv::lemma_ordered_left_interval(node, s, e);
                            } else {
                                assert(iv::link_contains_interval(&node.right, s, e));
                            }
                        };
                    }
                    None
                }
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::link_ok(&Some(root)),
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::take_first_ok(&Some(root), &ret.0, &ret.1),
            decreases
                root,
        )
    )]
    fn take_first(mut root: Box<Self>) -> (Link, Box<Self>) {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_link: Link = Some(root);
            let ghost old_left: Link = root.left;
            let ghost old_right: Link = root.right;
            let ghost old_start: usize = root.range.start;
            let ghost old_end: usize = root.range.end;
            let ghost old_height: nat = iv::node_height(&*root);
            let ghost old_left_h: nat = iv::link_height(&old_left);
            let ghost old_right_h: nat = iv::link_height(&old_right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(old_link == Some(root));
            assert(old_left == root.left);
            assert(old_right == root.right);
            assert(old_start == root.range.start);
            assert(old_end == root.range.end);
            assert(old_height == iv::node_height(&*root));
            assert(iv::link_ok(&old_link));
            assert(iv::node_ok(&*root));
            assert(iv::node_ordered(&*root));
            assert(iv::node_summary_ok(&*root));
            assert(iv::node_balanced(&*root));
            assert(iv::link_ok(&old_left));
            assert(iv::link_ok(&old_right));
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert(old_left_h == iv::link_left_height(&old_link));
            assert(old_right_h == iv::link_right_height(&old_link));
            assert(old_height == 1 + iv::max_nat(old_left_h, old_right_h));
            assert(iv::link_count(&old_link) == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
            assert((old_left_h as int) <= (old_right_h as int) + 1);
            assert((old_right_h as int) <= (old_left_h as int) + 1);
            assert(old_start < old_end);
            assert forall|x: int| iv::link_covers(&old_link, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x)
                    || iv::link_covers(&old_left, x)
                    || iv::link_covers(&old_right, x)
            ) by {};
        }
        let Some(left) = root.left.take() else {
            let rest = root.right.take();
            #[cfg(verus_only)]
            proof! {
                assert(iv::link_is_none(&old_left));
                assert(iv::link_count(&old_left) == 0);
                assert(rest == old_right);
                assert(root.left == None);
                assert(root.right == None);
                assert(root.range.start == old_start);
                assert(root.range.end == old_end);
                assert(iv::link_ok(&rest));
                assert(iv::link_is_none(&root.left));
                assert(iv::link_is_none(&root.right));
                assert(iv::node_ordered(&*root));
                assert(iv::link_contains_interval(&old_link, old_start as int, old_end as int));
                assert forall|s: int, e: int| iv::link_contains_interval(&old_link, s, e)
                    implies s >= old_start as int by {
                    if s == old_start as int && e == old_end as int {
                    } else if iv::link_contains_interval(&old_left, s, e) {
                    } else {
                        assert(iv::link_contains_interval(&old_right, s, e));
                        iv::lemma_points_above_to_starts(&old_right, old_end as int);
                        iv::lemma_contains_start_ge(&old_right, s, e, old_end as int + 1);
                    }
                };
                assert forall|x: int| iv::link_covers(&old_link, x) <==> (
                    iv::link_covers(&rest, x)
                        || iv::range_covers(old_start as int, old_end as int, x)
                ) by {};
                assert(iv::link_points_above(&rest, old_end as int));
                assert(iv::link_height(&rest) == old_right_h);
                assert((iv::link_height(&rest) as int) <= (old_height as int));
                assert((iv::link_height(&rest) as int) + 1 >= (old_height as int));
                assert(iv::link_count(&old_link) == 1 + iv::link_count(&old_right));
                assert(iv::link_count(&rest) + 1 == iv::link_count(&old_link));
                assert(iv::take_first_ok(&old_link, &rest, &root));
            }
            return (rest, root);
        };
        #[cfg(verus_only)]
        proof! {
            assert(Some(left) == old_left);
            assert(iv::link_ok(&Some(left)));
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost left_link: Link = Some(left);
        }
        #[cfg(verus_only)]
        proof! {
            assert(left_link == old_left);
        }
        let (left_rest, first) = Self::take_first(left);
        #[cfg(verus_only)]
        proof! {
            assert(iv::take_first_ok(&left_link, &left_rest, &first));
            assert(iv::take_first_ok(&old_left, &left_rest, &first));
            assert(iv::link_ok(&left_rest));
            assert(iv::link_is_none(&first.left));
            assert(iv::link_is_none(&first.right));
            assert((first.range.start as int) < (first.range.end as int));
            assert(iv::link_contains_interval(&old_left, first.range.start as int, first.range.end as int));
            assert((iv::link_height(&left_rest) as int) <= (old_left_h as int));
            assert((iv::link_height(&left_rest) as int) + 1 >= (old_left_h as int));
            assert(iv::link_count(&left_rest) + 1 == iv::link_count(&old_left));
            iv::lemma_points_below_subset(
                &old_left,
                &left_rest,
                old_start as int,
            );
            assert(iv::link_points_below(&left_rest, old_start as int));
            iv::lemma_points_below_member(
                &old_left,
                first.range.start as int,
                first.range.end as int,
                old_start as int,
            );
            assert((first.range.end as int) < (old_start as int));
        }
        root.left = left_rest;
        #[cfg(verus_only)]
        proof! {
            assert(root.left == left_rest);
            assert(root.right == old_right);
            assert(root.range.start == old_start);
            assert(root.range.end == old_end);
            assert(iv::link_ok(&root.left));
            assert(iv::link_ok(&root.right));
            assert(iv::link_ordered(&root.left));
            assert(iv::link_ordered(&root.right));
            assert(iv::link_points_below(&root.left, root.range.start as int));
            assert(iv::link_points_above(&root.right, root.range.end as int));
            assert(iv::node_ordered(&*root));
            assert((iv::link_height(&root.left) as int) <= (iv::link_height(&root.right) as int) + 2);
            assert((iv::link_height(&root.right) as int) <= (iv::link_height(&root.left) as int) + 2);
            iv::lemma_height_bound_link(&old_link);
            assert(old_height <= 127);
            assert(iv::node_height(&*root) <= old_height);
            assert(iv::node_height(&*root) <= 128);
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost input_root: Link = Some(root);
            let ghost input_height: nat = iv::node_height(&*root);
            let ghost input_left_h: nat = iv::link_height(&root.left);
            let ghost input_right_h: nat = iv::link_height(&root.right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(input_root == Some(root));
            assert(input_height == 1 + iv::max_nat(input_left_h, input_right_h));
            assert(input_right_h == old_right_h);
            assert(input_left_h == iv::link_height(&left_rest));
            assert(iv::link_count(&input_root) == 1 + iv::link_count(&left_rest) + iv::link_count(&old_right));
            assert(iv::link_count(&old_link) == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
            assert(iv::link_count(&input_root) + 1 == iv::link_count(&old_link));
            assert((input_height as int) <= (old_height as int));
            assert((input_height as int) + 1 >= (old_height as int));
            if (input_height as int) == (old_height as int) - 1 {
                assert((input_left_h as int) == (old_left_h as int) - 1);
                assert((old_left_h as int) == (old_right_h as int) + 1);
                assert(input_left_h == input_right_h) by {
                    assert((input_left_h as int) == (input_right_h as int));
                };
                assert((input_left_h as int) <= (input_right_h as int) + 1);
                assert((input_right_h as int) <= (input_left_h as int) + 1);
            }
            assert forall|x: int| iv::node_covers(&*root, x) <==> iv::link_covers(&input_root, x) by {};
            assert forall|x: int| iv::link_covers(&old_link, x) <==> (
                iv::link_covers(&input_root, x)
                    || iv::range_covers(first.range.start as int, first.range.end as int, x)
            ) by {
                assert(iv::link_covers(&input_root, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x)
                        || iv::link_covers(&root.left, x)
                        || iv::link_covers(&root.right, x)
                ));
                assert(iv::link_covers(&old_left, x) <==> (
                    iv::link_covers(&left_rest, x)
                        || iv::range_covers(first.range.start as int, first.range.end as int, x)
                ));
            };
            assert forall|x: int| iv::link_covers(&input_root, x) implies (x > first.range.end as int) by {
                assert(iv::link_covers(&input_root, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x)
                        || iv::link_covers(&root.left, x)
                        || iv::link_covers(&root.right, x)
                ));
                if iv::range_covers(old_start as int, old_end as int, x) {
                    assert(x >= old_start as int);
                } else if iv::link_covers(&left_rest, x) {
                    iv::lemma_link_points_above_coverage(&left_rest, first.range.end as int);
                } else {
                    iv::lemma_points_above_to_starts(&old_right, old_end as int);
                    iv::lemma_link_covers_ge(&old_right, x, old_end as int + 1);
                    assert(x >= old_end as int + 1);
                }
            };
        }
        let result = root.balance();
        #[cfg(verus_only)]
        proof! {
            assert(iv::link_ok(&Some(result)));
            assert(iv::link_height(&Some(result)) == iv::node_height(&*result));
            assert((iv::node_height(&*result) as int) <= (input_height as int));
            assert((iv::node_height(&*result) as int) + 1 >= (input_height as int));
            if (input_height as int) == (old_height as int) - 1 {
                assert(iv::node_height(&*result) == input_height);
            } else {
                assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
            }
            assert((iv::node_height(&*result) as int) <= (old_height as int));
            assert((iv::node_height(&*result) as int) + 1 >= (old_height as int));
            assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_root, x) by {};
            assert(iv::link_count(&Some(result)) == iv::link_count(&input_root));
            assert(iv::link_count(&Some(result)) + 1 == iv::link_count(&old_link));
            assert forall|x: int| #[trigger] iv::link_covers(&old_link, x) <==> (
                iv::link_covers(&Some(result), x)
                    || iv::range_covers(first.range.start as int, first.range.end as int, x)
            ) by {};
            assert(iv::link_contains_interval(&old_link, first.range.start as int, first.range.end as int)) by {
                assert(iv::link_contains_interval(&old_left, first.range.start as int, first.range.end as int));
            };
            assert forall|s: int, e: int| iv::link_contains_interval(&old_link, s, e)
                implies s >= first.range.start as int by {
                if s == old_start as int && e == old_end as int {
                    assert(s > first.range.end as int);
                } else if iv::link_contains_interval(&old_left, s, e) {
                    assert(s >= first.range.start as int);
                } else {
                    assert(iv::link_contains_interval(&old_right, s, e));
                    iv::lemma_points_above_member(&old_right, s, e, old_end as int);
                    assert(s > old_end as int);
                    assert(s > first.range.start as int);
                }
            };
            assert forall|x: int| iv::link_covers(&Some(result), x) implies (
                x > first.range.end as int
            ) by {
                assert(iv::link_covers(&input_root, x));
            };
            iv::lemma_link_points_above_coverage(&Some(result), first.range.end as int);
            assert(iv::link_points_above(&Some(result), first.range.end as int));
            assert(iv::take_first_ok(&old_link, &Some(result), &first));
        }
        (Some(result), first)
    }

    #[cfg_attr(verus_only, verifier::rlimit(20))]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::node_ordered(&*self),
                iv::link_ok(&self.left),
                iv::link_ok(&self.right),
                iv::node_height(&*self) <= 128,
                (iv::link_height(&self.left) as int) <= (iv::link_height(&self.right) as int) + 2,
                (iv::link_height(&self.right) as int) <= (iv::link_height(&self.left) as int) + 2,
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::link_ok(&Some(ret)),
                iv::node_count(&*ret) == iv::node_count(&*self),
                forall|x: int| iv::link_covers(&Some(ret), x) <==> iv::node_covers(&*self, x),
                (iv::node_height(&*ret) as int) <= (iv::node_height(&*self) as int),
                (iv::node_height(&*ret) as int) + 1 >= (iv::node_height(&*self) as int),
                ((iv::link_height(&self.left) as int) <= (iv::link_height(&self.right) as int) + 1
                    && (iv::link_height(&self.right) as int) <= (iv::link_height(&self.left) as int) + 1)
                    ==> iv::node_height(&*ret) == iv::node_height(&*self),
                iv::node_height(&*ret) <= 127,
        )
    )]
    fn balance(mut self: Box<Self>) -> Box<Self> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost input_link: Link = Some(self);
            let ghost old_left: Link = self.left;
            let ghost old_right: Link = self.right;
            let ghost old_start: usize = self.range.start;
            let ghost old_end: usize = self.range.end;
            let ghost old_height: nat = iv::node_height(&*self);
            let ghost old_count: nat = iv::node_count(&*self);
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost h_l: nat = iv::link_height(&old_left);
            let ghost h_r: nat = iv::link_height(&old_right);
            let ghost input_balanced: bool = h_l <= h_r + 1 && h_r <= h_l + 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(input_link == Some(self));
            assert forall|x: int| iv::link_covers(&input_link, x) <==> iv::node_covers(&*self, x) by {};
            assert(old_left == self.left);
            assert(old_right == self.right);
            assert(old_start == self.range.start);
            assert(old_end == self.range.end);
            assert(iv::node_ordered(&*self));
            assert(iv::link_ok(&old_left));
            assert(iv::link_ok(&old_right));
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_summary_ok(&old_left));
            assert(iv::link_summary_ok(&old_right));
            assert(iv::link_balanced(&old_left));
            assert(iv::link_balanced(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert(old_start < old_end);
            assert(iv::node_height(&*self) == old_height);
            assert(old_count == iv::node_count(&*self));
            assert(old_count == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
            assert(old_height == 1 + iv::max_nat(h_l, h_r));
            assert(iv::link_height(&old_left) == h_l);
            assert(iv::link_height(&old_right) == h_r);
            iv::lemma_height_bound_link(&old_left);
            iv::lemma_height_bound_link(&old_right);
            assert(h_l <= 127);
            assert(h_r <= 127);
            assert(old_height <= 128);
            assert(input_balanced == (
                (iv::link_height(&self.left) as int) <= (iv::link_height(&self.right) as int) + 1
                    && (iv::link_height(&self.right) as int) <= (iv::link_height(&self.left) as int) + 1
            ));
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound
                    && iv::link_points_below(&old_left, bound)
                    && iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound
                    && iv::link_points_above(&old_left, bound)
                    && iv::link_points_above(&old_right, bound)
            ) by {};
        }
        self.refresh();
        #[cfg(verus_only)]
        proof! {
            assert(iv::node_ordered(&*self));
            assert(iv::node_summary_ok(&*self));
            assert(iv::link_ordered(&self.left));
            assert(iv::link_ordered(&self.right));
            assert(iv::link_summary_ok(&self.left));
            assert(iv::link_summary_ok(&self.right));
            assert(iv::link_balanced(&self.left) == iv::link_balanced(&old_left));
            assert(iv::link_balanced(&self.right) == iv::link_balanced(&old_right));
            assert(iv::link_balanced(&self.left));
            assert(iv::link_balanced(&self.right));
            assert(iv::link_ok(&self.left));
            assert(iv::link_ok(&self.right));
            assert(self.left == old_left);
            assert(self.right == old_right);
            assert(iv::link_height(&self.left) == h_l);
            assert(iv::link_height(&self.right) == h_r);
            assert(iv::node_height(&*self) == old_height);
            assert(iv::node_balanced(&*self) == input_balanced);
            assert(iv::node_count(&*self) == old_count);
            assert forall|x: int| iv::node_covers(&*self, x) <==> iv::link_covers(&input_link, x) by {};
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound
                    && iv::link_points_below(&old_left, bound)
                    && iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound
                    && iv::link_points_above(&old_left, bound)
                    && iv::link_points_above(&old_right, bound)
            ) by {};
        }
        let difference = self.balance_factor();
        #[cfg(verus_only)]
        proof! {
            assert(iv::link_stored_height(&self.left) as nat == h_l);
            assert(iv::link_stored_height(&self.right) as nat == h_r);
            assert(difference as int == (h_l as int) - (h_r as int));
            assert(difference as int >= -2 && difference as int <= 2);
        }
        if difference > 1 {
            #[cfg(verus_only)]
            proof! {
                assert(difference as int == 2);
                assert((h_l as int) == (h_r as int) + 2);
                assert(!input_balanced);
                iv::lemma_height_positive_is_some(&self.left);
            }
            let left = self
                .left
                .take()
                .expect("left-heavy AVL node has a left child");
            #[cfg(verus_only)]
            proof! {
                assert(Some(left) == old_left);
                assert(iv::node_ordered(&*left));
                assert(iv::node_summary_ok(&*left));
                assert(iv::link_summary_ok(&left.left));
                assert(iv::link_summary_ok(&left.right));
                assert(iv::node_balanced(&*left));
                assert(iv::link_balanced(&left.left));
                assert(iv::link_balanced(&left.right));
                assert(iv::link_ordered(&left.left));
                assert(iv::link_ordered(&left.right));
            }
            #[cfg(verus_only)]
            proof_decl! {
                let ghost left_left: Link = left.left;
                let ghost left_right: Link = left.right;
                let ghost h_ll: nat = iv::link_left_height(&old_left);
                let ghost h_lr: nat = iv::link_right_height(&old_left);
                let ghost c_h: nat = iv::link_left_height(&left_right);
                let ghost d_h: nat = iv::link_right_height(&left_right);
            }
            #[cfg(verus_only)]
            proof! {
                assert(h_ll == iv::link_height(&left_left));
                assert(h_lr == iv::link_height(&left_right));
                assert(h_l == 1 + iv::max_nat(h_ll, h_lr));
                assert(iv::link_stored_height(&left.left) as nat == h_ll);
                assert(iv::link_stored_height(&left.right) as nat == h_lr);
            }
            let left_right_heavy = left.balance_factor() < 0;
            #[cfg(verus_only)]
            proof! {
                assert(left_right_heavy == (h_ll < h_lr));
            }
            if left_right_heavy {
                #[cfg(verus_only)]
                proof! {
                    assert(h_ll < h_lr);
                    assert(h_lr == h_ll + 1);
                    assert(h_ll == h_r);
                    assert(h_lr == h_r + 1);
                    assert(iv::link_is_some(&left_right));
                    assert(iv::link_is_some(&left.right));
                    assert(h_lr == 1 + iv::max_nat(c_h, d_h));
                    assert(c_h <= d_h + 1 && d_h <= c_h + 1);
                    assert(iv::max_nat(c_h, d_h) == h_r);
                    assert(c_h <= h_r && h_r <= c_h + 1);
                    assert(d_h <= h_r && h_r <= d_h + 1);
                    assert(iv::node_height(&*left) == h_l);
                    assert(iv::node_height(&*left) <= 200);
                    assert(iv::node_points_below(&*left, old_start as int));
                    assert forall|x: int| iv::node_covers(&*left, x) <==> iv::link_covers(&old_left, x) by {};
                    iv::lemma_node_points_below_coverage(&*left, old_start as int);
                    iv::lemma_link_points_below_coverage(&old_left, old_start as int);
                }
                let rotated = Self::rotate_left(left);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(&*rotated));
                    assert(iv::node_summary_ok(&*rotated));
                    assert forall|x: int| iv::link_covers(&Some(rotated), x) <==> iv::link_covers(&old_left, x) by {};
                    assert forall|x: int| iv::node_covers(&*rotated, x) <==> iv::link_covers(&old_left, x) by {};
                    iv::lemma_node_points_below_coverage(&*rotated, old_start as int);
                    assert(iv::node_points_below(&*rotated, old_start as int));
                    assert(h_ll <= c_h + 1 && c_h <= h_ll + 1);
                    assert(iv::link_balanced(&rotated.left));
                    assert(iv::link_right_balanced(&left_right));
                    assert(iv::link_balanced(&rotated.right));
                    assert(iv::link_height(&rotated.left) == 1 + iv::max_nat(h_ll, c_h));
                    assert(iv::link_height(&rotated.right) == d_h);
                    assert(iv::link_height(&rotated.left) == h_r + 1);
                    assert(iv::node_height(&*rotated) == h_r + 2);
                    assert(iv::node_height(&*rotated) == h_l);
                    assert(iv::node_count(&*rotated) == iv::link_count(&old_left));
                }
                self.left = Some(rotated);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_points_below(&self.left, old_start as int));
                    assert(iv::link_ordered(&self.left));
                    assert(iv::link_ordered(&self.right));
                    assert(iv::link_points_above(&self.right, old_end as int));
                    assert(iv::node_ordered(&*self));
                    assert(iv::link_summary_ok(&self.left));
                    assert(iv::link_summary_ok(&self.right));
                    assert(iv::link_is_some(&self.left));
                    assert(iv::link_height(&self.left) == h_l);
                    assert(iv::link_height(&self.right) == h_r);
                    assert(iv::node_height(&*self) == old_height);
                    assert(iv::node_height(&*self) <= 200);
                    assert(iv::link_left_height(&self.left) == h_r + 1);
                    assert(iv::link_right_height(&self.left) == d_h);
                    assert(iv::link_balanced(&self.right));
                    assert(iv::link_left_balanced(&self.left));
                    assert(iv::link_right_balanced(&self.left));
                    assert forall|x: int| iv::node_covers(&*self, x) <==> iv::link_covers(&input_link, x) by {
                        assert(iv::link_covers(&self.left, x) <==> iv::link_covers(&old_left, x));
                        assert(iv::link_covers(&self.right, x) <==> iv::link_covers(&old_right, x));
                    };
                    iv::lemma_balance_left_double(h_r, c_h, d_h);
                    assert(iv::rotation_right_balanced_result(&*self));
                    assert(iv::node_count(&*self) == old_count);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_rotation: Link = Some(self);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(before_rotation == Some(self));
                    assert forall|x: int| iv::link_covers(&before_rotation, x) <==> iv::link_covers(&input_link, x) by {};
                }
                let result = self.rotate_right();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::node_ordered(&*result));
                    assert(iv::node_balanced(&*result));
                    iv::lemma_height_bound_node(&*result);
                    assert(iv::node_height(&*result) <= old_height);
                    assert(iv::node_height(&*result) as int >= old_height as int - 1);
                    assert(iv::node_height(&*result) <= 127);
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&before_rotation, x) by {};
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_link, x) by {};
                    assert(iv::node_count(&*result) == old_count);
                }
                result
            } else {
                self.left = Some(left);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(&*self));
                    assert(iv::link_summary_ok(&self.left));
                    assert(iv::link_summary_ok(&self.right));
                    assert(iv::link_is_some(&self.left));
                    assert(iv::link_height(&self.left) == h_l);
                    assert(iv::link_height(&self.right) == h_r);
                    assert(iv::node_height(&*self) == old_height);
                    assert(iv::node_height(&*self) <= 200);
                    assert(h_ll >= h_lr);
                    assert(iv::link_balanced(&left.left));
                    assert(iv::link_balanced(&left.right));
                    assert(iv::link_balanced(&self.right));
                    assert(iv::link_left_height(&self.left) == h_ll);
                    assert(iv::link_right_height(&self.left) == h_lr);
                    assert(h_l == 1 + iv::max_nat(h_ll, h_lr));
                    assert forall|x: int| iv::node_covers(&*self, x) <==> iv::link_covers(&input_link, x) by {};
                    iv::lemma_balance_left_single(h_ll, h_lr, h_r);
                    assert(iv::rotation_right_balanced_result(&*self));
                    assert(iv::node_count(&*self) == old_count);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_rotation: Link = Some(self);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(before_rotation == Some(self));
                    assert forall|x: int| iv::link_covers(&before_rotation, x) <==> iv::link_covers(&input_link, x) by {};
                }
                let result = self.rotate_right();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::node_ordered(&*result));
                    assert(iv::node_balanced(&*result));
                    iv::lemma_height_bound_node(&*result);
                    assert(iv::node_height(&*result) <= old_height);
                    assert(iv::node_height(&*result) as int >= old_height as int - 1);
                    assert(iv::node_height(&*result) <= 127);
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&before_rotation, x) by {};
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_link, x) by {};
                    assert(iv::node_count(&*result) == old_count);
                }
                result
            }
        } else if difference < -1 {
            #[cfg(verus_only)]
            proof! {
                assert(difference as int == -2);
                assert((h_r as int) == (h_l as int) + 2);
                assert(!input_balanced);
                iv::lemma_height_positive_is_some(&self.right);
            }
            let right = self
                .right
                .take()
                .expect("right-heavy AVL node has a right child");
            #[cfg(verus_only)]
            proof! {
                assert(Some(right) == old_right);
                assert(iv::node_ordered(&*right));
                assert(iv::node_summary_ok(&*right));
                assert(iv::link_summary_ok(&right.left));
                assert(iv::link_summary_ok(&right.right));
                assert(iv::node_balanced(&*right));
                assert(iv::link_balanced(&right.left));
                assert(iv::link_balanced(&right.right));
                assert(iv::link_ordered(&right.left));
                assert(iv::link_ordered(&right.right));
            }
            #[cfg(verus_only)]
            proof_decl! {
                let ghost right_left: Link = right.left;
                let ghost right_right: Link = right.right;
                let ghost h_rl: nat = iv::link_left_height(&old_right);
                let ghost h_rr: nat = iv::link_right_height(&old_right);
                let ghost c_h: nat = iv::link_left_height(&right_left);
                let ghost d_h: nat = iv::link_right_height(&right_left);
            }
            #[cfg(verus_only)]
            proof! {
                assert(h_rl == iv::link_height(&right_left));
                assert(h_rr == iv::link_height(&right_right));
                assert(h_r == 1 + iv::max_nat(h_rl, h_rr));
                assert(iv::link_stored_height(&right.left) as nat == h_rl);
                assert(iv::link_stored_height(&right.right) as nat == h_rr);
            }
            let right_left_heavy = right.balance_factor() > 0;
            #[cfg(verus_only)]
            proof! {
                assert(right_left_heavy == (h_rl > h_rr));
            }
            if right_left_heavy {
                #[cfg(verus_only)]
                proof! {
                    assert(h_rl > h_rr);
                    assert(h_rl == h_rr + 1);
                    assert(h_rr == h_l);
                    assert(h_rl == h_l + 1);
                    assert(iv::link_is_some(&right_left));
                    assert(iv::link_is_some(&right.left));
                    assert(h_rl == 1 + iv::max_nat(c_h, d_h));
                    assert(c_h <= d_h + 1 && d_h <= c_h + 1);
                    assert(iv::max_nat(c_h, d_h) == h_l);
                    assert(c_h <= h_l && h_l <= c_h + 1);
                    assert(d_h <= h_l && h_l <= d_h + 1);
                    assert(iv::node_height(&*right) == h_r);
                    assert(iv::node_height(&*right) <= 200);
                    assert(iv::node_points_above(&*right, old_end as int));
                    assert forall|x: int| iv::node_covers(&*right, x) <==> iv::link_covers(&old_right, x) by {};
                    iv::lemma_node_points_above_coverage(&*right, old_end as int);
                    iv::lemma_link_points_above_coverage(&old_right, old_end as int);
                }
                let rotated = Self::rotate_right(right);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(&*rotated));
                    assert(iv::node_summary_ok(&*rotated));
                    assert forall|x: int| iv::link_covers(&Some(rotated), x) <==> iv::link_covers(&old_right, x) by {};
                    assert forall|x: int| iv::node_covers(&*rotated, x) <==> iv::link_covers(&old_right, x) by {};
                    iv::lemma_node_points_above_coverage(&*rotated, old_end as int);
                    assert(iv::node_points_above(&*rotated, old_end as int));
                    assert(d_h <= h_l + 1 && h_l <= d_h + 1);
                    assert(iv::link_right_balanced(&right_left));
                    assert(iv::link_balanced(&rotated.right));
                    assert(iv::link_left_balanced(&right_left));
                    assert(iv::link_balanced(&rotated.left));
                    assert(iv::link_height(&rotated.left) == c_h);
                    assert(iv::link_height(&rotated.right) == 1 + iv::max_nat(d_h, h_l));
                    assert(iv::link_height(&rotated.right) == h_l + 1);
                    assert(iv::node_height(&*rotated) == h_l + 2);
                    assert(iv::node_height(&*rotated) == h_r);
                    assert(iv::node_count(&*rotated) == iv::link_count(&old_right));
                }
                self.right = Some(rotated);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_points_above(&self.right, old_end as int));
                    assert(iv::link_ordered(&self.left));
                    assert(iv::link_ordered(&self.right));
                    assert(iv::link_points_below(&self.left, old_start as int));
                    assert(iv::node_ordered(&*self));
                    assert(iv::link_summary_ok(&self.left));
                    assert(iv::link_summary_ok(&self.right));
                    assert(iv::link_is_some(&self.right));
                    assert(iv::link_height(&self.left) == h_l);
                    assert(iv::link_height(&self.right) == h_r);
                    assert(iv::node_height(&*self) == old_height);
                    assert(iv::node_height(&*self) <= 200);
                    assert(iv::link_left_height(&self.right) == c_h);
                    assert(iv::link_right_height(&self.right) == h_l + 1);
                    assert(iv::link_balanced(&self.left));
                    assert(iv::link_left_balanced(&self.right));
                    assert(iv::link_right_balanced(&self.right));
                    assert forall|x: int| iv::node_covers(&*self, x) <==> iv::link_covers(&input_link, x) by {
                        assert(iv::link_covers(&self.left, x) <==> iv::link_covers(&old_left, x));
                        assert(iv::link_covers(&self.right, x) <==> iv::link_covers(&old_right, x));
                    };
                    iv::lemma_balance_right_double(h_l, c_h);
                    assert(iv::rotation_left_balanced_result(&*self));
                    assert(iv::node_count(&*self) == old_count);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_rotation: Link = Some(self);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(before_rotation == Some(self));
                    assert forall|x: int| iv::link_covers(&before_rotation, x) <==> iv::link_covers(&input_link, x) by {};
                }
                let result = self.rotate_left();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::node_ordered(&*result));
                    assert(iv::node_balanced(&*result));
                    iv::lemma_height_bound_node(&*result);
                    assert(iv::node_height(&*result) <= old_height);
                    assert(iv::node_height(&*result) as int >= old_height as int - 1);
                    assert(iv::node_height(&*result) <= 127);
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&before_rotation, x) by {};
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_link, x) by {};
                    assert(iv::node_count(&*result) == old_count);
                }
                result
            } else {
                self.right = Some(right);
                #[cfg(verus_only)]
                proof! {
                    assert(iv::node_ordered(&*self));
                    assert(iv::link_summary_ok(&self.left));
                    assert(iv::link_summary_ok(&self.right));
                    assert(iv::link_is_some(&self.right));
                    assert(iv::link_height(&self.left) == h_l);
                    assert(iv::link_height(&self.right) == h_r);
                    assert(iv::node_height(&*self) == old_height);
                    assert(iv::node_height(&*self) <= 200);
                    assert(h_rl <= h_rr);
                    assert(iv::link_balanced(&self.left));
                    assert(iv::link_balanced(&right.left));
                    assert(iv::link_balanced(&right.right));
                    assert(iv::link_left_height(&self.right) == h_rl);
                    assert(iv::link_right_height(&self.right) == h_rr);
                    assert(h_r == 1 + iv::max_nat(h_rl, h_rr));
                    assert forall|x: int| iv::node_covers(&*self, x) <==> iv::link_covers(&input_link, x) by {};
                    iv::lemma_balance_right_single(h_rl, h_rr, h_l);
                    assert(iv::rotation_left_balanced_result(&*self));
                    assert(iv::node_count(&*self) == old_count);
                }
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost before_rotation: Link = Some(self);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(before_rotation == Some(self));
                    assert forall|x: int| iv::link_covers(&before_rotation, x) <==> iv::link_covers(&input_link, x) by {};
                }
                let result = self.rotate_left();
                #[cfg(verus_only)]
                proof! {
                    assert(iv::link_ok(&Some(result)));
                    assert(iv::node_ordered(&*result));
                    assert(iv::node_balanced(&*result));
                    iv::lemma_height_bound_node(&*result);
                    assert(iv::node_height(&*result) <= old_height);
                    assert(iv::node_height(&*result) as int >= old_height as int - 1);
                    assert(iv::node_height(&*result) <= 127);
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&before_rotation, x) by {};
                    assert forall|x: int| iv::link_covers(&Some(result), x) <==> iv::link_covers(&input_link, x) by {};
                    assert(iv::node_count(&*result) == old_count);
                }
                result
            }
        } else {
            #[cfg(verus_only)]
            proof! {
                assert(input_balanced);
                assert(iv::node_ordered(&*self));
                assert(iv::node_summary_ok(&*self));
                assert(iv::link_ordered(&self.left));
                assert(iv::link_ordered(&self.right));
                assert(iv::link_summary_ok(&self.left));
                assert(iv::link_summary_ok(&self.right));
                assert(iv::link_balanced(&self.left));
                assert(iv::link_balanced(&self.right));
                assert(iv::node_balanced(&*self));
                assert(iv::link_ok(&Some(self)));
                assert(iv::link_height(&self.left) == h_l);
                assert(iv::link_height(&self.right) == h_r);
                assert(iv::node_height(&*self) == old_height);
                iv::lemma_height_bound_node(&*self);
                assert(iv::node_height(&*self) <= 127);
                assert(iv::node_count(&*self) == old_count);
                assert forall|x: int| iv::link_covers(&Some(self), x) <==> iv::link_covers(&input_link, x) by {};
            }
            self
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::node_ordered(&*self),
                iv::link_summary_ok(&self.left),
                iv::link_summary_ok(&self.right),
                iv::link_is_some(&self.right),
                iv::node_height(&*self) <= 200,
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::node_ordered(&*ret),
                iv::node_summary_ok(&*ret),
                iv::node_count(&*ret) == iv::node_count(&*self),
                forall|x: int| iv::link_covers(&Some(ret), x) <==> iv::node_covers(&*self, x),
                iv::node_height(&*ret) as int <= iv::node_height(&*self) as int + 1,
                iv::node_height(&*ret) as int + 1 >= iv::node_height(&*self) as int,
                iv::link_height(&ret.left) == 1 + iv::max_nat(iv::link_height(&self.left), iv::link_left_height(&self.right)),
                iv::link_height(&ret.right) == iv::link_right_height(&self.right),
                iv::rotation_left_balanced_result(&*self) ==> iv::node_balanced(&*ret),
                iv::rotation_left_balanced_result(&*self) ==> iv::node_height(&*ret) <= iv::node_height(&*self),
                (iv::link_balanced(&self.left)
                    && iv::link_left_balanced(&self.right)
                    && iv::link_height(&self.left) <= iv::link_left_height(&self.right) + 1
                    && iv::link_left_height(&self.right) <= iv::link_height(&self.left) + 1)
                    ==> iv::link_balanced(&ret.left),
                iv::link_right_balanced(&self.right) ==> iv::link_balanced(&ret.right),
        )
    )]
    fn rotate_left(mut self: Box<Self>) -> Box<Self> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost input_link: Link = Some(self);
            let ghost old_left: Link = self.left;
            let ghost old_right: Link = self.right;
            let ghost old_start: usize = self.range.start;
            let ghost old_end: usize = self.range.end;
            let ghost old_height: nat = iv::node_height(&*self);
            let ghost old_count: nat = iv::node_count(&*self);
            let ghost pre_balanced: bool = iv::rotation_left_balanced_result(&*self);
            let ghost pre_left_output_balanced: bool = iv::link_balanced(&self.left)
                && iv::link_left_balanced(&self.right)
                && iv::link_height(&self.left) <= iv::link_left_height(&self.right) + 1
                && iv::link_left_height(&self.right) <= iv::link_height(&self.left) + 1;
            let ghost pre_right_output_balanced: bool = iv::link_right_balanced(&self.right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(input_link == Some(self));
            assert forall|x: int| iv::link_covers(&input_link, x) <==> iv::node_covers(&*self, x) by {};
            assert(old_left == self.left);
            assert(old_right == self.right);
            assert(old_start == self.range.start);
            assert(old_end == self.range.end);
            assert(old_height == iv::node_height(&*self));
            assert(old_count == iv::node_count(&*self));
            assert(old_count == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
            assert(pre_balanced == iv::rotation_left_balanced_result(&*self));
            assert(iv::node_ordered(&*self));
            assert(old_start < old_end);
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_summary_ok(&old_left));
            assert(iv::link_summary_ok(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert(iv::link_is_some(&old_right));
            assert(old_height <= 200);
            assert(iv::link_height(&old_left) <= old_height - 1);
            assert(iv::link_height(&old_right) <= old_height - 1);
            assert forall|x: int| iv::node_covers(&*self, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::link_covers(&old_right, x)
            ) by {};
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&old_left, bound) &&
                    iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&old_left, bound) &&
                    iv::link_points_above(&old_right, bound)
            ) by {};
        }
        let mut pivot = self
            .right
            .take()
            .expect("left rotation requires a right child");
        #[cfg(verus_only)]
        proof! {
            assert(Some(pivot) == old_right);
            assert(iv::link_count(&old_right) == iv::node_count(&*pivot));
            assert(iv::node_ordered(&*pivot));
            assert(iv::link_summary_ok(&Some(pivot)));
            assert(iv::node_summary_ok(&*pivot));
            assert(iv::link_ordered(&pivot.left));
            assert(iv::link_ordered(&pivot.right));
            assert(iv::link_summary_ok(&pivot.left));
            assert(iv::link_summary_ok(&pivot.right));
            assert(iv::link_points_below(&pivot.left, pivot.range.start as int));
            assert(iv::link_points_above(&pivot.right, pivot.range.end as int));
            assert(iv::link_points_above(&pivot.left, old_end as int));
            assert(iv::link_points_above(&pivot.right, old_end as int));
            assert((pivot.range.start as int) > (old_end as int));
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost pivot_left: Link = pivot.left;
            let ghost pivot_right: Link = pivot.right;
            let ghost pivot_start: usize = pivot.range.start;
            let ghost pivot_end: usize = pivot.range.end;
            let ghost pre_l_h: nat = iv::link_height(&old_left);
            let ghost pre_a_h: nat = iv::link_height(&pivot_left);
            let ghost pre_b_h: nat = iv::link_height(&pivot_right);
            let ghost pre_r_h: nat = iv::link_height(&old_right);
            let ghost pre_l_bal: bool = iv::link_balanced(&old_left);
            let ghost pre_a_bal: bool = iv::link_balanced(&pivot_left);
            let ghost pre_b_bal: bool = iv::link_balanced(&pivot_right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(pivot_left == pivot.left);
            assert(pivot_right == pivot.right);
            assert(pivot_start == pivot.range.start);
            assert(pivot_end == pivot.range.end);
            assert(pre_r_h == iv::node_height(&*pivot));
            assert(pre_a_h == iv::link_height(&pivot_left));
            assert(pre_b_h == iv::link_height(&pivot_right));
            assert(pre_l_h == iv::link_height(&old_left));
            assert(iv::link_count(&old_right) == 1 + iv::link_count(&pivot_left) + iv::link_count(&pivot_right));
            assert(iv::link_ordered(&pivot_left));
            assert(iv::link_ordered(&pivot_right));
            assert(iv::link_points_below(&pivot_left, pivot_start as int));
            assert(iv::link_points_above(&pivot_right, pivot_end as int));
            assert(iv::link_points_above(&pivot_left, old_end as int));
            assert(iv::link_points_above(&pivot_right, old_end as int));
            assert forall|bound: int| iv::link_points_below(&old_right, bound) <==> (
                (pivot_end as int) < bound &&
                    iv::link_points_below(&pivot_left, bound) &&
                    iv::link_points_below(&pivot_right, bound)
            ) by {};
            assert forall|bound: int| iv::link_points_above(&old_right, bound) <==> (
                (pivot_start as int) > bound &&
                    iv::link_points_above(&pivot_left, bound) &&
                    iv::link_points_above(&pivot_right, bound)
            ) by {};
            assert forall|x: int| iv::link_covers(&old_right, x) <==> (
                iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x)
            ) by {};
            assert(pre_r_h == 1 + iv::max_nat(pre_a_h, pre_b_h));
            assert(pre_a_h < pre_r_h);
            assert(pre_b_h < pre_r_h);
            assert(pre_r_h <= old_height - 1);
            assert(old_height == 1 + iv::max_nat(pre_l_h, pre_r_h));
            assert(pre_l_h <= old_height - 1);
            assert(pre_a_h <= old_height - 2);
            assert(old_end < pivot_start as int);
            assert(old_start < old_end);
            if pre_right_output_balanced {
                assert(iv::link_balanced(&pivot_right));
            }
            assert(pre_balanced ==> pre_l_bal);
            assert(pre_balanced ==> pre_a_bal);
            assert(pre_balanced ==> pre_b_bal);
            assert(pre_balanced ==> pre_l_h <= pre_a_h + 1 && pre_a_h <= pre_l_h + 1);
            assert(pre_balanced ==> 1 + iv::max_nat(pre_l_h, pre_a_h) <= pre_b_h + 1);
            assert(pre_balanced ==> pre_b_h <= (1 + iv::max_nat(pre_l_h, pre_a_h)) + 1);
        }
        self.right = pivot.left.take();
        #[cfg(verus_only)]
        proof! {
            assert(self.right == pivot_left);
            assert(self.left == old_left);
            assert(self.range.start == old_start);
            assert(self.range.end == old_end);
            assert(iv::link_ordered(&self.left));
            assert(iv::link_ordered(&self.right));
            assert(iv::link_summary_ok(&self.left));
            assert(iv::link_summary_ok(&self.right));
            assert(iv::link_points_below(&self.left, old_start as int));
            assert(iv::link_points_above(&self.right, old_end as int));
            assert(iv::node_ordered(&*self));
            iv::lemma_points_below_weaken(&old_left, old_start as int, pivot_start as int);
            assert(iv::link_points_below(&pivot_left, pivot_start as int));
            assert(iv::node_points_below(&*self, pivot_start as int));
            assert(iv::node_height(&*self) == 1 + iv::max_nat(pre_l_h, pre_a_h));
            assert(iv::node_height(&*self) <= old_height);
            assert(iv::node_height(&*self) <= 202);
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&old_left, bound) &&
                    iv::link_points_below(&pivot_left, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&old_left, bound) &&
                    iv::link_points_above(&pivot_left, bound)
            ) by {};
        }
        self.refresh();
        #[cfg(verus_only)]
        proof! {
            assert(iv::node_ordered(&*self));
            assert(iv::node_summary_ok(&*self));
            assert(iv::link_height(&self.left) == pre_l_h);
            assert(iv::link_height(&self.right) == pre_a_h);
            assert(iv::node_height(&*self) == 1 + iv::max_nat(pre_l_h, pre_a_h));
            assert(iv::node_height(&*self) <= 200);
            assert(iv::link_balanced(&self.left) == pre_l_bal);
            assert(iv::link_balanced(&self.right) == pre_a_bal);
            assert(iv::node_balanced(&*self) == (
                pre_l_bal && pre_a_bal && pre_l_h <= pre_a_h + 1 && pre_a_h <= pre_l_h + 1
            ));
            assert forall|x: int| iv::node_covers(&*self, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::link_covers(&pivot_left, x)
            ) by {};
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&old_left, bound) &&
                    iv::link_points_below(&pivot_left, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&old_left, bound) &&
                    iv::link_points_above(&pivot_left, bound)
            ) by {};
            assert(iv::node_points_below(&*self, pivot_start as int));
            if pre_left_output_balanced {
                assert(pre_l_bal);
                assert(pre_a_bal);
                assert(pre_l_h <= pre_a_h + 1 && pre_a_h <= pre_l_h + 1);
                assert(iv::node_balanced(&*self));
            }
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost child_link: Link = Some(self);
        }
        #[cfg(verus_only)]
        proof! {
            assert(child_link == Some(self));
            if pre_left_output_balanced {
                assert(iv::link_balanced(&child_link));
            }
            assert forall|x: int| iv::link_covers(&child_link, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::link_covers(&pivot_left, x)
            ) by {};
        }
        pivot.left = Some(self);
        #[cfg(verus_only)]
        proof! {
            assert(pivot.left == child_link);
            assert(pivot.range.start == pivot_start);
            assert(pivot.range.end == pivot_end);
            assert(pivot.right == pivot_right);
            assert(iv::link_points_below(&pivot.left, pivot_start as int));
            assert(iv::link_points_above(&pivot.right, pivot_end as int));
            assert(iv::link_ordered(&pivot.left));
            assert(iv::link_ordered(&pivot.right));
            assert(iv::node_ordered(&*pivot));
            assert(iv::link_summary_ok(&pivot.left));
            assert(iv::link_summary_ok(&pivot.right));
            assert(iv::node_height(&*pivot) == 1 + iv::max_nat(1 + iv::max_nat(pre_l_h, pre_a_h), pre_b_h));
            assert(iv::node_height(&*pivot) <= 202);
            assert forall|x: int| iv::node_covers(&*pivot, x) <==> (
                iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x)
            ) by {
                assert(iv::link_covers(&pivot.left, x) <==> iv::link_covers(&child_link, x));
                assert(iv::link_covers(&pivot.left, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&old_left, x) ||
                        iv::link_covers(&pivot_left, x)
                ));
                assert(iv::link_covers(&pivot.right, x) <==> iv::link_covers(&pivot_right, x));
            };
            assert forall|bound: int| iv::node_points_below(&*pivot, bound) <==> (
                (pivot_end as int) < bound &&
                    (old_end as int) < bound &&
                    iv::link_points_below(&old_left, bound) &&
                    iv::link_points_below(&pivot_left, bound) &&
                    iv::link_points_below(&pivot_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*pivot, bound) <==> (
                (pivot_start as int) > bound &&
                    (old_start as int) > bound &&
                    iv::link_points_above(&old_left, bound) &&
                    iv::link_points_above(&pivot_left, bound) &&
                    iv::link_points_above(&pivot_right, bound)
            ) by {};
        }
        pivot.refresh();
        #[cfg(verus_only)]
        proof! {
            assert(iv::node_ordered(&*pivot));
            assert(iv::node_summary_ok(&*pivot));
            assert(iv::link_height(&pivot.left) == 1 + iv::max_nat(pre_l_h, pre_a_h));
            assert(iv::link_height(&pivot.right) == pre_b_h);
            assert(iv::node_height(&*pivot) == 1 + iv::max_nat(1 + iv::max_nat(pre_l_h, pre_a_h), pre_b_h));
            iv::lemma_rotate_left_height_range(pre_l_h, pre_a_h, pre_b_h);
            assert forall|x: int| iv::link_covers(&Some(pivot), x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x)
            ) by {
                assert(iv::node_covers(&*pivot, x) <==> (
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                        iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&old_left, x) ||
                        iv::link_covers(&pivot_left, x) ||
                        iv::link_covers(&pivot_right, x)
                ));
            };
            assert forall|x: int| iv::link_covers(&Some(pivot), x) <==> iv::link_covers(&input_link, x) by {
                assert(iv::link_covers(&input_link, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&old_left, x) ||
                        iv::link_covers(&old_right, x)
                ));
                assert(iv::link_covers(&old_right, x) <==> (
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                        iv::link_covers(&pivot_left, x) ||
                        iv::link_covers(&pivot_right, x)
                ));
            };
            if pre_balanced {
                assert(pre_l_bal && pre_a_bal && pre_b_bal);
                assert(pre_l_h <= pre_a_h + 1 && pre_a_h <= pre_l_h + 1);
                assert(1 + iv::max_nat(pre_l_h, pre_a_h) <= pre_b_h + 1);
                assert(pre_b_h <= (1 + iv::max_nat(pre_l_h, pre_a_h)) + 1);
                iv::lemma_rotate_left_balanced_height(pre_l_h, pre_a_h, pre_b_h);
                assert(iv::node_height(&*pivot) <= old_height);
                assert(iv::link_balanced(&pivot.left));
                assert(iv::link_balanced(&pivot.right));
                assert(iv::node_balanced(&*pivot));
            }
            if pre_left_output_balanced {
                assert(iv::link_balanced(&pivot.left));
            }
            if pre_right_output_balanced {
                assert(iv::link_balanced(&pivot.right));
            }
            assert(pivot.left == child_link);
            assert(pivot.right == pivot_right);
            assert(self.left == old_left);
            assert(self.right == pivot_left);
            assert(iv::link_count(&pivot.left) == iv::node_count(&*self));
            assert(iv::node_count(&*self) == 1 + iv::link_count(&old_left) + iv::link_count(&pivot_left));
            assert(iv::node_count(&*pivot) == 1 + iv::link_count(&pivot.left) + iv::link_count(&pivot.right));
            assert(iv::node_count(&*pivot) == old_count);
        }
        pivot
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::node_ordered(&*self),
                iv::link_summary_ok(&self.left),
                iv::link_summary_ok(&self.right),
                iv::link_is_some(&self.left),
                iv::node_height(&*self) <= 200,
            ensures
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::node_ordered(&*ret),
                iv::node_summary_ok(&*ret),
                iv::node_count(&*ret) == iv::node_count(&*self),
                forall|x: int| iv::link_covers(&Some(ret), x) <==> iv::node_covers(&*self, x),
                iv::node_height(&*ret) as int <= iv::node_height(&*self) as int + 1,
                iv::node_height(&*ret) as int + 1 >= iv::node_height(&*self) as int,
                iv::link_height(&ret.left) == iv::link_left_height(&self.left),
                iv::link_height(&ret.right) == 1 + iv::max_nat(iv::link_right_height(&self.left), iv::link_height(&self.right)),
                iv::rotation_right_balanced_result(&*self) ==> iv::node_balanced(&*ret),
                iv::rotation_right_balanced_result(&*self) ==> iv::node_height(&*ret) <= iv::node_height(&*self),
                (iv::link_right_balanced(&self.left)
                    && iv::link_balanced(&self.right)
                    && iv::link_right_height(&self.left) <= iv::link_height(&self.right) + 1
                    && iv::link_height(&self.right) <= iv::link_right_height(&self.left) + 1)
                    ==> iv::link_balanced(&ret.right),
                iv::link_left_balanced(&self.left) ==> iv::link_balanced(&ret.left),
        )
    )]
    fn rotate_right(mut self: Box<Self>) -> Box<Self> {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost input_link: Link = Some(self);
            let ghost old_left: Link = self.left;
            let ghost old_right: Link = self.right;
            let ghost old_start: usize = self.range.start;
            let ghost old_end: usize = self.range.end;
            let ghost old_height: nat = iv::node_height(&*self);
            let ghost old_count: nat = iv::node_count(&*self);
            let ghost pre_balanced: bool = iv::rotation_right_balanced_result(&*self);
            let ghost pre_right_output_balanced: bool = iv::link_right_balanced(&self.left)
                && iv::link_balanced(&self.right)
                && iv::link_right_height(&self.left) <= iv::link_height(&self.right) + 1
                && iv::link_height(&self.right) <= iv::link_right_height(&self.left) + 1;
            let ghost pre_left_output_balanced: bool = iv::link_left_balanced(&self.left);
        }
        #[cfg(verus_only)]
        proof! {
            assert(input_link == Some(self));
            assert forall|x: int| iv::link_covers(&input_link, x) <==> iv::node_covers(&*self, x) by {};
            assert(old_left == self.left);
            assert(old_right == self.right);
            assert(old_start == self.range.start);
            assert(old_end == self.range.end);
            assert(old_height == iv::node_height(&*self));
            assert(old_count == iv::node_count(&*self));
            assert(old_count == 1 + iv::link_count(&old_left) + iv::link_count(&old_right));
            assert(pre_balanced == iv::rotation_right_balanced_result(&*self));
            assert(iv::node_ordered(&*self));
            assert(old_start < old_end);
            assert(iv::link_ordered(&old_left));
            assert(iv::link_ordered(&old_right));
            assert(iv::link_summary_ok(&old_left));
            assert(iv::link_summary_ok(&old_right));
            assert(iv::link_points_below(&old_left, old_start as int));
            assert(iv::link_points_above(&old_right, old_end as int));
            assert(iv::link_is_some(&old_left));
            assert(old_height <= 200);
            assert(iv::link_height(&old_left) <= old_height - 1);
            assert(iv::link_height(&old_right) <= old_height - 1);
            assert forall|x: int| iv::node_covers(&*self, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::link_covers(&old_right, x)
            ) by {};
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&old_left, bound) &&
                    iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&old_left, bound) &&
                    iv::link_points_above(&old_right, bound)
            ) by {};
        }
        let mut pivot = self
            .left
            .take()
            .expect("right rotation requires a left child");
        #[cfg(verus_only)]
        proof! {
            assert(Some(pivot) == old_left);
            assert(iv::link_count(&old_left) == iv::node_count(&*pivot));
            assert(iv::node_ordered(&*pivot));
            assert(iv::link_summary_ok(&Some(pivot)));
            assert(iv::node_summary_ok(&*pivot));
            assert(iv::link_ordered(&pivot.left));
            assert(iv::link_ordered(&pivot.right));
            assert(iv::link_summary_ok(&pivot.left));
            assert(iv::link_summary_ok(&pivot.right));
            assert(iv::link_points_below(&pivot.left, pivot.range.start as int));
            assert(iv::link_points_above(&pivot.right, pivot.range.end as int));
            assert(iv::link_points_below(&pivot.right, old_start as int));
            assert(iv::link_points_below(&pivot.left, old_start as int));
            assert((pivot.range.end as int) < (old_start as int));
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost pivot_left: Link = pivot.left;
            let ghost pivot_right: Link = pivot.right;
            let ghost pivot_start: usize = pivot.range.start;
            let ghost pivot_end: usize = pivot.range.end;
            let ghost pre_a_h: nat = iv::link_height(&pivot_left);
            let ghost pre_b_h: nat = iv::link_height(&pivot_right);
            let ghost pre_l_h: nat = iv::link_height(&old_left);
            let ghost pre_r_h: nat = iv::link_height(&old_right);
            let ghost pre_a_bal: bool = iv::link_balanced(&pivot_left);
            let ghost pre_b_bal: bool = iv::link_balanced(&pivot_right);
            let ghost pre_r_bal: bool = iv::link_balanced(&old_right);
        }
        #[cfg(verus_only)]
        proof! {
            assert(pivot_left == pivot.left);
            assert(pivot_right == pivot.right);
            assert(pivot_start == pivot.range.start);
            assert(pivot_end == pivot.range.end);
            assert(pre_l_h == iv::node_height(&*pivot));
            assert(pre_a_h == iv::link_height(&pivot_left));
            assert(pre_b_h == iv::link_height(&pivot_right));
            assert(pre_r_h == iv::link_height(&old_right));
            assert(iv::link_count(&old_left) == 1 + iv::link_count(&pivot_left) + iv::link_count(&pivot_right));
            assert(iv::link_ordered(&pivot_left));
            assert(iv::link_ordered(&pivot_right));
            assert(iv::link_summary_ok(&pivot_left));
            assert(iv::link_summary_ok(&pivot_right));
            assert(iv::link_points_below(&pivot_left, pivot_start as int));
            assert(iv::link_points_above(&pivot_right, pivot_end as int));
            assert(iv::link_points_below(&pivot_right, old_start as int));
            assert(iv::link_points_below(&pivot_left, old_start as int));
            assert forall|bound: int| iv::link_points_below(&old_left, bound) <==> (
                (pivot_end as int) < bound &&
                    iv::link_points_below(&pivot_left, bound) &&
                    iv::link_points_below(&pivot_right, bound)
            ) by {};
            assert forall|bound: int| iv::link_points_above(&old_left, bound) <==> (
                (pivot_start as int) > bound &&
                    iv::link_points_above(&pivot_left, bound) &&
                    iv::link_points_above(&pivot_right, bound)
            ) by {};
            assert forall|x: int| iv::link_covers(&old_left, x) <==> (
                iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x)
            ) by {};
            assert(pre_l_h == 1 + iv::max_nat(pre_a_h, pre_b_h));
            assert(pre_a_h < pre_l_h);
            assert(pre_b_h < pre_l_h);
            assert(pre_l_h <= old_height - 1);
            assert(old_height == 1 + iv::max_nat(pre_l_h, pre_r_h));
            assert(pre_r_h <= old_height - 1);
            assert(pre_b_h <= old_height - 2);
            assert((pivot_end as int) < old_start as int);
            assert(old_start < old_end);
            if pre_left_output_balanced {
                assert(iv::link_balanced(&pivot_left));
            }
            assert(pre_balanced ==> pre_a_bal);
            assert(pre_balanced ==> pre_b_bal);
            assert(pre_balanced ==> pre_r_bal);
            assert(pre_balanced ==> pre_b_h <= pre_r_h + 1 && pre_r_h <= pre_b_h + 1);
            assert(pre_balanced ==> pre_a_h <= (1 + iv::max_nat(pre_b_h, pre_r_h)) + 1);
            assert(pre_balanced ==> (1 + iv::max_nat(pre_b_h, pre_r_h)) <= pre_a_h + 1);
        }
        self.left = pivot.right.take();
        #[cfg(verus_only)]
        proof! {
            assert(self.left == pivot_right);
            assert(self.right == old_right);
            assert(self.range.start == old_start);
            assert(self.range.end == old_end);
            assert(iv::link_ordered(&self.left));
            assert(iv::link_ordered(&self.right));
            assert(iv::link_summary_ok(&self.left));
            assert(iv::link_summary_ok(&self.right));
            assert(iv::link_points_below(&self.left, old_start as int));
            assert(iv::link_points_above(&self.right, old_end as int));
            assert(iv::node_ordered(&*self));
            iv::lemma_points_above_weaken(&old_right, old_end as int, pivot_end as int);
            assert(iv::link_points_above(&old_right, pivot_end as int));
            assert(iv::link_points_above(&pivot_right, pivot_end as int));
            assert(iv::node_points_above(&*self, pivot_end as int));
            assert(iv::node_height(&*self) == 1 + iv::max_nat(pre_b_h, pre_r_h));
            assert(iv::node_height(&*self) <= old_height);
            assert(iv::node_height(&*self) <= 202);
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&pivot_right, bound) &&
                    iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&pivot_right, bound) &&
                    iv::link_points_above(&old_right, bound)
            ) by {};
        }
        self.refresh();
        #[cfg(verus_only)]
        proof! {
            assert(iv::node_ordered(&*self));
            assert(iv::node_summary_ok(&*self));
            assert(iv::link_height(&self.left) == pre_b_h);
            assert(iv::link_height(&self.right) == pre_r_h);
            assert(iv::node_height(&*self) == 1 + iv::max_nat(pre_b_h, pre_r_h));
            assert(iv::node_height(&*self) <= 200);
            assert(iv::link_balanced(&self.left) == pre_b_bal);
            assert(iv::link_balanced(&self.right) == pre_r_bal);
            assert(iv::node_balanced(&*self) == (
                pre_b_bal && pre_r_bal && pre_b_h <= pre_r_h + 1 && pre_r_h <= pre_b_h + 1
            ));
            assert forall|x: int| iv::node_covers(&*self, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&pivot_right, x) ||
                    iv::link_covers(&old_right, x)
            ) by {};
            assert forall|bound: int| iv::node_points_below(&*self, bound) <==> (
                (old_end as int) < bound &&
                    iv::link_points_below(&pivot_right, bound) &&
                    iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*self, bound) <==> (
                (old_start as int) > bound &&
                    iv::link_points_above(&pivot_right, bound) &&
                    iv::link_points_above(&old_right, bound)
            ) by {};
            assert(iv::node_points_above(&*self, pivot_end as int));
            if pre_right_output_balanced {
                assert(pre_b_bal);
                assert(pre_r_bal);
                assert(pre_b_h <= pre_r_h + 1 && pre_r_h <= pre_b_h + 1);
                assert(iv::node_balanced(&*self));
            }
        }
        #[cfg(verus_only)]
        proof_decl! {
            let ghost child_link: Link = Some(self);
        }
        #[cfg(verus_only)]
        proof! {
            assert(child_link == Some(self));
            assert(iv::link_balanced(&child_link) == iv::node_balanced(&*self));
            if pre_right_output_balanced {
                assert(iv::link_balanced(&child_link));
            }
            assert forall|x: int| iv::link_covers(&child_link, x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&pivot_right, x) ||
                    iv::link_covers(&old_right, x)
            ) by {};
        }
        pivot.right = Some(self);
        #[cfg(verus_only)]
        proof! {
            assert(pivot.right == child_link);
            assert(pivot.left == pivot_left);
            assert(pivot.range.start == pivot_start);
            assert(pivot.range.end == pivot_end);
            assert(iv::link_points_below(&pivot.left, pivot_start as int));
            assert(iv::link_points_above(&pivot.right, pivot_end as int));
            assert(iv::link_ordered(&pivot.left));
            assert(iv::link_ordered(&pivot.right));
            assert(iv::node_ordered(&*pivot));
            assert(iv::link_summary_ok(&pivot.left));
            assert(iv::link_summary_ok(&pivot.right));
            assert(iv::node_height(&*pivot) == 1 + iv::max_nat(pre_a_h, 1 + iv::max_nat(pre_b_h, pre_r_h)));
            assert(iv::node_height(&*pivot) <= 202);
            assert forall|x: int| iv::node_covers(&*pivot, x) <==> (
                iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x) ||
                    iv::link_covers(&old_right, x)
            ) by {
                assert(iv::link_covers(&pivot.right, x) <==> iv::link_covers(&child_link, x));
                assert(iv::link_covers(&pivot.right, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&pivot_right, x) ||
                        iv::link_covers(&old_right, x)
                ));
                assert(iv::link_covers(&pivot.left, x) <==> iv::link_covers(&pivot_left, x));
            };
            assert forall|bound: int| iv::node_points_below(&*pivot, bound) <==> (
                (pivot_end as int) < bound &&
                    (old_end as int) < bound &&
                    iv::link_points_below(&pivot_left, bound) &&
                    iv::link_points_below(&pivot_right, bound) &&
                    iv::link_points_below(&old_right, bound)
            ) by {};
            assert forall|bound: int| iv::node_points_above(&*pivot, bound) <==> (
                (pivot_start as int) > bound &&
                    (old_start as int) > bound &&
                    iv::link_points_above(&pivot_left, bound) &&
                    iv::link_points_above(&pivot_right, bound) &&
                    iv::link_points_above(&old_right, bound)
            ) by {};
        }
        pivot.refresh();
        #[cfg(verus_only)]
        proof! {
            assert(iv::node_ordered(&*pivot));
            assert(iv::node_summary_ok(&*pivot));
            assert(iv::link_height(&pivot.left) == pre_a_h);
            assert(iv::link_height(&pivot.right) == 1 + iv::max_nat(pre_b_h, pre_r_h));
            assert(iv::node_height(&*pivot) == 1 + iv::max_nat(pre_a_h, 1 + iv::max_nat(pre_b_h, pre_r_h)));
            iv::lemma_rotate_right_height_range(pre_a_h, pre_b_h, pre_r_h);
            assert forall|x: int| iv::link_covers(&Some(pivot), x) <==> (
                iv::range_covers(old_start as int, old_end as int, x) ||
                    iv::link_covers(&old_left, x) ||
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                    iv::link_covers(&pivot_left, x) ||
                    iv::link_covers(&pivot_right, x) ||
                    iv::link_covers(&old_right, x)
            ) by {
                assert(iv::node_covers(&*pivot, x) <==> (
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                        iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&pivot_left, x) ||
                        iv::link_covers(&pivot_right, x) ||
                        iv::link_covers(&old_right, x)
                ));
            };
            assert forall|x: int| iv::link_covers(&Some(pivot), x) <==> iv::link_covers(&input_link, x) by {
                assert(iv::link_covers(&input_link, x) <==> (
                    iv::range_covers(old_start as int, old_end as int, x) ||
                        iv::link_covers(&old_left, x) ||
                        iv::link_covers(&old_right, x)
                ));
                assert(iv::link_covers(&old_left, x) <==> (
                    iv::range_covers(pivot_start as int, pivot_end as int, x) ||
                        iv::link_covers(&pivot_left, x) ||
                        iv::link_covers(&pivot_right, x)
                ));
            };
            if pre_balanced {
                assert(pre_a_bal && pre_b_bal && pre_r_bal);
                assert(pre_b_h <= pre_r_h + 1 && pre_r_h <= pre_b_h + 1);
                assert(pre_a_h <= (1 + iv::max_nat(pre_b_h, pre_r_h)) + 1);
                assert((1 + iv::max_nat(pre_b_h, pre_r_h)) <= pre_a_h + 1);
                iv::lemma_rotate_right_balanced_height(pre_a_h, pre_b_h, pre_r_h);
                assert(iv::node_height(&*pivot) <= old_height);
                assert(iv::link_balanced(&pivot.left));
                assert(iv::link_balanced(&pivot.right));
                assert(iv::node_balanced(&*pivot));
            }
            if pre_right_output_balanced {
                assert(iv::link_balanced(&pivot.right));
            }
            if pre_left_output_balanced {
                assert(iv::link_balanced(&pivot.left));
            }
            assert(pivot.right == child_link);
            assert(pivot.left == pivot_left);
            assert(self.left == pivot_right);
            assert(self.right == old_right);
            assert(iv::link_count(&pivot.right) == iv::node_count(&*self));
            assert(iv::node_count(&*self) == 1 + iv::link_count(&pivot_right) + iv::link_count(&old_right));
            assert(iv::node_count(&*pivot) == 1 + iv::link_count(&pivot.left) + iv::link_count(&pivot.right));
            assert(iv::node_count(&*pivot) == old_count);
        }
        pivot
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                iv::node_ordered(old(self)),
                iv::link_summary_ok(&old(self).left),
                iv::link_summary_ok(&old(self).right),
                iv::node_height(old(self)) <= 202,
            ensures
                final(self).range.start == old(self).range.start,
                final(self).range.end == old(self).range.end,
                final(self).left == old(self).left,
                final(self).right == old(self).right,
                #[verifier::proof_note("gap_tree_operations_preserve_order_balance_and_coverage")]
                iv::node_ordered(&*final(self)),
                iv::node_summary_ok(&*final(self)),
                iv::node_height(&*final(self)) == iv::node_height(old(self)),
                iv::node_max_length(&*final(self)) == iv::node_max_length(old(self)),
                iv::link_height(&final(self).left) == iv::link_height(&old(self).left),
                iv::link_height(&final(self).right) == iv::link_height(&old(self).right),
                iv::link_balanced(&final(self).left) == iv::link_balanced(&old(self).left),
                iv::link_balanced(&final(self).right) == iv::link_balanced(&old(self).right),
                iv::node_balanced(&*final(self)) == iv::node_balanced(old(self)),
                iv::node_count(&*final(self)) == iv::node_count(old(self)),
                forall|x: int| #[trigger] iv::node_covers(&*final(self), x) <==> iv::node_covers(old(self), x),
                forall|bound: int| #[trigger] iv::node_points_below(old(self), bound) <==> iv::node_points_below(&*final(self), bound),
                forall|bound: int| #[trigger] iv::node_points_above(old(self), bound) <==> iv::node_points_above(&*final(self), bound),
        )
    )]
    fn refresh(&mut self) {
        let left_height = Self::height(&self.left);
        let right_height = Self::height(&self.right);
        #[cfg(verus_only)]
        proof! {
            assert(left_height as nat == iv::link_height(&self.left));
            assert(right_height as nat == iv::link_height(&self.right));
            assert(left_height <= 201);
            assert(right_height <= 201);
        }
        let left_max = match &self.left {
            Some(node) => node.max_length,
            None => 0,
        };
        let right_max = match &self.right {
            Some(node) => node.max_length,
            None => 0,
        };
        self.height = 1 + left_height.max(right_height);
        self.max_length = (self.range.end - self.range.start)
            .max(left_max)
            .max(right_max);
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                ret as int == iv::link_stored_height(&self.left) as int
                    - iv::link_stored_height(&self.right) as int,
        )
    )]
    fn balance_factor(&self) -> i16 {
        i16::from(Self::height(&self.left)) - i16::from(Self::height(&self.right))
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                ret as nat == iv::link_stored_height(root),
        )
    )]
    fn height(root: &Link) -> u8 {
        match root {
            None => 0,
            Some(node) => node.height,
        }
    }

    #[cfg(test)]
    pub(super) fn check(root: &Link, bounds: Range<usize>) -> (u8, usize, usize) {
        let Some(node) = root else {
            return (0, 0, 0);
        };
        assert!(bounds.start <= node.range.start && node.range.end <= bounds.end);
        assert!(node.range.start < node.range.end);
        let (left_height, left_max, left_count) =
            Self::check(&node.left, bounds.start..node.range.start);
        let (right_height, right_max, right_count) =
            Self::check(&node.right, node.range.end..bounds.end);
        assert!(left_height.abs_diff(right_height) <= 1);
        assert_eq!(node.height, 1 + left_height.max(right_height));
        assert_eq!(
            node.max_length,
            (node.range.end - node.range.start)
                .max(left_max)
                .max(right_max)
        );
        (node.height, node.max_length, 1 + left_count + right_count)
    }
}
