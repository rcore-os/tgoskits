#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::*;
#[cfg(verus_only)]
use super::{coverage, verification as tree_spec};
use crate::blockdev::MetadataBlockRead;

/// Mutable reader state threaded through model-verified extent-tree traversal.
struct NodeReadState<'tree, 'dev, 'inode, R: MetadataBlockRead> {
    tree: &'tree ExtentTree<'inode>,
    dev: &'dev mut R,
}

impl<R: MetadataBlockRead> NodeReadState<'_, '_, '_, R> {
    fn read(
        self,
        index: Ext4ExtentIdx,
        depth: u16,
        upper: Option<u32>,
    ) -> (Self, Ext4Result<ExtentNode>) {
        let child = self
            .tree
            .read_child_node(&mut *self.dev, &index, depth, upper);
        (self, child)
    }
}

/// Contiguous mapping of logical blocks to an initialized physical run.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtentRun {
    /// First logical block covered by this run.
    pub logical_start: u32,
    /// Physical block mapped to `logical_start`.
    pub physical_start: AbsoluteBN,
    /// Number of contiguous blocks in the run.
    pub len: u32,
}

/// Result of resolving one logical block through an extent tree.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtentBlockMapping {
    /// No extent maps the logical block, so it is a sparse hole.
    Hole,
    /// The logical block maps to initialized data at this physical block.
    Initialized(AbsoluteBN),
    /// The logical block is allocated but unwritten at this physical block.
    Unwritten(AbsoluteBN),
}

/// Finds the first leaf entry whose logical range contains `lblock`.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures
        #[verifier::proof_note("extent_leaf_lookup")]
        crate::verification::find_in_leaf_result(entries@, lblock, ret)
    )
)]
fn find_in_leaf_entries(entries: &[Ext4Extent], lblock: u32) -> Ext4Result<Option<Ext4Extent>> {
    let mut index = 0usize;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                0 <= index <= entries@.len(),
                forall|j: int|
                    0 <= j < index ==> crate::verification::extent_end_representable(entries@[j])
                        && !crate::verification::extent_maps_block(entries@[j], lblock),
            decreases entries@.len() - index,
        )
    )]
    while index < entries.len() {
        let extent = entries[index];
        let start = extent.ee_block;
        let len = extent.len();
        let end = start
            .checked_add(len)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
        if lblock >= start && lblock < end {
            return Ok(Some(extent));
        }
        index += 1;
    }
    Ok(None)
}

/// Selects the last ordered child key not after `lblock`, or the first child before all keys.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            entries@.len() > 0,
            crate::verification::index_entries_strictly_increasing(entries@),
        ensures
            #[verifier::proof_note("extent_child_selection")]
            crate::verification::select_child_index_result(entries@, lblock, ret),
    )
)]
fn select_child_index(entries: &[Ext4ExtentIdx], lblock: u32) -> usize {
    let mut chosen = 0usize;
    let mut index = 1usize;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                entries@.len() > 0,
                crate::verification::index_entries_strictly_increasing(entries@),
                1 <= index <= entries@.len(),
                chosen + 1 == index,
                chosen < entries@.len(),
                chosen == 0 || entries@[chosen as int].ei_block <= lblock,
            decreases entries@.len() - index,
        )
    )]
    while index < entries.len() && entries[index].ei_block <= lblock {
        chosen = index;
        index += 1;
    }
    chosen
}

/// Maps a covering leaf extent and logical block to the physical block and state.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires crate::verification::extent_maps_block(*extent, lblock),
        ensures
            #[verifier::proof_note("extent_block_mapping")]
            crate::verification::map_extent_result(*extent, lblock, ret)
    )
)]
fn map_extent_block(extent: &Ext4Extent, lblock: u32) -> Ext4Result<ExtentBlockMapping> {
    let offset = lblock
        .checked_sub(extent.ee_block)
        .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:mapping_offset"))?;
    let physical = AbsoluteBN::from_raw(extent.start_block()).checked_add_inner(offset)?;
    Ok(if extent.is_unwritten() {
        ExtentBlockMapping::Unwritten(physical)
    } else {
        ExtentBlockMapping::Initialized(physical)
    })
}

/// Clips one initialized leaf extent to the inclusive query range.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires start_lbn <= end_lbn,
        ensures
            #[verifier::proof_note("extent_run_clipping")]
            crate::verification::initialized_run_result(
                *ext,
                start_lbn,
                end_lbn,
                ret,
            ),
    )
)]
fn clip_initialized_run(
    ext: &Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
) -> Ext4Result<Option<ExtentRun>> {
    let len = ext.len();
    if len == 0 || ext.is_unwritten() {
        #[cfg(verus_only)]
        proof! {
            assert(len == crate::verification::extent_len(*ext));
        }
        return Ok(None);
    }
    let ext_start = ext.ee_block;
    let Some(exclusive_end) = ext_start.checked_add(len) else {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_extent_len_bound(*ext);
            assert(len == crate::verification::extent_len(*ext));
            assert(crate::verification::extent_logical_end(*ext)
                == ext_start as int + len as int);
            assert(!crate::verification::extent_end_representable(*ext));
        }
        return Err(Ext4Error::corrupted().with_operation("extent:logical_overflow"));
    };
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_extent_len_bound(*ext);
        assert(len == crate::verification::extent_len(*ext));
        assert(exclusive_end as int == ext_start as int + len as int);
        assert(exclusive_end as int == crate::verification::extent_logical_end(*ext));
        assert(crate::verification::extent_end_representable(*ext));
        assert(len <= 32768u32);
        assert(exclusive_end >= 1u32);
    }
    let ext_end = exclusive_end - 1;
    #[cfg(verus_only)]
    proof! {
        assert(ext_end as int == crate::verification::extent_logical_end(*ext) - 1);
    }
    if ext_end < start_lbn {
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::extent_end_representable(*ext));
            assert(crate::verification::extent_logical_end(*ext) - 1 < start_lbn as int);
        }
        return Ok(None);
    }
    if ext_start > end_lbn {
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::extent_end_representable(*ext));
            assert(ext_start > end_lbn);
        }
        return Ok(None);
    }
    let logical_start = if ext_start > start_lbn {
        ext_start
    } else {
        start_lbn
    };
    let logical_end = if ext_end < end_lbn { ext_end } else { end_lbn };
    #[cfg(verus_only)]
    proof! {
        assert(ext_start <= ext_end);
        assert(logical_start <= logical_end);
        assert(logical_start >= ext_start);
        assert(logical_end <= ext_end);
        assert(crate::verification::extent_logical_end(*ext) - 1 >= start_lbn as int);
        assert(ext_start <= end_lbn);
    }
    let physical_offset = logical_start - ext_start;
    let raw_start = ext.start_block();
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_extent_physical_start_bound(*ext);
        assert(physical_offset as int == logical_start as int - ext_start as int);
        assert(raw_start == crate::verification::extent_physical_raw(*ext));
        assert(raw_start as nat == crate::verification::extent_physical_start(*ext));
        assert(raw_start as nat + physical_offset as nat <= u64::MAX as nat);
    }
    let physical_start = AbsoluteBN::from_raw(raw_start).checked_add_inner(physical_offset)?;
    #[cfg(verus_only)]
    proof! {
        assert(crate::verification::absolute_bn_raw(physical_start)
            == crate::verification::extent_physical_start(*ext) + physical_offset as nat);
        assert(logical_start as int - ext_start as int + 1
            <= crate::verification::extent_len(*ext) as int);
        assert(logical_start as int - ext_start as int
            <= crate::verification::extent_len(*ext) as int - 1);
        assert(logical_end as int - logical_start as int + 1
            <= crate::verification::extent_len(*ext) as int);
        assert(logical_end as int - logical_start as int + 1 <= 32768);
    }
    let run_len = logical_end - logical_start + 1;
    #[cfg(verus_only)]
    proof! {
        assert(run_len == (logical_end as int - logical_start as int + 1) as u32);
    }
    let run = ExtentRun {
        logical_start,
        physical_start,
        len: run_len,
    };
    #[cfg(verus_only)]
    proof! {
        assert(run.logical_start == if ext.ee_block > start_lbn {
            ext.ee_block
        } else {
            start_lbn
        });
        assert(run.len == (logical_end as int - logical_start as int + 1) as u32);
        assert(crate::verification::absolute_bn_raw(run.physical_start)
            == crate::verification::extent_physical_start(*ext)
                + (logical_start as int - ext.ee_block as int) as nat);
    }
    Ok(Some(run))
}

/// Normalizes an inclusive run query, treating a reversed range as empty.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => ensures
            #[verifier::proof_note("extent_run_clipping")]
            crate::verification::normalize_run_range_result(start_lbn, end_lbn, ret),
    )
)]
fn normalize_run_range(start_lbn: u32, end_lbn: u32) -> Option<(u32, u32)> {
    if start_lbn > end_lbn {
        None
    } else {
        Some((start_lbn, end_lbn))
    }
}

/// The last child inherits its parent's exclusive end, including at deeper levels.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires index < entries@.len(),
        ensures
            #[verifier::proof_note("extent_child_bounds")]
            (ret == tree_spec::child_upper(entries@, index as int, inherited)),
    )
)]
pub(super) fn child_upper_bound(
    entries: &[Ext4ExtentIdx],
    index: usize,
    inherited: Option<u32>,
) -> Option<u32> {
    #[cfg(verus_only)]
    proof! {
        assert(index < entries.len());
    }
    match entries.get(index + 1) {
        Some(next) => Some(next.ei_block),
        None => inherited,
    }
}

/// The local ordering check has already run. The two endpoints now suffice
/// to bound every entry, without scanning the node again or reading siblings.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires tree_spec::node_ordered(node),
        ensures
            #[verifier::proof_note("extent_child_bounds")]
            ((ret is Ok) == tree_spec::child_inside(node, lower, upper)),
            ret is Ok ==> ret == Ok(()),
    )
)]
pub(super) fn validate_child_bounds(
    node: &ExtentNode,
    lower: u32,
    upper: Option<u32>,
) -> Ext4Result<()> {
    match node {
        ExtentNode::Leaf { entries, .. } => {
            if entries.is_empty() || entries[0].ee_block != lower {
                return Err(Ext4Error::corrupted().with_operation("extent:parent_key"));
            }
            if let Some(limit) = upper {
                let last = &entries[entries.len() - 1];
                if u64::from(last.ee_block) + u64::from(last.len()) > u64::from(limit) {
                    #[cfg(verus_only)]
                    proof! {
                        assert(!tree_spec::leaf_extent_bounded(*last, Some(lower), upper));
                    }
                    return Err(Ext4Error::corrupted().with_operation("extent:child_range"));
                }
            }
        }
        ExtentNode::Index { entries, .. } => {
            if entries.is_empty() || entries[0].ei_block != lower {
                return Err(Ext4Error::corrupted().with_operation("extent:parent_key"));
            }
            match upper {
                Some(limit) if entries[entries.len() - 1].ei_block >= limit => {
                    return Err(Ext4Error::corrupted().with_operation("extent:child_range"));
                }
                _ => {}
            }
        }
    }
    #[cfg(verus_only)]
    proof! {
        tree_spec::lemma_child_endpoints(node, lower, upper);
    }
    Ok(())
}

