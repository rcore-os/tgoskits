//! Host regression coverage for extent-tree readers on encoded inline roots
//! and external nodes. Only metadata block I/O is substituted.

use super::*;
use crate::{
    blockdev::MetadataBlockRead,
    bmalloc::AbsoluteBN,
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx, Ext4Inode},
    endian::DiskFormat,
    error::{Ext4Error, Ext4ErrorKind, Ext4Result},
};

const TREE_TOTAL_BLOCKS: u64 = 64;
const LEFT_BLOCK: u64 = 2;
const RIGHT_BLOCK: u64 = 3;
const BEFORE_FIRST_KEY_BLOCK: u32 = 1;
const SPARSE_HOLE_BLOCK: u32 = 5;
const UNWRITTEN_BLOCK: u32 = 7;
const NEXT_SUBTREE_BLOCK: u32 = 8;

type NodeBytes = [u8; NODE_BYTES];

struct FixedReader<'a> {
    nodes: &'a [(u64, NodeBytes)],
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
        let (_, bytes) = self
            .nodes
            .iter()
            .find(|(id, _)| *id == block.raw())
            .unwrap_or_else(|| panic!("unexpected metadata read: {}", block.raw()));
        inspect(bytes)
    }
}

fn node_bytes<T: DiskFormat>(depth: u16, entries: &[T]) -> NodeBytes {
    let mut bytes = [0; NODE_BYTES];
    let header = Ext4ExtentHeader {
        eh_entries: entries.len() as u16,
        eh_depth: depth,
        ..Ext4ExtentHeader::new()
    };
    header.to_disk_bytes(&mut bytes[..Ext4ExtentHeader::disk_size()]);
    for (slot, entry) in entries.iter().enumerate() {
        let offset = Ext4ExtentHeader::disk_size() + slot * T::disk_size();
        entry.to_disk_bytes(&mut bytes[offset..offset + T::disk_size()]);
    }
    bytes
}

fn leaf_nodes() -> [(u64, NodeBytes); 2] {
    [
        (
            LEFT_BLOCK,
            node_bytes(
                0,
                &[Ext4Extent::new(2, 30, 3), Ext4Extent::new(6, 40, 0x8002)],
            ),
        ),
        (RIGHT_BLOCK, node_bytes(0, &[Ext4Extent::new(8, 50, 2)])),
    ]
}

fn index(key: u32, block: u64) -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: key,
        ei_leaf_lo: block as u32,
        ei_leaf_hi: 0,
        ei_unused: 0,
    }
}

fn inode_with_root(root: &ExtentNode) -> Ext4Inode {
    let mut inode = Ext4Inode::default();
    inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
    ExtentTree::new(&mut inode, NODE_BYTES)
        .store_root_to_inode(root)
        .unwrap();
    inode
}

fn tree_inode(depth: u16) -> Ext4Inode {
    inode_with_root(&ExtentNode::Index {
        header: Ext4ExtentHeader {
            eh_entries: 2,
            eh_depth: depth,
            ..Ext4ExtentHeader::new()
        },
        entries: alloc::vec![index(2, LEFT_BLOCK), index(NEXT_SUBTREE_BLOCK, RIGHT_BLOCK)],
    })
}

fn root_child(root: &ExtentNode, position: usize) -> (&Ext4ExtentIdx, Option<u32>) {
    let ExtentNode::Index { entries, .. } = root else {
        panic!("expected index root");
    };
    (
        &entries[position],
        super::parse::child_upper_bound(entries, position, None),
    )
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
    let mut inode = tree_inode(1);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let root = tree.load_root_from_inode().unwrap();
    let mut reader = FixedReader {
        nodes: &leaf_nodes(),
        fail_block: 0,
    };

    let (idx0, upper) = root_child(&root, 0);
    match tree.read_child_node(&mut reader, idx0, 0, upper) {
        Ok(ExtentNode::Leaf { entries, .. }) => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0], Ext4Extent::new(2, 30, 3));
            assert_eq!(entries[1], Ext4Extent::new(6, 40, 0x8002));
        }
        _ => panic!("unexpected child read"),
    }
    assert!(tree.read_child_node(&mut reader, idx0, 1, upper).is_err());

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
    let mut inode = inode_with_root(&ExtentNode::Leaf {
        header: Ext4ExtentHeader {
            eh_entries: 2,
            ..Ext4ExtentHeader::new()
        },
        entries: alloc::vec![Ext4Extent::new(2, 30, 3), Ext4Extent::new(6, 40, 0x8002)],
    });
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
    let mut inode = tree_inode(1);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let root = tree.load_root_from_inode().unwrap();
    let mut reader = FixedReader {
        nodes: &leaf_nodes(),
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
    let prefix = expected_run(0, 20, 1);
    let mut out = alloc::vec![prefix];
    for node in [&root, &leaf_root] {
        tree.collect_runs_in_node(&mut reader, node, 10, 3, &mut out)
            .unwrap();
        assert_eq!(out, [prefix]);
    }

    // A reversed public query must not even decode the root.
    tree.inode.i_block.fill(0);
    assert_eq!(
        tree.initialized_runs_with_reader(&mut reader, 10, 3),
        Ok(Vec::new())
    );
}

fn check_corrupt_path(
    tree: &mut ExtentTree<'_>,
    reader: &mut FixedReader<'_>,
    start: u32,
    end: u32,
) {
    let root = tree.load_root_from_inode().unwrap();
    assert_eq!(
        tree.find_in_node(reader, &root, start).unwrap_err().kind(),
        Ext4ErrorKind::Corrupted,
    );
    assert_eq!(
        tree.map_block_with_reader(reader, start)
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::Corrupted,
    );
    assert_eq!(
        tree.initialized_runs_with_reader(reader, start, end)
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::Corrupted,
    );
}

