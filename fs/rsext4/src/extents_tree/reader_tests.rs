//! Host regression coverage for the fixed extent-tree reader scenarios.
//!
//! These scenarios exercise the production inline-root reader, parser,
//! `find_in_node`, `map_block_with_reader` and `collect_runs_in_node` paths on a
//! concrete two-leaf tree. They preserve the fixed-tree behavior previously
//! checked by the retired model-checking harnesses; arbitrary-depth tree induction is not
//! claimed here.

use super::*;
use crate::{
    blockdev::MetadataBlockRead,
    bmalloc::AbsoluteBN,
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx, Ext4Inode},
    endian::DiskFormat,
    error::{Ext4Error, Ext4Result},
};

const TREE_TOTAL_BLOCKS: u64 = 64;
const LEAF0_BLOCK: u64 = 2;
const LEAF1_BLOCK: u64 = 3;
const BEFORE_FIRST_KEY_BLOCK: u32 = 1;
const SPARSE_HOLE_BLOCK: u32 = 5;
const UNWRITTEN_BLOCK: u32 = 7;
const NEXT_SUBTREE_BLOCK: u32 = 8;

struct FixedReader<'a> {
    leaf0: &'a [u8; NODE_BYTES],
    leaf1: &'a [u8; NODE_BYTES],
    fail_block: u64,
}

struct AlwaysFailReader;

const NODE_BYTES: usize = 60;

impl MetadataBlockRead for AlwaysFailReader {
    fn total_blocks(&self) -> u64 {
        TREE_TOTAL_BLOCKS
    }

    fn with_block<T>(
        &mut self,
        _block: AbsoluteBN,
        _inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        Err(Ext4Error::io().with_operation("test:injected_read"))
    }
}

impl MetadataBlockRead for FixedReader<'_> {
    fn total_blocks(&self) -> u64 {
        TREE_TOTAL_BLOCKS
    }

    fn with_block<T>(
        &mut self,
        block: AbsoluteBN,
        inspect: impl FnOnce(&[u8]) -> Ext4Result<T>,
    ) -> Ext4Result<T> {
        if block.raw() == self.fail_block {
            return Err(Ext4Error::io().with_operation("test:injected_read"));
        }
        if block.raw() == LEAF0_BLOCK {
            inspect(self.leaf0)
        } else if block.raw() == LEAF1_BLOCK {
            inspect(self.leaf1)
        } else {
            Err(Ext4Error::corrupted().with_operation("test:unknown_block"))
        }
    }
}

fn write_leaf_node(bytes: &mut [u8; NODE_BYTES], entries: &[Ext4Extent]) {
    let header = Ext4ExtentHeader {
        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
        eh_entries: entries.len() as u16,
        eh_max: 4,
        eh_depth: 0,
        eh_generation: 0,
    };
    header.to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
    for (slot, extent) in entries.iter().enumerate() {
        let offset = Ext4ExtentHeader::disk_size() + slot * Ext4Extent::disk_size();
        extent.to_disk_bytes(&mut bytes[offset..offset + Ext4Extent::disk_size()]);
    }
}

fn tree_root_node() -> ExtentNode {
    ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 2,
            eh_max: 4,
            eh_depth: 1,
            eh_generation: 0,
        },
        entries: alloc::vec![
            Ext4ExtentIdx {
                ei_block: 2,
                ei_leaf_lo: LEAF0_BLOCK as u32,
                ei_leaf_hi: 0,
                ei_unused: 0,
            },
            Ext4ExtentIdx {
                ei_block: 8,
                ei_leaf_lo: LEAF1_BLOCK as u32,
                ei_leaf_hi: 0,
                ei_unused: 0,
            },
        ],
    }
}