/// Pruning uses the inclusive query convention. An ancestor has already
/// pruned queries beyond its end, so the last local window extends to MAX;
/// the reader still checks that child's inherited exclusive upper bound.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            index < entries@.len(),
            crate::verification::index_entries_strictly_increasing(entries@),
        ensures
            #[verifier::proof_note("extent_child_range")]
            crate::verification::child_index_range_result(entries@, index, ret.0, ret.1),
            ret.2 == tree_spec::child_upper(entries@, index as int, upper),
    )
)]
fn child_index_range(
    entries: &[Ext4ExtentIdx],
    index: usize,
    upper: Option<u32>,
) -> (u32, u32, Option<u32>) {
    let start = entries[index].ei_block;
    let bound = child_upper_bound(entries, index, upper);
    let end = match bound {
        Some(next) if index + 1 < entries.len() => next - 1,
        _ => u32::MAX,
    };
    (start, end, bound)
}

/// Follow one path, passing the selected child's exclusive bound to both
/// the reader and the next descent. Do not fetch a sibling to validate it.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            exists|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), upper),
        ensures
            #[verifier::proof_note("extent_tree_lookup")]
            tree_spec::node_find_exec(
                read, node, upper, tree_spec::node_fuel(node), lblock, state, ret.0, ret.1,
            ),
            match ret.1 {
                Ok(Some(extent)) => crate::verification::extent_maps_block(extent, lblock),
                _ => true,
            },
            forall|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), upper)
                    ==> match ret.1 {
                        Ok(opt) => tree_spec::model_find_ok(
                            model, tree_spec::node_fuel(node), lblock, opt,
                        ),
                        Err(_) => true,
                    },
        decreases tree_spec::node_header_depth(node)
    )
)]
fn find_in_node_model<C, F>(
    node: &ExtentNode,
    upper: Option<u32>,
    lblock: u32,
    state: C,
    read: &F,
) -> (C, Ext4Result<Option<Ext4Extent>>)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
{
    let (after, result) = match node {
        ExtentNode::Leaf { entries, .. } => (state, find_in_leaf_entries(entries, lblock)),
        ExtentNode::Index { header, entries } => {
            #[cfg(verus_only)]
            proof_decl! {
                let ghost fuel = tree_spec::node_fuel(node);
                let ghost model = choose|m: tree_spec::ExtentTreeModel|
                    #[trigger] tree_spec::node_matches_model(node, m)
                        && tree_spec::model_valid(m)
                        && tree_spec::reads_children_of(read, m, fuel, upper);
            }
            #[cfg(verus_only)]
            proof! {
                assert(header.eh_depth > 0);
                assert(entries@.len() > 0);
                assert(crate::verification::index_entries_strictly_increasing(entries@));
                assert(entries@ == tree_spec::model_index_entries(model));
                assert(tree_spec::model_index_children(model).len() == entries@.len());
            }
            let chosen = select_child_index(entries, lblock);
            let bound = child_upper_bound(entries, chosen, upper);
            let depth = header.eh_depth - 1;
            #[cfg(verus_only)]
            proof! {
                tree_spec::lemma_child_read_requires(read, model, chosen as int, fuel, upper, state);
                assert(tree_spec::model_child_depth(model) == depth);
                assert(tree_spec::model_index_entry(model, chosen as int) == entries@[chosen as int]);
                assert(read.requires((state, entries@[chosen as int], depth, bound)));
            }
            let (next, child) = read(state, entries[chosen], depth, bound);
            match child {
                Err(err) => (next, Err(err)),
                Ok(child) => {
                    #[cfg(verus_only)]
                    proof! {
                        tree_spec::lemma_child_read_ok(
                            read, model, chosen as int, fuel, upper, state, next, child,
                        );
                        assert(tree_spec::node_fuel(&child) == (fuel - 1) as nat);
                        assert(tree_spec::node_matches_model(
                            &child, tree_spec::model_index_child(model, chosen as int),
                        ));
                    }
                    find_in_node_model(&child, bound, lblock, next, read)
                }
            }
        }
    };
    #[cfg(verus_only)]
    proof! {
        let fuel = tree_spec::node_fuel(node);
        assert(tree_spec::node_find_exec(read, node, upper, fuel, lblock, state, after, result));
        if let Ok(found) = result {
            tree_spec::lemma_lookup_success(read, node, upper, lblock, state, after, found);
        }
    }
    (after, result)
}

/// Resolves a validated root through the same lazy lookup used by `find_extent`.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            exists|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), None),
        ensures
            #[verifier::proof_note("extent_tree_block_mapping")]
            tree_spec::node_map_exec(read, node, lblock, state, ret.0, ret.1),
            #[verifier::proof_note("extent_tree_block_mapping")]
            forall|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), None)
                    ==> match ret.1 {
                        Ok(mapping) => tree_spec::model_flat_mapping(
                            model, tree_spec::node_fuel(node), lblock, mapping,
                        ),
                        Err(_) => true,
                    },
    )
)]
pub(super) fn map_block_from_node<C, F>(
    node: &ExtentNode,
    lblock: u32,
    state: C,
    read: &F,
) -> (C, Ext4Result<ExtentBlockMapping>)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
{
    let (state_out, found) = find_in_node_model(node, None, lblock, state, read);
    let result = match found {
        Ok(Some(extent)) => map_extent_block(&extent, lblock),
        Ok(None) => Ok(ExtentBlockMapping::Hole),
        Err(err) => Err(err),
    };
    #[cfg(verus_only)]
    proof! {
        tree_spec::lemma_lookup_mapping(read, node, lblock, state, state_out, found, result);
    }
    (state_out, result)
}

