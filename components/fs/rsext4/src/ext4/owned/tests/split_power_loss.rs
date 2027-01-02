//! Power loss after the commit of an extent split that allocated tree blocks.
//!
//! Each case commits the running transaction without writing the metadata
//! caches back first, as a full log or another operation would, then mounts
//! the bytes the device holds. The block bitmaps, the descriptors and the
//! superblock must agree, and the bitmaps must count every tree block as used.

use super::{pending_shrink::power_loss, *};
use crate::{
    PreallocationOptions, RangeOperation, ZeroRangeOptions,
    blockgroup_description::Ext4GroupDesc,
    bmalloc::{AbsoluteBN, BGIndex},
    cache::bitmap::{BitmapCache, CacheKey},
};

const BLOCK: u64 = 4096;
/// Two splits in the middle of one extent give five extents, and the inode
/// holds four.
const FILE_BLOCKS: u64 = 16;
const FIRST_SPLIT: u64 = 2;
pub(super) const SECOND_SPLIT: u64 = 6;

#[test]
fn a_committed_split_by_a_write_keeps_its_tree_blocks_allocated() {
    let (mut mount, number) = file_with_one_split(Extent::Unwritten);
    assert!(tree_blocks(&mut mount, number).is_empty());
    write_second_block(&mut mount, number);
    mount.device.commit().unwrap();

    let mut remounted = power_loss(&mut mount);
    assert_eq!(tree_blocks(&mut remounted, number).len(), 2);
    assert_allocation_agrees(&mut remounted, number);
}

#[test]
fn a_committed_split_by_a_zero_range_keeps_its_tree_blocks_allocated() {
    let (mut mount, number) = file_with_one_split(Extent::Written);
    assert!(tree_blocks(&mut mount, number).is_empty());
    zero_block(&mut mount, number, SECOND_SPLIT);
    mount.device.commit().unwrap();

    let mut remounted = power_loss(&mut mount);
    assert_eq!(tree_blocks(&mut remounted, number).len(), 2);
    assert_allocation_agrees(&mut remounted, number);
}

#[test]
fn a_descriptor_published_after_a_split_agrees_with_the_committed_bitmap() {
    let (mut mount, number) = file_with_one_split(Extent::Unwritten);
    write_second_block(&mut mount, number);
    // A new inode publishes the descriptor of its group.
    create_file(&mut mount);
    mount.device.commit().unwrap();

    let mut remounted = power_loss(&mut mount);
    assert_allocation_agrees(&mut remounted, number);
    remounted.truncate_inode(number, 0).unwrap();
    assert_allocation_agrees(&mut remounted, number);
}

#[test]
fn a_split_that_runs_out_of_space_returns_the_block_it_took() {
    for extent in [Extent::Unwritten, Extent::Written] {
        let (mut mount, number) = file_with_one_split(extent);
        leave_one_free_block(&mut mount);
        let error = match extent {
            Extent::Unwritten => {
                let data = alloc::vec![7; BLOCK as usize];
                mount.write_inode(number, SECOND_SPLIT * BLOCK, &data)
            }
            Extent::Written => mount.operate_inode_range(
                number,
                SECOND_SPLIT * BLOCK,
                BLOCK,
                RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE),
            ),
        }
        .unwrap_err();
        assert_eq!(error.kind(), crate::Ext4ErrorKind::NoSpace);
        assert_eq!(free_blocks(&mount), 1, "{extent:?}");
        assert!(tree_blocks(&mut mount, number).is_empty());
        mount.device.commit().unwrap();
        assert_allocation_agrees(&mut power_loss(&mut mount), number);
    }
}

#[test]
fn a_bitmap_changed_without_changing_its_count_is_committed() {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    let taken = mount.filesystem.alloc_block(&mut mount.device).unwrap();
    mount.sync().unwrap();
    let fs = &mut mount.filesystem;
    let before = fs.group_counter_snapshot();
    let other = fs
        .with_metadata_transaction(&mut mount.device, 8, |fs, device| {
            let other = fs.alloc_block(device)?;
            fs.free_block(device, taken)?;
            fs.flush_changed_group_metadata(device, &before)?;
            Ok(other)
        })
        .unwrap();
    mount.device.commit().unwrap();

    let mut remounted = power_loss(&mut mount);
    assert!(block_is_used(&mut remounted, other));
    assert!(!block_is_used(&mut remounted, taken));
    assert_allocation_agrees(&mut remounted, number);
}

