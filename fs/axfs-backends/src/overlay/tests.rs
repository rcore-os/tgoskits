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
    right.rename("alias", &right, "moved").unwrap();
    assert!(right.lookup_no_follow("moved").unwrap().ptr_eq(&alias));
    assert!(left.lookup_no_follow("file").unwrap().ptr_eq(&original));
}

fn build_setid_overlay_root() -> Location {
    let domain = VfsDomain::new();
    let lower_fs = crate::memory::MemoryFs::create(
        &domain,
        axfs_ramfs::MemoryKind::Ramfs,
        ax_fs_ng::file::resident_file,
    )
    .0;
    let lower_root = Mountpoint::new_root(&lower_fs).root_location();
    let lower_file = lower_root
        .create(
            "target",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::from_bits_truncate(0o6755), 0, 0),
        )
        .unwrap();
    let initial = alloc::vec![b'x'; 4096];
    lower_file
        .entry()
        .as_file()
        .unwrap()
        .write_at(&initial, 0)
        .unwrap();
    lower_file
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o6755)),
            ..Default::default()
        })
        .unwrap();

    let upper_fs = tmpfs_in(&domain, None);
    let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
    let upper_dir = upper_mount
        .create("upper", CreateSpec::Directory, ATTR)
        .unwrap();
    let work_dir = upper_mount
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();

    let overlay_fs = new_overlayfs(
        &domain,
        OverlayOptions {
            lower_dirs: alloc::vec![lower_root],
            upper_dir: Some(upper_dir),
            work_dir: Some(work_dir),
        },
    )
    .unwrap();
    Mountpoint::new_root(&overlay_fs).root_location()
}

#[test]
fn overlay_set_len_operate_range_and_o_trunc_clear_setid() {
    use ax_fs_ng::os::memory::test_support::with_test_page_provider;
    use axfs_ng_vfs::FileRangeOperation;

    with_test_page_provider(true, |_| {
        let root = build_setid_overlay_root();
        let loc = root.lookup_no_follow("target").unwrap();
        let setid = NodePermission::from_bits_truncate(0o6755);
        let cleared = 0o0755;

        assert_eq!(loc.metadata().unwrap().mode.bits(), setid.bits());

        // set_len must route through upper File::set_len and clear set-id.
        open_write(loc.clone()).unwrap().set_len(2048).unwrap();
        assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);

        // Re-arm and verify operate_range(PunchHole) clears set-id.
        loc.update_metadata(MetadataUpdate {
            mode: Some(setid),
            ..Default::default()
        })
        .unwrap();
        open_write(loc.clone())
            .unwrap()
            .operate_range(0, 512, FileRangeOperation::PunchHole)
            .unwrap();
        assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);

        // Re-arm and verify O_TRUNC clears set-id.
        loc.update_metadata(MetadataUpdate {
            mode: Some(setid),
            ..Default::default()
        })
        .unwrap();
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open_loc(loc.clone())
            .unwrap();
        assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);
    });
}

#[test]
fn overlay_concurrent_mutations_and_independent_lookup_metadata_updates_do_not_deadlock() {
    use core::time::Duration;
    use std::sync::mpsc;

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;
    use axfs_ng_vfs::FileRangeOperation;

    with_test_page_provider(true, |_| {
        let root = build_setid_overlay_root();
        let loc_mut = root.lookup_no_follow("target").unwrap();
        let loc_meta = root.lookup_no_follow("target").unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let tx1 = done_tx.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..32u64 {
                let file = open_write(loc_mut.clone()).unwrap();
                file.write_at(&b"overlay-data"[..], 0).unwrap();
                file.set_len(128 + i).unwrap();
                file.operate_range(0, 64, FileRangeOperation::PunchHole)
                    .unwrap();
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open_loc(loc_mut.clone())
                    .unwrap();
            }
            tx1.send("writer").unwrap();
        });
        let metadata_updater = std::thread::spawn(move || {
            for _ in 0..64 {
                loc_meta
                    .update_metadata(MetadataUpdate {
                        mode: Some(NodePermission::from_bits_truncate(0o6755)),
                        ..Default::default()
                    })
                    .unwrap();
            }
            done_tx.send("metadata").unwrap();
        });

        let first = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("overlay concurrent mutation/update_metadata deadlocked");
        let second = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("overlay concurrent mutation/update_metadata deadlocked");
        assert_ne!(first, second);
        writer.join().unwrap();
        metadata_updater.join().unwrap();
    });
}

