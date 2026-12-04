//! Every operation that allocates gets the blocks a commit could free.
//!
//! Each case runs on a full filesystem. With nothing held the operation finds
//! no space. With eight blocks held it commits their freeing, or asks for
//! that, and then succeeds.

use super::{
    freed_block_reuse::{FILE, committed_file, fill, new_file},
    pending_shrink::drive_journal_progress,
    *,
};
use crate::{
    Ext4ErrorKind, PreallocationOptions, RangeOperation, RenameOptions, XattrNamespace,
    XattrSetMode, ZeroRangeOptions, bmalloc::AbsoluteBN, disknode::Ext4Inode,
    file::create::CREATE_TRANSACTION_CREDITS,
};

const BLOCK: u64 = 4096;

struct Case {
    /// Runs before the filesystem is filled.
    prepare: fn(&mut TestMount) -> InodeNumber,
    operate: fn(&mut TestMount, InodeNumber) -> Ext4Result<()>,
    /// Free blocks that nothing holds, fewer than the operation needs.
    spare: usize,
}

struct Full {
    mount: TestMount,
    old: InodeNumber,
    subject: InodeNumber,
}

impl Case {
    fn full(&self) -> Full {
        let (mut mount, old) = committed_file();
        let subject = (self.prepare)(&mut mount);
        let spare: Vec<AbsoluteBN> = (0..self.spare)
            .map(|_| mount.filesystem.alloc_block(&mut mount.device).unwrap())
            .collect();
        fill(&mut mount);
        for block in spare {
            mount
                .filesystem
                .free_block(&mut mount.device, block)
                .unwrap();
        }
        mount.sync().unwrap();
        Full {
            mount,
            old,
            subject,
        }
    }

    fn full_with_held_blocks(&self) -> Full {
        let mut full = self.full();
        full.hold();
        full
    }

    fn check(&self) {
        let mut full = self.full();
        let error = (self.operate)(&mut full.mount, full.subject).unwrap_err();
        assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);

        let mut full = self.full_with_held_blocks();
        (self.operate)(&mut full.mount, full.subject).unwrap();

        let mut full = self.full_with_held_blocks();
        let sealed = full.mount.prepare_sync().unwrap();
        let error = (self.operate)(&mut full.mount, full.subject).unwrap_err();
        assert_eq!(error.kind(), Ext4ErrorKind::Busy);
        assert!(full.mount.device.journal_abort_cause().is_none());
        let mut receipt = sealed.execute();
        full.mount.finish_sync(&mut receipt).unwrap();
        (self.operate)(&mut full.mount, full.subject).unwrap();

        let mut full = self.full();
        full.mount.enable_background_writeback().unwrap();
        full.hold();
        let error = (self.operate)(&mut full.mount, full.subject).unwrap_err();
        assert!(error.requires_journal_progress(), "{error:?}");
        drive_journal_progress(&mut full.mount);
        (self.operate)(&mut full.mount, full.subject).unwrap();
    }
}

impl Full {
    fn hold(&mut self) {
        punch(&mut self.mount, self.old, FILE as u64);
        assert_eq!(self.mount.device.held_freed_block_count(), 8);
    }
}

fn punch(mount: &mut TestMount, number: InodeNumber, length: u64) {
    mount
        .operate_inode_range(number, 0, length, RangeOperation::PunchHole)
        .unwrap();
}

fn name(bytes: &[u8]) -> FileName<'_> {
    FileName::new(bytes).unwrap()
}

fn context() -> MutationContext {
    MutationContext::new(0, 0, 0, 0)
}

fn root(mount: &mut TestMount) -> InodeNumber {
    mount.root_inode()
}

fn empty_file(mount: &mut TestMount) -> InodeNumber {
    new_file(mount, "subject")
}

fn zero_block(mount: &mut TestMount, number: InodeNumber, block: u64) -> Ext4Result<()> {
    mount.operate_inode_range(
        number,
        block * BLOCK,
        BLOCK,
        RangeOperation::Zero(ZeroRangeOptions::KEEP_SIZE),
    )
}

