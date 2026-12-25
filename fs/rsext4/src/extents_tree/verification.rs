//! Verus specifications for extent-tree node parsing.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::ExtentNode;
#[cfg(verus_only)]
use crate::disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx};
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};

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

/// Contract of `ExtentTree::parse_node`.
pub open spec fn parse_node_ensures(bytes: Seq<u8>, ret: Result<ExtentNode, crate::error::Ext4Error>) -> bool {
    match ret {
        Ok(node) => {
            let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
            &&& accepted_parse_node_valid(&node, capacity)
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
        assert(decoded_leaf_entries_valid(bytes, count));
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
