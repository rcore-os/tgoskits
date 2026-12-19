//! A freeze leaves a mounted volume clean on the medium, and the next change
//! publishes the needs-recovery flag again before the journal holds anything.
//!
//! The device here keeps two images: what a power cut would keep (written
//! with Force Unit Access or flushed) and what the device last accepted.
//! After every write and flush it checks both against the rule a mount relies
//! on: a journal whose start is nonzero lies under a superblock with
//! `RECOVER`. It also counts any descriptor, commit or revoke block, or
//! nonempty journal superblock, written while the durable superblock lacks
//! `RECOVER`. The sweeps cut the power at every device operation of a freeze
//! and of the first change after it, and mount each image that remains.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use rsext4::{endian::DiskFormat, superblock::Ext4Superblock, *};

const DEVICE_BYTES: usize = 32 * 1024 * 1024;
/// The magic number that opens every journal block (big-endian).
const JOURNAL_MAGIC: u32 = 0xC03B_3998;
/// Journal block types 3 and 4 are the version 1 and version 2 superblocks.
const JOURNAL_SUPERBLOCK_TYPES: [u32; 2] = [3, 4];
/// Byte offset of `s_start` in the journal superblock (big-endian).
const JOURNAL_START_OFFSET: usize = 28;
const SUPERBLOCK_RANGE: std::ops::Range<usize> =
    SUPERBLOCK_OFFSET as usize..SUPERBLOCK_OFFSET as usize + SUPERBLOCK_SIZE;
const KEPT: &[u8] = b"kept";
const KEPT_BYTES: &[u8] = b"synced before the freeze";
const PENDING: &[u8] = b"pending";
const PENDING_BYTES: &[u8] = b"written just before the freeze";
const AFTER: &[u8] = b"after";
const AFTER_BYTES: &[u8] = b"written after the freeze";

/// How an injected failure treats the operation it fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    /// The operation does not reach the medium.
    Lost,
    /// The operation reaches the medium, but the device reports an error.
    Uncertain,
    /// The power goes: this operation and every later one are lost.
    Cut,
}

struct Storage {
    /// What survives a power cut.
    durable: Vec<u8>,
    /// What the device has accepted, flushed or not.
    accepted: Vec<u8>,
    fua: bool,
    journal_superblock: Option<usize>,
    /// Operations seen since the fault was armed.
    operations: usize,
    fault: Option<(usize, Failure)>,
    powered_off: bool,
    /// Journal writes made while the durable superblock lacked `RECOVER`.
    early_journal_writes: Vec<String>,
    /// Superblock writes, in order, as (carries `RECOVER`, sent with FUA).
    superblock_writes: Vec<(bool, bool)>,
    /// Journal writes seen, so an ordering check cannot pass vacuously.
    journal_writes: usize,
    /// Every write and flush.
    total_operations: usize,
}

#[derive(Clone)]
struct Device(Rc<RefCell<Storage>>);

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn has_recover(superblock: &Ext4Superblock) -> bool {
    superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER)
}

fn superblock_of(bytes: &[u8]) -> Ext4Superblock {
    Ext4Superblock::from_disk_bytes(&bytes[SUPERBLOCK_RANGE])
}

/// The byte offset of the journal superblock: the first block that opens
/// with the journal magic and a superblock type.
fn find_journal_superblock(bytes: &[u8]) -> usize {
    (0..bytes.len() / BLOCK_SIZE)
        .map(|block| block * BLOCK_SIZE)
        .find(|&offset| {
            be32(bytes, offset) == JOURNAL_MAGIC
                && JOURNAL_SUPERBLOCK_TYPES.contains(&be32(bytes, offset + 4))
        })
        .expect("the volume has a journal")
}

fn journal_start_in(bytes: &[u8], journal_superblock: usize) -> u32 {
    be32(bytes, journal_superblock + JOURNAL_START_OFFSET)
}

/// Describes a journal write that a mount would replay or that only a
/// replaying mount may see, or returns `None` for any other block.
fn journal_write(block: &[u8], number: usize) -> Option<String> {
    if block.len() < 8 || be32(block, 0) != JOURNAL_MAGIC {
        return None;
    }
    let kind = be32(block, 4);
    if JOURNAL_SUPERBLOCK_TYPES.contains(&kind) {
        let start = be32(block, JOURNAL_START_OFFSET);
        return (start != 0).then(|| format!("journal superblock at {number}, s_start {start}"));
    }
    Some(format!("journal block of type {kind} at {number}"))
}

