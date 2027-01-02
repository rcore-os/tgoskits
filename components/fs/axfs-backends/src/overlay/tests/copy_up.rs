use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::{
    CreateSpec, DirectoryCursor, MetadataUpdate, Mountpoint, NamespaceOutcome, NodePermission,
    RemoveEffect, RenameEffect, RenameOptions, SlotAfter,
};

#[cfg(feature = "vfs")]
use super::support::create_whiteout;
use super::{
    super::{
        copy_up::{Temporary, open_read, open_write},
        directory::is_whiteout,
        *,
    },
    support::{ATTR, fail_after_rename, isolated_root, mark_opaque, seeded_overlay, tmpfs_in},
};

#[test]
fn copy_up_cleanup_only_unlinks_its_work_binding() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let temporary = work.create("copy", CreateSpec::Regular, ATTR).unwrap();
    work.rename("copy", &upper, "published").unwrap();
    // The reused name is a different dentry even when it links the same inode.
    let replacement = work.link("copy", &temporary).unwrap();
    assert_eq!(replacement.inode(), temporary.inode());
    assert!(!replacement.ptr_eq(&temporary));

    let domain = root.mountpoint().domain();
    let mut txn = domain.write_namespace();
    let owner = |location| Temporary {
        dir: work.clone(),
        name: "copy".into(),
        location,
    };
    owner(temporary.clone()).remove(&mut txn).unwrap();
    assert!(
        work.lookup_no_follow_in(txn.access(), "copy")
            .unwrap()
            .ptr_eq(&replacement)
    );
    assert!(
        upper
            .lookup_no_follow_in(txn.access(), "published")
            .unwrap()
            .ptr_eq(&temporary)
    );
    owner(replacement).remove(&mut txn).unwrap();
    assert!(matches!(
        work.lookup_no_follow_in(txn.access(), "copy"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn copy_up_retains_the_published_upper_even_when_the_name_moves_again() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let directory = merged.entry().downcast::<OverlayDir>().unwrap();
    *directory.fs.fault.lock() = Some(Box::new(|txn, work, from, upper, to, options| {
        let report = work.rename_in(txn, from, upper, to, options)?;
        report.status?;
        upper
            .rename_in(txn, to, upper, "renamed", RenameOptions::REPLACE)?
            .status?;
        Ok(report)
    }));
    let held = merged.lookup_no_follow("payload").unwrap();
    let writer = open_write(held.clone()).unwrap();
    assert_eq!(writer.write_at(b"held".as_slice(), 0), Ok(4));
    assert!(matches!(
        upper.lookup_no_follow("payload"),
        Err(VfsError::NotFound)
    ));
    let installed = upper.lookup_no_follow("renamed").unwrap();
    assert!(
        backing_entry(held.entry())
            .unwrap()
            .ptr_eq(installed.entry())
    );
    let fresh = merged.lookup_no_follow("payload").unwrap();
    assert!(!fresh.ptr_eq(&held));
    assert_eq!(fresh.len(), Ok(0));
    assert!(!work.entry().as_dir().unwrap().has_children().unwrap());
}

#[test]
fn open_regular_file_keeps_its_upper_after_rename_and_unlink() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let original = upper.create("original", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(original.clone())
            .unwrap()
            .write_at(b"abc".as_slice(), 0)
            .unwrap(),
        3
    );
    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let selected = merged.lookup_no_follow("original").unwrap();
    assert!(
        backing_entry(selected.entry())
            .unwrap()
            .ptr_eq(original.entry())
    );
    let reader = open_read(selected.clone()).unwrap();
    let writer = open_write(selected).unwrap();

    merged.rename("original", &merged, "new").unwrap();
    upper.entry().as_dir().unwrap().clear_cached_entries();
    assert!(matches!(
        merged.lookup_no_follow("original"),
        Err(VfsError::NotFound)
    ));
    assert!(upper.lookup_no_follow("new").unwrap().ptr_eq(&original));
    assert_eq!(writer.write_at(b"d".as_slice(), 3).unwrap(), 1);
    let fresh = open_read(merged.lookup_no_follow("new").unwrap()).unwrap();
    let mut bytes = [0; 4];
    assert_eq!(fresh.read_at(&mut bytes[..], 0).unwrap(), 4);
    assert_eq!(&bytes, b"abcd");
    drop(fresh);

    merged.unlink("new", false).unwrap();
    assert!(matches!(
        merged.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));
    bytes.fill(0);
    assert_eq!(reader.read_at(&mut bytes[..], 0).unwrap(), 4);
    assert_eq!(&bytes, b"abcd");
}

#[test]
fn borrowed_upper_replacement_does_not_retarget_open_file() {
    let _pages = lock_test_page_provider();
    let (filesystem, _) = crate::memory::MemoryFs::create(
        &VfsDomain::new(),
        axfs_ramfs::MemoryKind::Ramfs,
        ax_fs_ng::file::resident_file,
    );
    let root = Mountpoint::new_root(&filesystem).root_location();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let directory = upper.create("sub", CreateSpec::Directory, ATTR).unwrap();
    let original = directory
        .create("payload", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(original).unwrap().write_at(b"old".as_slice(), 0),
        Ok(3)
    );

    let overlay = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&overlay).root_location();
    let select = || {
        merged
            .lookup_no_follow("sub")
            .unwrap()
            .lookup_no_follow("payload")
            .unwrap()
    };
    let selected = select();
    let reader = open_read(selected.clone()).unwrap();
    let writer = open_write(selected).unwrap();

    directory.rename("payload", &directory, "moved").unwrap();
    let replacement = directory
        .create("payload", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(replacement)
            .unwrap()
            .write_at(b"new".as_slice(), 0),
        Ok(3)
    );

    let mut bytes = [0; 3];
    assert_eq!(reader.read_at(&mut bytes[..], 0), Ok(3));
    assert_eq!(&bytes, b"old");
    assert_eq!(writer.write_at(b"own".as_slice(), 0), Ok(3));
    for (file, expected) in [
        (
            open_read(directory.lookup_no_follow("moved").unwrap()).unwrap(),
            b"own",
        ),
        (open_read(select()).unwrap(), b"new"),
    ] {
        assert_eq!(file.read_at(&mut bytes[..], 0), Ok(3));
        assert_eq!(&bytes, expected);
    }
}

