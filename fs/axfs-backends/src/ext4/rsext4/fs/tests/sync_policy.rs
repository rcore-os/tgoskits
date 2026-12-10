//! Persistence policies exercise real VFS operations and real ext4 barriers.

use ax_fs_ng::file::{FileBackend, OpenOptions};
use axfs_ng_vfs::{
    FileRangeOperation, Location, MetadataUpdate, Mountpoint, NodePermission, PreallocationMode,
    UnlinkOutcome, WritebackPolicy,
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
    let file = create_file(&root, "synchronous-parent");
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
    assert_eq!(handle.write_at(b"persist".as_slice(), 0), Ok(7));
    assert!(flushes.load(Ordering::Relaxed) > before);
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
            assert_eq!(writing_filesystem.cached_writes.active_count(), 1);
            Ok(())
        });
        assert_eq!(handle.write_at(b"persist".as_slice(), 0), Ok(7));
        probe.finish();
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

        assert_eq!(
            handle
                .backend()
                .unwrap()
                .operate_range(1, 4096, FileRangeOperation::InsertRange,),
            Err(axfs_ng_vfs::VfsError::InvalidInput)
        );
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
    for conditional in [false, true] {
        let (filesystem, root, _) = background_mount();
        let file = create_file(&root, "victim");
        let other_link = root.link("retained", &file).unwrap();
        let dir = root.entry().as_dir().unwrap();
        let observed = dir.lookup("victim").unwrap();
        set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
        filesystem.sync_to_disk().unwrap();

        let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
        if conditional {
            assert!(matches!(
                root.unlink_observed("victim", &observed, false),
                Ok(UnlinkOutcome::Removed(Err(VfsError::Io)))
            ));
        } else {
            assert_eq!(root.unlink("victim", false), Err(VfsError::Io));
        }
        probe.finish();

        assert!(matches!(dir.lookup("victim"), Err(VfsError::NotFound)));
        assert!(!observed.is_linked());
        let retained = root.lookup_no_follow("retained").unwrap();
        assert!(retained.ptr_eq(&other_link));
        assert_eq!(retained.inode(), file.inode());
        assert_eq!(file.metadata().unwrap().nlink, 1);
    }
}

#[test]
fn rename_reports_committed_move_separately_from_directory_sync_error() {
    use axfs_ng_vfs::{DirNodeOps, RenameCommit, RenameOptions, path::ValidatedName};

    let (filesystem, root, _) = background_mount();
    let file = create_file(&root, "original");
    let directory = root.entry().as_dir().unwrap();
    let inode: Arc<Inode> = root.entry().downcast().unwrap();

    let mut effect = None;
    inode
        .rename_with_effect(
            "original",
            directory,
            "original",
            RenameOptions::REPLACE,
            |commit| {
                assert!(effect.replace(commit).is_none());
            },
        )
        .unwrap();
    assert_eq!(effect, Some(RenameCommit::Unchanged));
    assert!(matches!(
        inode.rename_with_effect(
            "original",
            directory,
            "moved",
            RenameOptions::WHITEOUT,
            |_| {
                panic!("uncommitted rename published an effect");
            }
        ),
        Err(VfsError::OperationNotSupported)
    ));

    set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
    filesystem.sync_to_disk().unwrap();
    let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
    let mut effect = None;
    let status = inode.rename_with_effect(
        "original",
        directory,
        "moved",
        RenameOptions::REPLACE,
        |commit| {
            assert!(effect.replace(commit).is_none());
        },
    );
    probe.finish();
    assert_eq!(
        effect,
        Some(RenameCommit::Moved {
            source: file.inode(),
            replaced: None
        })
    );
    assert_eq!(status, Err(VfsError::Io));
    // Exercise the backend contract separately from VFS cache publication.
    assert!(matches!(
        inode.lookup(ValidatedName::parse("original").unwrap()),
        Err(VfsError::NotFound)
    ));
    let moved = inode
        .lookup(ValidatedName::parse("moved").unwrap())
        .unwrap();
    assert_eq!(moved.inode(), file.inode());
}

#[cfg(feature = "host-test")]
#[test]
fn copy_up_leaves_the_published_upper_when_directory_sync_fails() {
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        for reuse_work_slot in [false, true] {
            let (filesystem, root, _) = background_mount_with_ordering(false);
            crate::overlay::assert_copy_up_after_publish_failure(
                &root,
                reuse_work_slot,
                |work, from, upper, to, options| {
                    set_inode_flags(&filesystem, upper, InodeFlags::DIRECTORY_SYNC);
                    if reuse_work_slot {
                        // Inject the same completion status at the report
                        // boundary after a real move. A device fault can
                        // abort this journal and make slot reuse impossible.
                        let mut report = work.rename_with_report(from, upper, to, options)?;
                        assert_eq!(report.status, Ok(()));
                        report.status = Err(VfsError::Io);
                        Ok(report)
                    } else {
                        let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
                        let report = work.rename_with_report(from, upper, to, options);
                        probe.finish();
                        report
                    }
                },
            );
        }
    });
}

