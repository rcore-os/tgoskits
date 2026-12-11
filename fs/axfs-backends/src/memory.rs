//! RAM filesystems backed by the runtime’s shared resident pages.

use alloc::sync::Arc;
use core::num::NonZeroU64;

use ax_fs_ng::{file::resident_file, filesystem_domain};
use axfs_ng_vfs::Filesystem;
pub use axfs_ramfs::MemoryFs;
use axfs_ramfs::MemoryKind;

/// Creates a tmpfs instance with its default limits.
pub fn tmpfs() -> Filesystem {
    tmpfs_with_handle().0
}

/// Creates a tmpfs instance with explicitly configured limits.
pub fn tmpfs_with_limits(bytes: Option<u64>, inodes: Option<NonZeroU64>) -> Filesystem {
    MemoryFs::create_with_ordered_names(
        filesystem_domain(),
        MemoryKind::Tmpfs { bytes, inodes },
        resident_file,
    )
    .0
}

/// Creates the internal tmpfs used for anonymous files.
pub fn tmpfs_with_handle() -> (Filesystem, Arc<MemoryFs>) {
    let kind = MemoryKind::Tmpfs {
        bytes: None,
        inodes: None,
    };
    MemoryFs::create_with_ordered_names(filesystem_domain(), kind, resident_file)
}

/// Creates an empty ramfs filesystem.
pub fn ramfs() -> Filesystem {
    MemoryFs::create_with_ordered_names(filesystem_domain(), MemoryKind::Ramfs, resident_file).0
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use axfs_ng_vfs::{CreateAttr, CreateSpec, NodePermission, VfsError};

    use super::*;

    #[test]
    fn renamed_directories_and_bound_files_survive_cache_eviction() {
        use axfs_ng_vfs::{
            InstallEffect, Location, Mountpoint, RemoveEffect, RenameOptions, SlotAfter, VfsDomain,
        };

        let domain = VfsDomain::new();
        let (fs, _) = MemoryFs::create_transactional(&domain, MemoryKind::Ramfs, resident_file);
        let root = Mountpoint::new_root(&fs).root_location();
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
        use axfs_ng_vfs::{Mountpoint, RenameOptions, RenameSlotEffect};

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
        let rejected = root
            .rename_with_report("source", &live, "target", RenameOptions::WHITEOUT)
            .unwrap();
        assert_eq!(rejected.status, Err(VfsError::OperationNotSupported));
        assert!(matches!(
            rejected.slots,
            [RenameSlotEffect::Unchanged, RenameSlotEffect::Unchanged]
        ));
        assert!(root.lookup_no_follow("source").unwrap().ptr_eq(&source));
        assert!(matches!(
            live.lookup_no_follow("target"),
            Err(VfsError::NotFound)
        ));
        root.rename("source", &live, "target").unwrap();
        assert!(live.lookup_no_follow("target").unwrap().ptr_eq(&source));
    }

    #[test]
    fn symlink_quota_failure_preserves_the_directory() {
        assert!(failed_symlink_capacity_reservation_does_not_publish_name_for_test());
    }

    fn failed_symlink_capacity_reservation_does_not_publish_name_for_test() -> bool {
        let filesystem = tmpfs_with_limits(Some(3), None);
        let root = filesystem.root_dir();
        let Ok(directory) = root.as_dir() else {
            return false;
        };

        let capacity_failure_is_atomic =
            matches!(
                directory.create(
                    "link",
                    CreateSpec::Symlink { target: "four" },
                    CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001)
                ),
                Err(VfsError::StorageFull)
            ) && matches!(directory.lookup("link"), Err(VfsError::NotFound));

        let filesystem = tmpfs_with_limits(Some(64), None);
        let root = filesystem.root_dir();
        let Ok(directory) = root.as_dir() else {
            return false;
        };
        let successful_create_is_readable = directory
            .create(
                "link",
                CreateSpec::Symlink { target: "target" },
                CreateAttr::new(NodePermission::from_bits_truncate(0o777), 1000, 1001),
            )
            .and_then(|entry| entry.read_link())
            .is_ok_and(|target| target == "target");

        capacity_failure_is_atomic && successful_create_is_readable
    }
}
