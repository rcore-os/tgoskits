use ax_fs_ng::os::memory::test_support::lock_test_page_provider;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirectoryCursor, MetadataUpdate, Mountpoint, NamespaceOutcome,
    NamespaceWrite, NodePermission, RemoveEffect, RenameEffect, RenameOptions, SlotAfter,
};

use super::{
    copy_up::{Temporary, open_read, open_write},
    directory::is_whiteout,
    *,
};

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

fn tmpfs_in(domain: &Arc<VfsDomain>, inodes: Option<core::num::NonZeroU64>) -> Filesystem {
    crate::memory::MemoryFs::create(
        domain,
        axfs_ramfs::MemoryKind::Tmpfs {
            bytes: None,
            inodes,
        },
        ax_fs_ng::file::resident_file,
    )
    .0
}

fn isolated_root() -> Location {
    Mountpoint::new_root(&tmpfs_in(&VfsDomain::new(), None)).root_location()
}

fn seeded_overlay(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
    opaque: bool,
) -> VfsResult<Filesystem> {
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR)?;
    let work = root.create("work", CreateSpec::Directory, ATTR)?;
    for (dir, files) in [(&lower, lower_files), (&upper, upper_files)] {
        for &(name, bytes) in files {
            let file = open_write(dir.create(name, CreateSpec::Regular, ATTR)?)?;
            assert_eq!(file.write_at(bytes, 0)?, bytes.len());
        }
    }
    lower.mountpoint().set_readonly(true)?;
    if opaque {
        mark_opaque(&upper)?;
    }
    new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
}

pub(super) type RenameHook = Box<
    dyn FnOnce(
            &mut NamespaceWrite<'_>,
            &Location,
            &str,
            &Location,
            &str,
            RenameOptions,
        ) -> VfsResult<NamespaceOutcome<RenameEffect>>
        + Send,
>;

fn fail_after_rename(
    txn: &mut NamespaceWrite<'_>,
    work: &Location,
    from: &str,
    upper: &Location,
    to: &str,
    options: RenameOptions,
) -> VfsResult<NamespaceOutcome<RenameEffect>> {
    let mut report = work.rename_in(txn, from, upper, to, options)?;
    assert!(matches!(report.effect.target, SlotAfter::Source));
    report.status.unwrap();
    report.status = Err(VfsError::Io);
    Ok(report)
}

#[cfg(feature = "vfs")]
fn create_whiteout(dir: &Location, name: &str) -> VfsResult<Location> {
    dir.create(name, CreateSpec::CharacterDevice(WHITEOUT_DEVICE), ATTR)
}

fn mark_opaque(dir: &Location) -> VfsResult<Location> {
    dir.create(OPAQUE_MARKER_NAME, CreateSpec::Regular, ATTR)
}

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

    let reused = Arc::new(ax_sync::Mutex::new(None));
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
fn overlay_inode_identity_survives_cache_eviction_and_copy_up() {
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(ax_sync::Mutex<Vec<(FilesystemId, InodeId)>>);
    impl RecordingObserver {
        fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
            let mut events = self.0.lock();
            let mut matched = Vec::new();
            events.retain(|&(event_fs, ino)| {
                if event_fs == fs {
                    matched.push(ino);
                    false
                } else {
                    true
                }
            });
            matched
        }
    }
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = Arc::new(RecordingObserver(ax_sync::Mutex::new(Vec::new())));
    let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak_observer);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let lower_dir = lower.create("sub", CreateSpec::Directory, ATTR).unwrap();
    let lower_file = lower_dir
        .create("item.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_file)
            .unwrap()
            .write_at(b"v1".as_slice(), 0),
        Ok(2)
    );
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    let sub = merged.lookup_no_follow("sub").unwrap();
    let item = sub.lookup_no_follow("item.txt").unwrap();
    let sub_ino = sub.inode();
    let item_ino = item.inode();
    let sub_token = sub
        .entry()
        .retain_inode_identity()
        .expect("overlay dir must provide identity token");
    let item_token = item
        .entry()
        .retain_inode_identity()
        .expect("overlay file must provide identity token");
    drop(item);
    drop(sub);

    // Evict cached overlay dentries while still linked: no retirement, same inodes on lookup.
    merged.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(fs_id).is_empty());

    let sub_again = merged.lookup_no_follow("sub").unwrap();
    let item_again = sub_again.lookup_no_follow("item.txt").unwrap();
    assert_eq!(sub_again.inode(), sub_ino);
    assert_eq!(item_again.inode(), item_ino);

    // Copy-up via write, then evict again: inode identities stay identical across upper promotion.
    assert_eq!(
        open_write(item_again)
            .unwrap()
            .write_at(b"v2".as_slice(), 0),
        Ok(2)
    );
    drop(sub_again);
    merged.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(fs_id).is_empty());

    let sub_copied = merged.lookup_no_follow("sub").unwrap();
    let item_copied = sub_copied.lookup_no_follow("item.txt").unwrap();
    assert_eq!(sub_copied.inode(), sub_ino);
    assert_eq!(item_copied.inode(), item_ino);

    // Unlink item while open defers retirement until final ref drops.
    let open_item = open_read(item_copied).unwrap();
    sub_copied.unlink("item.txt", false).unwrap();
    assert!(observer.take_for(fs_id).is_empty());
    drop(open_item);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(item_ino)]
    );

    // Recreating at the same name receives a new inode even while old token is still held.
    let recreated = sub_copied
        .create("item.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_ne!(recreated.inode(), item_ino);
    drop(recreated);
    drop(sub_copied);

    // Unmount proceeds cleanly even while tokens remain alive.
    drop(merged);
    drop(mount);
    drop(fs);
    drop(item_token);
    drop(sub_token);
}

