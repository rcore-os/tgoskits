//! Splits of an external index node, in a tree with every node on the path of
//! the write full, under power loss, a full disk and a full bitmap cache.

use std::sync::LazyLock;

use super::{
    power_cut::{device_image, mount_image},
    split_faults::Cascade,
    split_power_loss::*,
    *,
};
use crate::{
    PreallocationOptions,
    bmalloc::AbsoluteBN,
    cache::bitmap::BitmapCache,
    disknode::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx},
    extents_tree::{ExtentNode, ExtentTree},
};

const BLOCK: usize = 4096;
/// The entries that fit in one external node.
const NODE_ENTRIES: usize = 340;
const ROOT_ENTRIES: usize = 4;
/// The full index node under the root, and the full leaf under that node.
const FULL_INDEX: usize = 1;
const FULL_LEAF: usize = 170;
/// The extent of the full leaf that the write splits, the only one that is
/// unwritten and the only one of more than one block.
const TARGET_EXTENT: usize = 100;
const TARGET_BLOCKS: u32 = 3;
/// What the blocks of the target hold on the device, which no read may show.
const STALE: u8 = 0xee;
/// One block for each entry of the full index node except the full leaf, one
/// for each extent of that leaf except the target, one for each other child of
/// the root, and the target.
const FILE_BLOCKS: usize =
    (NODE_ENTRIES - 1) + (NODE_ENTRIES - 1) + (ROOT_ENTRIES - 1) + TARGET_BLOCKS as usize;

/// Writing the file to this shape would take tens of thousands of splits, so
/// the test writes the nodes itself.
static INDEX_SPLIT: LazyLock<Cascade> = LazyLock::new(|| {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    let length = (FILE_BLOCKS * BLOCK) as u64;
    mount
        .preallocate_inode(number, 0, length, PreallocationOptions::EXTEND_SIZE)
        .unwrap();
    let block = store_full_path(&mut mount, number);
    mount.sync().unwrap();
    mount.device.umount_commit().unwrap();

    let image = device_image(&mut mount);
    let mut mount = mount_image(image.clone());
    let mut cascade = Cascade {
        image,
        number,
        block,
        needed: free_blocks(&mount),
        before: tree(&mut mount, number),
        after: Tree::default(),
    };
    cascade.write(&mut mount).unwrap();
    cascade.needed -= free_blocks(&mount);
    cascade.after = tree(&mut mount, number);
    cascade
});

/// Replaces the one extent of the file with a tree of depth two over the same
/// blocks, and returns the logical block in the middle of the target extent.
fn store_full_path(mount: &mut TestMount, number: InodeNumber) -> u64 {
    let (fs, device) = (&mut mount.filesystem, &mut mount.device);
    let mut inode = fs.get_inode_by_num(device, number).unwrap();
    let first = ExtentTree::with_filesystem(&mut inode, fs, number)
        .find_extent(device, 0)
        .unwrap()
        .unwrap();
    assert_eq!(first.len() as usize, FILE_BLOCKS);

    let (mut logical, mut target) = (0, 0);
    let mut nodes = 0;
    let mut store = |fs: &mut Ext4FileSystem, device: &mut _, node: &ExtentNode, start| {
        let block = fs.alloc_block(device).unwrap();
        ExtentTree::with_filesystem(&mut inode, fs, number)
            .write_node_to_block(device, block, node)
            .unwrap();
        nodes += 1;
        index_entry(start, block)
    };
    let mut root = Vec::new();
    for index in 0..ROOT_ENTRIES {
        let index_start = logical;
        let mut leaves = Vec::new();
        for leaf in 0..if index == FULL_INDEX { NODE_ENTRIES } else { 1 } {
            let full = (index, leaf) == (FULL_INDEX, FULL_LEAF);
            let leaf_start = logical;
            let mut extents = Vec::new();
            for extent in 0..if full { NODE_ENTRIES } else { 1 } {
                let physical = first.start_block() + u64::from(logical);
                if full && extent == TARGET_EXTENT {
                    target = u64::from(logical) + 1;
                    extents
                        .push(Ext4Extent::new_unwritten(logical, physical, TARGET_BLOCKS).unwrap());
                    for block in physical..physical + u64::from(TARGET_BLOCKS) {
                        device
                            .write_blocks(&[STALE; BLOCK], AbsoluteBN::new(block), 1, false)
                            .unwrap();
                    }
                    logical += TARGET_BLOCKS;
                    continue;
                }
                device
                    .write_blocks(
                        &[pattern(logical); BLOCK],
                        AbsoluteBN::new(physical),
                        1,
                        false,
                    )
                    .unwrap();
                extents.push(Ext4Extent::new(logical, physical, 1));
                logical += 1;
            }
            let node = ExtentNode::Leaf {
                header: header(extents.len(), NODE_ENTRIES, 0),
                entries: extents,
            };
            leaves.push(store(fs, device, &node, leaf_start));
        }
        let node = ExtentNode::Index {
            header: header(leaves.len(), NODE_ENTRIES, 1),
            entries: leaves,
        };
        root.push(store(fs, device, &node, index_start));
    }
    assert_eq!(logical as usize, FILE_BLOCKS);

    ExtentTree::with_filesystem(&mut inode, fs, number)
        .store_root_to_inode(&ExtentNode::Index {
            header: header(root.len(), ROOT_ENTRIES, 2),
            entries: root,
        })
        .unwrap();
    let sectors = (FILE_BLOCKS + nodes) * (BLOCK / 512);
    inode
        .set_blocks_count(sectors as u64, BLOCK as u32, true)
        .unwrap();
    fs.modify_inode(device, number, |on_disk| *on_disk = inode)
        .unwrap();
    target
}