impl Storage {
    /// Counts one operation and returns the failure to inject, if any.
    fn inject(&mut self) -> Option<Failure> {
        self.total_operations += 1;
        if self.powered_off {
            return Some(Failure::Cut);
        }
        let (wanted, failure) = self.fault?;
        let index = self.operations;
        self.operations += 1;
        if index != wanted {
            return None;
        }
        self.fault = None;
        if failure == Failure::Cut {
            self.powered_off = true;
        }
        Some(failure)
    }

    /// Checks both images against the rule every mount relies on.
    fn check_images(&self) {
        let Some(journal_superblock) = self.journal_superblock else {
            return;
        };
        for (name, bytes) in [("durable", &self.durable), ("accepted", &self.accepted)] {
            let start = journal_start_in(bytes, journal_superblock);
            assert!(
                start == 0 || has_recover(&superblock_of(bytes)),
                "the {name} image holds a journal with s_start {start} under a superblock without \
                 RECOVER"
            );
        }
    }

    fn note_write(&mut self, input: &[u8], start: usize, fua: bool) {
        if let Some(offset) = SUPERBLOCK_RANGE
            .start
            .checked_sub(start)
            .filter(|offset| offset + SUPERBLOCK_SIZE <= input.len())
        {
            let superblock =
                Ext4Superblock::from_disk_bytes(&input[offset..offset + SUPERBLOCK_SIZE]);
            self.superblock_writes.push((has_recover(&superblock), fua));
        }
        if self.journal_superblock.is_none() {
            return;
        }
        let recovery_durable = has_recover(&superblock_of(&self.durable));
        for (index, block) in input.chunks(BLOCK_SIZE).enumerate() {
            if let Some(write) = journal_write(block, start / BLOCK_SIZE + index) {
                self.journal_writes += 1;
                if !recovery_durable {
                    self.early_journal_writes.push(write);
                }
            }
        }
    }

    fn write(&mut self, input: &[u8], start: usize, fua: bool) -> Ext4Result<()> {
        let failure = self.inject();
        if matches!(failure, Some(Failure::Lost | Failure::Cut)) {
            return Err(Ext4Error::io());
        }
        self.note_write(input, start, fua);
        self.accepted[start..start + input.len()].copy_from_slice(input);
        if fua {
            self.durable[start..start + input.len()].copy_from_slice(input);
        }
        self.check_images();
        failure.map_or(Ok(()), |_| Err(Ext4Error::io()))
    }

    fn flush(&mut self) -> Ext4Result<()> {
        let failure = self.inject();
        if matches!(failure, Some(Failure::Lost | Failure::Cut)) {
            return Err(Ext4Error::io());
        }
        self.durable.copy_from_slice(&self.accepted);
        self.check_images();
        failure.map_or(Ok(()), |_| Err(Ext4Error::io()))
    }
}

impl Device {
    fn new(bytes: Vec<u8>, fua: bool) -> Self {
        let journal_superblock = bytes
            .iter()
            .any(|byte| *byte != 0)
            .then(|| find_journal_superblock(&bytes));
        Self(Rc::new(RefCell::new(Storage {
            durable: bytes.clone(),
            accepted: bytes,
            fua,
            journal_superblock,
            operations: 0,
            fault: None,
            powered_off: false,
            early_journal_writes: Vec::new(),
            superblock_writes: Vec::new(),
            journal_writes: 0,
            total_operations: 0,
        })))
    }

    /// Fails the write or flush with index `operation`, counted from now.
    fn arm(&self, operation: usize, failure: Failure) {
        let mut storage = self.0.borrow_mut();
        storage.operations = 0;
        storage.fault = Some((operation, failure));
    }

    /// Whether the armed fault has fired.
    fn fired(&self) -> bool {
        let storage = self.0.borrow();
        storage.fault.is_none()
    }

    fn disarm(&self) {
        self.0.borrow_mut().fault = None;
    }

    fn durable(&self) -> Vec<u8> {
        self.0.borrow().durable.clone()
    }

    fn accepted(&self) -> Vec<u8> {
        self.0.borrow().accepted.clone()
    }

    fn superblock(&self) -> Ext4Superblock {
        superblock_of(&self.0.borrow().durable)
    }

