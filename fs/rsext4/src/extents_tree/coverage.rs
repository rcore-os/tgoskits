//! Leaf-wide specifications independent of lookup selection and range pruning.

use vstd::prelude::*;

use super::{
    ExtentRun,
    verification::{
        ExtentTreeModel, child_range_spec, clipped_run_value, clipped_runs, clipped_runs_prefix,
        leaf_extent_bounded, model_collect_children_prefix, model_collect_runs, model_depth,
        model_find_ok, model_valid, model_valid_at,
    },
};
use crate::{
    disknode::{Ext4Extent, Ext4ExtentIdx},
    verification::{
        extent_end_representable, extent_logical_end, extent_maps_block,
        index_entries_strictly_increasing, initialized_run_matches,
        leaf_entries_ordered_nonoverlapping, leaf_entry_valid, selected_child_index,
    },
};

verus! {

/// Every leaf extent, in child order, without looking at any index key.
pub(crate) open spec fn model_flat_extents(model: ExtentTreeModel, fuel: nat) -> Seq<Ext4Extent>
    decreases fuel, 0nat,
{
    if fuel == 0 {
        Seq::empty()
    } else {
        match model {
            ExtentTreeModel::Leaf { extents, .. } => extents,
            ExtentTreeModel::Index { children, .. } => {
                flat_children_prefix(children, (fuel - 1) as nat, children.len())
            }
        }
    }
}

pub(crate) open spec fn flat_children_prefix(
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upto: nat,
) -> Seq<Ext4Extent>
    decreases fuel, upto,
{
    if upto == 0 || upto > children.len() {
        Seq::empty()
    } else {
        let k = (upto - 1) as int;
        flat_children_prefix(children, fuel, k as nat) + model_flat_extents(children[k], fuel)
    }
}

/// A hit identifies the entire on-disk extent (including state and physical start).
/// A hole means that no leaf anywhere in the tree covers the block.
pub(crate) open spec fn model_flat_find(
    model: ExtentTreeModel,
    fuel: nat,
    lblock: u32,
    opt: Option<Ext4Extent>,
) -> bool {
    let flat = model_flat_extents(model, fuel);
    match opt {
        Some(ext) => flat.contains(ext) && extent_maps_block(ext, lblock),
        None => forall|ext: Ext4Extent| #[trigger] flat.contains(ext) ==> !extent_maps_block(ext, lblock),
    }
}

/// Clip every leaf extent against the query, keeping only initialized intersections.
pub(crate) open spec fn model_flat_collect(
    model: ExtentTreeModel,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
) -> Seq<ExtentRun> {
    clipped_runs(model_flat_extents(model, fuel), start_lbn, end_lbn)
}

/// Selected descent on a valid tree agrees with coverage over all leaves.
pub(crate) proof fn lemma_model_find_flat(
    model: ExtentTreeModel,
    fuel: nat,
    lblock: u32,
    opt: Option<Ext4Extent>,
)
    requires
        model_valid(model),
        fuel == model_depth(model) + 1,
        model_find_ok(model, fuel, lblock, opt),
    ensures
        model_flat_find(model, fuel, lblock, opt),
{
    lemma_model_find_flat_iff_at(model, fuel, None, None, lblock, opt);
}

/// Pruned traversal emits the same ordered runs as clipping every leaf.
pub(crate) proof fn lemma_model_collect_flat(
    model: ExtentTreeModel,
    fuel: nat,
    start_lbn: u32,
    end_lbn: u32,
)
    requires
        model_valid(model),
        fuel == model_depth(model) + 1,
    ensures
        model_collect_runs(model, fuel, start_lbn, end_lbn)
            == model_flat_collect(model, fuel, start_lbn, end_lbn),
{
    lemma_model_collect_flat_at(model, fuel, None, None, start_lbn, end_lbn);
}

spec fn flat_valid_at(flat: Seq<Ext4Extent>, lower: Option<u32>, upper: Option<u32>) -> bool {
    &&& leaf_entries_ordered_nonoverlapping(flat)
    &&& (lower is Some ==> flat.len() > 0 && flat[0].ee_block == lower->0)
    &&& forall|i: int| 0 <= i < flat.len() ==> #[trigger] leaf_extent_bounded(flat[i], lower, upper)
}

spec fn prefix_upper(entries: Seq<Ext4ExtentIdx>, upto: nat, upper: Option<u32>) -> Option<u32> {
    if upto < entries.len() { Some(entries[upto as int].ei_block) } else { upper }
}

spec fn children_valid_at(
    entries: Seq<Ext4ExtentIdx>,
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upper: Option<u32>,
) -> bool {
    &&& fuel > 0
    &&& entries.len() == children.len()
    &&& index_entries_strictly_increasing(entries)
    &&& forall|i: int| 0 <= i < children.len() ==> model_valid_at(
        #[trigger] children[i],
        fuel,
        Some(entries[i].ei_block),
        if i + 1 < entries.len() { Some(entries[i + 1].ei_block) } else { upper },
    )
}

proof fn lemma_model_children_valid_at(
    model: ExtentTreeModel,
    fuel: nat,
    lower: Option<u32>,
    upper: Option<u32>,
)
    requires
        model_valid_at(model, fuel, lower, upper),
        model is Index,
    ensures
        fuel > 1,
        model->entries.len() > 0,
        children_valid_at(model->entries, model->children, (fuel - 1) as nat, upper),
{
    let entries = model->entries;
    let children = model->children;
    assert forall|i: int| 0 <= i < children.len() implies model_valid_at(
        #[trigger] children[i],
        (fuel - 1) as nat,
        Some(entries[i].ei_block),
        if i + 1 < entries.len() { Some(entries[i + 1].ei_block) } else { upper },
    ) by {};
}

proof fn lemma_join_flat_bounds(
    left: Seq<Ext4Extent>,
    right: Seq<Ext4Extent>,
    lower: u32,
    separator: u32,
    upper: Option<u32>,
)
    requires
        flat_valid_at(left, Some(lower), Some(separator)),
        flat_valid_at(right, Some(separator), upper),
        lower < separator,
    ensures
        flat_valid_at(left + right, Some(lower), upper),
{
    let flat = left + right;
    assert(flat[0] == left[0]);
    // The right subtree starts at the separator and is nonempty, so its
    // upper bound also bounds the earlier subtree ending at the separator.
    assert(leaf_entry_valid(right[0]));
    assert(leaf_extent_bounded(right[0], Some(separator), upper));
    assert(upper is Some ==> (separator as int) < (upper->0 as int));
    assert forall|i: int| 0 <= i < flat.len() implies
        #[trigger] leaf_extent_bounded(flat[i], Some(lower), upper) by {
        if i < left.len() {
            assert(flat[i] == left[i]);
            assert(leaf_extent_bounded(left[i], Some(lower), Some(separator)));
        } else {
            let j = i - left.len();
            assert(flat[i] == right[j]);
            assert(leaf_extent_bounded(right[j], Some(separator), upper));
        }
    }
    assert forall|i: int| 0 <= i < flat.len() implies #[trigger] leaf_entry_valid(flat[i])
        && (forall|j: int| 0 <= j < i ==> #[trigger] extent_logical_end(flat[j])
            <= flat[i].ee_block as int) by {
        if i < left.len() {
            assert(flat[i] == left[i]);
            assert forall|j: int| 0 <= j < i implies #[trigger] extent_logical_end(flat[j])
                <= flat[i].ee_block as int by {
                assert(flat[j] == left[j]);
            }
        } else {
            let k = i - left.len();
            assert(flat[i] == right[k]);
            assert forall|j: int| 0 <= j < i implies #[trigger] extent_logical_end(flat[j])
                <= flat[i].ee_block as int by {
                if j < left.len() {
                    assert(flat[j] == left[j]);
                    assert(leaf_extent_bounded(left[j], Some(lower), Some(separator)));
                    assert(leaf_extent_bounded(right[k], Some(separator), upper));
                } else {
                    assert(flat[j] == right[j - left.len()]);
                }
            }
        }
    }
}

