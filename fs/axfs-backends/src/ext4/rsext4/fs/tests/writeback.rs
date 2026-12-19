//! Exercise the worker's real page-to-journal boundary without starting tasks.

use core::{cell::Cell, sync::atomic::AtomicBool, time::Duration};

use ax_fs_ng::{
    file::{
        CacheMappingEndpoint, CacheMappingEvent, CacheMappingResult, CachedFile, File, OpenOptions,
    },
    os::memory::test_support::with_test_page_provider,
};
use axfs_ng_vfs::{
    AtimePolicy, CachedWriteGuard, FileRangeOperation, Location, MetadataUpdate, MountOptions,
    Mountpoint, NodePermission, PreallocationMode,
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
fn shutdown_flushes_cached_pages_before_closing_internal_inode_writes() {
    with_test_page_provider(true, |_| {
        let (filesystem, file) = cached_test_file();
        file.write_at(b"final".as_slice(), 0).unwrap();
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);

        filesystem.shutdown_filesystem().unwrap();

        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        assert!(filesystem.lock().shutdown_attempted);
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

#[test]
fn writeback_location_and_page_io_preserve_timestamps_without_mount_sync() {
    with_test_page_provider(true, |_| {
        let (mut filesystem, flushes) = test_filesystem(false);
        filesystem
            .lock()
            .ext4
            .enable_background_writeback()
            .unwrap();
        filesystem.writeback = Writeback::new(true);
        let (filesystem, _vfs, file) = cache_on_filesystem(filesystem);
        let location = file.location().clone();
        filesystem.sync_to_disk().unwrap();

        let explicit_atime = core::time::Duration::from_secs(1_111_000_000);
        let explicit_mtime = core::time::Duration::from_secs(1_222_000_000);
        location
            .update_metadata(axfs_ng_vfs::MetadataUpdate {
                atime: Some(explicit_atime),
                mtime: Some(explicit_mtime),
                ..Default::default()
            })
            .unwrap();
        let mut buf = [0; 5];
        assert_eq!(file.read_at(&mut buf[..], 0), Ok(5));
        assert_eq!(&buf, b"start");
        // Cold page-cache population must not touch atime behind VFS policy.
        assert_eq!(location.metadata().unwrap().atime, explicit_atime);

        // Dirty page writeback triggered before update_metadata must not call sync_to_disk().
        file.write_at(b"dirty".as_slice(), 0).unwrap();
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);
        let flushes_before = flushes.load(Ordering::Relaxed);
        CachedFile::writeback_location(&location).unwrap();
        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        assert_eq!(flushes.load(Ordering::Relaxed), flushes_before);
        assert_backing_bytes(&file, b"dirty");

        // Late/concurrent page writeback after setting an explicit mtime must not overwrite it.
        file.write_at(b"after".as_slice(), 0).unwrap();
        assert_eq!(file.dirty_pages_in_range(0, 1).unwrap(), [0]);
        let preserved_mtime = core::time::Duration::from_secs(1_333_000_000);
        location
            .update_metadata(axfs_ng_vfs::MetadataUpdate {
                mtime: Some(preserved_mtime),
                ..Default::default()
            })
            .unwrap();
        let ctime_before_read = location.metadata().unwrap().ctime;
        filesystem.periodic_writeback().unwrap();
        assert!(file.dirty_pages_in_range(0, 1).unwrap().is_empty());
        assert_backing_bytes(&file, b"after");
        assert_eq!(location.metadata().unwrap().mtime, preserved_mtime);
        assert_eq!(location.metadata().unwrap().ctime, ctime_before_read);

        // Implicit read atime update must not alter ctime.
        let new_atime = core::time::Duration::from_secs(1_444_000_000);
        location.touch_atime(new_atime).unwrap();
        let meta = location.metadata().unwrap();
        assert_eq!(meta.atime, new_atime);
        assert_eq!(meta.mtime, preserved_mtime);
        assert_eq!(meta.ctime, ctime_before_read);
    });
}

#[test]
fn direct_ext4_read_honors_mount_atime_policies() {
    let (storage, flushes) = formatted_test_storage();
    let (filesystem, _) = mount_test_storage(storage, flushes, false);
    let (filesystem, vfs) = publish_fixture(filesystem);
    let mount = Mountpoint::new_root(&vfs);
    let entry = filesystem
        .root_dir()
        .as_dir()
        .unwrap()
        .create(
            "direct-atime",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    entry.as_file().unwrap().write_at(b"hello", 0).unwrap();
    let location = Location::new(mount.clone(), entry);

    let fresh_atime = Duration::from_secs(1_111_000_000);
    let older_mtime = Duration::from_secs(100);
    location
        .update_metadata(MetadataUpdate {
            atime: Some(fresh_atime),
            mtime: Some(older_mtime),
            ..Default::default()
        })
        .unwrap();
    let ctime_after_utimens = location.metadata().unwrap().ctime;

    let open_direct = || -> File {
        OpenOptions::new()
            .read(true)
            .direct(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap()
    };

    // Never: direct read must leave atime untouched even when mtime >= atime.
    mount
        .set_mount_options(MountOptions {
            atime: AtimePolicy::Never,
            ..Default::default()
        })
        .unwrap();
    let mut buf = [0u8; 5];
    assert_eq!(open_direct().read_at(&mut buf[..], 0).unwrap(), 5);
    assert_eq!(&buf, b"hello");
    assert_eq!(location.metadata().unwrap().atime, fresh_atime);

    // Relative with fresh atime (> mtime, > ctime, < 24h old): direct read must skip atime.
    mount
        .set_mount_options(MountOptions {
            atime: AtimePolicy::Relative,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(open_direct().read_at(&mut buf[..], 0).unwrap(), 5);
    assert_eq!(location.metadata().unwrap().atime, fresh_atime);

    // Strict: direct read updates atime without altering ctime.
    mount
        .set_mount_options(MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(open_direct().read_at(&mut buf[..], 0).unwrap(), 5);
    let after_strict = location.metadata().unwrap();
    assert_ne!(after_strict.atime, fresh_atime);
    assert_eq!(after_strict.mtime, older_mtime);
    assert_eq!(after_strict.ctime, ctime_after_utimens);
}

#[test]
fn cached_ext4_write_clears_setid_and_mmap_dirty_updates_timestamps() {
    with_test_page_provider(true, |_| {
        let (filesystem, _) = test_filesystem(false);
        let (filesystem, _vfs, cached) = cache_on_filesystem(filesystem);
        let location = cached.location().clone();

        location
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o6755)),
                ..Default::default()
            })
            .unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        assert_eq!(file.write_at(b"abc".as_slice(), 0).unwrap(), 3);
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o0755);

        // Non-group-executable SGID (0o2644 and 0o2744) stays intact on both cached and direct writes.
        for mode in [0o2644, 0o2744] {
            location
                .update_metadata(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(mode)),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(file.write_at(b"d".as_slice(), 0).unwrap(), 1);
            assert_eq!(location.metadata().unwrap().mode.bits(), mode);
            let direct = OpenOptions::new()
                .read(true)
                .write(true)
                .direct(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert_eq!(direct.write_at(b"e".as_slice(), 0).unwrap(), 1);
            assert_eq!(location.metadata().unwrap().mode.bits(), mode);
        }
        filesystem.periodic_writeback().unwrap();
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o2744);

        // MAP_SHARED dirty fault updates mtime immediately without waiting for writeback.
        let sentinel_mtime = Duration::from_secs(1_222_000_000);
        location
            .update_metadata(MetadataUpdate {
                mtime: Some(sentinel_mtime),
                ..Default::default()
            })
            .unwrap();
        let _pin = cached.pin_page_or_insert(0).unwrap();
        drop(_pin);
        cached.mark_mmap_dirty_page(0).unwrap();
        assert_ne!(location.metadata().unwrap().mtime, sentinel_mtime);
        assert_eq!(cached.dirty_pages_in_range(0, 1).unwrap(), [0]);
    });
}

#[test]
fn hardlink_entries_share_inode_lock_and_serialize_metadata_and_writes() {
    with_test_page_provider(true, |_| {
        let (filesystem, _) = test_filesystem(false);
        let (_filesystem, vfs) = publish_fixture(filesystem);
        let mount = Mountpoint::new_root(&vfs);
        let root = mount.root_location();

        let loc_a = root
            .create(
                "a",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o6755), 0, 0),
            )
            .unwrap();
        let loc_b = root.link("b", &loc_a).unwrap();

        assert!(!loc_a.entry().ptr_eq(loc_b.entry()));
        assert_eq!(loc_a.inode(), loc_b.inode());
        assert!(loc_a.inode_lock().ptr_eq(&loc_b.inode_lock()));

        // Holding loc_a's inode lock must block concurrent update_metadata on loc_b.
        let lock_a = loc_a.inode_lock();
        let guard = lock_a.lock();
        assert!(loc_b.inode_lock().try_lock().is_none());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let loc_b_bg = loc_b.clone();
        let updater = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            loc_b_bg
                .update_metadata(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(0o0640)),
                    ..Default::default()
                })
                .unwrap();
            done_tx.send(()).unwrap();
        });

        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(loc_b.inode_lock().try_lock().is_none());
        assert!(done_rx.try_recv().is_err());

        drop(guard);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("hardlink update_metadata did not unblock after inode lock release");
        updater.join().unwrap();
        assert_eq!(loc_a.metadata().unwrap().mode.bits(), 0o0640);
        assert_eq!(loc_b.metadata().unwrap().mode.bits(), 0o0640);

        // Re-arm set-id bits and write through /a; /b must observe cleared set-id.
        loc_a
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o6755)),
                ..Default::default()
            })
            .unwrap();
        let file_a = OpenOptions::new()
            .write(true)
            .open_loc(loc_a.clone())
            .unwrap()
            .into_file()
            .unwrap();
        assert_eq!(file_a.write_at(b"link-write".as_slice(), 0).unwrap(), 10);
        assert_eq!(loc_b.metadata().unwrap().mode.bits(), 0o0755);
    });
}

