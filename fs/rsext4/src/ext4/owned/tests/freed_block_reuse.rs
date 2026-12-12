//! A freed block stays out of allocation until its freeing commits.
//!
//! File data goes straight to its home blocks. Were a block handed out
//! before the transaction that freed it commits, a power loss would replay
//! the old mapping over the new owner's data.

use super::{
    pending_shrink::{drive_journal_progress, power_loss},
    *,
};
use crate::{FileExtentTarget, PreallocationOptions, RangeOperation, XattrNamespace, XattrSetMode};

const BLOCK: usize = 4096;
pub(super) const FILE: usize = 8 * BLOCK;
/// More than any test frees.
const LATER: usize = 64 * BLOCK;
const VALUE: [u8; 1000] = [0x11; 1000];

#[derive(Clone, Copy, Debug)]
enum Free {
    Punch,
    Truncate,
    Unlink,
}

const EVERY_FREE: [Free; 3] = [Free::Punch, Free::Truncate, Free::Unlink];

pub(super) fn new_file(mount: &mut TestMount, name: &str) -> InodeNumber {
    mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(name.as_bytes()).unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number
}

pub(super) fn commit(mount: &mut TestMount) {
    mount.filesystem.sync_filesystem(&mut mount.device).unwrap();
    mount.device.flush().unwrap();
}

/// A mount with a committed file of `0x11` bytes.
pub(super) fn committed_file() -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem();
    let old = create_file(&mut mount);
    mount.use_shared_device_cache().unwrap();
    mount.write_inode(old, 0, &alloc::vec![0x11; FILE]).unwrap();
    commit(&mut mount);
    (mount, old)
}

fn free(mount: &mut TestMount, number: InodeNumber, how: Free) {
    match how {
        Free::Punch => mount
            .operate_inode_range(number, 0, FILE as u64, RangeOperation::PunchHole)
            .unwrap(),
        Free::Truncate => mount.truncate_inode(number, 0).unwrap(),
        Free::Unlink => {
            let _ = mount
                .unlink(mount.root_inode(), FileName::new(b"input").unwrap())
                .unwrap();
            mount.reap_unlinked_inode(number).unwrap();
        }
    }
}

/// Creates a later file of `0x22` bytes over the lowest free blocks. Each
/// block is allocated alone, since a long run would pass over a short hole.
pub(super) fn write_later_file(mount: &mut TestMount, name: &str) -> InodeNumber {
    let later = new_file(mount, name);
    for offset in (0..LATER).step_by(BLOCK) {
        mount
            .write_inode(later, offset as u64, &[0x22; BLOCK])
            .unwrap();
    }
    later
}

fn bytes_of(mount: &mut TestMount, number: InodeNumber, length: usize) -> Vec<u8> {
    let mut bytes = alloc::vec![0xa5; length];
    let read = mount.read_inode(number, 0, &mut bytes).unwrap();
    bytes.truncate(read);
    bytes
}

/// Every byte range of the device that holds `number`, as block numbers.
pub(super) fn blocks_of(mount: &mut TestMount, number: InodeNumber) -> Vec<u64> {
    let map = mount
        .inode_extents(number, 0, 1 << 30, FileExtentTarget::Data, 1024)
        .unwrap();
    map.extents
        .iter()
        .flat_map(|extent| {
            let start = extent.physical_start / BLOCK as u64;
            start..start + extent.length.div_ceil(BLOCK as u64)
        })
        .collect()
}

fn shares_a_block(left: &[u64], right: &[u64]) -> bool {
    left.iter().any(|block| right.contains(block))
}

fn assert_old_bytes_survive(mount: &mut TestMount, old: InodeNumber, how: Free) {
    let mut after = power_loss(mount);
    assert!(
        bytes_of(&mut after, old, FILE) == [0x11; FILE],
        "{how:?}: the old file reads another file's data"
    );
}

#[test]
fn a_power_loss_before_the_freeing_commits_reads_the_old_bytes() {
    for how in EVERY_FREE {
        let (mut mount, old) = committed_file();
        free(&mut mount, old, how);
        write_later_file(&mut mount, "later");
        assert_old_bytes_survive(&mut mount, old, how);
    }
}

#[test]
fn a_power_loss_while_the_freeing_commits_reads_the_old_bytes() {
    for how in EVERY_FREE {
        let (mut mount, old) = committed_file();
        free(&mut mount, old, how);
        let sealed = mount.prepare_sync().unwrap();
        write_later_file(&mut mount, "later");
        assert_old_bytes_survive(&mut mount, old, how);
        let mut receipt = sealed.execute();
        mount.finish_sync(&mut receipt).unwrap();
    }
}

