//! Splits that allocate more than one tree block, across groups or up a tree,
//! under power loss, device faults and a full disk.

use std::sync::LazyLock;

use super::{
    namespace::FaultGuard,
    pending_shrink::{fail_sector, power_loss},
    power_cut::{cut_at_every_write, device_image, mount_image, written_sectors},
    split_power_loss::*,
    *,
};
use crate::{
    Ext4ErrorKind, PreallocationOptions,
    bmalloc::{AbsoluteBN, BGIndex},
    cache::bitmap::{BitmapCache, CacheKey},
};

const BLOCK: u64 = 4096;
/// Enough single-block extents to fill the four leaves under an inode root.
const FILE_BLOCKS: u64 = 1000;
/// Bytes of a volume with one full block group and a small second one.
const TWO_GROUPS: usize = (32768 + 2048) * BLOCK as usize;

/// A file whose next write splits every full node from a leaf to the inode root.
pub(super) struct Cascade {
    pub(super) image: Vec<u8>,
    pub(super) number: InodeNumber,
    pub(super) block: u64,
    /// The tree blocks the write allocates.
    pub(super) needed: u64,
    pub(super) before: Tree,
    pub(super) after: Tree,
}

impl Cascade {
    pub(super) fn write(&self, mount: &mut TestMount) -> Ext4Result<()> {
        mount.write_inode(
            self.number,
            self.block * BLOCK,
            &alloc::vec![7; BLOCK as usize],
        )
    }

    pub(super) fn assert_old_or_new(&self, mount: &mut TestMount) {
        assert_allocation_agrees(mount, self.number);
        let tree = tree(mount, self.number);
        let mut bytes = alloc::vec![0; BLOCK as usize];
        mount
            .read_inode(self.number, self.block * BLOCK, &mut bytes)
            .unwrap();
        if tree == self.before {
            assert!(bytes.iter().all(|byte| *byte == 0));
        } else {
            assert_eq!(tree, self.after);
            assert!(bytes.iter().all(|byte| *byte == 7));
        }
    }

    /// Cuts the power at every device write of the split, its commit and its
    /// checkpoint. `check` also gets whether the cut left the new tree.
    pub(super) fn assert_every_cut_leaves_old_or_new(
        &self,
        mut check: impl FnMut(&mut TestMount, bool),
    ) {
        let mut mount = mount_image(self.image.clone());
        let (mut old, mut new) = (0, 0);
        cut_at_every_write(
            &mut mount,
            |mount| {
                self.write(mount).unwrap();
                mount.device.commit().unwrap();
                mount.device.umount_commit().unwrap();
            },
            |cut| {
                self.assert_old_or_new(cut);
                let split = tree(cut, self.number) != self.before;
                check(cut, split);
                if split {
                    new += 1;
                } else {
                    old += 1;
                }
            },
        );
        assert!(old > 0 && new > 0);
    }

    /// Runs out of space at each allocation of the split.
    pub(super) fn assert_no_room_changes_nothing(&self) {
        let assert_unchanged = |mount: &mut TestMount, left| {
            assert_eq!(free_blocks(mount), left);
            assert_eq!(tree(mount, self.number), self.before);
            assert_allocation_agrees(mount, self.number);
        };
        for left in 0..self.needed {
            let mut mount = mount_image(self.image.clone());
            leave_free_blocks(&mut mount, left);
            let error = self.write(&mut mount).unwrap_err();
            assert_eq!(error.kind(), Ext4ErrorKind::NoSpace, "{left} blocks left");
            assert_unchanged(&mut mount, left);
            mount.device.commit().unwrap();
            assert_unchanged(&mut power_loss(&mut mount), left);
        }
    }
}

/// Building the file takes most of the time of these tests, so they share it.
static CASCADE: LazyLock<Cascade> = LazyLock::new(|| {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    mount
        .preallocate_inode(
            number,
            0,
            FILE_BLOCKS * BLOCK,
            PreallocationOptions::EXTEND_SIZE,
        )
        .unwrap();
    for block in (1..FILE_BLOCKS).step_by(2) {
        let before = tree(&mut mount, number);
        let image = (before.blocks.len() == 4).then(|| {
            mount.sync().unwrap();
            mount.device.umount_commit().unwrap();
            device_image(&mut mount)
        });
        let free = free_blocks(&mount);
        mount
            .write_inode(number, block * BLOCK, &alloc::vec![7; BLOCK as usize])
            .unwrap();
        let after = tree(&mut mount, number);
        if after.depth == 2 {
            return Cascade {
                image: image.unwrap(),
                number,
                block,
                needed: free - free_blocks(&mount),
                before,
                after,
            };
        }
    }
    panic!("the inode root never overflowed");
});

#[test]
fn a_cascading_split_survives_power_loss_at_every_write() {
    assert!(CASCADE.needed > 1);
    CASCADE.assert_every_cut_leaves_old_or_new(|_, _| {});
}

#[test]
fn a_cascading_split_without_room_for_every_block_changes_nothing() {
    CASCADE.assert_no_room_changes_nothing();
}