    fn journal_start(&self) -> u32 {
        let storage = self.0.borrow();
        journal_start_in(&storage.durable, storage.journal_superblock.unwrap())
    }

    /// Starts a fresh record of superblock and journal writes.
    fn record(&self) {
        let mut storage = self.0.borrow_mut();
        storage.superblock_writes.clear();
        storage.journal_writes = 0;
        storage.total_operations = 0;
    }

    fn superblock_writes(&self) -> Vec<(bool, bool)> {
        self.0.borrow().superblock_writes.clone()
    }

    fn journal_writes(&self) -> usize {
        self.0.borrow().journal_writes
    }

    fn total_operations(&self) -> usize {
        self.0.borrow().total_operations
    }

    fn assert_no_early_journal_writes(&self, case: &str) {
        let storage = self.0.borrow();
        assert!(
            storage.early_journal_writes.is_empty(),
            "{case}: the journal was written while the durable superblock lacked RECOVER: {:?}",
            storage.early_journal_writes
        );
    }
}

/// Every endpoint shares the one medium, so a detached read sees what the
/// mount sees.
impl ForkBlockIo for Device {
    fn fork_io(&self) -> Ext4Result<Self> {
        Ok(self.clone())
    }
}

/// The mount's own cache, consulted the way a caller of the prepared read
/// path does between its phases.
struct Visible<'a>(&'a mut Mount);

impl InodeReadCache for Visible<'_> {
    fn visible(&mut self, request: &InodeBlockRequest) -> Ext4Result<Option<Arc<Vec<u8>>>> {
        self.0.inode_read_block_image(request)
    }

    fn visible_data(
        &mut self,
        request: &InodeDataRequest,
    ) -> Ext4Result<Vec<Option<Arc<Vec<u8>>>>> {
        self.0.inode_read_data_images(request)
    }
}

impl BlockIo for Device {
    fn read(&mut self, output: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let storage = self.0.borrow();
        let start = sector.as_usize()? * BLOCK_SIZE;
        output.copy_from_slice(&storage.accepted[start..start + output.len()]);
        Ok(())
    }

    fn write(&mut self, input: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK_SIZE;
        self.0.borrow_mut().write(input, start, false)
    }