/// A written file of one extent.
fn written_file(mount: &mut TestMount) -> InodeNumber {
    let number = empty_file(mount);
    mount
        .write_inode(number, 0, &alloc::vec![7; 16 * BLOCK as usize])
        .unwrap();
    number
}

/// A written file of three extents.
fn split_written_file(mount: &mut TestMount) -> InodeNumber {
    let number = written_file(mount);
    zero_block(mount, number, 2).unwrap();
    number
}

/// An unwritten file of three extents.
fn split_unwritten_file(mount: &mut TestMount) -> InodeNumber {
    let number = empty_file(mount);
    mount
        .preallocate_inode(number, 0, 16 * BLOCK, PreallocationOptions::EXTEND_SIZE)
        .unwrap();
    mount
        .write_inode(number, 2 * BLOCK, &[7; BLOCK as usize])
        .unwrap();
    number
}

/// A written file of four extents, all that the inode holds.
fn file_with_a_full_root(mount: &mut TestMount) -> InodeNumber {
    let number = split_written_file(mount);
    zero_block(mount, number, 15).unwrap();
    number
}

/// A directory block holds this many names of [`long_name`].
const LONG_NAMES: u8 = 15;

/// A directory with no room for another long name.
fn full_directory(mount: &mut TestMount) -> InodeNumber {
    let number = empty_file(mount);
    let permissions = FilePermissions::new(0o700).unwrap();
    let root = mount.root_inode();
    let directory = mount
        .create_directory(context(), root, name(b"directory"), permissions)
        .unwrap()
        .number;
    for index in 1..=LONG_NAMES {
        mount
            .hard_link(number, directory, name(&long_name(index)))
            .unwrap();
    }
    assert_eq!(mount.inode(directory).unwrap().size, BLOCK);
    directory
}

fn long_name(index: u8) -> [u8; 250] {
    [b'a' + index; 250]
}

fn legacy_file(mount: &mut TestMount) -> InodeNumber {
    let number = empty_file(mount);
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| {
            inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
            inode.i_block.fill(0);
        })
        .unwrap();
    number
}

#[test]
fn a_directory() {
    MAKE_DIRECTORY.check();
}

#[test]
fn a_long_symbolic_link() {
    Case {
        prepare: root,
        operate: |mount, root| {
            mount
                .create_symlink(context(), root, name(b"symlink"), &[b'a'; 1000])
                .map(drop)
        },
        spare: 0,
    }
    .check();
}

#[test]
fn a_file_with_more_initial_data_than_its_credits() {
    Case {
        prepare: root,
        operate: |mount, _| {
            let blocks = CREATE_TRANSACTION_CREDITS + 8;
            let data = alloc::vec![7; blocks * BLOCK as usize];
            let (filesystem, device) = (&mut mount.filesystem, &mut mount.device);
            crate::mkfile(device, filesystem, "/data", Some(&data), None).map(drop)
        },
        spare: CREATE_TRANSACTION_CREDITS,
    }
    .check();
}

#[test]
fn a_hard_link_that_grows_its_directory() {
    Case {
        prepare: full_directory,
        operate: |mount, directory| {
            let root = mount.root_inode();
            let number = mount.lookup_child_number(root, name(b"subject"))?.unwrap();
            mount
                .hard_link(number, directory, name(&long_name(0)))
                .map(drop)
        },
        spare: 0,
    }
    .check();
}

#[test]
fn a_rename_that_grows_its_directory() {
    Case {
        prepare: full_directory,
        operate: |mount, directory| {
            let (root, options) = (mount.root_inode(), RenameOptions::REPLACE);
            mount
                .rename(
                    root,
                    name(b"subject"),
                    directory,
                    name(&long_name(0)),
                    options,
                )
                .map(drop)
        },
        spare: 0,
    }
    .check();
}

