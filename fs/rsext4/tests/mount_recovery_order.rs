//! A writable mount must publish the needs-recovery flag before the journal
//! holds anything to replay, and must not write to the journal again once it
//! may have cleared that flag on the medium.
//!
//! Linux wipes the journal of a volume whose superblock lacks `RECOVER`, and
//! e2fsck reports such a journal as a problem. So the superblock with
//! `RECOVER` set must reach its home location, and be durable there (by a
//! Force Unit Access write, or by a flush after it), before the journal
//! superblock records a nonzero start and before any descriptor or commit
//! block is written. These tests record every write and flush of a mount and
//! a remount, and check that order; others fail single device operations of a
//! remount and check that the medium never ends with a non-empty journal
//! under a superblock without `RECOVER`.

use std::{cell::RefCell, rc::Rc};

use rsext4::{endian::DiskFormat, superblock::Ext4Superblock, *};

const DEVICE_BYTES: usize = 64 * 1024 * 1024;
/// The magic number that opens every journal superblock, descriptor, commit
/// and revoke block (big-endian).
const JOURNAL_MAGIC: u32 = 0xC03B_3998;
/// Journal block types 3 and 4 are the version 1 and version 2 superblocks.
const JOURNAL_SUPERBLOCK_TYPES: [u32; 2] = [3, 4];
/// Byte offset of `s_maxlen`, the journal's length in blocks (big-endian).
const JOURNAL_LENGTH_OFFSET: usize = 16;
/// Byte offset of `s_start` in the journal superblock (big-endian).
const JOURNAL_START_OFFSET: usize = 28;
const SUPERBLOCK_RANGE: std::ops::Range<usize> =
    SUPERBLOCK_OFFSET as usize..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE;

#[derive(Default)]
struct Order {
    /// A superblock write carrying `RECOVER` that is not yet durable.
    recovery_written: bool,
    /// `RECOVER` is on the medium and durable there.
    recovery_durable: bool,
    /// Superblock writes carrying `RECOVER` that were sent with FUA.
    recovery_fua_writes: usize,
    /// Superblock writes without `RECOVER`.
    clean_writes: usize,
    /// Writes into the journal that came before `recovery_durable`.
    early_journal_writes: Vec<String>,
    /// Journal writes seen while recording, so a test cannot pass vacuously.
    journal_writes: usize,
}

/// How an injected failure treats the operation it fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    /// The operation does not reach the medium.
    Lost,
    /// The operation reaches the medium, but the device reports an error.
    Uncertain,
}

/// What an armed fault hit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Flush,
    Write,
    /// A superblock write, and whether it carried `RECOVER`.
    Superblock {
        recover: bool,
    },
}

struct Storage {
    bytes: Vec<u8>,
    sector_size: usize,
    fua: bool,
    order: Option<Order>,
    /// The write or flush to fail, counted from when the fault was armed, and
    /// how to fail it.
    fault: Option<(usize, Failure)>,
    /// Operations seen since the fault was armed.
    operations: usize,
    hit: Option<Hit>,
    /// Whether a superblock write without `RECOVER` was attempted while the
    /// fault was armed, up to and including the failed operation.
    clean_attempted: bool,
}

impl Storage {
    /// Counts one device operation and returns the failure to inject, if any.
    fn inject(&mut self, operation: Hit) -> Option<Failure> {
        let (wanted, failure) = self.fault?;
        let index = self.operations;
        self.operations += 1;
        (self.hit.is_none() && index == wanted).then(|| {
            self.hit = Some(operation);
            failure
        })
    }
}

#[derive(Clone)]
struct TraceDevice(Rc<RefCell<Storage>>);

impl TraceDevice {
    fn new(bytes: Vec<u8>, sector_size: usize, fua: bool) -> Self {
        Self(Rc::new(RefCell::new(Storage {
            bytes,
            sector_size,
            fua,
            order: None,
            fault: None,
            operations: 0,
            hit: None,
            clean_attempted: false,
        })))
    }

    /// A separate device holding a copy of this one's medium.
    fn copy(&self) -> Self {
        let storage = self.0.borrow();
        Self::new(storage.bytes.clone(), storage.sector_size, storage.fua)
    }

