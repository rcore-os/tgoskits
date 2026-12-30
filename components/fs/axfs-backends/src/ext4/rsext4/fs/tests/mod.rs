use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;

use ax_block::{BlockError, BlockResult};
use axfs_ng_vfs::{CreateAttr, CreateSpec};
use rsext4::{
    EXT4_SUPER_MAGIC, MkfsOptions, SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE, endian::DiskFormat,
    superblock::Ext4Superblock,
};

use super::*;

mod inode_io;
mod inode_load;
mod inode_writeback;
mod lifetime;
mod metadata;
mod namespace;
mod persistence;
mod read;
#[cfg(all(feature = "memory", feature = "vfs"))]
mod resident_create;
mod sync_policy;
mod write;
mod writeback;

const TEST_DEVICE_BYTES: usize = 24 * 1024 * 1024;
const TEST_SECTOR_BYTES: usize = 512;

#[derive(Clone)]
struct SharedMemoryDevice {
    storage: Arc<StdMutex<Vec<u8>>>,
    read_only: bool,
    flushes: Arc<AtomicUsize>,
}

impl FsBlockDevice for SharedMemoryDevice {
    fn fork_io(&self) -> BlockResult<Box<dyn FsBlockDevice>> {
        inode_load::observe_fork();
        inode_writeback::check_device_fork()?;
        read::check_device_fork()?;
        write::check_device_fork()?;
        Ok(Box::new(self.clone()))
    }

    fn name(&self) -> &str {
        "ext4-readonly-lifecycle-test"
    }

    fn num_blocks(&self) -> u64 {
        (self.storage.lock().unwrap().len() / TEST_SECTOR_BYTES) as u64
    }

    fn block_size(&self) -> usize {
        TEST_SECTOR_BYTES
    }

    fn physical_block_size(&self) -> usize {
        TEST_SECTOR_BYTES
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn supports_flush(&self) -> bool {
        true
    }

    fn supports_fua(&self) -> bool {
        false
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
        inode_load::observe_read()?;
        inode_writeback::observe_device_read()?;
        read::observe_device_read(block_id, buf.len())?;
        write::observe_device_read(block_id, buf.len())?;
        let start = usize::try_from(block_id)
            .map_err(|_| BlockError::InvalidRequest)?
            .checked_mul(TEST_SECTOR_BYTES)
            .ok_or(BlockError::InvalidRequest)?;
        let end = start
            .checked_add(buf.len())
            .ok_or(BlockError::InvalidRequest)?;
        let storage = self.storage.lock().unwrap();
        let source = storage.get(start..end).ok_or(BlockError::InvalidRequest)?;
        buf.copy_from_slice(source);
        Ok(())
    }

    fn write_block(&mut self, block_id: u64, buf: &[u8]) -> BlockResult {
        if self.read_only {
            return Err(BlockError::Io);
        }
        namespace::observe_create_device_write(block_id, buf.len())?;
        writeback::observe_device_write()?;
        write::observe_device_write(block_id, buf.len())?;
        let start = usize::try_from(block_id)
            .map_err(|_| BlockError::InvalidRequest)?
            .checked_mul(TEST_SECTOR_BYTES)
            .ok_or(BlockError::InvalidRequest)?;
        let end = start
            .checked_add(buf.len())
            .ok_or(BlockError::InvalidRequest)?;
        let mut storage = self.storage.lock().unwrap();
        let target = storage
            .get_mut(start..end)
            .ok_or(BlockError::InvalidRequest)?;
        target.copy_from_slice(buf);
        Ok(())
    }

    fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
        Err(BlockError::Unsupported)
    }

    fn flush(&mut self) -> BlockResult {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        namespace::observe_device_flush()?;
        Ok(())
    }
}

pub(super) fn observe_ext4_lock_attempt() {
    metadata::inspect_ext4_lock();
    inode_io::inspect_ext4_lock();
}

pub(super) fn observe_create_pin() -> rsext4::Ext4Result<()> {
    namespace::observe_create_pin()
}