    fn write_with_flags(
        &mut self,
        input: &[u8],
        sector: SectorId,
        _count: u32,
        flags: WriteFlags,
    ) -> Ext4Result<()> {
        let fua = flags.contains(WriteFlags::FUA);
        let mut storage = self.0.borrow_mut();
        if fua && !storage.fua {
            return Err(Ext4Error::unsupported());
        }
        let start = sector.as_usize()? * BLOCK_SIZE;
        storage.write(input, start, fua)
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, (DEVICE_BYTES / BLOCK_SIZE) as u64)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            fua: self.0.borrow().fua,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.0.borrow_mut().flush()
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

type Mount = Ext4<Device, MountedServices<(), NoopObserver>>;

fn mount(device: &Device) -> Mount {
    try_mount(device).unwrap()
}

fn try_mount(device: &Device) -> Ext4Result<Mount> {
    let services = MountServices::new(FixedClock, (), NoopObserver);
    Ext4::mount(device.clone(), services, MountOptions::read_write())
}

fn create_file(filesystem: &mut Mount, name: &[u8], bytes: &[u8]) -> Ext4Result<InodeNumber> {
    let file = filesystem.create_regular_file(
        MutationContext::new(0, 0, 0, 0o022),
        filesystem.root_inode(),
        FileName::new(name).unwrap(),
        FilePermissions::new(0o644).unwrap(),
    )?;
    filesystem.write_inode(file.number, 0, bytes)?;
    Ok(file.number)
}

/// The contents of the file `name` in the root directory, if it exists.
fn file_bytes(filesystem: &mut Mount, name: &[u8]) -> Option<Vec<u8>> {
    let root = filesystem.root_inode();
    let number = filesystem
        .lookup_child_number(root, FileName::new(name).unwrap())
        .unwrap()?;
    let mut bytes = vec![0; 64];
    let length = filesystem.read_inode(number, 0, &mut bytes).unwrap();
    bytes.truncate(length);
    Some(bytes)
}

/// A volume with `KEPT` synced and checkpointed, cleanly unmounted.
fn base_image(fua: bool) -> Vec<u8> {
    let formatted = format(
        Device::new(vec![0; DEVICE_BYTES], fua),
        FixedClock,
        MkfsOptions::default(),
    )
    .unwrap();
    let device = Device::new(formatted.accepted(), fua);
    let mut filesystem = mount(&device);
    create_file(&mut filesystem, KEPT, KEPT_BYTES).unwrap();
    filesystem.unmount().unwrap();
    device.accepted()
}

/// A mount of the base image with `PENDING` written but not yet synced.
fn mount_with_pending(base: &[u8], fua: bool) -> (Device, Mount) {
    let device = Device::new(base.to_vec(), fua);
    let mut filesystem = mount(&device);
    create_file(&mut filesystem, PENDING, PENDING_BYTES).unwrap();
    (device, filesystem)
}

/// A frozen mount of the base image, holding `KEPT` and `PENDING`.
fn frozen(base: &[u8], fua: bool) -> (Device, Mount) {
    let (device, mut filesystem) = mount_with_pending(base, fua);
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    (device, filesystem)
}

/// The medium after a successful freeze reads as cleanly unmounted.
fn assert_clean(device: &Device, case: &str) {
    let superblock = device.superblock();
    assert!(!has_recover(&superblock), "{case}: RECOVER is still set");
    assert_ne!(
        superblock.s_state & Ext4Superblock::EXT4_VALID_FS,
        0,
        "{case}: the superblock is not marked valid"
    );
    assert_eq!(
        device.journal_start(),
        0,
        "{case}: the journal is not empty"
    );
}

/// Mounts a copy of `bytes`, replaying the journal if it asks for that, and
/// returns what the files hold.
fn mount_copy(bytes: Vec<u8>, case: &str) -> [Option<Vec<u8>>; 3] {
    let device = Device::new(bytes, true);
    let mut filesystem = try_mount(&device).unwrap_or_else(|error| panic!("{case}: {error:?}"));
    let files = [KEPT, PENDING, AFTER].map(|name| file_bytes(&mut filesystem, name));
    filesystem.unmount().unwrap();
    files
}

/// Checks that each image a fault leaves mounts, keeps what was synced
/// before it, and holds each other file whole or not at all.
fn assert_images_mount(device: &Device, case: &str, synced: &[&[u8]]) {
    for (image, bytes) in [
        ("durable", device.durable()),
        ("accepted", device.accepted()),
    ] {
        let case = format!("{case}, {image} image");
        let files = mount_copy(bytes, &case);
        let expected = [KEPT_BYTES, PENDING_BYTES, AFTER_BYTES];
        for ((name, found), whole) in [KEPT, PENDING, AFTER].iter().zip(files).zip(expected) {
            match found {
                Some(found) => assert_eq!(found, whole, "{case}: {name:?} is not whole"),
                None => assert!(!synced.contains(name), "{case}: {name:?} was lost"),
            }
        }
    }
}

#[test]
fn freeze_leaves_the_medium_clean_and_the_mount_writable() {
    for fua in [false, true] {
        let base = base_image(fua);
        let (device, mut filesystem) = frozen(&base, fua);
        assert!(filesystem.is_frozen());
        assert_clean(&device, "after the freeze");
        assert_eq!(
            mount_copy(device.durable(), "frozen")[1].as_deref(),
            Some(PENDING_BYTES)
        );

        create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap();
        assert!(!filesystem.is_frozen());
        assert!(has_recover(&device.superblock()));
        filesystem.sync().unwrap();
        assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
        assert_clean(&device, "after the second freeze");
        filesystem.unmount().unwrap();
        device.assert_no_early_journal_writes("freeze and thaw");
        let files = mount_copy(device.durable(), "unmounted");
        assert_eq!(files[2].as_deref(), Some(AFTER_BYTES));
    }
}

/// The first change after a freeze writes `RECOVER` home, durable, before
/// anything reaches the journal: with FUA when the device offers it.
#[test]
fn first_change_after_a_freeze_publishes_recover_first() {
    for fua in [false, true] {
        let base = base_image(fua);
        let (device, mut filesystem) = frozen(&base, fua);
        device.record();
        create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap();
        assert_eq!(
            device.superblock().s_state & Ext4Superblock::EXT4_VALID_FS,
            0,
            "the published superblock is marked in use, not valid"
        );
        filesystem.sync().unwrap();
        assert_ne!(
            device.journal_writes(),
            0,
            "the change must reach the journal"
        );
        device.assert_no_early_journal_writes("first change");
        let writes = device.superblock_writes();
        assert_eq!(
            writes.first(),
            Some(&(true, fua)),
            "the first superblock write carries RECOVER, with FUA when offered: {writes:?}"
        );
        filesystem.unmount().unwrap();
    }
}

/// A read does not undo a freeze: access times stay as they are while frozen.
#[test]
fn reads_and_syncs_leave_a_frozen_volume_clean() {
    let base = base_image(true);
    let (device, mut filesystem) = frozen(&base, true);
    let frozen_bytes = device.durable();
    device.record();
    assert_eq!(
        file_bytes(&mut filesystem, KEPT).as_deref(),
        Some(KEPT_BYTES)
    );
    filesystem.sync().unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    assert!(filesystem.is_frozen());
    assert!(device.superblock_writes().is_empty());
    assert_eq!(device.journal_writes(), 0);
    assert_eq!(device.durable(), frozen_bytes);
    filesystem.unmount().unwrap();
    assert_clean(&device, "unmounted after a freeze");
}

/// Reads `name` through the prepared read path: prepare under the mount,
/// execute outside it, then finish under it again.
fn prepared_file_bytes(filesystem: &mut Mount, name: &[u8]) -> Vec<u8> {
    let root = filesystem.root_inode();
    let number = filesystem
        .lookup_child_number(root, FileName::new(name).unwrap())
        .unwrap()
        .unwrap();
    let mut preparation = filesystem.prepare_inode_read(number, 0, 64).unwrap();
    loop {
        match preparation {
            InodeReadPreparation::Inode(load) => {
                preparation = filesystem
                    .finish_read_inode_load(load.execute(), 0, 64)
                    .unwrap()
                    .unwrap();
            }
            InodeReadPreparation::Read(read) => {
                let completed = read.execute(&mut Visible(filesystem));
                let validated = filesystem
                    .finish_inode_read(&completed, 64)
                    .unwrap()
                    .unwrap();
                let mut bytes = vec![0; 64];
                let length = validated.copy_to(&mut bytes).unwrap();
                bytes.truncate(length);
                return bytes;
            }
            other => panic!("expected an independent read, got {other:?}"),
        }
    }
}

/// A read through the prepared path does not undo a freeze either.
#[test]
fn a_prepared_read_leaves_a_frozen_volume_clean() {
    let base = base_image(true);
    let (device, mut filesystem) = frozen(&base, true);
    let frozen_bytes = device.durable();
    device.record();
    assert_eq!(prepared_file_bytes(&mut filesystem, KEPT), KEPT_BYTES);
    filesystem.sync().unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    assert!(filesystem.is_frozen());
    assert!(device.superblock_writes().is_empty());
    assert_eq!(device.journal_writes(), 0);
    assert_eq!(device.durable(), frozen_bytes);
    filesystem.unmount().unwrap();
    assert_clean(&device, "unmounted after a prepared read");
}

/// A volume formatted without a journal has no log to drain or replay, so a
/// freeze only commits and the volume is never frozen.
#[test]
fn freeze_without_a_journal_only_commits() {
    let mut bytes = base_image(true);
    let mut superblock = superblock_of(&bytes);
    superblock.s_feature_compat &= !Ext4Superblock::EXT4_FEATURE_COMPAT_HAS_JOURNAL;
    superblock.s_journal_inum = 0;
    superblock.update_checksum();
    superblock.to_disk_bytes(&mut bytes[SUPERBLOCK_RANGE]);
    let device = Device::new(bytes, true);
    let mut filesystem = mount(&device);
    create_file(&mut filesystem, PENDING, PENDING_BYTES).unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Committed);
    assert!(!filesystem.is_frozen());
    assert_eq!(
        file_bytes(&mut filesystem, PENDING).as_deref(),
        Some(PENDING_BYTES)
    );
    filesystem.unmount().unwrap();
}

