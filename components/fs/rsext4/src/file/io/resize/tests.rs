//! Tests for a resize to the size a file already has.
//!
//! The filesystem has 1 KiB blocks in four allocation groups. A test that
//! needs a removal to restart installs a small journal, so that a removal
//! across several groups cannot fit one transaction but one group can.

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
};

use super::*;
use crate::{
    Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
    extents_tree::ExtentTree,
    jbd2::jbdstruct::{JBD2_BLOCKTYPE_SUPERBLOCK_V1, JournalSuperBlock},
    mkfs_with_options,
};

const BLOCK: usize = 1024;
const BLOCKS: usize = 30000;
/// The highest logical block an extent can map.
const LAST_LOGICAL: u64 = u32::MAX as u64 - 1;
/// The size whose last block is `LAST_LOGICAL`.
const LARGEST_SIZE: u64 = u32::MAX as u64 * BLOCK as u64;
/// A journal whose transactions hold five credits: one group's removal
/// (four credits) fits, two groups' (six credits) does not.
const FIVE_CREDIT_JOURNAL: u32 = 21;

struct MemoryDevice {
    bytes: Vec<u8>,
    /// Writes that still reach the device; `None` means no power cut is armed.
    writes_before_cut: Rc<Cell<Option<usize>>>,
}

impl BlockIo for MemoryDevice {
    fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        match self.writes_before_cut.get() {
            Some(0) => return Err(Ext4Error::io()),
            Some(left) => self.writes_before_cut.set(Some(left - 1)),
            None => {}
        }
        let start = sector.as_usize()? * BLOCK;
        self.bytes
            .get_mut(start..start + buffer.len())
            .ok_or_else(Ext4Error::io)?
            .copy_from_slice(buffer);
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
        let start = sector.as_usize()? * BLOCK;
        buffer.copy_from_slice(
            self.bytes
                .get(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?,
        );
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK as u32, (self.bytes.len() / BLOCK) as u64)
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

impl Clock for MemoryDevice {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_700_000_000, 0))
    }
}

/// The clock the journal stamps its commit records with. While `invalid`
/// is set it returns a time no commit record can hold, so a commit fails
/// before it writes anything and leaves the journal running.
struct CommitClock {
    invalid: Arc<AtomicBool>,
}

impl Clock for CommitClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        if self.invalid.load(Ordering::Relaxed) {
            Ok(Ext4Timestamp { sec: -1, nsec: 0 })
        } else {
            Ok(Ext4Timestamp::new(1_700_000_000, 0))
        }
    }
}

struct Mount {
    dev: Jbd2Dev<MemoryDevice>,
    fs: Ext4FileSystem,
    writes_before_cut: Rc<Cell<Option<usize>>>,
    invalid_commit_time: Arc<AtomicBool>,
}

fn mount() -> Mount {
    let writes_before_cut = Rc::new(Cell::new(None));
    let invalid_commit_time = Arc::new(AtomicBool::new(false));
    let mut dev = Jbd2Dev::with_clock(
        0,
        MemoryDevice {
            bytes: alloc::vec![0; BLOCKS * BLOCK],
            writes_before_cut: writes_before_cut.clone(),
        },
        CommitClock {
            invalid: invalid_commit_time.clone(),
        },
        true,
    );
    dev.set_filesystem_block_size(BLOCK).expect("block size");
    mkfs_with_options(
        &mut dev,
        MkfsOptions {
            block_size: BLOCK as u32,
            ..MkfsOptions::default()
        },
    )
    .expect("mkfs");
    let fs = Ext4FileSystem::mount(&mut dev).expect("mount");
    Mount {
        dev,
        fs,
        writes_before_cut,
        invalid_commit_time,
    }
}