#[test]
fn symlink_read_link_honors_mount_atime_policies() {
    let (storage, flushes) = formatted_test_storage();
    let (filesystem, _) = mount_test_storage(storage, flushes, false);
    let (filesystem, vfs) = publish_fixture(filesystem);
    let mount = Mountpoint::new_root(&vfs);
    let entry = filesystem
        .root_dir()
        .as_dir()
        .unwrap()
        .create(
            "symbolic",
            CreateSpec::Symlink { target: "target" },
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    let location = Location::new(mount.clone(), entry);

    let fresh_atime = Duration::from_secs(1_111_000_000);
    let older_mtime = Duration::from_secs(100);
    location
        .update_metadata(MetadataUpdate {
            atime: Some(fresh_atime),
            mtime: Some(older_mtime),
            ..Default::default()
        })
        .unwrap();
    let ctime_after_utimens = location.metadata().unwrap().ctime;

    // Raw backend read_link() must not update on-disk atime behind VFS mount policy.
    assert_eq!(location.read_link().unwrap(), "target");
    assert_eq!(location.metadata().unwrap().atime, fresh_atime);

    // Never (noatime): VFS-controlled atime helper must leave atime untouched.
    mount
        .set_mount_options(MountOptions {
            atime: AtimePolicy::Never,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(location.read_link().unwrap(), "target");
    ax_fs_ng::file::touch_location_atime(&location);
    assert_eq!(location.metadata().unwrap().atime, fresh_atime);

    // Read-only mount: even under Strict policy, atime must stay untouched.
    mount
        .set_mount_options(MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        })
        .unwrap();
    mount.set_readonly(true).unwrap();
    assert_eq!(location.read_link().unwrap(), "target");
    ax_fs_ng::file::touch_location_atime(&location);
    assert_eq!(location.metadata().unwrap().atime, fresh_atime);

    // Writable mount under Strict: VFS-controlled atime helper advances atime without changing ctime.
    mount.set_readonly(false).unwrap();
    assert_eq!(location.read_link().unwrap(), "target");
    ax_fs_ng::file::touch_location_atime(&location);
    let after_strict = location.metadata().unwrap();
    assert_ne!(after_strict.atime, fresh_atime);
    assert_eq!(after_strict.mtime, older_mtime);
    assert_eq!(after_strict.ctime, ctime_after_utimens);
}

#[test]
fn ext4_preserving_privs_ops_retain_setid_while_ordinary_ops_clear_it() {
    with_test_page_provider(true, |_| {
        let (filesystem, _) = test_filesystem(false);
        let (_filesystem, vfs) = publish_fixture(filesystem);
        let mount = Mountpoint::new_root(&vfs);
        let root = mount.root_location();
        let location = root
            .create(
                "cap-fsetid",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o4755), 0, 0),
            )
            .unwrap();
        let file = location.entry().as_file().unwrap();
        let initial = alloc::vec![0x5au8; 8192];
        assert_eq!(file.write_at_preserving_privs(&initial, 0).unwrap(), 8192);
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o4755);

        assert_eq!(file.append_preserving_privs(b"tail").unwrap(), (4, 8196));
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o4755);

        file.set_len_preserving_privs(8192).unwrap();
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o4755);

        file.operate_range_preserving_privs(0, 4096, FileRangeOperation::PunchHole)
            .unwrap();
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o4755);

        // Ordinary write/set_len/punch-hole clear S_ISUID.
        assert_eq!(file.write_at(b"x", 0).unwrap(), 1);
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o0755);

        location
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o4755)),
                ..Default::default()
            })
            .unwrap();
        file.set_len(4096).unwrap();
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o0755);

        location
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o4755)),
                ..Default::default()
            })
            .unwrap();
        file.operate_range(0, 4096, FileRangeOperation::PunchHole)
            .unwrap();
        assert_eq!(location.metadata().unwrap().mode.bits(), 0o0755);
    });
}