#[test]
fn overlay_rename_overwrite_and_lower_hardlink_retirement() {
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(ax_sync::Mutex<Vec<(FilesystemId, InodeId)>>);
    impl RecordingObserver {
        fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
            let mut events = self.0.lock();
            let mut matched = Vec::new();
            events.retain(|&(event_fs, ino)| {
                if event_fs == fs {
                    matched.push(ino);
                    false
                } else {
                    true
                }
            });
            matched
        }
    }
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = Arc::new(RecordingObserver(ax_sync::Mutex::new(Vec::new())));
    let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak_observer);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Seed lower with a two-link hardlink pair and a single-link target for rename overwrite.
    let hl_a = lower.create("hl_a", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(hl_a.clone())
            .unwrap()
            .write_at(b"hl".as_slice(), 0),
        Ok(2)
    );
    lower.link("hl_b", &hl_a).unwrap();
    let lower_victim = lower
        .create("lower_victim", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_victim)
            .unwrap()
            .write_at(b"lv".as_slice(), 0),
        Ok(2)
    );
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    // 1. Rename overwrite of an open lower-only target defers retirement until close.
    let src = merged.create("src", CreateSpec::Regular, ATTR).unwrap();
    let victim = merged.lookup_no_follow("lower_victim").unwrap();
    let victim_ino = victim.inode();
    let open_victim = open_read(victim).unwrap();
    merged.rename("src", &merged, "lower_victim").unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "open overwritten overlay target must not retire before close"
    );
    drop(open_victim);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(victim_ino)]
    );

    // 2. Same-inode hardlink rename no-op and rejected RENAME_EXCHANGE must not retire.
    merged.link("src_alias", &src).unwrap();
    let src_ino = src.inode();
    merged.rename("lower_victim", &merged, "src_alias").unwrap();
    assert!(observer.take_for(fs_id).is_empty());
    let other = merged.create("other", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        merged.rename_with_options("lower_victim", &merged, "other", RenameOptions::EXCHANGE),
        Err(VfsError::OperationNotSupported)
    );
    assert!(observer.take_for(fs_id).is_empty());
    assert_eq!(
        merged.lookup_no_follow("lower_victim").unwrap().inode(),
        src_ino
    );
    drop(src);
    drop(other);

    // 3. Moving an upper directory does not retire the moved dir; overwriting an empty dir retires the victim dir.
    let dir_src = merged
        .create("dir_src", CreateSpec::Directory, ATTR)
        .unwrap();
    let dir_dst = merged
        .create("dir_dst", CreateSpec::Directory, ATTR)
        .unwrap();
    let dir_src_ino = dir_src.inode();
    let dir_dst_ino = dir_dst.inode();
    drop(dir_dst);
    merged.rename("dir_src", &merged, "dir_dst").unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(dir_dst_ino)]
    );
    assert_eq!(
        merged.lookup_no_follow("dir_dst").unwrap().inode(),
        dir_src_ino
    );
    drop(dir_src);

    // 4. Lower-only hardlink pair: unlinking first alias does NOT retire while second alias remains.
    let ovl_a = merged.lookup_no_follow("hl_a").unwrap();
    let ovl_b = merged.lookup_no_follow("hl_b").unwrap();
    let hl_ino = ovl_a.inode();
    assert_eq!(ovl_b.inode(), hl_ino);
    drop(ovl_a);
    drop(ovl_b);
    merged.unlink("hl_a", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking one lower hardlink alias must not retire while another alias exists"
    );
    merged.unlink("hl_b", false).unwrap();
    assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(hl_ino)]);
}

