//! Metadata lifecycle tests for timestamps, project IDs, and deletion time.
//!
//! These tests focus on the higher-level metadata contract: when timestamps
//! advance, when `i_dtime` changes, and how inheritance behaves on new inodes.

use std::cell::Cell;

use rsext4::{
    disknode::Ext4Inode,
    error::{Ext4Error, Ext4Result},
    loopfile::get_file_inode,
    superblock::Ext4Superblock,
    *,
};

/// The most bytes a test accepts from `read_file`: larger than any file these
/// tests write, so only a recorded size that a test sets on purpose reaches it.
const MAXIMUM_READ_BYTES: usize = 1 << 20;

const INODE_SIZE: u16 = DEFAULT_INODE_SIZE;

/// In-memory block device with a monotonically increasing clock.
struct TimedBlockDevice {
    data: Vec<u8>,
    block_size: u32,
    now: Cell<i64>,
}

impl TimedBlockDevice {
    fn new(size: usize) -> Self {
        Self {
            data: vec![0; size],
            block_size: BLOCK_SIZE as u32,
            now: Cell::new(1_700_000_000),
        }
    }
}

impl BlockIo for TimedBlockDevice {
    fn read(&mut self, buffer: &mut [u8], sector: rsext4::SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size as usize;
        let end = start + buffer.len();
        if end > self.data.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                (self.data.len() / self.block_size as usize) as u64,
            ));
        }
        buffer.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: rsext4::SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size as usize;
        let end = start + buffer.len();
        if end > self.data.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                (self.data.len() / self.block_size as usize) as u64,
            ));
        }
        self.data[start..end].copy_from_slice(buffer);
        Ok(())
    }

    fn geometry(&self) -> rsext4::DeviceGeometry {
        rsext4::DeviceGeometry::new(self.block_size, {
            (self.data.len() / self.block_size as usize) as u64
        })
    }

    fn capabilities(&self) -> rsext4::DeviceCapabilities {
        rsext4::DeviceCapabilities {
            read_only: { false },

            flush: true,

            ..rsext4::DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> rsext4::Ext4Result<()> {
        Ok(())
    }
}

impl rsext4::Clock for TimedBlockDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let sec = self.now.get();
        self.now.set(sec + 1);
        Ok(Ext4Timestamp::new(sec, 0))
    }
}

/// Creates a freshly formatted and mounted filesystem for each metadata scenario.
fn setup_fs() -> (Jbd2Dev<TimedBlockDevice>, Ext4FileSystem) {
    let device = TimedBlockDevice::new(100 * 1024 * 1024);
    let mut jbd2_dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut jbd2_dev).expect("mkfs failed");
    let fs = Ext4FileSystem::mount(&mut jbd2_dev).expect("mount failed");
    (jbd2_dev, fs)
}

/// Resolves a path and returns the current inode snapshot for assertions.
fn lookup_inode(
    dev: &mut Jbd2Dev<TimedBlockDevice>,
    fs: &mut Ext4FileSystem,
    path: &str,
) -> Ext4Inode {
    fs.find_file(dev, path).expect("inode not found")
}

fn inode_version(inode: &Ext4Inode) -> u64 {
    (u64::from(inode.i_version_hi) << 32) | u64::from(inode.l_i_version)
}