#[test]
fn overlay_concurrent_o_append_is_atomic_across_independent_opens() {
    use std::sync::Barrier;

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        const THREADS: usize = 4;
        const RECORDS_PER_THREAD: usize = 32;
        const RECORD_LEN: usize = 64;

        let root = build_setid_overlay_root();
        let initial_len = root.lookup_no_follow("target").unwrap().len().unwrap() as usize;
        assert_eq!(initial_len, 4096);

        let run_wave = |wave: u8, expected_start_len: usize| -> Vec<([u8; RECORD_LEN], usize)> {
            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for tid in 0..THREADS {
                let root = root.clone();
                let barrier = barrier.clone();
                handles.push(std::thread::spawn(move || {
                    let loc = root.lookup_no_follow("target").unwrap();
                    let file = OpenOptions::new()
                        .write(true)
                        .append(true)
                        .open_loc(loc)
                        .unwrap()
                        .into_file()
                        .unwrap();
                    let mut records = Vec::with_capacity(RECORDS_PER_THREAD);
                    barrier.wait();
                    for seq in 0..RECORDS_PER_THREAD {
                        let mut rec = [0u8; RECORD_LEN];
                        rec[0] = wave;
                        rec[1] = tid as u8;
                        rec[2] = seq as u8;
                        for (idx, byte) in rec[3..].iter_mut().enumerate() {
                            *byte = ((wave as usize * 31 + tid * 17 + seq * 7 + idx) & 0xff) as u8;
                        }
                        let written = file.write(&rec[..]).unwrap();
                        assert_eq!(written, RECORD_LEN);
                        let new_pos = file.position().unwrap() as usize;
                        records.push((rec, new_pos));
                    }
                    records
                }));
            }

            let mut all_records = Vec::with_capacity(THREADS * RECORDS_PER_THREAD);
            for handle in handles {
                all_records.extend(handle.join().unwrap());
            }

            let expected_end_len = expected_start_len + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
            let mut offsets: Vec<usize> = all_records.iter().map(|(_, pos)| *pos).collect();
            offsets.sort_unstable();
            let expected_offsets: Vec<usize> = (1..=(THREADS * RECORDS_PER_THREAD))
                .map(|idx| expected_start_len + idx * RECORD_LEN)
                .collect();
            assert_eq!(
                offsets, expected_offsets,
                "concurrent O_APPEND produced colliding or gapped offsets in wave {wave}"
            );

            let check_loc = root.lookup_no_follow("target").unwrap();
            assert_eq!(check_loc.len().unwrap() as usize, expected_end_len);
            all_records
        };

        // Wave 1: file starts in lower only, exercising concurrent copy-up + O_APPEND.
        let wave1 = run_wave(1, initial_len);
        let target_after_wave1 = root.lookup_no_follow("target").unwrap();
        assert_eq!(target_after_wave1.metadata().unwrap().mode.bits(), 0o0755);

        // Wave 2: file is already materialized in upper across fresh independent opens.
        let wave1_end = initial_len + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
        let wave2 = run_wave(2, wave1_end);

        let total_len = wave1_end + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
        let reader_loc = root.lookup_no_follow("target").unwrap();
        assert_eq!(reader_loc.len().unwrap() as usize, total_len);
        let reader = open_read(reader_loc).unwrap();
        let mut content = alloc::vec![0u8; total_len];
        let mut read_offset = 0;
        while read_offset < total_len {
            let n = reader
                .read_at(&mut content[read_offset..], read_offset as u64)
                .unwrap();
            assert!(n > 0);
            read_offset += n;
        }

        assert!(content[..initial_len].iter().all(|&b| b == b'x'));
        for (rec, end_pos) in wave1.into_iter().chain(wave2) {
            let start_pos = end_pos - RECORD_LEN;
            assert_eq!(
                &content[start_pos..end_pos],
                &rec[..],
                "record at offset {start_pos} was overwritten or corrupted"
            );
        }
    });
}