/// Data a prepared write has not yet published is not on the medium, so a
/// freeze refuses until the write finishes, and then succeeds.
#[test]
fn freeze_refuses_while_a_data_write_is_in_flight() {
    let base = base_image(true);
    let device = Device::new(base, true);
    let mut filesystem = mount(&device);
    filesystem.use_shared_device_cache().unwrap();
    let root = filesystem.root_inode();
    let number = filesystem
        .lookup_child_number(root, FileName::new(KEPT).unwrap())
        .unwrap()
        .unwrap();
    let mut receipt = filesystem
        .prepare_inode_write(number, 0, KEPT_BYTES)
        .unwrap()
        .expect("an independent write")
        .execute();
    let error = filesystem.freeze().unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::Busy);
    assert_eq!(
        error.context(),
        Some(ErrorContext::Operation {
            op: "filesystem:data_write_pending"
        })
    );
    assert!(!filesystem.is_frozen());
    filesystem.finish_inode_write(&mut receipt).unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    assert_clean(&device, "after the write finished");
    filesystem.unmount().unwrap();
}

/// An orphan under a clean superblock would not be reaped at the next mount,
/// so a freeze with a live orphan only commits.
#[test]
fn freeze_with_a_live_orphan_only_commits() {
    let base = base_image(true);
    let (device, mut filesystem) = mount_with_pending(&base, true);
    let root = filesystem.root_inode();
    let outcome = filesystem
        .unlink(root, FileName::new(PENDING).unwrap())
        .unwrap();
    assert!(outcome.requires_reap());
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Committed);
    assert!(!filesystem.is_frozen());
    assert!(has_recover(&device.superblock()));
    assert_ne!(device.journal_start(), 0);

    filesystem.reap_unlinked_inode(outcome.inode).unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    assert_clean(&device, "after the orphan is reaped");
    filesystem.unmount().unwrap();
}

