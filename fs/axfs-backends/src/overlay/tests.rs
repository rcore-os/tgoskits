use axfs_ng_vfs::Mountpoint;

use super::*;

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

#[test]
fn copy_up_cleanup_only_unlinks_its_ordered_work_entry() {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let temporary = work.create("copy", CreateSpec::Regular, ATTR).unwrap();
    let report = work
        .rename_with_report("copy", &upper, "published", RenameOptions::NO_REPLACE)
        .unwrap();
    report.status.unwrap();
    assert!(matches!(report.commit, Some(RenameCommit::Moved { .. })));
    // The reused name can denote the same inode through a different link.
    // Cleanup owns the original slot, not every link to the copied inode.
    let replacement = work.link("copy", &temporary).unwrap();
    assert_eq!(replacement.inode(), temporary.inode());
    assert!(!replacement.ptr_eq(&temporary));

    discard_copy_temporary(&work, "copy", &temporary).unwrap();
    assert!(work.lookup_no_follow("copy").unwrap().ptr_eq(&replacement));
    assert!(
        upper
            .lookup_no_follow("published")
            .unwrap()
            .ptr_eq(&temporary)
    );

    discard_copy_temporary(&work, "copy", &replacement).unwrap();
    assert!(matches!(
        work.lookup_no_follow("copy"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn copy_up_returns_the_published_upper_object_without_reopening_the_name() {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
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
    let installed = copy_entry_with_publish(
        &directory.fs,
        &source,
        &upper,
        "payload",
        None,
        |work, from, upper, to, options| {
            let report = work.rename_with_report(from, upper, to, options)?;
            assert_eq!(report.status, Ok(()));
            upper.rename(to, upper, "renamed")?;
            Ok(report)
        },
    )
    .unwrap();
    assert!(matches!(
        upper.lookup_no_follow("payload"),
        Err(VfsError::NotFound)
    ));
    assert!(
        upper
            .lookup_no_follow("renamed")
            .unwrap()
            .ptr_eq(&installed)
    );
    assert!(!work.entry().as_dir().unwrap().has_children().unwrap());
    // This is a published upper object, not proof that the merged slot
    // remains bound to it after another layer mutation.
    assert!(
        backing_entry(merged.lookup_no_follow("payload").unwrap().entry())
            .unwrap()
            .ptr_eq(source.entry())
    );
}

#[test]
fn open_regular_file_keeps_its_ordered_upper_after_rename_and_unlink() {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
fn borrowed_unordered_upper_replacement_does_not_retarget_open_file() {
    let (filesystem, _) = crate::memory::MemoryFs::create(
        ax_fs_ng::filesystem_domain(),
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
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
    for completion in [Ok(()), Err(VfsError::Io)] {
        let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
        assert!(!selected.ptr_eq(&separately_selected));
        let old_reader = open_read(separately_selected).unwrap();
        let old_writer = open_write(selected.clone()).unwrap();

        let expected = if let Err(error) = completion {
            // Commit a real ordered upper rename, then fail its completion.
            let overlay = selected.entry().downcast::<OverlayFile>().unwrap();
            let status = overlay.ensure_upper_with_publish(|work, from, upper, to, options| {
                // A reentrant write to this binding must not wait on its own
                // copy. Reading the retained lower object is still possible.
                assert_eq!(
                    old_writer.write_at(b"?".as_slice(), 0),
                    Err(VfsError::ResourceBusy)
                );
                let mut bytes = [0; 3];
                assert_eq!(old_reader.read_at(&mut bytes[..], 0), Ok(3));
                assert_eq!(&bytes, b"old");
                let mut report = work.rename_with_report(from, upper, to, options)?;
                assert_eq!(report.status, Ok(()));
                report.status = Err(error);
                Ok(report)
            });
            assert!(matches!(status, Err(VfsError::Io)));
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
    let lower = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let upper_fs = crate::memory::tmpfs_with_limits(None, core::num::NonZeroU64::new(4));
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
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
fn private_opaque_overlay_publishes_merged_replace_even_after_completion_error() {
    let filesystem = private_opaque_tmpfs(
        &[("source", b"hidden"), ("lower-only", b"hidden")],
        &[("source", b"live"), ("target", b"old")],
    )
    .unwrap();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let source = root.lookup_no_follow("source").unwrap();
    let replaced = root.lookup_no_follow("target").unwrap();
    let old_target = open_read(replaced.clone()).unwrap();
    let source_writer = open_write(source.clone()).unwrap();
    assert!(backing_entry(source.entry()).is_none());

    let overlay = root.entry().downcast::<OverlayDir>().unwrap();
    *overlay
        .fs
        .private
        .as_ref()
        .unwrap()
        .next_completion_error
        .lock() = Some(VfsError::Io);
    let report = root
        .rename_with_report("source", &root, "target", RenameOptions::REPLACE)
        .unwrap();
    assert_eq!(report.status, Err(VfsError::Io));
    assert!(matches!(
        &report.slots,
        [
            RenameSlotEffect::Vacated { previous },
            RenameSlotEffect::Rebound { previous: Some(old), current },
        ] if previous.ptr_eq(&source) && old.ptr_eq(&replaced) && current.ptr_eq(&source)
    ));
    root.entry().as_dir().unwrap().clear_cached_entries();
    assert!(!replaced.entry().is_linked());
    let target = root.lookup_no_follow("target").unwrap();
    assert!(target.ptr_eq(&source));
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
fn private_unlink_atomically_hides_lower_even_when_marker_completion_fails() {
    for upper_visible in [false, true] {
        let upper: &[(&str, &[u8])] = if upper_visible {
            &[("victim", b"upper")]
        } else {
            &[]
        };
        let filesystem =
            private_tmpfs(&[("victim", b"lower"), ("other", b"lower")], upper).unwrap();
        let root = Mountpoint::new_root(&filesystem).root_location();
        let old = root.lookup_no_follow("victim").unwrap();
        let reader = open_read(old.clone()).unwrap();
        let writer = open_write(old.clone()).unwrap();
        assert!(root.lookup_no_follow("other").is_ok());
        let overlay = root.entry().downcast::<OverlayDir>().unwrap();
        let layers = overlay.fs.private.as_ref().unwrap();
        *layers.next_completion_error.lock() = Some(VfsError::Io);

        assert!(matches!(
            root.unlink_observed("victim", old.entry(), false),
            Ok(UnlinkOutcome::Removed(Err(VfsError::Io)))
        ));
        assert!(!old.entry().is_linked());
        root.entry().as_dir().unwrap().clear_cached_entries();
        assert!(matches!(
            root.lookup_no_follow("victim"),
            Err(VfsError::NotFound)
        ));
        assert!(is_whiteout(&layers.upper.lookup_no_follow("victim").unwrap()).unwrap());
        assert!(layers.lower.lookup_no_follow("victim").is_ok());
        assert!(
            !layers
                .work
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
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
    let report = merged
        .rename_with_report("source", &merged, "moved", RenameOptions::REPLACE)
        .unwrap();
    report.status.unwrap();
    assert!(report.commit.is_none());
    assert!(matches!(
        report.slots,
        [RenameSlotEffect::Unknown, RenameSlotEffect::Unknown]
    ));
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
        &Location,
        &str,
        &Location,
        &str,
        RenameOptions,
    ) -> VfsResult<RenameReport<Location>>,
) {
    let lower = root.create("lower", CreateSpec::Directory, ATTR).unwrap();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let source = lower.create("payload", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(source.clone())
            .unwrap()
            .write_at(b"lower".as_slice(), 0)
            .unwrap(),
        5
    );
    assert!(matches!(
        upper.lookup_no_follow("payload"),
        Err(VfsError::NotFound)
    ));
    // Name-only cleanup would remove the subsequent entry in this fixture.
    // An ordered workdir would independently reject it by identity.
    assert!(
        work.entry()
            .as_dir()
            .unwrap()
            .inner()
            .ordered_namespace()
            .is_none()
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
    let before = merged.lookup_no_follow("payload").unwrap();
    assert!(
        backing_entry(before.entry())
            .unwrap()
            .ptr_eq(source.entry())
    );
    let directory = merged.entry().downcast::<OverlayDir>().unwrap();

    let mut reused_work_slot = None;
    let result = copy_entry_with_publish(
        &directory.fs,
        &source,
        &upper,
        "payload",
        None,
        |work, from, upper, to, options| {
            let report = publish(work, from, upper, to, options)?;
            assert!(matches!(
                report.commit,
                Some(RenameCommit::Moved { replaced: None, .. })
            ));
            assert_eq!(report.status, Err(VfsError::Io));
            assert!(matches!(
                report.slots,
                [RenameSlotEffect::Unknown, RenameSlotEffect::Unknown]
            ));
            assert!(matches!(
                work.lookup_no_follow(from),
                Err(VfsError::NotFound)
            ));
            if reuse_work_slot {
                // The actual rename has returned and no layer lock is held.
                // In this case the journal itself didn't abort.
                let entry = work.create(from, CreateSpec::Regular, ATTR).unwrap();
                reused_work_slot = Some((from.to_string(), entry));
            }
            Ok(report)
        },
    );
    assert!(matches!(result, Err(VfsError::Io)));
    if reuse_work_slot {
        let (work_name, later_entry) = reused_work_slot.unwrap();
        assert!(
            work.lookup_no_follow(&work_name)
                .unwrap()
                .ptr_eq(&later_entry)
        );
    } else {
        assert!(!work.entry().as_dir().unwrap().has_children().unwrap());
    }

    let published = upper.lookup_no_follow("payload").unwrap();
    let visible = merged.lookup_no_follow("payload").unwrap();
    assert!(
        backing_entry(visible.entry())
            .unwrap()
            .ptr_eq(published.entry())
    );
    let lower_after = lower.lookup_no_follow("payload").unwrap();
    assert!(lower_after.ptr_eq(&source));
    for location in [visible, lower_after] {
        let mut content = [0; 5];
        assert_eq!(
            open_read(location)
                .unwrap()
                .read_at(&mut content[..], 0)
                .unwrap(),
            5
        );
        assert_eq!(&content, b"lower");
    }
}

// This crosses the real scoped-open, terminal Missing admission and merged
// directory publication boundaries, rather than constructing a private slot.
#[cfg(feature = "vfs")]
#[test]
fn scoped_open_publishes_a_missing_merged_name_and_reads_it_back() {
    use core::ops::ControlFlow;

    use ax_fs_ng::{FsContext, ResolveFlags};
    use axfs_ng_vfs::AllowAllPolicy;

    let filesystem = private_tmpfs(&[("lower", b"seed")], &[]).unwrap();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let context = FsContext::new(root.clone())
        .unwrap()
        .with_dirfd(root.clone())
        .unwrap();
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
#[test]
fn borrowed_path_mount_creates_scoped_missing_and_keeps_dynamic_layers() {
    use core::{num::NonZeroU64, ops::ControlFlow};
    use std::cell::RefCell;

    use ax_fs_ng::{FsContext, ResolveFlags};
    use axfs_ng_vfs::{AllowAllPolicy, path::Path};

    std::thread_local! {
        static MOUNT_CONTEXT: RefCell<Option<FsContext>> = const { RefCell::new(None) };
    }
    fn resolve(path: &str) -> VfsResult<Location> {
        MOUNT_CONTEXT.with(|context| {
            context
                .borrow()
                .as_ref()
                .ok_or(VfsError::BadState)?
                .resolve(Path::new(path))
        })
    }

    // Native root + four directories + lower seed + spare fill the quota.
    let native = crate::memory::tmpfs_with_limits(None, NonZeroU64::new(7));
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
    let context = FsContext::new(root.clone()).unwrap();
    MOUNT_CONTEXT.with(|slot| *slot.borrow_mut() = Some(context.clone()));
    let mut mount = OverlayMount::new(root.mountpoint().domain().clone(), resolve);
    mount
        .configure_legacy("lowerdir=/lower,upperdir=/upper,workdir=/work")
        .unwrap();
    let filesystem = Box::new(mount)
        .create(MountRequest {
            source: None,
            readonly: false,
        })
        .unwrap();
    let merged = mount_at.mount(&filesystem).unwrap().root_location();
    let context = context.with_dirfd(merged.clone()).unwrap();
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
    MOUNT_CONTEXT.with(|slot| slot.borrow_mut().take());
}

// Retained native selections must support an ordinary multi-component path,
// including the cases where lower decisions cease to affect the result.
#[cfg(feature = "vfs")]
#[test]
fn borrowed_path_mount_admits_selected_parents_and_atomic_whiteout_replacement() {
    use core::ops::ControlFlow;
    use std::cell::RefCell;

    use ax_fs_ng::{FsContext, ResolveFlags};
    use axfs_ng_vfs::{AllowAllPolicy, path::Path};

    std::thread_local! {
        static CONTEXT: RefCell<Option<FsContext>> = const { RefCell::new(None) };
    }
    fn resolve(path: &str) -> VfsResult<Location> {
        CONTEXT.with(|slot| {
            slot.borrow()
                .as_ref()
                .ok_or(VfsError::BadState)?
                .resolve(Path::new(path))
        })
    }

    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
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
            atime: Some(core::time::Duration::from_secs(13)),
            mtime: Some(core::time::Duration::from_secs(14)),
        })
        .unwrap();
    deep.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o711)),
        owner: Some((21, 22)),
        atime: Some(core::time::Duration::from_secs(23)),
        mtime: Some(core::time::Duration::from_secs(24)),
    })
    .unwrap();
    deep.set_xattr(b"user.directory", b"copied", XattrSetMode::Upsert)
        .unwrap();
    upper
        .create("to-dir", CreateSpec::Symlink { target: "dir" }, ATTR)
        .unwrap();

    let context = FsContext::new(root.clone()).unwrap();
    CONTEXT.with(|slot| *slot.borrow_mut() = Some(context.clone()));
    let mut mount = OverlayMount::new(root.mountpoint().domain().clone(), resolve);
    mount
        .configure_legacy("lowerdir=/lower,upperdir=/upper,workdir=/work")
        .unwrap();
    let filesystem = Box::new(mount)
        .create(MountRequest {
            source: None,
            readonly: false,
        })
        .unwrap();
    let merged = at.mount(&filesystem).unwrap().root_location();
    let context = context.with_dirfd(merged.clone()).unwrap();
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
    // The actual descent through deep was searched and reserved, but is not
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
                actual.mtime
            ),
            (
                expected.mode.bits(),
                expected.uid,
                expected.gid,
                expected.atime,
                expected.mtime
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
    // dirfd and cwd operations across several native tree publications.
    let held = merged.lookup_no_follow("held").unwrap();
    let dirfd = context.with_dirfd(held.clone()).unwrap();
    let cwd = context.with_current_dir(held.clone()).unwrap();
    let pending = held
        .lookup_no_follow("c")
        .unwrap()
        .lookup_no_follow("deep")
        .unwrap();
    let pending_dirfd = context.with_dirfd(pending.clone()).unwrap();
    let held_open = |context: &FsContext, path: &str, flags| {
        options.open_with_options_and_status(
            context,
            path,
            &AllowAllPolicy,
            flags,
            &mut ax_fs_ng::DefaultLinkResolver as &mut dyn ax_fs_ng::LinkResolver,
        )
    };
    let occupied = upper
        .observe_native_missing("held")
        .unwrap()
        .unwrap()
        .reserve()
        .unwrap();
    assert!(matches!(
        held_open(&dirfd, "a/deep/new", ResolveFlags::BENEATH),
        Err(VfsError::ResourceBusy)
    ));
    assert!(matches!(
        upper.lookup_no_follow("held"),
        Err(VfsError::NotFound)
    ));
    drop(occupied);
    root.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(
        held_open(&cwd, "a/deep/new", ResolveFlags::BENEATH),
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
        (&cwd, "after", ResolveFlags::BENEATH, "after"),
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
    assert!(cwd.current_dir().ptr_eq(&held));
    // A real cover leaves the held backing object selected, rather than
    // replacing it with the covering filesystem's root or a synthetic descent.
    let cover = held.mount(&crate::memory::tmpfs()).unwrap();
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
    CONTEXT.with(|slot| slot.borrow_mut().take());
}