#[test]
fn rename_publishes_committed_regular_file_names_even_when_directory_sync_fails() {
    use RenameSlotEffect::{Rebound, Unchanged, Vacated};
    use ax_fs_ng::file::CachedFile;
    use axfs_ng_vfs::{RenameCommit, RenameOptions, RenameSlotEffect};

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
            let unchanged = root
                .rename_with_report("source", &root, "alias", RenameOptions::REPLACE)
                .unwrap();
            assert_eq!(unchanged.status, Ok(()));
            assert_eq!(unchanged.commit, Some(RenameCommit::Unchanged));
            assert!(matches!(unchanged.slots, [Unchanged, Unchanged]));
            assert!(unchanged.moves.iter().all(Option::is_none));
            assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
            assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));
            let refused = root
                .rename_with_report("source", &root, "whiteout", RenameOptions::WHITEOUT)
                .unwrap();
            assert_eq!(refused.status, Err(VfsError::OperationNotSupported));
            assert_eq!(refused.commit, None);
            assert!(
                refused
                    .slots
                    .iter()
                    .all(|slot| matches!(slot, RenameSlotEffect::Unknown))
            );
            assert!(refused.moves.iter().all(Option::is_none));
            assert!(matches!(
                root.rename_with_report("missing", &root, "target", RenameOptions::REPLACE),
                Err(VfsError::NotFound)
            ));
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
            let report = root
                .rename_with_report("source", &root, "target", options)
                .unwrap();
            assert_eq!(report.status, Err(VfsError::Io));
            assert_eq!(
                report.commit,
                Some(if options.exchange() {
                    RenameCommit::Exchanged {
                        source: source_inode,
                        target: target.as_ref().unwrap().inode(),
                    }
                } else {
                    RenameCommit::Moved {
                        source: source_inode,
                        replaced: target.as_ref().map(|entry| entry.inode()),
                    }
                }),
            );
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
            assert!(report.moves.iter().all(Option::is_none));
            let [source_effect, target_effect] = &report.slots;
            assert!(matches!(
                target_effect,
                Rebound { previous, current }
                    if current.ptr_eq(&source)
                        && match (previous, &target) {
                            (Some(previous), Some(target)) => previous.ptr_eq(target),
                            (None, None) => true,
                            _ => false,
                        }
            ));
            if options.exchange() {
                assert!(matches!(
                    source_effect,
                    Rebound { previous: Some(previous), current }
                        if previous.ptr_eq(&source) && current.ptr_eq(target.as_ref().unwrap())
                ));
            } else {
                assert!(matches!(source_effect, Vacated { previous } if previous.ptr_eq(&source)));
            }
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
    // This assembly models ext4 over an endpoint whose callbacks cannot
    // satisfy the ordered namespace gate's non-reentrancy contract.
    let (filesystem, root, _) = background_mount_with_ordering(false);
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let source = root.create("source", CreateSpec::Directory, attr).unwrap();
    let target = root.create("target", CreateSpec::Directory, attr).unwrap();
    set_inode_flags(&filesystem, &root, InodeFlags::DIRECTORY_SYNC);
    filesystem.sync_to_disk().unwrap();
    let probe = super::namespace::watch_flush(|| Err(BlockError::Io));
    let report = root
        .rename_with_report(
            "source",
            &root,
            "target",
            axfs_ng_vfs::RenameOptions::REPLACE,
        )
        .unwrap();
    assert_eq!(report.status, Err(VfsError::Io));
    probe.finish();
    assert!(matches!(
        root.lookup_no_follow("source"),
        Err(VfsError::NotFound)
    ));
    let current = root.lookup_no_follow("target").unwrap();
    assert!(!current.ptr_eq(&target));
    assert_eq!(current.inode(), source.inode());
    let (previous, replacement) = report.moves[0].as_ref().expect("verified move");
    assert!(previous.ptr_eq(&source));
    assert!(replacement.ptr_eq(&current));
    // Compatibility wrappers retain historical relations; removing a
    // lookup binding does not publish ordered dentry state for them.
    assert!(source.entry().is_linked());
    assert!(target.entry().is_linked());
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
    background_mount_with_ordering(true)
}

pub(super) fn background_mount_with_ordering(
    ordered_names: bool,
) -> (Arc<Ext4Filesystem>, Location, Arc<AtomicUsize>) {
    let (mut filesystem, flushes) = test_filesystem(false);
    if !ordered_names {
        filesystem.ordered_names = None;
    }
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

fn set_inode_flags(filesystem: &Ext4Filesystem, location: &Location, flags: InodeFlags) {
    let number = InodeNumber::new(location.inode() as u32).unwrap();
    filesystem
        .with_writeback_progress(|state| {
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
    filesystem.sync_to_disk().unwrap();
}