#[test]
fn a_committed_freeing_gives_its_blocks_back() {
    for how in EVERY_FREE {
        let (mut mount, old) = committed_file();
        let freed = blocks_of(&mut mount, old);
        free(&mut mount, old, how);
        let held = write_later_file(&mut mount, "held");
        let held = blocks_of(&mut mount, held);
        assert!(!shares_a_block(&held, &freed), "{how:?}");
        commit(&mut mount);

        let later = write_later_file(&mut mount, "later");
        let reused = blocks_of(&mut mount, later);
        assert!(shares_a_block(&reused, &freed), "{how:?}");
        // The old mapping is durably gone, so the reuse does not show in it.
        let mut after = power_loss(&mut mount);
        if !matches!(how, Free::Unlink) {
            let bytes = bytes_of(&mut after, old, FILE);
            assert!(bytes.iter().all(|byte| *byte == 0), "{how:?}");
        }
        commit(&mut mount);
        let mut after = power_loss(&mut mount);
        assert!(
            bytes_of(&mut after, later, LATER) == [0x22; LATER],
            "{how:?}"
        );
    }
}

#[test]
fn a_detached_commit_gives_its_blocks_back_when_it_publishes() {
    let (mut mount, old) = committed_file();
    let freed = blocks_of(&mut mount, old);
    free(&mut mount, old, Free::Truncate);
    let sealed = mount.prepare_sync().unwrap();
    let mut receipt = sealed.execute();
    let held = write_later_file(&mut mount, "held");
    assert!(!shares_a_block(&blocks_of(&mut mount, held), &freed));
    mount.finish_sync(&mut receipt).unwrap();
    let later = write_later_file(&mut mount, "later");
    assert!(shares_a_block(&blocks_of(&mut mount, later), &freed));
}

#[test]
fn a_freed_extent_leaf_is_not_overwritten_before_the_freeing_commits() {
    let mut mount = mounted_filesystem();
    let old = create_file(&mut mount);
    mount.use_shared_device_cache().unwrap();
    // Alternate blocks of two files, so that each block is an extent and the
    // tree outgrows the inode.
    let other = new_file(&mut mount, "other");
    for index in 0..16u64 {
        let offset = index * 2 * BLOCK as u64;
        mount.write_inode(old, offset, &[0x11; BLOCK]).unwrap();
        mount.write_inode(other, offset, &[0x33; BLOCK]).unwrap();
    }
    commit(&mut mount);
    let size = 31 * BLOCK;
    let before = bytes_of(&mut mount, old, size);

    mount.truncate_inode(old, 0).unwrap();
    write_later_file(&mut mount, "later");
    assert!(bytes_of(&mut power_loss(&mut mount), old, size) == before);
}

#[test]
fn a_freed_directory_block_is_not_overwritten_before_the_freeing_commits() {
    let mut mount = mounted_filesystem();
    mount.use_shared_device_cache().unwrap();
    let root = mount.root_inode();
    let name = FileName::new(b"directory").unwrap();
    let directory = mount
        .create_directory(
            MutationContext::new(0, 0, 0, 0),
            root,
            name,
            FilePermissions::new(0o700).unwrap(),
        )
        .unwrap()
        .number;
    commit(&mut mount);

    let _ = mount.remove_empty_directory(root, name).unwrap();
    mount.reap_unlinked_inode(directory).unwrap();
    write_later_file(&mut mount, "later");
    let mut after = power_loss(&mut mount);
    assert_eq!(
        after.lookup_child_number(root, name).unwrap(),
        Some(directory)
    );
    let absent = FileName::new(b"absent").unwrap();
    assert_eq!(after.lookup_child_number(directory, absent).unwrap(), None);
}

#[test]
fn a_freed_extended_attribute_block_is_not_overwritten_before_the_freeing_commits() {
    let mut mount = mounted_filesystem();
    let old = create_file(&mut mount);
    mount.use_shared_device_cache().unwrap();
    mount
        .set_xattr(
            old,
            XattrNamespace::User,
            b"name",
            &VALUE,
            XattrSetMode::Upsert,
        )
        .unwrap();
    commit(&mut mount);

    mount
        .remove_xattr(old, XattrNamespace::User, b"name")
        .unwrap();
    write_later_file(&mut mount, "later");
    let mut after = power_loss(&mut mount);
    assert_eq!(
        after.get_xattr(old, XattrNamespace::User, b"name").unwrap(),
        VALUE
    );
}

/// Reserves every free block.
pub(super) fn fill(mount: &mut TestMount) {
    let filler = new_file(mount, "filler");
    let mut offset = 0;
    let mut length = 8192 * BLOCK as u64;
    while length >= BLOCK as u64 {
        let options = PreallocationOptions::KEEP_SIZE;
        match mount.preallocate_inode(filler, offset, length, options) {
            Ok(()) => offset += length,
            Err(error) => {
                assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
                length /= 2;
            }
        }
    }
    commit(mount);
}