#[test]
fn test_create_delete_and_reallocate_inode_updates_dtime() {
    let (mut dev, mut fs) = setup_fs();

    // Test idea: track one inode across create, delete, and allocator reuse, and
    // ensure `i_dtime` follows the lifecycle while creation timestamps stay initialized.
    mkfile(&mut dev, &mut fs, "/meta/file", Some(b"hello"), None).expect("mkfile failed");
    mkdir(&mut dev, &mut fs, "/meta/dir").expect("mkdir failed");
    create_symbol_link(&mut dev, &mut fs, "/meta/file", "/meta/link").expect("symlink failed");

    let file_inode = lookup_inode(&mut dev, &mut fs, "/meta/file");
    assert_eq!(file_inode.i_dtime, 0);
    assert_eq!(
        file_inode.atime_ts(INODE_SIZE).sec,
        file_inode.mtime_ts(INODE_SIZE).sec
    );
    assert_eq!(
        file_inode.atime_ts(INODE_SIZE).sec,
        file_inode.ctime_ts(INODE_SIZE).sec
    );
    assert_eq!(
        file_inode.atime_ts(INODE_SIZE).sec,
        file_inode.crtime_ts(INODE_SIZE).unwrap().sec
    );

    let dir_inode = lookup_inode(&mut dev, &mut fs, "/meta/dir");
    assert_eq!(dir_inode.i_dtime, 0);
    assert!(dir_inode.crtime_ts(INODE_SIZE).is_some());

    let link_inode = lookup_inode(&mut dev, &mut fs, "/meta/link");
    assert_eq!(link_inode.i_dtime, 0);
    assert!(link_inode.crtime_ts(INODE_SIZE).is_some());

    let deleted_ino = get_file_inode(&mut fs, &mut dev, "/meta/file")
        .expect("lookup failed")
        .expect("file missing")
        .0;
    delete_file(&mut fs, &mut dev, "/meta/file").expect("delete failed");

    let deleted_inode = fs
        .get_inode_by_num(&mut dev, deleted_ino)
        .expect("deleted inode load failed");
    assert!(deleted_inode.i_dtime > 0);
    assert_ne!(deleted_inode.i_dtime, u32::MAX);

    let mut reused = None;
    for _ in 0..64 {
        let ino = fs.alloc_inode(&mut dev).expect("alloc_inode failed");
        if ino == deleted_ino {
            reused = Some(ino);
            break;
        }
    }
    assert_eq!(reused, Some(deleted_ino));

    let reused_inode = fs
        .get_inode_by_num(&mut dev, deleted_ino)
        .expect("reused inode load failed");
    assert_eq!(reused_inode.i_dtime, 0);
}

#[test]
fn test_read_write_truncate_and_noatime_update_expected_timestamps() {
    let (mut dev, mut fs) = setup_fs();

    // Test idea: exercise read, flag changes, write, and truncate in sequence and
    // verify the exact timestamp fields that should or should not move.
    mkfile(&mut dev, &mut fs, "/rw/file", Some(b"hello"), None).expect("mkfile failed");

    let before = lookup_inode(&mut dev, &mut fs, "/rw/file");
    let before_atime = before.atime_ts(INODE_SIZE);

    let data = read_file(&mut dev, &mut fs, "/rw/file", MAXIMUM_READ_BYTES).expect("read failed");
    assert_eq!(data, b"hello");

    let after_read = lookup_inode(&mut dev, &mut fs, "/rw/file");
    assert!(after_read.atime_ts(INODE_SIZE).sec > before_atime.sec);
    assert_eq!(after_read.i_dtime, 0);

    set_flags(
        &mut dev,
        &mut fs,
        "/rw/file",
        Ext4Inode::EXT4_NOATIME_FL | Ext4Inode::EXT4_INDEX_FL,
    )
    .expect("set_flags failed");
    let after_flags = lookup_inode(&mut dev, &mut fs, "/rw/file");
    assert_ne!(after_flags.i_flags & Ext4Inode::EXT4_NOATIME_FL, 0);
    assert_eq!(after_flags.i_flags & Ext4Inode::EXT4_INDEX_FL, 0);

    let atime_before_noatime_read = after_flags.atime_ts(INODE_SIZE);
    read_file(&mut dev, &mut fs, "/rw/file", MAXIMUM_READ_BYTES).expect("read failed");
    let after_noatime_read = lookup_inode(&mut dev, &mut fs, "/rw/file");
    assert_eq!(
        after_noatime_read.atime_ts(INODE_SIZE),
        atime_before_noatime_read
    );

    chmod(&mut dev, &mut fs, "/rw/file", 0o6755).expect("chmod failed");
    let before_write = lookup_inode(&mut dev, &mut fs, "/rw/file");
    write_file(&mut dev, &mut fs, "/rw/file", 0, b"HELLO").expect("write failed");
    let after_write = lookup_inode(&mut dev, &mut fs, "/rw/file");
    assert!(after_write.mtime_ts(INODE_SIZE).sec > before_write.mtime_ts(INODE_SIZE).sec);
    assert!(after_write.ctime_ts(INODE_SIZE).sec > before_write.ctime_ts(INODE_SIZE).sec);
    assert_eq!(
        after_write.i_mode & (Ext4Inode::S_ISUID | Ext4Inode::S_ISGID),
        0
    );
    assert_eq!(after_write.i_dtime, 0);

    chmod(&mut dev, &mut fs, "/rw/file", 0o6755).expect("chmod failed");
    let before_truncate = lookup_inode(&mut dev, &mut fs, "/rw/file");
    truncate(&mut dev, &mut fs, "/rw/file", 2).expect("truncate failed");
    let after_truncate = lookup_inode(&mut dev, &mut fs, "/rw/file");
    assert!(after_truncate.mtime_ts(INODE_SIZE).sec > before_truncate.mtime_ts(INODE_SIZE).sec);
    assert!(after_truncate.ctime_ts(INODE_SIZE).sec > before_truncate.ctime_ts(INODE_SIZE).sec);
    assert_eq!(
        after_truncate.i_mode & (Ext4Inode::S_ISUID | Ext4Inode::S_ISGID),
        0
    );
    assert_eq!(after_truncate.i_dtime, 0);
}