impl Mount {
    /// Loses power: drops everything not yet on the device, then mounts what
    /// is there with a valid clock, replaying the journal and finishing its
    /// orphan records.
    fn power_loss(self) -> Self {
        let Self {
            dev,
            writes_before_cut,
            invalid_commit_time,
            ..
        } = self;
        writes_before_cut.set(None);
        invalid_commit_time.store(false, Ordering::Relaxed);
        let mut dev = Jbd2Dev::with_clock(
            0,
            dev.into_inner(),
            CommitClock {
                invalid: invalid_commit_time.clone(),
            },
            true,
        );
        dev.set_filesystem_block_size(BLOCK).expect("block size");
        let fs = Ext4FileSystem::mount(&mut dev).expect("remount");
        Self {
            dev,
            fs,
            writes_before_cut,
            invalid_commit_time,
        }
    }

    fn contents(&mut self, number: InodeNumber) -> Vec<u8> {
        let mut contents = alloc::vec![0xaa; self.size(number) as usize];
        let read = crate::file::read_inode_data_into(
            &mut self.dev,
            &mut self.fs,
            number,
            0,
            &mut contents,
        )
        .expect("read");
        assert_eq!(read, contents.len());
        contents
    }

    fn number(&mut self, path: &str) -> InodeNumber {
        crate::dir::get_inode_with_num(&mut self.fs, &mut self.dev, path)
            .expect("lookup")
            .expect("exists")
            .0
    }

    /// Creates an empty regular file, mapped by extents or by legacy pointers.
    fn file(&mut self, path: &str, legacy: bool) -> InodeNumber {
        crate::file::mkfile(&mut self.dev, &mut self.fs, path, None, None).expect("mkfile");
        let number = self.number(path);
        if legacy {
            self.fs
                .modify_inode(&mut self.dev, number, |inode| {
                    inode.i_flags &= !Ext4Inode::EXT4_EXTENTS_FL;
                    inode.i_block = [0; 15];
                })
                .expect("legacy inode");
        }
        number
    }

    /// Writes one block of data at `logical`, after filling every group
    /// before `group` so that the block lands in `group` or later.
    fn write(&mut self, number: InodeNumber, logical: u64, group: u32) {
        for earlier in 0..group as usize {
            let free = self.fs.group_descs[earlier].free_blocks_count();
            if free > 0 {
                self.fs
                    .alloc_blocks(&mut self.dev, free)
                    .expect("fill earlier group");
            }
        }
        crate::file::write_inode_data(
            &mut self.dev,
            &mut self.fs,
            number,
            logical * BLOCK as u64,
            &[0x5a; BLOCK],
        )
        .expect("write");
    }

    fn inode(&mut self, number: InodeNumber) -> Ext4Inode {
        self.fs
            .get_inode_by_num(&mut self.dev, number)
            .expect("inode")
    }

    fn size(&mut self, number: InodeNumber) -> u64 {
        self.inode(number).size()
    }

    fn set_size(&mut self, number: InodeNumber, size: u64) {
        self.fs
            .modify_inode(&mut self.dev, number, |inode| {
                inode.i_size_lo = size as u32;
                inode.i_size_high = (size >> 32) as u32;
            })
            .expect("set size");
    }

    /// Every mapped logical block, whatever the file size says.
    fn mapped(&mut self, number: InodeNumber) -> Vec<u64> {
        let mut inode = self.inode(number);
        if !inode.uses_extents() {
            return crate::indirect::resolve_all_legacy_inode_blocks(
                &self.fs,
                &mut self.dev,
                number,
                &inode,
            )
            .expect("resolve")
            .into_keys()
            .map(u64::from)
            .collect();
        }
        let mut tree = ExtentTree::with_filesystem(&mut inode, &self.fs, number);
        tree.all_extents(&mut self.dev)
            .expect("extents")
            .iter()
            .flat_map(|extent| {
                let start = u64::from(extent.ee_block);
                start..start + u64::from(extent.len())
            })
            .collect()
    }

    fn group_of(&mut self, number: InodeNumber, logical: u64) -> u32 {
        let mut inode = self.inode(number);
        let physical = crate::loopfile::resolve_inode_block(
            &self.fs,
            &mut self.dev,
            number,
            &mut inode,
            logical as u32,
        )
        .expect("resolve")
        .expect("mapped");
        self.fs
            .block_allocator
            .global_to_group(physical)
            .expect("group")
            .0
            .raw()
    }