proof fn lemma_model_flat_valid_at(
    model: ExtentTreeModel,
    fuel: nat,
    lower: Option<u32>,
    upper: Option<u32>,
)
    requires
        model_valid_at(model, fuel, lower, upper),
    ensures
        flat_valid_at(model_flat_extents(model, fuel), lower, upper),
    decreases fuel, 0nat,
{
    if let ExtentTreeModel::Index { entries, children, .. } = model {
        lemma_model_children_valid_at(model, fuel, lower, upper);
        lemma_flat_children_valid_at(entries, children, (fuel - 1) as nat, upper, children.len());
        let flat = model_flat_extents(model, fuel);
        if lower is None {
            assert forall|i: int| 0 <= i < flat.len() implies
                #[trigger] leaf_extent_bounded(flat[i], lower, upper) by {
                assert(leaf_extent_bounded(flat[i], Some(entries[0].ei_block), upper));
            }
        }
    }
}

proof fn lemma_flat_children_valid_at(
    entries: Seq<Ext4ExtentIdx>,
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upper: Option<u32>,
    upto: nat,
)
    requires
        children_valid_at(entries, children, fuel, upper),
        0 < upto <= children.len(),
    ensures
        flat_valid_at(
            flat_children_prefix(children, fuel, upto),
            Some(entries[0].ei_block),
            prefix_upper(entries, upto, upper),
        ),
    decreases fuel, upto,
{
    let k = (upto - 1) as int;
    let right = model_flat_extents(children[k], fuel);
    let right_upper = prefix_upper(entries, upto, upper);
    let separator = entries[k].ei_block;
    lemma_model_flat_valid_at(children[k], fuel, Some(separator), right_upper);
    let left = flat_children_prefix(children, fuel, k as nat);
    if k == 0 {
        assert(left + right =~= right);
    } else {
        lemma_flat_children_valid_at(entries, children, fuel, upper, k as nat);
        assert(entries[0].ei_block < separator);
        lemma_join_flat_bounds(left, right, entries[0].ei_block, separator, right_upper);
    }
}

