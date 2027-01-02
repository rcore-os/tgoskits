//! RAM filesystems backed by the runtime’s shared resident pages.

use alloc::sync::Arc;
use core::num::NonZeroU64;

use ax_fs_ng::{file::resident_file, filesystem_domain, os::wall_time};
use axfs_ng_vfs::Filesystem;
pub use axfs_ramfs::MemoryFs;
use axfs_ramfs::MemoryKind;

fn create_memory_fs(kind: MemoryKind) -> (Filesystem, Arc<MemoryFs>) {
    MemoryFs::create_with_clock(filesystem_domain(), kind, resident_file, Some(wall_time))
}

/// Creates a tmpfs instance with its default limits.
pub fn tmpfs() -> Filesystem {
    tmpfs_with_handle().0
}

/// Creates a tmpfs instance with explicitly configured limits.
pub fn tmpfs_with_limits(bytes: Option<u64>, inodes: Option<NonZeroU64>) -> Filesystem {
    create_memory_fs(MemoryKind::Tmpfs { bytes, inodes }).0
}

/// Creates the internal tmpfs used for anonymous files.
pub fn tmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    let kind = MemoryKind::Tmpfs {
        bytes: None,
        inodes: None,
    };
    create_memory_fs(kind)
}

/// Creates the writable device namespace and its registration handle.
pub fn devtmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    create_memory_fs(MemoryKind::Devtmpfs)
}