/// Recursive range collection driven by a callback. Child reads stay lazy and
/// in order, children pruned by the query range are skipped without any read,
/// and a failed read keeps its original error, reader state and output prefix.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            exists|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), upper),
        ensures
            #[verifier::proof_note("extent_tree_range_collect")]
            crate::extents_tree::collect_verification::node_collect_exec(
                read, node, upper, tree_spec::node_fuel(node), start_lbn, end_lbn,
                (state, old(out)@), (ret.0, final(out)@), ret.1,
            ),
            ret.1 is Ok ==> ret.1 == Ok(()),
            forall|model: tree_spec::ExtentTreeModel|
                #[trigger] tree_spec::node_matches_model(node, model)
                    && tree_spec::model_valid(model)
                    && tree_spec::reads_children_of(read, model, tree_spec::node_fuel(node), upper)
                    ==> match ret.1 {
                        Ok(()) => final(out)@ == old(out)@ + coverage::model_flat_collect(
                            model, tree_spec::node_fuel(node), start_lbn, end_lbn,
                        ),
                        Err(_) => true,
                    },
        decreases tree_spec::node_header_depth(node)
    )
)]
pub(super) fn collect_runs_in_node_model<C, F>(
    node: &ExtentNode,
    upper: Option<u32>,
    start_lbn: u32,
    end_lbn: u32,
    state: C,
    out: &mut Vec<ExtentRun>,
    read: &F,
) -> (C, Ext4Result<()>)
where
    F: Fn(C, Ext4ExtentIdx, u16, Option<u32>) -> (C, Ext4Result<ExtentNode>),
{
    #[cfg(verus_only)]
    use super::{collect_verification as collect, verification as model};

    if normalize_run_range(start_lbn, end_lbn).is_none() {
        #[cfg(verus_only)]
        proof! {
            collect::lemma_collect_flat(
                read, node, upper, start_lbn, end_lbn, (state, old(out)@), (state, out@),
            );
        }
        return (state, Ok(()));
    }
    #[cfg(verus_only)]
    proof_decl! {
        let ghost compatible = choose|m: model::ExtentTreeModel|
            #[trigger] model::node_matches_model(node, m)
                && model::model_valid(m)
                && model::reads_children_of(read, m, model::node_fuel(node), upper);
    }
    let cursor = match node {
        ExtentNode::Leaf { entries, .. } => {
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::leaf_entries_ordered_nonoverlapping(entries@));
            }
            let mut index = 0usize;
            #[cfg_attr(
                all(feature = "verus", verus_only),
                verus_spec(
                    invariant
                        0 <= index <= entries@.len(),
                        start_lbn <= end_lbn,
                        crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
                        out@ == old(out)@ + model::clipped_runs_prefix(
                            entries@,
                            start_lbn,
                            end_lbn,
                            index as nat,
                        ),
                    decreases entries@.len() - index,
                )
            )]
            while index < entries.len() {
                let ext = &entries[index];
                let clipped = clip_initialized_run(ext, start_lbn, end_lbn);
                #[cfg(verus_only)]
                proof! {
                    assert(crate::verification::leaf_entry_valid(entries@[index as int]));
                }
                match clipped {
                    Ok(Some(run)) => {
                        #[cfg(verus_only)]
                        proof! {
                            model::lemma_clipped_run_value_some(
                                entries@[index as int], start_lbn, end_lbn, run,
                            );
                            let prefix = model::clipped_runs_prefix(
                                entries@, start_lbn, end_lbn, index as nat,
                            );
                            assert((old(out)@ + prefix).push(run)
                                =~= old(out)@ + prefix.push(run));
                        }
                        out.push(run);
                    }
                    Ok(None) => {
                        #[cfg(verus_only)]
                        proof! {
                            model::lemma_clipped_run_value_none_from_result(
                                entries@[index as int], start_lbn, end_lbn,
                            );
                        }
                    }
                    Err(err) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(crate::verification::extent_end_representable(entries@[index as int]));
                            assert(false);
                        }
                        return (state, Err(err));
                    }
                }
                index += 1;
            }
            #[cfg(verus_only)]
            proof! {
                assert(collect::node_collect_exec(
                    read, node, upper, model::node_fuel(node), start_lbn, end_lbn,
                    (state, old(out)@), (state, out@), Ok(()),
                ));
            }
            state
        }
        ExtentNode::Index { header, entries } => {
            #[cfg(verus_only)]
            proof! {
                assert(header.eh_depth > 0);
                assert(crate::verification::index_entries_strictly_increasing(entries@));
            }
            let mut cursor = state;
            let mut idx = 0usize;
            #[cfg_attr(
                all(feature = "verus", verus_only),
                verus_spec(
                    invariant
                        0 <= idx <= entries@.len(),
                        start_lbn <= end_lbn,
                        header.eh_depth > 0,
                        match node {
                            ExtentNode::Index { header: h, entries: es } => h == header && es@ == entries@,
                            _ => false,
                        },
                        crate::verification::index_entries_strictly_increasing(entries@),
                        model::node_matches_model(node, compatible),
                        model::model_valid(compatible),
                        model::reads_children_of(read, compatible, model::node_fuel(node), upper),
                        collect::node_collect_children_exec(
                            read, node, upper, idx as nat, model::node_fuel(node), start_lbn, end_lbn,
                            (state, old(out)@), (cursor, out@), Ok(()),
                        ),
                    decreases entries@.len() - idx,
                )
            )]
            while idx < entries.len() {
                let (child_start, child_end, bound) = child_index_range(entries, idx, upper);
                #[cfg(verus_only)]
                proof! {
                    model::lemma_child_index_range_matches_spec(entries@, idx, child_start, child_end);
                }
                if child_end < start_lbn || child_start > end_lbn {
                    #[cfg(verus_only)]
                    proof! {
                        assert(collect::node_collect_children_exec(
                            read, node, upper, (idx + 1) as nat, model::node_fuel(node), start_lbn, end_lbn,
                            (state, old(out)@), (cursor, out@), Ok(()),
                        ));
                    }
                    idx += 1;
                    continue;
                }

                let depth = header.eh_depth - 1;
                #[cfg(verus_only)]
                proof_decl! {
                    let ghost runs_before_child = out@;
                    let ghost cursor_before = cursor;
                }
                #[cfg(verus_only)]
                proof! {
                    model::lemma_child_read_requires(
                        read, compatible, idx as int, model::node_fuel(node), upper, cursor,
                    );
                }
                let (cursor1, child_res) = read(cursor, entries[idx], depth, bound);
                let child = match child_res {
                    Ok(child) => child,
                    Err(err) => {
                        #[cfg(verus_only)]
                        proof! {
                            collect::lemma_collect_visited(
                                read, node, upper, idx as nat, start_lbn, end_lbn,
                                (state, old(out)@), (cursor, runs_before_child),
                                (cursor1, Err(err)), (cursor1, out@), Err(err),
                            );
                            collect::lemma_collect_error(
                                read, node, upper, (idx + 1) as nat, start_lbn, end_lbn,
                                (state, old(out)@), (cursor1, out@), err,
                            );
                        }
                        return (cursor1, Err(err));
                    }
                };
                #[cfg(verus_only)]
                proof! {
                    let fuel = model::node_fuel(node);
                    model::lemma_child_read_ok(
                        read, compatible, idx as int, fuel, upper, cursor, cursor1, child,
                    );
                    assert(model::node_fuel(&child) == (fuel - 1) as nat);
                    assert(model::node_matches_model(
                        &child, model::model_index_child(compatible, idx as int),
                    ));
                }
                let (cursor2, result) = collect_runs_in_node_model(
                    &child, bound, start_lbn, end_lbn, cursor1, &mut *out, read,
                );
                #[cfg(verus_only)]
                proof! {
                    collect::lemma_collect_visited(
                        read, node, upper, idx as nat, start_lbn, end_lbn,
                        (state, old(out)@), (cursor_before, runs_before_child),
                        (cursor1, Ok(child)), (cursor2, out@), result,
                    );
                }
                if let Err(err) = result {
                    #[cfg(verus_only)]
                    proof! {
                        collect::lemma_collect_error(
                            read, node, upper, (idx + 1) as nat, start_lbn, end_lbn,
                            (state, old(out)@), (cursor2, out@), err,
                        );
                    }
                    return (cursor2, Err(err));
                }
                cursor = cursor2;
                idx += 1;
            }
            #[cfg(verus_only)]
            proof! {
                assert(collect::node_collect_exec(
                    read, node, upper, model::node_fuel(node), start_lbn, end_lbn,
                    (state, old(out)@), (cursor, out@), Ok(()),
                ));
            }
            cursor
        }
    };
    #[cfg(verus_only)]
    proof! {
        collect::lemma_collect_flat(
            read, node, upper, start_lbn, end_lbn, (state, old(out)@), (cursor, out@),
        );
    }
    (cursor, Ok(()))
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> ExtentTree<'a> {
    /// Parses and validates one serialized extent-tree node.
    ///
    /// Returns a corrupted-metadata error if the header is truncated, has an
    /// invalid magic value or geometry, or if its entries are truncated,
    /// overlapping, out of order, or contain out-of-range lengths.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                #[verifier::proof_note("extent_node_parse_is_total")]
                super::verification::parse_node_ensures(bytes@, ret)
        )
    )]
    pub fn parse_node(bytes: &[u8]) -> Ext4Result<ExtentNode> {
        Self::parse_node_from_bytes(bytes)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                #[verifier::proof_note("extent_node_parse_is_total")]
                super::verification::parse_node_ensures(bytes@, ret)
        )
    )]
    pub(super) fn parse_node_from_bytes(bytes: &[u8]) -> Ext4Result<ExtentNode> {
        let hdr_size = 12usize;
        if bytes.len() < hdr_size {
            return Err(Ext4Error::corrupted().with_operation("extent:header_truncated"));
        }

        let header = Ext4ExtentHeader::decode_disk_bytes(&bytes[..hdr_size]);
        #[cfg(verus_only)]
        proof! {
            crate::extents_tree::verification::lemma_header_decode_full(bytes@, header);
        }
        if header.eh_magic != 0xF30A {
            #[cfg(verus_only)]
            proof! {
                assert(!crate::extents_tree::verification::node_layout_valid(bytes@));
            }
            return Err(Ext4Error::corrupted().with_operation("extent:bad_magic"));
        }

        let entries = header.eh_entries as usize;
        let max = header.eh_max as usize;
        let entry_size = 12usize;
        let capacity = (bytes.len() - hdr_size) / entry_size;
        #[cfg(verus_only)]
        proof! {
            assert(bytes@.len() >= 12);
            assert(entries as int == header.eh_entries as int);
            assert(max as int == header.eh_max as int);
            assert(capacity as int == (bytes.len() as int - 12) / 12);
            assert(bytes@.len() == bytes.len() as int);
        }
        if max == 0 || entries > max || max > capacity || header.eh_depth > 5 {
            #[cfg(verus_only)]
            proof! {
                assert(!crate::extents_tree::verification::node_layout_valid(bytes@));
            }
            return Err(Ext4Error::corrupted().with_operation("extent:header_geometry"));
        }
        if header.eh_depth > 0 && entries == 0 {
            #[cfg(verus_only)]
            proof! {
                assert(!crate::extents_tree::verification::node_layout_valid(bytes@));
            }
            return Err(Ext4Error::corrupted().with_operation("extent:empty_index"));
        }

        let mut offset = 12usize;

        if header.eh_depth == 0 {
            let mut vec: Vec<Ext4Extent> = Vec::with_capacity(entries);
            let mut i = 0usize;
            #[cfg_attr(
                all(feature = "verus", verus_only),
                verus_spec(
                    invariant
                        i as int <= entries as int,
                        offset as int == 12 + i as int * 12,
                        offset as int <= bytes@.len(),
                        offset as int + (entries as int - i as int) * 12 <= bytes@.len(),
                        vec@.len() == i as int,
                        forall|j: int|
                            0 <= j < i as int
                                ==> vec@[j] == crate::extents_tree::verification::decoded_leaf_extent(
                                    bytes@,
                                    12 + 12 * j,
                                ),
                    decreases entries - i
                )
            )]
            while i < entries {
                #[cfg(verus_only)]
                proof! {
                    assert(i < entries);
                    assert(entries as int - i as int >= 1);
                    assert((entries as int - i as int) * 12 >= 12)
                        by (nonlinear_arith)
                        requires entries as int - i as int >= 1;
                    assert(offset as int + 12 <= bytes@.len());
                }
                if bytes.len() - offset < 12 {
                    return Err(Ext4Error::corrupted().with_operation("extent:entry_truncated"));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(offset as int + 12 <= bytes@.len());
                }
                let et = Ext4Extent::decode_disk_bytes(&bytes[offset..offset + 12]);
                #[cfg(verus_only)]
                proof! {
                    assert(offset as int + 12 <= bytes@.len());
                    assert(offset as int == 12 + 12 * (i as int));
                    crate::extents_tree::verification::lemma_extent_decode_full(
                        bytes@,
                        offset as int,
                        et,
                    );
                }
                vec.push(et);
                #[cfg(verus_only)]
                proof! {
                    assert(vec@[i as int] == et);
                    assert(vec@[i as int]
                        == crate::extents_tree::verification::decoded_leaf_extent(
                            bytes@,
                            12 + 12 * (i as int),
                        ));
                }
                offset += 12;
                i += 1;
            }
            match Self::validate_leaf_entries(&vec) {
                Ok(()) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vec@.len() == entries as int);
                        crate::extents_tree::verification::lemma_decoded_leaf_layout_equiv(
                            bytes@,
                            entries as int,
                            vec@,
                        );
                        assert(crate::extents_tree::verification::node_layout_valid(bytes@));
                    }
                    let node = ExtentNode::Leaf {
                        header,
                        entries: vec,
                    };
                    #[cfg(verus_only)]
                    proof! {
                        assert(tree_spec::accepted_parse_node_valid(&node, capacity as int));
                        assert(tree_spec::parsed_node_matches_bytes(bytes@, &node));
                    }
                    Ok(node)
                }
                Err(error) => {
                    #[cfg(verus_only)]
                    proof! {
                        crate::extents_tree::verification::lemma_decoded_leaf_layout_equiv(
                            bytes@,
                            entries as int,
                            vec@,
                        );
                        assert(!crate::verification::leaf_entries_ordered_nonoverlapping(vec@));
                        assert(!crate::extents_tree::verification::node_layout_valid(bytes@));
                    }
                    Err(error)
                }
            }
        } else {
            let mut vec: Vec<Ext4ExtentIdx> = Vec::with_capacity(entries);
            let mut i = 0usize;
            #[cfg_attr(
                all(feature = "verus", verus_only),
                verus_spec(
                    invariant
                        i as int <= entries as int,
                        offset as int == 12 + i as int * 12,
                        offset as int <= bytes@.len(),
                        offset as int + (entries as int - i as int) * 12 <= bytes@.len(),
                        vec@.len() == i as int,
                        forall|j: int|
                            0 <= j < i as int
                                ==> vec@[j] == crate::extents_tree::verification::decoded_index_entry(
                                    bytes@,
                                    12 + 12 * j,
                                ),
                    decreases entries - i
                )
            )]
            while i < entries {
                #[cfg(verus_only)]
                proof! {
                    assert(i < entries);
                    assert(entries as int - i as int >= 1);
                    assert((entries as int - i as int) * 12 >= 12)
                        by (nonlinear_arith)
                        requires entries as int - i as int >= 1;
                    assert(offset as int + 12 <= bytes@.len());
                }
                if bytes.len() - offset < 12 {
                    return Err(Ext4Error::corrupted().with_operation("extent:index_truncated"));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(offset as int + 12 <= bytes@.len());
                }
                let idx = Ext4ExtentIdx::decode_disk_bytes(&bytes[offset..offset + 12]);
                #[cfg(verus_only)]
                proof! {
                    assert(offset as int + 12 <= bytes@.len());
                    assert(offset as int == 12 + 12 * (i as int));
                    crate::extents_tree::verification::lemma_index_decode_full(
                        bytes@,
                        offset as int,
                        idx,
                    );
                }
                vec.push(idx);
                #[cfg(verus_only)]
                proof! {
                    assert(vec@[i as int] == idx);
                    assert(vec@[i as int]
                        == crate::extents_tree::verification::decoded_index_entry(
                            bytes@,
                            12 + 12 * (i as int),
                        ));
                }
                offset += 12;
                i += 1;
            }
            match Self::validate_index_entries(&vec) {
                Ok(()) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vec@.len() == entries as int);
                        crate::extents_tree::verification::lemma_decoded_index_layout_equiv(
                            bytes@,
                            entries as int,
                            vec@,
                        );
                        assert(crate::extents_tree::verification::node_layout_valid(bytes@));
                    }
                    let node = ExtentNode::Index {
                        header,
                        entries: vec,
                    };
                    #[cfg(verus_only)]
                    proof! {
                        assert(tree_spec::accepted_parse_node_valid(&node, capacity as int));
                        assert(tree_spec::parsed_node_matches_bytes(bytes@, &node));
                    }
                    Ok(node)
                }
                Err(error) => {
                    #[cfg(verus_only)]
                    proof! {
                        crate::extents_tree::verification::lemma_decoded_index_layout_equiv(
                            bytes@,
                            entries as int,
                            vec@,
                        );
                        assert(!crate::verification::index_entries_strictly_increasing(vec@));
                        assert(!crate::extents_tree::verification::node_layout_valid(bytes@));
                    }
                    Err(error)
                }
            }
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_leaf_index_validation")]
            super::verification::leaf_validation_ensures(entries@, ret)
        )
    )]
    pub(super) fn validate_leaf_entries(entries: &[Ext4Extent]) -> Ext4Result<()> {
        let mut previous_end: Option<u32> = None;
        let mut i = 0usize;
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    0 <= i <= entries@.len(),
                    crate::verification::leaf_prefix_ordered(entries@, i as int),
                    crate::verification::leaf_previous_end_matches(
                        entries@,
                        i as int,
                        previous_end,
                    ),
                decreases entries@.len() - i
            )
        )]
        while i < entries.len() {
            let extent = &entries[i];
            let len = extent.len();
            #[cfg(verus_only)]
            proof! {
                assert(0 <= i < entries@.len());
                assert(entries@[i as int] == *extent);
                assert(len == crate::verification::extent_len(entries@[i as int]));
            }
            if len == 0 {
                #[cfg(verus_only)]
                proof! {
                    assert(!crate::verification::leaf_entry_valid(entries@[i as int]));
                    crate::verification::lemma_leaf_entry_invalid_breaks_order(
                        entries@,
                        i as int,
                    );
                }
                return Err(Ext4Error::corrupted().with_operation("extent:zero_length"));
            }
            let logical_end = match extent.ee_block.checked_add(len) {
                Some(value) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(value as int
                            == entries@[i as int].ee_block as int
                                + crate::verification::extent_len(entries@[i as int]) as int);
                    }
                    value
                }
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(entries@[i as int].ee_block as int
                            + crate::verification::extent_len(entries@[i as int]) as int
                            > u32::MAX as int);
                        assert(!crate::verification::leaf_entry_valid(entries@[i as int]));
                        crate::verification::lemma_leaf_entry_invalid_breaks_order(
                            entries@,
                            i as int,
                        );
                    }
                    return Err(Ext4Error::corrupted().with_operation("extent:logical_overflow"));
                }
            };
            let start_block = extent.start_block();
            if start_block.checked_add(len as u64).is_none() {
                #[cfg(verus_only)]
                proof! {
                    crate::verification::lemma_extent_physical_start_bound(*extent);
                    assert(start_block
                        == crate::verification::extent_physical_raw(*extent));
                    assert(start_block as nat
                        == crate::verification::extent_physical_start(*extent));
                    assert(start_block as nat <= Ext4Extent::MAX_PHYSICAL_START as nat);
                    assert(len <= 32768u32);
                    assert(Ext4Extent::MAX_PHYSICAL_START as nat + 32768 <= u64::MAX as nat);
                    assert(false);
                }
                return Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"));
            }
            if let Some(end) = previous_end {
                if extent.ee_block < end {
                    #[cfg(verus_only)]
                    proof! {
                        assert(i > 0);
                        assert(crate::verification::leaf_previous_end_matches(
                            entries@,
                            i as int,
                            previous_end,
                        ));
                        assert(end as int
                            == entries@[i as int - 1].ee_block as int
                                + crate::verification::extent_len(
                                    entries@[i as int - 1],
                                ) as int);
                        assert(entries@[i as int - 1].ee_block as int
                                + crate::verification::extent_len(
                                    entries@[i as int - 1],
                                ) as int
                            > entries@[i as int].ee_block as int);
                        crate::verification::lemma_leaf_pair_overlap_breaks_order(
                            entries@,
                            i as int - 1,
                            i as int,
                        );
                    }
                    return Err(Ext4Error::corrupted().with_operation("extent:overlap_or_order"));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(end as int
                        == entries@[i as int - 1].ee_block as int
                            + crate::verification::extent_len(entries@[i as int - 1]) as int);
                    assert(entries@[i as int - 1].ee_block as int
                            + crate::verification::extent_len(entries@[i as int - 1]) as int
                        <= entries@[i as int].ee_block as int);
                }
            }
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::leaf_entry_valid(entries@[i as int]));
                crate::verification::lemma_leaf_prefix_extend(entries@, i as int);
            }
            previous_end = Some(logical_end);
            i += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::leaf_entries_ordered_nonoverlapping(entries@));
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_leaf_index_validation")]
            super::verification::index_validation_ensures(entries@, ret)
        )
    )]
    pub(super) fn validate_index_entries(entries: &[Ext4ExtentIdx]) -> Ext4Result<()> {
        let mut previous_key: Option<u32> = None;
        let mut i = 0usize;
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    0 <= i <= entries@.len(),
                    crate::verification::index_prefix_ordered(entries@, i as int),
                    crate::verification::index_previous_key_matches(
                        entries@,
                        i as int,
                        previous_key,
                    ),
                decreases entries@.len() - i
            )
        )]
        while i < entries.len() {
            let index = &entries[i];
            #[cfg(verus_only)]
            proof! {
                assert(0 <= i < entries@.len());
                assert(entries@[i as int] == *index);
            }
            if let Some(key) = previous_key {
                if index.ei_block <= key {
                    #[cfg(verus_only)]
                    proof! {
                        assert(i > 0);
                        assert(crate::verification::index_previous_key_matches(
                            entries@,
                            i as int,
                            previous_key,
                        ));
                        assert(key == entries@[i as int - 1].ei_block);
                        assert(entries@[i as int - 1].ei_block
                            >= entries@[i as int].ei_block);
                        crate::verification::lemma_index_order_breaks(
                            entries@,
                            i as int - 1,
                            i as int,
                        );
                    }
                    return Err(Ext4Error::corrupted().with_operation("extent:index_order"));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(key == entries@[i as int - 1].ei_block);
                    assert(entries@[i as int - 1].ei_block
                        < entries@[i as int].ei_block);
                }
            }
            #[cfg(verus_only)]
            proof! {
                crate::verification::lemma_index_prefix_extend(entries@, i as int);
            }
            previous_key = Some(index.ei_block);
            i += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::index_entries_strictly_increasing(entries@));
        }
        Ok(())
    }
}