#[test]
fn overlay_over_fat_retains_native_identity_across_cache_eviction_and_copy_up() {
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(ax_sync::Mutex<Vec<(FilesystemId, InodeId)>>);
    impl RecordingObserver {
        fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
            let mut events = self.0.lock();
            let mut matched = Vec::new();
            events.retain(|&(event_fs, ino)| {
                if event_fs == fs {
                    matched.push(ino);
                    false
                } else {
                    true
                }
            });
            matched
        }
    }
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    let _pages = lock_test_page_provider();
    let domain = VfsDomain::new();
    let observer = Arc::new(RecordingObserver(ax_sync::Mutex::new(Vec::new())));
    let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak_observer);

    // 1. Overlay with both lower and upper backed by FAT: verifies that overlay
    //    watch identity tokens propagate native FAT reservations for lower,
    //    upper, directories, and copy-up targets across full cache eviction
    //    and FAT slab ID reuse, without pinning FAT unmount or block storage.
    let (lower_fat, lower_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let lower_mount = Mountpoint::new_root(&lower_fat);
    let lower_root = lower_mount.root_location();
    let lower_sub = lower_root
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let lower_target = lower_sub
        .create("watched.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(lower_target)
            .unwrap()
            .write_at(b"fat-v1".as_slice(), 0),
        Ok(6)
    );
    let unrelated_lower = ["u1.txt", "u2.txt", "u3.txt", "u4.txt", "u5.txt", "u6.txt"];
    for name in unrelated_lower {
        let entry = lower_root.create(name, CreateSpec::Regular, ATTR).unwrap();
        drop(entry);
    }
    drop(lower_sub);
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.mountpoint().set_readonly(true).unwrap();

    let (upper_fat, upper_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let upper_mount = Mountpoint::new_root(&upper_fat);
    let upper_root = upper_mount.root_location();
    let upper_dir = upper_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let work_dir = upper_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();
    let upper_target = upper_dir
        .create("upper_only.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    drop(upper_target);
    let unrelated_upper = ["x1.txt", "x2.txt", "x3.txt", "x4.txt", "x5.txt", "x6.txt"];
    for name in unrelated_upper {
        let entry = upper_dir.create(name, CreateSpec::Regular, ATTR).unwrap();
        drop(entry);
    }

    let overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower_root.clone()],
            upper_dir: Some(upper_dir.clone()),
            work_dir: Some(work_dir.clone()),
        },
    )
    .unwrap();
    let overlay_mount = Mountpoint::new_root(&overlay_fs);
    let merged = overlay_mount.root_location();
    let overlay_fs_id = merged.mountpoint().filesystem_id();

    let sub = merged.lookup_no_follow("sub").unwrap();
    let watched_lower = sub.lookup_no_follow("watched.txt").unwrap();
    let watched_upper = merged.lookup_no_follow("upper_only.txt").unwrap();
    let sub_ino = sub.inode();
    let lower_ino = watched_lower.inode();
    let upper_ino = watched_upper.inode();
    let sub_token = sub
        .entry()
        .retain_inode_identity()
        .expect("overlay dir over FAT must retain identity");
    let lower_token = watched_lower
        .entry()
        .retain_inode_identity()
        .expect("overlay lower file over FAT must retain identity");
    let upper_token = watched_upper
        .entry()
        .retain_inode_identity()
        .expect("overlay upper file over FAT must retain identity");
    drop(watched_lower);
    drop(watched_upper);
    drop(sub);

    // Clear both overlay and native FAT caches so unreserved FAT IDs return to the slab.
    merged.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    upper_dir.entry().as_dir().unwrap().clear_cached_entries();
    assert!(observer.take_for(overlay_fs_id).is_empty());

    // Look up unrelated files to force FAT slab ID allocation/reuse and verify
    // none collide with the retained overlay identities.
    for name in unrelated_lower.into_iter().chain(unrelated_upper) {
        let other = merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), sub_ino);
        assert_ne!(other.inode(), lower_ino);
        assert_ne!(other.inode(), upper_ino);
        drop(other);
    }
    merged.entry().as_dir().unwrap().clear_cached_entries();
    lower_root.entry().as_dir().unwrap().clear_cached_entries();
    upper_dir.entry().as_dir().unwrap().clear_cached_entries();

    let sub_again = merged.lookup_no_follow("sub").unwrap();
    let lower_again = sub_again.lookup_no_follow("watched.txt").unwrap();
    let upper_again = merged.lookup_no_follow("upper_only.txt").unwrap();
    assert_eq!(sub_again.inode(), sub_ino);
    assert_eq!(lower_again.inode(), lower_ino);
    assert_eq!(upper_again.inode(), upper_ino);
    drop(lower_again);
    drop(upper_again);
    drop(sub_again);

    // Unlink upper-only file over FAT retires exactly once and recreation gets a fresh inode.
    merged.unlink("upper_only.txt", false).unwrap();
    assert_eq!(
        observer.take_for(overlay_fs_id),
        alloc::vec![InodeId::new(upper_ino)]
    );
    let recreated_upper = merged
        .create("upper_only.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_ne!(recreated_upper.inode(), upper_ino);
    drop(recreated_upper);

    // Unmounting overlay and both FAT backends succeeds while watch tokens remain alive.
    drop(merged);
    drop(overlay_mount);
    drop(overlay_fs);
    drop(upper_dir);
    drop(work_dir);
    drop(upper_root);
    drop(upper_mount);
    drop(upper_fat);
    drop(lower_root);
    drop(lower_mount);
    drop(lower_fat);
    assert_eq!(
        Arc::strong_count(&lower_storage),
        1,
        "overlay watch tokens must not pin lower FAT mount or storage"
    );
    assert_eq!(
        Arc::strong_count(&upper_storage),
        1,
        "overlay watch tokens must not pin upper FAT mount or storage"
    );
    drop(sub_token);
    drop(lower_token);
    drop(upper_token);

    // 2. Overlay with lower FAT and writable tmpfs upper: verifies copy-up from
    //    lower FAT preserves overlay identity across cache eviction & FAT slab
    //    churn, and whiteout unlink retires exactly once without pinning FAT.
    let (copy_fat, copy_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let copy_lower_mount = Mountpoint::new_root(&copy_fat);
    let copy_lower_root = copy_lower_mount.root_location();
    let copy_lower_sub = copy_lower_root
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let copy_lower_file = copy_lower_sub
        .create("watched.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    assert_eq!(
        open_write(copy_lower_file)
            .unwrap()
            .write_at(b"fat-v1".as_slice(), 0),
        Ok(6)
    );
    for name in unrelated_lower {
        let entry = copy_lower_root
            .create(name, CreateSpec::Regular, ATTR)
            .unwrap();
        drop(entry);
    }
    drop(copy_lower_sub);
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    copy_lower_root.mountpoint().set_readonly(true).unwrap();

    let tmp_root = Mountpoint::new_root(&tmpfs_in(&domain, None)).root_location();
    let tmp_upper = tmp_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let tmp_work = tmp_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();

    let copy_overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![copy_lower_root.clone()],
            upper_dir: Some(tmp_upper),
            work_dir: Some(tmp_work),
        },
    )
    .unwrap();
    let copy_overlay_mount = Mountpoint::new_root(&copy_overlay_fs);
    let copy_merged = copy_overlay_mount.root_location();
    let copy_fs_id = copy_merged.mountpoint().filesystem_id();

    let c_sub = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file = c_sub.lookup_no_follow("watched.txt").unwrap();
    let c_sub_ino = c_sub.inode();
    let c_file_ino = c_file.inode();
    let c_sub_token = c_sub.entry().retain_inode_identity().unwrap();
    let c_file_token = c_file.entry().retain_inode_identity().unwrap();
    drop(c_file);
    drop(c_sub);

    // Evict caches, churn FAT IDs, verify stable overlay identity before copy-up.
    copy_merged.entry().as_dir().unwrap().clear_cached_entries();
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_lower {
        let other = copy_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), c_sub_ino);
        assert_ne!(other.inode(), c_file_ino);
        drop(other);
    }
    let c_sub_before = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file_before = c_sub_before.lookup_no_follow("watched.txt").unwrap();
    assert_eq!(c_sub_before.inode(), c_sub_ino);
    assert_eq!(c_file_before.inode(), c_file_ino);

    // Copy-up lower FAT directory `sub` onto tmpfs upper (by creating a child
    // inside `sub`), then evict caches and churn FAT slab IDs again.
    let upper_child = c_sub_before
        .create("child_upper.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    let upper_child_ino = upper_child.inode();
    let upper_child_token = upper_child.entry().retain_inode_identity().unwrap();
    drop(upper_child);
    drop(c_file_before);
    drop(c_sub_before);
    copy_merged.entry().as_dir().unwrap().clear_cached_entries();
    copy_lower_root
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_lower {
        let other = copy_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), c_sub_ino);
        assert_ne!(other.inode(), c_file_ino);
        assert_ne!(other.inode(), upper_child_ino);
        drop(other);
    }
    let c_sub_after = copy_merged.lookup_no_follow("sub").unwrap();
    let c_file_after = c_sub_after.lookup_no_follow("watched.txt").unwrap();
    let c_upper_child_after = c_sub_after.lookup_no_follow("child_upper.txt").unwrap();
    assert_eq!(c_sub_after.inode(), c_sub_ino);
    assert_eq!(c_file_after.inode(), c_file_ino);
    assert_eq!(c_upper_child_after.inode(), upper_child_ino);
    drop(c_upper_child_after);

    // Whiteout unlink of lower FAT file defers retirement until final open handle drops.
    let open_lower = open_read(c_file_after).unwrap();
    c_sub_after.unlink("watched.txt", false).unwrap();
    assert!(observer.take_for(copy_fs_id).is_empty());
    drop(open_lower);
    assert_eq!(
        observer.take_for(copy_fs_id),
        alloc::vec![InodeId::new(c_file_ino)]
    );
    drop(c_sub_after);

    // Unmount overlay and lower FAT while watch tokens remain alive.
    drop(copy_merged);
    drop(copy_overlay_mount);
    drop(copy_overlay_fs);
    drop(copy_lower_root);
    drop(copy_lower_mount);
    drop(copy_fat);
    assert_eq!(
        Arc::strong_count(&copy_storage),
        1,
        "overlay copy-up watch tokens must not pin lower FAT mount or storage"
    );
    drop(upper_child_token);
    drop(c_sub_token);
    drop(c_file_token);

    // 3. Overlay with lower tmpfs and upper FAT: copy-up a directory onto upper
    //    FAT, evict all caches, churn upper FAT slab IDs, and verify the copied-up
    //    directory and new upper FAT file preserve their overlay identities.
    let tmp_lower_root = Mountpoint::new_root(&tmpfs_in(&domain, None)).root_location();
    tmp_lower_root
        .create("promoted_dir", CreateSpec::Directory, ATTR)
        .unwrap();
    tmp_lower_root.mountpoint().set_readonly(true).unwrap();

    let (fat_up, fat_up_storage) = crate::fat::test_memory_fat_filesystem(&domain);
    let fat_up_mount = Mountpoint::new_root(&fat_up);
    let fat_up_root = fat_up_mount.root_location();
    let fat_upper_dir = fat_up_root
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let fat_work_dir = fat_up_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();
    for name in unrelated_upper {
        let entry = fat_upper_dir
            .create(name, CreateSpec::Regular, ATTR)
            .unwrap();
        drop(entry);
    }

    let up_overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![tmp_lower_root],
            upper_dir: Some(fat_upper_dir.clone()),
            work_dir: Some(fat_work_dir.clone()),
        },
    )
    .unwrap();
    let up_overlay_mount = Mountpoint::new_root(&up_overlay_fs);
    let up_merged = up_overlay_mount.root_location();

    let pdir = up_merged.lookup_no_follow("promoted_dir").unwrap();
    let pdir_ino = pdir.inode();
    let pdir_token = pdir.entry().retain_inode_identity().unwrap();
    // Creating a file inside `promoted_dir` copies `promoted_dir` up onto FAT upper
    // and binds the new FAT upper key + reservation to the existing OverlayIdentity.
    let pfile = pdir
        .create("in_fat_upper.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    let pfile_ino = pfile.inode();
    let pfile_token = pfile.entry().retain_inode_identity().unwrap();
    drop(pfile);
    drop(pdir);

    up_merged.entry().as_dir().unwrap().clear_cached_entries();
    fat_upper_dir
        .entry()
        .as_dir()
        .unwrap()
        .clear_cached_entries();
    for name in unrelated_upper {
        let other = up_merged.lookup_no_follow(name).unwrap();
        assert_ne!(other.inode(), pdir_ino);
        assert_ne!(other.inode(), pfile_ino);
        drop(other);
    }
    let pdir_again = up_merged.lookup_no_follow("promoted_dir").unwrap();
    let pfile_again = pdir_again.lookup_no_follow("in_fat_upper.txt").unwrap();
    assert_eq!(pdir_again.inode(), pdir_ino);
    assert_eq!(pfile_again.inode(), pfile_ino);
    drop(pfile_again);
    drop(pdir_again);

    drop(up_merged);
    drop(up_overlay_mount);
    drop(up_overlay_fs);
    drop(fat_upper_dir);
    drop(fat_work_dir);
    drop(fat_up_root);
    drop(fat_up_mount);
    drop(fat_up);
    assert_eq!(
        Arc::strong_count(&fat_up_storage),
        1,
        "upper-FAT copy-up watch tokens must not pin FAT mount or storage"
    );
    drop(pfile_token);
    drop(pdir_token);
}