fn formatted_test_storage() -> (Arc<StdMutex<Vec<u8>>>, Arc<AtomicUsize>) {
    let storage = Arc::new(StdMutex::new(alloc::vec![0; TEST_DEVICE_BYTES]));
    let flushes = Arc::new(AtomicUsize::new(0));
    let blocks = (TEST_DEVICE_BYTES / TEST_SECTOR_BYTES) as u64;
    let format_device = SharedMemoryDevice {
        storage: Arc::clone(&storage),
        read_only: false,
        flushes: Arc::clone(&flushes),
    };
    let disk = Ext4Disk::new(
        Box::new(format_device),
        BlockRegion::from_num_blocks(blocks),
    )
    .expect("valid format-device geometry");
    rsext4::format(disk, Ext4Clock, MkfsOptions::default()).expect("format test image");

    (storage, flushes)
}

fn test_filesystem(readonly_fallback: bool) -> (Ext4Filesystem, Arc<AtomicUsize>) {
    let (storage, flushes) = formatted_test_storage();

    if readonly_fallback {
        let mut storage = storage.lock().unwrap();
        let superblock_offset = usize::try_from(SUPERBLOCK_OFFSET).unwrap();
        let superblock_bytes = &mut storage[superblock_offset..superblock_offset + SUPERBLOCK_SIZE];
        let mut superblock = Ext4Superblock::from_disk_bytes(superblock_bytes);
        assert_eq!(superblock.s_magic, EXT4_SUPER_MAGIC);
        superblock.s_state |= Ext4Superblock::EXT4_ERROR_FS;
        superblock.update_checksum();
        superblock.to_disk_bytes(superblock_bytes);
    }

    mount_test_storage(storage, flushes, readonly_fallback)
}

fn mount_test_storage(
    storage: Arc<StdMutex<Vec<u8>>>,
    flushes: Arc<AtomicUsize>,
    readonly_fallback: bool,
) -> (Ext4Filesystem, Arc<AtomicUsize>) {
    let blocks = (TEST_DEVICE_BYTES / TEST_SECTOR_BYTES) as u64;

    let mount_device = SharedMemoryDevice {
        storage,
        read_only: readonly_fallback,
        flushes: Arc::clone(&flushes),
    };
    let disk = Ext4Disk::new(Box::new(mount_device), BlockRegion::from_num_blocks(blocks))
        .expect("valid mount-device geometry");
    let services = MountServices::new(Ext4Clock, Ext4Entropy, Ext4Observer)
        .with_mmp(Ext4Delay, MmpIdentity::default());
    let ext4 = rsext4::Ext4::mount_with_readonly_fallback(disk, services)
        .expect("mount error-state image read-only");
    assert_eq!(ext4.options().readonly, readonly_fallback);

    (
        Ext4Filesystem {
            domain: ax_fs_ng::filesystem_domain().clone(),
            id: FilesystemId::allocate(ax_fs_ng::filesystem_domain()),
            cache: ax_fs_ng::block_filesystem::page_cache_host(),
            self_ref: Weak::new(),
            inode_metadata: ext4.inode_metadata_reader(),
            lifecycle: Mutex::new(()),
            inner: Mutex::new(Ext4State {
                ext4,
                lifetimes: InodeLifetimeTracker::default(),
                shutdown_attempted: false,
                dirty: false,
                staging: false,
            }),
            mmp_worker: MountWorker::disabled(),
            writeback: Writeback::new(false),
            inode_access: Mutex::new(BTreeMap::new()),
            namespace: Namespace::new(),
            admission: Admission::new(),
            cached_writes: Admission::new(),
            root_dir: Mutex::new(None),
            mount_lease: Mutex::new(Weak::new()),
            permissions: None,
        },
        flushes,
    )
}

// Host fixtures assemble a backend without workers. Reserve the published
// identity before moving that backend behind its final Arc.
fn publish_fixture(backend: Ext4Filesystem) -> (Arc<Ext4Filesystem>, Filesystem) {
    publish_fixture_in(backend, &VfsDomain::new())
}

fn publish_fixture_in(
    mut backend: Ext4Filesystem,
    domain: &Arc<VfsDomain>,
) -> (Arc<Ext4Filesystem>, Filesystem) {
    let mut retained = None;
    let vfs = Filesystem::try_new_with(domain, |id| {
        backend.domain = domain.clone();
        backend.id = id;
        let backend = Arc::new_cyclic(|weak| {
            backend.self_ref = weak.clone();
            backend
        });
        retained = Some(backend.clone());
        Ok(backend)
    })
    .unwrap();
    (retained.unwrap(), vfs)
}