#[test]
fn a_split_publishes_the_free_block_count_of_the_superblock() {
    let (mut mount, number) = file_with_one_split(Extent::Unwritten);
    let free = free_blocks(&mount);
    write_second_block(&mut mount, number);
    assert_eq!(free_blocks(&mount), free - 2);
    mount.device.commit().unwrap();
    let mut bytes = [0; BLOCK as usize];
    mount
        .device
        .read_blocks(&mut bytes, AbsoluteBN::new(0), 1)
        .unwrap();
    let superblock = &bytes[1024..];
    assert_eq!(superblock[0x0c..0x10], (free as u32 - 2).to_le_bytes());
}

#[test]
fn a_split_can_write_a_dirty_bitmap_out_of_a_full_cache() {
    for extent in [Extent::Unwritten, Extent::Written] {
        let (mut mount, number) = file_with_one_split(extent);
        mount.filesystem.bitmap_cache = BitmapCache::new(1);
        mount.filesystem.alloc_inode(&mut mount.device).unwrap();
        match extent {
            Extent::Unwritten => write_second_block(&mut mount, number),
            Extent::Written => zero_block(&mut mount, number, SECOND_SPLIT),
        }
    }
}

#[test]
fn a_committed_write_past_the_end_keeps_the_size_with_the_written_extent() {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    mount
        .preallocate_inode(
            number,
            0,
            FILE_BLOCKS * BLOCK,
            PreallocationOptions::KEEP_SIZE,
        )
        .unwrap();
    mount.write_inode(number, 0, &[7; BLOCK as usize]).unwrap();
    mount
        .write_inode(number, SECOND_SPLIT * BLOCK, &[7; BLOCK as usize])
        .unwrap();
    mount.sync().unwrap();
    mount
        .write_inode(number, 10 * BLOCK, &[7; BLOCK as usize])
        .unwrap();
    mount.device.commit().unwrap();

    let mut remounted = power_loss(&mut mount);
    let size = remounted
        .filesystem
        .get_inode_by_num(&mut remounted.device, number)
        .unwrap()
        .size();
    assert_eq!(size, 11 * BLOCK);
    assert_eq!(tree_blocks(&mut remounted, number).len(), 2);
    assert_allocation_agrees(&mut remounted, number);
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Extent {
    Written,
    Unwritten,
}

/// A synced file of one extent that one block has split into three.
fn file_with_one_split(extent: Extent) -> (TestMount, InodeNumber) {
    split_once(mounted_filesystem(), extent)
}

pub(super) fn split_once(mut mount: TestMount, extent: Extent) -> (TestMount, InodeNumber) {
    let number = mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(b"split").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    let length = FILE_BLOCKS * BLOCK;
    match extent {
        Extent::Unwritten => {
            mount
                .preallocate_inode(number, 0, length, PreallocationOptions::EXTEND_SIZE)
                .unwrap();
            let data = alloc::vec![7; BLOCK as usize];
            mount
                .write_inode(number, FIRST_SPLIT * BLOCK, &data)
                .unwrap();
        }
        Extent::Written => {
            let data = alloc::vec![7; length as usize];
            mount.write_inode(number, 0, &data).unwrap();
            zero_block(&mut mount, number, FIRST_SPLIT);
        }
    }
    mount.sync().unwrap();
    (mount, number)
}

/// Splits the extent in the inode root for a second time.
pub(super) fn write_second_block(mount: &mut TestMount, number: InodeNumber) {
    let data = alloc::vec![7; BLOCK as usize];
    mount
        .write_inode(number, SECOND_SPLIT * BLOCK, &data)
        .unwrap();
}

pub(super) fn zero_block(mount: &mut TestMount, number: InodeNumber, block: u64) {
    mount
        .operate_inode_range(
            number,
            block * BLOCK,
            BLOCK,
            RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE),
        )
        .unwrap();
}

fn leave_one_free_block(mount: &mut TestMount) {
    leave_free_blocks(mount, 1);
}