#[test]
fn test_metadata_mutators_and_project_inheritance() {
    let (mut dev, mut fs) = setup_fs();

    // Test idea: validate chmod/chown/utimens side effects first, then enable the
    // project feature and confirm inherited project metadata on a new child inode.
    mkfile(&mut dev, &mut fs, "/ops/file", Some(b"abcdef"), None).expect("mkfile failed");

    let before = lookup_inode(&mut dev, &mut fs, "/ops/file");
    chmod(&mut dev, &mut fs, "/ops/file", 0o6755).expect("chmod failed");
    let after_chmod = lookup_inode(&mut dev, &mut fs, "/ops/file");
    assert_eq!(after_chmod.i_mode & Ext4Inode::S_IFMT, Ext4Inode::S_IFREG);
    assert_eq!(after_chmod.permissions(), 0o6755);
    assert!(after_chmod.ctime_ts(INODE_SIZE).sec > before.ctime_ts(INODE_SIZE).sec);

    chown(
        &mut dev,
        &mut fs,
        "/ops/file",
        Some(0x1234_5678),
        Some(0x9abc_def0),
    )
    .expect("chown failed");
    let after_chown = lookup_inode(&mut dev, &mut fs, "/ops/file");
    assert_eq!(after_chown.uid(), 0x1234_5678);
    assert_eq!(after_chown.gid(), 0x9abc_def0);
    assert_eq!(
        after_chown.i_mode & (Ext4Inode::S_ISUID | Ext4Inode::S_ISGID),
        0
    );

    let preserved_mtime = after_chown.mtime_ts(INODE_SIZE);
    let desired_atime = Ext4Timestamp::new(12_345, 678_900_000);
    utimens(
        &mut dev,
        &mut fs,
        "/ops/file",
        Ext4TimeSpec::Set(desired_atime),
        Ext4TimeSpec::Omit,
    )
    .expect("utimens failed");
    let after_utimens = lookup_inode(&mut dev, &mut fs, "/ops/file");
    assert_eq!(after_utimens.atime_ts(INODE_SIZE), desired_atime);
    assert_eq!(after_utimens.mtime_ts(INODE_SIZE), preserved_mtime);
    assert!(after_utimens.ctime_ts(INODE_SIZE).sec > after_chown.ctime_ts(INODE_SIZE).sec);
    assert_eq!(after_utimens.i_dtime, 0);

    assert_eq!(
        set_project(&mut dev, &mut fs, "/ops/file", 7),
        Err(Ext4Error::unsupported())
    );

    fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_PROJECT;
    mkdir(&mut dev, &mut fs, "/projects").expect("mkdir failed");
    set_project(&mut dev, &mut fs, "/projects", 42).expect("set_project failed");
    set_flags(
        &mut dev,
        &mut fs,
        "/projects",
        Ext4Inode::EXT4_PROJINHERIT_FL,
    )
    .expect("set_flags failed");
    mkfile(&mut dev, &mut fs, "/projects/child", None, None).expect("mkfile failed");
    let child = lookup_inode(&mut dev, &mut fs, "/projects/child");
    assert_eq!(child.i_projid, 42);
}

