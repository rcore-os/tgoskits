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

/// Creates an empty ramfs filesystem.
pub fn ramfs() -> Filesystem {
    create_memory_fs(MemoryKind::Ramfs).0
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
}
