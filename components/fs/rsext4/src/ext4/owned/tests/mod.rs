//! Mounted-core fixtures shared by transactional boundary regressions.

use alloc::sync::Arc;
use core::ops::Range;
use std::sync::Mutex;

use super::*;
use crate::{DeviceCapabilities, DeviceGeometry, ForkBlockIo, NoopObserver, SectorId};

mod data_before_extent;
mod directory_read;
mod index_split;
mod inode_load;
#[cfg(feature = "USE_MULTILEVEL_CACHE")]
mod inode_writeback;
mod metadata;
mod namespace;
mod pending_shrink;
mod power_cut;
mod read;
mod split_faults;
mod split_power_loss;
mod write;

type TestMount = Ext4<MemoryDevice, MountedServices<(), NoopObserver>>;

const DEVICE_BYTES: usize = 24 * 1024 * 1024;

fn formatted_device() -> MemoryDevice {
    formatted_device_of(DEVICE_BYTES)
}

fn formatted_device_of(bytes: usize) -> MemoryDevice {
    let device = MemoryDevice {
        bytes: Arc::new(Mutex::new(alloc::vec![0; bytes])),
    };
    format(device, TestClock, MkfsOptions::default()).unwrap()
}

fn mounted_filesystem() -> TestMount {
    mounted_filesystem_of(DEVICE_BYTES)
}

fn mounted_filesystem_of(bytes: usize) -> TestMount {
    Ext4::mount(
        formatted_device_of(bytes),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap()
}

fn create_file(mount: &mut TestMount) -> InodeNumber {
    mount
        .create_regular_file(
            MutationContext::new(0, 0, 0, 0),
            mount.root_inode(),
            FileName::new(b"input").unwrap(),
            FilePermissions::new(0o600).unwrap(),
        )
        .unwrap()
        .number
}

#[derive(Clone)]
struct MemoryDevice {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl MemoryDevice {
    fn transfer_range(sector: SectorId, count: u32, bytes: usize) -> Ext4Result<Range<usize>> {
        let start = sector
            .as_usize()?
            .checked_mul(512)
            .ok_or_else(Ext4Error::overflow)?;
        let length = (count as usize)
            .checked_mul(512)
            .ok_or_else(Ext4Error::overflow)?;
        if length != bytes {
            return Err(Ext4Error::invalid_input());
        }
        let end = start.checked_add(length).ok_or_else(Ext4Error::overflow)?;
        Ok(start..end)
    }
}

impl BlockIo for MemoryDevice {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        read::observe_read()?;
        write::observe_read()?;
        directory_read::observe_read()?;
        inode_load::observe_read()?;
        #[cfg(feature = "USE_MULTILEVEL_CACHE")]
        inode_writeback::observe_read()?;
        let range = Self::transfer_range(sector, count, buffer.len())?;
        let bytes = self.bytes.lock().unwrap();
        buffer.copy_from_slice(bytes.get(range).ok_or_else(Ext4Error::invalid_input)?);
        Ok(())
    }

    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        namespace::observe_write(false)?;
        write::observe_write(buffer.len())?;
        pending_shrink::observe_write(sector, count)?;
        let range = Self::transfer_range(sector, count, buffer.len())?;
        self.bytes
            .lock()
            .unwrap()
            .get_mut(range)
            .ok_or_else(Ext4Error::invalid_input)?
            .copy_from_slice(buffer);
        power_cut::record_write(sector, buffer);
        namespace::observe_write(true)
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(512, self.bytes.lock().unwrap().len() as u64 / 512)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            flush: true,
            barrier: true,
            ..Default::default()
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        namespace::observe_flush()?;
        power_cut::record_flush();
        Ok(())
    }

    fn barrier(&mut self) -> Ext4Result<()> {
        namespace::observe_flush()
    }
}

impl ForkBlockIo for MemoryDevice {
    fn fork_io(&self) -> Ext4Result<Self> {
        directory_read::check_fork()?;
        Ok(self.clone())
    }
}

struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        namespace::observe_clock()?;
        Ok(pending_shrink::clock_time())
    }
}

#[test]
fn failed_growth_preflight_prevents_publication() {
    let mut session = Ext4Session::new(
        formatted_device(),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    let error = session
        .growth_capacity_if_supported(DEVICE_BYTES as u64 - 1)
        .unwrap_err();
    assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
    assert!(
        session
            .growth_capacity_if_supported(DEVICE_BYTES as u64)
            .is_err()
    );
    assert!(session.publish().is_err());
}

#[derive(Clone)]
struct WriteCountingDevice {
    inner: MemoryDevice,
    writes: Arc<core::sync::atomic::AtomicUsize>,
    flushes: Arc<core::sync::atomic::AtomicUsize>,
}

impl WriteCountingDevice {
    fn new(inner: MemoryDevice) -> Self {
        Self {
            inner,
            writes: Arc::new(core::sync::atomic::AtomicUsize::new(0)),
            flushes: Arc::new(core::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn counts(&self) -> (usize, usize) {
        use core::sync::atomic::Ordering;
        (
            self.writes.load(Ordering::Relaxed),
            self.flushes.load(Ordering::Relaxed),
        )
    }
}

impl BlockIo for WriteCountingDevice {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        self.inner.read(buffer, sector, count)
    }

    fn write(&mut self, _buffer: &[u8], _sector: SectorId, _count: u32) -> Ext4Result<()> {
        use core::sync::atomic::Ordering;
        self.writes.fetch_add(1, Ordering::Relaxed);
        Err(Ext4Error::read_only())
    }

    fn geometry(&self) -> DeviceGeometry {
        self.inner.geometry()
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.inner.capabilities()
    }

    fn flush(&mut self) -> Ext4Result<()> {
        use core::sync::atomic::Ordering;
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn barrier(&mut self) -> Ext4Result<()> {
        use core::sync::atomic::Ordering;
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn rewrite_superblock(
    device: &MemoryDevice,
    mutate: impl FnOnce(&mut crate::superblock::Ext4Superblock),
) {
    use crate::{
        config::{SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE},
        endian::DiskFormat,
        superblock::Ext4Superblock,
    };

    let mut bytes = device.bytes.lock().unwrap();
    let offset = SUPERBLOCK_OFFSET as usize;
    let slice = &mut bytes[offset..offset + SUPERBLOCK_SIZE];
    let mut sb = Ext4Superblock::from_disk_bytes(slice);
    mutate(&mut sb);
    sb.update_checksum();
    sb.to_disk_bytes(slice);
}

fn rewrite_journal_superblock(
    device: &MemoryDevice,
    journal_block: u64,
    mutate: impl FnOnce(&mut crate::jbd2::jbdstruct::JournalSuperBlock),
) {
    use crate::{
        checksum::jbd2_update_superblock_checksum, config::BLOCK_SIZE, endian::DiskFormat,
        jbd2::jbdstruct::JournalSuperBlock,
    };

    let mut bytes = device.bytes.lock().unwrap();
    let offset = journal_block as usize * BLOCK_SIZE;
    let slice = &mut bytes[offset..offset + BLOCK_SIZE];
    let mut jsb = JournalSuperBlock::from_disk_bytes(slice);
    mutate(&mut jsb);
    jbd2_update_superblock_checksum(&mut jsb);
    jsb.to_disk_bytes(slice);
}

#[test]
fn strict_read_only_rejects_dirty_volumes_without_writes_and_preserves_forensic_mount() {
    use crate::{error::ErrorContext, superblock::Ext4Superblock};

    let clean = formatted_device();
    let mut probe_mount = Ext4::mount(
        clean.clone(),
        MountServices::new(TestClock, (), NoopObserver),
        MountOptions::read_write(),
    )
    .unwrap();
    let journal_block = probe_mount
        .filesystem
        .journal_sb_block_start
        .expect("formatted test image has a journal")
        .raw();
    probe_mount.unmount().unwrap();

    // Clean volume mounts, reads, unmounts, and drops with zero writes/flushes.
    let counted = WriteCountingDevice::new(clean.clone());
    let mut fs = Ext4::mount_strict_read_only(
        counted.clone(),
        MountServices::new(TestClock, (), NoopObserver),
    )
    .expect("clean volume must mount strictly read-only");
    assert!(fs.inode(fs.root_inode()).unwrap().is_directory());
    fs.unmount().unwrap();
    drop(fs);
    assert_eq!(counted.counts(), (0, 0));

    let counted = WriteCountingDevice::new(clean.clone());
    let fs = Ext4::mount_strict_read_only(
        counted.clone(),
        MountServices::new(TestClock, (), NoopObserver),
    )
    .expect("clean volume must mount strictly read-only");
    drop(fs);
    assert_eq!(counted.counts(), (0, 0));

    // Each unsafe state must fail strict read-only before any write or flush,
    // while MountOptions::read_only_no_journal_replay retains forensic access.
    enum DirtyCase {
        ErrorState,
        UncleanState,
        RecoverFlag,
        LiveOrphan,
        JournalError,
        JournalStart,
    }
    let cases = [
        (DirtyCase::ErrorState, "mount:error_state"),
        (DirtyCase::UncleanState, "mount:unclean_state"),
        (DirtyCase::RecoverFlag, "mount:journal_recovery_required"),
        (DirtyCase::LiveOrphan, "mount:live_orphans"),
        (DirtyCase::JournalError, "mount:journal_error"),
        (DirtyCase::JournalStart, "mount:journal_recovery_required"),
    ];
    for (case, expected_op) in cases {
        let dirty = MemoryDevice {
            bytes: Arc::new(Mutex::new(clean.bytes.lock().unwrap().clone())),
        };
        match case {
            DirtyCase::ErrorState => rewrite_superblock(&dirty, |sb| {
                sb.s_state |= Ext4Superblock::EXT4_ERROR_FS;
            }),
            DirtyCase::UncleanState => rewrite_superblock(&dirty, |sb| {
                sb.s_state &= !Ext4Superblock::EXT4_VALID_FS;
            }),
            DirtyCase::RecoverFlag => rewrite_superblock(&dirty, |sb| {
                sb.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
            }),
            DirtyCase::LiveOrphan => rewrite_superblock(&dirty, |sb| {
                sb.s_last_orphan = 12;
            }),
            DirtyCase::JournalError => rewrite_journal_superblock(&dirty, journal_block, |jsb| {
                jsb.s_errno = 0xffff_fffb;
            }),
            DirtyCase::JournalStart => rewrite_journal_superblock(&dirty, journal_block, |jsb| {
                jsb.s_start = jsb.s_first;
            }),
        }

        let strict_dev = WriteCountingDevice::new(dirty.clone());
        let error = match Ext4::mount_strict_read_only(
            strict_dev.clone(),
            MountServices::new(TestClock, (), NoopObserver),
        ) {
            Ok(_) => panic!("strict read-only must reject {expected_op}"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
        assert_eq!(
            error.context(),
            Some(ErrorContext::Operation { op: expected_op })
        );
        assert_eq!(strict_dev.counts(), (0, 0));

        let forensic_dev = WriteCountingDevice::new(dirty);
        let forensic = Ext4::mount(
            forensic_dev.clone(),
            MountServices::new(TestClock, (), NoopObserver),
            MountOptions::read_only_no_journal_replay(),
        );
        if matches!(case, DirtyCase::LiveOrphan) {
            // Inode 12 is unallocated in a fresh image, so forensic mode proceeds past
            // strict header rejection and fails later during orphan-chain validation.
            let error = match forensic {
                Ok(_) => panic!("unallocated orphan inode should fail chain validation"),
                Err(error) => error,
            };
            assert_eq!(
                error.context(),
                Some(ErrorContext::Operation {
                    op: "orphan:empty_inode"
                })
            );
        } else {
            drop(forensic.expect("read_only_no_journal_replay must preserve forensic inspection"));
        }
        assert_eq!(forensic_dev.counts(), (0, 0));
    }
}