fn header(entries: usize, max: usize, depth: u16) -> Ext4ExtentHeader {
    Ext4ExtentHeader {
        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
        eh_entries: entries as u16,
        eh_max: max as u16,
        eh_depth: depth,
        eh_generation: 0,
    }
}

fn index_entry(start: u32, block: AbsoluteBN) -> Ext4ExtentIdx {
    Ext4ExtentIdx {
        ei_block: start,
        ei_leaf_lo: block.raw() as u32,
        ei_leaf_hi: (block.raw() >> 32) as u16,
        ei_unused: 0,
    }
}

/// What the file holds in a written block.
fn pattern(logical: u32) -> u8 {
    (logical % 250) as u8 + 1
}

/// Reads `blocks` of the file, of which the split leaves the target unwritten
/// but for its middle block.
fn assert_contents(mount: &mut TestMount, blocks: Range<u32>, split: bool) {
    let mut bytes = alloc::vec![0; blocks.len() * BLOCK];
    let offset = u64::from(blocks.start) * BLOCK as u64;
    let read = mount.read_inode(INDEX_SPLIT.number, offset, &mut bytes);
    assert_eq!(read.unwrap(), bytes.len());
    let middle = INDEX_SPLIT.block as u32;
    for (logical, block) in blocks.zip(bytes.chunks(BLOCK)) {
        let expected = match logical {
            _ if logical == middle && split => 7,
            _ if logical.abs_diff(middle) <= 1 => 0,
            _ => pattern(logical),
        };
        assert!(block.iter().all(|byte| *byte == expected), "{logical}");
    }
}

/// The logical and the physical block of each block the leaves map, in order.
fn mapping(tree: &Tree) -> Vec<(u32, u64)> {
    use crate::endian::DiskFormat;
    // `tree` visits the last child of a node first.
    let leaves = tree.leaves.iter().rev();
    leaves
        .flat_map(|leaf| leaf.chunks(12).map(Ext4Extent::from_disk_bytes))
        .flat_map(|extent| {
            (0..extent.len()).map(move |block| {
                (
                    extent.ee_block + block,
                    extent.start_block() + u64::from(block),
                )
            })
        })
        .collect()
}

#[test]
fn a_full_index_node_splits_without_losing_a_mapping() {
    let (before, after) = (&INDEX_SPLIT.before, &INDEX_SPLIT.after);
    // The root of depth two is full, and gets one more entry only from a split
    // of an index node below it, so a third level shows that split.
    assert_eq!((before.depth, after.depth), (2, 3));
    // A right half of the leaf, one of the index node, and two nodes that take
    // the root's entries, one of them counted as its right half.
    assert_eq!(INDEX_SPLIT.needed, 4);
    assert_eq!(after.blocks.len(), before.blocks.len() + 4);
    assert_eq!(after.leaves.len(), before.leaves.len() + 1);
    assert_eq!(mapping(before).len(), FILE_BLOCKS);
    assert_eq!(mapping(after), mapping(before));

    let mut mount = mount_image(INDEX_SPLIT.image.clone());
    INDEX_SPLIT.write(&mut mount).unwrap();
    assert_contents(&mut mount, 0..FILE_BLOCKS as u32, true);
}

#[test]
fn an_index_node_split_survives_power_loss_at_every_write() {
    let block = INDEX_SPLIT.block as u32;
    INDEX_SPLIT.assert_every_cut_leaves_old_or_new(|cut, split| {
        assert_contents(cut, block - 2..block + 3, split);
    });
}

#[test]
fn an_index_node_split_without_room_for_every_block_changes_nothing() {
    INDEX_SPLIT.assert_no_room_changes_nothing();
}

#[test]
fn a_split_of_every_node_fits_its_journal_credits_with_none_to_spare() {
    let mut mount = mount_image(INDEX_SPLIT.image.clone());
    assert_eq!(mount.filesystem.group_count, 1);
    // The split loads the block bitmap into a cache with room for one, which
    // writes the changed inode bitmap out. That takes the last credit.
    mount.filesystem.bitmap_cache = BitmapCache::new(1);
    mount.filesystem.alloc_inode(&mut mount.device).unwrap();
    INDEX_SPLIT.write(&mut mount).unwrap();
    assert_eq!(tree(&mut mount, INDEX_SPLIT.number), INDEX_SPLIT.after);
}