#[test]
fn prepared_file_data_keeps_selected_backing_through_copy_up_and_name_reuse() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let lower_dir = lower.create("sub", CreateSpec::Directory, ATTR).unwrap();
    let upper_dir = upper.create("sub", CreateSpec::Directory, ATTR).unwrap();
    upper
        .create("outer-work", CreateSpec::Directory, ATTR)
        .unwrap();
    let lower_file = lower_dir
        .create("payload", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_file)
            .unwrap()
            .write_at(b"old".as_slice(), 0),
        Ok(3)
    );

    let overlay = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower.clone()],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&overlay);
    let select = || {
        mount
            .root_location()
            .lookup_no_follow("sub")
            .unwrap()
            .lookup_no_follow("payload")
            .unwrap()
    };
    let selected = select();
    let ino = selected.metadata().unwrap().inode;
    let lower_data = prepare_file_data(&open_read(selected.clone()).unwrap(), false).unwrap();
    assert_eq!(
        lower_data.write_at(b"!", 0),
        Err(VfsError::BadFileDescriptor)
    );
    assert!(matches!(
        upper_dir.lookup_no_follow("payload"),
        Err(VfsError::NotFound)
    ));

    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .open_loc(selected.clone())
        .unwrap()
        .into_file()
        .unwrap();
    assert!(matches!(
        FileDataHandle::from_prepared_backing(&opened),
        Err(VfsError::OperationNotSupported)
    ));
    let upper_data = prepare_file_data(&opened, true).unwrap();
    assert_eq!(selected.metadata().unwrap().inode, ino);
    drop(opened);
    let installed = upper_dir.lookup_no_follow("payload").unwrap();
    assert!(
        backing_entry(selected.entry())
            .unwrap()
            .ptr_eq(installed.entry())
    );

    let middle = mount.root_location();
    let outer = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(middle.lookup_no_follow("sub").unwrap()),
            work_dir: Some(middle.lookup_no_follow("outer-work").unwrap()),
        },
    )
    .unwrap();
    let outer_mount = Mountpoint::new_root(&outer);
    let layered = open_write(
        outer_mount
            .root_location()
            .lookup_no_follow("payload")
            .unwrap(),
    )
    .unwrap();
    let layered_data = prepare_file_data(&layered, true).unwrap();
    drop(layered);

    upper_dir.rename("payload", &upper_dir, "moved").unwrap();
    let replacement = upper_dir
        .create("payload", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(replacement)
            .unwrap()
            .write_at(b"new".as_slice(), 0),
        Ok(3)
    );
    assert_eq!(layered_data.write_at(b"own", 0), Ok(3));
    upper_data.sync(false).unwrap();
    outer_mount.set_readonly(true).unwrap();
    assert_eq!(
        layered_data.write_at(b"!", 0),
        Err(VfsError::ReadOnlyFilesystem)
    );
    // A readonly outer layer is not part of a separately opened inner handle.
    assert_eq!(upper_data.write_at(b"own", 0), Ok(3));
    outer_mount.set_readonly(false).unwrap();
    mount.set_readonly(true).unwrap();
    assert_eq!(
        layered_data.write_at(b"!", 0),
        Err(VfsError::ReadOnlyFilesystem)
    );
    assert_eq!(
        upper_data.write_at(b"!", 0),
        Err(VfsError::ReadOnlyFilesystem)
    );

    let mut bytes = [0; 3];
    for (handle, expected) in [(lower_data, b"old"), (upper_data, b"own")] {
        assert_eq!(handle.read_at(&mut bytes, 0), Ok(3));
        assert_eq!(&bytes, expected);
    }
    for (location, expected) in [(installed, b"own"), (select(), b"new")] {
        assert_eq!(
            open_read(location).unwrap().read_at(&mut bytes[..], 0),
            Ok(3)
        );
        assert_eq!(&bytes, expected);
    }
}

#[test]
fn lower_directory_copy_up_does_not_mutate_replacement_at_old_name() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    lower.create("sub", CreateSpec::Directory, ATTR).unwrap();
    let fs = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower.clone()],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&fs).root_location();
    let held = merged.lookup_no_follow("sub").unwrap();
    let original_mode = held.metadata().unwrap().mode.bits();
    lower.rename("sub", &lower, "moved").unwrap();
    let replacement = lower.create("sub", CreateSpec::Directory, ATTR).unwrap();

    assert_eq!(
        held.update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o700)),
            ..Default::default()
        }),
        Err(VfsError::NotFound)
    );
    assert_eq!(
        held.metadata().unwrap().mode.bits(),
        replacement.metadata().unwrap().mode.bits()
    );
    assert!(matches!(
        upper.lookup_no_follow("sub"),
        Err(VfsError::NotFound)
    ));

    // A fresh selection can still copy up the new directory. The old handle
    // continues to expose the metadata of the moved lower object.
    let fresh = merged.lookup_no_follow("sub").unwrap();
    let inode = fresh.inode();
    fresh
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o700)),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(fresh.metadata().unwrap().inode, inode);
    assert_eq!(held.metadata().unwrap().mode.bits(), original_mode);
    assert_eq!(
        upper
            .lookup_no_follow("sub")
            .unwrap()
            .metadata()
            .unwrap()
            .mode
            .bits(),
        0o700
    );
}

#[test]
fn lower_file_keeps_its_own_published_copy_after_rename_and_name_reuse() {
    let _pages = lock_test_page_provider();
    for completion in [Ok(()), Err(VfsError::Io)] {
        let root = isolated_root();
        let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
        let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
        let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
        let source = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(source.clone())
                .unwrap()
                .write_at(b"old".as_slice(), 0),
            Ok(3)
        );
        let filesystem = new_overlayfs(
            root.mountpoint().domain(),
            OverlayOptions {
                lower_dirs: alloc::vec![lower],
                upper_dir: Some(upper.clone()),
                work_dir: Some(work),
            },
        )
        .unwrap();
        let merged = Mountpoint::new_root(&filesystem).root_location();
        let selected = merged.lookup_no_follow("payload").unwrap();
        let separately_selected = merged.lookup_no_follow("payload").unwrap();
        assert!(selected.ptr_eq(&separately_selected));
        let old_reader = open_read(separately_selected).unwrap();
        let old_writer = open_write(selected.clone()).unwrap();

        let expected = if let Err(error) = completion {
            // Commit a real ordered upper rename, then fail its completion.
            let overlay = selected.entry().downcast::<OverlayFile>().unwrap();
            let read_during_publish = open_read(selected.clone()).unwrap();
            *overlay.fs.fault.lock() =
                Some(Box::new(move |txn, work, from, upper, to, options| {
                    // The old data remains readable while the same writer is held.
                    let mut bytes = [0; 3];
                    assert_eq!(read_during_publish.read_at(&mut bytes[..], 0), Ok(3));
                    assert_eq!(&bytes, b"old");
                    let mut report = fail_after_rename(txn, work, from, upper, to, options)?;
                    report.status = Err(error);
                    Ok(report)
                }));
            assert_eq!(old_writer.write_at(b"?".as_slice(), 0), Err(VfsError::Io));
            b"old!"
        } else {
            assert_eq!(old_writer.write_at(b"own".as_slice(), 0), Ok(3));
            b"own!"
        };
        let installed = upper.lookup_no_follow("payload").unwrap();
        merged.rename("payload", &merged, "moved").unwrap();
        assert!(is_whiteout(&upper.lookup_no_follow("payload").unwrap()).unwrap());
        let replacement = merged.create("payload", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(replacement.clone())
                .unwrap()
                .write_at(b"new".as_slice(), 0),
            Ok(3)
        );

        assert_eq!(old_writer.write_at(b"!".as_slice(), 3), Ok(1));
        let moved = upper.lookup_no_follow("moved").unwrap();
        assert!(moved.ptr_eq(&installed));
        for reader in [old_reader, open_read(moved).unwrap()] {
            let mut bytes = [0; 4];
            assert_eq!(reader.read_at(&mut bytes[..], 0), Ok(4));
            assert_eq!(&bytes, expected);
        }
        for (location, expected) in [(replacement, b"new"), (source, b"old")] {
            let mut bytes = [0; 4];
            assert_eq!(
                open_read(location).unwrap().read_at(&mut bytes[..], 0),
                Ok(3)
            );
            assert_eq!(&bytes[..3], expected);
        }
    }
}