#[test]
fn overlay_lower_hardlink_alias_state_survives_owner_eviction_and_copy_up() {
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(ax_sync::Mutex<Vec<(FilesystemId, InodeId)>>);
    impl RecordingObserver {
        fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
            let mut events = self.0.lock();
            let mut matched = Vec::new();
            events.retain(|&(event_fs, ino)| {
                if event_fs == fs {
                    matched.push(ino);
                    false
                } else {
                    true
                }
            });
            matched
        }
    }
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = Arc::new(RecordingObserver(ax_sync::Mutex::new(Vec::new())));
    let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak_observer);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Seed three lower hardlink pairs for:
    // (a/b) pure lower unlink across cache eviction,
    // (c/d) copy-up + unlink across cache eviction,
    // (e/f) copy-up + rename overwrite across cache eviction.
    for (first, second, payload) in [
        ("a", "b", b"ab".as_slice()),
        ("c", "d", b"cd".as_slice()),
        ("e", "f", b"ef".as_slice()),
    ] {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(open_write(f.clone()).unwrap().write_at(payload, 0), Ok(2));
        lower.link(second, &f).unwrap();
    }
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    // 1. Pure lower hardlinks a/b: unlink a, evict all live dentries/owners, lookup b, unlink b.
    let node_a = merged.lookup_no_follow("a").unwrap();
    let ino_ab = node_a.inode();
    let token_ab = node_a.entry().retain_inode_identity().unwrap();
    drop(node_a);

    merged.unlink("a", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking first lower hardlink must not retire"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_b = merged.lookup_no_follow("b").unwrap();
    assert_eq!(node_b.inode(), ino_ab);
    let open_b = open_read(node_b).unwrap();
    merged.unlink("b", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "open handle on final lower hardlink must defer retirement"
    );
    drop(open_b);
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_ab)],
        "final owner drop after cache eviction must retire exactly once"
    );
    drop(token_ab);
    assert!(observer.take_for(fs_id).is_empty());

    // 2. Copy-up c, unlink c, evict owner/cache, lookup d (same inode), unlink d -> retire once.
    let node_c = merged.lookup_no_follow("c").unwrap();
    let ino_cd = node_c.inode();
    let token_cd = node_c.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(node_c).unwrap().write_at(b"c2".as_slice(), 0),
        Ok(2)
    );
    merged.unlink("c", false).unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "unlinking copied-up alias must not retire while lower peer d remains"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_d = merged.lookup_no_follow("d").unwrap();
    assert_eq!(node_d.inode(), ino_cd);
    let mut c_buf = [0u8; 2];
    assert_eq!(
        open_read(node_d.clone())
            .unwrap()
            .read_at(c_buf.as_mut_slice(), 0),
        Ok(2)
    );
    assert_eq!(
        &c_buf, b"c2",
        "remaining lower alias must preserve copied-up content after upper unlink + eviction"
    );
    drop(node_d);
    merged.unlink("d", false).unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_cd)],
        "removing remaining lower alias after copy-up + eviction must retire exactly once"
    );
    drop(token_cd);
    assert!(observer.take_for(fs_id).is_empty());

    // 3. Copy-up e, overwrite e via rename, evict owner/cache, lookup f (same inode), unlink f -> retire once.
    let node_e = merged.lookup_no_follow("e").unwrap();
    let ino_ef = node_e.inode();
    let token_ef = node_e.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(node_e).unwrap().write_at(b"e2".as_slice(), 0),
        Ok(2)
    );
    let repl = merged.create("repl", CreateSpec::Regular, ATTR).unwrap();
    drop(repl);
    merged.rename("repl", &merged, "e").unwrap();
    assert!(
        observer.take_for(fs_id).is_empty(),
        "rename-overwriting copied-up alias must not retire while lower peer f remains"
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    let node_f = merged.lookup_no_follow("f").unwrap();
    assert_eq!(node_f.inode(), ino_ef);
    let mut e_buf = [0u8; 2];
    assert_eq!(
        open_read(node_f.clone())
            .unwrap()
            .read_at(e_buf.as_mut_slice(), 0),
        Ok(2)
    );
    assert_eq!(
        &e_buf, b"e2",
        "remaining lower alias must preserve copied-up content after rename overwrite + eviction"
    );
    drop(node_f);
    merged.unlink("f", false).unwrap();
    assert_eq!(
        observer.take_for(fs_id),
        alloc::vec![InodeId::new(ino_ef)],
        "removing final lower alias after copy-up + rename overwrite + eviction must retire \
         exactly once"
    );
    drop(token_ef);
    assert!(observer.take_for(fs_id).is_empty());
}

