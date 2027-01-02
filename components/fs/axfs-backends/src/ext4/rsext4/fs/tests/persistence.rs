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
fn read_publishes_atime_before_close_without_forcing_a_filesystem_commit() {
    ax_block::os::task::install_test_runtime_ops();
    let sentinel = FileTime::new(1_700_000_100, 111_000_000).unwrap();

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

    // The read publishes atime without forcing a flush. Close must not replay it.
    let file = OpenOptions::new()
        .read(true)
        .direct(true)
        .open_loc(entry.clone())
        .unwrap()
        .into_file()
        .unwrap();
    let mut bytes = [0; 5];
    let lo_read = FileTime::from_duration_saturating(ax_block::os::time::wall_time());
    assert_eq!(file.read(&mut bytes[..]).unwrap(), bytes.len());
    let hi_read = FileTime::from_duration_saturating(ax_block::os::time::wall_time());

    assert_eq!(&bytes, b"hello");
    let after_read = entry.metadata().unwrap();
    assert!(after_read.atime >= lo_read && after_read.atime <= hi_read);
    assert_ne!(after_read.atime, sentinel);
    assert_eq!(after_read.mtime, sentinel);
    assert_eq!(after_read.ctime, sentinel);
    drop(file);
    let closed = entry.metadata().unwrap();
    assert_eq!(
        (closed.atime, closed.mtime, closed.ctime),
        (after_read.atime, sentinel, sentinel)
    );
    assert_eq!(flushes.load(Ordering::Relaxed), before);
    entry.sync(false).unwrap();
    assert!(flushes.load(Ordering::Relaxed) > before);
    let snapshot_after_read = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
    let (_rec_read, rec_root_read) =
        mount_background(snapshot_after_read, Arc::new(AtomicUsize::new(0)));
    let persisted_read = rec_root_read.lookup_no_follow("input").unwrap();
    let persisted_read_meta = persisted_read.metadata().unwrap();
    assert_eq!(persisted_read_meta.atime, after_read.atime);
    assert_eq!(persisted_read_meta.mtime, sentinel);
    assert_eq!(persisted_read_meta.ctime, sentinel);

    let persisted_times = || {
        entry.sync(false).unwrap();
        let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
        let (_, root) = mount_background(snapshot, Arc::new(AtomicUsize::new(0)));
        let meta = root.lookup_no_follow("input").unwrap().metadata().unwrap();
        (meta.atime, meta.mtime, meta.ctime)
    };
    let writer = OpenOptions::new()
        .write(true)
        .direct(true)
        .open_loc(entry.clone())
        .unwrap()
        .into_file()
        .unwrap();
    let lo_write = FileTime::from_duration_saturating(ax_block::os::time::wall_time());
    assert_eq!(writer.write(&b"world"[..]).unwrap(), 5);
    let hi_write = FileTime::from_duration_saturating(ax_block::os::time::wall_time());
    let written = entry.metadata().unwrap();
    assert!(written.mtime >= lo_write && written.mtime <= hi_write);
    assert_ne!(written.mtime, sentinel);
    assert_eq!(written.ctime, written.mtime);
    assert_eq!(written.atime, after_read.atime);
    assert_eq!(
        persisted_times(),
        (written.atime, written.mtime, written.ctime)
    );
    entry
        .update_metadata(MetadataUpdate {
            atime: Some(sentinel),
            mtime: Some(sentinel),
            ctime: Some(sentinel),
            ..Default::default()
        })
        .unwrap();
    drop(writer);
    let closed = entry.metadata().unwrap();
    let expected = (sentinel, sentinel, sentinel);
    assert_eq!((closed.atime, closed.mtime, closed.ctime), expected);
    assert_eq!(persisted_times(), expected);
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