    fn pending(&mut self, number: InodeNumber) -> bool {
        self.fs.pending_shrinks.contains(&number)
    }

    fn orphaned(&mut self, number: InodeNumber) -> bool {
        self.fs
            .orphan_contains(&mut self.dev, number)
            .expect("orphan chain")
    }

    /// Checkpoints the journal and installs one of `maxlen` blocks in its place.
    fn install_journal(&mut self, maxlen: u32, credits: usize) {
        self.fs.sync_filesystem(&mut self.dev).expect("sync");
        self.dev.flush().expect("flush");
        let start = self.fs.journal_sb_block_start.expect("journal");
        let mut journal = JournalSuperBlock::default();
        journal.s_header.h_blocktype = JBD2_BLOCKTYPE_SUPERBLOCK_V1;
        journal.s_blocksize = BLOCK as u32;
        journal.s_maxlen = maxlen;
        journal.s_first = 1;
        journal.s_sequence = 1;
        self.dev
            .set_journal_superblock(journal, start)
            .expect("install journal");
        assert_eq!(
            self.dev.transaction_credit_limit().unwrap(),
            Some(credits),
            "journal capacity"
        );
    }

    fn truncate(&mut self, number: InodeNumber, size: u64) -> Ext4Result<()> {
        truncate_inode(&mut self.dev, &mut self.fs, number, size)
    }
}

/// A file of four mapped blocks and `size` bytes.
fn hidden_blocks(m: &mut Mount, legacy: bool, size: u64) -> InodeNumber {
    let file = m.file("/file", legacy);
    for logical in 0..4 {
        m.write(file, logical, 0);
    }
    m.set_size(file, size);
    assert_eq!(m.mapped(file), [0, 1, 2, 3]);
    file
}

fn set_times(m: &mut Mount, number: InodeNumber, seconds: u32) {
    m.fs.modify_inode(&mut m.dev, number, |inode| {
        inode.i_mtime = seconds;
        inode.i_ctime = seconds;
    })
    .expect("set times");
}

#[test]
fn a_user_resize_to_the_same_size_removes_blocks_past_it() {
    for legacy in [false, true] {
        for (size, kept) in [(0, 0), (1, 1), (BLOCK as u64, 1), (1500, 2), (3073, 4)] {
            let mut m = mount();
            let file = hidden_blocks(&mut m, legacy, size);
            set_times(&mut m, file, 7);
            let contents = m.contents(file);
            let kept: Vec<u64> = (0..kept).collect();
            m.truncate(file, size).expect("same size");
            assert_eq!(m.mapped(file), kept, "legacy {legacy} size {size}");
            assert_eq!(m.size(file), size);
            assert!(m.contents(file) == contents);
            assert!(!m.pending(file));
            assert!(!m.orphaned(file));
            let inode = m.inode(file);
            let time = if kept.len() == 4 { 7 } else { 1_700_000_000 };
            assert_eq!((inode.i_mtime, inode.i_ctime), (time, time));
        }
    }
}

#[test]
fn a_user_resize_to_the_same_size_writes_nothing_without_blocks_past_it() {
    for legacy in [false, true] {
        let mut m = mount();
        let file = m.file("/file", legacy);
        // The legacy file has an indirect block that the end cuts in two, and
        // both files have a hole before the end.
        for logical in [0, 1, 20, 300] {
            m.write(file, logical, 0);
        }
        set_times(&mut m, file, 7);
        for size in [300 * BLOCK as u64 + 1, 301 * BLOCK as u64, LARGEST_SIZE] {
            m.set_size(file, size);
            m.fs.sync_filesystem(&mut m.dev).expect("sync");
            m.invalid_commit_time.store(true, Ordering::Relaxed);
            m.truncate(file, size).expect("same size");
            m.fs.sync_filesystem(&mut m.dev)
                .expect("no transaction to commit");
            m.invalid_commit_time.store(false, Ordering::Relaxed);
            let inode = m.inode(file);
            assert_eq!((inode.i_mtime, inode.i_ctime), (7, 7));
            assert_eq!(m.mapped(file), [0, 1, 20, 300]);
        }
    }
}

