//! Verus specifications for extent-tree node parsing.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::{ExtentBlockMapping, ExtentNode, ExtentRun, coverage};
#[cfg(verus_only)]
use crate::Ext4Result;
#[cfg(verus_only)]
use crate::disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx};
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};

verus! {

/// Recursive abstract view of a complete extent tree.
#[cfg(verus_only)]
pub enum ExtentTreeModel {
    /// Leaf node with its decoded entries.
    Leaf {
        /// On-disk extent-tree header.
        header: Ext4ExtentHeader,
        /// Leaf extents.
        extents: Seq<Ext4Extent>,
    },
    /// Internal node with its decoded child indices and child models.
    Index {
        /// On-disk extent-tree header.
        header: Ext4ExtentHeader,
        /// Index entries.
        entries: Seq<Ext4ExtentIdx>,
        /// Child models aligned with `entries`.
        children: Seq<ExtentTreeModel>,
    },
}

pub open spec fn dummy_extent_header() -> Ext4ExtentHeader {
    Ext4ExtentHeader {
        eh_magic: 0,
        eh_entries: 0,
        eh_max: 0,
        eh_depth: 0,
        eh_generation: 0,
    }
}

pub open spec fn dummy_extent_index() -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: 0,
        ei_leaf_lo: 0,
        ei_leaf_hi: 0,
        ei_unused: 0,
    }
}

/// Local agreement between a parsed node and its abstract model.
pub open spec fn node_matches_model(node: &ExtentNode, model: ExtentTreeModel) -> bool {
    match (node, model) {
        (
            ExtentNode::Leaf { header, entries },
            ExtentTreeModel::Leaf { header: model_header, extents: model_entries },
        ) => header == model_header && entries@ == model_entries,
        (
            ExtentNode::Index { header, entries },
            ExtentTreeModel::Index { header: model_header, entries: model_entries, children },
        ) => header == model_header && entries@ == model_entries
            && children.len() == entries@.len(),
        _ => false,
    }
}

pub open spec fn node_header_depth(node: &ExtentNode) -> u16 {
    match node {
        ExtentNode::Leaf { header, .. } => header.eh_depth,
        ExtentNode::Index { header, .. } => header.eh_depth,
    }
}

/// Recursion fuel of one node: its depth plus the node itself.
pub open spec fn node_fuel(node: &ExtentNode) -> nat {
    node_header_depth(node) as nat + 1
}

pub open spec fn model_header(model: ExtentTreeModel) -> Ext4ExtentHeader {
    match model {
        ExtentTreeModel::Leaf { header, .. } => header,
        ExtentTreeModel::Index { header, .. } => header,
    }
}

pub open spec fn model_depth(model: ExtentTreeModel) -> nat {
    model_header(model).eh_depth as nat
}

pub open spec fn model_index_entries(model: ExtentTreeModel) -> Seq<Ext4ExtentIdx> {
    match model {
        ExtentTreeModel::Index { entries, .. } => entries,
        ExtentTreeModel::Leaf { .. } => Seq::empty(),
    }
}

pub open spec fn model_index_children(model: ExtentTreeModel) -> Seq<ExtentTreeModel> {
    match model {
        ExtentTreeModel::Index { children, .. } => children,
        ExtentTreeModel::Leaf { .. } => Seq::empty(),
    }
}

pub open spec fn model_index_entry(model: ExtentTreeModel, i: int) -> Ext4ExtentIdx {
    let entries = model_index_entries(model);
    if 0 <= i < entries.len() {
        entries[i]
    } else {
        dummy_extent_index()
    }
}

pub open spec fn model_index_child(model: ExtentTreeModel, i: int) -> ExtentTreeModel {
    let children = model_index_children(model);
    if 0 <= i < children.len() {
        children[i]
    } else {
        ExtentTreeModel::Leaf {
            header: dummy_extent_header(),
            extents: Seq::empty(),
        }
    }
}

pub open spec fn model_index_depth(model: ExtentTreeModel) -> u16 {
    model_header(model).eh_depth
}

/// Depth passed to the reader for the children of an index node model.
pub open spec fn model_child_depth(model: ExtentTreeModel) -> u16 {
    let depth = model_index_depth(model);
    if depth > 0 {
        (depth as int - 1) as u16
    } else {
        0u16
    }
}

pub open spec fn leaf_extent_bounded(
    ext: Ext4Extent,
    lower: Option<u32>,
    upper: Option<u32>,
) -> bool {
    (match lower {
        Some(bound) => ext.ee_block >= bound,
        None => true,
    }) && (match upper {
        Some(bound) => crate::verification::extent_logical_end(ext) <= bound as int,
        None => true,
    })
}

/// The exclusive sibling or ancestor limit is independent of the query.
pub open spec fn child_upper(
    entries: Seq<Ext4ExtentIdx>,
    i: int,
    inherited: Option<u32>,
) -> Option<u32> {
    if 0 <= i && i + 1 < entries.len() { Some(entries[i + 1].ei_block) } else { inherited }
}

pub(crate) open spec fn node_ordered(node: &ExtentNode) -> bool {
    match node {
        ExtentNode::Leaf { entries, .. } =>
            crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
        ExtentNode::Index { entries, .. } =>
            crate::verification::index_entries_strictly_increasing(entries@),
    }
}

/// Local parent-link invariant. It says nothing about unread descendants.
pub(crate) open spec fn child_inside(node: &ExtentNode, lower: u32, upper: Option<u32>) -> bool {
    match node {
        ExtentNode::Leaf { entries, .. } =>
            entries@.len() > 0 && entries@[0].ee_block == lower
                && forall|i: int| 0 <= i < entries@.len() ==>
                    #[trigger] leaf_extent_bounded(entries@[i], Some(lower), upper),
        ExtentNode::Index { entries, .. } =>
            entries@.len() > 0 && entries@[0].ei_block == lower
                && forall|i: int| 0 <= i < entries@.len() ==>
                    lower <= #[trigger] entries@[i].ei_block
                        && (upper is Some ==> entries@[i].ei_block < upper->0),
    }
}