#[test]
fn rejected_borrowed_mutations_keep_the_visible_lower_backing_shared() {
    let _pages = lock_test_page_provider();
    let lower = isolated_root();
    let upper_fs = tmpfs_in(lower.mountpoint().domain(), core::num::NonZeroU64::new(4));
    let root = Mountpoint::new_root(&upper_fs).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    upper.create("source", CreateSpec::Regular, ATTR).unwrap();
    let original = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(original).unwrap().write_at(b"old".as_slice(), 0),
        Ok(3)
    );
    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let reader = open_read(merged.lookup_no_follow("payload").unwrap()).unwrap();
    let writer = open_write(merged.lookup_no_follow("payload").unwrap()).unwrap();

    // No inode remains for the whiteout; no layer binding changed.
    assert_eq!(merged.unlink("payload", false), Err(VfsError::StorageFull));
    let after_unlink = open_read(merged.lookup_no_follow("payload").unwrap()).unwrap();
    upper.mountpoint().set_readonly(true).unwrap();
    assert_eq!(
        merged.rename("source", &merged, "payload"),
        Err(VfsError::ReadOnlyFilesystem)
    );
    let after_rename = open_read(merged.lookup_no_follow("payload").unwrap()).unwrap();
    upper.mountpoint().set_readonly(false).unwrap();
    merged.unlink("source", false).unwrap();

    assert_eq!(writer.write_at(b"new".as_slice(), 0), Ok(3));
    assert!(upper.lookup_no_follow("payload").is_ok());
    let fresh = open_read(merged.lookup_no_follow("payload").unwrap()).unwrap();
    for reader in [reader, after_unlink, after_rename, fresh] {
        let mut bytes = [0; 3];
        assert_eq!(reader.read_at(&mut bytes[..], 0), Ok(3));
        assert_eq!(&bytes, b"new");
    }
}

#[test]
fn unlinked_lower_handles_copy_into_one_private_object() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source).unwrap().write_at(b"old".as_slice(), 0),
        Ok(3)
    );
    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let old = merged.lookup_no_follow("payload").unwrap();
    let reader = open_read(merged.lookup_no_follow("payload").unwrap()).unwrap();
    let writer = open_write(old).unwrap();
    merged.unlink("payload", false).unwrap();
    let replacement = merged.create("payload", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(replacement.clone())
            .unwrap()
            .write_at(b"new".as_slice(), 0),
        Ok(3)
    );
    assert_eq!(writer.write_at(b"own".as_slice(), 0), Ok(3));
    let mut bytes = [0; 3];
    assert_eq!(reader.read_at(&mut bytes[..], 0), Ok(3));
    assert_eq!(&bytes, b"own");
    assert_eq!(
        open_read(replacement).unwrap().read_at(&mut bytes[..], 0),
        Ok(3)
    );
    assert_eq!(&bytes, b"new");
    assert!(!work.entry().as_dir().unwrap().has_children().unwrap());
}

#[test]
fn opaque_overlay_publishes_merged_replace_even_after_completion_error() {
    let _pages = lock_test_page_provider();
    let filesystem = seeded_overlay(
        &[("source", b"hidden"), ("lower-only", b"hidden")],
        &[("source", b"live"), ("target", b"old")],
        true,
    )
    .unwrap();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let source = root.lookup_no_follow("source").unwrap();
    let replaced = root.lookup_no_follow("target").unwrap();
    let old_target = open_read(replaced.clone()).unwrap();
    let source_writer = open_write(source.clone()).unwrap();
    let original = backing_entry(source.entry()).unwrap();

    let overlay = root.entry().downcast::<OverlayDir>().unwrap();
    *overlay.fs.fault.lock() = Some(Box::new(fail_after_rename));
    let mut txn = root.mountpoint().domain().write_namespace();
    let report = root
        .rename_in(&mut txn, "source", &root, "target", RenameOptions::REPLACE)
        .unwrap();
    assert_eq!(report.status, Err(VfsError::Io));
    assert!(matches!(report.effect.source, SlotAfter::Absent));
    assert!(matches!(report.effect.target, SlotAfter::Source));
    drop(txn);
    root.entry().as_dir().unwrap().clear_cached_entries();
    assert!(!replaced.entry().is_linked());
    let target = root.lookup_no_follow("target").unwrap();
    assert!(target.ptr_eq(&source));
    assert!(backing_entry(target.entry()).unwrap().ptr_eq(&original));
    for hidden in ["source", "lower-only", OPAQUE_MARKER_NAME] {
        assert!(matches!(
            root.lookup_no_follow(hidden),
            Err(VfsError::NotFound)
        ));
    }
    let mut names = Vec::new();
    root.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
        names.push(name.to_vec());
        true
    })
    .unwrap();
    assert_eq!(names, [b"target".to_vec()]);
    assert_eq!(source_writer.write_at(b"!".as_slice(), 4), Ok(1));
    let mut bytes = [0; 5];
    assert_eq!(open_read(target).unwrap().read_at(&mut bytes[..], 0), Ok(5));
    assert_eq!(&bytes, b"live!");
    assert_eq!(old_target.read_at(&mut bytes[..], 0), Ok(3));
    assert_eq!(&bytes[..3], b"old");
}

#[test]
fn unlink_atomically_hides_lower_even_when_marker_completion_fails() {
    let _pages = lock_test_page_provider();
    for upper_visible in [false, true] {
        let upper: &[(&str, &[u8])] = if upper_visible {
            &[("victim", b"upper")]
        } else {
            &[]
        };
        let filesystem =
            seeded_overlay(&[("victim", b"lower"), ("other", b"lower")], upper, false).unwrap();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let old = root.lookup_no_follow("victim").unwrap();
        let reader = open_read(old.clone()).unwrap();
        let writer = open_write(old.clone()).unwrap();
        assert!(root.lookup_no_follow("other").is_ok());
        let overlay = root.entry().downcast::<OverlayDir>().unwrap();
        *overlay.fs.fault.lock() = Some(Box::new(fail_after_rename));
        let mut txn = root.mountpoint().domain().write_namespace();
        let report = root.unlink_in(&mut txn, "victim", false);
        assert!(matches!(report.effect, RemoveEffect::Removed));
        assert_eq!(report.status, Err(VfsError::Io));
        drop(txn);
        assert!(!old.entry().is_linked());
        root.entry().as_dir().unwrap().clear_cached_entries();
        assert!(matches!(
            root.lookup_no_follow("victim"),
            Err(VfsError::NotFound)
        ));
        assert!(
            is_whiteout(&overlay.upper().unwrap().lookup_no_follow("victim").unwrap()).unwrap()
        );
        assert!(overlay.lowers()[0].lookup_no_follow("victim").is_ok());
        assert!(
            !overlay
                .fs
                .work_dir
                .as_ref()
                .unwrap()
                .entry()
                .as_dir()
                .unwrap()
                .has_children()
                .unwrap()
        );
        let mut names = Vec::new();
        root.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
        assert_eq!(names, [b"other".to_vec()]);
        assert_eq!(writer.write_at(b"!".as_slice(), 5), Ok(1));
        let mut bytes = [0; 6];
        assert_eq!(reader.read_at(&mut bytes[..], 0), Ok(6));
        assert_eq!(&bytes, if upper_visible { b"upper!" } else { b"lower!" });
    }
}

