//! What a reap uses of its reservation when the external attribute block has
//! a block group of its own, which `InodeOwnedBlocks::group_count` leaves out.
//!
//! Every metadata block the reap can change is a separate one here: the
//! inode, its data and its attribute block lie in groups whose descriptors
//! are in different descriptor blocks, the inode before it on the orphan list
//! is in another inode table, and the bitmap cache is full of dirty bitmaps
//! that the reap does not change.

use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

use super::super::*;
use crate::{
    DeviceCapabilities, DeviceGeometry, MkfsOptions, SectorId, XattrNamespace, XattrSetMode,
    bmalloc::BGIndex,
    cache::bitmap::{BitmapCache, CacheKey},
    dir::get_inode_with_num,
    file::{mkfile, set_inode_xattr, unlink, write_inode_data},
    jbd2::jbdstruct::{JBD2_BLOCKTYPE_SUPERBLOCK_V1, JournalSuperBlock},
    mkfs_with_options,
    runtime::Clock,
};

const BLOCK: usize = 1024;
const GROUP_BLOCKS: u64 = 8192;
/// The groups of the inode, its data and its attribute block. A descriptor
/// block of 1 KiB holds 16 descriptors.
const INODE_GROUP: u32 = 1;
const DATA_GROUP: u32 = 16;
const XATTR_GROUP: u32 = 32;
/// Groups whose block bitmaps fill the cache, one for each bitmap the reap
/// loads: the inode bitmaps of both orphans and the block bitmaps of the data
/// and the attribute block.
const OTHER_GROUPS: [u32; 4] = [3, 4, 5, 6];

/// Keeps only the blocks written to it.
struct SparseDevice(BTreeMap<u64, Box<[u8]>>);

impl BlockIo for SparseDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (block, chunk) in (sector.raw()..).zip(buffer.chunks(BLOCK)) {
            self.0.insert(block, chunk.into());
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        for (block, chunk) in (sector.raw()..).zip(buffer.chunks_mut(BLOCK)) {
            match self.0.get(&block) {
                Some(stored) => chunk.copy_from_slice(stored),
                None => chunk.fill(0),
            }
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK as u32, u64::from(XATTR_GROUP + 2) * GROUP_BLOCKS)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            ..DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
}

impl Clock for SparseDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Device = Jbd2Dev<SparseDevice>;

fn fill_blocks_before(dev: &mut Device, fs: &mut Ext4FileSystem, group: u32) {
    for earlier in 0..group as usize {
        let free = fs.group_descs[earlier].free_blocks_count();
        if free > 0 {
            fs.alloc_blocks(dev, free).expect("fill a group");
        }
    }
}

fn group_of_block(fs: &Ext4FileSystem, block: AbsoluteBN) -> u32 {
    fs.block_allocator.global_to_group(block).unwrap().0.raw()
}

/// An orphan with an attribute block in `XATTR_GROUP` and, if `with_data`, a
/// data block in `DATA_GROUP`, second on the orphan list.
fn orphan(with_data: bool) -> (Device, Ext4FileSystem, InodeNumber) {
    let mut dev = Jbd2Dev::initial_jbd2dev(0, SparseDevice(BTreeMap::new()), true);
    dev.set_filesystem_block_size(BLOCK).expect("block size");
    let options = MkfsOptions {
        block_size: BLOCK as u32,
        ..MkfsOptions::default()
    };
    mkfs_with_options(&mut dev, options).expect("mkfs");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount");

    let mut numbers = Vec::new();
    for (group, path) in ["/file", "/head"].into_iter().enumerate() {
        let free = fs.group_descs[group].free_inodes_count();
        fs.alloc_inodes(&mut dev, free).expect("fill the group");
        mkfile(&mut dev, &mut fs, path, None, None).expect("mkfile");
        let (number, _) = get_inode_with_num(&mut fs, &mut dev, path)
            .expect("lookup")
            .expect("present");
        numbers.push(number);
    }
    let file = numbers[0];
    if with_data {
        fill_blocks_before(&mut dev, &mut fs, DATA_GROUP);
        write_inode_data(&mut dev, &mut fs, file, 0, &[0x5a; BLOCK]).expect("write");
    }
    fill_blocks_before(&mut dev, &mut fs, XATTR_GROUP);
    set_inode_xattr(
        &mut dev,
        &mut fs,
        file,
        XattrNamespace::User,
        b"large",
        &[0x5a; 512],
        XattrSetMode::Create,
    )
    .expect("set an attribute too large for the inode");
    for path in ["/file", "/head"] {
        assert!(unlink(&mut fs, &mut dev, path).unwrap().requires_reap());
    }
    fs.sync_filesystem(&mut dev).expect("sync");
    dev.commit().expect("commit");

    fs.bitmap_cache = BitmapCache::new(OTHER_GROUPS.len());
    for group in OTHER_GROUPS {
        let block = AbsoluteBN::new(fs.group_descs[group as usize].block_bitmap());
        fs.bitmap_cache
            .modify(
                &mut dev,
                CacheKey::new_block(BGIndex::new(group)),
                block,
                |_| (),
            )
            .expect("dirty a bitmap");
    }
    assert_layout(&mut dev, &mut fs, file, numbers[1], with_data);
    (dev, fs, file)
}