pub(crate) proof fn lemma_child_endpoints(node: &ExtentNode, lower: u32, upper: Option<u32>)
    requires
        node_ordered(node),
        match node {
            ExtentNode::Leaf { entries, .. } =>
                entries@.len() > 0 && entries@[0].ee_block == lower
                    && (upper is Some ==> crate::verification::extent_logical_end(
                        entries@[entries@.len() - 1],
                    ) <= upper->0 as int),
            ExtentNode::Index { entries, .. } =>
                entries@.len() > 0 && entries@[0].ei_block == lower
                    && (upper is Some ==> entries@[entries@.len() - 1].ei_block < upper->0),
        },
    ensures
        child_inside(node, lower, upper),
{
    match node {
        ExtentNode::Leaf { entries, .. } => {
            let last = entries@.len() - 1;
            assert(crate::verification::leaf_entry_valid(entries@[0]));
            assert(crate::verification::leaf_entry_valid(entries@[last]));
            assert forall|i: int| 0 <= i < entries@.len() implies
                #[trigger] leaf_extent_bounded(entries@[i], Some(lower), upper) by {
                assert(crate::verification::leaf_entry_valid(entries@[i]));
                if i > 0 {
                    assert(crate::verification::extent_logical_end(entries@[0])
                        <= entries@[i].ee_block);
                }
                if i < last {
                    assert(crate::verification::extent_logical_end(entries@[i])
                        <= entries@[last].ee_block);
                }
            }
        },
        ExtentNode::Index { entries, .. } => {
            let last = entries@.len() - 1;
            assert forall|i: int| 0 <= i < entries@.len() implies
                lower <= #[trigger] entries@[i].ei_block
                    && (upper is Some ==> entries@[i].ei_block < upper->0) by {
                if i > 0 { assert(entries@[0].ei_block < entries@[i].ei_block); }
                if i < last { assert(entries@[i].ei_block < entries@[last].ei_block); }
            }
        },
    }
}

pub open spec fn model_valid_at(
    model: ExtentTreeModel,
    fuel: nat,
    lower: Option<u32>,
    upper: Option<u32>,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        false
    } else {
        match model {
            ExtentTreeModel::Leaf { header, extents } => {
                header.eh_depth == 0
                    && header.eh_depth as nat + 1 == fuel
                    && crate::verification::leaf_entries_ordered_nonoverlapping(extents)
                    && match lower {
                        Some(bound) => extents.len() > 0 && extents[0].ee_block == bound,
                        None => true,
                    }
                    && forall|i: int|
                        0 <= i < extents.len() ==> #[trigger] leaf_extent_bounded(
                            extents[i],
                            lower,
                            upper,
                        )
            }
            ExtentTreeModel::Index { header, entries, children } => {
                header.eh_depth > 0
                    && header.eh_depth as nat + 1 == fuel
                    && 0 < entries.len()
                    && entries.len() == children.len()
                    && crate::verification::index_entries_strictly_increasing(entries)
                    && match lower {
                        Some(bound) => entries[0].ei_block == bound,
                        None => true,
                    }
                    && forall|i: int|
                        0 <= i < children.len() ==> model_valid_at(
                            children[i],
                            (fuel - 1) as nat,
                            Some(entries[i].ei_block),
                            child_upper(entries, i, upper),
                        )
            }
        }
    }
}

pub open spec fn model_valid(model: ExtentTreeModel) -> bool {
    model_valid_at(model, model_depth(model) + 1, None, None)
}

/// Search result predicted only for successful leaf/index outcomes.
pub(crate) open spec fn model_find_ok(
    model: ExtentTreeModel,
    fuel: nat,
    lblock: u32,
    opt: Option<Ext4Extent>,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        false
    } else {
        match model {
            ExtentTreeModel::Leaf { extents, .. } => match opt {
                Some(ext) => exists|i: int|
                    0 <= i < extents.len() && extents[i] == ext
                        && crate::verification::extent_maps_block(ext, lblock)
                        && crate::verification::extent_end_representable(ext)
                        && (forall|j: int|
                            0 <= j < i ==> crate::verification::extent_end_representable(
                                extents[j],
                            ) && !crate::verification::extent_maps_block(extents[j], lblock)),
                None => forall|j: int|
                    0 <= j < extents.len() ==> crate::verification::extent_end_representable(
                        extents[j],
                    ) && !crate::verification::extent_maps_block(extents[j], lblock),
            },
            ExtentTreeModel::Index { entries, children, .. } => exists|chosen: int|
                crate::verification::selected_child_index(entries, lblock, chosen)
                    && 0 <= chosen < children.len()
                    && model_find_ok(children[chosen], (fuel - 1) as nat, lblock, opt),
        }
    }
}

/// A successful read at the exact inherited bound agrees with a stable tree.
/// The local production check proves `child_inside`, not consistency across
/// I/O or validity of unread subtrees. Those remain model premises. Any read
/// may fail, including a failed parent-link or device check.
#[verifier::prophetic]
pub open spec fn reads_children_of<C, F>(
    read: &F,
    model: ExtentTreeModel,
    fuel: nat,
    upper: Option<u32>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    decreases fuel,
{
    fuel > 0 && forall|i: int|
        0 <= i < model_index_children(model).len() ==> (
            #[trigger] model_index_child(model, i) == model_index_children(model)[i]
                && (forall|c: C| #[trigger] read.requires((
                    c,
                    model_index_entry(model, i),
                    model_child_depth(model),
                    child_upper(model_index_entries(model), i, upper),
                )))
                && (forall|c: C, c2: C, child_res: Ext4Result<ExtentNode>|
                    #[trigger] read.ensures((
                        c,
                        model_index_entry(model, i),
                        model_child_depth(model),
                        child_upper(model_index_entries(model), i, upper),
                    ), (c2, child_res)) ==> match child_res {
                        Ok(child) => node_matches_model(&child, model_index_child(model, i))
                            && model_valid(model_index_child(model, i))
                            && node_header_depth(&child) == model_child_depth(model)
                            && reads_children_of(
                                read,
                                model_index_child(model, i),
                                (fuel - 1) as nat,
                                child_upper(model_index_entries(model), i, upper),
                            ),
                        Err(_) => true,
                    })
        )
}