#[test]
fn zero_link_reap_claim_is_unique_and_retryable() {
    let inode = InodeNumber::new(42).unwrap();
    let mut tracker = InodeLifetimeTracker::default();
    tracker.inc_ref(inode);
    tracker.inc_ref(inode);

    assert_eq!(tracker.publish_zero_link(inode), None);
    assert_eq!(tracker.release_ref(inode), None);
    let claim = tracker
        .release_ref(inode)
        .expect("last ref must claim reap");
    assert_eq!(tracker.claim_if_ready(inode), None);

    tracker.finish_reap(claim, false);
    let retry = tracker
        .claim_pending_reap()
        .expect("failed reap must remain retryable");
    tracker.finish_reap(retry, true);
    assert!(!tracker.has_pending_reaps());
}

#[test]
fn mmp_identity_uses_the_device_name_and_region() {
    let whole_device = mmp_identity_for_region("nvme0n1", BlockRegion::new(0, 1024));
    let partition = mmp_identity_for_region("nvme0n1", BlockRegion::new(2048, 1024));

    assert_eq!(whole_device, MmpIdentity::from_names(&[], b"nvme0n1@0"));
    assert_eq!(partition, MmpIdentity::from_names(&[], b"nvme0n1@800"));
    assert_ne!(whole_device, partition);
}

#[test]
fn readonly_sync_preserves_the_core_device_flush_boundary() {
    let (filesystem, flushes) = test_filesystem(true);
    let before = flushes.load(Ordering::Relaxed);

    filesystem.sync_to_disk().expect("sync read-only mount");

    assert_eq!(flushes.load(Ordering::Relaxed), before + 1);
}

#[test]
fn readonly_shutdown_finishes_the_core_mount_lifecycle() {
    let (filesystem, _) = test_filesystem(true);

    filesystem
        .shutdown_filesystem()
        .expect("shutdown read-only mount");
    assert_eq!(filesystem.remount_read_write(), Err(VfsError::ResourceBusy));

    let mut state = filesystem.lock();
    let options = state.ext4.options();
    let error = state
        .ext4
        .remount(options)
        .expect_err("an unmounted core cannot be remounted in place");
    assert_eq!(error.kind(), rsext4::Ext4ErrorKind::Busy);
    assert_eq!(
        error.context(),
        Some(rsext4::ErrorContext::Operation {
            op: "remount:unmounted"
        })
    );
}

#[test]
fn readonly_query_tracks_core_remount_state() {
    let (filesystem, _) = test_filesystem(false);
    assert!(!filesystem.is_readonly());

    let mut state = filesystem.lock();
    let mut options = state.ext4.options();
    options.readonly = true;
    state.ext4.remount(options).expect("remount read-only");
    drop(state);

    assert!(filesystem.is_readonly());
}

#[test]
fn final_root_reference_releases_the_backing_device() {
    let (storage, flushes) = formatted_test_storage();
    let backing = Arc::downgrade(&storage);
    let device = SharedMemoryDevice {
        storage,
        read_only: false,
        flushes,
    };
    let filesystem = crate::ext4::mount_test_volume(
        Box::new(device),
        BlockRegion::from_num_blocks((TEST_DEVICE_BYTES / TEST_SECTOR_BYTES) as u64),
        false,
        None,
    )
    .expect("mount the formatted device");
    let root = filesystem.root_dir();

    drop(filesystem);
    root.metadata()
        .expect("the root keeps its filesystem usable");
    assert!(backing.upgrade().is_some());

    drop(root);
    assert!(
        backing.upgrade().is_none(),
        "the final filesystem reference must release its backing device"
    );
}