#[test]
fn merged_rename_and_unlink_preserve_lower_and_hide_whiteouts() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("source", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source.clone())
            .unwrap()
            .write_at(b"lower".as_slice(), 0)
            .unwrap(),
        5
    );
    lower.create("shadowed", CreateSpec::Regular, ATTR).unwrap();
    upper.create("shadowed", CreateSpec::Regular, ATTR).unwrap();
    let lower_dir = lower.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    lower_dir
        .create("hidden", CreateSpec::Regular, ATTR)
        .unwrap();
    let upper_dir = upper.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    mark_opaque(&upper_dir).unwrap();

    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower.clone()],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let original = merged.lookup_no_follow("source").unwrap();
    let mut txn = merged.mountpoint().domain().write_namespace();
    let report = merged
        .rename_in(&mut txn, "source", &merged, "moved", RenameOptions::REPLACE)
        .unwrap();
    report.status.unwrap();
    assert!(matches!(report.effect.source, SlotAfter::Absent));
    assert!(matches!(report.effect.target, SlotAfter::Source));
    drop(txn);
    assert!(merged.lookup_no_follow("moved").unwrap().ptr_eq(&original));
    let mut copied = [0; 5];
    let moved = open_read(merged.lookup_no_follow("moved").unwrap()).unwrap();
    assert_eq!(moved.read_at(&mut copied[..], 0).unwrap(), 5);
    assert_eq!(&copied, b"lower");
    drop(moved);
    assert!(!work.entry().as_dir().unwrap().has_children().unwrap());

    merged.unlink("shadowed", false).unwrap();
    for name in ["source", "shadowed"] {
        assert!(matches!(
            merged.lookup_no_follow(name),
            Err(VfsError::NotFound)
        ));
        assert!(is_whiteout(&upper.lookup_no_follow(name).unwrap()).unwrap());
        assert!(lower.lookup_no_follow(name).is_ok());
    }
    let mut names = Vec::new();
    merged
        .read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
    assert_eq!(names, [b"moved".to_vec(), b"opaque".to_vec()]);
    let opaque = merged.lookup_no_follow("opaque").unwrap();
    assert!(matches!(
        opaque.lookup_no_follow("hidden"),
        Err(VfsError::NotFound)
    ));
    assert!(!opaque.entry().as_dir().unwrap().has_children().unwrap());
    assert!(lower.lookup_no_follow("source").unwrap().ptr_eq(&source));

    // Unlike the shadowed name, the rename destination has no lower fallback
    // and no marker. It should simply disappear when unlinked.
    assert!(matches!(
        lower.lookup_no_follow("moved"),
        Err(VfsError::NotFound)
    ));
    assert!(!is_whiteout(&upper.lookup_no_follow("moved").unwrap()).unwrap());
    merged.unlink("moved", false).unwrap();
    assert!(matches!(
        merged.lookup_no_follow("moved"),
        Err(VfsError::NotFound)
    ));
    assert!(matches!(
        upper.lookup_no_follow("moved"),
        Err(VfsError::NotFound)
    ));
}

/// Uses the ext4 fixture's real rename and installs the fault only at the
/// publication boundary, after the work entry has been initialized.
pub(crate) fn assert_copy_up_after_publish_failure(
    root: &Location,
    reuse_work_slot: bool,
    publish: impl FnOnce(
        &mut NamespaceWrite<'_>,
        &Location,
        &str,
        &Location,
        &str,
        RenameOptions,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>>
    + Send
    + 'static,
) {
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source.clone())
            .unwrap()
            .write_at(b"lower".as_slice(), 0),
        Ok(5)
    );
    let filesystem = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower.clone()],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&filesystem).root_location();
    let held = merged.lookup_no_follow("payload").unwrap();
    assert!(backing_entry(held.entry()).unwrap().ptr_eq(source.entry()));
    let directory = merged.entry().downcast::<OverlayDir>().unwrap();

    let reused = Arc::new(ax_sync::Mutex::new_initialized(None));
    let record = reused.clone();
    *directory.fs.fault.lock() = Some(Box::new(move |txn, work, from, upper, to, options| {
        let report = publish(txn, work, from, upper, to, options)?;
        assert_eq!(report.status, Err(VfsError::Io));
        assert!(matches!(report.effect.source, SlotAfter::Absent));
        assert!(matches!(report.effect.target, SlotAfter::Source));
        assert!(matches!(
            work.lookup_no_follow_in(txn.access(), from),
            Err(VfsError::NotFound)
        ));
        if reuse_work_slot {
            let entry = work
                .create_in(txn, from, CreateSpec::Regular, ATTR)
                .into_result()?;
            *record.lock() = Some((alloc::string::String::from(from), entry));
        }
        Ok(report)
    }));
    let writer = open_write(held.clone()).unwrap();
    assert_eq!(writer.write_at(b"?".as_slice(), 0), Err(VfsError::Io));
    if let Some((name, entry)) = reused.lock().take() {
        assert!(work.lookup_no_follow(&name).unwrap().entry().ptr_eq(&entry));
    } else {
        assert!(!work.entry().as_dir().unwrap().has_children().unwrap());
    }
    let published = upper.lookup_no_follow("payload").unwrap();
    assert!(
        backing_entry(held.entry())
            .unwrap()
            .ptr_eq(published.entry())
    );
    assert!(merged.lookup_no_follow("payload").unwrap().ptr_eq(&held));
    assert!(lower.lookup_no_follow("payload").unwrap().ptr_eq(&source));
    for location in [held, source] {
        let mut content = [0; 5];
        assert_eq!(
            open_read(location).unwrap().read_at(&mut content[..], 0),
            Ok(5)
        );
        assert_eq!(&content, b"lower");
    }
}