#[test]
fn freeze_refuses_a_read_only_mount() {
    let base = base_image(true);
    let device = Device::new(base, true);
    let services = MountServices::new(FixedClock, (), NoopObserver);
    let options = MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    };
    let mut filesystem: Mount = Ext4::mount(device.clone(), services, options).unwrap();
    let error = filesystem.freeze().unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::ReadOnly);
    filesystem.unmount().unwrap();
}

/// A remount to read-only and back after a freeze leaves the mount in its
/// ordinary state, with `RECOVER` set again.
#[test]
fn remount_after_a_freeze_publishes_recover_again() {
    let base = base_image(true);
    let (device, mut filesystem) = frozen(&base, true);
    filesystem
        .remount(MountOptions {
            readonly: true,
            ..MountOptions::read_write()
        })
        .unwrap();
    assert_clean(&device, "read-only after a freeze");
    filesystem.remount(MountOptions::read_write()).unwrap();
    assert!(!filesystem.is_frozen());
    assert!(has_recover(&device.superblock()));
    create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap();
    filesystem.unmount().unwrap();
    device.assert_no_early_journal_writes("remount after a freeze");
}

/// Cuts the power at every operation of a freeze. Each image left mounts
/// and keeps the synced file; once the freeze has returned, the medium is
/// clean.
#[test]
fn power_cut_during_a_freeze_leaves_a_mountable_volume() {
    for fua in [false, true] {
        let base = base_image(fua);
        for operation in 0.. {
            let case = format!("fua {fua}, cut at freeze operation {operation}");
            let (device, mut filesystem) = mount_with_pending(&base, fua);
            device.arm(operation, Failure::Cut);
            let result = filesystem.freeze();
            if !device.fired() {
                device.disarm();
                assert_eq!(result.unwrap(), FreezeOutcome::Clean, "{case}");
                assert_clean(&device, &case);
                assert_ne!(operation, 0, "the freeze must write");
                break;
            }
            assert!(result.is_err(), "{case}: the freeze hid the power cut");
            device.assert_no_early_journal_writes(&case);
            assert_images_mount(&device, &case, &[KEPT]);
        }
    }
}

/// Cuts the power at every operation of the first change after a freeze and
/// the sync that follows it.
#[test]
fn power_cut_during_the_first_change_after_a_freeze_leaves_a_mountable_volume() {
    for fua in [false, true] {
        let base = base_image(fua);
        for operation in 0.. {
            let case = format!("fua {fua}, cut at change operation {operation}");
            let (device, mut filesystem) = frozen(&base, fua);
            device.arm(operation, Failure::Cut);
            let result =
                create_file(&mut filesystem, AFTER, AFTER_BYTES).and_then(|_| filesystem.sync());
            if !device.fired() {
                device.disarm();
                result.unwrap();
                assert_ne!(operation, 0, "the change must write");
                break;
            }
            assert!(result.is_err(), "{case}: the change hid the power cut");
            device.assert_no_early_journal_writes(&case);
            assert_images_mount(&device, &case, &[KEPT, PENDING]);
        }
    }
}