/// A tree-compatible reader accepts any state for a modelled child.
pub proof fn lemma_child_read_requires<C, F>(
    read: &F,
    model: ExtentTreeModel,
    i: int,
    fuel: nat,
    upper: Option<u32>,
    c: C,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        reads_children_of(read, model, fuel, upper),
        0 <= i < model_index_entries(model).len(),
        0 <= i < model_index_children(model).len(),
    ensures
        read.requires((c, model_index_entry(model, i), model_child_depth(model),
            child_upper(model_index_entries(model), i, upper))),
{
    assert(model_index_child(model, i) == model_index_children(model)[i]);
}

/// A successful read of a modelled child yields that child model.
pub proof fn lemma_child_read_ok<C, F>(
    read: &F,
    model: ExtentTreeModel,
    i: int,
    fuel: nat,
    upper: Option<u32>,
    c: C,
    c2: C,
    child: ExtentNode,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        reads_children_of(read, model, fuel, upper),
        0 <= i < model_index_entries(model).len(),
        0 <= i < model_index_children(model).len(),
        read.ensures(
            (c, model_index_entry(model, i), model_child_depth(model),
                child_upper(model_index_entries(model), i, upper)),
            (c2, crate::Ext4Result::Ok(child)),
        ),
    ensures
        node_matches_model(&child, model_index_child(model, i)),
        model_valid(model_index_child(model, i)),
        node_header_depth(&child) == model_child_depth(model),
        reads_children_of(read, model_index_child(model, i), (fuel - 1) as nat,
            child_upper(model_index_entries(model), i, upper)),
{
    assert(model_index_child(model, i) == model_index_children(model)[i]);
}

/// Execution relation of one recursive lookup over the real node tree: it
/// pins the selected child, the actual reader call, the returned error value
/// and the state threading, and requires an exact leaf result.
#[verifier::prophetic]
pub(crate) open spec fn node_find_exec<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    fuel: nat,
    lblock: u32,
    state_in: C,
    state_out: C,
    result: Ext4Result<Option<Ext4Extent>>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    decreases fuel,
{
    fuel > 0 && match node {
        ExtentNode::Leaf { entries, .. } => state_out == state_in
            && crate::verification::find_in_leaf_result(entries@, lblock, result),
        ExtentNode::Index { header, entries } => exists|chosen: usize, state1: C, child_res: Ext4Result<
            ExtentNode,
        >|
            header.eh_depth > 0
                && crate::verification::select_child_index_result(entries@, lblock, chosen)
                && read.requires((
                    state_in,
                    entries@[chosen as int],
                    (header.eh_depth as int - 1) as u16,
                    child_upper(entries@, chosen as int, upper),
                ))
                && #[trigger] read.ensures(
                    (
                        state_in,
                        entries@[chosen as int],
                        (header.eh_depth as int - 1) as u16,
                        child_upper(entries@, chosen as int, upper),
                    ),
                    (state1, child_res),
                )
                && match child_res {
                    Ok(child) => node_header_depth(&child) == (header.eh_depth as int - 1) as u16
                        && node_find_exec(
                            read,
                            &child,
                            child_upper(entries@, chosen as int, upper),
                            (fuel - 1) as nat,
                            lblock,
                            state1,
                            state_out,
                            result,
                        ),
                    Err(err) => state_out == state1 && result == crate::Ext4Result::Err(err),
                },
    }
}

/// Induction on the actual successful reads, not on a second lookup algorithm.
pub(crate) proof fn lemma_find_model<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    model: ExtentTreeModel,
    lblock: u32,
    before: C,
    after: C,
    found: Option<Ext4Extent>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_matches_model(node, model),
        model_valid(model),
        reads_children_of(read, model, node_fuel(node), upper),
        node_find_exec(read, node, upper, node_fuel(node), lblock, before, after, Ok(found)),
    ensures
        model_find_ok(model, node_fuel(node), lblock, found),
    decreases node_fuel(node),
{
    let fuel = node_fuel(node);
    match node {
        ExtentNode::Leaf { entries, .. } => {
            assert(crate::verification::find_in_leaf_result(entries@, lblock, Ok(found)));
        },
        ExtentNode::Index { header, entries } => {
            let depth = (header.eh_depth as int - 1) as u16;
            let (idx, mid, res) = choose|idx: usize, mid: C, res: Ext4Result<ExtentNode>|
                crate::verification::select_child_index_result(entries@, lblock, idx)
                    && #[trigger] read.ensures(
                        (before, entries@[idx as int], depth, child_upper(entries@, idx as int, upper)),
                        (mid, res),
                    )
                    && match res {
                        Ok(child) => node_header_depth(&child) == depth
                            && node_find_exec(read, &child, child_upper(entries@, idx as int, upper),
                                (fuel - 1) as nat, lblock, mid, after, Ok(found)),
                        Err(_) => false,
                    };
            if let Ok(child) = res {
                let i = idx as int;
                assert(model_index_entry(model, i) == entries@[i]);
                assert(model_child_depth(model) == depth);
                lemma_child_read_ok(read, model, i, fuel, upper, before, mid, child);
                assert(node_fuel(&child) == (fuel - 1) as nat);
                lemma_find_model(read, &child, child_upper(entries@, i, upper),
                    model_index_child(model, i), lblock, mid, after, found);
                assert(model_find_ok(model_index_children(model)[i], (fuel - 1) as nat, lblock, found));
            }
        },
    }
}