#[test]
fn ext4_preallocate_timestamp_and_setid_semantics() {
    ax_block::os::task::install_test_runtime_ops();
    with_test_page_provider(true, |_| {
        let (filesystem, _) = test_filesystem(false);
        let (_filesystem, vfs) = publish_fixture(filesystem);
        let mount = Mountpoint::new_root(&vfs);
        let root = mount.root_location();
        let location = root
            .create(
                "falloc-meta",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o4755), 0, 0),
            )
            .unwrap();

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();

        // Set a known old mtime and sleep briefly so wall-clock ctime progression is observable.
        let baseline_mtime = Duration::from_secs(1_111_000_000);
        let reset_baseline = || {
            location
                .update_metadata(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(0o4755)),
                    mtime: Some(baseline_mtime),
                    ..Default::default()
                })
                .unwrap();
            let ctime = location.metadata().unwrap().ctime;
            std::thread::sleep(Duration::from_millis(5));
            ctime
        };

        // 0. Invalid ranges fail before clearing S_ISUID or modifying timestamps.
        let ctime_before_invalid = reset_baseline();
        assert_eq!(
            file.preallocate(0, 0, PreallocationMode::KeepSize),
            Err(VfsError::InvalidInput)
        );
        assert_eq!(
            file.preallocate(u64::MAX, 4096, PreallocationMode::ExtendSize),
            Err(VfsError::FileTooLarge)
        );
        let after_invalid = location.metadata().unwrap();
        assert_eq!(after_invalid.mode.bits(), 0o4755);
        assert_eq!(after_invalid.size, 0);
        assert_eq!(after_invalid.mtime, baseline_mtime);
        assert_eq!(after_invalid.ctime, ctime_before_invalid);

        // 1. KeepSize preallocation clears S_ISUID and updates both mtime and ctime while keeping size.
        let ctime_before_keep = reset_baseline();
        file.preallocate(0, 4096, PreallocationMode::KeepSize)
            .unwrap();
        let after_keep = location.metadata().unwrap();
        assert_eq!(after_keep.mode.bits(), 0o0755);
        assert_eq!(after_keep.size, 0);
        assert_ne!(after_keep.mtime, baseline_mtime);
        assert!(after_keep.ctime > ctime_before_keep);

        // 2. Non-extending ExtendSize preallocation clears S_ISUID and updates both mtime and ctime.
        file.set_len(8192).unwrap();
        let ctime_before_non_extend = reset_baseline();
        file.preallocate(0, 4096, PreallocationMode::ExtendSize)
            .unwrap();
        let after_non_extend = location.metadata().unwrap();
        assert_eq!(after_non_extend.mode.bits(), 0o0755);
        assert_eq!(after_non_extend.size, 8192);
        assert_ne!(after_non_extend.mtime, baseline_mtime);
        assert!(after_non_extend.ctime > ctime_before_non_extend);

        // 3. Extending ExtendSize preallocation clears S_ISUID and updates both mtime and ctime.
        let old_len = after_non_extend.size;
        let ctime_before_extend = reset_baseline();
        file.preallocate(old_len, 4096, PreallocationMode::ExtendSize)
            .unwrap();
        let after_extend = location.metadata().unwrap();
        assert_eq!(after_extend.mode.bits(), 0o0755);
        assert_eq!(after_extend.size, old_len + 4096);
        assert_ne!(after_extend.mtime, baseline_mtime);
        assert!(after_extend.ctime > ctime_before_extend);

        // 4. operate_range_preserving_privs(..., Allocate(..)) retains S_ISUID while updating mtime and ctime.
        let ctime_before_priv_keep = reset_baseline();
        file.operate_range_preserving_privs(
            after_extend.size,
            4096,
            FileRangeOperation::Allocate(PreallocationMode::KeepSize),
        )
        .unwrap();
        let after_priv_keep = location.metadata().unwrap();
        assert_eq!(after_priv_keep.mode.bits(), 0o4755);
        assert_eq!(after_priv_keep.size, after_extend.size);
        assert_ne!(after_priv_keep.mtime, baseline_mtime);
        assert!(after_priv_keep.ctime > ctime_before_priv_keep);

        let ctime_before_priv_extend = reset_baseline();
        file.operate_range_preserving_privs(
            after_priv_keep.size,
            4096,
            FileRangeOperation::Allocate(PreallocationMode::ExtendSize),
        )
        .unwrap();
        let after_priv_extend = location.metadata().unwrap();
        assert_eq!(after_priv_extend.mode.bits(), 0o4755);
        assert_eq!(after_priv_extend.size, after_priv_keep.size + 4096);
        assert_ne!(after_priv_extend.mtime, baseline_mtime);
        assert!(after_priv_extend.ctime > ctime_before_priv_extend);
    });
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
