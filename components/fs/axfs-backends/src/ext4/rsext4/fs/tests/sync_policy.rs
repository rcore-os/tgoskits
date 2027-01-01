//! Persistence policies exercise real VFS operations and real ext4 barriers.

use ax_fs_ng::file::{FileBackend, OpenOptions};
use axfs_ng_vfs::{
    FileRangeOperation, Location, MetadataUpdate, Mountpoint, NodePermission, PreallocationMode,
    RemoveEffect, RenameOptions, SlotAfter, WritebackPolicy,
};
use rsext4::{InodeFlags, InodeMetadataUpdate};

use super::*;

#[test]
fn ordinary_namespace_and_metadata_changes_do_not_force_a_commit() {
    let (filesystem, root, flushes) = background_mount();
    let before = flushes.load(Ordering::Relaxed);
    let file = create_file(&root, "original");
    file.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o640)),
        ..Default::default()
    })
    .unwrap();
    let link = root.link("linked", &file).unwrap();
    root.rename("linked", &root, "renamed").unwrap();
    root.unlink("renamed", false).unwrap();
    let symlink = root
        .create(
            "symbolic",
            CreateSpec::Symlink { target: "original" },
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    assert_eq!(flushes.load(Ordering::Relaxed), before);
    assert_eq!(file.metadata().unwrap().mode.bits(), 0o640);
    filesystem.sync_to_disk().unwrap();
    assert!(flushes.load(Ordering::Relaxed) > before);
    drop((link, symlink));
}

#[test]
fn synchronous_inode_metadata_and_directory_flags_force_commit() {
    let (filesystem, root, flushes) = background_mount();
    set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
    let before = flushes.load(Ordering::Relaxed);
    let probe = watch_backend_commit(&filesystem);
    let file = create_file(&root, "synchronous-parent");
    probe.finish();
    assert!(flushes.load(Ordering::Relaxed) > before);

    set_inode_flags(&filesystem, &file, InodeFlags::SYNC);
    let before = flushes.load(Ordering::Relaxed);
    file.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o600)),
        ..Default::default()
    })
    .unwrap();
    assert!(flushes.load(Ordering::Relaxed) > before);
    assert!(
        file.entry()
            .writeback_policy()
            .unwrap()
            .contains(WritebackPolicy::SYNCHRONOUS)
    );

    let handle = OpenOptions::new()
        .write(true)
        .direct(true)
        .open_loc(file)
        .unwrap()
        .into_file()
        .unwrap();
    let before = flushes.load(Ordering::Relaxed);
    let probe = watch_backend_commit(&filesystem);
    assert_eq!(handle.write_at(b"persist".as_slice(), 0), Ok(7));
    probe.finish();
    assert!(flushes.load(Ordering::Relaxed) > before);
}

fn watch_backend_commit(filesystem: &Arc<Ext4Filesystem>) -> super::namespace::FlushProbe {
    let filesystem = filesystem.clone();
    super::namespace::watch_flush(move || {
        // Interrupt the drain from the writer's device callback. Waiting
        // for this very stack to leave would deadlock the test.
        let interrupted = rsext4::Ext4Error::timeout();
        let admission = &filesystem.admission;
        assert_eq!(
            admission.close_and_drain_with(|| {
                assert_eq!(admission.active_count(), 1);
                assert!(matches!(
                    filesystem.admit_operation(),
                    Err(VfsError::ResourceBusy)
                ));
                Err(interrupted)
            }),
            Err(interrupted)
        );
        Ok(())
    })
}