fn tree_inode() -> Ext4Inode {
    let mut inode = Ext4Inode::default();
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    inode.i_block = [
        0x0002_F30A,
        0x0001_0004,
        0,
        2,
        2,
        0,
        8,
        3,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    inode
}

fn tree_inode_leaf() -> Ext4Inode {
    let mut inode = Ext4Inode::default();
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    inode.i_block = [
        0x0002_F30A,
        0x0000_0004,
        0,
        2,
        3,
        30,
        6,
        0x0000_8002,
        40,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    inode
}

fn expected_run(logical_start: u32, physical_start: u64, len: u32) -> ExtentRun {
    ExtentRun {
        logical_start,
        physical_start: AbsoluteBN::new(physical_start),
        len,
    }
}

fn check_find(
    tree: &mut ExtentTree<'_>,
    reader: &mut FixedReader<'_>,
    root: &ExtentNode,
    lblock: u32,
    expected_extent: Option<Ext4Extent>,
) {
    match tree.find_in_node(reader, root, lblock) {
        Ok(actual) => assert_eq!(actual, expected_extent),
        Err(error) => panic!("find_in_node failed: {error:?}"),
    }
}

fn check_collect(
    tree: &ExtentTree<'_>,
    reader: &mut FixedReader<'_>,
    root: &ExtentNode,
    start: u32,
    end: u32,
    expected: &[ExtentRun],
) {
    let mut runs = Vec::new();
    match tree.collect_runs_in_node(reader, root, start, end, &mut runs) {
        Ok(()) => assert_eq!(&runs[..], expected),
        Err(error) => panic!("collect_runs_in_node failed: {error:?}"),
    }
}

/// The inline depth-1 root resolves representative boundary and interior
/// logical blocks through the real child reader, parser and `find_in_node`.
#[test]
fn extent_tree_reader_lookup_paths() {
    let mut leaf0_bytes = [0u8; NODE_BYTES];
    write_leaf_node(
        &mut leaf0_bytes,
        &[Ext4Extent::new(2, 30, 3), Ext4Extent::new(6, 40, 0x8002)],
    );
    let mut leaf1_bytes = [0u8; NODE_BYTES];
    write_leaf_node(&mut leaf1_bytes, &[Ext4Extent::new(8, 50, 2)]);

    let root = tree_root_node();
    let mut inode = tree_inode();
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let mut reader = FixedReader {
        leaf0: &leaf0_bytes,
        leaf1: &leaf1_bytes,
        fail_block: 0,
    };

    let idx0 = Ext4ExtentIdx {
        ei_block: 2,
        ei_leaf_lo: LEAF0_BLOCK as u32,
        ei_leaf_hi: 0,
        ei_unused: 0,
    };
    match tree.read_child_node(&mut reader, &idx0, 0) {
        Ok(ExtentNode::Leaf { entries, .. }) => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0], Ext4Extent::new(2, 30, 3));
            assert_eq!(entries[1], Ext4Extent::new(6, 40, 0x8002));
        }
        _ => panic!("unexpected child read"),
    }
    assert!(tree.read_child_node(&mut reader, &idx0, 1).is_err());

    check_find(&mut tree, &mut reader, &root, BEFORE_FIRST_KEY_BLOCK, None);
    check_find(
        &mut tree,
        &mut reader,
        &root,
        4,
        Some(Ext4Extent::new(2, 30, 3)),
    );
    check_find(&mut tree, &mut reader, &root, SPARSE_HOLE_BLOCK, None);
    check_find(
        &mut tree,
        &mut reader,
        &root,
        UNWRITTEN_BLOCK,
        Some(Ext4Extent::new(6, 40, 0x8002)),
    );
    check_find(
        &mut tree,
        &mut reader,
        &root,
        NEXT_SUBTREE_BLOCK,
        Some(Ext4Extent::new(8, 50, 2)),
    );
    check_find(&mut tree, &mut reader, &root, u32::MAX, None);
    assert_eq!(
        tree.map_block_with_reader(&mut reader, BEFORE_FIRST_KEY_BLOCK),
        Ok(ExtentBlockMapping::Hole),
    );
    assert_eq!(
        tree.map_block_with_reader(&mut reader, NEXT_SUBTREE_BLOCK),
        Ok(ExtentBlockMapping::Initialized(AbsoluteBN::new(50))),
    );
}

#[test]
fn extent_tree_reader_mapping_path() {
    let mut inode = tree_inode_leaf();
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let mut reader = AlwaysFailReader;
    match tree.map_block_with_reader(&mut reader, UNWRITTEN_BLOCK) {
        Ok(mapping) => {
            assert_eq!(mapping, ExtentBlockMapping::Unwritten(AbsoluteBN::new(41)));
        }
        Err(error) => panic!("mapping failed: {error:?}"),
    }
}