// This crosses the real scoped-open, terminal Missing admission and merged
// directory publication boundaries, rather than constructing a private slot.
#[cfg(feature = "vfs")]
#[test]
fn scoped_open_publishes_a_missing_merged_name_and_reads_it_back() {
    let _pages = lock_test_page_provider();
    use core::ops::ControlFlow;

    use ax_fs_ng::{FsContext, ResolveFlags};
    use axfs_ng_vfs::AllowAllPolicy;

    let filesystem = seeded_overlay(&[("lower", b"seed")], &[], false).unwrap();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let context = FsContext::new(root.clone()).unwrap();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).direct(true);
    let open = |name| match options
        .open_with_options_and_status(
            &context,
            name,
            &AllowAllPolicy,
            ResolveFlags::BENEATH,
            &mut ax_fs_ng::DefaultLinkResolver as &mut dyn ax_fs_ng::LinkResolver,
        )
        .unwrap()
    {
        ControlFlow::Continue((opened, created)) => (opened.into_file().unwrap(), created),
        ControlFlow::Break(never) => match never {},
    };

    let (lower, created) = open("lower");
    assert!(!created);
    let mut seed = [0; 4];
    assert_eq!(lower.read_at(&mut seed[..], 0), Ok(4));
    assert_eq!(&seed, b"seed");
    assert!(matches!(
        root.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));
    let (file, created) = open("new");
    assert!(created);
    assert!(
        file.location()
            .ptr_eq(&root.lookup_no_follow("new").unwrap())
    );
    assert_eq!(file.write_at(b"merged".as_slice(), 0), Ok(6));
    let mut names = Vec::new();
    root.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
        names.push(name.to_vec());
        true
    })
    .unwrap();
    assert_eq!(names, [b"lower".to_vec(), b"new".to_vec()]);
    let (reopened, created) = open("new");
    assert!(!created && reopened.location().ptr_eq(file.location()));
    let mut bytes = [0; 6];
    assert_eq!(reopened.read_at(&mut bytes[..], 0), Ok(6));
    assert_eq!(&bytes, b"merged");
}

#[cfg(feature = "vfs")]
fn mount_layers(root: &Location, at: &Location) -> (ax_fs_ng::FsContext, Location) {
    use std::cell::RefCell;

    use ax_fs_ng::FsContext;

    std::thread_local! {
        static MOUNT_CONTEXT: RefCell<Option<FsContext>> = const { RefCell::new(None) };
    }
    fn resolve(path: &str) -> VfsResult<Location> {
        MOUNT_CONTEXT.with(|context| {
            context
                .borrow()
                .as_ref()
                .ok_or(VfsError::BadState)?
                .resolve(path)
        })
    }

    let context = FsContext::new(root.clone()).unwrap();
    MOUNT_CONTEXT.with(|slot| *slot.borrow_mut() = Some(context.clone()));
    let mut mount = OverlayMount::new(root.mountpoint().domain().clone(), resolve);
    mount
        .configure_legacy("lowerdir=/lower,upperdir=/upper,workdir=/work")
        .unwrap();
    MOUNT_CONTEXT.with(|slot| slot.borrow_mut().take());
    let filesystem = Box::new(mount)
        .create(MountRequest {
            source: None,
            readonly: false,
        })
        .unwrap();
    let merged = at.mount(&filesystem).unwrap().root_location();
    let context = context.with_current_dir(merged.clone()).unwrap();
    (context, merged)
}

#[cfg(feature = "vfs")]
#[test]
fn borrowed_path_mount_creates_scoped_missing_and_keeps_dynamic_layers() {
    let _pages = lock_test_page_provider();
    use core::{num::NonZeroU64, ops::ControlFlow};

    use ax_fs_ng::ResolveFlags;
    use axfs_ng_vfs::AllowAllPolicy;

    // Native root + four directories + lower seed + spare fill the quota.
    let native = tmpfs_in(&VfsDomain::new(), NonZeroU64::new(7));
    let root = Mountpoint::new_root(&native).root_location();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let mount_at = root.create("merged", CreateSpec::Directory, ATTR).unwrap();
    let seed = lower.create("seed", CreateSpec::Regular, ATTR).unwrap();
    open_write(seed)
        .unwrap()
        .write_at(b"lower".as_slice(), 0)
        .unwrap();
    upper.create("spare", CreateSpec::Regular, ATTR).unwrap();
    let (context, merged) = mount_layers(&root, &mount_at);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).direct(true);
    let open = |name: &str| {
        options.open_with_options_and_status(
            &context,
            name,
            &AllowAllPolicy,
            ResolveFlags::BENEATH,
            &mut ax_fs_ng::DefaultLinkResolver as &mut dyn ax_fs_ng::LinkResolver,
        )
    };

    // Both failures are uncommitted. Claims must release so a later ordinary
    // native writer and a subsequent scoped create can still make progress.
    root.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(open("fresh"), Err(VfsError::ReadOnlyFilesystem)));
    root.mountpoint().set_readonly(false).unwrap();
    assert!(matches!(open("fresh"), Err(VfsError::StorageFull)));
    assert!(matches!(
        upper.lookup_no_follow("fresh"),
        Err(VfsError::NotFound)
    ));
    upper.unlink("spare", false).unwrap();
    let ControlFlow::Continue((opened, created)) = open("fresh").unwrap();
    let file = opened.into_file().unwrap();
    assert!(created);
    let installed = upper.lookup_no_follow("fresh").unwrap();
    assert!(
        backing_entry(file.location().entry())
            .unwrap()
            .ptr_eq(installed.entry())
    );
    assert_eq!(file.write_at(b"borrowed".as_slice(), 0), Ok(8));

    // This is still a dynamic borrowed projection. Native rename changes
    // later merged lookup/readdir, while the opened file retains its upper.
    upper.rename("fresh", &upper, "renamed").unwrap();
    assert!(matches!(
        merged.lookup_no_follow("fresh"),
        Err(VfsError::NotFound)
    ));
    let mut names = Vec::new();
    merged
        .read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
    assert_eq!(names, [b"renamed".to_vec(), b"seed".to_vec()]);
    let ControlFlow::Continue((reopened, created)) = open("renamed").unwrap();
    assert!(!created);
    let mut bytes = [0; 8];
    assert_eq!(
        reopened.into_file().unwrap().read_at(&mut bytes[..], 0),
        Ok(8)
    );
    assert_eq!(&bytes, b"borrowed");
    assert_eq!(file.read_at(&mut bytes[..], 0), Ok(8));
}