#[test]
fn a_user_resize_to_a_size_no_block_number_reaches_succeeds() {
    for legacy in [false, true] {
        let mut m = mount();
        let file = hidden_blocks(&mut m, legacy, LARGEST_SIZE + BLOCK as u64 + 1);
        let size = m.size(file);
        m.truncate(file, size).expect("same size");
    }
}

#[test]
fn a_user_resize_to_the_same_size_frees_the_last_logical_block() {
    let mut m = mount();
    let file = m.file("/file", false);
    m.write(file, 0, 0);
    m.write(file, LAST_LOGICAL, 0);
    m.set_size(file, LARGEST_SIZE - BLOCK as u64);
    m.truncate(file, LARGEST_SIZE - BLOCK as u64)
        .expect("same size");
    assert_eq!(m.mapped(file), [0]);
}

#[test]
fn a_user_resize_to_the_same_size_frees_empty_indirect_blocks_past_it() {
    let mut m = mount();
    let file = m.file("/legacy", true);
    m.write(file, 0, 0);
    let free = m.fs.superblock.free_blocks_count();
    m.write(file, 12 + 256 + 5, 0);
    m.set_size(file, BLOCK as u64);
    m.truncate(file, BLOCK as u64).expect("same size");
    assert_eq!(m.mapped(file), [0]);
    assert_eq!(m.fs.superblock.free_blocks_count(), free);
    assert_eq!(m.inode(file).i_block[13], 0);
}

/// The size hides no data block here, only a pointer block that maps nothing.
#[test]
fn a_user_resize_to_the_same_size_frees_a_lone_empty_indirect_block() {
    let mut m = mount();
    let file = m.file("/legacy", true);
    m.write(file, 0, 0);
    let free = m.fs.superblock.free_blocks_count();
    let sectors = m.inode(file).i_blocks_lo;
    let block = m.fs.alloc_block(&mut m.dev).expect("allocate");
    m.dev
        .write_blocks(&[0; BLOCK], block, 1, true)
        .expect("empty pointer block");
    m.fs.modify_inode(&mut m.dev, file, |inode| {
        inode.i_block[12] = block.to_u32().expect("block number");
        inode.i_blocks_lo += (BLOCK / 512) as u32;
    })
    .expect("map pointer block");
    set_times(&mut m, file, 7);
    assert_eq!(m.mapped(file), [0]);
    assert_eq!(m.fs.superblock.free_blocks_count(), free - 1);
    m.truncate(file, BLOCK as u64).expect("same size");
    assert_eq!(m.mapped(file), [0]);
    assert_eq!(m.fs.superblock.free_blocks_count(), free);
    let inode = m.inode(file);
    assert_eq!(inode.i_block[12], 0);
    assert_eq!(inode.i_blocks_lo, sectors);
    assert_eq!(
        (inode.i_mtime, inode.i_ctime),
        (1_700_000_000, 1_700_000_000)
    );
}

#[test]
fn a_restarted_resize_to_the_same_size_finishes() {
    for legacy in [false, true] {
        let mut m = mount();
        let file = m.file("/file", legacy);
        m.write(file, 0, 0);
        let first = m.group_of(file, 0);
        m.write(file, 1, first + 1);
        m.write(file, 2, first + 2);
        m.set_size(file, 900);
        set_times(&mut m, file, 7);
        let free = m.fs.superblock.free_blocks_count();
        m.install_journal(FIVE_CREDIT_JOURNAL, 5);
        m.truncate(file, 900).expect("same size");
        assert_eq!(m.mapped(file), [0]);
        assert_eq!(m.fs.superblock.free_blocks_count(), free + 2);
        assert!(m.contents(file) == [0x5a; 900]);
        assert!(!m.pending(file));
        assert!(!m.orphaned(file));
        let inode = m.inode(file);
        assert_eq!(
            (inode.i_mtime, inode.i_ctime),
            (1_700_000_000, 1_700_000_000)
        );
    }
}