#[test]
fn an_operation_that_needs_the_freed_blocks_commits_their_freeing() {
    for how in EVERY_FREE {
        let (mut mount, old) = committed_file();
        let freed = blocks_of(&mut mount, old);
        let later = new_file(&mut mount, "later");
        fill(&mut mount);
        free(&mut mount, old, how);
        mount
            .write_inode(later, 0, &alloc::vec![0x22; FILE])
            .unwrap();
        assert!(shares_a_block(&blocks_of(&mut mount, later), &freed));
        let mut after = power_loss(&mut mount);
        if !matches!(how, Free::Unlink) {
            let bytes = bytes_of(&mut after, old, FILE);
            assert!(bytes.iter().all(|byte| *byte == 0), "{how:?}");
        }
    }
}

#[test]
fn a_background_commit_is_requested_when_only_freed_blocks_are_left() {
    let (mut mount, old) = committed_file();
    let later = new_file(&mut mount, "later");
    fill(&mut mount);
    mount.enable_background_writeback().unwrap();
    free(&mut mount, old, Free::Punch);
    let data = alloc::vec![0x22; FILE];
    let error = mount.write_inode(later, 0, &data).unwrap_err();
    assert!(error.requires_journal_progress(), "{error:?}");
    drive_journal_progress(&mut mount);
    mount.write_inode(later, 0, &data).unwrap();
    assert!(bytes_of(&mut mount, later, FILE) == data);
}

#[test]
fn a_full_filesystem_with_nothing_held_has_no_space() {
    let (mut mount, _) = committed_file();
    let later = new_file(&mut mount, "later");
    fill(&mut mount);
    let error = mount
        .write_inode(later, 0, &alloc::vec![0x22; LATER])
        .unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    assert!(mount.device.journal_abort_cause().is_none());
}

#[test]
fn a_remount_gives_every_held_block_back() {
    let (mut mount, old) = committed_file();
    let freed = blocks_of(&mut mount, old);
    free(&mut mount, old, Free::Truncate);
    let mut read_only = MountOptions::read_write();
    read_only.readonly = true;
    mount
        .remount(read_only)
        .and_then(|()| mount.remount(MountOptions::read_write()))
        .unwrap();
    let later = write_later_file(&mut mount, "later");
    assert!(shares_a_block(&blocks_of(&mut mount, later), &freed));
}

#[test]
fn an_orphan_reclaimed_at_mount_gives_its_blocks_back_once_committed() {
    let (mut mount, old) = committed_file();
    let freed = blocks_of(&mut mount, old);
    let _ = mount
        .unlink(mount.root_inode(), FileName::new(b"input").unwrap())
        .unwrap();
    commit(&mut mount);

    let mut recovered = power_loss(&mut mount);
    recovered.use_shared_device_cache().unwrap();
    commit(&mut recovered);
    let later = write_later_file(&mut recovered, "later");
    assert!(shares_a_block(&blocks_of(&mut recovered, later), &freed));
    commit(&mut recovered);
    let mut after = power_loss(&mut recovered);
    assert!(bytes_of(&mut after, later, LATER) == [0x22; LATER]);
}

#[test]
fn without_a_journal_a_freed_block_is_available_at_once() {
    let (mut mount, old) = committed_file();
    let freed = blocks_of(&mut mount, old);
    mount.device.set_journal_use(false).unwrap();
    free(&mut mount, old, Free::Truncate);
    assert_eq!(mount.device.held_freed_block_count(), 0);
    let later = write_later_file(&mut mount, "later");
    assert!(shares_a_block(&blocks_of(&mut mount, later), &freed));
}

#[test]
fn a_failed_operation_holds_only_what_its_transaction_freed() {
    let (mut mount, old) = committed_file();
    free(&mut mount, old, Free::Truncate);
    let held = mount.device.held_freed_block_count();
    let other = write_later_file(&mut mount, "other");
    let block = crate::bmalloc::AbsoluteBN::new(blocks_of(&mut mount, other)[0]);
    mount
        .filesystem
        .with_metadata_transaction(&mut mount.device, 4, |filesystem, device| {
            let nested = filesystem.with_metadata_transaction(device, 4, |filesystem, device| {
                filesystem.free_block(device, block)?;
                assert_eq!(device.held_freed_block_count(), held + 1);
                Err::<(), _>(Ext4Error::io())
            });
            assert!(nested.is_err());
            assert_eq!(device.held_freed_block_count(), held);
            filesystem.free_block(device, block)?;
            Err::<(), _>(Ext4Error::io())
        })
        .unwrap_err();
    assert_eq!(mount.device.held_freed_block_count(), held);
}