// The common writer must support an ordinary multi-component path,
// including the cases where lower decisions cease to affect the result.
#[cfg(feature = "vfs")]
#[test]
fn borrowed_path_mount_admits_selected_parents_and_atomic_whiteout_replacement() {
    let _pages = lock_test_page_provider();
    use core::ops::ControlFlow;

    use ax_fs_ng::{FsContext, ResolveFlags};
    use axfs_ng_vfs::AllowAllPolicy;

    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let at = root.create("merged", CreateSpec::Directory, ATTR).unwrap();
    let lower_dir = lower.create("dir", CreateSpec::Directory, ATTR).unwrap();
    let upper_dir = upper.create("dir", CreateSpec::Directory, ATTR).unwrap();
    lower_dir.create("gone", CreateSpec::Regular, ATTR).unwrap();
    create_whiteout(&upper_dir, "gone").unwrap();
    let whiteout = upper_dir.lookup_no_follow("gone").unwrap();
    let lower_opaque = lower.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    lower_opaque
        .create("hidden", CreateSpec::Regular, ATTR)
        .unwrap();
    let upper_opaque = upper.create("opaque", CreateSpec::Directory, ATTR).unwrap();
    mark_opaque(&upper_opaque).unwrap();
    lower.create("shadow", CreateSpec::Regular, ATTR).unwrap();
    let upper_shadow = upper.create("shadow", CreateSpec::Directory, ATTR).unwrap();
    let unstaged = lower
        .create("unstaged", CreateSpec::Directory, ATTR)
        .unwrap();
    let deep = unstaged
        .create("deep", CreateSpec::Directory, ATTR)
        .unwrap();
    lower
        .create("ascent", CreateSpec::Directory, ATTR)
        .unwrap()
        .create("deep", CreateSpec::Directory, ATTR)
        .unwrap();
    let held_lower = lower.create("held", CreateSpec::Directory, ATTR).unwrap();
    for branch in ["a", "c"] {
        held_lower
            .create(branch, CreateSpec::Directory, ATTR)
            .unwrap()
            .create("deep", CreateSpec::Directory, ATTR)
            .unwrap();
    }
    unstaged
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o750)),
            owner: Some((11, 12)),
            atime: Some(axfs_ng_vfs::FileTime::from_secs(13)),
            mtime: Some(axfs_ng_vfs::FileTime::from_secs(14)),
            ctime: Some(axfs_ng_vfs::FileTime::from_secs(15)),
        })
        .unwrap();
    deep.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o711)),
        owner: Some((21, 22)),
        atime: Some(axfs_ng_vfs::FileTime::from_secs(23)),
        mtime: Some(axfs_ng_vfs::FileTime::from_secs(24)),
        ctime: Some(axfs_ng_vfs::FileTime::from_secs(25)),
    })
    .unwrap();
    deep.set_xattr(
        b"user.directory",
        b"copied",
        axfs_ng_vfs::XattrSetMode::Upsert,
    )
    .unwrap();
    upper
        .create("to-dir", CreateSpec::Symlink { target: "dir" }, ATTR)
        .unwrap();

    let (context, merged) = mount_layers(&root, &at);
    // This independently looked-up lower-only wrapper must observe the same
    // native tree publication, not wait for the creating wrapper to change.
    let held_parent = merged
        .lookup_no_follow("unstaged")
        .unwrap()
        .lookup_no_follow("deep")
        .unwrap();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).direct(true);
    let open = |path: &str, flags| {
        options.open_with_options_and_status(
            &context,
            path,
            &AllowAllPolicy,
            flags,
            &mut ax_fs_ng::DefaultLinkResolver as &mut dyn ax_fs_ng::LinkResolver,
        )
    };

    root.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(
        open("dir/gone", ResolveFlags::BENEATH),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(
        upper_dir
            .lookup_no_follow("gone")
            .unwrap()
            .ptr_eq(&whiteout)
    );
    root.mountpoint().set_readonly(false).unwrap();
    for (path, parent, name) in [
        ("dir/new", &upper_dir, "new"),
        ("dir/gone", &upper_dir, "gone"),
        ("opaque/hidden", &upper_opaque, "hidden"),
        ("shadow/child", &upper_shadow, "child"),
        ("to-dir/linked", &upper_dir, "linked"),
    ] {
        let ControlFlow::Continue((opened, created)) = open(path, ResolveFlags::BENEATH).unwrap();
        assert!(created);
        let file = opened.into_file().unwrap();
        let installed = parent.lookup_no_follow(name).unwrap();
        assert!(
            backing_entry(file.location().entry())
                .unwrap()
                .ptr_eq(installed.entry())
        );
        assert_eq!(file.write_at(b"selected".as_slice(), 0), Ok(8));
        let mut content = [0; 8];
        assert_eq!(file.read_at(&mut content[..], 0), Ok(8));
        assert_eq!(&content, b"selected");
    }
    let visible = merged.lookup_no_follow("dir").unwrap();
    let mut names = Vec::new();
    visible
        .read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
    assert_eq!(
        names,
        [b"gone".to_vec(), b"linked".to_vec(), b"new".to_vec()]
    );
    assert!(
        open(
            "to-dir/denied",
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS
        )
        .is_err()
    );
    assert!(matches!(
        upper_dir.lookup_no_follow("denied"),
        Err(VfsError::NotFound)
    ));
    root.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(
        open("unstaged/deep/new", ResolveFlags::BENEATH),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        upper.lookup_no_follow("unstaged"),
        Err(VfsError::NotFound)
    ));
    root.mountpoint().set_readonly(false).unwrap();
    let ControlFlow::Continue((peer, created)) =
        open("ascent/deep/../peer", ResolveFlags::BENEATH).unwrap();
    assert!(created);
    let peer = peer.into_file().unwrap();
    let first_root = upper.lookup_no_follow("ascent").unwrap();
    assert!(
        backing_entry(peer.location().entry())
            .unwrap()
            .ptr_eq(first_root.lookup_no_follow("peer").unwrap().entry())
    );
    // The actual descent through deep was searched, but is not
    // an upper parent needed by this terminal. Do not materialize it.
    assert!(matches!(
        first_root.lookup_no_follow("deep"),
        Err(VfsError::NotFound)
    ));
    // Keep the separate two-directory chain wholly absent until this create.
    assert!(matches!(
        upper.lookup_no_follow("unstaged"),
        Err(VfsError::NotFound)
    ));
    let ControlFlow::Continue((opened, created)) =
        open("unstaged/deep/new", ResolveFlags::BENEATH).unwrap();
    assert!(created);
    let file = opened.into_file().unwrap();
    let published = upper.lookup_no_follow("unstaged").unwrap();
    let published_deep = published.lookup_no_follow("deep").unwrap();
    let published_leaf = published_deep.lookup_no_follow("new").unwrap();
    assert!(
        backing_entry(file.location().entry())
            .unwrap()
            .ptr_eq(published_leaf.entry())
    );
    for (source, copy) in [(&unstaged, &published), (&deep, &published_deep)] {
        let expected = source.metadata().unwrap();
        let actual = copy.metadata().unwrap();
        assert_eq!(
            (
                actual.mode.bits(),
                actual.uid,
                actual.gid,
                actual.atime,
                actual.mtime,
                actual.ctime
            ),
            (
                expected.mode.bits(),
                expected.uid,
                expected.gid,
                expected.atime,
                expected.mtime,
                expected.ctime
            )
        );
    }
    assert_eq!(
        published_deep.get_xattr(b"user.directory"),
        Ok(b"copied".to_vec())
    );
    assert_eq!(file.write_at(b"staged".as_slice(), 0), Ok(6));
    let visible = held_parent.lookup_no_follow("new").unwrap();
    assert!(
        backing_entry(visible.entry())
            .unwrap()
            .ptr_eq(published_leaf.entry())
    );
    let mut names = Vec::new();
    held_parent
        .read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
    assert_eq!(names, [b"new".to_vec()]);
    let mut content = [0; 6];
    assert_eq!(
        open_read(visible).unwrap().read_at(&mut content[..], 0),
        Ok(6)
    );
    assert_eq!(&content, b"staged");

    // Select once and keep exactly this non-root merged directory for both
    // relative operations across several native tree publications.
    let held = merged.lookup_no_follow("held").unwrap();
    let dirfd = context.with_current_dir(held.clone()).unwrap();
    let pending = held
        .lookup_no_follow("c")
        .unwrap()
        .lookup_no_follow("deep")
        .unwrap();
    let pending_dirfd = context.with_current_dir(pending.clone()).unwrap();
    let held_open = |context: &FsContext, path: &str, flags| {
        options.open_with_options_and_status(
            context,
            path,
            &AllowAllPolicy,
            flags,
            &mut ax_fs_ng::DefaultLinkResolver as &mut dyn ax_fs_ng::LinkResolver,
        )
    };
    // A borrowed native replacement invalidates a previously held origin.
    // This replaces the old reservation-conflict test with the actual
    // production writer and checks that stale admission creates no upper.
    lower.create("stale", CreateSpec::Directory, ATTR).unwrap();
    let old = merged.lookup_no_follow("stale").unwrap();
    let stale = context.with_current_dir(old.clone()).unwrap();
    lower.rename("stale", &lower, "moved-stale").unwrap();
    lower.create("stale", CreateSpec::Directory, ATTR).unwrap();
    assert!(held_open(&stale, "unadmitted", ResolveFlags::BENEATH).is_err());
    assert!(matches!(
        upper.lookup_no_follow("stale"),
        Err(VfsError::NotFound)
    ));
    assert!(!merged.lookup_no_follow("stale").unwrap().ptr_eq(&old));

    root.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(
        held_open(&dirfd, "a/deep/new", ResolveFlags::BENEATH),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        upper.lookup_no_follow("held"),
        Err(VfsError::NotFound)
    ));
    root.mountpoint().set_readonly(false).unwrap();
    for (snapshot, path, flags, relative) in [
        (
            &dirfd,
            "a/deep/new",
            ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
            "a/deep/new",
        ),
        (&pending_dirfd, "next", ResolveFlags::BENEATH, "c/deep/next"),
        (
            &pending_dirfd,
            "again",
            ResolveFlags::BENEATH,
            "c/deep/again",
        ),
        (&dirfd, "../clamped", ResolveFlags::IN_ROOT, "clamped"),
        (&dirfd, "after", ResolveFlags::BENEATH, "after"),
    ] {
        let ControlFlow::Continue((opened, created)) = held_open(snapshot, path, flags).unwrap();
        assert!(created);
        let opened = opened.into_file().unwrap();
        let mut expected = upper.lookup_no_follow("held").unwrap();
        let mut visible = held.clone();
        for component in relative.split('/') {
            expected = expected.lookup_no_follow(component).unwrap();
            visible = visible.lookup_no_follow(component).unwrap();
        }
        assert!(
            backing_entry(opened.location().entry())
                .unwrap()
                .ptr_eq(expected.entry())
        );
        assert_eq!(opened.write_at(&b"held"[..], 0), Ok(4));
        let mut bytes = [0; 4];
        assert_eq!(
            open_read(visible).unwrap().read_at(&mut bytes[..], 0),
            Ok(4)
        );
        assert_eq!(&bytes, b"held");
    }
    assert!(pending_dirfd.current_dir().ptr_eq(&pending));
    assert!(dirfd.current_dir().ptr_eq(&held));
    // A real cover leaves the held backing object selected, rather than
    // replacing it with the covering filesystem's root or a synthetic descent.
    let cover = held
        .mount(&tmpfs_in(held.mountpoint().domain(), None))
        .unwrap();
    let ControlFlow::Continue((backing, created)) =
        held_open(&dirfd, "backing", ResolveFlags::BENEATH).unwrap();
    assert!(created);
    let backing = backing.into_file().unwrap();
    assert!(
        backing_entry(backing.location().entry()).unwrap().ptr_eq(
            upper
                .lookup_no_follow("held")
                .unwrap()
                .lookup_no_follow("backing")
                .unwrap()
                .entry()
        )
    );
    assert!(matches!(
        cover.root_location().lookup_no_follow("backing"),
        Err(VfsError::NotFound)
    ));
    cover.root_location().unmount().unwrap();
    let mut names = Vec::new();
    held.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
        names.push(name.to_vec());
        true
    })
    .unwrap();
    assert_eq!(
        names,
        [
            b"a".to_vec(),
            b"after".to_vec(),
            b"backing".to_vec(),
            b"c".to_vec(),
            b"clamped".to_vec()
        ]
    );
}

