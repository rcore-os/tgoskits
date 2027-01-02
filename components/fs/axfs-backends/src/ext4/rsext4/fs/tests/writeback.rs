//! Exercise the worker's real page-to-journal boundary without starting tasks.

use core::{cell::Cell, sync::atomic::AtomicBool};

use ax_fs_ng::{
    file::{CacheMappingEndpoint, CacheMappingEvent, CacheMappingResult, CachedFile},
    os::memory::test_support::with_test_page_provider,
};
use axfs_ng_vfs::{
    CachedWriteGuard, FileRangeOperation, Location, Mountpoint, NodePermission, PreallocationMode,
};

use super::*;

std::thread_local! {
    static FAIL_NEXT_WRITE: Cell<bool> = const { Cell::new(false) };
}

struct ContendedMapping(AtomicBool);

impl CacheMappingEndpoint for ContendedMapping {
    fn publish(&self, event: CacheMappingEvent) -> CacheMappingResult {
        match event {
            CacheMappingEvent::WritebackProtect(_) if self.0.load(Ordering::Acquire) => {
                CacheMappingResult::Busy
            }
            CacheMappingEvent::WritebackProtect(_) => CacheMappingResult::Protected,
            CacheMappingEvent::Evict(_) => CacheMappingResult::Retired,
        }
    }
}

struct WriteFaultGuard;

impl Drop for WriteFaultGuard {
    fn drop(&mut self) {
        FAIL_NEXT_WRITE.set(false);
    }
}

#[cfg(not(feature = "vfs"))]
struct FailOnceProtect(AtomicUsize);

#[cfg(not(feature = "vfs"))]
impl CacheMappingEndpoint for FailOnceProtect {
    fn publish(&self, event: CacheMappingEvent) -> CacheMappingResult {
        match event {
            CacheMappingEvent::WritebackProtect(_)
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                CacheMappingResult::Failed
            }
            CacheMappingEvent::WritebackProtect(_) => CacheMappingResult::Protected,
            CacheMappingEvent::Evict(_) => CacheMappingResult::Retired,
        }
    }
}

pub(super) fn observe_device_write() -> BlockResult {
    if FAIL_NEXT_WRITE.replace(false) {
        Err(BlockError::Io)
    } else {
        Ok(())
    }
}