#[test]
fn root_preparation_grows_and_persists_the_available_extent() {
    use ax_fs_ng::block_filesystem::BlockFilesystemGrower;

    use crate::ext4::{Ext4Backend, prepare_root_growth};

    let (storage, flushes) = formatted_test_storage();
    // Extend the existing block group without requiring a second group.
    let target = TEST_DEVICE_BYTES + 8 * rsext4::BLOCK_SIZE;
    storage.lock().unwrap().resize(target, 0);
    let device = SharedMemoryDevice {
        storage,
        flushes,
        read_only: false,
    };
    let region = BlockRegion::from_num_blocks(device.num_blocks());
    let prepared = Ext4Backend
        .prepare(Box::new(device.clone()), region)
        .unwrap();
    let fs = prepared
        .into_filesystem(
            ax_fs_ng::filesystem_domain(),
            ax_fs_ng::block_filesystem::page_cache_host(),
        )
        .unwrap();
    let stats = fs.stat().unwrap();
    assert_eq!(stats.blocks * u64::from(stats.block_size), target as u64);
    fs.shutdown().unwrap();
    drop(fs);

    // Reopen without executing the growth policy a second time.
    let reopened = prepare_root_growth(Box::new(device), region).unwrap();
    assert_eq!(reopened.statfs().total_blocks, stats.blocks);
    reopened.publish().unwrap().unmount().unwrap();
}

#[derive(Clone)]
struct WriteCountingFsDevice {
    inner: SharedMemoryDevice,
    writes: Arc<AtomicUsize>,
    fua_writes: Arc<AtomicUsize>,
    flushes: Arc<AtomicUsize>,
}

impl WriteCountingFsDevice {
    fn new(inner: SharedMemoryDevice) -> Self {
        Self {
            inner,
            writes: Arc::new(AtomicUsize::new(0)),
            fua_writes: Arc::new(AtomicUsize::new(0)),
            flushes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.writes.load(Ordering::Relaxed),
            self.fua_writes.load(Ordering::Relaxed),
            self.flushes.load(Ordering::Relaxed),
        )
    }
}

impl FsBlockDevice for WriteCountingFsDevice {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn num_blocks(&self) -> u64 {
        self.inner.num_blocks()
    }

    fn block_size(&self) -> usize {
        self.inner.block_size()
    }

    fn physical_block_size(&self) -> usize {
        self.inner.physical_block_size()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn supports_flush(&self) -> bool {
        self.inner.supports_flush()
    }

    fn supports_fua(&self) -> bool {
        self.inner.supports_fua()
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
        self.inner.read_block(block_id, buf)
    }

    fn write_block(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Err(BlockError::Io)
    }

    fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
        self.fua_writes.fetch_add(1, Ordering::Relaxed);
        Err(BlockError::Io)
    }

    fn flush(&mut self) -> BlockResult {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[test]
fn strict_read_only_mount_issues_no_writes_or_flushes_including_on_drop() {
    let (storage, flushes) = formatted_test_storage();
    let blocks = (TEST_DEVICE_BYTES / TEST_SECTOR_BYTES) as u64;
    let region = BlockRegion::from_num_blocks(blocks);
    let device = WriteCountingFsDevice::new(SharedMemoryDevice {
        storage: Arc::clone(&storage),
        read_only: false,
        flushes: Arc::clone(&flushes),
    });
    let filesystem = Ext4Filesystem::new_strict_read_only(
        Box::new(device.clone()),
        region,
        None,
        ax_fs_ng::filesystem_domain(),
        ax_fs_ng::block_filesystem::page_cache_host(),
    )
    .expect("clean volume must mount strictly read-only");
    assert!(filesystem.is_readonly());
    assert!(filesystem.root_dir().metadata().is_ok());
    drop(filesystem);
    assert_eq!(device.counts(), (0, 0, 0));

    {
        let mut storage = storage.lock().unwrap();
        let offset = usize::try_from(SUPERBLOCK_OFFSET).unwrap();
        let slice = &mut storage[offset..offset + SUPERBLOCK_SIZE];
        let mut sb = Ext4Superblock::from_disk_bytes(slice);
        sb.s_state |= Ext4Superblock::EXT4_ERROR_FS;
        sb.update_checksum();
        sb.to_disk_bytes(slice);
    }
    let dirty_device = WriteCountingFsDevice::new(SharedMemoryDevice {
        storage,
        read_only: false,
        flushes,
    });
    let error = Ext4Filesystem::new_strict_read_only(
        Box::new(dirty_device.clone()),
        region,
        None,
        ax_fs_ng::filesystem_domain(),
        ax_fs_ng::block_filesystem::page_cache_host(),
    )
    .map(|_| ())
    .expect_err("error-state volume must fail strict read-only mount");
    assert_eq!(error, VfsError::FilesystemCorrupted);
    assert_eq!(dirty_device.counts(), (0, 0, 0));
}