#[test]
fn an_extended_attribute_block() {
    Case {
        prepare: empty_file,
        operate: |mount, number| {
            let (value, mode) = ([7; 1000], XattrSetMode::Upsert);
            mount.set_xattr(number, XattrNamespace::User, b"name", &value, mode)
        },
        spare: 0,
    }
    .check();
}

#[test]
fn a_preallocation() {
    Case {
        prepare: empty_file,
        operate: |mount, number| {
            mount.preallocate_inode(number, 0, BLOCK, PreallocationOptions::KEEP_SIZE)
        },
        spare: 0,
    }
    .check();
}

/// The free blocks exceed the credits, but the data takes them all.
#[test]
fn a_preallocation_that_takes_tree_blocks_after_its_data() {
    Case {
        prepare: file_with_a_full_root,
        operate: |mount, number| {
            let options = PreallocationOptions::KEEP_SIZE;
            mount.preallocate_inode(number, 100 * BLOCK, 40 * BLOCK, options)
        },
        spare: 40,
    }
    .check();
}

#[test]
fn a_write_that_takes_tree_blocks_after_its_data() {
    Case {
        prepare: file_with_a_full_root,
        operate: |mount, number| {
            mount.write_inode(number, 100 * BLOCK, &alloc::vec![7; 40 * BLOCK as usize])
        },
        spare: 40,
    }
    .check();
}

#[test]
fn a_split_by_a_write_that_takes_two_tree_blocks() {
    Case {
        prepare: split_unwritten_file,
        operate: |mount, number| mount.write_inode(number, 6 * BLOCK, &[7; BLOCK as usize]),
        spare: 1,
    }
    .check();
}

#[test]
fn a_split_by_a_zero_range_that_takes_two_tree_blocks() {
    Case {
        prepare: split_written_file,
        operate: |mount, number| zero_block(mount, number, 6),
        spare: 1,
    }
    .check();
}

#[test]
fn an_insertion_that_takes_a_tree_block() {
    Case {
        prepare: file_with_a_full_root,
        operate: |mount, number| {
            mount.operate_inode_range(number, 6 * BLOCK, BLOCK, RangeOperation::Insert)
        },
        spare: 0,
    }
    .check();
}

#[test]
fn a_write_to_a_legacy_file() {
    Case {
        prepare: legacy_file,
        operate: |mount, number| mount.write_inode(number, 0, &[7; BLOCK as usize]),
        spare: 0,
    }
    .check();
}

#[test]
fn a_write_to_a_legacy_file_that_takes_an_indirect_block() {
    Case {
        prepare: legacy_file,
        operate: |mount, number| mount.write_inode(number, 12 * BLOCK, &[7; BLOCK as usize]),
        spare: 1,
    }
    .check();
}

#[test]
fn a_write_to_a_legacy_file_that_takes_three_levels_of_pointer_blocks() {
    Case {
        prepare: legacy_file,
        operate: |mount, number| {
            let pointers = BLOCK / 4;
            let first = 12 + pointers + pointers * pointers;
            mount.write_inode(number, first * BLOCK, &[7; BLOCK as usize])
        },
        spare: 3,
    }
    .check();
}

const MAKE_DIRECTORY: Case = Case {
    prepare: root,
    operate: |mount, root| {
        let permissions = FilePermissions::new(0o700).unwrap();
        mount
            .create_directory(context(), root, name(b"directory"), permissions)
            .map(drop)
    },
    spare: 0,
};

#[test]
fn the_blocks_that_nothing_holds_serve_while_a_commit_is_sealed() {
    let case = Case {
        spare: 1,
        ..MAKE_DIRECTORY
    };
    let mut full = case.full_with_held_blocks();
    let sealed = full.mount.prepare_sync().unwrap();
    full.mount.truncate_inode(full.old, BLOCK).unwrap();
    (case.operate)(&mut full.mount, full.subject).unwrap();
    let mut receipt = sealed.execute();
    full.mount.finish_sync(&mut receipt).unwrap();
}