#[test]
fn periodic_writeback_flushes_cached_overwrites_only_on_its_own_mount() {
    with_test_page_provider(true, |_| {
        let (first, _, first_file) = cached_background_test_file();
        let (second, _, second_file) = cached_background_test_file();
        first_file.write_at(b"first".as_slice(), 0).unwrap();
        second_file.write_at(b"other".as_slice(), 0).unwrap();
        // Leave only the data pages dirty for the mount-local worker.
        first.sync_to_disk().unwrap();
        second.sync_to_disk().unwrap();
        assert!(!first.lock().dirty);
        assert!(!second.lock().dirty);

        let endpoint = Arc::new(ContendedMapping(AtomicBool::new(true)));
        let endpoint_ref: Arc<dyn CacheMappingEndpoint> = endpoint.clone();
        first_file.install_mapping_endpoint(&endpoint_ref).unwrap();
        assert_eq!(first_file.sync(false), Err(VfsError::ResourceBusy));
        assert_eq!(first.periodic_writeback(), Ok(()));
        assert_backing_bytes(&first_file, b"start");
        assert_eq!(first_file.dirty_pages_in_range(0, 1).unwrap(), [0]);

        endpoint.0.store(false, Ordering::Release);
        first.periodic_writeback().unwrap();

        assert_backing_bytes(&first_file, b"first");
        assert_backing_bytes(&second_file, b"start");
        assert!(first_file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        assert_eq!(second_file.dirty_pages_in_range(0, 1).unwrap(), [0]);
        second.periodic_writeback().unwrap();
        assert_backing_bytes(&second_file, b"other");
    });
}

#[test]
fn periodic_writeback_finds_an_open_unlinked_cached_file() {
    with_test_page_provider(true, |_| {
        let (filesystem, file) = cached_test_file();
        filesystem
            .root_dir()
            .as_dir()
            .unwrap()
            .unlink("input", false)
            .unwrap();
        file.write_at(b"after".as_slice(), 0).unwrap();

        filesystem.periodic_writeback().unwrap();

        assert_backing_bytes(&file, b"after");
        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
    });
}

#[cfg(not(feature = "vfs"))]
#[test]
fn failed_final_mount_writeback_keeps_dirty_cache_for_retry() {
    with_test_page_provider(true, |_| {
        let (filesystem, vfs, file) = cached_background_test_file();
        let mount = file.location().mountpoint().clone();
        let entry = file.location().entry().downgrade();
        let backing = file.location().entry().as_file().unwrap().clone();
        file.write_at(b"final".as_slice(), 0).unwrap();
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);
        let identity = file.identity();
        let endpoint = Arc::new(FailOnceProtect(AtomicUsize::new(0)));
        let endpoint_ref: Arc<dyn CacheMappingEndpoint> = endpoint.clone();
        file.install_mapping_endpoint(&endpoint_ref).unwrap();
        drop(file);
        drop(mount);
        assert_eq!(endpoint.0.load(Ordering::Relaxed), 1);
        let retained = entry.upgrade().expect("dirty dentry owner was discarded");

        let new_mount = Mountpoint::new_root(&vfs);
        let reopened = CachedFile::get_or_create(Location::new(new_mount, retained)).unwrap();
        assert_eq!(reopened.identity(), identity);
        assert_eq!(reopened.dirty_pages_in_range(0, 1).unwrap(), [0]);

        filesystem
            .cache
            .writeback_filesystem(filesystem.id, CacheWriteback::Sync)
            .unwrap();
        assert!(reopened.dirty_pages_in_range(0, 1).unwrap().is_empty());
        filesystem.sync_to_disk().unwrap();
        let mut bytes = [0; 5];
        assert_eq!(backing.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"final");
        drop(reopened);
    });
}