#[test]
fn synchronous_inode_cached_mutations_hold_admission_until_commit() {
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        let (filesystem, root, flushes) = background_mount();
        let file = create_file(&root, "cached-sync");
        let initial = OpenOptions::new()
            .write(true)
            .direct(true)
            .open_loc(file.clone())
            .unwrap()
            .into_file()
            .unwrap();
        assert_eq!(initial.write_at(b"initial".as_slice(), 0), Ok(7));
        filesystem.sync_to_disk().unwrap();
        set_inode_flags(&filesystem, &file, InodeFlags::SYNC);
        let handle = OpenOptions::new()
            .write(true)
            .append(true)
            .open_loc(file)
            .unwrap()
            .into_file()
            .unwrap();
        let before = flushes.load(Ordering::Relaxed);
        let writing_filesystem = filesystem.clone();
        let probe = super::namespace::watch_flush(move || {
            let admission = &writing_filesystem.cached_writes;
            // This flush is still on the synchronous cached writer's stack.
            // Simulate a failed wait, not a blocking self-join. Closure must
            // observe that writer and exclude another one until rollback.
            let interrupted = rsext4::Ext4Error::timeout();
            assert_eq!(
                admission.close_and_drain_with(|| {
                    assert_eq!(admission.active_count(), 1);
                    assert_eq!(
                        axfs_ng_vfs::CachedWriteGuard::acquire(&*writing_filesystem).unwrap_err(),
                        VfsError::ResourceBusy
                    );
                    Err(interrupted)
                }),
                Err(interrupted)
            );
            Ok(())
        });
        assert_eq!(handle.write_at(b"persist".as_slice(), 0), Ok(7));
        probe.finish();
        assert_eq!(filesystem.cached_writes.active_count(), 0);
        assert!(flushes.load(Ordering::Relaxed) > before);
        let FileBackend::Cached(cached) = handle.backend().unwrap() else {
            panic!("regular file should use the cached backend");
        };
        assert!(cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

        let writing_filesystem = filesystem.clone();
        let probe = super::namespace::watch_flush(move || {
            assert_eq!(writing_filesystem.cached_writes.active_count(), 1);
            Ok(())
        });
        assert_eq!(handle.write(b"!".as_slice()), Ok(1));
        probe.finish();
        assert_eq!(handle.position(), Some(8));
        assert!(cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

        for (operation, expected_len) in [
            (
                FileRangeOperation::Allocate(PreallocationMode::ExtendSize),
                2 * 4096,
            ),
            (
                FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
                2 * 4096,
            ),
            (FileRangeOperation::InsertRange, 3 * 4096),
            (FileRangeOperation::CollapseRange, 2 * 4096),
            (FileRangeOperation::PunchHole, 2 * 4096),
        ] {
            let writing_filesystem = filesystem.clone();
            let probe = super::namespace::watch_flush(move || {
                assert_eq!(writing_filesystem.cached_writes.active_count(), 1);
                Ok(())
            });
            handle
                .backend()
                .unwrap()
                .operate_range(4096, 4096, operation)
                .unwrap();
            probe.finish();
            assert_eq!(cached.len(), expected_len);
            assert_eq!(filesystem.cached_writes.active_count(), 0);
        }

        let pin = cached.pin_page_or_insert(0).unwrap();
        assert_eq!(
            handle
                .backend()
                .unwrap()
                .operate_range(1, 4096, FileRangeOperation::InsertRange,),
            Err(axfs_ng_vfs::VfsError::InvalidInput)
        );
        drop(pin);
        filesystem.cached_writes.close_and_drain().unwrap();
        filesystem.cached_writes.reopen();
    });
}

#[test]
fn no_background_runtime_keeps_synchronous_namespace_completion() {
    let (filesystem, flushes) = test_filesystem(false);
    let (_, vfs) = publish_fixture(filesystem);
    let root = Mountpoint::new_root(&vfs).root_location();
    let before = flushes.load(Ordering::Relaxed);
    let file = create_file(&root, "fallback");
    assert!(flushes.load(Ordering::Relaxed) > before);
    assert_eq!(file.len(), Ok(0));
}

#[test]
fn unlink_publishes_removed_name_even_when_directory_sync_fails() {
    let (filesystem, root, _) = background_mount();
    let file = create_file(&root, "victim");
    let other_link = root.link("retained", &file).unwrap();
    let dir = root.entry().as_dir().unwrap();
    let observed = dir.lookup("victim").unwrap();
    set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
    filesystem.sync_to_disk().unwrap();

    let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
    let mut writer = filesystem.domain().write_namespace();
    assert!(
        dir.lookup_in(writer.access(), "victim")
            .unwrap()
            .ptr_eq(&observed)
    );
    let outcome = root.unlink_in(&mut writer, "victim", false);
    assert!(matches!(outcome.effect, RemoveEffect::Removed));
    assert_eq!(outcome.status, Err(VfsError::Io));
    drop(writer);
    probe.finish();

    assert!(matches!(dir.lookup("victim"), Err(VfsError::NotFound)));
    assert!(!observed.is_linked());
    let retained = root.lookup_no_follow("retained").unwrap();
    assert!(retained.ptr_eq(&other_link));
    assert_eq!(retained.inode(), file.inode());
    assert_eq!(file.metadata().unwrap().nlink, 1);
}

