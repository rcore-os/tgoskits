//! Migrated metadata persistence checks use independent device snapshots.

use ax_fs_ng::file::OpenOptions;
use axfs_ng_vfs::{FileTime, Location, MetadataUpdate, Mountpoint, NodePermission};

use super::*;

#[test]
fn metadata_owner_and_times_remain_durable_after_explicit_sync() {
    let (storage, flushes) = formatted_test_storage();
    let (filesystem, root) = mount_background(storage.clone(), flushes.clone());
    let file = root
        .create(
            "input",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    filesystem.sync_to_disk().unwrap();
    let before = flushes.load(Ordering::Relaxed);
    let initial_ctime = file.metadata().unwrap().ctime;
    let update = MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o640)),
        owner: Some((123_456, 234_567)),
        // Pre-1970, nanoseconds, and a time past 2106 that needs the extra epoch bits.
        atime: Some(FileTime::new(-123, 456_789_012).unwrap()),
        mtime: Some(FileTime::new(5_000_000_000, 999_999_999).unwrap()),
        ctime: None,
    };

    file.update_metadata(update.clone()).unwrap();

    assert_metadata(&file, &update, initial_ctime);
    assert_eq!(flushes.load(Ordering::Relaxed), before);
    file.sync(false).unwrap();
    assert!(flushes.load(Ordering::Relaxed) > before);
    // Mount a byte-for-byte disk snapshot with a fresh device/cache identity;
    // neither live VFS entries nor the original mount's caches can satisfy it.
    let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
    let (_recovered, recovered_root) = mount_background(snapshot, Arc::new(AtomicUsize::new(0)));
    let persisted = recovered_root.lookup_no_follow("input").unwrap();
    assert_metadata(&persisted, &update, initial_ctime);

    // Explicit ctime persists verbatim across sync and fresh mount.
    let explicit_ctime = FileTime::new(1_700_000_123, 654_321_000).unwrap();
    let explicit_update = MetadataUpdate {
        ctime: Some(explicit_ctime),
        ..update.clone()
    };
    file.update_metadata(explicit_update.clone()).unwrap();
    file.sync(false).unwrap();
    let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
    let (_recovered2, recovered_root2) = mount_background(snapshot, Arc::new(AtomicUsize::new(0)));
    let persisted2 = recovered_root2.lookup_no_follow("input").unwrap();
    assert_metadata(&persisted2, &explicit_update, explicit_ctime);
}

