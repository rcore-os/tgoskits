//! Ordered logical, physical and visibility information preserved by leaf normalization.

use vstd::prelude::*;

use crate::{
    disknode::Ext4Extent,
    verification::{
        extent_is_unwritten, extent_len, extent_physical_start, merge_conditions,
        merge_mapping_preserved, merged_extent_from,
    },
};

verus! {

type Block = (nat, nat, bool);

spec fn blocks(ext: Ext4Extent) -> Seq<Block> {
    Seq::new(extent_len(ext) as nat, |offset: int| (
        (ext.ee_block as nat + offset) as nat,
        (extent_physical_start(ext) + offset) as nat,
        extent_is_unwritten(ext),
    ))
}

/// Unlike a set of mappings, this view also detects duplication and reordering.
pub(crate) closed spec fn leaf_blocks(entries: Seq<Ext4Extent>) -> Seq<Block>
    decreases entries.len(),
{
    if entries.len() == 0 {
        Seq::empty()
    } else {
        leaf_blocks(entries.drop_last()) + blocks(entries.last())
    }
}

proof fn lemma_append(prefix: Seq<Ext4Extent>, tail: Seq<Ext4Extent>)
    ensures
        leaf_blocks(prefix + tail) == leaf_blocks(prefix) + leaf_blocks(tail),
    decreases tail.len(),
{
    if tail.len() == 0 {
        assert(prefix + tail =~= prefix);
    } else {
        lemma_append(prefix, tail.drop_last());
        assert((prefix + tail).drop_last() =~= prefix + tail.drop_last());
        assert((prefix + tail).last() == tail.last());
    }
}

/// Replace exactly one adjacent pair. The prefix and suffix can be arbitrary:
/// the statement does not require sorted or disjoint entries outside the pair.
pub(crate) proof fn lemma_merge_leaf_blocks(
    before: Seq<Ext4Extent>, at: int, raw: u16,
)
    requires
        0 <= at, at + 1 < before.len(),
        merge_conditions(before[at], before[at + 1]),
        merge_mapping_preserved(before[at], before[at + 1], raw),
    ensures
        leaf_blocks(before.update(at, merged_extent_from(before[at], raw)).remove(at + 1))
            == leaf_blocks(before),
{
    let left = before[at];
    let right = before[at + 1];
    let merged = merged_extent_from(left, raw);
    let after = before.update(at, merged).remove(at + 1);
    let prefix = before.take(at);
    let tail = before.skip(at + 2);
    assert(blocks(merged) =~= blocks(left) + blocks(right)) by {
        assert forall|i: int| 0 <= i < blocks(merged).len() implies
            blocks(merged)[i] == (blocks(left) + blocks(right))[i] by {
            if i >= blocks(left).len() {
                assert(blocks(merged)[i] == blocks(right)[i - blocks(left).len()]);
            }
        }
    }
    before.update(at, merged).remove_ensures(at + 1);
    assert(before =~= prefix.push(left).push(right) + tail);
    assert(after =~= prefix.push(merged) + tail);
    lemma_append(prefix.push(left).push(right), tail);
    lemma_append(prefix.push(merged), tail);
    assert(prefix.push(left).drop_last() =~= prefix);
    assert(prefix.push(left).push(right).drop_last() =~= prefix.push(left));
    assert(prefix.push(merged).drop_last() =~= prefix);
    reveal_with_fuel(leaf_blocks, 2);
}

/// The append fast path extends the left entry without allocating an intermediate slot.
pub(crate) proof fn lemma_insert_merged_blocks(
    entries: Seq<Ext4Extent>, at: int, new_extent: Ext4Extent, raw: u16,
)
    requires
        0 < at <= entries.len(),
        merge_conditions(entries[at - 1], new_extent),
        merge_mapping_preserved(entries[at - 1], new_extent, raw),
    ensures
        leaf_blocks(entries.update(at - 1, merged_extent_from(entries[at - 1], raw)))
            == leaf_blocks(entries.insert(at, new_extent)),
{
    let inserted = entries.insert(at, new_extent);
    let merged = merged_extent_from(entries[at - 1], raw);
    entries.insert_ensures(at, new_extent);
    lemma_merge_leaf_blocks(inserted, at - 1, raw);
    inserted.update(at - 1, merged).remove_ensures(at);
    assert(inserted.update(at - 1, merged).remove(at) =~= entries.update(at - 1, merged));
}

} // verus!