#[cfg(feature = "host-test")]
#[test]
fn copy_up_leaves_the_published_upper_when_directory_sync_fails() {
    // The overlay's report consumer must migrate with the production switch;
    // keep exercising the real copy-up path instead of synthesizing a report.
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        for reuse_work_slot in [false, true] {
            let (filesystem, root, _) = background_mount();
            crate::overlay::assert_copy_up_after_publish_failure(
                &root,
                reuse_work_slot,
                move |txn, work, from, upper, to, options| {
                    set_inode_flags(&filesystem, upper, InodeFlags::DIRECTORY_SYNC);
                    if reuse_work_slot {
                        // Inject the same completion status at the report
                        // boundary after a real move. A device fault can
                        // abort this journal and make slot reuse impossible.
                        let mut report = work.rename_in(txn, from, upper, to, options)?;
                        assert_eq!(report.status, Ok(()));
                        report.status = Err(VfsError::Io);
                        Ok(report)
                    } else {
                        let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
                        let report = work.rename_in(txn, from, upper, to, options).expect(
                            "overlay publication did not reach the ext4 completion boundary",
                        );
                        probe.finish();
                        Ok(report)
                    }
                },
            );
        }
    });
}

#[test]
fn rename_publishes_committed_regular_file_names_even_when_directory_sync_fails() {
    use ax_fs_ng::file::CachedFile;

    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        for (options, existing_target) in [
            (RenameOptions::REPLACE, false),
            (RenameOptions::REPLACE, true),
            (RenameOptions::EXCHANGE, true),
        ] {
            let (filesystem, root, _) = background_mount();
            let source = create_file(&root, "source");
            let source_inode = source.inode();
            let alias = root.link("alias", &source).unwrap();
            assert!(!source.ptr_eq(&alias));
            let mut writer = filesystem.domain().write_namespace();
            for name in ["source", "alias"] {
                let unchanged = root
                    .rename_in(&mut writer, "source", &root, name, RenameOptions::REPLACE)
                    .unwrap();
                assert_eq!(unchanged.status, Ok(()));
                assert!(matches!(unchanged.effect.source, SlotAfter::Source));
                assert!(matches!(
                    unchanged.effect.target,
                    SlotAfter::Source | SlotAfter::Target
                ));
            }
            drop(writer);
            assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
            assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));
            let mut writer = filesystem.domain().write_namespace();
            let refused = root
                .rename_in(
                    &mut writer,
                    "source",
                    &root,
                    "whiteout",
                    RenameOptions::WHITEOUT,
                )
                .unwrap();
            assert_eq!(refused.status, Err(VfsError::OperationNotSupported));
            assert!(matches!(refused.effect.source, SlotAfter::Source));
            assert!(matches!(refused.effect.target, SlotAfter::Absent));
            assert!(matches!(
                root.rename_in(
                    &mut writer,
                    "missing",
                    &root,
                    "target",
                    RenameOptions::REPLACE
                ),
                Err(VfsError::NotFound)
            ));
            drop(writer);
            assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
            assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));

            let target = existing_target.then(|| create_file(&root, "target"));
            let open_target = target.as_ref().map(|target| {
                let file = CachedFile::get_or_create(target.clone()).unwrap();
                file.write_at(b"target".as_slice(), 0).unwrap();
                file.sync(false).unwrap();
                file
            });
            set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
            filesystem.sync_to_disk().unwrap();

            // The source name, not an open file or an already opened alias,
            // owns these dirty pages before the rename.
            let cached = CachedFile::get_or_create(source.clone()).unwrap();
            cached.write_at(b"source".as_slice(), 0).unwrap();
            drop(cached);

            root.entry().as_dir().unwrap().clear_cached_entries();
            let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
            let mut writer = filesystem.domain().write_namespace();
            let outcome = root
                .rename_in(&mut writer, "source", &root, "target", options)
                .unwrap();
            assert_eq!(outcome.status, Err(VfsError::Io));
            assert!(matches!(outcome.effect.target, SlotAfter::Source));
            if options.exchange() {
                assert!(matches!(outcome.effect.source, SlotAfter::Target));
            } else {
                assert!(matches!(outcome.effect.source, SlotAfter::Absent));
            }
            drop(writer);
            probe.finish();

            root.entry().as_dir().unwrap().clear_cached_entries();
            let moved = root.lookup_no_follow("target").unwrap();
            assert!(moved.ptr_eq(&source), "rename lost the live source dentry");
            assert_eq!(
                moved.inode(),
                source_inode,
                "{options:?}, {existing_target}"
            );
            assert_eq!(source.entry().name().as_ref(), "target");
            let reopened = CachedFile::get_or_create(moved).unwrap();
            assert_eq!(reopened.dirty_pages_in_range(0, 1).unwrap(), [0]);
            let mut bytes = [0; 6];
            assert_eq!(reopened.read_at(&mut bytes[..], 0), Ok(6));
            assert_eq!(&bytes, b"source");
            assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));
            if options.exchange() {
                let exchanged = root.lookup_no_follow("source").unwrap();
                let prior_target = target.as_ref().unwrap();
                assert_eq!(exchanged.inode(), prior_target.inode());
                assert!(exchanged.ptr_eq(prior_target));
                assert_eq!(prior_target.entry().name().as_ref(), "source");
                assert!(
                    CachedFile::get_or_create(exchanged)
                        .unwrap()
                        .ptr_eq(open_target.as_ref().unwrap())
                );
            } else {
                if let Some(prior_target) = &target {
                    assert!(!prior_target.entry().is_linked());
                }
                assert!(matches!(
                    root.lookup_no_follow("source"),
                    Err(VfsError::NotFound)
                ));
            }
            if let Some(open_target) = open_target {
                assert_eq!(open_target.read_at(&mut bytes[..], 0), Ok(6));
                assert_eq!(&bytes, b"target");
            }
        }
    });
}