#[test]
fn overlay_reconstructed_upper_and_lower_aliases_share_owner_data_and_retirement() {
    use axfs_ng_vfs::{FilesystemId, InodeId, InodeLifecycleObserver};

    struct RecordingObserver(ax_sync::Mutex<Vec<(FilesystemId, InodeId)>>);
    impl RecordingObserver {
        fn take_for(&self, fs: FilesystemId) -> Vec<InodeId> {
            let mut events = self.0.lock();
            let mut matched = Vec::new();
            events.retain(|&(event_fs, ino)| {
                if event_fs == fs {
                    matched.push(ino);
                    false
                } else {
                    true
                }
            });
            matched
        }
    }
    impl InodeLifecycleObserver for RecordingObserver {
        fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
            self.0.lock().push((filesystem, inode));
        }
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();
    let observer = Arc::new(RecordingObserver(ax_sync::Mutex::new(Vec::new())));
    let weak_observer: alloc::sync::Weak<dyn InodeLifecycleObserver> =
        Arc::downgrade(&observer) as alloc::sync::Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak_observer);

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    // Four lower hardlink pairs covering all combinations of:
    // - lookup order: (upper then lower) vs (lower then upper)
    // - FD close order: (upper FD first) vs (lower FD first)
    let cases = [
        ("u1", "l1", false, true),
        ("u2", "l2", false, false),
        ("u3", "l3", true, true),
        ("u4", "l4", true, false),
    ];
    for (first, second, ..) in cases {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link(second, &f).unwrap();
    }
    // Additional lower hardlink pairs for:
    // - (pa, pb): cross-dir rename into upper-only dir `d`, then rename `d` -> `e`,
    //   evict all caches, lower-first lookup on `pb`
    // - (ua, ub): unlink last visible upper alias `ua`, evict all caches,
    //   lower-first lookup on `ub`
    // - (ma, mb): missing private backing in work_dir propagates error
    for (first, second) in [("pa", "pb"), ("ua", "ub"), ("ma", "mb")] {
        let f = lower.create(first, CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link(second, &f).unwrap();
    }
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work.clone()),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();
    let fs_id = merged.mountpoint().filesystem_id();

    let list_work_backings = || -> alloc::vec::Vec<alloc::string::String> {
        let mut names = alloc::vec::Vec::new();
        work.read_dir(
            axfs_ng_vfs::DirectoryCursor::START,
            &mut |name: &[u8], _, _, _| {
                if let Ok(name) = core::str::from_utf8(name)
                    && name.starts_with(".overlay-backing-")
                {
                    names.push(alloc::string::String::from(name));
                }
                true
            },
        )
        .unwrap();
        names
    };

    for (upper_name, lower_name, lookup_lower_first, close_upper_first) in cases {
        // Copy-up `upper_name`, keep only a watch token, then evict all cached dentries/owners.
        let initial = merged.lookup_no_follow(upper_name).unwrap();
        let ino = initial.inode();
        let token = initial.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(initial).unwrap().write_at(b"up01".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(observer.take_for(fs_id).is_empty());

        // Reconstruct both aliases after eviction in the chosen lookup order.
        let (upper_loc, lower_loc) = if lookup_lower_first {
            let lower_loc = merged.lookup_no_follow(lower_name).unwrap();
            assert_eq!(lower_loc.inode(), ino);
            // Reading the lower alias immediately sees the promoted upper data
            // even before the upper path itself is looked up again.
            let mut buf = [0u8; 4];
            assert_eq!(
                open_read(lower_loc.clone())
                    .unwrap()
                    .read_at(buf.as_mut_slice(), 0),
                Ok(4)
            );
            assert_eq!(&buf, b"up01");

            let upper_loc = merged.lookup_no_follow(upper_name).unwrap();
            assert_eq!(upper_loc.inode(), ino);
            (upper_loc, lower_loc)
        } else {
            let upper_loc = merged.lookup_no_follow(upper_name).unwrap();
            let lower_loc = merged.lookup_no_follow(lower_name).unwrap();
            assert_eq!(upper_loc.inode(), ino);
            assert_eq!(lower_loc.inode(), ino);
            (upper_loc, lower_loc)
        };

        // Both aliases must share a single live owner and stay data-consistent.
        let upper_file = open_write(upper_loc.clone()).unwrap();
        let lower_file = open_write(lower_loc.clone()).unwrap();
        assert_eq!(upper_file.write_at(b"from".as_slice(), 0), Ok(4));
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(lower_loc.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"from");

        assert_eq!(lower_file.write_at(b"peer".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(upper_loc.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"peer");

        drop(upper_loc);
        drop(lower_loc);

        // Unlink both logical names while both FDs remain open.
        merged.unlink(upper_name, false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.unlink(lower_name, false).unwrap();
        assert!(
            observer.take_for(fs_id).is_empty(),
            "retirement must wait while both FDs are open"
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();

        // Closing the first FD (in either order) must NOT retire; closing the
        // last FD must emit retirement exactly once.
        if close_upper_first {
            drop(upper_file);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "closing upper FD while lower alias FD is still open must not retire"
            );
            drop(lower_file);
        } else {
            drop(lower_file);
            assert!(
                observer.take_for(fs_id).is_empty(),
                "closing lower alias FD while upper FD is still open must not retire"
            );
            drop(upper_file);
        }
        assert_eq!(
            observer.take_for(fs_id),
            alloc::vec![InodeId::new(ino)],
            "closing final open FD must emit retirement exactly once"
        );
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
        assert!(
            list_work_backings().is_empty(),
            "private work_dir backing link must be removed when last logical link disappears"
        );
    }

    // 5. Cross-dir rename into an upper-only directory `d`, then rename `d` -> `e`,
    //    retain pure token, evict all caches, and lookup lower alias `pb` FIRST.
    {
        let node_pa = merged.lookup_no_follow("pa").unwrap();
        let ino = node_pa.inode();
        let token = node_pa.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_pa).unwrap().write_at(b"mv01".as_slice(), 0),
            Ok(4)
        );
        let dir_d = merged.create("d", CreateSpec::Directory, ATTR).unwrap();
        merged.rename("pa", &dir_d, "pa").unwrap();
        drop(dir_d);
        merged.rename("d", &merged, "e").unwrap();
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(observer.take_for(fs_id).is_empty());

        let loc_pb = merged.lookup_no_follow("pb").unwrap();
        assert_eq!(loc_pb.inode(), ino);
        assert_eq!(
            loc_pb.metadata().unwrap().nlink,
            2,
            "hidden work_dir backing link must not inflate logical nlink"
        );
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_pb.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"mv01",
            "lower-first read after upper-only parent directory rename must observe copied-up data"
        );

        let dir_e = merged.lookup_no_follow("e").unwrap();
        let loc_ea = dir_e.lookup_no_follow("pa").unwrap();
        assert_eq!(loc_ea.inode(), ino);
        assert_eq!(loc_ea.metadata().unwrap().nlink, 2);

        let fd_pb = open_write(loc_pb.clone()).unwrap();
        let fd_ea = open_write(loc_ea.clone()).unwrap();
        assert_eq!(fd_pb.write_at(b"mv02".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_ea.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"mv02");
        assert_eq!(fd_ea.write_at(b"mv03".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_pb.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"mv03");

        drop(loc_pb);
        drop(loc_ea);
        dir_e.unlink("pa", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.unlink("pb", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        assert!(list_work_backings().is_empty());
        drop(dir_e);
        merged.entry().as_dir().unwrap().clear_cached_entries();

        drop(fd_pb);
        assert!(observer.take_for(fs_id).is_empty());
        drop(fd_ea);
        assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(ino)]);
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
    }

    // 6. Unlink the last visible upper alias `ua`, evict all caches, then lookup
    //    the remaining lower alias `ub` and verify data preservation and single retirement.
    {
        let node_ua = merged.lookup_no_follow("ua").unwrap();
        let ino = node_ua.inode();
        let token = node_ua.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_ua).unwrap().write_at(b"ul01".as_slice(), 0),
            Ok(4)
        );
        merged.unlink("ua", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        merged.entry().as_dir().unwrap().clear_cached_entries();

        let loc_ub = merged.lookup_no_follow("ub").unwrap();
        assert_eq!(loc_ub.inode(), ino);
        assert_eq!(loc_ub.metadata().unwrap().nlink, 1);
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_ub.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul01",
            "lower alias must retain copied-up data after last visible upper link is unlinked"
        );

        let fd_ub = open_write(loc_ub.clone()).unwrap();
        assert_eq!(fd_ub.write_at(b"ul02".as_slice(), 0), Ok(4));
        assert_eq!(
            open_read(loc_ub.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(&buf, b"ul02");
        drop(loc_ub);

        merged.unlink("ub", false).unwrap();
        assert!(observer.take_for(fs_id).is_empty());
        assert!(list_work_backings().is_empty());
        assert_eq!(fd_ub.location().metadata().unwrap().nlink, 0);
        drop(fd_ub);
        assert_eq!(observer.take_for(fs_id), alloc::vec![InodeId::new(ino)]);
        drop(token);
        assert!(observer.take_for(fs_id).is_empty());
    }

    // 7. Missing promoted private backing must propagate an error rather than
    //    silently falling back to stale lower content.
    {
        let node_ma = merged.lookup_no_follow("ma").unwrap();
        let token = node_ma.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_ma).unwrap().write_at(b"ms01".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();

        let backings = list_work_backings();
        assert_eq!(backings.len(), 1);
        work.unlink(&backings[0], false).unwrap();

        assert_eq!(
            merged.lookup_no_follow("mb").err(),
            Some(VfsError::Io),
            "missing private backing for promoted identity must return error, not stale lower data"
        );
        drop(token);
    }

    // 8. Unmounting an overlay with an active private backing link cleans up
    //    work_dir without being pinned by a retained watch token.
    {
        let u_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = u_lower.create("x", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"old!".as_slice(), 0),
            Ok(4)
        );
        u_lower.link("y", &f).unwrap();
        u_lower.mountpoint().set_readonly(true).unwrap();

        let u_upper = root.create("u_upper", CreateSpec::Directory, ATTR).unwrap();
        let u_work = root.create("u_work", CreateSpec::Directory, ATTR).unwrap();
        let u_fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![u_lower],
                upper_dir: Some(u_upper),
                work_dir: Some(u_work.clone()),
            },
        )
        .unwrap();
        let u_mount = Mountpoint::new_root(&u_fs);
        let u_merged = u_mount.root_location();

        let node_x = u_merged.lookup_no_follow("x").unwrap();
        let token = node_x.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_x).unwrap().write_at(b"new!".as_slice(), 0),
            Ok(4)
        );
        drop(u_merged);
        drop(u_mount);
        drop(u_fs);

        let mut leftover = alloc::vec::Vec::new();
        u_work
            .read_dir(
                axfs_ng_vfs::DirectoryCursor::START,
                &mut |name: &[u8], _, _, _| {
                    if let Ok(name) = core::str::from_utf8(name)
                        && name.starts_with(".overlay-backing-")
                    {
                        leftover.push(alloc::string::String::from(name));
                    }
                    true
                },
            )
            .unwrap();
        assert!(
            leftover.is_empty(),
            "unmounting overlay must clean up private backing links even while watch token is held"
        );
        drop(token);
    }

    // 9. Upper backend without hardlink support (FAT) must explicitly reject
    //    copy-up of a multi-link lower file rather than succeeding without
    //    shared backing guarantees.
    {
        let fat_lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = fat_lower.create("hl1", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        fat_lower.link("hl2", &f).unwrap();
        fat_lower.mountpoint().set_readonly(true).unwrap();

        let (fat_fs, _fat_storage) = crate::fat::test_memory_fat_filesystem(domain);
        let fat_root = Mountpoint::new_root(&fat_fs).root_location();
        let fat_upper = fat_root
            .create("upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let fat_work = fat_root
            .create("work", CreateSpec::Directory, ATTR)
            .unwrap();

        let ovl = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![fat_lower],
                upper_dir: Some(fat_upper),
                work_dir: Some(fat_work),
            },
        )
        .unwrap();
        let ovl_mount = Mountpoint::new_root(&ovl);
        let ovl_merged = ovl_mount.root_location();
        let node_hl1 = ovl_merged.lookup_no_follow("hl1").unwrap();
        assert!(
            open_write(node_hl1)
                .unwrap()
                .write_at(b"fail".as_slice(), 0)
                .is_err(),
            "copy-up of multi-link lower file on non-hardlink upper backend must be rejected"
        );
    }
}