    fn record(&self) {
        self.0.borrow_mut().order = Some(Order::default());
    }

    fn finish(&self) -> Order {
        self.0.borrow_mut().order.take().expect("recording armed")
    }

    /// Fails the write or flush with index `operation`, counted from now.
    fn arm(&self, operation: usize, failure: Failure) {
        let mut storage = self.0.borrow_mut();
        storage.fault = Some((operation, failure));
        storage.operations = 0;
        storage.hit = None;
        storage.clean_attempted = false;
    }

    /// Disarms the fault and returns what it hit, if it fired.
    fn disarm(&self) -> Option<Hit> {
        let mut storage = self.0.borrow_mut();
        storage.fault = None;
        storage.hit.take()
    }

    /// Whether the armed mount attempted to write a superblock without
    /// `RECOVER` before or at the failed operation.
    fn clean_attempted(&self) -> bool {
        self.0.borrow().clean_attempted
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.borrow().bytes.clone()
    }

    fn superblock(&self) -> Ext4Superblock {
        Ext4Superblock::from_disk_bytes(&self.0.borrow().bytes[SUPERBLOCK_RANGE])
    }

    fn write_traced(&mut self, input: &[u8], sector: SectorId, fua: bool) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        let sector_size = storage.sector_size;
        let start = sector.as_usize()? * sector_size;
        let superblock = SUPERBLOCK_RANGE
            .start
            .checked_sub(start)
            .filter(|offset| offset + SUPERBLOCK_SIZE <= input.len())
            .map(|offset| {
                Ext4Superblock::from_disk_bytes(&input[offset..offset + SUPERBLOCK_SIZE])
            });
        let recover = superblock.as_ref().map(has_recover);
        if storage.fault.is_some() && storage.hit.is_none() && recover == Some(false) {
            storage.clean_attempted = true;
        }
        let failure = storage.inject(match recover {
            Some(recover) => Hit::Superblock { recover },
            None => Hit::Write,
        });
        if failure == Some(Failure::Lost) {
            return Err(Ext4Error::io());
        }
        if let Some(order) = storage.order.as_mut() {
            if let Some(recover) = recover {
                order.recovery_written = recover;
                order.recovery_durable = recover && (order.recovery_durable || fua);
                order.clean_writes += usize::from(!recover);
                order.recovery_fua_writes += usize::from(recover && fua);
            }
            for (index, block) in input.chunks(sector_size).enumerate() {
                let number = start / sector_size + index;
                if let Some(write) = journal_write(block, number) {
                    order.journal_writes += 1;
                    if !order.recovery_durable {
                        order.early_journal_writes.push(write);
                    }
                }
            }
        }
        storage.bytes[start..start + input.len()].copy_from_slice(input);
        match failure {
            Some(_) => Err(Ext4Error::io()),
            None => Ok(()),
        }
    }
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Describes a journal write that makes the log non-empty, or returns `None`
/// for a block outside the journal format and for a journal superblock that
/// records an empty log.
fn journal_write(block: &[u8], number: usize) -> Option<String> {
    if be32(block, 0) != JOURNAL_MAGIC {
        return None;
    }
    let kind = be32(block, 4);
    if JOURNAL_SUPERBLOCK_TYPES.contains(&kind) {
        let start = be32(block, JOURNAL_START_OFFSET);
        return (start != 0).then(|| format!("journal superblock at {number}, s_start {start}"));
    }
    Some(format!("journal block of type {kind} at {number}"))
}

impl BlockIo for TraceDevice {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let storage = self.0.borrow();
        let start = sector.as_usize()? * storage.sector_size;
        output.copy_from_slice(&storage.bytes[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        self.write_traced(input, sector, false)
    }

    fn write_with_flags(
        &mut self,
        input: &[u8],
        sector: SectorId,
        _count: u32,
        flags: WriteFlags,
    ) -> Ext4Result<()> {
        let fua = flags.contains(WriteFlags::FUA);
        if fua && !self.0.borrow().fua {
            return Err(Ext4Error::unsupported());
        }
        self.write_traced(input, sector, fua)
    }

    fn geometry(&self) -> DeviceGeometry {
        let storage = self.0.borrow();
        DeviceGeometry::new(
            storage.sector_size as u32,
            (storage.bytes.len() / storage.sector_size) as u64,
        )
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            fua: self.0.borrow().fua,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        let mut storage = self.0.borrow_mut();
        let failure = storage.inject(Hit::Flush);
        if failure == Some(Failure::Lost) {
            return Err(Ext4Error::io());
        }
        if let Some(order) = storage.order.as_mut() {
            order.recovery_durable |= order.recovery_written;
        }
        match failure {
            Some(_) => Err(Ext4Error::io()),
            None => Ok(()),
        }
    }
}

impl Clock for TraceDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        FixedClock.now()
    }
}