#[test]
fn committed_directory_rename_retires_old_slot_even_after_sync_error() {
    let (filesystem, root, _) = background_mount();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let source = root.create("source", CreateSpec::Directory, attr).unwrap();
    let target = root.create("target", CreateSpec::Directory, attr).unwrap();
    set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
    filesystem.sync_to_disk().unwrap();
    let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
    let mut writer = filesystem.domain().write_namespace();
    let outcome = root
        .rename_in(
            &mut writer,
            "source",
            &root,
            "target",
            RenameOptions::REPLACE,
        )
        .unwrap();
    assert_eq!(outcome.status, Err(VfsError::Io));
    assert!(matches!(outcome.effect.source, SlotAfter::Absent));
    assert!(matches!(outcome.effect.target, SlotAfter::Source));
    drop(writer);
    probe.finish();
    assert!(matches!(
        root.lookup_no_follow("source"),
        Err(VfsError::NotFound)
    ));
    assert!(root.lookup_no_follow("target").unwrap().ptr_eq(&source));
    assert!(source.entry().is_linked());
    assert!(!target.entry().is_linked());
    root.entry().as_dir().unwrap().clear_cached_entries();
    assert!(matches!(
        root.lookup_no_follow("source"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn open_unlinked_hardlink_reuses_dirty_cache_until_final_inode_retirement() {
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        let (filesystem, root, _) = background_mount();
        let file = create_file(&root, "original");
        let alias = root.link("alias", &file).unwrap();
        let cached = ax_fs_ng::file::CachedFile::get_or_create(file.clone()).unwrap();
        cached.write_at(b"retained".as_slice(), 0).unwrap();
        root.unlink("original", false).unwrap();
        root.unlink("alias", false).unwrap();

        let reopened = ax_fs_ng::file::CachedFile::get_or_create(alias).unwrap();
        assert!(cached.ptr_eq(&reopened));
        let mut bytes = [0; 8];
        assert_eq!(reopened.read_at(&mut bytes[..], 0), Ok(8));
        assert_eq!(&bytes, b"retained");
        assert_eq!(file.metadata().unwrap().nlink, 0);
        cached.sync(false).unwrap();
        filesystem.sync_to_disk().unwrap();
    });
}

pub(super) fn background_mount() -> (Arc<Ext4Filesystem>, Location, Arc<AtomicUsize>) {
    let (mut filesystem, flushes) = test_filesystem(false);
    filesystem
        .lock()
        .ext4
        .enable_background_writeback()
        .unwrap();
    filesystem.writeback = Writeback::new(true);
    let (filesystem, vfs) = publish_fixture(filesystem);
    let root = Mountpoint::new_root(&vfs).root_location();
    filesystem.sync_to_disk().unwrap();
    (filesystem, root, flushes)
}

fn create_file(root: &Location, name: &str) -> Location {
    root.create(
        name,
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
    .unwrap()
}

pub(super) fn set_inode_flags(filesystem: &Ext4Filesystem, location: &Location, flags: InodeFlags) {
    let number = InodeNumber::new(location.inode() as u32).unwrap();
    let _operation = filesystem.admit_operation().unwrap();
    filesystem
        .with_admitted_writeback_progress(|state| {
            let current = state.ext4.inode(number)?.flags;
            state.ext4.update_inode_metadata(
                number,
                InodeMetadataUpdate {
                    flags: Some(current | flags),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    filesystem.sync_admitted_to_disk().unwrap();
}