#[test]
fn overlay_copied_slot_rejection_drops_last_identity_outside_registry_lock() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
    let upper = root.create("upper", CreateSpec::Directory, ATTR).unwrap();
    let work = root.create("work", CreateSpec::Directory, ATTR).unwrap();

    let lower_file = lower.create("victim", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        open_write(lower_file)
            .unwrap()
            .write_at(b"lower-data".as_slice(), 0),
        Ok(10)
    );
    lower.mountpoint().set_readonly(true).unwrap();

    let fs = new_overlayfs(
        domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper.clone()),
            work_dir: Some(work),
        },
    )
    .unwrap();
    let mount = Mountpoint::new_root(&fs);
    let merged = mount.root_location();

    // Copy-up `victim`, retain a watch token, then evict all overlay dentries/owners.
    let copied = merged.lookup_no_follow("victim").unwrap();
    let old_ino = copied.inode();
    let token = copied.entry().retain_inode_identity().unwrap();
    assert_eq!(
        open_write(copied)
            .unwrap()
            .write_at(b"upper-data".as_slice(), 0),
        Ok(10)
    );
    merged.entry().as_dir().unwrap().clear_cached_entries();

    // Externally remove the copied upper entry without a whiteout to expose
    // the copied lower slot again.
    upper.unlink("victim", false).unwrap();

    // Drop the watch token right before `get_or_create_for_file` drops the
    // rejected `Arc<OverlayIdentity>`. If `rejected` were still dropped under
    // `identities.0`, `OverlayIdentity::drop` would re-enter `identities.0`
    // and self-deadlock deterministically.
    let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
    let token_slot = Arc::new(ax_sync::Mutex::new(Some(token)));
    let token_for_hook = token_slot.clone();
    *overlay_fs.identity_rejected_drop_hook.lock() = Some(Box::new(move || {
        drop(token_for_hook.lock().take());
    }));

    let revealed = merged.lookup_no_follow("victim").unwrap();
    assert!(
        token_slot.lock().is_none(),
        "hook must have dropped the external watch token during copied-slot rejection"
    );
    assert_ne!(
        revealed.inode(),
        old_ino,
        "externally revealed copied lower slot must not reuse the old identity"
    );
    let mut buf = [0u8; 10];
    assert_eq!(
        open_read(revealed).unwrap().read_at(buf.as_mut_slice(), 0),
        Ok(10)
    );
    assert_eq!(&buf, b"lower-data");
}

