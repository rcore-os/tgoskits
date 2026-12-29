//! Reachability of the production lookup and collector with a fallible reader.

use alloc::vec::Vec;

use vstd::prelude::*;

use super::{
    ExtentBlockMapping, ExtentNode, ExtentRun, collect_verification as collect,
    parse::{
        child_upper_bound, collect_runs_in_node_model, map_block_from_node, validate_child_bounds,
    },
    verification as tree,
    verification_witnesses::{
        left_extents, left_model, right_extents, right_model, root_model, witness_header,
        witness_index,
    },
};
use crate::{
    bmalloc::AbsoluteBN,
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx},
    error::{Ext4Error, Ext4ErrorKind, Ext4Result},
    verification::{absolute_bn_raw, initialized_run_matches},
};

verus! {

// A pending error belongs to the right child only. A successful left read
// preserves it, and visiting the right child consumes it exactly once.
type State = Option<Ext4Error>;
type Reply = (State, Ext4Result<ExtentNode>);

spec fn reply_is(physical: u32, state: State, key: u32, reply: Reply) -> bool {
    if key == 2 {
        reply.0 == state && reply.1 is Ok
            && tree::node_matches_model(&reply.1->Ok_0, left_model(physical))
    } else if let Some(err) = state {
        reply == (None, Err(err))
    } else {
        reply.0 == state && reply.1 is Ok
            && tree::node_matches_model(&reply.1->Ok_0, right_model())
    }
}

fn header(depth: u16, count: u16) -> (h: Ext4ExtentHeader)
    ensures h == witness_header(depth, count),
{
    Ext4ExtentHeader {
        eh_magic: 0xF30A, eh_entries: count, eh_max: 2, eh_depth: depth, eh_generation: 0,
    }
}

/// At the last index, an ancestor's limit rejects the same leaf that fits
/// exactly when its exclusive end coincides with the limit.
pub(crate) fn witness_child_bounds() {
    let mut keys = Vec::new();
    keys.push(Ext4ExtentIdx { ei_block: 2, ei_leaf_lo: 2, ei_leaf_hi: 0, ei_unused: 0 });
    let inherited = child_upper_bound(&keys, 0, Some(7));
    assert(inherited == Some(7));
    let index = ExtentNode::Index { header: header(1, 1), entries: keys };
    assert(tree::node_ordered(&index));
    let bad_key = validate_child_bounds(&index, 2, Some(2));
    assert(bad_key is Err);
    let mut entries = Vec::new();
    let extent = Ext4Extent { ee_block: 2, ee_len: 6, ee_start_hi: 0, ee_start_lo: 30 };
    entries.push(extent);
    let leaf = ExtentNode::Leaf { header: header(0, 1), entries };
    assert(tree::node_ordered(&leaf));
    let fits = validate_child_bounds(&leaf, 2, Some(8));
    let crosses = validate_child_bounds(&leaf, 2, inherited);
    let wrong_key = validate_child_bounds(&leaf, 1, None);
    proof {
        tree::lemma_child_endpoints(&leaf, 2, Some(8));
        assert(fits == Ok(()));
        assert(!tree::leaf_extent_bounded(extent, Some(2), inherited));
        assert(crosses is Err);
        assert(wrong_key is Err);
    }
    let empty = ExtentNode::Leaf { header: header(0, 0), entries: Vec::new() };
    let detached = validate_child_bounds(&empty, 2, None);
    assert(detached is Err);
}

/// The two layouts use identical index keys but different left physical starts.
/// The same callback handles a pruned error and an error on the required path.
pub(crate) fn witness_reader_paths(shifted: bool) {
    let physical = if shifted { 31u32 } else { 30u32 };
    let mut keys = Vec::new();
    keys.push(Ext4ExtentIdx { ei_block: 2, ei_leaf_lo: 2, ei_leaf_hi: 0, ei_unused: 0 });
    keys.push(Ext4ExtentIdx { ei_block: 8, ei_leaf_lo: 3, ei_leaf_hi: 0, ei_unused: 0 });
    assert(keys@ =~= seq![witness_index(2, 2), witness_index(8, 3)]);
    let root = ExtentNode::Index { header: header(1, 2), entries: keys };
    let read = |state: State, idx: Ext4ExtentIdx, depth: u16, upper: Option<u32>| -> (reply: Reply)
        requires depth == 0,
            (idx.ei_block == 2 && upper == Some(8)) || (idx.ei_block == 8 && upper == None),
        ensures reply_is(physical, state, idx.ei_block, reply),
    {
        let mut entries = Vec::new();
        if idx.ei_block == 2 {
            entries.push(Ext4Extent { ee_block: 2, ee_len: 3, ee_start_hi: 0, ee_start_lo: physical });
            entries.push(Ext4Extent { ee_block: 6, ee_len: 0x8002, ee_start_hi: 0, ee_start_lo: 40 });
            assert(entries@ =~= left_extents(physical));
            (state, Ok(ExtentNode::Leaf { header: header(0, 2), entries }))
        } else if let Some(err) = state {
            (None, Err(err))
        } else {
            entries.push(Ext4Extent { ee_block: 8, ee_len: 2, ee_start_hi: 0, ee_start_lo: 50 });
            assert(entries@ =~= right_extents());
            (state, Ok(ExtentNode::Leaf { header: header(0, 1), entries }))
        }
    };
    let ghost model = root_model(physical);
    proof {
        assert(tree::node_matches_model(&root, model));
        reveal_with_fuel(tree::model_valid_at, 2);
        assert(tree::model_valid(left_model(physical)));
        assert(tree::model_valid(right_model()));
        assert(tree::model_valid(model));
        assert(tree::reads_children_of(&read, left_model(physical), 1, Some(8)));
        assert(tree::reads_children_of(&read, right_model(), 1, None));
        assert(tree::reads_children_of(&read, model, tree::node_fuel(&root), None));
    }
    let err = Ext4Error::new(Ext4ErrorKind::Io);
    let (left_state, hit) = map_block_from_node(&root, 3, Some(err), &read);
    let (_, hole) = map_block_from_node(&root, 5, None, &read);
    let (_, unwritten) = map_block_from_node(&root, 7, None, &read);
    let (_, right) = map_block_from_node(&root, 8, None, &read);
    let (right_state, failed) = map_block_from_node(&root, 8, Some(err), &read);
    proof {
        reveal_with_fuel(tree::node_find_exec, 2);
        assert(left_state == Some(err));
        assert(match hit {
            Ok(ExtentBlockMapping::Initialized(block)) => absolute_bn_raw(block) == physical + 1,
            _ => false,
        });
        assert(hole == Ok(ExtentBlockMapping::Hole));
        assert(match unwritten {
            Ok(ExtentBlockMapping::Unwritten(block)) => absolute_bn_raw(block) == 41,
            _ => false,
        });
        assert(match right {
            Ok(ExtentBlockMapping::Initialized(block)) => absolute_bn_raw(block) == 50,
            _ => false,
        });
        assert(right_state == None && failed == Err(err));
    }

    let expected = ExtentRun {
        logical_start: 3, physical_start: AbsoluteBN::from_raw(physical as u64 + 1), len: 2,
    };
    let last = ExtentRun { logical_start: 8, physical_start: AbsoluteBN::from_raw(50), len: 1 };
    let mut both = Vec::new();
    let (_, complete) = collect_runs_in_node_model(&root, None, 3, 8, None, &mut both, &read);
    let mut pruned = Vec::new();
    let (pending, clipped) = collect_runs_in_node_model(&root, None, 3, 4, Some(err), &mut pruned, &read);
    let mut prefix = Vec::new();
    let (consumed, stopped) = collect_runs_in_node_model(&root, None, 3, 8, Some(err), &mut prefix, &read);
    proof {
        assert(initialized_run_matches(left_extents(physical)[0], 3, 4, expected));
        tree::lemma_clipped_run_value_some(left_extents(physical)[0], 3, 4, expected);
        tree::lemma_clipped_run_value_some(left_extents(physical)[0], 3, 8, expected);
        tree::lemma_clipped_run_value_some(right_extents()[0], 3, 8, last);
        tree::lemma_clipped_run_value_none_from_result(left_extents(physical)[1], 3, 4);
        tree::lemma_clipped_run_value_none_from_result(left_extents(physical)[1], 3, 8);
        reveal_with_fuel(tree::clipped_runs_prefix, 3);
        reveal_with_fuel(collect::node_collect_exec, 6);
        reveal_with_fuel(collect::node_collect_children_exec, 6);
        reveal_with_fuel(collect::node_collect_child_exec, 6);
        assert(complete == Ok(()) && both@ =~= seq![expected, last]);
        assert(pending == Some(err) && clipped == Ok(()));
        assert(pruned@ =~= seq![expected]);
        assert(consumed == None && stopped == Err(err));
        assert(prefix@ =~= seq![expected]);
    }
}

} // verus!