pub(crate) proof fn lemma_lookup_success<C, F>(
    read: &F,
    node: &ExtentNode,
    upper: Option<u32>,
    lblock: u32,
    before: C,
    after: C,
    found: Option<Ext4Extent>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_find_exec(read, node, upper, node_fuel(node), lblock, before, after, Ok(found)),
    ensures
        forall|m: ExtentTreeModel|
            #[trigger] node_matches_model(node, m) && model_valid(m)
                && reads_children_of(read, m, node_fuel(node), upper)
                ==> model_find_ok(m, node_fuel(node), lblock, found),
{
    assert forall|m: ExtentTreeModel|
        #[trigger] node_matches_model(node, m) && model_valid(m)
            && reads_children_of(read, m, node_fuel(node), upper)
            implies model_find_ok(m, node_fuel(node), lblock, found) by {
        lemma_find_model(read, node, upper, m, lblock, before, after, found);
    }
}

/// Classifies a successful lookup without treating an unwritten extent as a hole.
pub(crate) open spec fn resolved_mapping(
    lblock: u32,
    found: Option<Ext4Extent>,
    mapping: ExtentBlockMapping,
) -> bool {
    match found {
        Some(extent) => crate::verification::extent_mapping_is(extent, lblock, mapping),
        None => mapping == ExtentBlockMapping::Hole,
    }
}

/// Maps a successful lookup or preserves its exact error.
pub(crate) open spec fn mapping_from_lookup(
    lblock: u32,
    found: Ext4Result<Option<Ext4Extent>>,
    result: Ext4Result<ExtentBlockMapping>,
) -> bool {
    match found {
        Ok(opt) => match result {
            Ok(mapping) => resolved_mapping(lblock, opt, mapping),
            Err(_) => false,
        },
        Err(err) => result == Err(err),
    }
}

/// Observed mapping and reader state come from the selected lookup path.
#[verifier::prophetic]
pub(crate) open spec fn node_map_exec<C, F>(
    read: &F,
    node: &ExtentNode,
    lblock: u32,
    state: C,
    state_out: C,
    result: Ext4Result<ExtentBlockMapping>,
) -> bool
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
{
    exists|found: Ext4Result<Option<Ext4Extent>>|
        #[trigger] node_find_exec(read, node, None, node_fuel(node), lblock, state, state_out, found)
            && mapping_from_lookup(lblock, found, result)
}

/// Three-state mapping against all leaves, independently of index selection.
pub(crate) open spec fn model_flat_mapping(
    model: ExtentTreeModel,
    fuel: nat,
    lblock: u32,
    mapping: ExtentBlockMapping,
) -> bool {
    exists|found: Option<Ext4Extent>|
        #[trigger] coverage::model_flat_find(model, fuel, lblock, found)
            && resolved_mapping(lblock, found, mapping)
}

pub(crate) proof fn lemma_lookup_mapping<C, F>(
    read: &F,
    node: &ExtentNode,
    lblock: u32,
    before: C,
    after: C,
    found: Ext4Result<Option<Ext4Extent>>,
    result: Ext4Result<ExtentBlockMapping>,
)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
    requires
        node_find_exec(read, node, None, node_fuel(node), lblock, before, after, found),
        mapping_from_lookup(lblock, found, result),
    ensures
        node_map_exec(read, node, lblock, before, after, result),
        forall|m: ExtentTreeModel|
            #[trigger] node_matches_model(node, m) && model_valid(m)
                && reads_children_of(read, m, node_fuel(node), None)
                ==> match result {
                    Ok(mapping) => model_flat_mapping(m, node_fuel(node), lblock, mapping),
                    Err(_) => true,
                },
{
    let fuel = node_fuel(node);
    if let Ok(mapping) = result {
        assert forall|m: ExtentTreeModel|
            #[trigger] node_matches_model(node, m) && model_valid(m)
                && reads_children_of(read, m, fuel, None)
                implies model_flat_mapping(m, fuel, lblock, mapping) by {
            if let Ok(opt) = found {
                lemma_find_model(read, node, None, m, lblock, before, after, opt);
                assert(model_depth(m) + 1 == fuel);
                coverage::lemma_model_find_flat(m, fuel, lblock, opt);
                assert(resolved_mapping(lblock, opt, mapping));
            }
        }
    }
}

/// The single initialized run produced by clipping one leaf extent.
pub(crate) open spec fn clipped_run_value(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
) -> Option<ExtentRun> {
    if exists|run: ExtentRun|
        #[trigger] crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, run)
    {
        Some(choose|run: ExtentRun|
            #[trigger] crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, run))
    } else {
        None
    }
}

/// Clipping one leaf extent determines at most one run.
pub(crate) proof fn lemma_initialized_run_matches_unique(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
    a: ExtentRun,
    b: ExtentRun,
)
    requires
        crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, a),
        crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, b),
    ensures
        a == b,
{
    assert(a.logical_start == b.logical_start);
    assert(a.len == b.len);
    assert(crate::verification::absolute_bn_raw(a.physical_start)
        == crate::verification::absolute_bn_raw(b.physical_start));
    crate::bmalloc::lemma_absolute_bn_raw_ext_equal(a.physical_start, b.physical_start);
    assert(a.physical_start == b.physical_start);
}

/// A clipped run is exactly the modeled run value.
pub(crate) proof fn lemma_clipped_run_value_some(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
    run: ExtentRun,
)
    requires
        crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, run),
    ensures
        clipped_run_value(ext, start_lbn, end_lbn) == Some(run),
{
    assert(exists|r: ExtentRun|
        #[trigger] crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, r));
    let chosen = choose|r: ExtentRun|
        #[trigger] crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, r);
    assert(crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, chosen));
    lemma_initialized_run_matches_unique(ext, start_lbn, end_lbn, chosen, run);
}

/// A clipped-away valid leaf extent contributes no run.
pub(crate) proof fn lemma_clipped_run_value_none_from_result(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
)
    requires
        crate::verification::leaf_entry_valid(ext),
        crate::verification::initialized_run_result(
            ext,
            start_lbn,
            end_lbn,
            crate::Ext4Result::Ok(None),
        ),
    ensures
        clipped_run_value(ext, start_lbn, end_lbn) == None,
{
    assert forall|run: ExtentRun|
        !#[trigger] crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, run)
    by {
        if crate::verification::initialized_run_matches(ext, start_lbn, end_lbn, run) {
            let logical_start = if ext.ee_block > start_lbn {
                ext.ee_block
            } else {
                start_lbn
            };
            let inclusive_end = crate::verification::extent_logical_end(ext) - 1;
            let logical_end = if inclusive_end < end_lbn as int {
                inclusive_end as u32
            } else {
                end_lbn
            };
            assert(crate::verification::extent_len(ext) > 0);
            assert(!crate::verification::extent_raw_is_unwritten(ext.ee_len));
            assert(crate::verification::extent_end_representable(ext));
            assert(run.logical_start == logical_start);
            assert((logical_start as int) <= (logical_end as int));
            if crate::verification::extent_logical_end(ext) - 1 < start_lbn as int {
                assert(inclusive_end < start_lbn as int);
                assert(inclusive_end < end_lbn as int);
                assert(0 <= inclusive_end);
                assert(inclusive_end < 0x1_0000_0000);
                assert(logical_end as int == inclusive_end);
                assert(logical_start as int >= start_lbn as int);
                assert(!((logical_start as int) <= (logical_end as int)));
            } else {
                assert(ext.ee_block > end_lbn);
                assert(logical_start == ext.ee_block);
                assert(logical_end <= end_lbn);
                assert(!((logical_start as int) <= (logical_end as int)));
            }
        }
    }
}

/// Runs contributed by the first `n` entries of an ordered leaf.
pub(crate) open spec fn clipped_runs_prefix(
    entries: Seq<Ext4Extent>,
    start_lbn: u32,
    end_lbn: u32,
    n: nat,
) -> Seq<ExtentRun>
    decreases n,
{
    if n == 0 {
        Seq::empty()
    } else {
        let prev = clipped_runs_prefix(entries, start_lbn, end_lbn, (n - 1) as nat);
        match clipped_run_value(entries[(n - 1) as int], start_lbn, end_lbn) {
            Some(run) => prev.push(run),
            None => prev,
        }
    }
}

