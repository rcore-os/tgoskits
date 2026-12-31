//! Execution and successful output of the ordered range collector.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::verification::{
    ExtentTreeModel, child_range_spec, child_upper, clipped_runs, lemma_child_read_ok,
    model_child_depth, model_collect_children_prefix, model_collect_runs, model_index_child,
    model_index_entry, model_valid, node_entries_len, node_fuel, node_header_depth,
    node_matches_model, reads_children_of,
};
#[cfg(verus_only)]
use super::{ExtentNode, ExtentRun};
#[cfg(verus_only)]
use crate::{Ext4Result, disknode::Ext4ExtentIdx};

verus! {

/// The reader state and the entire output at a traversal boundary.
pub(crate) type CollectPosition<C> = (C, Seq<ExtentRun>);

pub(crate) type ChildRead<C> = (C, Ext4Result<ExtentNode>);

// Nonrecursive trigger for the two witnesses at a visited-child boundary.
pub(crate) open spec fn collect_step_state<C>(
    before_read: CollectPosition<C>,
    read_result: ChildRead<C>,
) -> (CollectPosition<C>, ChildRead<C>) {
    (before_read, read_result)
}

/// Complete execution from the given reader state and output, including the
/// unchanged output on a reversed query and the partial output on failure.
#[verifier::prophetic]
pub(crate) open spec fn node_collect_exec<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
    result: Ext4Result<()>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    decreases fuel, 1nat, 0nat,
{
    fuel == node_fuel(node) && if start_lbn > end_lbn {
        after == before && result == Ok(())
    } else {
        match node {
            ExtentNode::Leaf { entries, .. } => after.0 == before.0
                && after.1 == before.1 + clipped_runs(entries@, start_lbn, end_lbn)
                && result == Ok(()),
            ExtentNode::Index { entries, .. } => node_collect_children_exec(
                read, node, upper, entries@.len(), fuel, start_lbn, end_lbn, before, after, result,
            ),
        }
    }
}

/// Execution of the first `upto` index entries. A pruned child has no effect;
/// a failed prefix remains terminal regardless of the remaining entries.
#[verifier::prophetic]
pub(crate) open spec fn node_collect_children_exec<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    upto: nat,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
    result: Ext4Result<()>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    decreases fuel, 0nat, upto,
{
    fuel == node_fuel(node) && start_lbn <= end_lbn && match node {
        ExtentNode::Leaf { .. } => false,
        ExtentNode::Index { header, entries } => header.eh_depth > 0 && upto <= entries@.len()
            && if upto == 0 {
                before == after && result == Ok(())
            } else {
                let prev = (upto - 1) as nat;
                let (child_start, child_end) = child_range_spec(entries@, prev as int);
                if child_end < start_lbn || child_start > end_lbn {
                    node_collect_children_exec(
                        read, node, upper, prev, fuel, start_lbn, end_lbn, before, after, result,
                    )
                } else {
                    (result is Err && node_collect_children_exec(
                        read, node, upper, prev, fuel, start_lbn, end_lbn, before, after, result,
                    )) || (exists|mid: CollectPosition<C>, child_read: ChildRead<C>|
                        node_collect_children_exec(
                            read, node, upper, prev, fuel, start_lbn, end_lbn, before, mid, Ok(()),
                        ) && node_collect_child_exec(
                            read, node, upper, prev as int, fuel, start_lbn, end_lbn,
                            #[trigger] collect_step_state(mid, child_read), after, result,
                        ))
                }
            },
    }
}

/// A visited child is read with the current state. The exact returned error
/// stops the traversal, or the returned node continues with the whole output.
#[verifier::prophetic]
pub(crate) open spec fn node_collect_child_exec<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    k: int,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
    step: (CollectPosition<C>, ChildRead<C>),
    after: CollectPosition<C>,
    result: Ext4Result<()>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    decreases fuel, 0nat, 0nat,
{
    let (mid, child_read) = step;
    fuel > 0 && match node {
        ExtentNode::Leaf { .. } => false,
        ExtentNode::Index { header, entries } => {
            let depth = (header.eh_depth as int - 1) as u16;
            header.eh_depth > 0 && 0 <= k < entries@.len()
                && read.requires((mid.0, entries@[k], depth, child_upper(entries@, k, upper)))
                && read.ensures((mid.0, entries@[k], depth, child_upper(entries@, k, upper)), child_read)
                && match child_read.1 {
                    Ok(child) => node_header_depth(&child) == depth && node_collect_exec(
                        read, &child, child_upper(entries@, k, upper), (fuel - 1) as nat, start_lbn, end_lbn,
                        (child_read.0, mid.1), after, result,
                    ),
                    Err(err) => after == (child_read.0, mid.1) && result == Err(err),
                }
        },
    }
}

/// Compose one visited child with a successful prefix. Both a read error and
/// a recursive result are tied to the same incoming state and output.
pub(crate) proof fn lemma_collect_visited<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    k: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    mid: CollectPosition<C>,
    child_read: ChildRead<C>,
    after: CollectPosition<C>,
    result: Ext4Result<()>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_collect_children_exec(
            read, node, upper, k, node_fuel(node), start_lbn, end_lbn, before, mid, Ok(()),
        ),
        match node {
            ExtentNode::Index { header, entries } => {
                let depth = (header.eh_depth as int - 1) as u16;
                let (child_start, child_end) = child_range_spec(entries@, k as int);
                k < entries@.len() && child_start <= end_lbn && start_lbn <= child_end
                    && read.requires((mid.0, entries@[k as int], depth, child_upper(entries@, k as int, upper)))
                    && read.ensures((mid.0, entries@[k as int], depth, child_upper(entries@, k as int, upper)), child_read)
                    && match child_read.1 {
                        Ok(child) => node_header_depth(&child) == depth && node_collect_exec(
                            read, &child, child_upper(entries@, k as int, upper), node_fuel(&child), start_lbn, end_lbn,
                            (child_read.0, mid.1), after, result,
                        ),
                        Err(err) => after == (child_read.0, mid.1) && result == Err(err),
                    }
            },
            _ => false,
        },
    ensures
        node_collect_children_exec(
            read, node, upper, k + 1, node_fuel(node), start_lbn, end_lbn, before, after, result,
        ),
{
    let fuel = node_fuel(node);
    assert(node_collect_child_exec(
        read, node, upper, k as int, fuel, start_lbn, end_lbn,
        collect_step_state(mid, child_read), after, result,
    ));
    assert(exists|previous: CollectPosition<C>, child: ChildRead<C>|
        node_collect_children_exec(
            read, node, upper, k, fuel, start_lbn, end_lbn, before, previous, Ok(()),
        ) && node_collect_child_exec(
            read, node, upper, k as int, fuel, start_lbn, end_lbn,
            #[trigger] collect_step_state(previous, child), after, result,
        ));
}

/// An error ends the walk: extending the requested prefix does not cause
/// another read or change the error, output or returned state.
pub(crate) proof fn lemma_collect_children_error_prefix<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    from: nat,
    upto: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
    err: crate::error::Ext4Error,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        from <= upto <= node_entries_len(node),
        node_collect_children_exec(
            read, node, upper, from, node_fuel(node), start_lbn, end_lbn, before, after, Err(err),
        ),
    ensures
        node_collect_children_exec(
            read, node, upper, upto, node_fuel(node), start_lbn, end_lbn, before, after, Err(err),
        ),
    decreases upto - from,
{
    if from < upto {
        lemma_collect_children_error_prefix(
            read, node, upper, from, (upto - 1) as nat, start_lbn, end_lbn, before, after, err,
        );
    }
}

/// A failed visited prefix already determines the final result; no later
/// node is read and no further run can be appended.
pub(crate) proof fn lemma_collect_error<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    upto: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
    err: crate::error::Ext4Error,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_collect_children_exec(
            read, node, upper, upto, node_fuel(node), start_lbn, end_lbn, before, after, Err(err),
        ),
    ensures
        node_collect_exec(read, node, upper, node_fuel(node), start_lbn, end_lbn, before, after, Err(err)),
{
    lemma_collect_children_error_prefix(
        read, node, upper, upto, node_entries_len(node) as nat, start_lbn, end_lbn, before, after, err,
    );
}

/// The same composition covers a reversed interval (empty suffix) and an
/// ordinary traversal. In both cases the caller's original prefix survives.
pub(crate) proof fn lemma_collect_flat<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_collect_exec(read, node, upper, node_fuel(node), start_lbn, end_lbn, before, after, Ok(())),
    ensures
        forall|m: ExtentTreeModel|
            #[trigger] node_matches_model(node, m) && model_valid(m)
                && reads_children_of(read, m, node_fuel(node), upper)
                ==> after.1 == before.1 + super::coverage::model_flat_collect(
                    m, node_fuel(node), start_lbn, end_lbn,
                ),
{
    let fuel = node_fuel(node);
    assert forall|m: ExtentTreeModel|
        #[trigger] node_matches_model(node, m) && model_valid(m)
            && reads_children_of(read, m, fuel, upper)
            implies after.1 == before.1 + super::coverage::model_flat_collect(m, fuel, start_lbn, end_lbn)
    by {
        lemma_collect_model(read, node, upper, m, start_lbn, end_lbn, before, after);
        assert(super::verification::model_depth(m) + 1 == fuel);
        super::coverage::lemma_model_collect_flat(m, fuel, start_lbn, end_lbn);
    }
}
/// A successful traversal emits exactly the original full-tree model output.
pub(crate) proof fn lemma_collect_model<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    model: ExtentTreeModel,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_matches_model(node, model),
        model_valid(model),
        reads_children_of(read, model, node_fuel(node), upper),
        node_collect_exec(read, node, upper, node_fuel(node), start_lbn, end_lbn, before, after, Ok(())),
    ensures
        after.1 == before.1 + model_collect_runs(model, node_fuel(node), start_lbn, end_lbn),
    decreases node_fuel(node), 1nat, 0nat,
{
    if start_lbn > end_lbn {
        assert(before.1 + Seq::<ExtentRun>::empty() =~= before.1);
    } else if let ExtentNode::Index { entries, .. } = node {
        lemma_collect_children_model(read, node, upper, model, entries@.len(), start_lbn, end_lbn, before, after);
    }
}

/// The successful execution of a prefix emits its modeled runs in child order.
proof fn lemma_collect_children_model<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    model: ExtentTreeModel,
    upto: nat,
    start_lbn: u32,
    end_lbn: u32,
    before: CollectPosition<C>,
    after: CollectPosition<C>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_matches_model(node, model),
        model_valid(model),
        reads_children_of(read, model, node_fuel(node), upper),
        node_collect_children_exec(
            read, node, upper, upto, node_fuel(node), start_lbn, end_lbn, before, after, Ok(()),
        ),
    ensures
        after.1 == before.1 + model_collect_children_prefix(
            super::verification::model_index_entries(model),
            super::verification::model_index_children(model),
            upto, (node_fuel(node) - 1) as nat, start_lbn, end_lbn,
        ),
    decreases node_fuel(node), 0nat, upto,
{
    if upto == 0 {
        assert(before.1 + Seq::<ExtentRun>::empty() =~= before.1);
    } else if let ExtentNode::Index { header, entries } = node {
        let fuel = node_fuel(node);
        let k = (upto - 1) as nat;
        let (child_start, child_end) = child_range_spec(entries@, k as int);
        if child_end < start_lbn || child_start > end_lbn {
            lemma_collect_children_model(read, node, upper, model, k, start_lbn, end_lbn, before, after);
        } else {
            let (mid, child_read) = choose|mid: CollectPosition<C>, child_read: ChildRead<C>|
                node_collect_children_exec(
                    read, node, upper, k, fuel, start_lbn, end_lbn, before, mid, Ok(()),
                ) && node_collect_child_exec(
                    read, node, upper, k as int, fuel, start_lbn, end_lbn,
                    #[trigger] collect_step_state(mid, child_read), after, Ok(()),
                );
            assert(collect_step_state(mid, child_read) == (mid, child_read));
            lemma_collect_children_model(read, node, upper, model, k, start_lbn, end_lbn, before, mid);
            match child_read.1 {
                Ok(child) => {
                    let child_model = model_index_child(model, k as int);
                    assert(model_index_entry(model, k as int) == entries@[k as int]);
                    assert(model_child_depth(model) == (header.eh_depth as int - 1) as u16);
                    lemma_child_read_ok(read, model, k as int, fuel, upper, mid.0, child_read.0, child);
                    assert(node_fuel(&child) == (fuel - 1) as nat);
                    lemma_collect_model(read, &child, child_upper(entries@, k as int, upper),
                        child_model, start_lbn, end_lbn, (child_read.0, mid.1), after);
                    let prefix = model_collect_children_prefix(
                        super::verification::model_index_entries(model),
                        super::verification::model_index_children(model),
                        k, (fuel - 1) as nat, start_lbn, end_lbn,
                    );
                    let child_runs = model_collect_runs(child_model, (fuel - 1) as nat, start_lbn, end_lbn);
                    assert((before.1 + prefix) + child_runs =~= before.1 + (prefix + child_runs));
                },
                Err(_) => assert(false),
            }
        }
    }
}

} // verus!
