//! Concrete proof witnesses for extent parsing and tree-wide mapping.

use vstd::prelude::*;

use super::verification::{
    ExtentTreeModel, decoded_header, decoded_index_entry, decoded_leaf_extent,
    lemma_decoded_index_layout_equiv, lemma_decoded_leaf_layout_equiv, node_layout_valid,
    witness_idx_entry, witness_leaf_entry,
};
use crate::{
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx},
    verification::{index_entries_strictly_increasing, leaf_entries_ordered_nonoverlapping},
};

verus! {

pub open spec fn witness_leaf_bytes(second_start: u8) -> Seq<u8> {
    seq![
        0x0Au8, 0xF3u8, 2u8, 0u8, 2u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8,
        3u8, 0u8, 0u8, 0u8, 4u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8,
        second_start, 0u8, 0u8, 0u8, 2u8, 0x80u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8,
    ]
}

pub open spec fn witness_index_bytes(first: u8, second: u8) -> Seq<u8> {
    seq![
        0x0Au8, 0xF3u8, 2u8, 0u8, 2u8, 0u8, 1u8, 0u8, 0u8, 0u8, 0u8, 0u8,
        first, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8,
        second, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8, 0u8,
    ]
}

/// A legal touching two-entry leaf layout is accepted, while an overlapping
/// layout with the same first entry is rejected by the byte-level predicate.
pub proof fn witness_parse_leaf_layout()
    ensures
        node_layout_valid(witness_leaf_bytes(7)),
        !node_layout_valid(witness_leaf_bytes(6)),
{
    let bytes = witness_leaf_bytes(7);
    let entries = seq![witness_leaf_entry(3, 4), witness_leaf_entry(7, 0x8002)];
    assert(bytes == witness_leaf_bytes(7));
    assert(bytes.len() == 36);
    assert(entries[0] == witness_leaf_entry(3, 4));
    assert(entries[1] == witness_leaf_entry(7, 0x8002));
    assert(witness_leaf_entry(3, 4) == decoded_leaf_extent(witness_leaf_bytes(7), 12))
        by (compute_only);
    assert(witness_leaf_entry(7, 0x8002) == decoded_leaf_extent(witness_leaf_bytes(7), 24))
        by (compute_only);
    assert(decoded_leaf_extent(bytes, 12) == decoded_leaf_extent(witness_leaf_bytes(7), 12));
    assert(decoded_leaf_extent(bytes, 24) == decoded_leaf_extent(witness_leaf_bytes(7), 24));
    assert forall|j: int| 0 <= j < 2 implies entries[j] == decoded_leaf_extent(bytes, 12 + 12 * j) by {
        assert(j == 0 || j == 1);
        if j == 0 {
            assert(entries[0] == decoded_leaf_extent(bytes, 12));
        } else {
            assert(j == 1);
            assert(12 + 12 * j == 24);
        }
    };
    lemma_decoded_leaf_layout_equiv(bytes, 2, entries);
    super::verification::witness_legal_two_entry_leaf();
    assert(leaf_entries_ordered_nonoverlapping(entries));
    assert(decoded_header(bytes) == decoded_header(witness_leaf_bytes(7)));
    assert(decoded_header(witness_leaf_bytes(7)).eh_magic == 0xF30Au16) by (compute_only);
    assert(decoded_header(witness_leaf_bytes(7)).eh_entries == 2) by (compute_only);
    assert(decoded_header(witness_leaf_bytes(7)).eh_max == 2) by (compute_only);
    assert(decoded_header(witness_leaf_bytes(7)).eh_depth == 0) by (compute_only);
    assert(decoded_header(witness_leaf_bytes(7)).eh_generation == 0) by (compute_only);
    assert(node_layout_valid(bytes));

    let overlap = witness_leaf_bytes(6);
    let overlap_entries = seq![witness_leaf_entry(3, 4), witness_leaf_entry(6, 0x8002)];
    assert(overlap == witness_leaf_bytes(6));
    assert(overlap.len() == 36);
    assert(overlap_entries[0] == witness_leaf_entry(3, 4));
    assert(overlap_entries[1] == witness_leaf_entry(6, 0x8002));
    assert(witness_leaf_entry(3, 4) == decoded_leaf_extent(witness_leaf_bytes(6), 12))
        by (compute_only);
    assert(witness_leaf_entry(6, 0x8002) == decoded_leaf_extent(witness_leaf_bytes(6), 24))
        by (compute_only);
    assert(decoded_leaf_extent(overlap, 12) == decoded_leaf_extent(witness_leaf_bytes(6), 12));
    assert(decoded_leaf_extent(overlap, 24) == decoded_leaf_extent(witness_leaf_bytes(6), 24));
    assert forall|j: int|
        0 <= j < 2 implies overlap_entries[j] == decoded_leaf_extent(overlap, 12 + 12 * j) by {
        assert(j == 0 || j == 1);
        if j == 0 {
            assert(overlap_entries[0] == decoded_leaf_extent(overlap, 12));
        } else {
            assert(j == 1);
            assert(12 + 12 * j == 24);
        }
    };
    lemma_decoded_leaf_layout_equiv(overlap, 2, overlap_entries);
    super::verification::witness_overlapping_leaf_entries();
    assert(!leaf_entries_ordered_nonoverlapping(overlap_entries));
    assert(!node_layout_valid(overlap));
}

/// Ordered index keys are accepted; duplicate and descending keys are rejected.
pub proof fn witness_parse_index_layout()
    ensures
        node_layout_valid(witness_index_bytes(3, 7)),
        !node_layout_valid(witness_index_bytes(3, 3)),
        !node_layout_valid(witness_index_bytes(7, 3)),
{
    let bytes = witness_index_bytes(3, 7);
    let entries = seq![witness_idx_entry(3), witness_idx_entry(7)];
    assert(bytes == witness_index_bytes(3, 7));
    assert(bytes.len() == 36);
    assert(entries[0] == witness_idx_entry(3));
    assert(entries[1] == witness_idx_entry(7));
    assert(witness_idx_entry(3) == decoded_index_entry(witness_index_bytes(3, 7), 12))
        by (compute_only);
    assert(witness_idx_entry(7) == decoded_index_entry(witness_index_bytes(3, 7), 24))
        by (compute_only);
    assert(decoded_index_entry(bytes, 12) == decoded_index_entry(witness_index_bytes(3, 7), 12));
    assert(decoded_index_entry(bytes, 24) == decoded_index_entry(witness_index_bytes(3, 7), 24));
    assert forall|j: int| 0 <= j < 2 implies entries[j] == decoded_index_entry(bytes, 12 + 12 * j) by {
        assert(j == 0 || j == 1);
        if j == 0 {
            assert(entries[0] == decoded_index_entry(bytes, 12));
        } else {
            assert(j == 1);
            assert(12 + 12 * j == 24);
        }
    };
    lemma_decoded_index_layout_equiv(bytes, 2, entries);
    super::verification::witness_legal_two_entry_index();
    assert(index_entries_strictly_increasing(entries));
    assert(decoded_header(bytes) == decoded_header(witness_index_bytes(3, 7)));
    assert(decoded_header(witness_index_bytes(3, 7)).eh_magic == 0xF30Au16) by (compute_only);
    assert(decoded_header(witness_index_bytes(3, 7)).eh_entries == 2) by (compute_only);
    assert(decoded_header(witness_index_bytes(3, 7)).eh_max == 2) by (compute_only);
    assert(decoded_header(witness_index_bytes(3, 7)).eh_depth == 1) by (compute_only);
    assert(node_layout_valid(bytes));

    let duplicate = witness_index_bytes(3, 3);
    let duplicate_entries = seq![witness_idx_entry(3), witness_idx_entry(3)];
    assert(duplicate == witness_index_bytes(3, 3));
    assert(duplicate.len() == 36);
    assert(duplicate_entries[0] == witness_idx_entry(3));
    assert(duplicate_entries[1] == witness_idx_entry(3));
    assert(witness_idx_entry(3) == decoded_index_entry(witness_index_bytes(3, 3), 12))
        by (compute_only);
    assert(witness_idx_entry(3) == decoded_index_entry(witness_index_bytes(3, 3), 24))
        by (compute_only);
    assert(decoded_index_entry(duplicate, 12) == decoded_index_entry(witness_index_bytes(3, 3), 12));
    assert(decoded_index_entry(duplicate, 24) == decoded_index_entry(witness_index_bytes(3, 3), 24));
    assert forall|j: int|
        0 <= j < 2 implies duplicate_entries[j] == decoded_index_entry(duplicate, 12 + 12 * j) by {
        assert(j == 0 || j == 1);
        if j == 0 {
            assert(duplicate_entries[0] == decoded_index_entry(duplicate, 12));
        } else {
            assert(j == 1);
            assert(12 + 12 * j == 24);
        }
    };
    lemma_decoded_index_layout_equiv(duplicate, 2, duplicate_entries);
    super::verification::witness_unordered_index_entries();
    assert(!index_entries_strictly_increasing(duplicate_entries));
    assert(!node_layout_valid(duplicate));

    let descending = witness_index_bytes(7, 3);
    let descending_entries = seq![witness_idx_entry(7), witness_idx_entry(3)];
    assert(descending == witness_index_bytes(7, 3));
    assert(descending.len() == 36);
    assert(descending_entries[0] == witness_idx_entry(7));
    assert(descending_entries[1] == witness_idx_entry(3));
    assert(witness_idx_entry(7) == decoded_index_entry(witness_index_bytes(7, 3), 12))
        by (compute_only);
    assert(witness_idx_entry(3) == decoded_index_entry(witness_index_bytes(7, 3), 24))
        by (compute_only);
    assert(decoded_index_entry(descending, 12) == decoded_index_entry(witness_index_bytes(7, 3), 12));
    assert(decoded_index_entry(descending, 24) == decoded_index_entry(witness_index_bytes(7, 3), 24));
    assert forall|j: int|
        0 <= j < 2 implies descending_entries[j] == decoded_index_entry(descending, 12 + 12 * j) by {
        assert(j == 0 || j == 1);
        if j == 0 {
            assert(descending_entries[0] == decoded_index_entry(descending, 12));
        } else {
            assert(j == 1);
            assert(12 + 12 * j == 24);
        }
    };
    lemma_decoded_index_layout_equiv(descending, 2, descending_entries);
    assert(!index_entries_strictly_increasing(descending_entries));
    assert(!node_layout_valid(descending));
}

pub open spec fn witness_header(depth: u16, count: u16) -> Ext4ExtentHeader {
    Ext4ExtentHeader {
        eh_magic: 0xF30A,
        eh_entries: count,
        eh_max: 2,
        eh_depth: depth,
        eh_generation: 0,
    }
}

pub open spec fn witness_extent(key: u32, len: u16, phys: u32) -> Ext4Extent {
    Ext4Extent { ee_block: key, ee_len: len, ee_start_hi: 0, ee_start_lo: phys }
}

pub open spec fn witness_index(key: u32, block: u32) -> Ext4ExtentIdx {
    Ext4ExtentIdx { ei_block: key, ei_leaf_lo: block, ei_leaf_hi: 0, ei_unused: 0 }
}

pub open spec fn left_extents(physical: u32) -> Seq<Ext4Extent> {
    seq![witness_extent(2, 3, physical), witness_extent(6, 0x8002, 40)]
}

pub open spec fn right_extents() -> Seq<Ext4Extent> {
    seq![witness_extent(8, 2, 50)]
}

pub open spec fn left_model(physical: u32) -> ExtentTreeModel {
    ExtentTreeModel::Leaf { header: witness_header(0, 2), extents: left_extents(physical) }
}

pub open spec fn right_model() -> ExtentTreeModel {
    ExtentTreeModel::Leaf { header: witness_header(0, 1), extents: right_extents() }
}

pub open spec fn root_model(physical: u32) -> ExtentTreeModel {
    ExtentTreeModel::Index {
        header: witness_header(1, 2),
        entries: seq![witness_index(2, 2), witness_index(8, 3)],
        children: seq![left_model(physical), right_model()],
    }
}

} // verus!