/// Fails each operation of a freeze alone, lost or reported after it
/// reached the medium. The mount keeps working: a change after the failure
/// publishes `RECOVER` first, and an unmount leaves every file whole.
#[test]
fn failed_freeze_operation_leaves_the_mount_usable() {
    for failure in [Failure::Lost, Failure::Uncertain] {
        let base = base_image(true);
        for operation in 0.. {
            let case = format!("{failure:?} at freeze operation {operation}");
            let (device, mut filesystem) = mount_with_pending(&base, true);
            device.arm(operation, failure);
            let result = filesystem.freeze();
            if !device.fired() {
                device.disarm();
                result.unwrap();
                break;
            }
            assert!(result.is_err(), "{case}: the freeze hid the failure");
            device.assert_no_early_journal_writes(&case);
            match create_file(&mut filesystem, AFTER, AFTER_BYTES) {
                Ok(_) => {
                    filesystem.sync().unwrap();
                    assert!(!filesystem.is_frozen(), "{case}");
                    filesystem.unmount().unwrap();
                    device.assert_no_early_journal_writes(&case);
                    assert_images_mount(&device, &case, &[KEPT, PENDING, AFTER]);
                }
                Err(_) => assert_images_mount(&device, &case, &[KEPT]),
            }
        }
    }
}

/// Fails the superblock write that publishes `RECOVER` after a freeze. The
/// change is refused, and the volume no longer counts as frozen, since the
/// write may have reached the medium; a lost write leaves it clean. The next
/// change publishes `RECOVER` and succeeds.
#[test]
fn failed_thaw_refuses_the_change() {
    for failure in [Failure::Lost, Failure::Uncertain] {
        let base = base_image(true);
        let (device, mut filesystem) = frozen(&base, true);
        device.arm(0, failure);
        let error = create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap_err();
        assert_eq!(error.kind(), Ext4ErrorKind::Io);
        assert!(device.fired());
        assert!(!filesystem.is_frozen(), "{failure:?}");
        if failure == Failure::Lost {
            assert_clean(&device, "a lost thaw");
        }
        create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap();
        assert!(!filesystem.is_frozen());
        filesystem.unmount().unwrap();
        device.assert_no_early_journal_writes("after a failed thaw");
        assert_eq!(
            mount_copy(device.durable(), "after a failed thaw")[2].as_deref(),
            Some(AFTER_BYTES)
        );
    }
}

/// Loses or fails each operation of a freeze alone, then freezes again at
/// once. The volume does not count as frozen after a failed freeze. A retry
/// may fail, since an earlier failure can abort the journal, but a retry that
/// reports `Clean` has put the clean superblock on the medium. A failure of
/// the clean superblock's own write, or of the flush after it on a device
/// without FUA, leaves nothing else to redo, so the retry succeeds.
#[test]
fn freeze_retried_after_a_failed_operation_leaves_the_medium_clean() {
    for fua in [false, true] {
        let base = base_image(fua);
        for failure in [Failure::Lost, Failure::Uncertain] {
            let mut retried = Vec::new();
            for operation in 0.. {
                let case = format!("{failure:?} at freeze operation {operation}, fua {fua}");
                let (device, mut filesystem) = mount_with_pending(&base, fua);
                device.arm(operation, failure);
                let result = filesystem.freeze();
                if !device.fired() {
                    device.disarm();
                    result.unwrap();
                    break;
                }
                assert!(result.is_err(), "{case}: the freeze hid the failure");
                assert!(
                    !filesystem.is_frozen(),
                    "{case}: is_frozen reported a freeze that failed"
                );
                let retry = filesystem.freeze();
                if let Ok(outcome) = retry {
                    assert_eq!(outcome, FreezeOutcome::Clean, "{case}");
                    assert_clean(&device, &case);
                    assert!(filesystem.is_frozen(), "{case}");
                }
                device.assert_no_early_journal_writes(&case);
                assert_images_mount(&device, &case, &[KEPT]);
                retried.push(retry.is_ok());
            }
            // With FUA the clean superblock is one write; without it, a
            // write and then a flush.
            let clean_operations = if fua { 1 } else { 2 };
            assert!(
                retried.len() >= clean_operations
                    && retried[retried.len() - clean_operations..]
                        .iter()
                        .all(|&ok| ok),
                "{failure:?}, fua {fua}: a retry after the clean write failed"
            );
        }
    }
}