/// The mount clock for the owned boundary, which needs one it can send.
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

fn assert_recovery_published_first(order: &Order) {
    assert_ne!(
        order.journal_writes, 0,
        "the test must observe the mount's first journal transaction"
    );
    assert!(
        order.early_journal_writes.is_empty(),
        "the journal was written before a durable superblock with RECOVER: {:?}",
        order.early_journal_writes
    );
}

/// A formatted, cleanly unmounted volume, and the byte offset of its journal
/// superblock.
fn clean_volume_with(sector_size: usize, block_size: u32, fua: bool) -> (TraceDevice, usize) {
    let device = TraceDevice::new(vec![0; DEVICE_BYTES], sector_size, fua);
    let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
    mkfs_with_options(
        &mut journal,
        MkfsOptions {
            block_size,
            ..MkfsOptions::default()
        },
    )
    .unwrap();
    let filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
    let journal_superblock = filesystem.journal_sb_block_start.unwrap().raw() as usize
        * filesystem.superblock.block_size() as usize;
    umount(filesystem, &mut journal).unwrap();
    (device, journal_superblock)
}

fn clean_volume() -> (TraceDevice, usize) {
    clean_volume_with(BLOCK_SIZE, BLOCK_SIZE as u32, false)
}

fn has_recover(superblock: &Ext4Superblock) -> bool {
    superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER)
}

fn journal_start(device: &TraceDevice, journal_superblock: usize) -> u32 {
    be32(&device.bytes(), journal_superblock + JOURNAL_START_OFFSET)
}

/// The medium never holds a non-empty journal under a superblock that says
/// no recovery is needed.
fn assert_no_log_without_recover(device: &TraceDevice, journal_superblock: usize, case: &str) {
    let start = journal_start(device, journal_superblock);
    assert!(
        start == 0 || has_recover(&device.superblock()),
        "{case}: a journal with s_start {start} lies under a superblock without RECOVER"
    );
}

fn read_only() -> MountOptions {
    MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    }
}

type Owned = Ext4<TraceDevice, MountedServices<(), NoopObserver>>;

fn mount_owned(device: &TraceDevice, options: MountOptions) -> Owned {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device.clone(), services, options).unwrap()
}

/// Creates a file named `name` in the root directory and syncs: the work a
/// mount does after a remount, and its first journal write.
fn create_and_sync(filesystem: &mut Owned, name: &[u8]) -> Ext4Result<()> {
    filesystem.create_regular_file(
        MutationContext::new(0, 0, 0, 0o022),
        filesystem.root_inode(),
        FileName::new(name).unwrap(),
        FilePermissions::new(0o644).unwrap(),
    )?;
    filesystem.sync()
}

fn has_file(filesystem: &mut Owned, name: &[u8]) -> bool {
    let root = filesystem.root_inode();
    filesystem
        .lookup_child_number(root, FileName::new(name).unwrap())
        .unwrap()
        .is_some()
}

/// Runs on a device without FUA, on one with FUA, and on a volume with
/// 1 KiB blocks, where the superblock is block 1, not block 0.
#[test]
fn writable_mount_publishes_recover_before_the_first_journal_write() {
    for (sector_size, block_size, fua) in [
        (BLOCK_SIZE, BLOCK_SIZE as u32, false),
        (BLOCK_SIZE, BLOCK_SIZE as u32, true),
        (1024, 1024, false),
    ] {
        let (device, _) = clean_volume_with(sector_size, block_size, fua);
        device.record();
        let mut journal = Jbd2Dev::initial_jbd2dev(0, device.clone(), true);
        let filesystem = Ext4FileSystem::mount(&mut journal).unwrap();
        let order = device.finish();
        assert_recovery_published_first(&order);
        assert_eq!(
            order.recovery_fua_writes != 0,
            fua,
            "block size {block_size}: a FUA write of RECOVER exactly when the device offers FUA"
        );
        umount(filesystem, &mut journal).unwrap();
    }
}