#[test]
fn test_parent_directory_timestamps_follow_entry_changes() {
    let (mut dev, mut fs) = setup_fs();

    // Test idea: perform all directory-entry-changing operations and verify that
    // the parent directories observe the expected mtime/ctime advancement.
    mkdir(&mut dev, &mut fs, "/parent").expect("mkdir parent failed");
    mkdir(&mut dev, &mut fs, "/other").expect("mkdir other failed");

    let parent_before_create = lookup_inode(&mut dev, &mut fs, "/parent");
    mkfile(&mut dev, &mut fs, "/parent/file", None, None).expect("mkfile failed");
    let parent_after_create = lookup_inode(&mut dev, &mut fs, "/parent");
    assert!(
        parent_after_create.mtime_ts(INODE_SIZE).sec
            > parent_before_create.mtime_ts(INODE_SIZE).sec
    );
    assert!(
        parent_after_create.ctime_ts(INODE_SIZE).sec
            > parent_before_create.ctime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&parent_after_create) > inode_version(&parent_before_create));

    let parent_before_link = parent_after_create;
    link(&mut fs, &mut dev, "/parent/file.link", "/parent/file").expect("link failed");
    let parent_after_link = lookup_inode(&mut dev, &mut fs, "/parent");
    assert!(
        parent_after_link.mtime_ts(INODE_SIZE).sec > parent_before_link.mtime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&parent_after_link) > inode_version(&parent_before_link));

    let parent_before_unlink = parent_after_link;
    let _ = unlink(&mut fs, &mut dev, "/parent/file.link").expect("unlink failed");
    let parent_after_unlink = lookup_inode(&mut dev, &mut fs, "/parent");
    assert!(
        parent_after_unlink.mtime_ts(INODE_SIZE).sec
            > parent_before_unlink.mtime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&parent_after_unlink) > inode_version(&parent_before_unlink));

    let parent_before_rename = parent_after_unlink;
    let _ = rename(
        &mut dev,
        &mut fs,
        "/parent/file",
        "/parent/file2",
        RenameOptions::REPLACE,
    )
    .expect("rename failed");
    let parent_after_rename = lookup_inode(&mut dev, &mut fs, "/parent");
    assert!(
        parent_after_rename.mtime_ts(INODE_SIZE).sec
            > parent_before_rename.mtime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&parent_after_rename) > inode_version(&parent_before_rename));

    let old_parent_before_move = parent_after_rename;
    let new_parent_before_move = lookup_inode(&mut dev, &mut fs, "/other");
    let _ = rename(
        &mut dev,
        &mut fs,
        "/parent/file2",
        "/other/file2",
        RenameOptions::NO_REPLACE,
    )
    .expect("move failed");
    let old_parent_after_move = lookup_inode(&mut dev, &mut fs, "/parent");
    let new_parent_after_move = lookup_inode(&mut dev, &mut fs, "/other");
    assert!(
        old_parent_after_move.mtime_ts(INODE_SIZE).sec
            > old_parent_before_move.mtime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&old_parent_after_move) > inode_version(&old_parent_before_move));
    assert!(
        new_parent_after_move.mtime_ts(INODE_SIZE).sec
            > new_parent_before_move.mtime_ts(INODE_SIZE).sec
    );
    assert!(inode_version(&new_parent_after_move) > inode_version(&new_parent_before_move));
}

struct ControllableClockDevice {
    data: Vec<u8>,
    block_size: u32,
    clock: std::rc::Rc<Cell<(i64, u32)>>,
}

impl ControllableClockDevice {
    fn new(size: usize, clock: std::rc::Rc<Cell<(i64, u32)>>) -> Self {
        Self {
            data: vec![0; size],
            block_size: BLOCK_SIZE as u32,
            clock,
        }
    }
}

impl BlockIo for ControllableClockDevice {
    fn read(&mut self, buffer: &mut [u8], sector: rsext4::SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size as usize;
        let end = start + buffer.len();
        if end > self.data.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                (self.data.len() / self.block_size as usize) as u64,
            ));
        }
        buffer.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: rsext4::SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * self.block_size as usize;
        let end = start + buffer.len();
        if end > self.data.len() {
            return Err(Ext4Error::block_out_of_range(
                sector.to_u32()?,
                (self.data.len() / self.block_size as usize) as u64,
            ));
        }
        self.data[start..end].copy_from_slice(buffer);
        Ok(())
    }

    fn geometry(&self) -> rsext4::DeviceGeometry {
        rsext4::DeviceGeometry::new(
            self.block_size,
            (self.data.len() / self.block_size as usize) as u64,
        )
    }

    fn capabilities(&self) -> rsext4::DeviceCapabilities {
        rsext4::DeviceCapabilities {
            read_only: false,
            flush: true,
            ..rsext4::DeviceCapabilities::default()
        }
    }

    fn flush(&mut self) -> rsext4::Ext4Result<()> {
        Ok(())
    }
}