/// Runs contributed by every entry of an ordered leaf.
pub(crate) open spec fn clipped_runs(
    entries: Seq<Ext4Extent>,
    start_lbn: u32,
    end_lbn: u32,
) -> Seq<ExtentRun> {
    clipped_runs_prefix(entries, start_lbn, end_lbn, entries.len())
}

/// Logical range owned by index entry `k`, matching `child_index_range`.
pub open spec fn child_range_spec(entries: Seq<Ext4ExtentIdx>, k: int) -> (u32, u32) {
    if 0 <= k < entries.len() {
        let start = entries[k].ei_block;
        let end = if k + 1 < entries.len() {
            (entries[k + 1].ei_block as int - 1) as u32
        } else {
            u32::MAX
        };
        (start, end)
    } else {
        (0u32, u32::MAX)
    }
}

/// The production child range equals the modeled child range.
pub(crate) proof fn lemma_child_index_range_matches_spec(
    entries: Seq<Ext4ExtentIdx>,
    index: usize,
    start: u32,
    end: u32,
)
    requires
        crate::verification::child_index_range_result(entries, index, start, end),
    ensures
        (start, end) == child_range_spec(entries, index as int),
{
}

/// Fuel used when collecting runs from a node model.
pub open spec fn model_collect_fuel(model: ExtentTreeModel) -> nat {
    model_depth(model) + 1
}

/// Fuel used when collecting runs from the children of a node model.
pub open spec fn model_collect_children_fuel(model: ExtentTreeModel) -> nat {
    model_depth(model)
}

/// Runs collected from one node model, in child order, with pruned children
/// contributing nothing.
pub(crate) open spec fn model_collect_runs(
    model: ExtentTreeModel,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
) -> Seq<ExtentRun>
    decreases fuel, 0nat,
{
    if fuel == 0 || start_lbn > end_lbn {
        Seq::empty()
    } else {
        match model {
            ExtentTreeModel::Leaf { extents, .. } => clipped_runs(extents, start_lbn, end_lbn),
            ExtentTreeModel::Index { entries, children, .. } => model_collect_children_prefix(
                entries,
                children,
                children.len(),
                (fuel - 1) as nat,
                start_lbn,
                end_lbn,
            ),
        }
    }
}

/// Runs collected from the first `upto` children of an index node model.
pub(crate) open spec fn model_collect_children_prefix(
    entries: Seq<Ext4ExtentIdx>,
    children: Seq<ExtentTreeModel>,
    upto: nat,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
) -> Seq<ExtentRun>
    decreases fuel, upto,
{
    if fuel == 0 || upto == 0 || upto > children.len() || upto > entries.len() {
        Seq::empty()
    } else {
        let k = (upto - 1) as int;
        let prev = model_collect_children_prefix(
            entries,
            children,
            (upto - 1) as nat,
            fuel,
            start_lbn,
            end_lbn,
        );
        let (child_start, child_end) = child_range_spec(entries, k);
        if child_end < start_lbn || child_start > end_lbn {
            prev
        } else {
            prev + model_collect_runs(children[k], fuel, start_lbn, end_lbn)
        }
    }
}
/// Result of selecting and rewriting one leaf entry at a call site.
pub(crate) open spec fn rewrite_leaf_entry_result(
    entries: Seq<Ext4Extent>,
    index: usize,
    start: u32,
    len: u32,
    mode: crate::extents_tree::SplitMode,
    result: crate::Ext4Result<alloc::vec::Vec<Ext4Extent>>,
) -> bool {
    &&& index <= entries.len()
    &&& forall|j: int| 0 <= j < index ==> !crate::verification::extent_maps_block(entries[j], start)
    &&& if index == entries.len() {
        result is Err
    } else {
        crate::verification::rewrite_leaf_result(entries[index as int], start, len, mode, result)
    }
}

/// Result of selecting and finishing one prepared leaf entry at a call site.
pub(crate) open spec fn initialize_prepared_leaf_entry_result(
    entries: Seq<Ext4Extent>,
    index: usize,
    start: u32,
    len: u32,
    result: crate::Ext4Result<Ext4Extent>,
) -> bool {
    &&& index <= entries.len()
    &&& forall|j: int| 0 <= j < index ==>
        entries[j].ee_block != start || crate::verification::extent_len(entries[j]) != len
    &&& if index == entries.len() {
        result is Err
    } else {
        let selected = entries[index as int];
        &&& selected.ee_block == start
        &&& crate::verification::extent_len(selected) == len
        &&& crate::verification::initialize_prepared_result(selected, start, len, result)
    }
}

/// Number of entries stored in a parsed extent-tree node.
pub open spec fn node_entries_len(node: &ExtentNode) -> int {
    match node {
        ExtentNode::Leaf { entries, .. } => entries@.len() as int,
        ExtentNode::Index { entries, .. } => entries@.len() as int,
    }
}

/// Header entry count of a parsed extent-tree node.
pub open spec fn node_header_entries(node: &ExtentNode) -> u16 {
    match node {
        ExtentNode::Leaf { header, .. } => header.eh_entries,
        ExtentNode::Index { header, .. } => header.eh_entries,
    }
}

/// Header fields decoded directly from the first twelve bytes.
pub open spec fn decoded_header(bytes: Seq<u8>) -> Ext4ExtentHeader {
    Ext4ExtentHeader {
        eh_magic: le_u16_at(bytes, 0),
        eh_entries: le_u16_at(bytes, 2),
        eh_max: le_u16_at(bytes, 4),
        eh_depth: le_u16_at(bytes, 6),
        eh_generation: le_u32_at(bytes, 8),
    }
}

/// Leaf entry at a byte offset, decoded independently of production code.
pub open spec fn decoded_leaf_extent(bytes: Seq<u8>, offset: int) -> Ext4Extent {
    Ext4Extent {
        ee_block: le_u32_at(bytes, offset),
        ee_len: le_u16_at(bytes, offset + 4),
        ee_start_hi: le_u16_at(bytes, offset + 6),
        ee_start_lo: le_u32_at(bytes, offset + 8),
    }
}

/// Index entry at a byte offset, decoded independently of production code.
pub open spec fn decoded_index_entry(bytes: Seq<u8>, offset: int) -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: le_u32_at(bytes, offset),
        ei_leaf_lo: le_u32_at(bytes, offset + 4),
        ei_leaf_hi: le_u16_at(bytes, offset + 8),
        ei_unused: le_u16_at(bytes, offset + 10),
    }
}