/// Creates an empty ramfs filesystem.
pub fn ramfs() -> Filesystem {
    create_memory_fs(MemoryKind::Ramfs).0
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use axfs_ng_vfs::{CreateAttr, CreateSpec, NodePermission, VfsError, VfsResult};

    use super::*;

    #[test]
    fn device_retirement_preserves_renames_and_user_replacements() {
        let (filesystem, memory) = devtmpfs_with_handle();
        let root = filesystem.root_dir();
        let directory = root.as_dir().unwrap();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o600), 123, 456);
        let source = directory
            .create(
                "source",
                CreateSpec::CharacterDevice(axfs_ng_vfs::DeviceId::new(1, 3)),
                attr,
            )
            .unwrap();
        let device = memory
            .install_special_node(&root, "device", &source)
            .unwrap();
        let alias = directory.link("alias", &device).unwrap();
        directory.rename("device", directory, "renamed").unwrap();
        let replacement = directory
            .create("device", CreateSpec::Regular, attr)
            .unwrap();
        replacement
            .as_file()
            .unwrap()
            .write_at(b"user payload", 0)
            .unwrap();

        assert_eq!(
            memory.retire_device_node(&root, "device", &device),
            Err(VfsError::NotFound)
        );
        let mut bytes = [0; 12];
        assert_eq!(
            directory
                .lookup("device")
                .unwrap()
                .as_file()
                .unwrap()
                .read_at(&mut bytes, 0),
            Ok(12)
        );
        assert_eq!(&bytes, b"user payload");
        assert_eq!(directory.lookup("renamed").unwrap().inode(), device.inode());
        let before = alias.metadata().unwrap();
        assert_eq!(
            (before.uid, before.gid, before.mode.bits()),
            (123, 456, 0o600)
        );
        memory
            .retire_device_node(&root, "renamed", &device)
            .unwrap();
        assert!(matches!(
            directory.lookup("renamed"),
            Err(VfsError::NotFound)
        ));
        let retired = alias.metadata().unwrap();
        assert_eq!((retired.uid, retired.gid, retired.mode.bits()), (0, 0, 0));
        assert_eq!(retired.nlink, 1);
        directory.unlink("alias", false).unwrap();
        assert_eq!(device.metadata().unwrap().nlink, 0);
        assert!(matches!(
            memory.install_special_node(&root, "device", &source),
            Err(VfsError::AlreadyExists)
        ));
    }

    #[test]
    fn renamed_directories_and_bound_files_survive_cache_eviction() {
        use axfs_ng_vfs::{
            InstallEffect, Location, Mountpoint, RemoveEffect, RenameOptions, SlotAfter, VfsDomain,
        };

        let fs = ramfs();
        let root = Mountpoint::new_root(&fs).root_location();
        let domain = root.mountpoint().domain().clone();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
        let ancestor = root.create("old", CreateSpec::Directory, attr).unwrap();
        let destination = root
            .create("destination", CreateSpec::Directory, attr)
            .unwrap();
        let file = ancestor.create("file", CreateSpec::Regular, attr).unwrap();
        let bind_source = root.create("backing", CreateSpec::Regular, attr).unwrap();
        let data = file.entry().as_file().unwrap().clone();
        data.write_at(b"original", 0).unwrap();

        // Nested lookup and mutation share this writer, as overlay layers do.
        let mut txn = domain.write_namespace();
        let replaced = destination
            .create_in(&mut txn, "moved", CreateSpec::Regular, attr)
            .into_result()
            .unwrap();
        let moved = ancestor
            .rename_in(
                &mut txn,
                "file",
                &destination,
                "moved",
                RenameOptions::REPLACE,
            )
            .unwrap();
        moved.status.unwrap();
        assert!(matches!(moved.effect.target, SlotAfter::Source));
        assert!(!replaced.is_linked());
        assert!(
            destination
                .lookup_no_follow_in(txn.access(), "moved")
                .unwrap()
                .ptr_eq(&file)
        );
        drop(txn);
        let covered = destination.lookup_no_follow("moved").unwrap();
        let bound = covered.bind_mount(&bind_source, false).unwrap();
        assert_eq!(
            destination.unlink("moved", false),
            Err(VfsError::ResourceBusy)
        );
        root.entry().as_dir().unwrap().clear_cached_entries();
        let resolved = destination.lookup_no_follow("moved").unwrap();
        assert!(
            resolved.ptr_eq(&bound.root_location()),
            "bind lost after cache eviction"
        );
        bound.root_location().unmount().unwrap();

        let child = ancestor.create("child", CreateSpec::Regular, attr).unwrap();
        root.rename("old", &destination, "renamed").unwrap();
        let renamed = destination.lookup_no_follow("renamed").unwrap();
        renamed.rename("child", &renamed, "present").unwrap();
        assert_eq!(
            child.absolute_path().unwrap().as_str(),
            "/destination/renamed/present"
        );
        assert!(renamed.lookup_no_follow("present").unwrap().ptr_eq(&child));
        assert!(renamed.ptr_eq(&ancestor));
        assert!(covered.ptr_eq(&file));

        let mut txn = domain.write_namespace();
        let alias = destination
            .link_in(&mut txn, "alias", &covered)
            .into_result()
            .unwrap();
        let no_op = destination
            .rename_in(
                &mut txn,
                "moved",
                &destination,
                "alias",
                RenameOptions::REPLACE,
            )
            .unwrap();
        no_op.status.unwrap();
        assert!(matches!(no_op.effect.source, SlotAfter::Source));
        assert!(matches!(no_op.effect.target, SlotAfter::Target));
        let removed = destination.unlink_in(&mut txn, "moved", false);
        removed.status.unwrap();
        assert!(matches!(removed.effect, RemoveEffect::Removed));
        let replacement = destination.create_in(&mut txn, "moved", CreateSpec::Regular, attr);
        assert!(matches!(replacement.effect, InstallEffect::Installed(_)));
        let replacement = Location::new(
            destination.mountpoint().clone(),
            replacement.into_result().unwrap(),
        );
        assert!(!replacement.ptr_eq(&file));
        assert!(!covered.entry().is_linked());
        assert!(
            destination
                .lookup_no_follow_in(txn.access(), "alias")
                .unwrap()
                .entry()
                .ptr_eq(&alias)
        );
        drop(txn);
        let mut bytes = [0; 8];
        assert_eq!(data.read_at(&mut bytes, 0).unwrap(), bytes.len());
        assert_eq!(&bytes, b"original");
        assert_eq!(replacement.entry().len().unwrap(), 0);
        let foreign = VfsDomain::new();
        assert!(matches!(
            root.lookup_no_follow_in(foreign.read_namespace().access(), "destination"),
            Err(VfsError::CrossesDevices)
        ));
    }

    #[test]
    fn rename_rejects_a_removed_destination_without_moving_the_source() {
        use axfs_ng_vfs::{Mountpoint, RenameOptions, SlotAfter};

        let root = Mountpoint::new_root(&tmpfs()).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
        let source = root.create("source", CreateSpec::Regular, attr).unwrap();
        let removed = root
            .create("destination", CreateSpec::Directory, attr)
            .unwrap();
        root.unlink("destination", true).unwrap();
        let live = root
            .create("destination", CreateSpec::Directory, attr)
            .unwrap();

        assert_eq!(
            root.rename("source", &removed, "target"),
            Err(VfsError::NotFound)
        );
        assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
        assert!(matches!(
            removed.lookup_no_follow("target"),
            Err(VfsError::NotFound)
        ));
        let mut txn = root.mountpoint().domain().write_namespace();
        let rejected = root
            .rename_in(&mut txn, "source", &live, "target", RenameOptions::WHITEOUT)
            .unwrap();
        assert_eq!(rejected.status, Err(VfsError::OperationNotSupported));
        assert!(matches!(rejected.effect.source, SlotAfter::Source));
        assert!(matches!(rejected.effect.target, SlotAfter::Absent));
        drop(txn);
        assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
        assert!(matches!(
            live.lookup_no_follow("target"),
            Err(VfsError::NotFound)
        ));
        root.rename("source", &live, "target").unwrap();
        assert!(live.lookup_no_follow("target").unwrap().ptr_eq(&source));
    }

    #[test]
    fn quota_failures_preserve_names_and_anonymous_files_release_their_charge() {
        use axfs_ng_vfs::{InstallEffect, Mountpoint};

        let filesystem = tmpfs_with_limits(Some(3), None);
        let root = Mountpoint::new_root(&filesystem).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001);
        let mut txn = root.mountpoint().domain().write_namespace();
        let failed = root.create_in(
            &mut txn,
            "link",
            CreateSpec::Symlink { target: "four" },
            attr,
        );
        assert_eq!(failed.status, Err(VfsError::StorageFull));
        assert!(matches!(failed.effect, InstallEffect::Unchanged));
        assert!(matches!(
            root.lookup_no_follow_in(txn.access(), "link"),
            Err(VfsError::NotFound)
        ));
        drop(txn);
        let link = root
            .create("link", CreateSpec::Symlink { target: "abc" }, attr)
            .unwrap();
        assert_eq!(link.entry().read_link().unwrap(), "abc");

        let filesystem = tmpfs_with_limits(None, NonZeroU64::new(1));
        let root = Mountpoint::new_root(&filesystem).root_location();
        assert!(matches!(
            root.create("file", CreateSpec::Regular, attr),
            Err(VfsError::StorageFull)
        ));
        assert!(matches!(
            root.lookup_no_follow("file"),
            Err(VfsError::NotFound)
        ));

        let (filesystem, handle) = tmpfs_with_handle();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let before = filesystem.stat().unwrap().blocks_free;
        let anonymous = handle
            .create_anonymous_file("anonymous", attr.permission, attr.uid, attr.gid)
            .unwrap();
        {
            let location = axfs_ng_vfs::Location::new(root.mountpoint().clone(), anonymous.clone());
            let read = root.mountpoint().domain().read_namespace();
            location
                .validate_namespace_object_in(read.access())
                .unwrap();
            assert_eq!(
                location.validate_namespace_origin_in(read.access()),
                Err(VfsError::NotFound)
            );
        }
        let file = anonymous.as_file().unwrap();
        file.write_at(b"private", 0).unwrap();
        assert!(matches!(
            root.lookup_no_follow("anonymous"),
            Err(VfsError::NotFound)
        ));
        assert_eq!(filesystem.stat().unwrap().blocks_free, before - 1);
        let mut bytes = [0; 7];
        assert_eq!(file.read_at(&mut bytes, 0).unwrap(), 7);
        assert_eq!(&bytes, b"private");
        drop(anonymous);
        assert_eq!(filesystem.stat().unwrap().blocks_free, before);
    }

    #[test]
    fn ramfs_overwrite_and_shared_store_update_times() {
        use ax_fs_ng::{file::CachedFile, os::memory::test_support::with_test_page_provider};
        use axfs_ng_vfs::{FileTime, MetadataUpdate, Mountpoint};

        with_test_page_provider(true, |_| {
            let root = Mountpoint::new_root(&ramfs()).root_location();
            let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);
            let entry = root.create("input", CreateSpec::Regular, attr).unwrap();
            let file = CachedFile::get_or_create(entry.clone()).unwrap();
            file.set_len(1).unwrap();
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
            reset(0o644);
            assert_eq!(file.write_at(&b"x"[..], 0), Ok(1));
            let meta = entry.metadata().unwrap();
            assert_eq!(meta.mode.bits(), 0o644);
            assert!(meta.mtime > old && meta.mtime == meta.ctime);
            reset(0o6755);
            let _pin = file.pin_page_or_insert(0).unwrap();
            assert_eq!(entry.metadata().unwrap().mtime, old);
            file.mark_mmap_dirty_page(0).unwrap();
            let mapped = entry.metadata().unwrap();
            assert_eq!(mapped.mode.bits(), 0o6755);
            assert!(mapped.mtime > old && mapped.mtime == mapped.ctime);
        });
    }

    #[test]
    fn ramfs_timestamps_track_creation_metadata_and_hard_links() {
        use core::{
            sync::atomic::{AtomicU64, Ordering},
            time::Duration,
        };

        use ax_fs_ng::os::memory::test_support::with_test_page_provider;
        use axfs_ng_vfs::{FileTime, MetadataUpdate, Mountpoint, VfsDomain};

        static TEST_CLOCK_SECS: AtomicU64 = AtomicU64::new(0);
        fn test_wall_clock() -> Duration {
            Duration::from_secs(TEST_CLOCK_SECS.load(Ordering::Acquire))
        }

        with_test_page_provider(true, |_| {
            let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 10, 20);

            TEST_CLOCK_SECS.store(100, Ordering::Release);
            let (fs, _) = MemoryFs::create_with_clock(
                &VfsDomain::new(),
                MemoryKind::Ramfs,
                resident_file,
                Some(test_wall_clock),
            );
            let root = Mountpoint::new_root(&fs).root_location();
            let root_meta = root.metadata().unwrap();
            assert_eq!(root_meta.atime, FileTime::from_secs(100));
            assert_eq!(root_meta.mtime, FileTime::from_secs(100));
            assert_eq!(root_meta.ctime, FileTime::from_secs(100));

            let file = root.create("alpha", CreateSpec::Regular, attr).unwrap();
            let created = file.metadata().unwrap();
            assert_eq!(created.atime, FileTime::from_secs(100));
            assert_eq!(created.mtime, FileTime::from_secs(100));
            assert_eq!(created.ctime, FileTime::from_secs(100));

            // Time-only updates also come from implicit reads.
            TEST_CLOCK_SECS.store(150, Ordering::Release);
            file.update_metadata(MetadataUpdate {
                atime: Some(FileTime::from_secs(150)),
                ..Default::default()
            })
            .unwrap();
            let touched = file.metadata().unwrap();
            assert_eq!(touched.atime, FileTime::from_secs(150));
            assert_eq!(touched.mtime, FileTime::from_secs(100));
            assert_eq!(touched.ctime, FileTime::from_secs(100));

            // Explicit ctime (including pre-1970 mtime) is applied verbatim
            // without being overwritten by record_inode_change.
            TEST_CLOCK_SECS.store(175, Ordering::Release);
            let pre_epoch = FileTime::new(-86400, 123_456_789).unwrap();
            file.update_metadata(MetadataUpdate {
                mtime: Some(pre_epoch),
                ctime: Some(FileTime::from_secs(170)),
                ..Default::default()
            })
            .unwrap();
            let explicit = file.metadata().unwrap();
            assert_eq!(explicit.mtime, pre_epoch);
            assert_eq!(explicit.ctime, FileTime::from_secs(170));

            // An empty update must leave the inode unchanged.
            TEST_CLOCK_SECS.store(200, Ordering::Release);
            file.update_metadata(MetadataUpdate::default()).unwrap();
            assert_eq!(file.metadata().unwrap().ctime, FileTime::from_secs(170));

            // Mode/owner updates with `ctime: None` preserve `ctime` per MetadataUpdate contract.
            file.update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o600)),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(file.metadata().unwrap().mode.bits(), 0o600);
            assert_eq!(file.metadata().unwrap().ctime, FileTime::from_secs(170));

            // Explicit `ctime` on owner update is applied verbatim.
            TEST_CLOCK_SECS.store(225, Ordering::Release);
            file.update_metadata(MetadataUpdate {
                owner: Some((12, 24)),
                ctime: Some(FileTime::from_secs(225)),
                ..Default::default()
            })
            .unwrap();
            let after_owner = file.metadata().unwrap();
            assert_eq!((after_owner.uid, after_owner.gid), (12, 24));
            assert_eq!(after_owner.ctime, FileTime::from_secs(225));

            // Pure storage I/O preserves timestamps.
            TEST_CLOCK_SECS.store(240, Ordering::Release);
            let raw = file.entry().as_file().unwrap();
            assert_eq!(raw.write_at(b"hello", 0).unwrap(), 5);
            let mut buf = [0u8; 5];
            assert_eq!(raw.read_at(&mut buf, 0).unwrap(), 5);
            assert_eq!(&buf, b"hello");
            raw.set_len(3).unwrap();
            let after_raw = file.metadata().unwrap();
            assert_eq!(after_raw.atime, FileTime::from_secs(150));
            assert_eq!(after_raw.mtime, pre_epoch);
            assert_eq!(after_raw.ctime, FileTime::from_secs(225));

            // Linking and unlinking advance `ctime` of the surviving inode.
            TEST_CLOCK_SECS.store(250, Ordering::Release);
            let linked = root.link("beta", &file).unwrap();
            assert_eq!(file.metadata().unwrap().nlink, 2);
            assert_eq!(file.metadata().unwrap().ctime, FileTime::from_secs(250));

            // Hard-link aliases share one inode-owned metadata lock unaffected by
            // caller mutations to user_data, while a distinct inode is isolated.
            let other = root.create("gamma", CreateSpec::Regular, attr).unwrap();
            let file_lock = file
                .entry()
                .as_file()
                .unwrap()
                .inner()
                .metadata_lock()
                .unwrap();
            let linked_lock = linked
                .entry()
                .as_file()
                .unwrap()
                .inner()
                .metadata_lock()
                .unwrap();
            let other_lock = other
                .entry()
                .as_file()
                .unwrap()
                .inner()
                .metadata_lock()
                .unwrap();
            assert!(core::ptr::eq(file_lock, linked_lock));
            assert!(!core::ptr::eq(file_lock, other_lock));
            *file.entry().user_data() = axfs_ng_vfs::TypeMap::new();
            assert!(core::ptr::eq(
                file.entry()
                    .as_file()
                    .unwrap()
                    .inner()
                    .metadata_lock()
                    .unwrap(),
                linked
                    .entry()
                    .as_file()
                    .unwrap()
                    .inner()
                    .metadata_lock()
                    .unwrap()
            ));
            std::thread::scope(|scope| {
                let (entered_tx, entered_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let file_ref = &file;
                let holder = scope.spawn(move || {
                    file_ref
                        .with_metadata_transaction(|tx| -> VfsResult<()> {
                            entered_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            tx.update(MetadataUpdate {
                                mode: Some(NodePermission::from_bits_truncate(0o640)),
                                ..Default::default()
                            })
                        })
                        .unwrap();
                });
                entered_rx.recv().unwrap();
                other
                    .with_metadata_transaction(|tx| -> VfsResult<()> {
                        tx.update(MetadataUpdate {
                            mode: Some(NodePermission::from_bits_truncate(0o600)),
                            ..Default::default()
                        })
                    })
                    .unwrap();
                let linked_ref = &linked;
                let waiter = scope.spawn(move || {
                    linked_ref
                        .with_metadata_transaction(|tx| -> VfsResult<()> {
                            assert_eq!(tx.metadata()?.mode.bits(), 0o640);
                            tx.update(MetadataUpdate {
                                mode: Some(NodePermission::from_bits_truncate(0o600)),
                                ..Default::default()
                            })
                        })
                        .unwrap();
                });
                release_tx.send(()).unwrap();
                holder.join().unwrap();
                waiter.join().unwrap();
            });
            assert_eq!(
                file.with_metadata_transaction(|_| -> VfsResult<()> {
                    Err(VfsError::PermissionDenied)
                }),
                Err(VfsError::PermissionDenied)
            );
            assert_eq!(
                linked
                    .with_metadata_transaction(|tx| -> VfsResult<u16> {
                        Ok(tx.metadata()?.mode.bits())
                    })
                    .unwrap(),
                0o600
            );
            root.unlink("gamma", false).unwrap();

            TEST_CLOCK_SECS.store(275, Ordering::Release);
            assert!(matches!(
                root.link("beta", &file),
                Err(VfsError::AlreadyExists)
            ));
            let rejected = file.metadata().unwrap();
            assert_eq!(rejected.nlink, 2);
            assert_eq!(rejected.ctime, FileTime::from_secs(250));

            TEST_CLOCK_SECS.store(300, Ordering::Release);
            root.unlink("beta", false).unwrap();
            // Releasing the stale entry must not stamp the inode a second time.
            TEST_CLOCK_SECS.store(325, Ordering::Release);
            drop(linked);
            assert_eq!(file.metadata().unwrap().nlink, 1);
            assert_eq!(file.metadata().unwrap().ctime, FileTime::from_secs(300));

            // Keep handles to both directories so the displaced inode remains observable.
            let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
            let victim = root.create("target", CreateSpec::Directory, attr).unwrap();
            let before = victim.metadata().unwrap();
            TEST_CLOCK_SECS.store(350, Ordering::Release);
            root.rename("alpha", &root, "beta").unwrap();
            let renamed = file.metadata().unwrap();
            assert_eq!(renamed.ctime, FileTime::from_secs(350));
            assert_eq!(renamed.atime, after_raw.atime);
            assert_eq!(renamed.mtime, after_raw.mtime);

            root.rename("dir", &root, "target").unwrap();
            for handle in [dir, victim] {
                let after = handle.metadata().unwrap();
                assert_eq!(after.ctime, FileTime::from_secs(350));
                assert_eq!(after.mtime, before.mtime);
                assert_eq!(after.atime, before.atime);
            }

            let (fs, _) = MemoryFs::create(&VfsDomain::new(), MemoryKind::Ramfs, resident_file);
            let root = Mountpoint::new_root(&fs).root_location();
            let initial = root.metadata().unwrap();
            assert_eq!(initial.atime, FileTime::ZERO);
            assert_eq!(initial.mtime, FileTime::ZERO);
            assert_eq!(initial.ctime, FileTime::ZERO);
            root.update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o700)),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(root.metadata().unwrap().ctime, FileTime::ZERO);
        });
    }

    #[test]
    fn ramfs_inode_identity_token_prevents_aba_without_delaying_retirement() {
        use alloc::{sync::Arc, vec::Vec};
        use core::num::NonZeroU64;

        use ax_fs_ng::os::memory::test_support::with_test_page_provider;
        use ax_sync::Mutex;
        use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver, Mountpoint, VfsDomain};

        struct Observer {
            retired: Mutex<Vec<(FilesystemId, InodeId)>>,
        }

        impl InodeLifecycleObserver for Observer {
            fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
                self.retired.lock().push((filesystem, inode));
            }
        }

        with_test_page_provider(true, |_| {
            let domain = VfsDomain::new();
            let observer = Arc::new(Observer {
                retired: Mutex::new_initialized(Vec::new()),
            });
            let observer_dyn: Arc<dyn InodeLifecycleObserver> = observer.clone();
            domain.register_inode_lifecycle_observer(Arc::downgrade(&observer_dyn));

            let (fs, mem_fs) = MemoryFs::create(
                &domain,
                MemoryKind::Tmpfs {
                    bytes: None,
                    inodes: Some(NonZeroU64::new(3).unwrap()),
                },
                resident_file,
            );
            let mount = Mountpoint::new_root(&fs);
            let root = mount.root_location();
            let fs_id = mount.filesystem_id();
            let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);

            let alpha = root.create("alpha", CreateSpec::Regular, attr).unwrap();
            let old_ino = alpha.inode();
            let fs_refs_before = Arc::strong_count(&mem_fs);
            let token = alpha
                .entry()
                .retain_inode_identity()
                .expect("ramfs should return an identity reservation token");
            assert_eq!(
                Arc::strong_count(&mem_fs),
                fs_refs_before,
                "identity token must not retain a strong MemoryFs reference"
            );
            let free_with_alpha = fs.stat().unwrap().free_file_count;

            root.unlink("alpha", false).unwrap();
            drop(alpha);

            // Holding the token must NOT delay retirement notification or hold quota.
            assert_eq!(
                core::mem::take(&mut *observer.retired.lock()),
                alloc::vec![(fs_id, InodeId::new(old_ino))]
            );
            assert_eq!(fs.stat().unwrap().free_file_count, free_with_alpha + 1);

            // While the token is held, a new file must NOT reuse `old_ino`.
            let beta = root.create("beta", CreateSpec::Regular, attr).unwrap();
            assert_ne!(beta.inode(), old_ino);

            // Dropping the token frees the reserved slab slot for reuse.
            drop(token);
            let gamma = root.create("gamma", CreateSpec::Regular, attr).unwrap();
            assert_eq!(gamma.inode(), old_ino);

            drop(beta);
            drop(gamma);
            drop(root);
            drop(mount);
            drop(mem_fs);
            drop(fs);
        });
    }

    #[test]
    fn ramfs_concurrent_hardlink_last_drop_retires_once_and_reclaims_quota() {
        use alloc::{sync::Arc, vec::Vec};
        use core::{
            num::NonZeroU64,
            sync::atomic::{AtomicBool, Ordering},
        };
        use std::sync::{Barrier, Condvar, Mutex as StdMutex};

        use ax_fs_ng::os::memory::test_support::with_test_page_provider;
        use ax_sync::Mutex;
        use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver, Mountpoint, VfsDomain};

        struct Observer {
            retired: Mutex<Vec<(FilesystemId, InodeId)>>,
        }

        impl InodeLifecycleObserver for Observer {
            fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
                self.retired.lock().push((filesystem, inode));
            }
        }

        with_test_page_provider(true, |_| {
            let domain = VfsDomain::new();
            let observer = Arc::new(Observer {
                retired: Mutex::new_initialized(Vec::new()),
            });
            let observer_dyn: Arc<dyn InodeLifecycleObserver> = observer.clone();
            domain.register_inode_lifecycle_observer(Arc::downgrade(&observer_dyn));

            let (fs, mem_fs) = MemoryFs::create(
                &domain,
                MemoryKind::Tmpfs {
                    bytes: None,
                    inodes: Some(NonZeroU64::new(4).unwrap()),
                },
                resident_file,
            );
            let mount = Mountpoint::new_root(&fs);
            let root = mount.root_location();
            let fs_id = mount.filesystem_id();
            let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);

            let free_empty = fs.stat().unwrap().free_file_count;

            // Create two hard links and retain distinct live MemoryNodes for both.
            let link_a = root.create("a", CreateSpec::Regular, attr).unwrap();
            let link_b = root.link("b", &link_a).unwrap();
            let old_ino = link_a.inode();
            assert_eq!(link_b.inode(), old_ino);
            assert!(!link_a.ptr_eq(&link_b));

            let token = link_a
                .entry()
                .retain_inode_identity()
                .expect("ramfs should return an identity reservation token");

            // Unlink both names while both MemoryNodes stay alive (`nlink == 0`,
            // slab + link_a + link_b hold 3 strong inode references).
            root.unlink("a", false).unwrap();
            root.unlink("b", false).unwrap();
            assert!(observer.retired.lock().is_empty());

            // Deterministically interleave the two concurrent drops:
            // pause Thread A right after `release_inode` releases the slab lock
            // until Thread B completes its own `drop(link_b)`.
            let hook_armed = Arc::new(AtomicBool::new(true));
            let thread_a_paused = Arc::new(Barrier::new(2));
            let thread_b_done = Arc::new((StdMutex::new(false), Condvar::new()));

            {
                let hook_armed = hook_armed.clone();
                let thread_a_paused = thread_a_paused.clone();
                let thread_b_done = thread_b_done.clone();
                mem_fs.set_after_release_unlock_hook(Some(Arc::new(move |ino| {
                    if ino == old_ino && hook_armed.swap(false, Ordering::AcqRel) {
                        thread_a_paused.wait();
                        let (lock, cvar) = &*thread_b_done;
                        let mut done = lock.lock().unwrap();
                        while !*done {
                            done = cvar.wait(done).unwrap();
                        }
                    }
                })));
            }

            let handle_a = std::thread::spawn(move || {
                drop(link_a);
            });

            // Wait until Thread A is paused right after unlocking `inodes`.
            thread_a_paused.wait();

            // Thread B drops the second alias while Thread A is still paused.
            drop(link_b);
            {
                let (lock, cvar) = &*thread_b_done;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            handle_a.join().unwrap();
            mem_fs.set_after_release_unlock_hook(None);

            // Both aliases are closed: retirement must have fired exactly once
            // and inode quota must be fully reclaimed.
            assert_eq!(
                core::mem::take(&mut *observer.retired.lock()),
                alloc::vec![(fs_id, InodeId::new(old_ino))],
                "concurrent last drop of hardlink aliases must retire inode exactly once"
            );
            assert_eq!(
                fs.stat().unwrap().free_file_count,
                free_empty,
                "inode quota must be reclaimed after both aliases close"
            );

            // Holding the identity token prevents slab inode number reuse.
            let fresh = root.create("c", CreateSpec::Regular, attr).unwrap();
            assert_ne!(
                fresh.inode(),
                old_ino,
                "inode number must not be reused while identity token is held"
            );

            // Releasing the token makes the retired slab slot reusable again.
            drop(token);
            let reused = root.create("d", CreateSpec::Regular, attr).unwrap();
            assert_eq!(
                reused.inode(),
                old_ino,
                "inode number should be reusable after identity token drops"
            );

            drop(fresh);
            drop(reused);
            drop(root);
            drop(mount);
            drop(mem_fs);
            drop(fs);
        });
    }
}