#[test]
fn closing_cached_admission_blocks_mutations_but_still_allows_page_writeback() {
    with_test_page_provider(true, |_| {
        let (filesystem, file) = cached_test_file();
        file.set_len(3 * 4096).unwrap();
        file.write_at(b"final".as_slice(), 0).unwrap();
        filesystem.cached_writes.close_and_drain().unwrap();

        assert_eq!(
            file.write_at(b"wrong".as_slice(), 0),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(
            file.append(b"wrong".as_slice()),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(file.set_len(0), Err(VfsError::ResourceBusy));
        assert_eq!(file.mark_mmap_dirty_page(0), Err(VfsError::ResourceBusy));
        assert_eq!(
            file.write_at(&[0x55][..], 0),
            Err::<usize, _>(VfsError::ResourceBusy)
        );
        assert_eq!(
            file.preallocate(3 * 4096, 4096, PreallocationMode::ExtendSize),
            Err(VfsError::ResourceBusy)
        );
        for operation in [
            FileRangeOperation::Allocate(PreallocationMode::ExtendSize),
            FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
            FileRangeOperation::PunchHole,
            FileRangeOperation::CollapseRange,
            FileRangeOperation::InsertRange,
        ] {
            assert_eq!(
                file.operate_range(0, 4096, operation),
                Err(VfsError::ResourceBusy),
                "closed admission accepted {operation:?}"
            );
        }
        assert_eq!(file.len(), 3 * 4096);
        assert_eq!(file.location().len(), Ok(3 * 4096));

        filesystem
            .cache
            .writeback_filesystem(filesystem.id, CacheWriteback::Sync)
            .unwrap();
        filesystem.sync_to_disk().unwrap();
        assert_backing_bytes(&file, b"final");
        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        filesystem.cached_writes.reopen();
    });
}

#[test]
fn cached_write_drain_waits_for_every_guard_on_its_own_filesystem() {
    let (closing, _) = test_filesystem(false);
    let (other, _) = test_filesystem(false);
    let mut guards = [
        CachedWriteGuard::acquire(&closing).unwrap(),
        CachedWriteGuard::acquire(&closing).unwrap(),
    ]
    .into_iter();

    // Release just one owner per wake. Returning after the first wake would
    // race the final writeback pass against the remaining cached mutation.
    closing
        .cached_writes
        .close_and_drain_with(|| {
            assert_eq!(
                CachedWriteGuard::acquire(&closing).unwrap_err(),
                VfsError::ResourceBusy
            );
            let _independent = CachedWriteGuard::acquire(&other).unwrap();
            drop(guards.next().expect("waited after the last guard left"));
            Ok(())
        })
        .unwrap();
    assert!(guards.next().is_none(), "drain returned with a live guard");
    assert_eq!(
        CachedWriteGuard::acquire(&closing).unwrap_err(),
        VfsError::ResourceBusy
    );
}

#[test]
fn cached_write_guard_releases_admission_on_an_error_return() {
    let (filesystem, _) = test_filesystem(false);
    let acquire_then_fail = || -> VfsResult<()> {
        let _write = CachedWriteGuard::acquire(&filesystem)?;
        Err(VfsError::StorageFull)
    };
    assert_eq!(acquire_then_fail(), Err(VfsError::StorageFull));
    // No runtime exists for waiting in this fixture. A leaked permit would
    // fail the drain instead of reaching its quiescent state.
    filesystem.cached_writes.close_and_drain().unwrap();
    assert_eq!(
        CachedWriteGuard::acquire(&filesystem).unwrap_err(),
        VfsError::ResourceBusy
    );
}

#[test]
fn shutdown_waits_for_an_admitted_journal_flush_before_unmount() {
    use std::{sync::mpsc, thread, time::Duration};

    ax_block::os::task::install_test_runtime_ops();
    let (filesystem, root, _) = super::sync_policy::background_mount();
    root.create(
        "pending",
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
    .unwrap();
    let (entered, flushing) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let writer = filesystem.clone();
    let flush = thread::spawn(move || {
        let probe = super::namespace::watch_flush(move || {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        });
        writer.sync_to_disk().unwrap();
        probe.finish();
    });
    flushing.recv_timeout(Duration::from_secs(5)).unwrap();
    // The device cannot complete the outstanding flush until shutdown has
    // actually registered a waiter, with operation admission already closed.
    let closing = Arc::downgrade(&filesystem);
    filesystem.admission.on_drain_wait(move || {
        let closing = closing.upgrade().unwrap();
        assert!(!closing.lock().shutdown_attempted);
        assert!(matches!(
            closing.admit_operation(),
            Err(VfsError::ResourceBusy)
        ));
        release.send(()).unwrap();
    });
    filesystem.shutdown().unwrap();
    flush.join().unwrap();
    assert!(filesystem.lock().shutdown_attempted);
    assert_eq!(filesystem.sync_to_disk(), Err(VfsError::ResourceBusy));
}

#[test]
fn shutdown_flushes_cached_pages_before_closing_internal_inode_writes() {
    with_test_page_provider(true, |_| {
        let (backend, _) = test_filesystem(false);
        let (filesystem, vfs, file) = cache_on_filesystem(backend);
        file.write_at(b"early".as_slice(), 0).unwrap();
        let endpoint = Arc::new(ContendedMapping(AtomicBool::new(true)));
        let endpoint_ref: Arc<dyn CacheMappingEndpoint> = endpoint.clone();
        file.install_mapping_endpoint(&endpoint_ref).unwrap();

        // A failed final pass must retain dirty data and restore admission
        // before the caller can retry shutdown through the same VFS handle.
        assert_eq!(vfs.shutdown(), Err(VfsError::ResourceBusy));
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);
        assert_backing_bytes(&file, b"start");
        endpoint.0.store(false, Ordering::Release);
        file.write_at(b"final".as_slice(), 0).unwrap();
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);

        vfs.shutdown().unwrap();

        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        assert!(filesystem.lock().shutdown_attempted);
        let direct = file.location().entry().as_file().unwrap();
        assert_eq!(direct.append(b"wrong"), Err(VfsError::ResourceBusy));
        assert_eq!(direct.set_len(0), Err(VfsError::ResourceBusy));
        assert_eq!(
            file.write_at(b"wrong".as_slice(), 0),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(
            file.location()
                .entry()
                .as_file()
                .unwrap()
                .write_at(b"wrong", 0),
            Err(VfsError::ResourceBusy)
        );
    });
}

#[test]
fn synchronous_journal_abort_blocks_cached_overwrites() {
    with_test_page_provider(true, |_| {
        let (filesystem, file) = cached_test_file();
        assert_commit_failure_blocks_cached_writes(filesystem, file);
    });
}

#[test]
fn detached_journal_abort_blocks_cached_overwrites() {
    with_test_page_provider(true, |_| {
        let (mut filesystem, _) = test_filesystem(false);
        filesystem
            .lock()
            .ext4
            .enable_background_writeback()
            .unwrap();
        filesystem.writeback = Writeback::new(true);
        let (filesystem, _, file) = cache_on_filesystem(filesystem);
        assert_commit_failure_blocks_cached_writes(filesystem, file);
    });
}

fn assert_commit_failure_blocks_cached_writes(filesystem: Arc<Ext4Filesystem>, file: CachedFile) {
    let inode = InodeNumber::new(file.location().inode() as u32).unwrap();
    filesystem
        .lock()
        .ext4
        .update_inode_metadata(
            inode,
            rsext4::InodeMetadataUpdate {
                mtime: Some(rsext4::Ext4Timestamp::new(123, 0)),
                ..Default::default()
            },
        )
        .unwrap();
    let _fault = WriteFaultGuard;
    FAIL_NEXT_WRITE.set(true);

    assert_eq!(filesystem.sync_to_disk(), Err(VfsError::Io));

    assert!(
        !FAIL_NEXT_WRITE.get(),
        "sync did not reach the injected device write"
    );
    assert!(filesystem.lock().ext4.writeback_failure().is_some());
    assert_eq!(file.write_at(b"wrong".as_slice(), 0), Err(VfsError::Io));
    filesystem.cached_writes.reopen();
    assert_eq!(file.write_at(b"wrong".as_slice(), 0), Err(VfsError::Io));
}

fn cached_test_file() -> (Arc<Ext4Filesystem>, CachedFile) {
    let (filesystem, _) = test_filesystem(false);
    let (filesystem, _, file) = cache_on_filesystem(filesystem);
    (filesystem, file)
}

fn cached_background_test_file() -> (Arc<Ext4Filesystem>, Filesystem, CachedFile) {
    let (mut filesystem, _) = test_filesystem(false);
    filesystem
        .lock()
        .ext4
        .enable_background_writeback()
        .unwrap();
    filesystem.writeback = Writeback::new(true);
    let (filesystem, vfs, file) = cache_on_filesystem(filesystem);
    // Initial population can update metadata. Complete it and its commit
    // before testing the worker's cache-only dirty input.
    let mut initial = [0; 5];
    assert_eq!(file.read_at(&mut initial[..], 0), Ok(5));
    assert_eq!(&initial, b"start");
    filesystem.sync_to_disk().unwrap();
    assert!(!filesystem.lock().dirty);
    (filesystem, vfs, file)
}

fn cache_on_filesystem(
    filesystem: Ext4Filesystem,
) -> (Arc<Ext4Filesystem>, Filesystem, CachedFile) {
    let (filesystem, vfs) = publish_fixture(filesystem);
    let mount = Mountpoint::new_root(&vfs);
    let entry = filesystem
        .root_dir()
        .as_dir()
        .unwrap()
        .create(
            "input",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    entry.as_file().unwrap().write_at(b"start", 0).unwrap();
    filesystem.sync_to_disk().unwrap();
    filesystem.lock().dirty = false;
    let file = CachedFile::get_or_create(Location::new(mount, entry)).unwrap();
    (filesystem, vfs, file)
}

fn assert_backing_bytes(file: &CachedFile, expected: &[u8; 5]) {
    let mut bytes = [0; 5];
    assert_eq!(
        file.location()
            .entry()
            .as_file()
            .unwrap()
            .read_at(&mut bytes, 0),
        Ok(5)
    );
    assert_eq!(&bytes, expected);
}

#[test]
fn cached_overwrites_and_shared_faults_update_times_before_writeback() {
    use axfs_ng_vfs::{FileTime, MetadataUpdate};

    with_test_page_provider(true, |_| {
        let (_, file) = cached_test_file();
        let entry = file.location();
        let old = FileTime::new(-1, 123).unwrap();
        let reset = |mode| {
            entry
                .update_metadata(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(mode)),
                    mtime: Some(old),
                    ctime: Some(old),
                    ..Default::default()
                })
                .unwrap()
        };
        for (mode, expected) in [(0o644, 0o644), (0o6755, 0o755), (0o6644, 0o2644)] {
            reset(mode);
            assert_eq!(file.write_at(&b"dirty"[..], 0), Ok(5));
            let meta = entry.metadata().unwrap();
            assert_eq!(meta.mode.bits(), expected);
            assert!(meta.mtime > old && meta.mtime == meta.ctime);
        }
        reset(0o6644);
        assert_eq!(file.append(&b"x"[..]), Ok((1, 6)));
        assert_eq!(entry.metadata().unwrap().mode.bits(), 0o2644);
        file.writeback().unwrap();
        reset(0o6755);
        let _pin = file.pin_page_or_insert(0).unwrap();
        assert_eq!(entry.metadata().unwrap().mtime, old);
        file.mark_mmap_dirty_page(0).unwrap();
        let mapped = entry.metadata().unwrap();
        assert_eq!(mapped.mode.bits(), 0o6755);
        assert!(mapped.mtime > old && mapped.mtime == mapped.ctime);
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);
    });
}

