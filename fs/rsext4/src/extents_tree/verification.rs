//! Verus specifications for extent-tree node parsing.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::ExtentNode;
#[cfg(verus_only)]
use crate::disknode::{Ext4Extent, Ext4ExtentIdx};

verus! {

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

/// Contract of `ExtentTree::parse_node`.
pub open spec fn parse_node_ensures(bytes: Seq<u8>, ret: Result<ExtentNode, crate::error::Ext4Error>) -> bool {
    match ret {
        Ok(node) => {
            let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
            accepted_parse_node_valid(&node, capacity)
        }
        Err(_) => true,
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
                accepted_parse_node_valid(&node, capacity)
            }
            Err(_) => true,
        },
{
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