#[test]
fn lower_hard_links_in_distinct_directories_share_copy_up_but_not_bindings() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let left = lower.create("left", CreateSpec::Directory, ATTR).unwrap();
    let right = lower.create("right", CreateSpec::Directory, ATTR).unwrap();
    let source = left.create("file", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source.clone())
            .unwrap()
            .write_at(b"old".as_slice(), 0),
        Ok(3)
    );
    right.link("alias", &source).unwrap();

    let fs = new_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let merged = Mountpoint::new_root(&fs).root_location();
    let left = merged.lookup_no_follow("left").unwrap();
    let right = merged.lookup_no_follow("right").unwrap();
    let original = left.lookup_no_follow("file").unwrap();
    let alias = right.lookup_no_follow("alias").unwrap();
    assert!(!original.ptr_eq(&alias));
    assert_eq!(original.inode(), alias.inode());

    // Lower hard links share one inode-owned metadata lock before copy-up,
    // keep the exact same lock identity across copy-up and re-lookup, and
    // remain isolated from distinct overlay inodes.
    let lock_before = original
        .entry()
        .as_file()
        .unwrap()
        .inner()
        .metadata_lock()
        .unwrap();
    assert!(core::ptr::eq(
        lock_before,
        alias
            .entry()
            .as_file()
            .unwrap()
            .inner()
            .metadata_lock()
            .unwrap()
    ));
    let left_lock_before = left
        .entry()
        .as_dir()
        .unwrap()
        .inner()
        .metadata_lock()
        .unwrap();
    let right_lock = right
        .entry()
        .as_dir()
        .unwrap()
        .inner()
        .metadata_lock()
        .unwrap();
    assert!(!core::ptr::eq(left_lock_before, right_lock));

    assert_eq!(
        open_write(original.clone())
            .unwrap()
            .write_at(b"new".as_slice(), 0),
        Ok(3)
    );
    let mut bytes = [0; 3];
    assert_eq!(
        open_read(alias.clone()).unwrap().read_at(&mut bytes[..], 0),
        Ok(3)
    );
    assert_eq!(&bytes, b"new");

    // Copy-up and fresh re-lookup preserve the file's and directory's
    // canonical InodeOwner lock identity, and TypeMap mutation cannot replace it.
    *original.entry().user_data() = axfs_ng_vfs::TypeMap::new();
    let re_looked_file = left.lookup_no_follow("file").unwrap();
    assert!(core::ptr::eq(
        lock_before,
        re_looked_file
            .entry()
            .as_file()
            .unwrap()
            .inner()
            .metadata_lock()
            .unwrap()
    ));
    let re_looked_left = merged.lookup_no_follow("left").unwrap();
    assert!(core::ptr::eq(
        left_lock_before,
        re_looked_left
            .entry()
            .as_dir()
            .unwrap()
            .inner()
            .metadata_lock()
            .unwrap()
    ));

    // OverlayDir and OverlayFile metadata transactions commit through raw
    // upper apply without nesting InodeLocks, serialize aliases, isolate
    // distinct inodes, and release on error exit.
    re_looked_left
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o750)),
            ctime: Some(axfs_ng_vfs::FileTime::from_secs(42)),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(left.metadata().unwrap().mode.bits(), 0o750);
    assert_eq!(
        left.metadata().unwrap().ctime,
        axfs_ng_vfs::FileTime::from_secs(42)
    );
    std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let orig_ref = &original;
        let holder = scope.spawn(move || {
            orig_ref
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
        // Distinct directory inode transaction completes while file lock is held.
        right
            .with_metadata_transaction(|tx| -> VfsResult<()> {
                tx.update(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(0o700)),
                    ..Default::default()
                })
            })
            .unwrap();
        let alias_ref = &alias;
        let waiter = scope.spawn(move || {
            alias_ref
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
        original
            .with_metadata_transaction(|_| -> VfsResult<()> { Err(VfsError::PermissionDenied) }),
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        alias
            .with_metadata_transaction(|tx| -> VfsResult<u16> { Ok(tx.metadata()?.mode.bits()) })
            .unwrap(),
        0o600
    );

    right.rename("alias", &right, "moved").unwrap();
    assert!(right.lookup_no_follow("moved").unwrap().ptr_eq(&alias));
    assert!(left.lookup_no_follow("file").unwrap().ptr_eq(&original));
}