#[test]
fn overlay_stale_lower_handle_touches_upper_atime_after_copy_up() {
    use core::time::Duration;

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let domain = VfsDomain::new();
        let lower_fs = crate::memory::MemoryFs::create(
            &domain,
            axfs_ramfs::MemoryKind::Ramfs,
            ax_fs_ng::file::resident_file,
        )
        .0;
        let lower_root = Mountpoint::new_root(&lower_fs).root_location();
        let lower_file = lower_root
            .create(
                "target",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
            )
            .unwrap();
        lower_file
            .entry()
            .as_file()
            .unwrap()
            .write_at(b"lower-data", 0)
            .unwrap();
        let initial_atime = Duration::from_secs(1_111_000_000);
        lower_file
            .update_metadata(MetadataUpdate {
                atime: Some(initial_atime),
                ..Default::default()
            })
            .unwrap();

        let upper_fs = tmpfs_in(&domain, None);
        let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
        let upper_dir = upper_mount
            .create("upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let work_dir = upper_mount
            .create("work", CreateSpec::Directory, ATTR)
            .unwrap();

        let overlay_fs = new_overlayfs(
            &domain,
            OverlayOptions {
                lower_dirs: alloc::vec![lower_root],
                upper_dir: Some(upper_dir.clone()),
                work_dir: Some(work_dir),
            },
        )
        .unwrap();
        let root = Mountpoint::new_root(&overlay_fs).root_location();

        // Open a handle while the file exists only in lower (upper == None).
        let stale_handle = root.lookup_no_follow("target").unwrap();
        assert!(upper_dir.lookup_no_follow("target").is_err());

        // Touching atime before copy-up must neither copy up nor modify lower.
        stale_handle
            .touch_atime(Duration::from_secs(1_222_000_000))
            .unwrap();
        assert!(upper_dir.lookup_no_follow("target").is_err());
        assert_eq!(lower_file.metadata().unwrap().atime, initial_atime);

        // Trigger copy-up through the overlay filesystem.
        let writer_loc = root.lookup_no_follow("target").unwrap();
        open_write(writer_loc)
            .unwrap()
            .write_at(&b"upper-data"[..], 0)
            .unwrap();
        let upper_file = upper_dir.lookup_no_follow("target").unwrap();

        // The original pre-copy-up handle must dynamically locate and update upper's atime.
        let new_atime = Duration::from_secs(1_700_000_000);
        stale_handle.touch_atime(new_atime).unwrap();
        assert_eq!(upper_file.metadata().unwrap().atime, new_atime);
        assert_eq!(stale_handle.metadata().unwrap().atime, new_atime);
        assert_eq!(lower_file.metadata().unwrap().atime, initial_atime);
    });
}