/// A failed thaw may have put `RECOVER` back on the medium, so a freeze after
/// it writes the clean superblock again instead of trusting the earlier one.
#[test]
fn freeze_after_a_failed_thaw_leaves_the_medium_clean() {
    for failure in [Failure::Lost, Failure::Uncertain] {
        let base = base_image(true);
        let (device, mut filesystem) = frozen(&base, true);
        device.arm(0, failure);
        create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap_err();
        assert!(device.fired());
        assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
        assert_clean(&device, &format!("a freeze after a {failure:?} thaw"));
        assert!(filesystem.is_frozen());
        filesystem.unmount().unwrap();
        device.assert_no_early_journal_writes("after a failed thaw and a freeze");
    }
}

/// Fails the superblock write that publishes `RECOVER` when a frozen volume,
/// remounted read-only, is remounted read-write. The remount is refused, and
/// the volume no longer counts as frozen, since the write may have reached
/// the medium. The next read-write remount succeeds.
#[test]
fn failed_read_write_remount_after_a_freeze_ends_the_freeze() {
    let read_only = MountOptions {
        readonly: true,
        ..MountOptions::read_write()
    };
    for failure in [Failure::Lost, Failure::Uncertain] {
        let base = base_image(true);
        let (device, mut filesystem) = frozen(&base, true);
        filesystem.remount(read_only).unwrap();
        assert!(filesystem.is_frozen(), "{failure:?}");
        device.arm(0, failure);
        filesystem.remount(MountOptions::read_write()).unwrap_err();
        assert!(device.fired());
        assert!(
            !filesystem.is_frozen(),
            "{failure:?}: is_frozen survived a RECOVER write that failed"
        );
        filesystem.remount(MountOptions::read_write()).unwrap();
        create_file(&mut filesystem, AFTER, AFTER_BYTES).unwrap();
        filesystem.unmount().unwrap();
        device.assert_no_early_journal_writes("after a failed read-write remount");
        assert_images_mount(
            &device,
            "after a failed read-write remount",
            &[KEPT, PENDING, AFTER],
        );
    }
}

/// The total operations a freeze performs, so a sweep that ends early is
/// seen: the freeze writes its commit, checkpoint and clean superblock.
#[test]
fn freeze_writes_the_clean_superblock_last() {
    let base = base_image(true);
    let (device, mut filesystem) = mount_with_pending(&base, true);
    device.record();
    filesystem.freeze().unwrap();
    assert!(device.journal_writes() != 0);
    assert!(device.total_operations() > 2);
    assert_eq!(device.superblock_writes().last(), Some(&(false, true)));
    filesystem.unmount().unwrap();
}

fn run(command: &mut std::process::Command) -> String {
    let output = command.env("LC_ALL", "C").output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{command:?}: {text}");
    text
}

/// e2fsck judges the image of a frozen, still-mounted volume as it stands:
/// `-n` opens it read-only, so a journal needing replay would be reported,
/// not replayed. The volume comes from mkfs.ext4, so the check does not
/// rest on this crate's own format.
#[test]
fn e2fsck_passes_a_frozen_image_without_replay() {
    let path = std::env::temp_dir().join(format!("rsext4-freeze-{}.img", std::process::id()));
    std::fs::write(&path, vec![0; DEVICE_BYTES]).unwrap();
    run(std::process::Command::new("mkfs.ext4")
        .args(["-F", "-q", "-b", "4096"])
        .arg(&path));
    let device = Device::new(std::fs::read(&path).unwrap(), true);
    let mut filesystem = mount(&device);
    create_file(&mut filesystem, KEPT, KEPT_BYTES).unwrap();
    filesystem.sync().unwrap();
    create_file(&mut filesystem, PENDING, PENDING_BYTES).unwrap();
    assert_eq!(filesystem.freeze().unwrap(), FreezeOutcome::Clean);
    assert_clean(&device, "mkfs.ext4 volume");

    std::fs::write(&path, device.durable()).unwrap();
    let report = run(std::process::Command::new("e2fsck").arg("-fn").arg(&path));
    std::fs::remove_file(&path).unwrap();
    assert!(
        !report.contains("journal") && !report.contains("recovery"),
        "e2fsck saw a journal to replay: {report}"
    );
    filesystem.unmount().unwrap();
}