pub open spec fn decoded_leaf_pair_ordered(
    bytes: Seq<u8>,
    i: int,
    j: int,
) -> bool {
    decoded_leaf_extent(bytes, 12 + 12 * i).ee_block as int
            + crate::verification::extent_len(
                decoded_leaf_extent(bytes, 12 + 12 * i),
            ) as int
        <= decoded_leaf_extent(bytes, 12 + 12 * j).ee_block as int
}

pub open spec fn decoded_index_pair_ordered(
    bytes: Seq<u8>,
    i: int,
    j: int,
) -> bool {
    decoded_index_entry(bytes, 12 + 12 * i).ei_block
        < decoded_index_entry(bytes, 12 + 12 * j).ei_block
}

pub open spec fn decoded_leaf_entries_valid(bytes: Seq<u8>, count: int) -> bool {
    0 <= count
        && forall|i: int|
            0 <= i < count
                ==> #[trigger] crate::verification::leaf_entry_valid(
                    decoded_leaf_extent(bytes, 12 + 12 * i),
                )
                    && forall|j: int|
                        0 <= j < i
                            ==> #[trigger] decoded_leaf_pair_ordered(bytes, j, i)
}

pub open spec fn decoded_index_entries_valid(bytes: Seq<u8>, count: int) -> bool {
    0 <= count
        && forall|i: int, j: int|
            0 <= i < j < count
                ==> #[trigger] decoded_index_pair_ordered(bytes, i, j)
}

/// Exact local acceptance condition for serialized extent nodes of any size.
pub open spec fn node_layout_valid(bytes: Seq<u8>) -> bool {
    if bytes.len() < 12 {
        false
    } else {
        let header = decoded_header(bytes);
        let entries = header.eh_entries as int;
        let max = header.eh_max as int;
        let capacity = (bytes.len() - 12) / 12;
        &&& header.eh_magic == 0xF30Au16
        &&& max > 0
        &&& entries <= max
        &&& max <= capacity
        &&& header.eh_depth <= 5
        &&& (header.eh_depth > 0 ==> entries > 0)
        &&& (if header.eh_depth == 0 {
            decoded_leaf_entries_valid(bytes, entries)
        } else {
            decoded_index_entries_valid(bytes, entries)
        })
    }
}

/// Structural properties exported when `parse_node` accepts bytes.
pub open spec fn accepted_parse_node_valid(node: &ExtentNode, capacity: int) -> bool {
    let header = match node {
        ExtentNode::Leaf { header, .. } => header,
        ExtentNode::Index { header, .. } => header,
    };
    &&& header.eh_magic == 0xF30Au16
    &&& header.eh_max > 0
    &&& header.eh_max as int <= capacity
    &&& node_header_entries(node) as int == node_entries_len(node)
    &&& node_entries_len(node) <= header.eh_max as int
    &&& node_entries_len(node) <= capacity
    &&& match node {
        ExtentNode::Leaf { header, entries } => {
            &&& header.eh_depth == 0
            &&& crate::verification::leaf_entries_ordered_nonoverlapping(entries@)
        }
        ExtentNode::Index { header, entries } => {
            &&& 0 < header.eh_depth <= 5
            &&& 0 < entries@.len()
            &&& crate::verification::index_entries_strictly_increasing(entries@)
        }
    }
}

/// Every accepted node retains the header and the entries decoded from its bytes.
pub open spec fn parsed_node_matches_bytes(bytes: Seq<u8>, node: &ExtentNode) -> bool {
    match node {
        ExtentNode::Leaf { header, entries } => *header == decoded_header(bytes)
            && forall|i: int| 0 <= i < entries@.len()
                ==> entries@[i] == decoded_leaf_extent(bytes, 12 + 12 * i),
        ExtentNode::Index { header, entries } => *header == decoded_header(bytes)
            && forall|i: int| 0 <= i < entries@.len()
                ==> entries@[i] == decoded_index_entry(bytes, 12 + 12 * i),
    }
}

/// Contract of `ExtentTree::parse_node`.
pub open spec fn parse_node_ensures(bytes: Seq<u8>, ret: Result<ExtentNode, crate::error::Ext4Error>) -> bool {
    match ret {
        Ok(node) => {
            let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
            &&& accepted_parse_node_valid(&node, capacity)
            &&& parsed_node_matches_bytes(bytes, &node)
            &&& node_layout_valid(bytes)
        }
        Err(_) => !node_layout_valid(bytes),
    }
}

/// Contract of `ExtentTree::validate_leaf_entries`.
pub(crate) open spec fn leaf_validation_ensures(
    entries: Seq<Ext4Extent>,
    ret: Result<(), crate::error::Ext4Error>,
) -> bool {
    (ret is Ok) <==> crate::verification::leaf_entries_ordered_nonoverlapping(entries)
}

/// Contract of `ExtentTree::validate_index_entries`.
pub(crate) open spec fn index_validation_ensures(
    entries: Seq<Ext4ExtentIdx>,
    ret: Result<(), crate::error::Ext4Error>,
) -> bool {
    (ret is Ok) <==> crate::verification::index_entries_strictly_increasing(entries)
}


pub proof fn extent_node_parse_is_total(
    bytes: Seq<u8>,
    ret: Result<ExtentNode, crate::error::Ext4Error>,
)
    requires parse_node_ensures(bytes, ret),
    ensures
        match ret {
            Ok(node) => {
                let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
                &&& accepted_parse_node_valid(&node, capacity)
                &&& parsed_node_matches_bytes(bytes, &node)
                &&& node_layout_valid(bytes)
            }
            Err(_) => !node_layout_valid(bytes),
        },
{
}

pub proof fn lemma_le_u16_at_subrange(
    bytes: Seq<u8>,
    start: int,
    length: int,
    offset: int,
)
    requires
        0 <= start,
        0 <= length,
        start + length <= bytes.len(),
        0 <= offset,
        offset + 2 <= length,
    ensures
        le_u16_at(bytes.subrange(start, start + length), offset)
            == le_u16_at(bytes, start + offset),
{
    let slice = bytes.subrange(start, start + length);
    assert(slice[offset] == bytes[start + offset]);
    assert(slice[offset + 1] == bytes[start + offset + 1]);
}

