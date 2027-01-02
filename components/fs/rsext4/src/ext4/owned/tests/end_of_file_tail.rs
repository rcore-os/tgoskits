//! Bytes past the end of a file in its last block, which every growth past
//! them has to turn into zeros.
//!
//! A write that overwrites mapped blocks in place puts its bytes on the device
//! before the commit that holds its larger size, so a power loss between the
//! two leaves them past the old size.

use super::{pending_shrink::power_loss, *};
use crate::{
    PreallocationOptions, RangeOperation, ZeroRangeOptions, bmalloc::AbsoluteBN,
    disknode::Ext4Inode, loopfile::resolve_inode_block,
};

const BLOCK: usize = 4096;
const SIZE: usize = BLOCK + 904;
/// In the block that holds the end of the file.
const IN_TAIL_BLOCK: usize = SIZE + 1000;
/// Past that block, with a hole between the two.
const PAST_TAIL_BLOCK: usize = 4 * BLOCK + 100;
const STALE: u8 = 0x5a;
const KEPT: u8 = 0x33;
const LATER: &[u8] = b"later";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cache {
    Private,
    Shared,
}

#[derive(Clone, Copy, Debug)]
enum Mapping {
    Extents,
    Legacy,
}

#[test]
fn a_write_past_the_end_leaves_zeros_before_it() {
    for cache in [Cache::Private, Cache::Shared] {
        for mapping in [Mapping::Extents, Mapping::Legacy] {
            for offset in [IN_TAIL_BLOCK, 2 * BLOCK, PAST_TAIL_BLOCK] {
                let (mut mount, number) = file_with_stale_tail(cache, mapping);
                mount.write_inode(number, offset as u64, LATER).unwrap();
                let case = alloc::format!("{cache:?} {mapping:?} {offset}");
                assert_written(&mut mount, number, offset, &case);
                let mut mount = remounted(mount);
                assert_written(&mut mount, number, offset, &case);
            }
        }
    }
}

#[test]
fn a_detached_write_past_the_end_leaves_zeros_before_it() {
    for offset in [IN_TAIL_BLOCK, 2 * BLOCK, PAST_TAIL_BLOCK] {
        let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
        let mut completed = mount
            .prepare_inode_write(number, offset as u64, LATER)
            .unwrap()
            .unwrap()
            .execute();
        mount.finish_inode_write(&mut completed).unwrap();
        let case = alloc::format!("detached {offset}");
        assert_written(&mut mount, number, offset, &case);
        let mut mount = remounted(mount);
        assert_written(&mut mount, number, offset, &case);
    }
}

#[test]
fn a_write_into_blocks_preallocated_past_the_end_leaves_zeros_before_it() {
    let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
    mount
        .preallocate_inode(
            number,
            2 * BLOCK as u64,
            4 * BLOCK as u64,
            PreallocationOptions::KEEP_SIZE,
        )
        .unwrap();
    mount
        .write_inode(number, PAST_TAIL_BLOCK as u64, LATER)
        .unwrap();
    assert_written(&mut mount, number, PAST_TAIL_BLOCK, "preallocated");
}

#[test]
fn a_preallocation_that_extends_the_file_leaves_zeros_past_the_old_end() {
    for (offset, length) in [
        (0, IN_TAIL_BLOCK),
        (BLOCK, BLOCK),
        (2 * BLOCK, BLOCK),
        (SIZE - 10, BLOCK),
        (3 * BLOCK, BLOCK),
    ] {
        let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
        mount
            .preallocate_inode(
                number,
                offset as u64,
                length as u64,
                PreallocationOptions::EXTEND_SIZE,
            )
            .unwrap();
        let mut expected = alloc::vec![KEPT; SIZE];
        expected.resize(offset + length, 0);
        assert_contents(&mut mount, number, &expected, "preallocation");
    }
}

#[test]
fn a_preallocation_that_keeps_the_size_leaves_the_bytes_past_the_end() {
    let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
    mount
        .preallocate_inode(
            number,
            BLOCK as u64,
            2 * BLOCK as u64,
            PreallocationOptions::KEEP_SIZE,
        )
        .unwrap();
    assert_contents(&mut mount, number, &[KEPT; SIZE], "kept size");
    assert_eq!(tail(&mut mount, number), [STALE; 2 * BLOCK - SIZE]);
}

#[test]
fn a_zeroed_range_that_extends_the_file_leaves_zeros_past_the_old_end() {
    for offset in [IN_TAIL_BLOCK, 2 * BLOCK, PAST_TAIL_BLOCK] {
        let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
        mount
            .operate_inode_range(
                number,
                offset as u64,
                BLOCK as u64,
                RangeOperation::Zero(ZeroRangeOptions::EXTEND_SIZE),
            )
            .unwrap();
        let mut expected = alloc::vec![KEPT; SIZE];
        expected.resize(offset + BLOCK, 0);
        assert_contents(&mut mount, number, &expected, "zeroed range");
    }
}

