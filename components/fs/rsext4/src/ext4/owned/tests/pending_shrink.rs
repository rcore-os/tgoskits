//! A shrink that published its size but failed to zero its EOF tail.
//!
//! The mount uses the shared-device cache, as an embedding kernel does, so a
//! failed write-through leaves the old bytes on the device and nothing dirty
//! in a private cache. Every way of growing the file again must still read
//! zero past the published size.

use core::cell::Cell;

use super::*;
use crate::{
    PreallocationOptions, RangeOperation, RenameOptions, ZeroRangeOptions,
    bmalloc::AbsoluteBN,
    jbd2::jbdstruct::{JBD2_BLOCKTYPE_SUPERBLOCK_V1, JournalSuperBlock},
};

std::thread_local! {
    static FAILED_SECTOR: Cell<Option<u64>> = const { Cell::new(None) };
    static INVALID_CLOCK: Cell<bool> = const { Cell::new(false) };
}

const BLOCK: u64 = 4096;
/// Enough single-block extents for several external leaves under the inode
/// root, so that the shrink cannot fit one transaction of the small journal.
const FILE_BLOCKS: u64 = 650;
const KEPT: usize = 100;
const LATER_OFFSET: u64 = BLOCK + 500;
const LATER: &[u8] = b"later";
/// Where a hole punch or a zeroed range starts that ends at the published
/// size.
const RANGE_OFFSET: u64 = 50;
/// Forces the shrink to restart.
const SMALL_JOURNAL_BLOCKS: u32 = 30;
/// Holds the worst-case reservations of a rename over the file and of an
/// extent write that allocates.
const LATER_JOURNAL_BLOCKS: u32 = 256;

/// Makes the next device write that covers `sector` fail.
pub(super) fn fail_sector(sector: u64) {
    FAILED_SECTOR.with(|failed| failed.set(Some(sector)));
}

/// Fails the next device write that covers `sector`, once.
pub(super) fn observe_write(sector: SectorId, count: u32) -> Ext4Result<()> {
    FAILED_SECTOR.with(|failed| {
        let Some(target) = failed.get() else {
            return Ok(());
        };
        let start = sector.raw();
        if (start..start + u64::from(count)).contains(&target) {
            failed.set(None);
            return Err(Ext4Error::io());
        }
        Ok(())
    })
}

/// The fixture clock's time: a time no journal commit record can hold
/// while a test asks for one, so a commit fails before it writes anything
/// and leaves the journal running.
pub(super) fn clock_time() -> Ext4Timestamp {
    if INVALID_CLOCK.with(Cell::get) {
        Ext4Timestamp { sec: -1, nsec: 0 }
    } else {
        Ext4Timestamp::new(1_700_000_000, 0)
    }
}

#[derive(Clone, Copy, Debug)]
enum Growth {
    DetachedWrite,
    ExtendingPreallocation,
}

#[derive(Clone, Copy, Debug)]
enum Name {
    Kept,
    Unlinked,
    RenamedOver,
}

#[test]
fn detached_write_after_failed_tail_zeroing_reads_zero_past_the_size() {
    assert_growth_reads_zero_past_the_size(Growth::DetachedWrite, Name::Kept);
}

#[test]
fn extending_preallocation_after_failed_tail_zeroing_reads_zero_past_the_size() {
    assert_growth_reads_zero_past_the_size(Growth::ExtendingPreallocation, Name::Kept);
}

#[test]
fn write_to_an_open_unlinked_file_after_failed_tail_zeroing_reads_zero_past_the_size() {
    assert_growth_reads_zero_past_the_size(Growth::DetachedWrite, Name::Unlinked);
}

#[test]
fn write_to_an_open_file_renamed_over_after_failed_tail_zeroing_reads_zero_past_the_size() {
    assert_growth_reads_zero_past_the_size(Growth::DetachedWrite, Name::RenamedOver);
}