#[test]
fn cached_writeback_preserves_later_chmod_and_times_on_disk() {
    use ax_fs_ng::file::{File, FileBackend, FileFlags};
    use axfs_ng_vfs::{FileTime, MetadataUpdate};

    with_test_page_provider(true, |_| {
        let (storage, flushes) = formatted_test_storage();
        let (mut fs, _) = mount_test_storage(storage.clone(), flushes, false);
        fs.lock().ext4.enable_background_writeback().unwrap();
        fs.writeback = Writeback::new(true);
        let (filesystem, _, cached) = cache_on_filesystem(fs);
        let file = File::new(FileBackend::Cached(cached.clone()), FileFlags::WRITE);
        assert_eq!(file.write(&b"dirty"[..]).unwrap(), 5);
        let atime = FileTime::from_secs(100);
        let mtime = FileTime::new(123, 456).unwrap();
        let ctime = FileTime::new(789, 123).unwrap();
        file.location()
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o4755)),
                atime: Some(atime),
                mtime: Some(mtime),
                ctime: Some(ctime),
                ..Default::default()
            })
            .unwrap();
        filesystem.periodic_writeback().unwrap();
        assert!(cached.dirty_pages_in_range(0, 1).unwrap().is_empty());
        file.sync(false).unwrap();
        drop(file);
        filesystem.sync_to_disk().unwrap();
        let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
        let (fresh, _) = mount_test_storage(snapshot, Arc::new(AtomicUsize::new(0)), false);
        let (_, vfs) = publish_fixture(fresh);
        let root = Mountpoint::new_root(&vfs).root_location();
        let persisted = root.lookup_no_follow("input").unwrap();
        let meta = persisted.metadata().unwrap();
        assert_eq!(meta.mode.bits(), 0o4755);
        assert_eq!((meta.atime, meta.mtime, meta.ctime), (atime, mtime, ctime));
        let mut bytes = [0; 5];
        assert_eq!(
            persisted.entry().as_file().unwrap().read_at(&mut bytes, 0),
            Ok(5)
        );
        assert_eq!(&bytes, b"dirty");
    });
}