pub proof fn lemma_le_u32_at_subrange(
    bytes: Seq<u8>,
    start: int,
    length: int,
    offset: int,
)
    requires
        0 <= start,
        0 <= length,
        start + length <= bytes.len(),
        0 <= offset,
        offset + 4 <= length,
    ensures
        le_u32_at(bytes.subrange(start, start + length), offset)
            == le_u32_at(bytes, start + offset),
{
    let slice = bytes.subrange(start, start + length);
    assert(slice[offset] == bytes[start + offset]);
    assert(slice[offset + 1] == bytes[start + offset + 1]);
    assert(slice[offset + 2] == bytes[start + offset + 2]);
    assert(slice[offset + 3] == bytes[start + offset + 3]);
}

pub proof fn lemma_header_decode_full(
    bytes: Seq<u8>,
    header: Ext4ExtentHeader,
)
    requires
        bytes.len() >= 12,
        crate::disknode::verification::header_decode_matches(
            bytes.subrange(0, 12),
            header,
        ),
    ensures
        header.eh_magic == le_u16_at(bytes, 0),
        header.eh_entries == le_u16_at(bytes, 2),
        header.eh_max == le_u16_at(bytes, 4),
        header.eh_depth == le_u16_at(bytes, 6),
        header.eh_generation == le_u32_at(bytes, 8),
{
    lemma_le_u16_at_subrange(bytes, 0, 12, 0);
    lemma_le_u16_at_subrange(bytes, 0, 12, 2);
    lemma_le_u16_at_subrange(bytes, 0, 12, 4);
    lemma_le_u16_at_subrange(bytes, 0, 12, 6);
    lemma_le_u32_at_subrange(bytes, 0, 12, 8);
    assert(crate::disknode::verification::header_decode_matches(
        bytes.subrange(0, 12),
        header,
    ));
}

pub proof fn lemma_extent_decode_full(
    bytes: Seq<u8>,
    offset: int,
    extent: Ext4Extent,
)
    requires
        0 <= offset,
        offset + 12 <= bytes.len(),
        crate::disknode::verification::extent_decode_matches(
            bytes.subrange(offset, offset + 12),
            extent,
        ),
    ensures
        extent == decoded_leaf_extent(bytes, offset),
{
    lemma_le_u32_at_subrange(bytes, offset, 12, 0);
    lemma_le_u16_at_subrange(bytes, offset, 12, 4);
    lemma_le_u16_at_subrange(bytes, offset, 12, 6);
    lemma_le_u32_at_subrange(bytes, offset, 12, 8);
    assert(extent.ee_block == le_u32_at(bytes, offset));
    assert(extent.ee_len == le_u16_at(bytes, offset + 4));
    assert(extent.ee_start_hi == le_u16_at(bytes, offset + 6));
    assert(extent.ee_start_lo == le_u32_at(bytes, offset + 8));
    assert(extent == decoded_leaf_extent(bytes, offset));
}

pub proof fn lemma_index_decode_full(
    bytes: Seq<u8>,
    offset: int,
    index: Ext4ExtentIdx,
)
    requires
        0 <= offset,
        offset + 12 <= bytes.len(),
        crate::disknode::verification::idx_decode_matches(
            bytes.subrange(offset, offset + 12),
            index,
        ),
    ensures
        index == decoded_index_entry(bytes, offset),
{
    lemma_le_u32_at_subrange(bytes, offset, 12, 0);
    lemma_le_u32_at_subrange(bytes, offset, 12, 4);
    lemma_le_u16_at_subrange(bytes, offset, 12, 8);
    lemma_le_u16_at_subrange(bytes, offset, 12, 10);
    assert(index.ei_block == le_u32_at(bytes, offset));
    assert(index.ei_leaf_lo == le_u32_at(bytes, offset + 4));
    assert(index.ei_leaf_hi == le_u16_at(bytes, offset + 8));
    assert(index.ei_unused == le_u16_at(bytes, offset + 10));
    assert(index == decoded_index_entry(bytes, offset));
}

pub proof fn lemma_decoded_leaf_layout_equiv(
    bytes: Seq<u8>,
    count: int,
    entries: Seq<Ext4Extent>,
)
    requires
        0 <= count,
        entries.len() == count,
        forall|j: int|
            0 <= j < count
                ==> entries[j] == decoded_leaf_extent(bytes, 12 + 12 * j),
    ensures
        decoded_leaf_entries_valid(bytes, count)
            <==> crate::verification::leaf_entries_ordered_nonoverlapping(entries),
{
    if decoded_leaf_entries_valid(bytes, count) {
        assert forall|i: int|
            0 <= i < count implies crate::verification::leaf_entry_valid(
                entries[i],
            ) && (forall|j: int|
                0 <= j < i ==> entries[j].ee_block as int
                    + crate::verification::extent_len(entries[j]) as int
                    <= entries[i].ee_block as int)
        by {
            assert(crate::verification::leaf_entry_valid(
                decoded_leaf_extent(bytes, 12 + 12 * i),
            ));
            assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
            assert(crate::verification::leaf_entry_valid(entries[i]));
            assert forall|j: int|
                0 <= j < i implies entries[j].ee_block as int
                    + crate::verification::extent_len(entries[j]) as int
                    <= entries[i].ee_block as int
            by {
                assert(decoded_leaf_pair_ordered(bytes, j, i));
                assert(entries[j] == decoded_leaf_extent(bytes, 12 + 12 * j));
                assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
                assert(decoded_leaf_extent(bytes, 12 + 12 * j).ee_block as int
                        + crate::verification::extent_len(
                            decoded_leaf_extent(bytes, 12 + 12 * j),
                        ) as int
                    <= decoded_leaf_extent(bytes, 12 + 12 * i).ee_block as int);
            }
        }
        assert(crate::verification::leaf_entries_ordered_nonoverlapping(entries));
    }
    if crate::verification::leaf_entries_ordered_nonoverlapping(entries) {
        assert forall|i: int|
            0 <= i < count implies #[trigger] crate::verification::leaf_entry_valid(
                decoded_leaf_extent(bytes, 12 + 12 * i),
            ) && (forall|j: int|
                0 <= j < i ==> #[trigger] decoded_leaf_pair_ordered(bytes, j, i))
        by {
            assert(crate::verification::leaf_entry_valid(entries[i]));
            assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
            assert(crate::verification::leaf_entry_valid(
                decoded_leaf_extent(bytes, 12 + 12 * i),
            ));
            assert forall|j: int|
                0 <= j < i implies decoded_leaf_pair_ordered(bytes, j, i)
            by {
                assert(entries[j].ee_block as int
                        + crate::verification::extent_len(entries[j]) as int
                    <= entries[i].ee_block as int);
                assert(entries[j] == decoded_leaf_extent(bytes, 12 + 12 * j));
                assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
            }
        }
        assert(decoded_leaf_entries_valid(bytes, count)) by {
            assert forall|i: int|
                0 <= i < count implies #[trigger] crate::verification::leaf_entry_valid(
                    decoded_leaf_extent(bytes, 12 + 12 * i),
                ) && (forall|j: int|
                    0 <= j < i ==> #[trigger] decoded_leaf_pair_ordered(bytes, j, i))
            by {
                assert(crate::verification::leaf_entry_valid(entries[i]));
                assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
                assert(crate::verification::leaf_entry_valid(
                    decoded_leaf_extent(bytes, 12 + 12 * i),
                ));
                assert forall|j: int|
                    0 <= j < i implies decoded_leaf_pair_ordered(bytes, j, i)
                by {
                    assert(entries[j].ee_block as int
                            + crate::verification::extent_len(entries[j]) as int
                        <= entries[i].ee_block as int);
                    assert(entries[j] == decoded_leaf_extent(bytes, 12 + 12 * j));
                    assert(entries[i] == decoded_leaf_extent(bytes, 12 + 12 * i));
                };
            };
        };
    }
}

