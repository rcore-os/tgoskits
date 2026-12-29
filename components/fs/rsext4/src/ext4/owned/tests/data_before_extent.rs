//! Data of a new block reaches the disk before the commit that maps it.
//!
//! The free blocks hold bytes that belong to no file. A commit that marks an
//! extent written before its data is durable would show them after a power
//! loss.

use super::{
    power_cut::cut_at_every_write,
    split_power_loss::{
        Extent, SECOND_SPLIT, assert_allocation_agrees, block_is_used, split_once, tree,
    },
    *,
};
use crate::{PreallocationOptions, bmalloc::AbsoluteBN};

const BLOCK: usize = 4096;
const DATA: u8 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Hole,
    Preallocated,
}

#[derive(Clone, Copy, Debug)]
enum Path {
    Serialized,
    Detached,
}

#[test]
fn a_write_into_an_unwritten_extent_is_durable_before_its_commit() {
    // Part of a block, and a whole block together with part of the next: the
    // two are one run, and the whole block must not wait for the partial one.
    let ranges = [(2 * BLOCK + 100, 7), (2 * BLOCK, BLOCK + 7)];
    for target in [Target::Hole, Target::Preallocated] {
        for path in [Path::Serialized, Path::Detached] {
            for (offset, length) in ranges {
                assert_no_cut_shows_free_bytes(target, path, offset, length);
            }
        }
    }
}

#[test]
fn a_split_committed_before_its_conversion_shows_no_free_bytes() {
    let mut mount = mounted_filesystem();
    dirty_free_blocks(&mut mount);
    let (mut mount, number) = split_once(mount, Extent::Unwritten);
    mount.use_shared_device_cache().unwrap();
    let offset = SECOND_SPLIT * BLOCK as u64;
    let data = alloc::vec![DATA; BLOCK];
    let mut stages = Vec::new();
    cut_at_every_write(
        &mut mount,
        |mount| {
            let prepared = mount.prepare_inode_write(number, offset, &data);
            let prepared = prepared.unwrap().unwrap();
            mount.device.commit().unwrap();
            let mut completed = prepared.execute();
            mount.finish_inode_write(&mut completed).unwrap();
            mount.device.commit().unwrap();
            mount.device.umount_commit().unwrap();
        },
        |cut| {
            assert_allocation_agrees(cut, number);
            let mut bytes = alloc::vec![1; BLOCK];
            assert_eq!(cut.read_inode(number, offset, &mut bytes).unwrap(), BLOCK);
            assert!(bytes.iter().all(|byte| *byte == bytes[0]));
            let stage = (tree(cut, number).blocks.len(), bytes[0]);
            if stages.last() != Some(&stage) {
                stages.push(stage);
            }
        },
    );
    // No split, the split with its extent still unwritten, the written extent.
    stages.sort_unstable();
    stages.dedup();
    assert_eq!(stages, [(0, 0), (2, 0), (2, DATA)]);
}

fn assert_no_cut_shows_free_bytes(target: Target, path: Path, offset: usize, length: usize) {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    mount.sync().unwrap();
    dirty_free_blocks(&mut mount);
    if target == Target::Preallocated {
        mount
            .preallocate_inode(
                number,
                0,
                16 * BLOCK as u64,
                PreallocationOptions::EXTEND_SIZE,
            )
            .unwrap();
        mount.sync().unwrap();
    }
    let data = alloc::vec![DATA; length];
    let mut last = Vec::new();
    cut_at_every_write(
        &mut mount,
        |mount| {
            write(mount, path, number, offset as u64, &data);
            mount.device.commit().unwrap();
        },
        |cut| {
            let mut bytes = alloc::vec![0; 16 * BLOCK];
            let read = cut.read_inode(number, 0, &mut bytes).unwrap();
            let shown = bytes[..read].iter().position(|b| ![0, DATA].contains(b));
            assert_eq!(
                shown, None,
                "{target:?} {path:?} write of {length} at {offset}"
            );
            last = bytes;
        },
    );
    assert_eq!(last[offset..offset + length], data);
}

/// Fills the free blocks with bytes that no file may show.
fn dirty_free_blocks(mount: &mut TestMount) {
    for block in (0..mount.device.total_blocks()).map(AbsoluteBN::new) {
        if !block_is_used(mount, block) {
            mount
                .device
                .write_blocks(&[0xee; BLOCK], block, 1, false)
                .unwrap();
        }
    }
}

fn write(mount: &mut TestMount, path: Path, number: InodeNumber, offset: u64, data: &[u8]) {
    match path {
        Path::Serialized => mount.write_inode(number, offset, data).unwrap(),
        Path::Detached => {
            mount.use_shared_device_cache().unwrap();
            let mut completed = mount
                .prepare_inode_write(number, offset, data)
                .unwrap()
                .unwrap()
                .execute();
            mount.finish_inode_write(&mut completed).unwrap();
        }
    }
}