pub(super) fn leave_free_blocks(mount: &mut TestMount, left: u64) {
    while free_blocks(mount) > left {
        let mut count = (free_blocks(mount) - left).min(1024) as u32;
        while mount
            .filesystem
            .alloc_blocks(&mut mount.device, count)
            .is_err()
        {
            count /= 2;
        }
    }
    mount.sync().unwrap();
}

pub(super) fn free_blocks(mount: &TestMount) -> u64 {
    mount
        .filesystem
        .group_descs
        .iter()
        .map(|descriptor| u64::from(descriptor.free_blocks_count()))
        .sum()
}

/// The extent tree of a file below its inode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Tree {
    pub(super) depth: u16,
    pub(super) blocks: Vec<AbsoluteBN>,
    /// The entries of each leaf, as the disk holds them.
    pub(super) leaves: Vec<Vec<u8>>,
}

pub(super) fn tree(mount: &mut TestMount, number: InodeNumber) -> Tree {
    const HEADER: usize = 12;
    const ENTRY: usize = 12;
    let inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    let root: Vec<u8> = inode.i_block.iter().flat_map(|w| w.to_le_bytes()).collect();
    let half = |node: &[u8], at: usize| u16::from_le_bytes([node[at], node[at + 1]]);
    let mut tree = Tree {
        depth: half(&root, 6),
        ..Tree::default()
    };
    let mut pending = alloc::vec![(root, tree.depth)];
    while let Some((node, depth)) = pending.pop() {
        assert_eq!((half(&node, 0), half(&node, 6)), (0xf30a, depth));
        let entries = &node[HEADER..][..usize::from(half(&node, 2)) * ENTRY];
        if depth == 0 {
            tree.leaves.push(entries.to_vec());
            continue;
        }
        for entry in entries.chunks(ENTRY) {
            let low = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            let block = AbsoluteBN::new(u64::from(half(entry, 8)) << 32 | u64::from(low));
            let mut child = alloc::vec![0; BLOCK as usize];
            mount.device.read_blocks(&mut child, block, 1).unwrap();
            tree.blocks.push(block);
            pending.push((child, depth - 1));
        }
    }
    tree
}

fn tree_blocks(mount: &mut TestMount, number: InodeNumber) -> Vec<AbsoluteBN> {
    tree(mount, number).blocks
}

fn block_bitmap(mount: &mut TestMount, group: BGIndex) -> Vec<u8> {
    let block = mount.filesystem.group_descs[group.as_usize().unwrap()].block_bitmap();
    mount
        .filesystem
        .bitmap_cache
        .get_or_load(
            &mut mount.device,
            CacheKey::new_block(group),
            AbsoluteBN::new(block),
        )
        .unwrap()
        .data
        .to_vec()
}

pub(super) fn block_is_used(mount: &mut TestMount, block: AbsoluteBN) -> bool {
    let (group, bit) = mount
        .filesystem
        .block_allocator
        .global_to_group(block)
        .unwrap();
    let bit = bit.as_usize().unwrap();
    block_bitmap(mount, group)[bit / 8] & (1 << (bit % 8)) != 0
}

/// The bitmaps, the descriptors and the superblock agree, and the tree blocks
/// of the file count as used.
pub(super) fn assert_allocation_agrees(mount: &mut TestMount, number: InodeNumber) {
    for index in 0..mount.filesystem.group_count {
        let bitmap = block_bitmap(mount, BGIndex::new(index));
        let descriptor: Ext4GroupDesc = mount.filesystem.group_descs[index as usize];
        let free: u32 = bitmap.iter().map(|byte| byte.count_zeros()).sum();
        assert_eq!(descriptor.free_blocks_count(), free, "group {index}");
        let mut computed = descriptor;
        computed.update_bitmap_checksums(&mount.filesystem.superblock, Some(&bitmap), None);
        assert_eq!(
            (
                descriptor.bg_block_bitmap_csum_lo,
                descriptor.bg_block_bitmap_csum_hi
            ),
            (
                computed.bg_block_bitmap_csum_lo,
                computed.bg_block_bitmap_csum_hi
            ),
            "group {index}"
        );
    }
    assert_eq!(
        mount.filesystem.superblock.free_blocks_count(),
        free_blocks(mount)
    );
    for block in tree_blocks(mount, number) {
        assert!(block_is_used(mount, block), "tree block {block:?}");
    }
}