proof fn lemma_append_contains(left: Seq<Ext4Extent>, right: Seq<Ext4Extent>, ext: Ext4Extent)
    ensures
        (left + right).contains(ext) <==> left.contains(ext) || right.contains(ext),
{
    let flat = left + right;
    if flat.contains(ext) {
        let i = choose|i: int| 0 <= i < flat.len() && flat[i] == ext;
        if i < left.len() {
            assert(left[i] == ext);
        } else {
            assert(right[i - left.len()] == ext);
        }
    }
    if left.contains(ext) {
        let i = choose|i: int| 0 <= i < left.len() && left[i] == ext;
        assert(flat[i] == ext);
    }
    if right.contains(ext) {
        let i = choose|i: int| 0 <= i < right.len() && right[i] == ext;
        assert(flat[left.len() + i] == ext);
    }
}

proof fn lemma_flat_children_contains(
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upto: nat,
    ext: Ext4Extent,
)
    requires
        upto <= children.len(),
    ensures
        flat_children_prefix(children, fuel, upto).contains(ext)
            <==> (exists|i: int| 0 <= i < upto
                && #[trigger] model_flat_extents(children[i], fuel).contains(ext)),
    decreases upto,
{
    if upto > 0 {
        let k = (upto - 1) as int;
        let left = flat_children_prefix(children, fuel, k as nat);
        let right = model_flat_extents(children[k], fuel);
        lemma_flat_children_contains(children, fuel, k as nat, ext);
        lemma_append_contains(left, right, ext);
        if exists|i: int| 0 <= i < upto && #[trigger] model_flat_extents(children[i], fuel).contains(ext) {
            let i = choose|i: int| 0 <= i < upto && #[trigger] model_flat_extents(children[i], fuel).contains(ext);
            if i < k {
                assert(left.contains(ext));
            } else {
                assert(i == k);
            }
        }
        if left.contains(ext) {
            let i = choose|i: int| 0 <= i < k && #[trigger] model_flat_extents(children[i], fuel).contains(ext);
            assert(0 <= i < upto && model_flat_extents(children[i], fuel).contains(ext));
        }
    }
}