impl<'a> ExtentTree<'a> {
    /// Maximum on-disk extent-tree depth accepted by Linux ext4.
    pub const MAX_DEPTH: u16 = 5;

    /// Finds the extent covering `lblock`, if any.
    pub fn find_extent<B: BlockIo>(
        &mut self,
        dev: &mut Jbd2Dev<B>,
        lblock: u32,
    ) -> Ext4Result<Option<Ext4Extent>> {
        self.find_extent_with_reader(dev, lblock)
    }

    fn find_extent_with_reader<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        lblock: u32,
    ) -> Ext4Result<Option<Ext4Extent>> {
        let root = self.load_query_root(dev)?;
        self.find_in_node(dev, &root, lblock)
    }

    fn load_query_root<R: MetadataBlockRead>(&self, dev: &R) -> Ext4Result<ExtentNode> {
        let root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, dev.total_blocks(), true)?;
        Ok(root)
    }

    /// Finds the extent covering `lblock`, or the first extent after it.
    pub(crate) fn find_extent_at_or_after<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        lblock: u32,
    ) -> Ext4Result<Option<Ext4Extent>> {
        let root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, dev.total_blocks(), true)?;
        self.find_at_or_after_in_node(dev, &root, lblock, None)
    }

    /// Returns the external leaf block that owns `lblock`; inline leaves have
    /// no block identity.
    pub(crate) fn external_leaf_block<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        lblock: u32,
    ) -> Ext4Result<Option<AbsoluteBN>> {
        let root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, dev.total_blocks(), true)?;
        self.external_leaf_block_in_node(dev, &root, lblock, None, None)
    }

    /// Resolves one logical block without collapsing unwritten extents into holes.
    pub fn map_block<B: BlockIo>(
        &mut self,
        dev: &mut Jbd2Dev<B>,
        lblock: u32,
    ) -> Ext4Result<ExtentBlockMapping> {
        self.map_block_with_reader(dev, lblock)
    }

    pub(crate) fn map_block_with_reader<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        lblock: u32,
    ) -> Ext4Result<ExtentBlockMapping> {
        let root = self.load_query_root(dev)?;
        let state = NodeReadState { tree: self, dev };
        map_block_from_node(&root, lblock, state, &NodeReadState::read).1
    }

    /// Returns initialized extents intersecting the inclusive logical range
    /// `start_lbn..=end_lbn`.
    ///
    /// Returned runs are clipped to the requested range and exclude holes and
    /// unwritten extents. An empty range or `start_lbn > end_lbn` yields an
    /// empty vector. Validation, I/O, and overflow failures are returned as
    /// errors.
    pub fn initialized_runs_in_range<B: BlockIo>(
        &mut self,
        dev: &mut Jbd2Dev<B>,
        start_lbn: u32,
        end_lbn: u32,
    ) -> Ext4Result<Vec<ExtentRun>> {
        self.initialized_runs_with_reader(dev, start_lbn, end_lbn)
    }

    pub(crate) fn initialized_runs_with_reader<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        start_lbn: u32,
        end_lbn: u32,
    ) -> Ext4Result<Vec<ExtentRun>> {
        let Some((start_lbn, end_lbn)) = normalize_run_range(start_lbn, end_lbn) else {
            return Ok(Vec::new());
        };
        let root = self.load_query_root(dev)?;
        let mut runs = Vec::new();
        self.collect_runs_in_node(dev, &root, start_lbn, end_lbn, &mut runs)?;
        Ok(runs)
    }

    /// Returns every initialized or unwritten extent in logical order.
    pub(crate) fn all_extents<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
    ) -> Ext4Result<Vec<Ext4Extent>> {
        let root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, dev.total_blocks(), true)?;

        fn collect<R: MetadataBlockRead>(
            tree: &ExtentTree<'_>,
            dev: &mut R,
            node: &ExtentNode,
            upper: Option<u32>,
            output: &mut Vec<Ext4Extent>,
        ) -> Ext4Result<()> {
            match node {
                ExtentNode::Leaf { entries, .. } => output.extend_from_slice(entries),
                ExtentNode::Index { header, entries } => {
                    for (pos, index) in entries.iter().enumerate() {
                        let bound = child_upper_bound(entries, pos, upper);
                        let child = tree.read_child_node(dev, index, header.eh_depth - 1, bound)?;
                        collect(tree, dev, &child, bound, output)?;
                    }
                }
            }
            Ok(())
        }

        let mut extents = Vec::new();
        collect(self, dev, &root, None, &mut extents)?;
        Ok(extents)
    }

    /// Recursively searches one node for the extent covering `lblock`.
    pub(super) fn find_in_node<R: MetadataBlockRead>(
        &mut self,
        dev: &mut R,
        node: &ExtentNode,
        lblock: u32,
    ) -> Ext4Result<Option<Ext4Extent>> {
        let state = NodeReadState { tree: self, dev };
        find_in_node_model(node, None, lblock, state, &NodeReadState::read).1
    }

    pub(super) fn find_at_or_after_in_node<R: MetadataBlockRead>(
        &self,
        dev: &mut R,
        node: &ExtentNode,
        lblock: u32,
        upper: Option<u32>,
    ) -> Ext4Result<Option<Ext4Extent>> {
        match node {
            ExtentNode::Leaf { entries, .. } => {
                for extent in entries {
                    let end = extent.ee_block.checked_add(extent.len()).ok_or_else(|| {
                        Ext4Error::corrupted().with_operation("extent:logical_overflow")
                    })?;
                    if end > lblock {
                        return Ok(Some(*extent));
                    }
                }
                Ok(None)
            }
            ExtentNode::Index { header, entries } => {
                let partition = entries.partition_point(|index| index.ei_block <= lblock);
                let first = partition.saturating_sub(1);
                for (pos, index) in entries.iter().enumerate().skip(first) {
                    let bound = child_upper_bound(entries, pos, upper);
                    let child = self.read_child_node(dev, index, header.eh_depth - 1, bound)?;
                    if let Some(extent) =
                        self.find_at_or_after_in_node(dev, &child, lblock, bound)?
                    {
                        return Ok(Some(extent));
                    }
                }
                Ok(None)
            }
        }
    }

    fn external_leaf_block_in_node<R: MetadataBlockRead>(
        &self,
        dev: &mut R,
        node: &ExtentNode,
        lblock: u32,
        physical_node: Option<AbsoluteBN>,
        upper: Option<u32>,
    ) -> Ext4Result<Option<AbsoluteBN>> {
        match node {
            ExtentNode::Leaf { entries, .. } => {
                let owns_block = entries.iter().any(|extent| {
                    extent.ee_block <= lblock
                        && lblock < extent.ee_block.saturating_add(extent.len())
                });
                if owns_block {
                    Ok(physical_node)
                } else {
                    Err(Ext4Error::corrupted().with_operation("extent:leaf_mapping_missing"))
                }
            }
            ExtentNode::Index { header, entries } => {
                let partition = entries.partition_point(|index| index.ei_block <= lblock);
                let position = partition.saturating_sub(1);
                let index = entries
                    .get(position)
                    .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:empty_index"))?;
                let child_block = AbsoluteBN::new(
                    (u64::from(index.ei_leaf_hi) << 32) | u64::from(index.ei_leaf_lo),
                );
                let bound = child_upper_bound(entries, position, upper);
                let child = self.read_child_node(dev, index, header.eh_depth - 1, bound)?;
                self.external_leaf_block_in_node(dev, &child, lblock, Some(child_block), bound)
            }
        }
    }

    pub(super) fn collect_runs_in_node<R: MetadataBlockRead>(
        &self,
        dev: &mut R,
        node: &ExtentNode,
        start_lbn: u32,
        end_lbn: u32,
        out: &mut Vec<ExtentRun>,
    ) -> Ext4Result<()> {
        let state = NodeReadState { tree: self, dev };
        collect_runs_in_node_model(
            node,
            None,
            start_lbn,
            end_lbn,
            state,
            out,
            &NodeReadState::read,
        )
        .1
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::{rc::Rc, vec, vec::Vec};
    use core::cell::Cell;

    use super::*;
    use crate::{
        blockdev::{BlockIo, Jbd2Dev, TransactionCredits},
        bmalloc::{AbsoluteBN, InodeNumber},
        config::BLOCK_SIZE,
        disknode::Ext4Timestamp,
        error::{ErrorContext, Ext4Error, Ext4Result},
        ext4::{Ext4FileSystem, mkfs},
        loopfile::resolve_inode_block,
        superblock::Ext4Superblock,
    };

    struct MemBlockDev {
        data: Vec<u8>,
        total_blocks: u64,
        now: Cell<i64>,
        fail_write_block: Rc<Cell<Option<u64>>>,
    }

    impl MemBlockDev {
        fn new(total_blocks: u64) -> Self {
            Self {
                data: vec![0; total_blocks as usize * BLOCK_SIZE],
                total_blocks,
                now: Cell::new(1_700_000_000),
                fail_write_block: Rc::new(Cell::new(None)),
            }
        }
    }

    impl BlockIo for MemBlockDev {
        fn write(
            &mut self,
            buffer: &[u8],
            block_id: crate::io::SectorId,
            count: u32,
        ) -> Ext4Result<()> {
            if self.fail_write_block.get() == Some(block_id.raw()) {
                self.fail_write_block.set(None);
                return Err(Ext4Error::io().with_operation("test:injected_write"));
            }
            let required = BLOCK_SIZE * count as usize;
            if buffer.len() < required {
                return Err(Ext4Error::buffer_too_small(buffer.len(), required));
            }
            let start = block_id.as_usize()? * BLOCK_SIZE;
            let end = start + required;
            self.data[start..end].copy_from_slice(&buffer[..required]);
            Ok(())
        }

        fn read(
            &mut self,
            buffer: &mut [u8],
            block_id: crate::io::SectorId,
            count: u32,
        ) -> Ext4Result<()> {
            let required = BLOCK_SIZE * count as usize;
            if buffer.len() < required {
                return Err(Ext4Error::buffer_too_small(buffer.len(), required));
            }
            let start = block_id.as_usize()? * BLOCK_SIZE;
            let end = start + required;
            buffer[..required].copy_from_slice(&self.data[start..end]);
            Ok(())
        }

        fn geometry(&self) -> crate::io::DeviceGeometry {
            crate::io::DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
        }

        fn capabilities(&self) -> crate::io::DeviceCapabilities {
            crate::io::DeviceCapabilities {
                read_only: { false },

                flush: true,

                ..crate::io::DeviceCapabilities::default()
            }
        }

        fn flush(&mut self) -> crate::Ext4Result<()> {
            Ok(())
        }
    }

    impl crate::runtime::Clock for MemBlockDev {
        fn now(&self) -> Ext4Result<Ext4Timestamp> {
            let sec = self.now.get();
            self.now.set(sec + 1);
            Ok(Ext4Timestamp::new(sec, 0))
        }
    }

    fn setup_fs(total_blocks: u64) -> (Jbd2Dev<MemBlockDev>, Ext4FileSystem) {
        let dev = MemBlockDev::new(total_blocks);
        let mut jbd = Jbd2Dev::initial_jbd2dev(0, dev, false);
        mkfs(&mut jbd).unwrap();
        let fs = Ext4FileSystem::mount(&mut jbd).unwrap();
        (jbd, fs)
    }

    fn setup_journaled_fs(total_blocks: u64) -> (Jbd2Dev<MemBlockDev>, Ext4FileSystem) {
        let dev = MemBlockDev::new(total_blocks);
        let mut jbd = Jbd2Dev::initial_jbd2dev(0, dev, true);
        mkfs(&mut jbd).unwrap();
        let fs = Ext4FileSystem::mount(&mut jbd).unwrap();
        (jbd, fs)
    }

    fn setup_fault_fs(
        total_blocks: u64,
    ) -> (Jbd2Dev<MemBlockDev>, Ext4FileSystem, Rc<Cell<Option<u64>>>) {
        let dev = MemBlockDev::new(total_blocks);
        let fail_write_block = Rc::clone(&dev.fail_write_block);
        let mut jbd = Jbd2Dev::initial_jbd2dev(0, dev, false);
        mkfs(&mut jbd).unwrap();
        let fs = Ext4FileSystem::mount(&mut jbd).unwrap();
        (jbd, fs, fail_write_block)
    }

    fn new_extent_inode() -> Ext4Inode {
        let mut inode = Ext4Inode::default();
        inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
        inode.write_extend_header();
        inode
    }

    fn alloc_contiguous<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        count: u32,
    ) -> AbsoluteBN {
        let first = fs.alloc_block(dev).unwrap();
        let mut prev = first;
        for _ in 1..count {
            let next = fs.alloc_block(dev).unwrap();
            assert_eq!(next, prev.checked_add(1).unwrap());
            prev = next;
        }
        first
    }

    fn build_single_external_leaf_root<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        inode: &mut Ext4Inode,
    ) -> (AbsoluteBN, AbsoluteBN, u64, bool) {
        let data_start = alloc_contiguous(fs, dev, 4);
        let child_block = fs.alloc_block(dev).unwrap();
        let sectors_per_block = (BLOCK_SIZE / 512) as u64;
        let huge_file_feature = fs
            .superblock
            .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
        inode
            .set_blocks_count(5 * sectors_per_block, BLOCK_SIZE as u32, huge_file_feature)
            .unwrap();

        let child = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size() - 4) / Ext4Extent::disk_size())
                    as u16,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: vec![Ext4Extent::new(0, data_start.raw(), 2)],
        };
        let root = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: vec![Ext4ExtentIdx {
                ei_block: 0,
                ei_leaf_lo: child_block.raw() as u32,
                ei_leaf_hi: (child_block.raw() >> 32) as u16,
                ei_unused: 0,
            }],
        };
        let mut tree = ExtentTree::new(inode, BLOCK_SIZE);
        tree.write_node_to_block(dev, child_block, &child).unwrap();
        tree.store_root_to_inode(&root).unwrap();
        (
            data_start,
            child_block,
            sectors_per_block,
            huge_file_feature,
        )
    }

    fn raw_leaf(extents: &[Ext4Extent], depth: u16) -> [u8; 60] {
        let mut bytes = [0u8; 60];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: extents.len() as u16,
            eh_max: 4,
            eh_depth: depth,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
        for (slot, extent) in extents.iter().enumerate() {
            let start = Ext4ExtentHeader::disk_size() + slot * Ext4Extent::disk_size();
            extent.to_disk_bytes(&mut bytes[start..start + Ext4Extent::disk_size()]);
        }
        bytes
    }

    fn raw_index(depth: u16) -> [u8; 60] {
        let mut bytes = [0u8; 60];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: depth,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
        Ext4ExtentIdx {
            ei_block: 0,
            ei_leaf_lo: 100,
            ei_leaf_hi: 0,
            ei_unused: 0,
        }
        .to_disk_bytes(
            &mut bytes[Ext4ExtentHeader::disk_size()
                ..Ext4ExtentHeader::disk_size() + Ext4ExtentIdx::disk_size()],
        );
        bytes
    }

    fn write_raw_inline_node(inode: &mut Ext4Inode, bytes: &[u8; 60]) {
        for (word, raw) in inode.i_block.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*raw);
        }
    }

    #[test]
    fn checked_codec_rejects_unordered_and_overlapping_extents() {
        let unordered = raw_leaf(&[Ext4Extent::new(8, 200, 2), Ext4Extent::new(3, 100, 2)], 0);
        assert!(ExtentTree::parse_node(&unordered).is_err());

        let overlapping = raw_leaf(&[Ext4Extent::new(3, 100, 4), Ext4Extent::new(6, 200, 2)], 0);
        assert!(ExtentTree::parse_node(&overlapping).is_err());

        let mut unordered_index = [0u8; 60];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 2,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut unordered_index[..Ext4ExtentHeader::disk_size()]);
        for (slot, key) in [8, 3].into_iter().enumerate() {
            let offset = Ext4ExtentHeader::disk_size() + slot * Ext4ExtentIdx::disk_size();
            Ext4ExtentIdx {
                ei_block: key,
                ei_leaf_lo: 100 + slot as u32,
                ei_leaf_hi: 0,
                ei_unused: 0,
            }
            .to_disk_bytes(&mut unordered_index[offset..offset + Ext4ExtentIdx::disk_size()]);
        }
        assert!(ExtentTree::parse_node(&unordered_index).is_err());
    }

    #[test]
    fn checked_codec_rejects_zero_length_logical_overflow_and_excess_depth() {
        let zero_length = raw_leaf(
            &[Ext4Extent {
                ee_block: 1,
                ee_len: 0,
                ee_start_hi: 0,
                ee_start_lo: 100,
            }],
            0,
        );
        assert!(ExtentTree::parse_node(&zero_length).is_err());

        let logical_overflow = raw_leaf(&[Ext4Extent::new(u32::MAX, 100, 2)], 0);
        assert!(ExtentTree::parse_node(&logical_overflow).is_err());

        assert!(ExtentTree::parse_node(&raw_index(5)).is_ok());
        for excessive_depth in [6, 32, 33] {
            assert!(ExtentTree::parse_node(&raw_index(excessive_depth)).is_err());
        }
    }

    #[test]
    fn malformed_inline_root_is_corruption_not_a_hole() {
        let (mut dev, _fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        inode.i_block[0] = 0;

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        assert!(tree.find_extent(&mut dev, 0).is_err());
    }

    #[test]
    fn traversal_rejects_child_depth_mismatch_and_physical_range() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let child_block = fs.alloc_block(&mut dev).unwrap();

        let mut malformed_child = [0u8; 60];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut malformed_child[..Ext4ExtentHeader::disk_size()]);
        Ext4ExtentIdx {
            ei_block: 0,
            ei_leaf_lo: child_block.raw() as u32,
            ei_leaf_hi: (child_block.raw() >> 32) as u16,
            ei_unused: 0,
        }
        .to_disk_bytes(
            &mut malformed_child[Ext4ExtentHeader::disk_size()
                ..Ext4ExtentHeader::disk_size() + Ext4ExtentIdx::disk_size()],
        );
        dev.read_block(child_block).unwrap();
        dev.buffer_mut()[..malformed_child.len()].copy_from_slice(&malformed_child);
        dev.write_block(child_block, false).unwrap();

        let mut inode = new_extent_inode();
        let root = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: vec![Ext4ExtentIdx {
                ei_block: 0,
                ei_leaf_lo: child_block.raw() as u32,
                ei_leaf_hi: (child_block.raw() >> 32) as u16,
                ei_unused: 0,
            }],
        };
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.store_root_to_inode(&root).unwrap();
        }
        assert!(
            ExtentTree::new(&mut inode, BLOCK_SIZE)
                .find_extent(&mut dev, 0)
                .is_err()
        );

        let mut out_of_range_inode = new_extent_inode();
        let out_of_range = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: vec![Ext4Extent::new(0, dev.total_blocks(), 1)],
        };
        {
            let mut tree = ExtentTree::new(&mut out_of_range_inode, BLOCK_SIZE);
            tree.store_root_to_inode(&out_of_range).unwrap();
        }
        assert!(
            ExtentTree::new(&mut out_of_range_inode, BLOCK_SIZE)
                .find_extent(&mut dev, 0)
                .is_err()
        );
    }

    #[test]
    fn traversal_rejects_extent_into_system_metadata() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let inode_num = InodeNumber::new(12).unwrap();
        let mut inode = new_extent_inode();
        let block_bitmap = fs.group_descs[0].block_bitmap();
        let root = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: vec![Ext4Extent::new(0, block_bitmap, 1)],
        };
        ExtentTree::new(&mut inode, BLOCK_SIZE)
            .store_root_to_inode(&root)
            .unwrap();

        let error = ExtentTree::with_filesystem(&mut inode, &fs, inode_num)
            .find_extent(&mut dev, 0)
            .expect_err("ordinary inode must not map the block bitmap");
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation {
                op: "extent:system_metadata",
            })
        );

        fs.set_block_validity(&mut dev, false).unwrap();
        let extent = ExtentTree::with_filesystem(&mut inode, &fs, inode_num)
            .find_extent(&mut dev, 0)
            .expect("noblock_validity must bypass the system-zone index")
            .expect("crafted extent must remain present");
        assert_eq!(extent.start_block(), block_bitmap);

        fs.set_block_validity(&mut dev, true).unwrap();
        let error = ExtentTree::with_filesystem(&mut inode, &fs, inode_num)
            .find_extent(&mut dev, 0)
            .expect_err("reenabling block validity must rebuild the system-zone index");
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation {
                op: "extent:system_metadata",
            })
        );
    }

    #[test]
    fn journal_inode_alone_may_map_its_protected_blocks() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let journal_ino = InodeNumber::new(fs.superblock.s_journal_inum).unwrap();
        let mut journal_inode = fs.get_inode_by_num(&mut dev, journal_ino).unwrap();
        let journal_first = resolve_inode_block(&fs, &mut dev, journal_ino, &mut journal_inode, 0)
            .unwrap()
            .expect("journal must have a first block");

        let ordinary_ino = InodeNumber::new(12).unwrap();
        let mut ordinary_inode = new_extent_inode();
        let root = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: vec![Ext4Extent::new(0, journal_first.raw(), 1)],
        };
        ExtentTree::new(&mut ordinary_inode, BLOCK_SIZE)
            .store_root_to_inode(&root)
            .unwrap();

        let error = ExtentTree::with_filesystem(&mut ordinary_inode, &fs, ordinary_ino)
            .find_extent(&mut dev, 0)
            .expect_err("ordinary inode must not reuse an internal-journal block");
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation {
                op: "extent:system_metadata",
            })
        );
    }

    #[test]
    fn inline_root_store_rejects_overcapacity_without_mutating_inode() {
        let mut inode = new_extent_inode();
        let original = inode.i_block;
        let node = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 5,
                eh_max: 5,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: (0..5)
                .map(|slot| Ext4Extent::new(slot * 2, 100 + u64::from(slot), 1))
                .collect(),
        };

        let error = ExtentTree::new(&mut inode, BLOCK_SIZE)
            .store_root_to_inode(&node)
            .expect_err("five entries cannot fit the inode-inline root");
        assert!(error.is_corruption());
        assert_eq!(inode.i_block, original);
    }

    #[test]
    fn external_extent_node_checksum_is_verified_before_traversal() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let data_block = fs.alloc_block(&mut dev).unwrap();
        let child_block = fs.alloc_block(&mut dev).unwrap();
        let inode_num = InodeNumber::new(12).unwrap();
        let mut inode = new_extent_inode();
        inode.i_generation = 0x1234_5678;

        let child = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size() - 4) / Ext4Extent::disk_size())
                    as u16,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: vec![Ext4Extent::new(0, data_block.raw(), 1)],
        };
        let root = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: vec![Ext4ExtentIdx {
                ei_block: 0,
                ei_leaf_lo: child_block.raw() as u32,
                ei_leaf_hi: (child_block.raw() >> 32) as u16,
                ei_unused: 0,
            }],
        };

        {
            let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, inode_num);
            tree.write_node_to_block(&mut dev, child_block, &child)
                .unwrap();
            tree.store_root_to_inode(&root).unwrap();
            assert_eq!(
                tree.find_extent(&mut dev, 0)
                    .unwrap()
                    .expect("mapped extent")
                    .start_block(),
                data_block.raw()
            );
        }

        dev.read_block(child_block).unwrap();
        dev.buffer_mut()[BLOCK_SIZE - 1] ^= 0x80;
        dev.write_block(child_block, false).unwrap();

        let error = ExtentTree::with_filesystem(&mut inode, &fs, inode_num)
            .find_extent(&mut dev, 0)
            .expect_err("corrupt external-node checksum must fail before traversal");
        assert_eq!(error.kind(), crate::Ext4ErrorKind::ChecksumMismatch);
    }

    #[test]
    fn extent_runs_clip_single_extent_to_requested_range() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let base = alloc_contiguous(&mut fs, &mut dev, 10);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.insert_extent(&mut fs, Ext4Extent::new(10, base.raw(), 10), &mut dev)
                .unwrap();
        }

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let runs = tree.initialized_runs_in_range(&mut dev, 12, 15).unwrap();

        assert_eq!(
            runs,
            [ExtentRun {
                logical_start: 12,
                physical_start: base.checked_add(2).unwrap(),
                len: 4,
            }]
        );
    }

    #[test]
    fn extent_runs_return_only_initialized_overlapping_sparse_runs() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let base1 = alloc_contiguous(&mut fs, &mut dev, 2);
        let base2 = alloc_contiguous(&mut fs, &mut dev, 2);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.insert_extent(&mut fs, Ext4Extent::new(0, base1.raw(), 2), &mut dev)
                .unwrap();
            tree.insert_extent(&mut fs, Ext4Extent::new(4, base2.raw(), 2), &mut dev)
                .unwrap();
        }

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let runs = tree.initialized_runs_in_range(&mut dev, 1, 4).unwrap();

        assert_eq!(
            runs,
            [
                ExtentRun {
                    logical_start: 1,
                    physical_start: base1.checked_add(1).unwrap(),
                    len: 1,
                },
                ExtentRun {
                    logical_start: 4,
                    physical_start: base2,
                    len: 1,
                },
            ]
        );
    }

    #[test]
    fn inserted_extent_merges_with_both_adjacent_extents() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let base = alloc_contiguous(&mut fs, &mut dev, 6);

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        tree.insert_extent(&mut fs, Ext4Extent::new(0, base.raw(), 2), &mut dev)
            .unwrap();
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(4, base.checked_add(4).unwrap().raw(), 2),
            &mut dev,
        )
        .unwrap();
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(2, base.checked_add(2).unwrap().raw(), 2),
            &mut dev,
        )
        .unwrap();

        let extents = tree.all_extents(&mut dev).unwrap();
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].ee_block, 0);
        assert_eq!(extents[0].start_block(), base.raw());
        assert_eq!(extents[0].len(), 6);
    }

    #[test]
    fn inserted_extent_only_merges_with_neighbors_in_the_same_state() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let base = alloc_contiguous(&mut fs, &mut dev, 6);

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new_unwritten(0, base.raw(), 2).unwrap(),
            &mut dev,
        )
        .unwrap();
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(4, base.checked_add(4).unwrap().raw(), 2),
            &mut dev,
        )
        .unwrap();
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(2, base.checked_add(2).unwrap().raw(), 2),
            &mut dev,
        )
        .unwrap();

        let extents = tree.all_extents(&mut dev).unwrap();
        assert_eq!(extents.len(), 2);
        assert!(extents[0].is_unwritten());
        assert_eq!(extents[0].len(), 2);
        assert!(extents[1].is_initialized());
        assert_eq!(extents[1].ee_block, 2);
        assert_eq!(extents[1].len(), 4);
    }

    #[test]
    fn inserted_extent_does_not_partially_merge_past_the_wire_limit() {
        let (mut dev, mut fs) = setup_fs(64 * 1024);
        let mut inode = new_extent_inode();
        let first_len = u32::from(Ext4Extent::EXT_INIT_MAX_LEN) - 1;
        let physical_start = 20_000;

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(0, physical_start, first_len as u16),
            &mut dev,
        )
        .unwrap();
        tree.insert_extent(
            &mut fs,
            Ext4Extent::new(first_len, physical_start + u64::from(first_len), 2),
            &mut dev,
        )
        .unwrap();

        let extents = tree.all_extents(&mut dev).unwrap();
        assert_eq!(extents.len(), 2);
        assert_eq!(extents[0].ee_block, 0);
        assert_eq!(extents[0].len(), first_len);
        assert_eq!(extents[1].ee_block, first_len);
        assert_eq!(extents[1].len(), 2);
    }

    #[test]
    fn inserted_unwritten_extent_preserves_its_wire_limit_and_state() {
        let (mut dev, mut fs) = setup_fs(64 * 1024);
        let max_len = u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN);
        let physical_start = 20_000;

        let mut merged_inode = new_extent_inode();
        let mut merged_tree = ExtentTree::new(&mut merged_inode, BLOCK_SIZE);
        merged_tree
            .insert_extent(
                &mut fs,
                Ext4Extent::new_unwritten(0, physical_start, max_len - 2).unwrap(),
                &mut dev,
            )
            .unwrap();
        merged_tree
            .insert_extent(
                &mut fs,
                Ext4Extent::new_unwritten(max_len - 2, physical_start + u64::from(max_len - 2), 2)
                    .unwrap(),
                &mut dev,
            )
            .unwrap();
        let merged = merged_tree.all_extents(&mut dev).unwrap();
        assert_eq!(merged.len(), 1);
        assert!(merged[0].is_unwritten());
        assert_eq!(merged[0].len(), max_len);

        let mut split_inode = new_extent_inode();
        let mut split_tree = ExtentTree::new(&mut split_inode, BLOCK_SIZE);
        split_tree
            .insert_extent(
                &mut fs,
                Ext4Extent::new_unwritten(0, physical_start, max_len - 1).unwrap(),
                &mut dev,
            )
            .unwrap();
        split_tree
            .insert_extent(
                &mut fs,
                Ext4Extent::new_unwritten(max_len - 1, physical_start + u64::from(max_len - 1), 2)
                    .unwrap(),
                &mut dev,
            )
            .unwrap();
        let split = split_tree.all_extents(&mut dev).unwrap();
        assert_eq!(split.len(), 2);
        assert!(split.iter().all(Ext4Extent::is_unwritten));
        assert_eq!(split[0].len(), max_len - 1);
        assert_eq!(split[1].len(), 2);
    }

    fn inode_bytes(inode: &Ext4Inode) -> [u8; Ext4Inode::LARGE_INODE_SIZE as usize] {
        let mut bytes = [0; Ext4Inode::LARGE_INODE_SIZE as usize];
        inode.to_disk_bytes(&mut bytes);
        bytes
    }

    fn install_two_leaf_root(
        tree: &mut ExtentTree<'_>,
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<MemBlockDev>,
        depth: u16,
        extents: [Ext4Extent; 2],
    ) -> [AbsoluteBN; 2] {
        let index = |key, block: AbsoluteBN| Ext4ExtentIdx {
            ei_block: key,
            ei_leaf_lo: block.raw() as u32,
            ei_leaf_hi: (block.raw() >> 32) as u16,
            ei_unused: 0,
        };
        let header = |depth, count| Ext4ExtentHeader {
            eh_depth: depth,
            eh_entries: count,
            ..Ext4ExtentHeader::new()
        };
        let leaves = [fs.alloc_block(dev).unwrap(), fs.alloc_block(dev).unwrap()];
        let mut branches = Vec::with_capacity(2);
        for (block, extent) in leaves.into_iter().zip(extents) {
            let leaf = ExtentNode::Leaf {
                header: header(0, 1),
                entries: vec![extent],
            };
            tree.write_node_to_block(dev, block, &leaf).unwrap();
            let mut link = index(extent.ee_block, block);
            // Each intermediate index has a single child, so the left leaf
            // inherits the right branch's key from the root.
            for level in 1..depth {
                let parent = fs.alloc_block(dev).unwrap();
                let node = ExtentNode::Index {
                    header: header(level, 1),
                    entries: vec![link],
                };
                tree.write_node_to_block(dev, parent, &node).unwrap();
                link = index(extent.ee_block, parent);
            }
            branches.push(link);
        }
        tree.store_root_to_inode(&ExtentNode::Index {
            header: header(depth, 2),
            entries: branches,
        })
        .unwrap();
        leaves
    }

    #[test]
    fn prepend_without_split_persists_the_external_index_key() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let ino = InodeNumber::new(12).unwrap();
        let mut inode = new_extent_inode();
        let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, ino);
        let [prefix, left, right] = [(1, 1), (4, 2), (10, 2)].map(|(key, len)| {
            let data = alloc_contiguous(&mut fs, &mut dev, len);
            Ext4Extent::try_new(key, data.raw(), len, false).unwrap()
        });
        install_two_leaf_root(&mut tree, &mut fs, &mut dev, 2, [left, right]);
        let free = fs.superblock.free_blocks_count();
        tree.insert_extent(&mut fs, prefix, &mut dev).unwrap();
        assert_eq!(fs.superblock.free_blocks_count(), free);

        let mut reloaded = ExtentTree::with_filesystem(&mut inode, &fs, ino);
        let root = reloaded.load_root_from_inode().unwrap();
        assert_eq!(root.header().eh_depth, 2);
        assert_eq!(ExtentTree::get_node_start_block(&root), 1);

        // A lookup checks both parent links against the first key on disk.
        // A stale intermediate key of 4 would hide even the original left extent.
        let extents = [prefix, left, right];
        let runs = extents.map(|extent| ExtentRun {
            logical_start: extent.ee_block,
            physical_start: AbsoluteBN::new(extent.start_block()),
            len: extent.len(),
        });
        for run in runs {
            assert_eq!(
                reloaded.map_block(&mut dev, run.logical_start),
                Ok(ExtentBlockMapping::Initialized(run.physical_start))
            );
        }
        assert_eq!(
            reloaded.map_block(&mut dev, 2),
            Ok(ExtentBlockMapping::Hole)
        );
        assert_eq!(reloaded.all_extents(&mut dev).unwrap(), extents);
        assert_eq!(
            reloaded.initialized_runs_in_range(&mut dev, 1, 11).unwrap(),
            runs
        );
    }

    #[test]
    fn insertion_respects_sibling_and_inherited_limits_before_writeback() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let ino = InodeNumber::new(12).unwrap();
        let leaf_bytes = |dev: &mut Jbd2Dev<MemBlockDev>, block| {
            dev.read_block(block).unwrap();
            dev.buffer().to_vec()
        };
        for depth in [1, 2] {
            let mut inode = new_extent_inode();
            let left = alloc_contiguous(&mut fs, &mut dev, 4);
            let right = alloc_contiguous(&mut fs, &mut dev, 2);
            let candidate = alloc_contiguous(&mut fs, &mut dev, 3);
            let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, ino);
            let leaves = install_two_leaf_root(
                &mut tree,
                &mut fs,
                &mut dev,
                depth,
                [
                    Ext4Extent::new(0, left.raw(), 4),
                    Ext4Extent::new(10, right.raw(), 2),
                ],
            );

            let before = inode_bytes(tree.inode);
            let blocks = leaves.map(|block| leaf_bytes(&mut dev, block));
            let crossing = Ext4Extent::new(8, candidate.raw(), 3);
            assert_eq!(
                tree.insert_extent(&mut fs, crossing, &mut dev),
                Err(Ext4Error::corrupted().with_operation("extent:child_range")),
            );
            assert_eq!(inode_bytes(&inode), before);
            assert_eq!(leaves.map(|block| leaf_bytes(&mut dev, block)), blocks);
            let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, ino);
            for (logical, data) in [(0, left), (10, right)] {
                assert_eq!(
                    tree.map_block(&mut dev, logical),
                    Ok(ExtentBlockMapping::Initialized(data))
                );
            }
            assert_eq!(tree.map_block(&mut dev, 8), Ok(ExtentBlockMapping::Hole));

            let touching = Ext4Extent::new(8, candidate.raw(), 2);
            tree.insert_extent(&mut fs, touching, &mut dev).unwrap();
            let mut reloaded = ExtentTree::with_filesystem(&mut inode, &fs, ino);
            assert_eq!(reloaded.find_extent(&mut dev, 9), Ok(Some(touching)));
            assert_eq!(
                reloaded.map_block(&mut dev, 10),
                Ok(ExtentBlockMapping::Initialized(right))
            );
            assert_eq!(
                reloaded.initialized_runs_in_range(&mut dev, 8, 11).unwrap(),
                [
                    ExtentRun {
                        logical_start: 8,
                        physical_start: candidate,
                        len: 2
                    },
                    ExtentRun {
                        logical_start: 10,
                        physical_start: right,
                        len: 2
                    },
                ]
            );
        }
    }

    #[test]
    fn full_leaf_rejects_neighbor_overlap_before_allocating_split_blocks() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let ino = InodeNumber::new(12).unwrap();
        let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, ino);
        for start in [0, 4, 8, 12] {
            let data = alloc_contiguous(&mut fs, &mut dev, 2);
            tree.insert_extent(&mut fs, Ext4Extent::new(start, data.raw(), 2), &mut dev)
                .unwrap();
        }
        let data = alloc_contiguous(&mut fs, &mut dev, 2);
        let before = inode_bytes(tree.inode);
        let free = fs.superblock.free_blocks_count();
        // Both cuts would put the overlapping pair on opposite sides of the split.
        for start in [3, 5] {
            assert_eq!(
                tree.insert_extent(&mut fs, Ext4Extent::new(start, data.raw(), 2), &mut dev),
                Err(Ext4Error::corrupted().with_operation("extent:overlap_or_order")),
            );
            assert_eq!(inode_bytes(tree.inode), before);
            assert_eq!(fs.superblock.free_blocks_count(), free);
        }
        let fits = Ext4Extent::new(6, data.raw(), 2);
        tree.insert_extent(&mut fs, fits, &mut dev).unwrap();
        let mut reloaded = ExtentTree::with_filesystem(&mut inode, &fs, ino);
        assert_eq!(reloaded.find_extent(&mut dev, 7), Ok(Some(fits)));
    }

    #[test]
    fn inserted_extent_merge_is_persisted_in_an_external_leaf() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let physical_start = 10_000;
        let initial_logical = [0, 4, 8, 12, 16];

        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            for logical in initial_logical {
                tree.insert_extent(
                    &mut fs,
                    Ext4Extent::new(logical, physical_start + u64::from(logical), 2),
                    &mut dev,
                )
                .unwrap();
            }
            assert_eq!(tree.load_root_from_inode().unwrap().header().eh_depth, 1);
            tree.insert_extent(
                &mut fs,
                Ext4Extent::new(14, physical_start + 14, 2),
                &mut dev,
            )
            .unwrap();
        }

        let mut reloaded = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let extents = reloaded.all_extents(&mut dev).unwrap();
        assert_eq!(extents.len(), 4);
        assert_eq!(extents[3].ee_block, 12);
        assert_eq!(extents[3].start_block(), physical_start + 12);
        assert_eq!(extents[3].len(), 6);
    }

    #[test]
    fn insertion_collapses_a_single_external_leaf_back_into_the_inode() {
        let (mut dev, mut fs) = setup_journaled_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let (data_start, child_block, sectors_per_block, huge_file_feature) =
            build_single_external_leaf_root(&mut fs, &mut dev, &mut inode);
        let free_blocks_before = fs.superblock.free_blocks_count();

        fs.with_metadata_transaction(&mut dev, TransactionCredits::metadata(8), |fs, dev| {
            ExtentTree::new(&mut inode, BLOCK_SIZE).insert_extent(
                fs,
                Ext4Extent::new(4, data_start.checked_add(2).unwrap().raw(), 2),
                dev,
            )
        })
        .unwrap();

        let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let collapsed = tree.load_root_from_inode().unwrap();
        assert_eq!(collapsed.header().eh_depth, 0);
        assert_eq!(collapsed.header().eh_entries, 2);
        assert!(tree.external_node_blocks(&mut dev).unwrap().is_empty());
        assert_eq!(
            inode.blocks_count(BLOCK_SIZE as u32, huge_file_feature),
            4 * sectors_per_block
        );
        assert_eq!(fs.superblock.free_blocks_count(), free_blocks_before + 1);
        assert_eq!(fs.alloc_block(&mut dev).unwrap(), child_block);
    }

    #[test]
    fn insertion_without_a_transaction_keeps_the_valid_external_leaf() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let (data_start, child_block, sectors_per_block, huge_file_feature) =
            build_single_external_leaf_root(&mut fs, &mut dev, &mut inode);
        let free_blocks_before = fs.superblock.free_blocks_count();

        ExtentTree::new(&mut inode, BLOCK_SIZE)
            .insert_extent(
                &mut fs,
                Ext4Extent::new(4, data_start.checked_add(2).unwrap().raw(), 2),
                &mut dev,
            )
            .unwrap();

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        assert_eq!(root.header().eh_depth, 1);
        assert_eq!(tree.external_node_blocks(&mut dev).unwrap(), [child_block]);
        assert_eq!(tree.all_extents(&mut dev).unwrap().len(), 2);
        assert_eq!(
            inode.blocks_count(BLOCK_SIZE as u32, huge_file_feature),
            5 * sectors_per_block
        );
        assert_eq!(fs.superblock.free_blocks_count(), free_blocks_before);
    }

    #[test]
    fn insertion_keeps_a_single_leaf_that_no_longer_fits_in_the_inode() {
        let (mut dev, mut fs) = setup_journaled_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let (data_start, child_block, sectors_per_block, huge_file_feature) =
            build_single_external_leaf_root(&mut fs, &mut dev, &mut inode);
        let fifth_data_block = fs.alloc_block(&mut dev).unwrap();
        inode
            .set_blocks_count(6 * sectors_per_block, BLOCK_SIZE as u32, huge_file_feature)
            .unwrap();
        let full_inline_child = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 4,
                eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size() - 4) / Ext4Extent::disk_size())
                    as u16,
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: (0..4)
                .map(|index| {
                    Ext4Extent::new(index * 2, data_start.checked_add(index).unwrap().raw(), 1)
                })
                .collect(),
        };
        ExtentTree::new(&mut inode, BLOCK_SIZE)
            .write_node_to_block(&mut dev, child_block, &full_inline_child)
            .unwrap();
        let free_blocks_before = fs.superblock.free_blocks_count();

        fs.with_metadata_transaction(&mut dev, TransactionCredits::metadata(8), |fs, dev| {
            ExtentTree::new(&mut inode, BLOCK_SIZE).insert_extent(
                fs,
                Ext4Extent::new(8, fifth_data_block.raw(), 1),
                dev,
            )
        })
        .unwrap();

        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        assert_eq!(tree.load_root_from_inode().unwrap().header().eh_depth, 1);
        assert_eq!(tree.external_node_blocks(&mut dev).unwrap(), [child_block]);
        assert_eq!(tree.all_extents(&mut dev).unwrap().len(), 5);
        assert_eq!(
            inode.blocks_count(BLOCK_SIZE as u32, huge_file_feature),
            6 * sectors_per_block
        );
        assert_eq!(fs.superblock.free_blocks_count(), free_blocks_before);
    }

    #[test]
    fn failed_merge_up_restores_the_external_tree_and_allocation() {
        let (mut dev, mut fs, fail_write_block) = setup_fault_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let (data_start, child_block, sectors_per_block, huge_file_feature) =
            build_single_external_leaf_root(&mut fs, &mut dev, &mut inode);
        let inode_before = inode;
        let free_blocks_before = fs.superblock.free_blocks_count();
        let (child_group, _) = fs.block_allocator.global_to_group(child_block).unwrap();
        let bitmap_block = fs.group_descs[child_group.as_usize().unwrap()].block_bitmap();
        fail_write_block.set(Some(bitmap_block));
        let counters_before = fs.group_counter_snapshot();

        let error = fs
            .with_metadata_transaction(&mut dev, TransactionCredits::metadata(12), |fs, dev| {
                let mut updated_inode = inode_before;
                ExtentTree::new(&mut updated_inode, BLOCK_SIZE).insert_extent(
                    fs,
                    Ext4Extent::new(4, data_start.checked_add(2).unwrap().raw(), 2),
                    dev,
                )?;
                fs.flush_changed_group_metadata(dev, &counters_before)?;
                fs.sync_superblock(dev)?;
                Ok(updated_inode)
            })
            .expect_err("block bitmap failure must abort merge-up");
        assert_eq!(error.kind(), crate::Ext4ErrorKind::Io);

        assert_eq!(inode.i_block, inode_before.i_block);
        assert_eq!(
            inode.blocks_count(BLOCK_SIZE as u32, huge_file_feature),
            5 * sectors_per_block
        );
        assert_eq!(fs.superblock.free_blocks_count(), free_blocks_before);
        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        assert_eq!(tree.load_root_from_inode().unwrap().header().eh_depth, 1);
        assert_eq!(tree.external_node_blocks(&mut dev).unwrap(), [child_block]);
        let extents = tree.all_extents(&mut dev).unwrap();
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].ee_block, 0);
        assert_ne!(fs.alloc_block(&mut dev).unwrap(), child_block);
    }

    #[test]
    fn insert_rejects_empty_internal_root_without_mutating_inode() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let mut empty_root = [0u8; 60];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 0,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut empty_root[..Ext4ExtentHeader::disk_size()]);
        write_raw_inline_node(&mut inode, &empty_root);
        let inode_before = inode.i_block;

        let result = ExtentTree::new(&mut inode, BLOCK_SIZE).insert_extent(
            &mut fs,
            Ext4Extent::new(0, 1, 1),
            &mut dev,
        );

        assert_eq!(
            result,
            Err(Ext4Error::corrupted().with_operation("extent:empty_index"))
        );
        assert_eq!(inode.i_block, inode_before);
    }

    #[test]
    fn insert_rejects_parent_with_empty_internal_child_without_mutating_metadata() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let child_block = fs.alloc_block(&mut dev).unwrap();
        let mut empty_child = vec![0u8; BLOCK_SIZE];
        Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 0,
            eh_max: ((BLOCK_SIZE - Ext4ExtentHeader::disk_size()) / Ext4ExtentIdx::disk_size())
                as u16,
            eh_depth: 1,
            eh_generation: 0,
        }
        .to_disk_bytes(&mut empty_child[..Ext4ExtentHeader::disk_size()]);
        dev.write_blocks(&empty_child, child_block, 1, false)
            .unwrap();
        let root = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 1,
                eh_max: 4,
                eh_depth: 2,
                eh_generation: 0,
            },
            entries: vec![Ext4ExtentIdx {
                ei_block: 0,
                ei_leaf_lo: child_block.raw() as u32,
                ei_leaf_hi: (child_block.raw() >> 32) as u16,
                ei_unused: 0,
            }],
        };
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.store_root_to_inode(&root).unwrap();
        }

        let inode_before = inode.i_block;
        dev.read_block(child_block).unwrap();
        let child_before = dev.buffer().to_vec();

        let result = ExtentTree::new(&mut inode, BLOCK_SIZE).insert_extent(
            &mut fs,
            Ext4Extent::new(0, child_block.raw(), 1),
            &mut dev,
        );

        assert_eq!(
            result,
            Err(Ext4Error::corrupted().with_operation("extent:empty_index"))
        );
        assert_eq!(inode.i_block, inode_before);
        dev.read_block(child_block).unwrap();
        assert_eq!(dev.buffer(), child_before);
    }
    #[test]
    fn extent_insert_saturation_does_not_duplicate_tail_when_leaf_splits() {
        let (mut dev, mut fs) = setup_fs(64 * 1024);
        let mut inode = new_extent_inode();
        let expected = [
            (0, 100, 1),
            (2, 200, 1),
            (4, 300, 1),
            (6, 1_000, 32_767),
            (32_773, 33_767, 2),
        ];
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            for (logical, physical, len) in expected {
                tree.insert_extent(&mut fs, Ext4Extent::new(logical, physical, len), &mut dev)
                    .unwrap();
            }
            assert_eq!(tree.load_root_from_inode().unwrap().header().eh_depth, 1);
        }
        let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let extents = tree.all_extents(&mut dev).unwrap();
        let actual: Vec<_> = extents
            .iter()
            .map(|extent| (extent.ee_block, extent.start_block(), extent.len() as u16))
            .collect();
        assert_eq!(actual, expected);
    }
}