/// Closed ranges are clipped in order across both subtrees through the real
/// recursive collector, including single-block, reversed and `u32::MAX` queries.
#[test]
fn extent_tree_reader_range_collection() {
    let mut leaf0_bytes = [0u8; NODE_BYTES];
    write_leaf_node(
        &mut leaf0_bytes,
        &[Ext4Extent::new(2, 30, 3), Ext4Extent::new(6, 40, 0x8002)],
    );
    let mut leaf1_bytes = [0u8; NODE_BYTES];
    write_leaf_node(&mut leaf1_bytes, &[Ext4Extent::new(8, 50, 2)]);

    let root = tree_root_node();
    let mut inode = tree_inode();
    let tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let mut reader = FixedReader {
        leaf0: &leaf0_bytes,
        leaf1: &leaf1_bytes,
        fail_block: 0,
    };

    check_collect(
        &tree,
        &mut reader,
        &root,
        3,
        8,
        &[expected_run(3, 31, 2), expected_run(8, 50, 1)],
    );
    check_collect(
        &tree,
        &mut reader,
        &root,
        0,
        u32::MAX,
        &[expected_run(2, 30, 3), expected_run(8, 50, 2)],
    );
    check_collect(&tree, &mut reader, &root, 10, 3, &[]);
    check_collect(&tree, &mut reader, &root, 4, 4, &[expected_run(4, 32, 1)]);
    check_collect(&tree, &mut reader, &root, 7, 7, &[]);
    check_collect(&tree, &mut reader, &root, 8, 8, &[expected_run(8, 50, 1)]);
    let leaf_root = ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
            eh_entries: 1,
            eh_max: 4,
            eh_depth: 0,
            eh_generation: 0,
        },
        entries: alloc::vec![Ext4Extent::new(2, 30, 18)],
    };
    check_collect(&tree, &mut reader, &leaf_root, 10, 3, &[]);
}

/// A required child-read failure propagates through `read_child_node`,
/// `find_in_node` and `collect_runs_in_node`; unrelated subtrees still succeed.
#[test]
fn extent_tree_reader_failure_propagation() {
    let mut leaf0_bytes = [0u8; NODE_BYTES];
    write_leaf_node(
        &mut leaf0_bytes,
        &[Ext4Extent::new(2, 30, 3), Ext4Extent::new(6, 40, 0x8002)],
    );
    let mut leaf1_bytes = [0u8; NODE_BYTES];
    write_leaf_node(&mut leaf1_bytes, &[Ext4Extent::new(8, 50, 2)]);

    let root = tree_root_node();
    let mut inode = tree_inode();
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let idx0 = Ext4ExtentIdx {
        ei_block: 2,
        ei_leaf_lo: LEAF0_BLOCK as u32,
        ei_leaf_hi: 0,
        ei_unused: 0,
    };
    let idx1 = Ext4ExtentIdx {
        ei_block: 8,
        ei_leaf_lo: LEAF1_BLOCK as u32,
        ei_leaf_hi: 0,
        ei_unused: 0,
    };

    let mut fail_leaf0 = FixedReader {
        leaf0: &leaf0_bytes,
        leaf1: &leaf1_bytes,
        fail_block: LEAF0_BLOCK,
    };
    assert!(tree.read_child_node(&mut fail_leaf0, &idx0, 0).is_err());
    assert!(tree.find_in_node(&mut fail_leaf0, &root, 7).is_err());
    assert!(tree.find_in_node(&mut fail_leaf0, &root, 0).is_err());
    let mut direct_out = Vec::new();
    assert!(
        tree.collect_runs_in_node(&mut fail_leaf0, &root, 3, 8, &mut direct_out)
            .is_err()
    );
    assert!(direct_out.is_empty());
    check_collect(
        &tree,
        &mut fail_leaf0,
        &root,
        8,
        8,
        &[expected_run(8, 50, 1)],
    );
    check_collect(&tree, &mut fail_leaf0, &root, 10, 3, &[]);

    let mut fail_leaf1 = FixedReader {
        leaf0: &leaf0_bytes,
        leaf1: &leaf1_bytes,
        fail_block: LEAF1_BLOCK,
    };
    assert!(tree.read_child_node(&mut fail_leaf1, &idx1, 0).is_err());
    check_find(
        &mut tree,
        &mut fail_leaf1,
        &root,
        7,
        Some(Ext4Extent::new(6, 40, 0x8002)),
    );
    let mut left_out = Vec::new();
    assert_eq!(
        tree.collect_runs_in_node(&mut fail_leaf1, &root, 3, 8, &mut left_out),
        Err(Ext4Error::io().with_operation("test:injected_read")),
    );
    assert_eq!(left_out, [expected_run(3, 31, 2)]);
    check_collect(
        &tree,
        &mut fail_leaf1,
        &root,
        3,
        5,
        &[expected_run(3, 31, 2)],
    );
    check_collect(&tree, &mut fail_leaf1, &root, 10, 3, &[]);
}

#[test]
fn extent_tree_reader_mapping_failure() {
    let mut inode = tree_inode();
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let mut reader = AlwaysFailReader;
    assert_eq!(
        tree.map_block_with_reader(&mut reader, 8),
        Err(Ext4Error::io().with_operation("test:injected_read")),
    );
}