fn assert_growth_reads_zero_past_the_size(growth: Growth, name: Name) {
    let (mut mount, number, _, first) = failed_tail_zeroing();
    let input = FileName::new(b"input").unwrap();
    match name {
        Name::Kept => {}
        Name::Unlinked => {
            let outcome = mount.unlink(mount.root_inode(), input).unwrap();
            assert_eq!(outcome.inode, number);
            assert!(outcome.requires_reap());
        }
        Name::RenamedOver => {
            let other = FileName::new(b"other").unwrap();
            mount
                .create_regular_file(
                    MutationContext::new(0, 0, 0, 0),
                    mount.root_inode(),
                    other,
                    FilePermissions::new(0o600).unwrap(),
                )
                .unwrap();
            let outcome = mount
                .rename(
                    mount.root_inode(),
                    other,
                    mount.root_inode(),
                    input,
                    RenameOptions::REPLACE,
                )
                .unwrap();
            let replaced = outcome.replaced.unwrap();
            assert_eq!(replaced.inode, number);
            assert!(replaced.requires_reap());
        }
    }

    let mut expected = first[..KEPT].to_vec();
    match growth {
        Growth::DetachedWrite => {
            let mut completed = mount
                .prepare_inode_write(number, LATER_OFFSET, LATER)
                .unwrap()
                .unwrap()
                .execute();
            mount.finish_inode_write(&mut completed).unwrap();
            expected.resize(LATER_OFFSET as usize, 0);
            expected.extend_from_slice(LATER);
        }
        Growth::ExtendingPreallocation => {
            mount
                .preallocate_inode(number, BLOCK, BLOCK, PreallocationOptions::EXTEND_SIZE)
                .unwrap();
            expected.resize(2 * BLOCK as usize, 0);
        }
    }
    assert_eq!(mount.inode(number).unwrap().size, expected.len() as u64);
    let mut output = alloc::vec![0xa5; expected.len()];
    assert_eq!(
        mount.read_inode(number, 0, &mut output).unwrap(),
        expected.len()
    );
    assert_eq!(&output[..KEPT], &expected[..KEPT]);
    assert_eq!(
        output
            .iter()
            .zip(&expected)
            .position(|(now, want)| now != want),
        None,
        "after {growth:?} with the name {name:?}, the bytes past the published size must be zero"
    );
    assert!(!mount.filesystem.pending_shrinks.contains(&number));
    if matches!(name, Name::Kept) {
        assert_eq!(mount.filesystem.superblock.s_last_orphan, 0);
    } else {
        mount.reap_unlinked_inode(number).unwrap();
        assert_eq!(mount.filesystem.superblock.s_last_orphan, 0);
    }
}

/// Shrinks the fragmented shared-device file to `KEPT` bytes on the restart
/// path and fails the write that zeroes its EOF tail after the first commit,
/// then installs a journal large enough for what follows. Returns the mount,
/// the inode, its retained EOF block and the original first block.
fn failed_tail_zeroing() -> (TestMount, InodeNumber, AbsoluteBN, Vec<u8>) {
    let (mut mount, number, first) = fragmented_shared_file();
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    let mut inode = mount
        .filesystem
        .get_inode_by_num(&mut mount.device, number)
        .unwrap();
    let retained = crate::loopfile::resolve_inode_block(
        &mount.filesystem,
        &mut mount.device,
        number,
        &mut inode,
        0,
    )
    .unwrap()
    .unwrap();
    fail_sector(retained.raw() * (BLOCK / 512));
    assert_eq!(
        mount
            .truncate_inode(number, KEPT as u64)
            .unwrap_err()
            .kind(),
        Ext4ErrorKind::Io
    );
    assert!(
        FAILED_SECTOR.with(Cell::get).is_none(),
        "the tail zeroing must have failed"
    );
    // The shrink published its size before zeroing the tail.
    assert_eq!(mount.inode(number).unwrap().size, KEPT as u64);
    assert!(mount.filesystem.pending_shrinks.contains(&number));
    install_journal(&mut mount, LATER_JOURNAL_BLOCKS);
    (mount, number, retained, first)
}