#[test]
fn a_run_that_does_not_fit_leaves_single_blocks_to_try() {
    let mut full = Case {
        spare: 1,
        ..MAKE_DIRECTORY
    }
    .full_with_held_blocks();
    let _sealed = full.mount.prepare_sync().unwrap();
    let (filesystem, device) = (&mut full.mount.filesystem, &mut full.mount.device);
    let error = filesystem.alloc_blocks(device, 2).unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
    filesystem.alloc_block(device).unwrap();
    let error = filesystem.alloc_block(device).unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::Busy);
}

#[test]
fn no_commit_is_tried_inside_a_handle() {
    let mut full = MAKE_DIRECTORY.full_with_held_blocks();
    full.mount
        .filesystem
        .with_metadata_transaction(&mut full.mount.device, 1, |filesystem, device| {
            filesystem.release_freed_blocks_for(device, 1, 0)
        })
        .unwrap();
    assert_eq!(full.mount.device.held_freed_block_count(), 8);
}

/// Frees and shifts blocks but takes none.
const TAKES_NOTHING: [fn(&mut TestMount, InodeNumber) -> Ext4Result<()>; 6] = [
    |mount, number| mount.operate_inode_range(number, 0, BLOCK, RangeOperation::PunchHole),
    |mount, number| mount.operate_inode_range(number, 0, BLOCK, RangeOperation::Collapse),
    |mount, number| mount.operate_inode_range(number, 0, BLOCK, RangeOperation::Insert),
    |mount, number| zero_block(mount, number, 3),
    |mount, number| mount.truncate_inode(number, BLOCK),
    |mount, number| {
        let _ = mount.unlink(mount.root_inode(), name(b"subject"))?;
        mount.reap_unlinked_inode(number)
    },
];

#[test]
fn an_operation_that_takes_no_block_works_while_a_commit_is_sealed() {
    for (index, operate) in TAKES_NOTHING.into_iter().enumerate() {
        let case = Case {
            prepare: split_written_file,
            operate,
            spare: 0,
        };
        let mut full = case.full_with_held_blocks();
        let sealed = full.mount.prepare_sync().unwrap();
        operate(&mut full.mount, full.subject).unwrap_or_else(|error| panic!("{index}: {error:?}"));
        let mut receipt = sealed.execute();
        full.mount.finish_sync(&mut receipt).unwrap();
    }
}

#[test]
fn an_unlink_on_a_full_filesystem_commits_nothing() {
    let case = Case {
        prepare: written_file,
        operate: TAKES_NOTHING[5],
        spare: 0,
    };
    let mut full = case.full_with_held_blocks();
    (case.operate)(&mut full.mount, full.subject).unwrap();
    assert_eq!(full.mount.device.held_freed_block_count(), 8 + 16);
}

#[test]
fn an_extended_attribute_in_the_inode_commits_nothing() {
    let case = Case {
        prepare: empty_file,
        operate: |mount, number| {
            let mode = XattrSetMode::Upsert;
            mount.set_xattr(number, XattrNamespace::User, b"name", &[7; 8], mode)
        },
        spare: 0,
    };
    let mut full = case.full_with_held_blocks();
    (case.operate)(&mut full.mount, full.subject).unwrap();
    assert_eq!(full.mount.device.held_freed_block_count(), 8);
}

#[test]
fn a_commit_runs_only_when_the_blocks_do_not_suffice() {
    let case = Case {
        spare: 10,
        ..MAKE_DIRECTORY
    };
    let mut full = case.full_with_held_blocks();
    for (data_blocks, held) in [(2, 8), (3, 0)] {
        let (filesystem, device) = (&mut full.mount.filesystem, &mut full.mount.device);
        filesystem
            .release_freed_blocks_for(device, 8, data_blocks)
            .unwrap();
        assert_eq!(device.held_freed_block_count(), held);
    }
}