/// A covering extent must belong to the selected child; in particular a
/// fallback descent to child zero before the first key cannot find an extent.
proof fn lemma_covering_member_in_selected_child(
    entries: Seq<Ext4ExtentIdx>,
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upper: Option<u32>,
    lblock: u32,
    chosen: int,
    ext: Ext4Extent,
)
    requires
        children_valid_at(entries, children, fuel, upper),
        selected_child_index(entries, lblock, chosen),
        extent_maps_block(ext, lblock),
    ensures
        flat_children_prefix(children, fuel, children.len()).contains(ext)
            <==> model_flat_extents(children[chosen], fuel).contains(ext),
        flat_children_prefix(children, fuel, children.len()).contains(ext)
            ==> entries[0].ei_block <= lblock,
{
    lemma_flat_children_contains(children, fuel, children.len(), ext);
    let flat = flat_children_prefix(children, fuel, children.len());
    if flat.contains(ext) {
        let i = choose|i: int| 0 <= i < children.len()
            && #[trigger] model_flat_extents(children[i], fuel).contains(ext);
        let child_flat = model_flat_extents(children[i], fuel);
        let child_upper = prefix_upper(entries, (i + 1) as nat, upper);
        lemma_model_flat_valid_at(children[i], fuel, Some(entries[i].ei_block), child_upper);
        let j = choose|j: int| 0 <= j < child_flat.len() && child_flat[j] == ext;
        assert(leaf_extent_bounded(child_flat[j], Some(entries[i].ei_block), child_upper));
        assert(entries[i].ei_block <= lblock);
        if i > 0 {
            assert(entries[0].ei_block < entries[i].ei_block);
        }
        assert(entries[0].ei_block <= lblock);
        assert(entries[chosen].ei_block <= lblock);
        if i < chosen {
            assert(i + 1 <= chosen < entries.len());
            if i + 1 < chosen {
                assert(entries[i + 1].ei_block < entries[chosen].ei_block);
            }
            assert(extent_logical_end(ext) <= entries[i + 1].ei_block as int);
            assert(false);
        } else if chosen < i {
            assert(lblock < entries[i].ei_block);
            assert(false);
        }
    }
}

spec fn selected_child_in_prefix(
    entries: Seq<Ext4ExtentIdx>,
    lblock: u32,
    chosen: int,
    upto: nat,
) -> bool {
    0 <= chosen < upto && (
        (chosen == 0 && lblock < entries[0].ei_block)
            || (entries[chosen].ei_block <= lblock
                && forall|i: int| chosen < i < upto ==> lblock < #[trigger] entries[i].ei_block)
    )
}

proof fn lemma_selected_child_exists(
    entries: Seq<Ext4ExtentIdx>,
    lblock: u32,
    upto: nat,
) -> (chosen: int)
    requires
        0 < upto <= entries.len(),
    ensures
        selected_child_in_prefix(entries, lblock, chosen, upto),
    decreases upto,
{
    let k = (upto - 1) as int;
    if k == 0 || entries[k].ei_block <= lblock {
        k
    } else {
        let chosen = lemma_selected_child_exists(entries, lblock, k as nat);
        if entries[chosen].ei_block <= lblock {
            assert forall|i: int| chosen < i < upto implies lblock < #[trigger] entries[i].ei_block by {
                if i < k {
                    assert(lblock < entries[i].ei_block);
                }
            }
        }
        chosen
    }
}

proof fn lemma_selected_child_unique(entries: Seq<Ext4ExtentIdx>, lblock: u32, a: int, b: int)
    requires
        selected_child_index(entries, lblock, a),
        selected_child_index(entries, lblock, b),
        index_entries_strictly_increasing(entries),
    ensures
        a == b,
{
    if a < b {
        assert(entries[b].ei_block <= lblock);
        assert(entries[a].ei_block < entries[b].ei_block);
        assert(entries[a].ei_block <= lblock);
        assert(lblock < entries[b].ei_block);
    } else if b < a {
        assert(entries[a].ei_block <= lblock);
        assert(entries[b].ei_block < entries[a].ei_block);
        assert(entries[b].ei_block <= lblock);
        assert(lblock < entries[a].ei_block);
    }
}