#[test]
fn overlay_private_backing_cleanup_verifies_inode_and_retries_after_failure() {
    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    let list_work_backings = |work: &Location| -> Vec<String> {
        let mut names = Vec::new();
        work.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            if let Ok(name) = core::str::from_utf8(name)
                && name.starts_with(".overlay-backing-")
            {
                names.push(String::from(name));
            }
            true
        })
        .unwrap();
        names
    };

    let setup_pair = |tag: &str| {
        let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = lower.create("a", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link("b", &f).unwrap();
        lower.mountpoint().set_readonly(true).unwrap();

        let upper = root
            .create(&alloc::format!("{tag}_upper"), CreateSpec::Directory, ATTR)
            .unwrap();
        let work = root
            .create(&alloc::format!("{tag}_work"), CreateSpec::Directory, ATTR)
            .unwrap();
        let fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![lower],
                upper_dir: Some(upper),
                work_dir: Some(work.clone()),
            },
        )
        .unwrap();
        let mount = Mountpoint::new_root(&fs);
        let merged = mount.root_location();
        let node_a = merged.lookup_no_follow("a").unwrap();
        let node_b = merged.lookup_no_follow("b").unwrap();
        let token = node_a.entry().retain_inode_identity().unwrap();
        assert_eq!(
            open_write(node_a).unwrap().write_at(b"copy".as_slice(), 0),
            Ok(4)
        );
        let backings = list_work_backings(&work);
        assert_eq!(backings.len(), 1);
        (fs, mount, merged, work, node_b, token, backings[0].clone())
    };

    // 1. Same-name replacement in work_dir must be preserved during unmount cleanup.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("replace_unmount");
        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"keep-unmount".as_slice(), 0),
            Ok(12)
        );

        drop(node_b);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("unmount cleanup must not unlink a same-name replacement inode");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"keep-unmount");
    }

    // 2. Same-name replacement must be preserved during normal retirement,
    //    drop the stale registration, and stay preserved across unmount.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("replace_retire");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"keep-retire!".as_slice(), 0),
            Ok(12)
        );

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.retained_bindings.lock().is_empty(),
            "confirmed replacement must remove stale private backing registration"
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("normal retirement and unmount must preserve same-name replacement");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"keep-retire!");
    }

    // 3. Transient unlink failure during normal retirement retains registration
    //    so unmount cleanup retries and removes the matching private backing.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("retry_unlink");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(super::PrivateBackingRemoveFault::Unlink(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected unlink fault must have been exercised by normal retirement"
        );
        assert_eq!(
            overlay_fs.retained_bindings.lock().len(),
            1,
            "temporary unlink failure must retain registration for unmount retry"
        );
        assert!(
            work.lookup_no_follow(&backing_name).is_ok(),
            "backing entry should still exist after injected unlink failure"
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        assert!(
            list_work_backings(&work).is_empty(),
            "unmount cleanup must retry and unlink matching private backing after transient \
             failure"
        );
    }

    // 4. Transient lookup failure during normal retirement retains registration
    //    so unmount cleanup retries and removes the matching private backing.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) = setup_pair("retry_lookup");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(super::PrivateBackingRemoveFault::Lookup(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected lookup fault must have been exercised by normal retirement"
        );
        assert_eq!(
            overlay_fs.retained_bindings.lock().len(),
            1,
            "temporary lookup failure must retain registration for unmount retry"
        );
        assert!(work.lookup_no_follow(&backing_name).is_ok());
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        assert!(
            list_work_backings(&work).is_empty(),
            "unmount cleanup must retry and unlink matching private backing after transient \
             lookup failure"
        );
    }

    // 5. If initial removal fails transiently and the entry is later replaced
    //    before unmount, unmount retry must still check NativeInode and preserve
    //    the replacement.
    {
        let (fs, mount, merged, work, node_b, token, backing_name) =
            setup_pair("retry_then_replace");
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        *overlay_fs.private_backing_remove_fault.lock() =
            Some(super::PrivateBackingRemoveFault::Unlink(VfsError::Io));

        merged.unlink("a", false).unwrap();
        merged.unlink("b", false).unwrap();
        assert!(
            overlay_fs.private_backing_remove_fault.lock().is_none(),
            "injected unlink fault must have been exercised by normal retirement"
        );
        assert_eq!(overlay_fs.retained_bindings.lock().len(), 1);

        work.unlink(&backing_name, false).unwrap();
        let replacement = work
            .create(&backing_name, CreateSpec::Regular, ATTR)
            .unwrap();
        assert_eq!(
            open_write(replacement)
                .unwrap()
                .write_at(b"retry-keep!!".as_slice(), 0),
            Ok(12)
        );
        drop(node_b);
        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
        drop(token);

        let kept = work
            .lookup_no_follow(&backing_name)
            .expect("unmount retry must verify NativeInode and preserve replacement");
        let mut buf = [0u8; 12];
        assert_eq!(
            open_read(kept).unwrap().read_at(buf.as_mut_slice(), 0),
            Ok(12)
        );
        assert_eq!(&buf, b"retry-keep!!");
    }
}