pub proof fn lemma_decoded_index_layout_equiv(
    bytes: Seq<u8>,
    count: int,
    entries: Seq<Ext4ExtentIdx>,
)
    requires
        0 <= count,
        entries.len() == count,
        forall|j: int|
            0 <= j < count
                ==> entries[j] == decoded_index_entry(bytes, 12 + 12 * j),
    ensures
        decoded_index_entries_valid(bytes, count)
            <==> crate::verification::index_entries_strictly_increasing(entries),
{
    if decoded_index_entries_valid(bytes, count) {
        assert forall|i: int, j: int|
            0 <= i < j < count implies entries[i].ei_block < entries[j].ei_block
        by {
            assert(decoded_index_pair_ordered(bytes, i, j));
            assert(entries[i] == decoded_index_entry(bytes, 12 + 12 * i));
            assert(entries[j] == decoded_index_entry(bytes, 12 + 12 * j));
        }
        assert(crate::verification::index_entries_strictly_increasing(entries));
    }
    if crate::verification::index_entries_strictly_increasing(entries) {
        assert forall|i: int, j: int|
            0 <= i < j < count implies #[trigger] decoded_index_pair_ordered(bytes, i, j)
        by {
            assert(entries[i].ei_block < entries[j].ei_block);
            assert(entries[i] == decoded_index_entry(bytes, 12 + 12 * i));
            assert(entries[j] == decoded_index_entry(bytes, 12 + 12 * j));
        }
        assert(decoded_index_entries_valid(bytes, count));
    }
}

pub open spec fn witness_leaf_entry(block: u32, raw_len: u16) -> Ext4Extent {
    Ext4Extent {
        ee_block: block,
        ee_len: raw_len,
        ee_start_hi: 0,
        ee_start_lo: 0,
    }
}

pub open spec fn witness_idx_entry(block: u32) -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: block,
        ei_leaf_lo: 0,
        ei_leaf_hi: 0,
        ei_unused: 0,
    }
}

/// The touching two-entry leaf layout `[3,7)` and `[7,9)` is locally valid.
pub(crate) proof fn witness_legal_two_entry_leaf()
    ensures
        crate::verification::leaf_entries_ordered_nonoverlapping(
            seq![witness_leaf_entry(3u32, 4u16), witness_leaf_entry(7u32, 2u16)],
        ),
{
    let entries = seq![witness_leaf_entry(3u32, 4u16), witness_leaf_entry(7u32, 2u16)];
    assert(crate::verification::leaf_entry_valid(entries[0]));
    assert(crate::verification::leaf_entry_valid(entries[1]));
    assert(entries[0].ee_block as int + crate::verification::extent_len(entries[0]) as int
        == 7);
    assert(entries[0].ee_block as int + crate::verification::extent_len(entries[0]) as int
        <= entries[1].ee_block as int);
}

/// The overlapping two-entry leaf layout `[3,7)` and `[6,8)` is rejected.
pub(crate) proof fn witness_overlapping_leaf_entries()
    ensures
        !crate::verification::leaf_entries_ordered_nonoverlapping(
            seq![witness_leaf_entry(3u32, 4u16), witness_leaf_entry(6u32, 2u16)],
        ),
{
    crate::verification::lemma_leaf_pair_overlap_breaks_order(
        seq![witness_leaf_entry(3u32, 4u16), witness_leaf_entry(6u32, 2u16)],
        0,
        1,
    );
}

/// A concrete unwritten leaf entry is locally valid and marked unwritten.
pub(crate) proof fn witness_unwritten_leaf_entry()
    ensures
        crate::verification::extent_is_unwritten(witness_leaf_entry(0u32, 0x8002u16)),
        crate::verification::leaf_entries_ordered_nonoverlapping(
            seq![witness_leaf_entry(0u32, 0x8002u16)],
        ),
{
    assert(crate::verification::extent_len(witness_leaf_entry(0u32, 0x8002u16)) == 2);
    assert(crate::verification::leaf_entry_valid(witness_leaf_entry(0u32, 0x8002u16)));
}

/// The ordered two-entry index layout `(3, 7)` is locally valid.
pub(crate) proof fn witness_legal_two_entry_index()
    ensures
        crate::verification::index_entries_strictly_increasing(
            seq![witness_idx_entry(3u32), witness_idx_entry(7u32)],
        ),
{
    let entries = seq![witness_idx_entry(3u32), witness_idx_entry(7u32)];
    assert(entries[0].ei_block < entries[1].ei_block);
}

/// Unordered and duplicate two-entry index layouts are rejected.
pub(crate) proof fn witness_unordered_index_entries()
    ensures
        !crate::verification::index_entries_strictly_increasing(
            seq![witness_idx_entry(7u32), witness_idx_entry(3u32)],
        ),
        !crate::verification::index_entries_strictly_increasing(
            seq![witness_idx_entry(3u32), witness_idx_entry(3u32)],
        ),
{
    crate::verification::lemma_index_order_breaks(
        seq![witness_idx_entry(7u32), witness_idx_entry(3u32)],
        0,
        1,
    );
    crate::verification::lemma_index_order_breaks(
        seq![witness_idx_entry(3u32), witness_idx_entry(3u32)],
        0,
        1,
    );
}

} // verus!