#[test]
fn a_device_fault_in_the_commit_of_a_split_leaves_the_old_or_the_new_tree() {
    fn commit(mount: &mut TestMount) -> Ext4Result<()> {
        mount.device.commit()?;
        mount.device.umount_commit()
    }
    let after_write = || {
        let mut mount = mount_image(CASCADE.image.clone());
        CASCADE.write(&mut mount).unwrap();
        mount
    };
    let assert_aborted = |mount: &mut TestMount| {
        let error = mount
            .write_inode(CASCADE.number, 0, &[7; BLOCK as usize])
            .unwrap_err();
        assert_eq!(error.kind(), Ext4ErrorKind::JournalAborted);
        CASCADE.assert_old_or_new(&mut power_loss(mount));
    };

    let mut mount = after_write();
    let mut sectors = written_sectors(|| commit(&mut mount).unwrap());
    sectors.sort_unstable();
    sectors.dedup();
    for sector in sectors {
        let mut mount = after_write();
        fail_sector(sector);
        assert_eq!(commit(&mut mount).unwrap_err().kind(), Ext4ErrorKind::Io);
        assert_aborted(&mut mount);
    }

    let mut mount = after_write();
    {
        let _fault = FaultGuard::arm_flush();
        assert_eq!(commit(&mut mount).unwrap_err().kind(), Ext4ErrorKind::Io);
    }
    assert_aborted(&mut mount);
}

#[test]
fn a_split_across_two_groups_survives_power_loss_at_every_write() {
    // With room for one bitmap, taking a block of the second group writes the
    // changed bitmap of the first out in the middle of the split.
    for (extent, bitmaps) in [(Extent::Unwritten, None), (Extent::Written, Some(1))] {
        let (mut mount, number) = split_once(mounted_filesystem_of(TWO_GROUPS), extent);
        loop {
            let count = match mount.filesystem.group_descs[0].free_blocks_count() {
                0..=1 => break,
                // Single blocks at the end, so that no request is too long for
                // the first group and moves on to the second.
                2..=2048 => 1,
                _ => 1024,
            };
            mount
                .filesystem
                .alloc_blocks(&mut mount.device, count)
                .unwrap();
        }
        mount.sync().unwrap();
        mount.device.umount_commit().unwrap();
        if let Some(bitmaps) = bitmaps {
            mount.filesystem.bitmap_cache = BitmapCache::new(bitmaps);
        }
        let free = |mount: &TestMount| {
            [0, 1].map(|group| mount.filesystem.group_descs[group].free_blocks_count())
        };
        let [first, second] = free(&mount);
        let before = tree(&mut mount, number);
        let mut trees = Vec::new();
        cut_at_every_write(
            &mut mount,
            |mount| {
                match extent {
                    Extent::Unwritten => write_second_block(mount, number),
                    Extent::Written => zero_block(mount, number, SECOND_SPLIT),
                }
                assert_eq!(free(mount), [first - 1, second - 1]);
                mount.device.commit().unwrap();
                mount.device.umount_commit().unwrap();
            },
            |cut| {
                assert_allocation_agrees(cut, number);
                trees.push(tree(cut, number));
            },
        );
        let after = tree(&mut mount, number);
        assert_eq!(after.blocks.len(), 2);
        assert!(trees.contains(&before) && trees.contains(&after));
        assert!(trees.iter().all(|tree| *tree == before || *tree == after));
    }
}

#[test]
fn a_failed_transaction_restores_a_bitmap_and_its_change_count() {
    let mut mount = mounted_filesystem_of(TWO_GROUPS);
    let first = CacheKey::new_block(BGIndex::new(0));
    // One entry, so reading the second group's bitmap writes the first's out.
    mount.filesystem.bitmap_cache = BitmapCache::new(1);
    let bitmap = |mount: &mut TestMount, group: u32| {
        let block = mount.filesystem.group_descs[group as usize].block_bitmap();
        let bitmap = mount.filesystem.bitmap_cache.get_or_load(
            &mut mount.device,
            CacheKey::new_block(BGIndex::new(group)),
            AbsoluteBN::new(block),
        );
        bitmap.unwrap().data.to_vec()
    };
    mount.filesystem.alloc_block(&mut mount.device).unwrap();
    let count = mount.filesystem.bitmap_cache.change_count(&first);
    let bits = bitmap(&mut mount, 0);
    assert_eq!(count, 1);

    let (fs, device) = (&mut mount.filesystem, &mut mount.device);
    let other = fs.group_descs[1].block_bitmap();
    let failed: Ext4Result<()> = fs.with_metadata_transaction(device, 8, |fs, device| {
        fs.alloc_block(device)?;
        assert_eq!(fs.bitmap_cache.change_count(&first), 2);
        fs.bitmap_cache.get_or_load(
            device,
            CacheKey::new_block(BGIndex::new(1)),
            AbsoluteBN::new(other),
        )?;
        assert!(fs.bitmap_cache.get(&first).is_none());
        assert_eq!(fs.bitmap_cache.change_count(&first), 2);
        Err(Ext4Error::io())
    });
    failed.unwrap_err();
    assert_eq!(mount.filesystem.bitmap_cache.change_count(&first), count);
    assert_eq!(bitmap(&mut mount, 0), bits);

    // Evicted and read again, the count goes on from where it was.
    bitmap(&mut mount, 1);
    bitmap(&mut mount, 0);
    mount.filesystem.alloc_block(&mut mount.device).unwrap();
    assert_eq!(
        mount.filesystem.bitmap_cache.change_count(&first),
        count + 1
    );
}