#[test]
fn overlay_hardlink_recovery_without_watch_token_and_pure_lower_hide() {
    #[derive(Clone, Copy, Debug)]
    enum TokenMode {
        NoToken,
        DropBeforeEvict,
        HoldToken,
    }

    let _pages = lock_test_page_provider();
    let root = isolated_root();
    let domain = root.mountpoint().domain();

    let list_work_backings = |work: &Location| -> Vec<String> {
        let mut names = Vec::new();
        work.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            if let Ok(name) = core::str::from_utf8(name)
                && name.starts_with(".overlay-backing-")
            {
                names.push(String::from(name));
            }
            true
        })
        .unwrap();
        names
    };

    let make_overlay = |tag: &str| {
        let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let f = lower.create("a", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(f.clone())
                .unwrap()
                .write_at(b"orig".as_slice(), 0),
            Ok(4)
        );
        lower.link("b", &f).unwrap();
        lower.mountpoint().set_readonly(true).unwrap();

        let upper = root
            .create(&alloc::format!("{tag}_upper"), CreateSpec::Directory, ATTR)
            .unwrap();
        let work = root
            .create(&alloc::format!("{tag}_work"), CreateSpec::Directory, ATTR)
            .unwrap();
        let fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![lower],
                upper_dir: Some(upper),
                work_dir: Some(work.clone()),
            },
        )
        .unwrap();
        let mount = Mountpoint::new_root(&fs);
        let merged = mount.root_location();
        (fs, mount, merged, work)
    };

    // 1. Copy-up `a` to "ul01", unlink `a`, evict caches, lookup `b` across all 3 token modes.
    for (idx, mode) in [
        TokenMode::NoToken,
        TokenMode::DropBeforeEvict,
        TokenMode::HoldToken,
    ]
    .into_iter()
    .enumerate()
    {
        let (fs, mount, merged, work) = make_overlay(&alloc::format!("unlink_a_{idx}"));
        let node_a = merged.lookup_no_follow("a").unwrap();
        let ino = node_a.inode();
        let old_owner = Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
        let token = match mode {
            TokenMode::NoToken => None,
            TokenMode::DropBeforeEvict | TokenMode::HoldToken => {
                Some(node_a.entry().retain_inode_identity().unwrap())
            }
        };
        assert_eq!(
            open_write(node_a).unwrap().write_at(b"ul01".as_slice(), 0),
            Ok(4)
        );
        merged.unlink("a", false).unwrap();
        let held_token = match mode {
            TokenMode::NoToken => None,
            TokenMode::DropBeforeEvict => {
                drop(token);
                None
            }
            TokenMode::HoldToken => token,
        };
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            old_owner.upgrade().is_none(),
            "[{mode:?}] old InodeOwner must be evicted after cache clear"
        );

        let loc_b = merged.lookup_no_follow("b").unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(
            open_read(loc_b.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul01",
            "[{mode:?}] lower alias `b` must read copied-up `ul01` after `a` unlink + eviction"
        );
        assert_eq!(
            loc_b.inode(),
            ino,
            "[{mode:?}] lower alias `b` must keep logical inode after eviction"
        );
        assert_eq!(
            loc_b.metadata().unwrap().nlink,
            1,
            "[{mode:?}] logical nlink of `b` must be 1 (excluding private backing link)"
        );

        // Further write + evict must stay consistent.
        assert_eq!(
            open_write(loc_b).unwrap().write_at(b"ul02".as_slice(), 0),
            Ok(4)
        );
        merged.entry().as_dir().unwrap().clear_cached_entries();
        let loc_b2 = merged.lookup_no_follow("b").unwrap();
        assert_eq!(
            open_read(loc_b2.clone())
                .unwrap()
                .read_at(buf.as_mut_slice(), 0),
            Ok(4)
        );
        assert_eq!(
            &buf, b"ul02",
            "[{mode:?}] second write must survive eviction"
        );
        assert_eq!(loc_b2.metadata().unwrap().nlink, 1);
        drop(loc_b2);

        merged.unlink("b", false).unwrap();
        assert!(
            list_work_backings(&work).is_empty(),
            "[{mode:?}] private backing link must be removed once last logical link disappears"
        );
        drop(held_token);
        drop(merged);
        drop(mount);
        drop(fs);
    }

    // 2. Keep `a` linked, copy-up `a` to "ul01", evict caches, check both upper-first and lower-first
    //    reconstructions across all 3 token modes.
    for (idx, mode) in [
        TokenMode::NoToken,
        TokenMode::DropBeforeEvict,
        TokenMode::HoldToken,
    ]
    .into_iter()
    .enumerate()
    {
        for lower_first in [false, true] {
            let (fs, mount, merged, work) =
                make_overlay(&alloc::format!("keep_a_{idx}_{}", usize::from(lower_first)));
            let node_a = merged.lookup_no_follow("a").unwrap();
            let ino = node_a.inode();
            let old_owner =
                Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
            let token = match mode {
                TokenMode::NoToken => None,
                TokenMode::DropBeforeEvict | TokenMode::HoldToken => {
                    Some(node_a.entry().retain_inode_identity().unwrap())
                }
            };
            assert_eq!(
                open_write(node_a).unwrap().write_at(b"ul01".as_slice(), 0),
                Ok(4)
            );
            let held_token = match mode {
                TokenMode::NoToken => None,
                TokenMode::DropBeforeEvict => {
                    drop(token);
                    None
                }
                TokenMode::HoldToken => token,
            };
            merged.entry().as_dir().unwrap().clear_cached_entries();
            assert!(
                old_owner.upgrade().is_none(),
                "[{mode:?} lower_first={lower_first}] old owner must be dropped"
            );

            let (loc_a, loc_b) = if lower_first {
                let b = merged.lookup_no_follow("b").unwrap();
                let mut buf = [0u8; 4];
                assert_eq!(
                    open_read(b.clone()).unwrap().read_at(buf.as_mut_slice(), 0),
                    Ok(4)
                );
                assert_eq!(&buf, b"ul01");
                let a = merged.lookup_no_follow("a").unwrap();
                (a, b)
            } else {
                let a = merged.lookup_no_follow("a").unwrap();
                let b = merged.lookup_no_follow("b").unwrap();
                (a, b)
            };
            assert_eq!(loc_a.inode(), ino);
            assert_eq!(loc_b.inode(), ino);
            assert_eq!(loc_a.metadata().unwrap().nlink, 2);
            assert_eq!(loc_b.metadata().unwrap().nlink, 2);

            let mut buf = [0u8; 4];
            assert_eq!(
                open_write(loc_b.clone())
                    .unwrap()
                    .write_at(b"ul02".as_slice(), 0),
                Ok(4)
            );
            assert_eq!(
                open_read(loc_a.clone())
                    .unwrap()
                    .read_at(buf.as_mut_slice(), 0),
                Ok(4)
            );
            assert_eq!(&buf, b"ul02");
            drop(loc_a);
            drop(loc_b);
            merged.unlink("a", false).unwrap();
            merged.unlink("b", false).unwrap();
            assert!(list_work_backings(&work).is_empty());
            drop(held_token);
            drop(merged);
            drop(mount);
            drop(fs);
        }
    }

    // 3. Pure-lower hide `a` (without copy-up), evict caches, then write `b`:
    //    consumed lower slot `a` must not be forgotten, so writing `b` must not create
    //    an unnecessary private backing link.
    {
        let (fs, mount, merged, work) = make_overlay("pure_lower_hide");
        let node_a = merged.lookup_no_follow("a").unwrap();
        let old_owner = Arc::downgrade(&node_a.entry().downcast::<OverlayFile>().unwrap().owner);
        drop(node_a);
        merged.unlink("a", false).unwrap();
        merged.entry().as_dir().unwrap().clear_cached_entries();
        assert!(
            old_owner.upgrade().is_none(),
            "old owner must be evicted after pure-lower hide + cache clear"
        );

        let loc_b = merged.lookup_no_follow("b").unwrap();
        assert_eq!(
            loc_b.metadata().unwrap().nlink,
            1,
            "pure-lower alias `b` must report nlink=1 after sibling `a` was hidden and evicted"
        );
        assert_eq!(
            open_write(loc_b.clone())
                .unwrap()
                .write_at(b"solo".as_slice(), 0),
            Ok(4)
        );
        assert!(
            list_work_backings(&work).is_empty(),
            "writing sole remaining lower alias after sibling was hidden must not create a \
             private backing link"
        );
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();
        assert!(
            overlay_fs.retained_bindings.lock().is_empty(),
            "once all lower aliases are consumed without a private backing link, Active retention \
             must be released"
        );
        drop(overlay_fs);
        drop(loc_b);
        merged.unlink("b", false).unwrap();
        assert!(list_work_backings(&work).is_empty());
        drop(merged);
        drop(mount);
        drop(fs);
    }

    // 4. Plain lookups, unmodified multi-link files, and single-link normal copy-up
    //    must not accumulate permanent mount-scoped Active retention entries.
    {
        let lower = Mountpoint::new_root(&tmpfs_in(domain, None)).root_location();
        let single = lower.create("single", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(single).unwrap().write_at(b"one!".as_slice(), 0),
            Ok(4)
        );
        let pair = lower.create("p1", CreateSpec::Regular, ATTR).unwrap();
        assert_eq!(
            open_write(pair.clone())
                .unwrap()
                .write_at(b"two!".as_slice(), 0),
            Ok(4)
        );
        lower.link("p2", &pair).unwrap();
        lower.mountpoint().set_readonly(true).unwrap();

        let upper = root
            .create("no_retain_upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let work = root
            .create("no_retain_work", CreateSpec::Directory, ATTR)
            .unwrap();
        let fs = new_overlayfs(
            domain,
            OverlayOptions {
                lower_dirs: alloc::vec![lower],
                upper_dir: Some(upper),
                work_dir: Some(work.clone()),
            },
        )
        .unwrap();
        let mount = Mountpoint::new_root(&fs);
        let merged = mount.root_location();
        let overlay_fs = merged.entry().downcast::<OverlayDir>().unwrap().fs.clone();

        // Plain lookup of unmodified single-link and multi-link files.
        let _ = merged.lookup_no_follow("single").unwrap();
        let _ = merged.lookup_no_follow("p1").unwrap();
        let _ = merged.lookup_no_follow("p2").unwrap();
        assert!(overlay_fs.retained_bindings.lock().is_empty());

        // Single-link normal copy-up must not retain Active or create a private link.
        let s = merged.lookup_no_follow("single").unwrap();
        assert_eq!(
            open_write(s).unwrap().write_at(b"edit".as_slice(), 0),
            Ok(4)
        );
        assert!(overlay_fs.retained_bindings.lock().is_empty());
        assert!(list_work_backings(&work).is_empty());

        drop(overlay_fs);
        drop(merged);
        drop(mount);
        drop(fs);
    }
}