impl rsext4::Clock for ControllableClockDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let (sec, nsec) = self.clock.get();
        Ok(Ext4Timestamp::new(sec, nsec))
    }
}

#[test]
fn test_same_second_read_deduplicates_atime_unless_behind_mtime_or_ctime() {
    let clock = std::rc::Rc::new(Cell::new((1_700_000_100, 100)));
    let device = ControllableClockDevice::new(100 * 1024 * 1024, std::rc::Rc::clone(&clock));
    let mut dev = Jbd2Dev::initial_jbd2dev(0, device, true);
    mkfs(&mut dev).expect("mkfs failed");
    let mut fs = Ext4FileSystem::mount(&mut dev).expect("mount failed");

    mkfile(&mut dev, &mut fs, "/same_sec", Some(b"hello"), None).expect("mkfile failed");
    let initial = get_file_inode(&mut fs, &mut dev, "/same_sec")
        .expect("lookup failed")
        .expect("missing file")
        .1;
    assert_eq!(
        initial.atime_ts(INODE_SIZE),
        Ext4Timestamp::new(1_700_000_100, 100)
    );

    // 1. Same-second read when atime >= mtime and atime >= ctime skips updating atime.
    clock.set((1_700_000_100, 500));
    let data = read_file(&mut dev, &mut fs, "/same_sec", MAXIMUM_READ_BYTES).expect("read failed");
    assert_eq!(data, b"hello");
    let after_same_sec_read = get_file_inode(&mut fs, &mut dev, "/same_sec")
        .expect("lookup failed")
        .expect("missing file")
        .1;
    assert_eq!(
        after_same_sec_read.atime_ts(INODE_SIZE),
        Ext4Timestamp::new(1_700_000_100, 100)
    );

    // 2. Same-second write advances mtime/ctime; subsequent read in the same second must advance atime.
    clock.set((1_700_000_100, 600));
    write_file(&mut dev, &mut fs, "/same_sec", 0, b"HELLO").expect("write failed");
    clock.set((1_700_000_100, 700));
    let data = read_file(&mut dev, &mut fs, "/same_sec", MAXIMUM_READ_BYTES).expect("read failed");
    assert_eq!(data, b"HELLO");
    let after_write_read = get_file_inode(&mut fs, &mut dev, "/same_sec")
        .expect("lookup failed")
        .expect("missing file")
        .1;
    assert_eq!(
        after_write_read.atime_ts(INODE_SIZE),
        Ext4Timestamp::new(1_700_000_100, 700)
    );

    // 3. Same-second chmod advances ctime only; subsequent read in the same second must advance atime.
    clock.set((1_700_000_100, 800));
    chmod(&mut dev, &mut fs, "/same_sec", 0o644).expect("chmod failed");
    clock.set((1_700_000_100, 900));
    let _ = read_file(&mut dev, &mut fs, "/same_sec", MAXIMUM_READ_BYTES).expect("read failed");
    let after_chmod_read = get_file_inode(&mut fs, &mut dev, "/same_sec")
        .expect("lookup failed")
        .expect("missing file")
        .1;
    assert_eq!(
        after_chmod_read.atime_ts(INODE_SIZE),
        Ext4Timestamp::new(1_700_000_100, 900)
    );

    // 4. Same-second utimens where mtime > atime >= ctime: only the mtime guard triggers update.
    clock.set((1_700_000_100, 100));
    utimens(
        &mut dev,
        &mut fs,
        "/same_sec",
        Ext4TimeSpec::Set(Ext4Timestamp::new(1_700_000_100, 400)),
        Ext4TimeSpec::Set(Ext4Timestamp::new(1_700_000_100, 950)),
    )
    .expect("utimens failed");
    clock.set((1_700_000_100, 950));
    let _ = read_file(&mut dev, &mut fs, "/same_sec", MAXIMUM_READ_BYTES).expect("read failed");
    let after_utimens_read = get_file_inode(&mut fs, &mut dev, "/same_sec")
        .expect("lookup failed")
        .expect("missing file")
        .1;
    assert_eq!(
        after_utimens_read.atime_ts(INODE_SIZE),
        Ext4Timestamp::new(1_700_000_100, 950)
    );
}