/// The medium already holds `RECOVER` from the mount that crashed. A mount
/// that replays the log must not write a superblock without it, and must write
/// it durably again before the first new journal write.
#[test]
fn replaying_mount_publishes_recover_before_the_first_journal_write() {
    const NAME: &[u8] = b"replayed-name";
    let (device, journal_superblock) = clean_volume();
    let mut crashed = mount_owned(&device, MountOptions::read_write());
    create_and_sync(&mut crashed, NAME).unwrap();
    let image = device.copy();
    assert_ne!(
        journal_start(&image, journal_superblock),
        0,
        "the crash image must hold a log to replay"
    );
    assert!(has_recover(&image.superblock()));

    // Before the mount, no block outside the journal holds the new name, so
    // finding the file afterwards shows that the mount replayed the log.
    let bytes = image.bytes();
    let journal_end = journal_superblock
        + be32(&bytes, journal_superblock + JOURNAL_LENGTH_OFFSET) as usize * BLOCK_SIZE;
    for home in [&bytes[..journal_superblock], &bytes[journal_end..]] {
        assert!(!home.windows(NAME.len()).any(|window| window == NAME));
    }

    image.record();
    let mut filesystem = mount_owned(&image, MountOptions::read_write());
    let order = image.finish();
    assert_recovery_published_first(&order);
    assert_eq!(
        order.clean_writes, 0,
        "a replaying mount must not write a superblock without RECOVER"
    );
    assert!(has_file(&mut filesystem, NAME));
    filesystem.unmount().unwrap();
}

#[test]
fn remount_read_write_publishes_recover_before_the_first_journal_write() {
    let (device, _) = clean_volume();
    let mut filesystem = mount_owned(&device, read_only());
    device.record();
    filesystem.remount(MountOptions::read_write()).unwrap();
    assert_recovery_published_first(&device.finish());
}

#[test]
fn remount_read_only_writes_a_clean_superblock_over_an_empty_journal() {
    let (device, journal_superblock) = clean_volume();
    let mut filesystem = mount_owned(&device, MountOptions::read_write());
    filesystem.remount(read_only()).unwrap();

    let superblock = device.superblock();
    assert!(
        !has_recover(&superblock),
        "a read-only remount must leave RECOVER clear on the medium"
    );
    assert_ne!(
        superblock.s_state & Ext4Superblock::EXT4_VALID_FS,
        0,
        "a read-only remount must leave the volume marked clean on the medium"
    );
    assert_eq!(
        journal_start(&device, journal_superblock),
        0,
        "a read-only remount must leave the journal empty"
    );
}