fn assert_layout(
    dev: &mut Device,
    fs: &mut Ext4FileSystem,
    file: InodeNumber,
    head: InodeNumber,
    with_data: bool,
) {
    let group_of_inode =
        |fs: &Ext4FileSystem, number| fs.inode_allocator.global_to_group(number).unwrap().0.raw();
    assert_eq!(group_of_inode(fs, file), INODE_GROUP);
    assert_eq!(group_of_inode(fs, head), INODE_GROUP + 1);
    assert_eq!(fs.superblock.s_last_orphan, head.raw());

    let mut inode = fs.get_inode_by_num(dev, file).unwrap();
    let store = read_external_store(dev, fs, &inode).unwrap().unwrap();
    assert_eq!(external_store_revoke_records(Some(&store)), 1, "not shared");
    assert_eq!(
        group_of_block(fs, AbsoluteBN::new(inode.file_acl())),
        XATTR_GROUP
    );
    let owned = inode_owned_blocks(fs, dev, file, &mut inode)
        .unwrap()
        .unwrap();
    assert!(owned.metadata.is_empty());
    let data: Vec<u32> = (owned.data.iter())
        .map(|run| group_of_block(fs, run.last()))
        .collect();
    let expected = if with_data { vec![DATA_GROUP] } else { vec![] };
    assert_eq!(data, expected);

    let per_block = fs.superblock.descs_per_block();
    let descriptor_blocks = [INODE_GROUP, DATA_GROUP, XATTR_GROUP].map(|group| group / per_block);
    assert_eq!(descriptor_blocks, [0, 1, 2]);
    let cache = fs.bitmap_cache.stats();
    assert_eq!(cache.dirty_entries, cache.max_entries);
}

/// Reaps inside a handle of `metadata` credits, which the reap's own handle
/// joins, so that `metadata` bounds the blocks it may change.
fn reap_within(metadata: usize, with_data: bool) -> Ext4Result<()> {
    let (mut dev, mut fs, file) = orphan(with_data);
    let credits = TransactionCredits::metadata_with_revokes(metadata, 1);
    fs.with_metadata_transaction(&mut dev, credits, |fs, dev| {
        reap_unlinked_inode(fs, dev, file)
    })
}

/// Without data the reap changes the inode, the inode before it, the
/// superblock, the inode bitmap and the block bitmap of the attribute block
/// with a descriptor each. It writes out a dirty bitmap to load each of the
/// two, and one more to load the inode bitmap of the inode before it, which
/// the walk of the orphan list reads. A data block in a third group adds a
/// bitmap, a descriptor and another bitmap written out.
#[test]
fn the_reservation_covers_an_attribute_block_in_a_group_of_its_own() {
    for (with_data, used, reserved) in [(false, 10, 29), (true, 13, 30)] {
        let (mut dev, mut fs, file) = orphan(with_data);
        let mut inode = fs.get_inode_by_num(&mut dev, file).unwrap();
        let (_, credits) = reap_plan(&mut fs, &mut dev, file, &mut inode, (true, 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            credits,
            TransactionCredits::metadata_with_revokes(reserved, 1)
        );

        reap_within(used, with_data).expect("the credits the reap uses");
        let error = reap_within(used - 1, with_data).expect_err("one credit fewer");
        assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    }
}

/// A journal whose largest transaction is exactly the reservation: 30
/// metadata credits and one for the revoke record.
#[test]
fn a_journal_that_just_holds_the_reservation_takes_the_reap() {
    let (mut dev, mut fs, file) = orphan(true);
    let start = fs.journal_sb_block_start.expect("journal");
    let mut journal = JournalSuperBlock::default();
    journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
    journal.s_blocksize = BLOCK as u32;
    journal.s_maxlen = 99;
    journal.s_first = 1;
    journal.s_sequence = 1;
    dev.flush().expect("checkpoint");
    dev.set_journal_superblock(journal, start)
        .expect("install a small journal");
    assert_eq!(dev.transaction_credit_limit().unwrap(), Some(31));

    let free_before = fs.group_descs[XATTR_GROUP as usize].free_blocks_count();
    reap_unlinked_inode(&mut fs, &mut dev, file).expect("reap");
    let free_after = fs.group_descs[XATTR_GROUP as usize].free_blocks_count();
    assert_eq!(free_after, free_before + 1);
    assert!(!fs.orphan_contains(&mut dev, file).unwrap());
}