#[test]
fn overlay_independent_lookups_share_inode_lock_and_serialize_metadata_rmw() {
    use core::{
        sync::atomic::{AtomicBool, AtomicUsize},
        time::Duration,
    };
    use std::sync::Barrier;

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;

    with_test_page_provider(true, |_| {
        let root = build_setid_overlay_root();
        let loc_a = root.lookup_no_follow("target").unwrap();
        let loc_b = root.lookup_no_follow("target").unwrap();

        // Two independent lower-only lookups must share the same InodeLock before copy-up.
        assert!(loc_a.inode_lock().ptr_eq(&loc_b.inode_lock()));

        // Phase 1: serialize concurrent metadata RMW across copy-up without stale mode overwrite.
        let active = Arc::new(AtomicUsize::new(0));
        let holder_entered = Arc::new(AtomicBool::new(false));
        let holder_released = Arc::new(AtomicBool::new(false));

        let loc_a_t1 = loc_a.clone();
        let active_t1 = active.clone();
        let entered_t1 = holder_entered.clone();
        let released_t1 = holder_released.clone();
        let t1 = std::thread::spawn(move || {
            loc_a_t1.with_inode_lock(|guard| {
                assert_eq!(active_t1.fetch_add(1, Ordering::SeqCst), 0);
                entered_t1.store(true, Ordering::Release);
                let meta = loc_a_t1.metadata().unwrap();
                std::thread::sleep(Duration::from_millis(25));
                // Simulate fchownat RMW: update owner and clear set-id bits, triggering copy-up.
                let cleared = NodePermission::from_bits_truncate(meta.mode.bits() & !0o6000);
                loc_a_t1
                    .update_metadata_locked(
                        guard,
                        MetadataUpdate {
                            owner: Some((1001, 1002)),
                            mode: Some(cleared),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                released_t1.store(true, Ordering::Release);
                assert_eq!(active_t1.fetch_sub(1, Ordering::SeqCst), 1);
            });
        });

        let loc_b_t2 = loc_b.clone();
        let active_t2 = active.clone();
        let entered_t2 = holder_entered.clone();
        let released_t2 = holder_released.clone();
        let t2 = std::thread::spawn(move || {
            while !entered_t2.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            loc_b_t2.with_inode_lock(|guard| {
                // Must wait until t1 finishes copy-up and releases the shared lock.
                assert!(released_t2.load(Ordering::Acquire));
                assert_eq!(active_t2.fetch_add(1, Ordering::SeqCst), 0);
                let meta = loc_b_t2.metadata().unwrap();
                // Must observe t1's updated owner and cleared set-id bits.
                assert_eq!((meta.uid, meta.gid), (1001, 1002));
                assert_eq!(meta.mode.bits(), 0o0755);
                let with_sticky = NodePermission::from_bits_truncate(meta.mode.bits() | 0o1000);
                loc_b_t2
                    .update_metadata_locked(
                        guard,
                        MetadataUpdate {
                            mode: Some(with_sticky),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                assert_eq!(active_t2.fetch_sub(1, Ordering::SeqCst), 1);
            });
        });

        t1.join().unwrap();
        t2.join().unwrap();

        // Fresh post-copy-up lookup (backed by upper) must still share the same lock.
        let loc_c = root.lookup_no_follow("target").unwrap();
        assert!(loc_a.inode_lock().ptr_eq(&loc_c.inode_lock()));
        let after_phase1 = loc_c.metadata().unwrap();
        assert_eq!((after_phase1.uid, after_phase1.gid), (1001, 1002));
        assert_eq!(after_phase1.mode.bits(), 0o1755);

        // Phase 2: repeated concurrent RMW rounds on already-upper independent lookups
        // plus content writes must never lose chmod bits to a stale fchownat RMW (Window B).
        for round in 0..32u32 {
            loc_c
                .update_metadata(MetadataUpdate {
                    owner: Some((0, 0)),
                    mode: Some(NodePermission::from_bits_truncate(0o0750)),
                    ..Default::default()
                })
                .unwrap();

            let barrier = Arc::new(Barrier::new(3));
            let active_round = Arc::new(AtomicUsize::new(0));

            let b1 = barrier.clone();
            let l1 = root.lookup_no_follow("target").unwrap();
            let a1 = active_round.clone();
            let chown_thread = std::thread::spawn(move || {
                b1.wait();
                l1.with_inode_lock(|guard| {
                    assert_eq!(a1.fetch_add(1, Ordering::SeqCst), 0);
                    let meta = l1.metadata().unwrap();
                    std::thread::yield_now();
                    l1.update_metadata_locked(
                        guard,
                        MetadataUpdate {
                            owner: Some((2000 + round, 3000 + round)),
                            mode: Some(meta.mode),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    assert_eq!(a1.fetch_sub(1, Ordering::SeqCst), 1);
                });
            });

            let b2 = barrier.clone();
            let l2 = root.lookup_no_follow("target").unwrap();
            let a2 = active_round.clone();
            let chmod_thread = std::thread::spawn(move || {
                b2.wait();
                l2.with_inode_lock(|guard| {
                    assert_eq!(a2.fetch_add(1, Ordering::SeqCst), 0);
                    let meta = l2.metadata().unwrap();
                    std::thread::yield_now();
                    let updated = NodePermission::from_bits_truncate(meta.mode.bits() | 0o1000);
                    l2.update_metadata_locked(
                        guard,
                        MetadataUpdate {
                            mode: Some(updated),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    assert_eq!(a2.fetch_sub(1, Ordering::SeqCst), 1);
                });
            });

            let b3 = barrier.clone();
            let l3 = root.lookup_no_follow("target").unwrap();
            let writer_thread = std::thread::spawn(move || {
                b3.wait();
                open_write(l3)
                    .unwrap()
                    .write_at(&b"rmw-test"[..], 0)
                    .unwrap();
            });

            chown_thread.join().unwrap();
            chmod_thread.join().unwrap();
            writer_thread.join().unwrap();

            let final_meta = loc_c.metadata().unwrap();
            assert_eq!(
                (final_meta.uid, final_meta.gid),
                (2000 + round, 3000 + round)
            );
            assert_eq!(
                final_meta.mode.bits() & 0o1000,
                0o1000,
                "round {round} lost sticky bit to stale RMW overwrite"
            );
        }
    });
}

#[cfg(feature = "ext4")]
#[test]
fn overlay_writeback_location_flushes_ext4_upper_dirty_pages() {
    use std::sync::Mutex as StdMutex;

    use ax_block::{BlockDevice, BlockError, BlockResult, block::BlockRegion};
    use ax_fs_ng::{file::CachedFile, os::memory::test_support::with_test_page_provider};
    use rsext4::{
        BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
        WriteFlags,
        error::{Ext4Error, Ext4Result},
    };

    const DEVICE_BYTES: usize = 64 * 1024 * 1024;
    const SECTOR_BYTES: usize = 512;

    #[derive(Clone)]
    struct MemDisk {
        storage: Arc<StdMutex<Vec<u8>>>,
    }

    impl BlockDevice for MemDisk {
        fn fork_io(&self) -> BlockResult<Box<dyn BlockDevice>> {
            Ok(Box::new(self.clone()))
        }

        fn name(&self) -> &str {
            "overlay-ext4-upper-test"
        }

        fn num_blocks(&self) -> u64 {
            (self.storage.lock().unwrap().len() / SECTOR_BYTES) as u64
        }

        fn block_size(&self) -> usize {
            SECTOR_BYTES
        }

        fn physical_block_size(&self) -> usize {
            SECTOR_BYTES
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn supports_flush(&self) -> bool {
            true
        }

        fn supports_fua(&self) -> bool {
            false
        }

        fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
            let start = usize::try_from(block_id)
                .map_err(|_| BlockError::InvalidRequest)?
                .checked_mul(SECTOR_BYTES)
                .ok_or(BlockError::InvalidRequest)?;
            let end = start
                .checked_add(buf.len())
                .ok_or(BlockError::InvalidRequest)?;
            let storage = self.storage.lock().unwrap();
            let src = storage.get(start..end).ok_or(BlockError::InvalidRequest)?;
            buf.copy_from_slice(src);
            Ok(())
        }

        fn write_block(&mut self, block_id: u64, buf: &[u8]) -> BlockResult {
            let start = usize::try_from(block_id)
                .map_err(|_| BlockError::InvalidRequest)?
                .checked_mul(SECTOR_BYTES)
                .ok_or(BlockError::InvalidRequest)?;
            let end = start
                .checked_add(buf.len())
                .ok_or(BlockError::InvalidRequest)?;
            let mut storage = self.storage.lock().unwrap();
            let dst = storage
                .get_mut(start..end)
                .ok_or(BlockError::InvalidRequest)?;
            dst.copy_from_slice(buf);
            Ok(())
        }

        fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
            Err(BlockError::Unsupported)
        }

        fn flush(&mut self) -> BlockResult {
            Ok(())
        }
    }

    impl BlockIo for MemDisk {
        fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
            let len = SECTOR_BYTES
                .checked_mul(count as usize)
                .ok_or_else(Ext4Error::overflow)?;
            self.write_block(sector.raw(), &buffer[..len])
                .map_err(|_| Ext4Error::io())
        }

        fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
            let len = SECTOR_BYTES
                .checked_mul(count as usize)
                .ok_or_else(Ext4Error::overflow)?;
            self.read_block(sector.raw(), &mut buffer[..len])
                .map_err(|_| Ext4Error::io())
        }

        fn write_with_flags(
            &mut self,
            buffer: &[u8],
            sector: SectorId,
            count: u32,
            _flags: WriteFlags,
        ) -> Ext4Result<()> {
            self.write(buffer, sector, count)
        }

        fn geometry(&self) -> DeviceGeometry {
            DeviceGeometry::new(SECTOR_BYTES as u32, self.num_blocks())
                .with_physical_block_size(SECTOR_BYTES as u32)
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities {
                read_only: false,
                flush: true,
                barrier: true,
                fua: false,
                ..DeviceCapabilities::default()
            }
        }

        fn flush(&mut self) -> Ext4Result<()> {
            Ok(())
        }

        fn barrier(&mut self) -> Ext4Result<()> {
            Ok(())
        }
    }

    struct FixedClock;

    impl Clock for FixedClock {
        fn now(&self) -> Ext4Result<Ext4Timestamp> {
            Ok(Ext4Timestamp::new(1_700_000_000, 0))
        }
    }

    with_test_page_provider(true, |_| {
        let storage = Arc::new(StdMutex::new(alloc::vec![0u8; DEVICE_BYTES]));
        let blocks = (DEVICE_BYTES / SECTOR_BYTES) as u64;
        rsext4::format(
            MemDisk {
                storage: Arc::clone(&storage),
            },
            FixedClock,
            MkfsOptions::default(),
        )
        .expect("format ext4 upper image");

        let upper_fs = crate::ext4::mount_test_volume(
            Box::new(MemDisk {
                storage: Arc::clone(&storage),
            }),
            BlockRegion::from_num_blocks(blocks),
            false,
            None,
        )
        .expect("mount ext4 upper volume");
        let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
        let upper_dir = upper_mount
            .create("upper", CreateSpec::Directory, ATTR)
            .unwrap();
        let work_dir = upper_mount
            .create("work", CreateSpec::Directory, ATTR)
            .unwrap();

        let lower_fs = crate::memory::ramfs();
        let lower_root = Mountpoint::new_root(&lower_fs).root_location();
        let lower_file = lower_root
            .create(
                "target",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
            )
            .unwrap();
        lower_file
            .entry()
            .as_file()
            .unwrap()
            .write_at(b"lower-init!", 0)
            .unwrap();

        let overlay_fs = new_overlayfs(
            ax_fs_ng::filesystem_domain(),
            OverlayOptions {
                lower_dirs: alloc::vec![lower_root],
                upper_dir: Some(upper_dir.clone()),
                work_dir: Some(work_dir),
            },
        )
        .unwrap();
        let overlay_root = Mountpoint::new_root(&overlay_fs).root_location();

        // Pre-copy-up: writeback_location must be a no-op and must not trigger copy-up.
        let overlay_loc = overlay_root.lookup_no_follow("target").unwrap();
        assert!(overlay_loc.cache_backing_location().is_none());
        CachedFile::writeback_location(&overlay_loc).unwrap();
        assert!(upper_dir.lookup_no_follow("target").is_err());

        // Copy up with an initial write and flush so the upper ext4 inode has baseline data.
        open_write(overlay_loc.clone())
            .unwrap()
            .write_at(&b"start-upper"[..], 0)
            .unwrap();
        let upper_file = upper_dir.lookup_no_follow("target").unwrap();
        let upper_cached = CachedFile::get_or_create(upper_file.clone()).unwrap();
        upper_cached.sync(false).unwrap();
        assert!(upper_cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

        // Write new data through the overlay; dirty page stays in upper's page cache.
        open_write(overlay_loc.clone())
            .unwrap()
            .write_at(&b"dirty-upper"[..], 0)
            .unwrap();
        let backing = overlay_loc
            .cache_backing_location()
            .expect("copied-up overlay file exposes upper backing location");
        assert_eq!(backing.inode(), upper_file.inode());
        assert_eq!(upper_cached.dirty_pages_in_range(0, 1).unwrap(), [0]);

        let mut raw_before = [0u8; 11];
        assert_eq!(
            upper_file
                .entry()
                .as_file()
                .unwrap()
                .read_at(&mut raw_before, 0)
                .unwrap(),
            11
        );
        assert_eq!(&raw_before, b"start-upper");

        // Calling CachedFile::writeback_location on the overlay Location must flush
        // upper's dirty page into the ext4 backing inode.
        CachedFile::writeback_location(&overlay_loc).unwrap();
        assert!(upper_cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

        let mut raw_after = [0u8; 11];
        assert_eq!(
            upper_file
                .entry()
                .as_file()
                .unwrap()
                .read_at(&mut raw_after, 0)
                .unwrap(),
            11
        );
        assert_eq!(&raw_after, b"dirty-upper");

        // Flush the ext4 upper volume and verify persistence via a fresh read-only mount.
        upper_file.sync(false).unwrap();
        let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
        let recovered_fs = crate::ext4::mount_test_volume(
            Box::new(MemDisk { storage: snapshot }),
            BlockRegion::from_num_blocks(blocks),
            true,
            None,
        )
        .expect("remount snapshot read-only");
        let recovered_root = Mountpoint::new_root(&recovered_fs).root_location();
        let recovered_upper = recovered_root.lookup_no_follow("upper").unwrap();
        let recovered_file = recovered_upper.lookup_no_follow("target").unwrap();
        let mut persisted = [0u8; 11];
        assert_eq!(
            recovered_file
                .entry()
                .as_file()
                .unwrap()
                .read_at(&mut persisted, 0)
                .unwrap(),
            11
        );
        assert_eq!(&persisted, b"dirty-upper");
    });
}