/// Fails each write and flush of a read-only remount in turn, once before it
/// reaches the medium and once after. A failure before the clean superblock
/// write leaves the mount writable with `RECOVER` on the medium. A failure of
/// that write, or of the flush after it, ends the mount, as at unmount: later
/// writes, syncs and the unmount report the error, and nothing more reaches
/// the journal. Either way, the medium never ends with a log under a
/// superblock without `RECOVER`, even after the mount goes on writing.
#[test]
fn remount_read_only_failures_never_leave_a_log_without_recover() {
    let (volume, journal_superblock) = clean_volume();
    for failure in [Failure::Lost, Failure::Uncertain] {
        let mut failed_steps = 0;
        let mut clean_write_failed = false;
        for index in 0.. {
            let case = format!("{failure:?} at operation {index}");
            let device = volume.copy();
            let mut filesystem = mount_owned(&device, MountOptions::read_write());
            create_and_sync(&mut filesystem, b"before").unwrap();
            device.arm(index, failure);
            let result = filesystem.remount(read_only());
            let Some(hit) = device.disarm() else {
                result.unwrap();
                break;
            };
            failed_steps += 1;
            let error = result.expect_err(&case);
            assert_eq!(error.kind(), Ext4ErrorKind::Io, "{case}");
            assert_eq!(filesystem.options(), MountOptions::read_write(), "{case}");
            if device.clean_attempted() {
                // The failure struck the clean superblock write or the flush
                // after it, so the mount has ended.
                let lost_clean_write =
                    hit == (Hit::Superblock { recover: false }) && failure == Failure::Lost;
                clean_write_failed |= hit == (Hit::Superblock { recover: false });
                assert_eq!(
                    has_recover(&device.superblock()),
                    lost_clean_write,
                    "{case}: RECOVER is clear on the medium once the clean write reached it"
                );
                device.record();
                let after = create_and_sync(&mut filesystem, b"after").expect_err(&case);
                assert_eq!(
                    after.kind(),
                    Ext4ErrorKind::Io,
                    "{case}: the mount must have ended"
                );
                let sync = filesystem.sync().expect_err(&case);
                assert_eq!(sync.kind(), Ext4ErrorKind::Io, "{case}");
                let unmount = filesystem.unmount().expect_err(&case);
                assert_eq!(
                    unmount, error,
                    "{case}: the mount keeps reporting the error"
                );
                assert_eq!(device.finish().journal_writes, 0, "{case}");
                assert_eq!(journal_start(&device, journal_superblock), 0, "{case}");
                continue;
            }
            assert!(
                has_recover(&device.superblock()),
                "{case}: RECOVER must stay on the medium while the mount stays writable"
            );
            // The mount goes on: it may write to the journal again, or refuse
            // because the failure aborted the journal.
            let _ = create_and_sync(&mut filesystem, b"after");
            assert_no_log_without_recover(&device, journal_superblock, &case);
            let _ = filesystem.unmount();
            assert_no_log_without_recover(&device, journal_superblock, &case);
        }
        assert!(
            failed_steps > 2,
            "{failure:?}: the sweep must fail several steps"
        );
        assert!(
            clean_write_failed,
            "{failure:?}: the sweep must fail the clean superblock write"
        );
    }
}

/// Fails each write and flush of a read-write remount in turn. The mount
/// stays read-only, and a failure of the superblock write with `RECOVER`
/// restores the previous superblock, so a second remount succeeds.
#[test]
fn remount_read_write_failures_keep_the_mount_read_only() {
    let (volume, journal_superblock) = clean_volume();
    for failure in [Failure::Lost, Failure::Uncertain] {
        let mut recover_write_failed = false;
        for index in 0.. {
            let case = format!("{failure:?} at operation {index}");
            let device = volume.copy();
            let mut filesystem = mount_owned(&device, read_only());
            device.arm(index, failure);
            let result = filesystem.remount(MountOptions::read_write());
            let Some(hit) = device.disarm() else {
                result.unwrap();
                break;
            };
            let error = result.expect_err(&case);
            assert_eq!(error.kind(), Ext4ErrorKind::Io, "{case}");
            assert_eq!(filesystem.options(), read_only(), "{case}");
            let refused = create_and_sync(&mut filesystem, b"refused").expect_err(&case);
            assert_eq!(refused.kind(), Ext4ErrorKind::ReadOnly, "{case}");
            if hit == (Hit::Superblock { recover: true }) {
                recover_write_failed = true;
                assert_eq!(
                    has_recover(&device.superblock()),
                    failure == Failure::Uncertain,
                    "{case}: RECOVER is on the medium only if the write reached it"
                );
                device.record();
                filesystem
                    .remount(MountOptions::read_write())
                    .unwrap_or_else(|error| {
                        panic!("{case}: a second remount must succeed: {error:?}")
                    });
                create_and_sync(&mut filesystem, b"after").unwrap();
                assert_recovery_published_first(&device.finish());
            } else {
                let _ = filesystem.remount(MountOptions::read_write());
                let _ = create_and_sync(&mut filesystem, b"after");
            }
            assert_no_log_without_recover(&device, journal_superblock, &case);
        }
        assert!(
            recover_write_failed,
            "{failure:?}: the sweep must fail the superblock write with RECOVER"
        );
    }
}