proof fn lemma_leaf_find_flat_iff(model: ExtentTreeModel, fuel: nat, lblock: u32, opt: Option<Ext4Extent>)
    requires
        fuel > 0,
        model is Leaf,
        leaf_entries_ordered_nonoverlapping(model->extents),
    ensures
        model_find_ok(model, fuel, lblock, opt) <==> model_flat_find(model, fuel, lblock, opt),
{
    let entries = model->extents;
    assert(model_flat_extents(model, fuel) == entries);
    match opt {
        Some(ext) => {
            if model_find_ok(model, fuel, lblock, opt) {
                assert(exists|i: int| 0 <= i < entries.len() && entries[i] == ext);
                assert(entries.contains(ext));
            }
            if model_flat_find(model, fuel, lblock, opt) {
                let i = choose|i: int| 0 <= i < entries.len() && entries[i] == ext;
                assert(leaf_entry_valid(entries[i]));
                assert forall|j: int| 0 <= j < i implies extent_end_representable(#[trigger] entries[j])
                    && !extent_maps_block(entries[j], lblock) by {
                    assert(leaf_entry_valid(entries[j]));
                    assert(extent_logical_end(entries[j]) <= entries[i].ee_block as int);
                }
                assert(model_find_ok(model, fuel, lblock, opt));
            }
        },
        None => {
            if model_find_ok(model, fuel, lblock, None) {
                assert forall|ext: Ext4Extent| #[trigger] entries.contains(ext)
                    implies !extent_maps_block(ext, lblock) by {
                    let j = choose|j: int| 0 <= j < entries.len() && entries[j] == ext;
                    assert(!extent_maps_block(entries[j], lblock));
                }
            }
            if model_flat_find(model, fuel, lblock, None) {
                assert forall|j: int| 0 <= j < entries.len() implies
                    extent_end_representable(#[trigger] entries[j])
                    && !extent_maps_block(entries[j], lblock) by {
                    assert(leaf_entry_valid(entries[j]));
                    assert(entries.contains(entries[j]));
                    assert(!extent_maps_block(entries[j], lblock));
                }
            }
        },
    }
}

proof fn lemma_model_find_flat_iff_at(
    model: ExtentTreeModel,
    fuel: nat,
    lower: Option<u32>,
    upper: Option<u32>,
    lblock: u32,
    opt: Option<Ext4Extent>,
)
    requires
        model_valid_at(model, fuel, lower, upper),
    ensures
        model_find_ok(model, fuel, lblock, opt) <==> model_flat_find(model, fuel, lblock, opt),
    decreases fuel,
{
    match model {
        ExtentTreeModel::Leaf { .. } => lemma_leaf_find_flat_iff(model, fuel, lblock, opt),
        ExtentTreeModel::Index { entries, children, .. } => {
            lemma_model_children_valid_at(model, fuel, lower, upper);
            let chosen = lemma_selected_child_exists(entries, lblock, entries.len());
            assert(selected_child_index(entries, lblock, chosen));
            let next_fuel = (fuel - 1) as nat;
            let child = children[chosen];
            let child_upper = prefix_upper(entries, (chosen + 1) as nat, upper);
            lemma_model_find_flat_iff_at(child, next_fuel, Some(entries[chosen].ei_block), child_upper, lblock, opt);
            let flat = model_flat_extents(model, fuel);
            let child_flat = model_flat_extents(child, next_fuel);
            assert(flat == flat_children_prefix(children, next_fuel, children.len()));
            assert forall|ext: Ext4Extent|
                extent_maps_block(ext, lblock) implies
                (#[trigger] flat.contains(ext) <==> #[trigger] child_flat.contains(ext)) by {
                lemma_covering_member_in_selected_child(entries, children, next_fuel, upper, lblock, chosen, ext);
            }
            assert(model_flat_find(model, fuel, lblock, opt) == model_flat_find(child, next_fuel, lblock, opt)) by {
                match opt {
                    Some(ext) => {
                        if extent_maps_block(ext, lblock) {
                            assert(flat.contains(ext) == child_flat.contains(ext));
                        }
                    },
                    None => {
                        if model_flat_find(model, fuel, lblock, None) {
                            assert forall|ext: Ext4Extent| #[trigger] child_flat.contains(ext)
                                implies !extent_maps_block(ext, lblock) by {
                                if extent_maps_block(ext, lblock) {
                                    assert(flat.contains(ext) == child_flat.contains(ext));
                                }
                            }
                        }
                        if model_flat_find(child, next_fuel, lblock, None) {
                            assert forall|ext: Ext4Extent| #[trigger] flat.contains(ext)
                                implies !extent_maps_block(ext, lblock) by {
                                if extent_maps_block(ext, lblock) {
                                    assert(flat.contains(ext) == child_flat.contains(ext));
                                }
                            }
                        }
                    },
                }
            }
            if model_find_ok(model, fuel, lblock, opt) {
                let i = choose|i: int| #[trigger] selected_child_index(entries, lblock, i)
                    && 0 <= i < children.len() && model_find_ok(children[i], next_fuel, lblock, opt);
                lemma_selected_child_unique(entries, lblock, chosen, i);
            }
            if model_find_ok(child, next_fuel, lblock, opt) {
                assert(model_find_ok(model, fuel, lblock, opt));
            }
        },
    }
}

proof fn lemma_clipped_prefix_agrees(
    a: Seq<Ext4Extent>,
    b: Seq<Ext4Extent>,
    start: u32,
    end: u32,
    n: nat,
)
    requires
        forall|i: int| 0 <= i < n ==> #[trigger] a[i] == #[trigger] b[i],
    ensures
        clipped_runs_prefix(a, start, end, n) == clipped_runs_prefix(b, start, end, n),
    decreases n,
{
    if n > 0 {
        let k = (n - 1) as int;
        lemma_clipped_prefix_agrees(a, b, start, end, k as nat);
        assert(a[k] == b[k]);
    }
}

proof fn lemma_clipped_concat(
    a: Seq<Ext4Extent>,
    b: Seq<Ext4Extent>,
    start: u32,
    end: u32,
    n: nat,
)
    requires
        n <= b.len(),
    ensures
        clipped_runs_prefix(a + b, start, end, a.len() + n)
            == clipped_runs(a, start, end) + clipped_runs_prefix(b, start, end, n),
    decreases n,
{
    let flat = a + b;
    let left = clipped_runs(a, start, end);
    if n == 0 {
        assert forall|i: int| 0 <= i < a.len() implies #[trigger] flat[i] == #[trigger] a[i] by {};
        lemma_clipped_prefix_agrees(flat, a, start, end, a.len());
        assert(left + Seq::<ExtentRun>::empty() =~= left);
    } else {
        let k = (n - 1) as nat;
        lemma_clipped_concat(a, b, start, end, k);
        assert(flat[(a.len() + k) as int] == b[k as int]);
        let right = clipped_runs_prefix(b, start, end, k);
        if let Some(run) = clipped_run_value(b[k as int], start, end) {
            assert((left + right).push(run) =~= left + right.push(run));
        }
    }
}

proof fn lemma_clip_disjoint(ext: Ext4Extent, start: u32, end: u32)
    requires
        start > end || extent_logical_end(ext) <= start as int || end < ext.ee_block,
    ensures
        clipped_run_value(ext, start, end) is None,
{
    assert forall|run: ExtentRun| !#[trigger] initialized_run_matches(ext, start, end, run) by {
        if initialized_run_matches(ext, start, end, run) {
            let extent_end = extent_logical_end(ext);
            assert(0 <= extent_end - 1 <= u32::MAX as int);
            assert((run.logical_start as int) < extent_end);
            // The exclusive query end is an integer even when end is MAX.
            assert((run.logical_start as int) < end as int + 1);
            assert(run.logical_start >= start && run.logical_start >= ext.ee_block);
            assert(false);
        }
    }
}

proof fn lemma_clipped_prefix_disjoint(
    flat: Seq<Ext4Extent>,
    lower: Option<u32>,
    upper: Option<u32>,
    start: u32,
    end: u32,
    n: nat,
)
    requires
        n <= flat.len(),
        start > end || (lower is Some && end < lower->0) || (upper is Some && upper->0 <= start),
        forall|i: int| 0 <= i < n ==> #[trigger] leaf_extent_bounded(flat[i], lower, upper),
    ensures
        clipped_runs_prefix(flat, start, end, n) == Seq::<ExtentRun>::empty(),
    decreases n,
{
    if n > 0 {
        let k = (n - 1) as int;
        lemma_clipped_prefix_disjoint(flat, lower, upper, start, end, k as nat);
        assert(leaf_extent_bounded(flat[k], lower, upper));
        lemma_clip_disjoint(flat[k], start, end);
    }
}

proof fn lemma_model_collect_flat_at(
    model: ExtentTreeModel,
    fuel: nat,
    lower: Option<u32>,
    upper: Option<u32>,
    start: u32,
    end: u32,
)
    requires
        model_valid_at(model, fuel, lower, upper),
    ensures
        model_collect_runs(model, fuel, start, end) == model_flat_collect(model, fuel, start, end),
    decreases fuel, 0nat,
{
    if start > end {
        let flat = model_flat_extents(model, fuel);
        assert forall|i: int| 0 <= i < flat.len() implies #[trigger] leaf_extent_bounded(flat[i], None, None) by {};
        lemma_clipped_prefix_disjoint(flat, None, None, start, end, flat.len());
    } else if let ExtentTreeModel::Index { entries, children, .. } = model {
        lemma_model_children_valid_at(model, fuel, lower, upper);
        lemma_collect_children_flat(entries, children, (fuel - 1) as nat, upper, children.len(), start, end);
    }
}

proof fn lemma_collect_children_flat(
    entries: Seq<Ext4ExtentIdx>,
    children: Seq<ExtentTreeModel>,
    fuel: nat,
    upper: Option<u32>,
    upto: nat,
    start: u32,
    end: u32,
)
    requires
        children_valid_at(entries, children, fuel, upper),
        upto <= children.len(),
        start <= end,
    ensures
        model_collect_children_prefix(entries, children, upto, fuel, start, end)
            == clipped_runs(flat_children_prefix(children, fuel, upto), start, end),
    decreases fuel, upto,
{
    if upto > 0 {
        let k = (upto - 1) as int;
        let left = flat_children_prefix(children, fuel, k as nat);
        let child = children[k];
        let right = model_flat_extents(child, fuel);
        let lower = Some(entries[k].ei_block);
        let child_upper = prefix_upper(entries, upto, upper);
        lemma_collect_children_flat(entries, children, fuel, upper, k as nat, start, end);
        lemma_clipped_concat(left, right, start, end, right.len());
        let (child_start, child_end) = child_range_spec(entries, k);
        if child_end < start || child_start > end {
            lemma_model_flat_valid_at(child, fuel, lower, child_upper);
            if child_end < start {
                // Only a non-final child can end before the query. Its inclusive
                // end is exactly one less than the next key (the exclusive bound).
                assert(k + 1 < entries.len());
                assert(entries[k].ei_block < entries[k + 1].ei_block);
                assert(child_end as int + 1 == entries[k + 1].ei_block as int);
                assert(child_upper is Some && child_upper->0 <= start);
            } else {
                assert(lower->0 == child_start && end < lower->0);
            }
            lemma_clipped_prefix_disjoint(right, lower, child_upper, start, end, right.len());
            let prev = clipped_runs(left, start, end);
            assert(prev + Seq::<ExtentRun>::empty() =~= prev);
        } else {
            lemma_model_collect_flat_at(child, fuel, lower, child_upper, start, end);
        }
    }
}

} // verus!