#[test]
fn overlay_storage_preserves_the_outer_writers_setid_policy() {
    use axfs_ng_vfs::{AccessPolicy, FileTime, Metadata};

    struct Preserve;
    impl AccessPolicy for Preserve {
        fn mode_after_content_modification(&self, _: &Metadata) -> Option<NodePermission> {
            None
        }
        fn check_access(&self, _: &Location, _: NodePermission) -> VfsResult<()> {
            Ok(())
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }

    let _pages = lock_test_page_provider();
    let fs = seeded_overlay(&[], &[("input", b"old")], false).unwrap();
    let root = Mountpoint::new_root(&fs).root_location();
    let entry = root.lookup_no_follow("input").unwrap();
    let upper = backing_entry(entry.entry()).unwrap();
    let file = open_write(entry.clone()).unwrap();
    let old = FileTime::new(-1, 0).unwrap();
    for truncate in [false, true] {
        entry
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o6755)),
                mtime: Some(old),
                ctime: Some(old),
                ..Default::default()
            })
            .unwrap();
        if truncate {
            file.set_len_with_policy(1, &Preserve).unwrap();
        } else {
            assert_eq!(file.write_with_policy(&b"new"[..], &Preserve).unwrap(), 3);
        }
        for meta in [entry.metadata().unwrap(), upper.metadata().unwrap()] {
            assert_eq!(meta.mode.bits(), 0o6755);
            assert!(meta.mtime > old && meta.mtime == meta.ctime);
        }
    }
}

#[test]
fn lower_read_does_not_copy_up_for_implicit_atime() {
    use axfs_ng_vfs::{AtimePolicy, DetachedMount, FileTime, MountOptions};

    let _pages = lock_test_page_provider();
    let fs = seeded_overlay(
        &[("lower", b"lower-data")],
        &[("upper", b"upper-data")],
        false,
    )
    .unwrap();
    let mount = DetachedMount::new(
        &fs,
        "overlay",
        MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        },
    );
    let root = mount.root_location();

    let has_upper = |loc: &Location| {
        loc.entry()
            .downcast::<OverlayFile>()
            .unwrap()
            .owner
            .upper()
            .is_some()
    };

    // Implicit read on a lower-only file under strictatime must not trigger copy-up.
    let lower = root.lookup_no_follow("lower").unwrap();
    let lower_backing = backing_entry(lower.entry()).unwrap();
    assert!(!has_upper(&lower));
    let file = open_read(lower.clone()).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(file.read_for_io(&mut byte[..], 0), Ok(1));
    assert_eq!(&byte, b"l");
    assert!(!has_upper(&lower));
    assert!(backing_entry(lower.entry()).unwrap().ptr_eq(&lower_backing));
    drop(file);
    assert!(!has_upper(&lower));
    assert!(backing_entry(lower.entry()).unwrap().ptr_eq(&lower_backing));

    // Explicit atime update (utimensat path) still copies up the lower file.
    let explicit = FileTime::new(123, 0).unwrap();
    lower
        .update_metadata(MetadataUpdate {
            atime: Some(explicit),
            ..Default::default()
        })
        .unwrap();
    assert!(has_upper(&lower));
    let copied = backing_entry(lower.entry()).unwrap();
    assert!(!copied.ptr_eq(&lower_backing));
    assert_eq!(copied.metadata().unwrap().atime, explicit);

    // Implicit read on an already-upper file publishes atime immediately.
    let upper = root.lookup_no_follow("upper").unwrap();
    assert!(has_upper(&upper));
    let upper_backing = backing_entry(upper.entry()).unwrap();
    let old = FileTime::new(-1, 0).unwrap();
    upper
        .update_metadata(MetadataUpdate {
            atime: Some(old),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(upper.metadata().unwrap().atime, old);
    let file = open_read(upper.clone()).unwrap();
    assert_eq!(file.read_for_io(&mut byte[..], 0), Ok(1));
    assert_eq!(&byte, b"u");
    assert!(upper.metadata().unwrap().atime > old);
    assert!(upper_backing.metadata().unwrap().atime > old);
}

#[test]
fn nested_overlay_read_does_not_copy_up_inner_lower_for_implicit_atime() {
    use axfs_ng_vfs::{AtimePolicy, DetachedMount, MountOptions};

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    let inner_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let inner_lower_sub = inner_lower
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let inner_file = open_write(
        inner_lower_sub
            .create("lower", CreateSpec::Regular, ATTR)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inner_file.write_at(&b"nested-data"[..], 0).unwrap(), 11);
    drop(inner_file);
    inner_lower.mountpoint().set_readonly(true).unwrap();

    let inner_upper = root
        .create("inner_upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let inner_work = root
        .create("inner_work", CreateSpec::Directory, ATTR)
        .unwrap();
    let inner_fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![inner_lower],
            upper_dir: Some(inner_upper),
            work_dir: Some(inner_work),
        },
    )
    .unwrap();
    let inner_mount = DetachedMount::new(
        &inner_fs,
        "inner-overlay",
        MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        },
    );
    let inner_root = inner_mount.root_location();
    let outer_upper = inner_root.lookup_no_follow("sub").unwrap();
    let outer_work = inner_root
        .create("outer_work", CreateSpec::Directory, ATTR)
        .unwrap();
    let outer_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    outer_lower.mountpoint().set_readonly(true).unwrap();

    let outer_fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![outer_lower],
            upper_dir: Some(outer_upper.clone()),
            work_dir: Some(outer_work),
        },
    )
    .unwrap();
    let outer_mount = DetachedMount::new(
        &outer_fs,
        "outer-overlay",
        MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        },
    );

    let has_upper = |loc: &Location| {
        loc.entry()
            .downcast::<OverlayFile>()
            .unwrap()
            .owner
            .upper()
            .is_some()
    };

    let inner_target = outer_upper.lookup_no_follow("lower").unwrap();
    let outer_target = outer_mount
        .root_location()
        .lookup_no_follow("lower")
        .unwrap();
    assert!(has_upper(&outer_target));
    assert!(!has_upper(&inner_target));

    let file = open_read(outer_target).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(file.read_for_io(&mut byte[..], 0), Ok(1));
    assert_eq!(&byte, b"n");
    drop(file);

    assert!(!has_upper(&inner_target));
}