#[test]
fn an_uncommitted_resize_to_the_same_size_loses_no_data() {
    for legacy in [false, true] {
        let mut m = mount();
        let file = hidden_blocks(&mut m, legacy, 1500);
        m.fs.sync_filesystem(&mut m.dev).expect("sync");
        m.truncate(file, 1500).expect("same size");
        let mut m = m.power_loss();
        let file = m.number("/file");
        assert!(m.contents(file) == [0x5a; 1500]);
        assert_eq!(m.mapped(file), [0, 1, 2, 3]);
        m.truncate(file, 1500).expect("retry");
        m.fs.sync_filesystem(&mut m.dev).expect("sync");
        let mut m = m.power_loss();
        assert!(m.contents(file) == [0x5a; 1500]);
        assert_eq!(m.mapped(file), [0, 1]);
    }
}

/// Cuts power after every write of a removal that takes several transactions.
#[test]
fn a_restarted_resize_to_the_same_size_survives_a_power_cut_at_every_write() {
    for legacy in [false, true] {
        let mut partial = 0;
        for cut in 0.. {
            let mut m = mount();
            let file = m.file("/file", legacy);
            m.write(file, 0, 0);
            let first = m.group_of(file, 0);
            m.write(file, 1, first + 1);
            m.write(file, 2, first + 2);
            m.set_size(file, 900);
            let free = m.fs.superblock.free_blocks_count();
            m.install_journal(FIVE_CREDIT_JOURNAL, 5);
            m.writes_before_cut.set(Some(cut));
            let done = m.truncate(file, 900).is_ok();
            // Any other failure would repeat at every later cut, without end.
            assert!(
                done || m.writes_before_cut.get() == Some(0),
                "cut {cut}: the truncate failed before the power cut"
            );
            let mut m = m.power_loss();
            assert!(m.contents(file) == [0x5a; 900]);
            let mapped = m.mapped(file);
            assert_eq!(mapped[0], 0);
            let freed = 3 - mapped.len() as u64;
            assert_eq!(m.fs.superblock.free_blocks_count(), free + freed);
            partial += u32::from(freed == 1);
            m.truncate(file, 900).expect("retry");
            assert_eq!(m.mapped(file), [0]);
            assert_eq!(m.fs.superblock.free_blocks_count(), free + 2);
            if done {
                break;
            }
        }
        assert!(partial > 0, "no cut fell between two transactions");
    }
}

#[test]
fn a_resize_to_the_same_size_clears_set_user_id_when_it_frees_blocks() {
    for (size, cleared) in [(1500, true), (3073, false)] {
        let mut m = mount();
        let file = hidden_blocks(&mut m, false, size);
        m.fs.modify_inode(&mut m.dev, file, |inode| inode.i_mode |= 0o6111)
            .expect("set mode");
        m.truncate(file, size).expect("same size");
        let left = m.inode(file).i_mode & 0o6000;
        assert_eq!(left, if cleared { 0 } else { 0o6000 });
    }
}

#[test]
fn a_resize_to_the_same_size_refuses_extents_without_the_feature() {
    let mut m = mount();
    let file = m.file("/file", false);
    // The fourth extent lies where a legacy inode keeps its pointer blocks.
    for logical in [0, 2, 4, LAST_LOGICAL] {
        m.write(file, logical, 0);
    }
    m.set_size(file, 900);
    m.fs.superblock.s_feature_incompat &=
        !crate::superblock::Ext4Superblock::EXT4_FEATURE_INCOMPAT_EXTENTS;
    let error = m.truncate(file, 900).unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::Unsupported);
    assert_eq!(
        error.context(),
        Some(crate::error::ErrorContext::Operation {
            op: "indirect:truncate_format"
        })
    );
}

#[test]
fn growth_after_a_resize_to_the_same_size_shows_no_old_bytes() {
    let mut m = mount();
    let file = hidden_blocks(&mut m, false, 1500);
    m.truncate(file, 1500).expect("same size");
    m.truncate(file, 4 * BLOCK as u64).expect("grow");
    let mut wanted = alloc::vec![0; 4 * BLOCK];
    wanted[..1500].fill(0x5a);
    assert!(m.contents(file) == wanted);
}