#[test]
fn failed_finish_of_a_published_shrink_keeps_the_tail_zero_on_the_device() {
    let (mut mount, number, retained, _) = failed_tail_zeroing();
    // Under-account the inode's blocks, so that finishing the shrink zeroes
    // the tail again and then fails inside its removal transaction.
    mount
        .filesystem
        .modify_inode(&mut mount.device, number, |inode| inode.i_blocks_lo = 8)
        .unwrap();
    let error = mount.truncate_inode(number, KEPT as u64).unwrap_err();
    assert_eq!(
        error.context(),
        Some(crate::error::ErrorContext::Operation {
            op: "extent:sub_inode_blocks"
        })
    );
    // The bytes past the published size are no longer part of the file, so
    // no read through the filesystem can show them. Only the device holds
    // the evidence: a failed finish must not write the old tail back.
    let mut block = alloc::vec![0xa5; BLOCK as usize];
    mount
        .device
        .read_blocks_uncached(&mut block, retained, 1)
        .unwrap();
    assert_eq!(
        block[KEPT..].iter().position(|byte| *byte != 0),
        None,
        "the retained block must stay zero past the published size"
    );
}

/// A shared-device file whose first block holds a pattern and whose later
/// blocks hold 0x5a, in single-block extents: each of its blocks is allocated
/// between two blocks of a spacer file.
fn fragmented_shared_file() -> (TestMount, InodeNumber, Vec<u8>) {
    // Build the 650-extent layout once. Every fault scenario gets a private
    // copy of the clean device and an independent journal and cache owner.
    static FIXTURE: std::sync::OnceLock<(Vec<u8>, InodeNumber, Vec<u8>)> =
        std::sync::OnceLock::new();
    let (bytes, number, first) = FIXTURE.get_or_init(fragmented_device);
    let mut mount = Ext4::mount(
        MemoryDevice {
            bytes: Arc::new(Mutex::new(bytes.clone())),
        },
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    mount.use_shared_device_cache().unwrap();
    (mount, *number, first.clone())
}

fn fragmented_device() -> (Vec<u8>, InodeNumber, Vec<u8>) {
    let device = formatted_device();
    let bytes = device.bytes.clone();
    let mut mount = Ext4::mount(
        device,
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    let number = create_file(&mut mount);
    let spacer = mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(b"spacer").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number;
    mount.use_shared_device_cache().unwrap();
    let first: Vec<u8> = (0..BLOCK as usize)
        .map(|index| (index % 251) as u8 + 1)
        .collect();
    let filler = alloc::vec![0x5a; BLOCK as usize];
    for block in 0..FILE_BLOCKS {
        let contents = if block == 0 { &first } else { &filler };
        mount.write_inode(number, block * BLOCK, contents).unwrap();
        mount.write_inode(spacer, block * BLOCK, &filler).unwrap();
    }
    mount.unmount().unwrap();
    drop(mount);
    (
        Arc::try_unwrap(bytes).unwrap().into_inner().unwrap(),
        number,
        first,
    )
}

/// Checkpoints the journal and installs a smaller one in its place.
fn install_journal(mount: &mut TestMount, maxlen: u32) {
    mount.filesystem.sync_filesystem(&mut mount.device).unwrap();
    mount.device.flush().unwrap();
    let start = mount.filesystem.journal_sb_block_start.unwrap();
    let mut journal = JournalSuperBlock::default();
    journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
    journal.s_blocksize = BLOCK as u32;
    journal.s_maxlen = maxlen;
    journal.s_first = 1;
    journal.s_sequence = 1;
    mount.device.set_journal_superblock(journal, start).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Retry {
    GrowingWrite,
    ResumedResize,
    /// A range operation from `RANGE_OFFSET` to the published size.
    Range(RangeOperation),
}

#[test]
fn growing_write_after_a_failed_shrink_commit_waits_for_the_commit() {
    assert_retry_waits_for_the_commit(Retry::GrowingWrite);
}

#[test]
fn resumed_resize_after_a_failed_shrink_commit_waits_for_the_commit() {
    assert_retry_waits_for_the_commit(Retry::ResumedResize);
}

#[test]
fn hole_punch_after_a_failed_shrink_commit_waits_for_the_commit() {
    assert_retry_waits_for_the_commit(Retry::Range(RangeOperation::PunchHole));
}

#[test]
fn zeroed_range_after_a_failed_shrink_commit_waits_for_the_commit() {
    assert_retry_waits_for_the_commit(Retry::Range(RangeOperation::Zero(
        ZeroRangeOptions::KEEP_SIZE,
    )));
}

/// Applies `operation` from `RANGE_OFFSET` to the published size. A hole
/// punch that reaches the size zeroes its EOF block up to the block's end,
/// past the published size.
fn to_the_size(
    mount: &mut TestMount,
    number: InodeNumber,
    operation: RangeOperation,
) -> Ext4Result<()> {
    mount.operate_inode_range(number, RANGE_OFFSET, KEPT as u64 - RANGE_OFFSET, operation)
}

/// The error of a commit whose time no commit record can hold.
fn assert_commit_time_rejected(error: Ext4Error) {
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
    assert_eq!(
        error.context(),
        Some(crate::error::ErrorContext::Operation {
            op: "jbd2:commit_time_seconds"
        })
    );
}

/// Fails the commit of a restarted shrink's new size before it writes a
/// commit record, so the journal keeps running with the new size and the
/// orphan record in its running transaction, and retries while the clock is
/// still invalid. Nothing may zero the old tail before that commit: a power
/// loss must find the old size over the old bytes, including those a hole
/// punch that reaches the size would zero past it. Once the clock is valid,
/// a resumed resize commits the new size itself and finishes the shrink. A
/// growing write and a range operation first need a larger journal, and
/// installing it commits the new size.
fn assert_retry_waits_for_the_commit(retry: Retry) {
    let (mut mount, number, first) = fragmented_shared_file();
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    let mut original = first.clone();
    original.resize((FILE_BLOCKS * BLOCK) as usize, 0x5a);
    let mut resize = crate::InodeResize::new(number, KEPT as u64);
    INVALID_CLOCK.with(|invalid| invalid.set(true));
    assert_commit_time_rejected(mount.resize_inode(&mut resize).unwrap_err());
    assert!(mount.device.journal_abort_cause().is_none());
    assert_eq!(mount.inode(number).unwrap().size, KEPT as u64);
    assert!(mount.filesystem.pending_shrinks.contains(&number));

    let retried = match retry {
        Retry::GrowingWrite => mount
            .prepare_inode_write(number, LATER_OFFSET, LATER)
            .map(drop),
        Retry::ResumedResize => mount.resize_inode(&mut resize),
        Retry::Range(operation) => to_the_size(&mut mount, number, operation),
    };
    INVALID_CLOCK.with(|invalid| invalid.set(false));
    assert_power_loss_keeps(&mut mount, number, &original);
    assert_commit_time_rejected(retried.unwrap_err());

    let mut expected = first[..KEPT].to_vec();
    match retry {
        Retry::GrowingWrite => {
            install_journal(&mut mount, LATER_JOURNAL_BLOCKS);
            let mut completed = mount
                .prepare_inode_write(number, LATER_OFFSET, LATER)
                .unwrap()
                .unwrap()
                .execute();
            mount.finish_inode_write(&mut completed).unwrap();
            expected.resize(LATER_OFFSET as usize, 0);
            expected.extend_from_slice(LATER);
        }
        Retry::Range(operation) => {
            install_journal(&mut mount, LATER_JOURNAL_BLOCKS);
            to_the_size(&mut mount, number, operation).unwrap();
            expected[RANGE_OFFSET as usize..].fill(0);
        }
        Retry::ResumedResize => {
            assert!(mount.device.has_running_updates());
            if let Err(error) = mount.resize_inode(&mut resize) {
                // Where a restarted removal does not yet reserve a revoke for folding
                // the extent root into the inode, the step that folds it is refused
                // once for revoke credits, and calling again finishes the shrink.
                // With that reservation the first call succeeds.
                assert_eq!(
                    error.context(),
                    Some(crate::error::ErrorContext::Operation {
                        op: "jbd2:revoke_credits"
                    })
                );
                mount.resize_inode(&mut resize).unwrap();
            }
        }
    }
    assert!(!mount.filesystem.pending_shrinks.contains(&number));
    let mut output = alloc::vec![0xa5; expected.len()];
    assert_eq!(
        mount.read_inode(number, 0, &mut output).unwrap(),
        expected.len()
    );
    assert_eq!(output, expected);
}

/// With background commits, the commit of a restarted shrink's new size asks
/// for journal progress instead of committing, and the caller retries once it
/// has driven that progress. A retry before then must not zero the old tail
/// either.
#[test]
fn resumed_resize_with_background_commits_waits_for_the_commit() {
    let (mut mount, number, first) = fragmented_shared_file();
    install_journal(&mut mount, SMALL_JOURNAL_BLOCKS);
    mount.enable_background_writeback().unwrap();
    let mut original = first.clone();
    original.resize((FILE_BLOCKS * BLOCK) as usize, 0x5a);
    let mut resize = crate::InodeResize::new(number, KEPT as u64);
    assert!(
        mount
            .resize_inode(&mut resize)
            .unwrap_err()
            .requires_journal_progress()
    );
    assert!(mount.device.journal_abort_cause().is_none());
    assert_eq!(mount.inode(number).unwrap().size, KEPT as u64);
    assert!(mount.filesystem.pending_shrinks.contains(&number));
    assert!(mount.device.has_running_updates());

    assert!(
        mount
            .resize_inode(&mut resize)
            .unwrap_err()
            .requires_journal_progress()
    );
    assert_power_loss_keeps(&mut mount, number, &original);

    // Each removal step that fills the small journal yields again.
    let mut yields = 0;
    loop {
        drive_journal_progress(&mut mount);
        match mount.resize_inode(&mut resize) {
            Ok(()) => break,
            Err(error) => assert!(error.requires_journal_progress(), "{error:?}"),
        }
        yields += 1;
        assert!(yields < 1000, "the shrink never finished");
    }
    assert!(!mount.filesystem.pending_shrinks.contains(&number));
    let mut output = alloc::vec![0xa5; KEPT];
    assert_eq!(mount.read_inode(number, 0, &mut output).unwrap(), KEPT);
    assert_eq!(output, first[..KEPT]);
}

/// Seals and commits the running transaction, and checkpoints the journal
/// when it asks for that, as a background worker does.
fn drive_journal_progress(mount: &mut TestMount) {
    let mut receipt = mount
        .prepare_writeback_progress_for_checkpoint()
        .unwrap()
        .execute();
    mount.finish_sync(&mut receipt).unwrap();
    let mut receipt = mount.prepare_writeback_checkpoint().unwrap().execute();
    mount.finish_sync(&mut receipt).unwrap();
}

/// A power loss now must remount the old size over all of the old bytes.
fn assert_power_loss_keeps(mount: &mut TestMount, number: InodeNumber, original: &[u8]) {
    let mut remounted = power_loss(mount);
    assert_eq!(remounted.inode(number).unwrap().size, original.len() as u64);
    let mut output = alloc::vec![0xa5; original.len()];
    assert_eq!(
        remounted.read_inode(number, 0, &mut output).unwrap(),
        original.len()
    );
    assert_eq!(
        output
            .iter()
            .zip(original)
            .position(|(now, want)| now != want),
        None,
        "the old size must keep its old bytes"
    );
}

/// Mounts a copy of what has reached the device, as after a power loss: the
/// journal replays what was committed, and nothing else survives.
pub(super) fn power_loss(mount: &mut TestMount) -> TestMount {
    let blocks = DEVICE_BYTES as u64 / BLOCK;
    let mut bytes = alloc::vec![0; (blocks * BLOCK) as usize];
    mount
        .device
        .read_blocks_uncached(&mut bytes, AbsoluteBN::new(0), blocks as u32)
        .unwrap();
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(bytes)),
    };
    Ext4::mount(
        device,
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}