/// A legacy write needs at most four blocks for each block it covers, however
/// far into the file it starts.
#[test]
fn a_legacy_write_past_the_start_needs_no_more_blocks() {
    let case = Case {
        prepare: legacy_file,
        operate: |mount, number| mount.write_inode(number, 5 * BLOCK, &[7; BLOCK as usize]),
        spare: 4,
    };
    let mut full = case.full_with_held_blocks();
    (case.operate)(&mut full.mount, full.subject).unwrap();
    assert_eq!(full.mount.device.held_freed_block_count(), 8);
}

#[test]
fn a_held_run_is_clipped_to_the_range_and_one_that_only_touches_it_is_left_out() {
    let mut full = MAKE_DIRECTORY.full();
    let device = &mut full.mount.device;
    for block in [100, 101] {
        device.hold_freed_block(AbsoluteBN::new(block));
    }
    for (start, end, expected) in [
        (90, 100, &[][..]),
        (90, 101, &[(100, 101)]),
        (101, 110, &[(101, 102)]),
        (102, 110, &[]),
    ] {
        let runs: Vec<_> = device.held_freed_runs_in(start, end).collect();
        assert_eq!(runs, expected);
    }
}

#[test]
fn a_sealed_commit_that_frees_nothing_leaves_no_space() {
    let mut full = MAKE_DIRECTORY.full();
    full.mount
        .set_xattr(
            full.old,
            XattrNamespace::User,
            b"name",
            &[7; 8],
            XattrSetMode::Upsert,
        )
        .unwrap();
    let _sealed = full.mount.prepare_sync().unwrap();
    let error = (MAKE_DIRECTORY.operate)(&mut full.mount, full.subject).unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
}

/// The first data block of a filesystem with 1 KiB blocks is block 1, so a
/// block number and its bit differ in every group.
#[test]
fn a_small_block_allocation_passes_over_exactly_the_held_blocks() {
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(alloc::vec![0; 64 * 1024 * 1024])),
    };
    let options = MkfsOptions {
        block_size: 1024,
        ..MkfsOptions::default()
    };
    let device = format(device, TestClock, options).unwrap();
    let services = MountServices::new(TestClock, (), NoopObserver);
    let mut mount = Ext4::mount(device, services, MountOptions::read_write()).unwrap();
    let per_group = mount.filesystem.superblock.s_blocks_per_group;
    let (filesystem, device) = (&mut mount.filesystem, &mut mount.device);
    // Empty the first group, so that the second one holds the freed blocks.
    while filesystem.group_descs[0].free_blocks_count() > 0 {
        filesystem.alloc_block(device).unwrap();
    }
    let run = filesystem.alloc_blocks(device, 8).unwrap();
    assert!(run[0].raw() > u64::from(per_group));
    mount.sync().unwrap();
    let (filesystem, device) = (&mut mount.filesystem, &mut mount.device);
    for block in &run {
        filesystem.free_block(device, *block).unwrap();
    }
    let next = filesystem.alloc_block(device).unwrap();
    assert_eq!(next.raw(), run[7].raw() + 1);
    assert_eq!(
        filesystem.alloc_blocks(device, 2).unwrap()[0].raw(),
        next.raw() + 1
    );
    // The search of the next group leaves out the runs of this one.
    let last = u64::from(per_group) * 2;
    loop {
        let block = filesystem.alloc_block(device).unwrap().raw();
        assert!(!run.iter().any(|held| held.raw() == block));
        if block > last {
            break;
        }
    }
    // The last block of a group is held like any other.
    filesystem
        .free_block(device, AbsoluteBN::new(last))
        .unwrap();
    assert!(filesystem.alloc_block(device).unwrap().raw() > last);
    // A held run may continue in the next group; here it only does in memory.
    device.hold_freed_block(AbsoluteBN::new(last + 1));
    assert!(filesystem.alloc_block(device).unwrap().raw() > last + 1);
}