#[test]
fn read_close_commits_access_time_once_without_forcing_a_filesystem_commit() {
    ax_block::os::task::install_test_runtime_ops();
    let sentinel = FileTime::new(1_700_000_100, 111_000_000).unwrap();
    let explicit = FileTime::new(1_600_000_200, 222_000_000).unwrap();

    let (storage, flushes) = formatted_test_storage();
    let (filesystem, root) = mount_background(storage.clone(), flushes.clone());
    let entry = root
        .create(
            "input",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    entry
        .entry()
        .as_file()
        .unwrap()
        .write_at(b"hello", 0)
        .unwrap();
    entry
        .update_metadata(MetadataUpdate {
            atime: Some(sentinel),
            mtime: Some(sentinel),
            ctime: Some(sentinel),
            ..Default::default()
        })
        .unwrap();
    filesystem.sync_to_disk().unwrap();
    let before = flushes.load(Ordering::Relaxed);

    // Converged contract (round-10 review): a non-empty user read commits
    // the access time exactly once at close (File::drop). It never forces a
    // filesystem commit, never touches mtime/ctime on a read-only handle,
    // never fires on zero-length/EOF reads, and never overrides an explicit
    // utimensat issued between the read and the close. Red-if: removing the
    // close-time read backfill, its seen guard, or the read mark turns (a1)
    // or (c) red.

    // (a1) Non-empty user read on a cached handle (warm-free of storage
    // touches): the access time commits at close; mtime/ctime and the flush
    // count do not move.
    {
        let file = OpenOptions::new()
            .read(true)
            .open_loc(entry.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read(&mut bytes[..]).unwrap(), bytes.len());
        drop(file);
    }
    let after_read = entry.metadata().unwrap();
    assert_ne!(after_read.atime, sentinel);
    assert_eq!(after_read.mtime, sentinel);
    assert_eq!(after_read.ctime, sentinel);
    assert_eq!(flushes.load(Ordering::Relaxed), before);

    // (a2) A non-empty direct read reaches read_inode and updates the access
    // time at read time. Red-if: removing the read-side touch keeps atime at
    // sentinel here.
    entry
        .update_metadata(MetadataUpdate {
            atime: Some(sentinel),
            ..Default::default()
        })
        .unwrap();
    {
        let file = OpenOptions::new()
            .read(true)
            .direct(true)
            .open_loc(entry.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read(&mut bytes[..]).unwrap(), bytes.len());
        let touched = entry.metadata().unwrap();
        assert_ne!(touched.atime, sentinel);
        drop(file);
    }

    // (b) Zero-length and EOF reads commit nothing.
    entry
        .update_metadata(MetadataUpdate {
            atime: Some(sentinel),
            ..Default::default()
        })
        .unwrap();
    {
        let file = OpenOptions::new()
            .read(true)
            .open_loc(entry.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read_at(&mut bytes[..], 5).unwrap(), 0);
        let mut empty: [u8; 0] = [];
        assert_eq!(file.read(&mut empty[..]).unwrap(), 0);
        drop(file);
        let direct = OpenOptions::new()
            .read(true)
            .direct(true)
            .open_loc(entry.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let mut eof = [0; 5];
        assert_eq!(direct.read_at(&mut eof[..], 5).unwrap(), 0);
        drop(direct);
    }
    let after_empty = entry.metadata().unwrap();
    assert_eq!(after_empty.atime, sentinel);

    // (c) An explicit utimensat between the read and the close wins: the
    // close-time backfill must not override it. Red-if: dropping the seen
    // guard rewrites atime to the close wall time here.
    {
        let file = OpenOptions::new()
            .read(true)
            .open_loc(entry.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read(&mut bytes[..]).unwrap(), bytes.len());
        entry
            .update_metadata(MetadataUpdate {
                atime: Some(explicit),
                ..Default::default()
            })
            .unwrap();
        drop(file);
    }
    let after_explicit = entry.metadata().unwrap();
    assert_eq!(after_explicit.atime, explicit);

    // Write followed by delayed close updates both mtime and ctime with one
    // clock sample and persists identically across remount.
    let writer = OpenOptions::new()
        .write(true)
        .direct(true)
        .open_loc(entry.clone())
        .unwrap()
        .into_file()
        .unwrap();
    assert_eq!(writer.write(&b"world"[..]).unwrap(), 5);
    // Stamp sentinel timestamps before close so the delayed Drop update is
    // unambiguously distinguished from the earlier write_at timestamp.
    entry
        .update_metadata(MetadataUpdate {
            atime: Some(sentinel),
            mtime: Some(sentinel),
            ctime: Some(sentinel),
            ..Default::default()
        })
        .unwrap();
    let lo_write = FileTime::from_duration_saturating(ax_block::os::time::wall_time());
    drop(writer);
    let hi_write = FileTime::from_duration_saturating(ax_block::os::time::wall_time());

    let after_write = entry.metadata().unwrap();
    assert!(after_write.mtime >= lo_write && after_write.mtime <= hi_write);
    assert_ne!(after_write.mtime, sentinel);
    assert_eq!(after_write.ctime, after_write.mtime);
    entry.sync(false).unwrap();
    let snapshot_after_write = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
    let (_rec_write, rec_root_write) =
        mount_background(snapshot_after_write, Arc::new(AtomicUsize::new(0)));
    let persisted_write = rec_root_write.lookup_no_follow("input").unwrap();
    let persisted_write_meta = persisted_write.metadata().unwrap();
    assert_eq!(persisted_write_meta.mtime, after_write.mtime);
    assert_eq!(persisted_write_meta.ctime, after_write.ctime);
}

fn assert_metadata(file: &Location, update: &MetadataUpdate, expected_ctime: FileTime) {
    let metadata = file.metadata().unwrap();
    assert_eq!(metadata.mode.bits(), update.mode.unwrap().bits());
    assert_eq!((metadata.uid, metadata.gid), update.owner.unwrap());
    assert_eq!(metadata.atime, update.atime.unwrap());
    assert_eq!(metadata.mtime, update.mtime.unwrap());
    assert_eq!(metadata.ctime, expected_ctime);
}

fn mount_background(
    storage: Arc<StdMutex<Vec<u8>>>,
    flushes: Arc<AtomicUsize>,
) -> (Arc<Ext4Filesystem>, Location) {
    let (mut filesystem, _) = mount_test_storage(storage, flushes, false);
    filesystem
        .lock()
        .ext4
        .enable_background_writeback()
        .unwrap();
    filesystem.writeback = Writeback::new(true);
    let (filesystem, vfs) = publish_fixture(filesystem);
    let root = Mountpoint::new_root(&vfs).root_location();
    (filesystem, root)
}

#[test]
fn boot_directory_exchange_replaces_assets_and_preserves_open_old_files() {
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        use ax_fs_ng::root::host_test::FsContext;
        use axfs_ng_vfs::{AllowAllPolicy, Mountpoint, NodePermission};

        let (storage, flushes) = formatted_test_storage();
        let filesystem = crate::ext4::mount_test_volume(
            Box::new(SharedMemoryDevice {
                storage,
                read_only: false,
                flushes,
            }),
            BlockRegion::from_num_blocks((TEST_DEVICE_BYTES / TEST_SECTOR_BYTES) as u64),
            false,
            None,
        )
        .unwrap();
        let target = FsContext::new(Mountpoint::new_root(&filesystem).root_location()).unwrap();
        let source =
            FsContext::new(Mountpoint::new_root(&crate::memory::tmpfs()).root_location()).unwrap();
        for context in [&source, &target] {
            for path in ["/guest", "/guest/builtin"] {
                context
                    .create_dir(
                        path,
                        NodePermission::from_bits_truncate(0o755),
                        0,
                        0,
                        &AllowAllPolicy,
                    )
                    .unwrap();
            }
        }
        target.write("/guest/builtin/old", b"old contents").unwrap();
        let old_file = ax_fs_ng::file::File::open(&target, "/guest/builtin/old").unwrap();
        source.write("/guest/builtin/new", b"new contents").unwrap();
        assert_eq!(
            ax_fs_ng::bundle::install_directory(&source, &target, "/guest/builtin", |_, _| Err(
                VfsError::InvalidData
            )),
            Err(VfsError::InvalidData)
        );
        assert_eq!(target.read("/guest/builtin/old").unwrap(), b"old contents");
        ax_fs_ng::bundle::install_directory(&source, &target, "/guest/builtin", |_, _| Ok(()))
            .unwrap();
        assert_eq!(target.read("/guest/builtin/new").unwrap(), b"new contents");
        assert!(target.resolve("/guest/builtin/old").is_err());
        assert!(target.resolve("/guest/builtin.new").is_err());
        let mut bytes = [0; 12];
        assert_eq!(old_file.read_at(&mut bytes[..], 0).unwrap(), 12);
        assert_eq!(&bytes, b"old contents");
    });
}