/// An append overwrites from the old end, so it exposes no byte that it does
/// not write, and it spends no device write on the rest of the block.
#[test]
fn an_append_leaves_the_bytes_past_its_own_end() {
    for detached in [false, true] {
        let (mut mount, number) = file_with_stale_tail(Cache::Shared, Mapping::Extents);
        if detached {
            let mut completed = mount
                .prepare_inode_write(number, SIZE as u64, LATER)
                .unwrap()
                .unwrap()
                .execute();
            mount.finish_inode_write(&mut completed).unwrap();
        } else {
            mount.write_inode(number, SIZE as u64, LATER).unwrap();
        }
        assert_written(&mut mount, number, SIZE, "append");
        let tail = tail(&mut mount, number);
        assert_eq!(tail, [STALE; 2 * BLOCK - SIZE - LATER.len()]);
    }
}

#[test]
fn a_write_whose_size_a_power_loss_drops_shows_no_byte_to_a_later_growth() {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    mount.use_shared_device_cache().unwrap();
    mount.write_inode(number, 0, &[KEPT; SIZE]).unwrap();
    mount.sync().unwrap();
    // A whole-block overwrite of the mapped last block, in place. It grows the
    // file, and nothing commits that size.
    mount
        .write_inode(number, BLOCK as u64, &[STALE; BLOCK])
        .unwrap();

    let mut mount = power_loss(&mut mount);
    let size = mount.inode(number).unwrap().size;
    assert_eq!(size, SIZE as u64);
    assert_eq!(tail(&mut mount, number), [STALE; 2 * BLOCK - SIZE]);
    mount
        .write_inode(number, PAST_TAIL_BLOCK as u64, LATER)
        .unwrap();
    let mut expected = alloc::vec![KEPT; BLOCK];
    expected.resize(SIZE, STALE);
    expected.resize(PAST_TAIL_BLOCK, 0);
    expected.extend_from_slice(LATER);
    assert_contents(&mut mount, number, &expected, "after the power loss");
    let mut mount = remounted(mount);
    assert_contents(&mut mount, number, &expected, "after a remount");
}

/// A file of `SIZE` bytes of `KEPT` whose last block holds `STALE` past them.
fn file_with_stale_tail(cache: Cache, mapping: Mapping) -> (TestMount, InodeNumber) {
    let mut mount = mounted_filesystem();
    let number = create_file(&mut mount);
    if matches!(mapping, Mapping::Legacy) {
        mount
            .filesystem
            .modify_inode(&mut mount.device, number, |inode| {
                inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
                inode.i_block.fill(0);
            })
            .unwrap();
    }
    let mut bytes = alloc::vec![KEPT; SIZE];
    bytes.resize(2 * BLOCK, STALE);
    mount.write_inode(number, 0, &bytes).unwrap();
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_size_lo = SIZE as u32;
        })
        .unwrap();
    let mut mount = remounted(mount);
    if cache == Cache::Shared {
        mount.use_shared_device_cache().unwrap();
    }
    assert_contents(&mut mount, number, &[KEPT; SIZE], "fixture");
    assert_eq!(tail(&mut mount, number), [STALE; 2 * BLOCK - SIZE]);
    (mount, number)
}

fn remounted(mut mount: TestMount) -> TestMount {
    mount.sync().unwrap();
    power_loss(&mut mount)
}

/// The bytes between the end of the file and the end of its last block.
fn tail(mount: &mut TestMount, number: InodeNumber) -> Vec<u8> {
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    let size = inode.size() as usize;
    let logical = (size / BLOCK) as u32;
    let physical: AbsoluteBN = resolve_inode_block(
        &mount.filesystem,
        &mut mount.device,
        number,
        &mut inode,
        logical,
    )
    .unwrap()
    .unwrap();
    let mut block = alloc::vec![0; BLOCK];
    mount
        .device
        .read_blocks_uncached(&mut block, physical, 1)
        .unwrap();
    block.split_off(size % BLOCK)
}

fn assert_written(mount: &mut TestMount, number: InodeNumber, offset: usize, case: &str) {
    let mut expected = alloc::vec![KEPT; SIZE];
    expected.resize(offset, 0);
    expected.extend_from_slice(LATER);
    assert_contents(mount, number, &expected, case);
}

fn assert_contents(mount: &mut TestMount, number: InodeNumber, expected: &[u8], case: &str) {
    assert_eq!(
        mount.inode(number).unwrap().size,
        expected.len() as u64,
        "{case}"
    );
    let mut output = alloc::vec![0xa5; expected.len()];
    assert_eq!(
        mount.read_inode(number, 0, &mut output).unwrap(),
        expected.len(),
        "{case}"
    );
    let wrong = output
        .iter()
        .zip(expected)
        .position(|(now, want)| now != want);
    assert_eq!(wrong, None, "{case}: the first wrong byte");
}