#[test]
fn extent_tree_reader_rejects_only_visited_corrupt_leaves() {
    let mut inode = tree_inode(1);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let root = tree.load_root_from_inode().unwrap();
    let right = Ext4Extent::new(8, 50, 2);
    // The left leaf must be nonempty and end at or before the right key, 8.
    for left in [
        node_bytes(0, &[Ext4Extent::new(2, 30, 7)]),
        node_bytes::<Ext4Extent>(0, &[]),
    ] {
        let mut reader = FixedReader {
            nodes: &[(LEFT_BLOCK, left), (RIGHT_BLOCK, node_bytes(0, &[right]))],
            fail_block: 0,
        };
        check_corrupt_path(&mut tree, &mut reader, 7, 9);
        check_find(&mut tree, &mut reader, &root, 8, Some(right));
        assert_eq!(
            tree.map_block_with_reader(&mut reader, 8),
            Ok(ExtentBlockMapping::Initialized(AbsoluteBN::new(50))),
        );
        check_collect(&tree, &mut reader, &root, 8, 9, &[expected_run(8, 50, 2)]);
    }

    tree.store_root_to_inode(&ExtentNode::Leaf {
        header: Ext4ExtentHeader::new(),
        entries: Vec::new(),
    })
    .unwrap();
    assert_eq!(
        tree.map_block_with_reader(&mut AlwaysFailReader, 7),
        Ok(ExtentBlockMapping::Hole)
    );
}

#[test]
fn extent_tree_reader_last_child_inherits_ancestor_bound() {
    let mut inode = tree_inode(2);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let nodes = |last_key, last_len| {
        [
            (
                LEFT_BLOCK,
                node_bytes(1, &[index(2, 4), index(last_key, 5)]),
            ),
            (RIGHT_BLOCK, node_bytes(1, &[index(8, 6)])),
            (4, node_bytes(0, &[Ext4Extent::new(2, 30, 3)])),
            (5, node_bytes(0, &[Ext4Extent::new(last_key, 40, last_len)])),
            (
                6,
                node_bytes(
                    0,
                    &[
                        Ext4Extent::new(8, 50, 2),
                        Ext4Extent::new(u32::MAX - 2, 60, 2),
                    ],
                ),
            ),
        ]
    };

    // The key 8 itself is outside [2, 8), even when selecting the first leaf.
    let mut bad_index = FixedReader {
        nodes: &nodes(8, 1),
        fail_block: 0,
    };
    check_corrupt_path(&mut tree, &mut bad_index, 2, 2);

    // Both keys are valid, but the last leaf [6, 9) crosses the root boundary.
    let mut overlap = FixedReader {
        nodes: &nodes(6, 3),
        fail_block: 0,
    };
    check_corrupt_path(&mut tree, &mut overlap, 7, 8);
    assert_eq!(
        tree.map_block_with_reader(&mut overlap, 2),
        Ok(ExtentBlockMapping::Initialized(AbsoluteBN::new(30))),
    );

    let mut reader = FixedReader {
        nodes: &nodes(6, 2),
        fail_block: 0,
    };
    let root = tree.load_root_from_inode().unwrap();
    for (block, extent, mapping) in [
        (5, None, ExtentBlockMapping::Hole),
        (
            7,
            Some(Ext4Extent::new(6, 40, 2)),
            ExtentBlockMapping::Initialized(AbsoluteBN::new(41)),
        ),
        (
            8,
            Some(Ext4Extent::new(8, 50, 2)),
            ExtentBlockMapping::Initialized(AbsoluteBN::new(50)),
        ),
        (
            u32::MAX - 1,
            Some(Ext4Extent::new(u32::MAX - 2, 60, 2)),
            ExtentBlockMapping::Initialized(AbsoluteBN::new(61)),
        ),
        (u32::MAX, None, ExtentBlockMapping::Hole),
    ] {
        check_find(&mut tree, &mut reader, &root, block, extent);
        assert_eq!(tree.map_block_with_reader(&mut reader, block), Ok(mapping));
    }
    assert_eq!(
        tree.initialized_runs_with_reader(&mut reader, 5, u32::MAX)
            .unwrap(),
        [
            expected_run(6, 40, 2),
            expected_run(8, 50, 2),
            expected_run(u32::MAX - 2, 60, 2),
        ],
    );
    check_collect(&tree, &mut reader, &root, u32::MAX, u32::MAX, &[]);
}

/// A required child-read failure propagates through `read_child_node`,
/// `find_in_node` and `collect_runs_in_node`; unrelated subtrees still succeed.
#[test]
fn extent_tree_reader_failure_propagation() {
    let mut inode = tree_inode(1);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let root = tree.load_root_from_inode().unwrap();
    let (idx0, upper0) = root_child(&root, 0);
    let (idx1, upper1) = root_child(&root, 1);
    let nodes = leaf_nodes();
    let mut fail_leaf0 = FixedReader {
        nodes: &nodes,
        fail_block: LEFT_BLOCK,
    };
    assert!(
        tree.read_child_node(&mut fail_leaf0, idx0, 0, upper0)
            .is_err()
    );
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
        nodes: &nodes,
        fail_block: RIGHT_BLOCK,
    };
    assert!(
        tree.read_child_node(&mut fail_leaf1, idx1, 0, upper1)
            .is_err()
    );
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
    let mut inode = tree_inode(1);
    let mut tree = ExtentTree::new(&mut inode, NODE_BYTES);
    let mut reader = AlwaysFailReader;
    assert_eq!(
        tree.map_block_with_reader(&mut reader, 8),
        Err(Ext4Error::io().with_operation("test:injected_read")),
    );
}
