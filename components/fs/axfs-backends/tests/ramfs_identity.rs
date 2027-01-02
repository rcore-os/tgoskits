#![cfg(feature = "host-test")]

use std::sync::{Arc, Weak};

use ax_fs_ng::file::resident_file;
use ax_runtime as _;
use ax_sync::Mutex;
use axfs_backends::memory::tmpfs;
use axfs_ng_vfs::{
    AllowAllPolicy, CreateAttr, CreateSpec, DentryPosition, FilesystemId, InodeId,
    InodeLifecycleObserver, LocationBinding, Mountpoint, NodePermission, PinnedLocation,
    RemoveEffect, RenameOptions, SlotAfter, VfsDomain, VfsError,
};
use axfs_ramfs::{MemoryFs, MemoryKind};

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

#[test]
fn same_inode_reinstallation_does_not_revive_the_old_binding() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let dir = root.entry().as_dir().unwrap();
    root.create("slot", CreateSpec::Regular, ATTR).unwrap();
    let observed = dir.lookup("slot").unwrap();
    let alias = root
        .link("alias", &root.lookup_no_follow("slot").unwrap())
        .unwrap();
    root.unlink("slot", false).unwrap();
    root.link("slot", &alias).unwrap();
    let replacement = dir.lookup("slot").unwrap();
    assert_eq!(replacement.inode(), observed.inode());
    assert!(!replacement.ptr_eq(&observed));

    dir.clear_cached_entries();
    assert!(matches!(
        observed.position(),
        DentryPosition::Disconnected { parent, name }
            if parent.ptr_eq(root.entry()) && name.as_ref() == "slot"
    ));
    assert!(matches!(
        replacement.position(),
        DentryPosition::Linked { parent, name }
            if parent.ptr_eq(root.entry()) && name.as_ref() == "slot"
    ));
    let pin = PinnedLocation::new(root.lookup_no_follow("slot").unwrap()).unwrap();
    assert!(pin.entry().ptr_eq(&replacement));
    root.unlink("slot", false).unwrap();
    assert!(!pin.entry().is_linked());
    assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));
}

#[test]
fn transient_shadow_does_not_retire_the_backing_file() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let directory = root.entry().as_dir().unwrap();
    let backing = root.create("bad-entry", CreateSpec::Regular, ATTR).unwrap();
    directory.clear_cached_entries();
    root.mountpoint().set_readonly(true).unwrap();
    let transient = root
        .create_transient_mount_dir("bad-entry", ATTR.permission, 0, 0)
        .unwrap();
    assert!(transient.is_dir());
    assert!(
        root.lookup_no_follow("bad-entry")
            .unwrap()
            .ptr_eq(&transient)
    );
    assert!(
        root.create_transient_mount_dir("bad-entry", ATTR.permission, 1, 1)
            .unwrap()
            .ptr_eq(&transient)
    );
    root.mountpoint().set_readonly(false).unwrap();
    assert_eq!(
        root.rename("bad-entry", &root, "cleaned"),
        Err(VfsError::ResourceBusy),
    );
    directory.clear_cached_entries();
    let current = root.lookup_no_follow("bad-entry").unwrap();
    assert!(
        current.ptr_eq(&backing),
        "transient shadow retired the live backing identity"
    );
    root.rename("bad-entry", &root, "cleaned").unwrap();
    assert!(root.lookup_no_follow("cleaned").unwrap().ptr_eq(&backing));
}

#[test]
fn mounted_transient_shadow_survives_shared_directory_cache_clear() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let parent = root.create("parent", CreateSpec::Directory, ATTR).unwrap();
    let alias = root.create("alias", CreateSpec::Directory, ATTR).unwrap();
    let alias_root = alias.bind_mount(&parent, false).unwrap().root_location();
    let backing = parent.create("slot", CreateSpec::Regular, ATTR).unwrap();

    root.mountpoint().set_readonly(true).unwrap();
    let transient = parent
        .create_transient_mount_dir("slot", ATTR.permission, 0, 0)
        .unwrap();
    let mounted = transient.mount(&tmpfs()).unwrap().root_location();
    assert!(parent.lookup_no_follow("slot").unwrap().ptr_eq(&mounted));

    // Normal unmount clears the directory shared with `parent`, but the
    // non-recursive bind did not inherit its child mount.
    alias_root.unmount().unwrap();
    assert!(
        parent.lookup_no_follow("slot").unwrap().ptr_eq(&mounted),
        "unmounting the alias hid the live mount"
    );

    mounted.unmount().unwrap();
    parent.entry().as_dir().unwrap().clear_cached_entries();
    assert!(parent.lookup_no_follow("slot").unwrap().ptr_eq(&backing));
    assert_eq!(
        transient.mount(&tmpfs()).unwrap_err(),
        VfsError::ResourceBusy,
        "a reclaimed shadow must not accept a new mount"
    );
}

struct RecordingLifecycleObserver {
    retired: Mutex<Vec<(FilesystemId, InodeId)>>,
}

impl RecordingLifecycleObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            retired: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<(FilesystemId, InodeId)> {
        core::mem::take(&mut *self.retired.lock())
    }
}

impl InodeLifecycleObserver for RecordingLifecycleObserver {
    fn on_inode_retired(&self, filesystem: FilesystemId, inode: InodeId) {
        self.retired.lock().push((filesystem, inode));
    }
}

#[test]
fn location_position_tracks_linked_renamed_disconnected_and_mount_root() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let root_pos = root.position();
    assert_eq!(root_pos.binding, LocationBinding::Root);
    assert!(root_pos.parent.is_none());
    assert!(root_pos.name.is_empty());

    let dir = root.create("dir", CreateSpec::Directory, ATTR).unwrap();
    let file = dir.create("a.txt", CreateSpec::Regular, ATTR).unwrap();
    let linked = file.position();
    assert_eq!(linked.binding, LocationBinding::Linked);
    assert!(linked.parent.as_ref().is_some_and(|p| p.ptr_eq(&dir)));
    assert_eq!(linked.name.as_ref(), "a.txt");

    dir.rename("a.txt", &dir, "b.txt").unwrap();
    let renamed = file.position();
    assert_eq!(renamed.binding, LocationBinding::Linked);
    assert!(renamed.parent.as_ref().is_some_and(|p| p.ptr_eq(&dir)));
    assert_eq!(renamed.name.as_ref(), "b.txt");

    let mut txn = root.mountpoint().domain().write_namespace();
    let report = dir
        .unlink_checked_in(&mut txn, "b.txt", false, false, &AllowAllPolicy)
        .unwrap();
    drop(txn);
    assert!(matches!(report.outcome.effect, RemoveEffect::Removed));
    assert!(report.outcome.status.is_ok());
    let removed = report.removed.as_ref().expect("removed entry snapshot");
    assert_eq!(removed.inode, InodeId::new(file.inode()));
    assert_eq!(removed.parent_inode, InodeId::new(dir.inode()));
    assert_eq!(removed.name.as_ref(), "b.txt");
    drop(report);

    let disconnected = file.position();
    assert_eq!(disconnected.binding, LocationBinding::Disconnected);
    assert!(disconnected.parent.as_ref().is_some_and(|p| p.ptr_eq(&dir)));
    assert_eq!(disconnected.name.as_ref(), "b.txt");

    let mnt_target = root.create("mnt", CreateSpec::Directory, ATTR).unwrap();
    let mounted = mnt_target.mount(&tmpfs()).unwrap().root_location();
    let mounted_pos = mounted.position();
    assert_eq!(mounted_pos.binding, LocationBinding::Linked);
    assert!(mounted_pos.parent.as_ref().is_some_and(|p| p.ptr_eq(&root)));
    assert_eq!(mounted_pos.name.as_ref(), "mnt");
    mounted.unmount().unwrap();
}

#[test]
fn ramfs_inode_retirement_waits_for_final_link_and_open_reference() {
    let domain = VfsDomain::new();
    let (fs, _) = MemoryFs::create(
        &domain,
        MemoryKind::Tmpfs {
            bytes: None,
            inodes: None,
        },
        resident_file,
    );
    let fs_id = fs.id();
    let observer = RecordingLifecycleObserver::new();
    let weak = Arc::downgrade(&observer) as Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak);

    let root = Mountpoint::new_root(&fs).root_location();
    let file = root.create("held.txt", CreateSpec::Regular, ATTR).unwrap();
    let inode = InodeId::new(file.inode());
    let alias = root.link("alias.txt", &file).unwrap();
    drop(alias);

    // Unlinking the first hardlink keeps nlink > 0: no retirement.
    root.unlink("held.txt", false).unwrap();
    assert!(observer.take().is_empty());

    // Unlinking the final hardlink while `file` is still held defers retirement.
    root.unlink("alias.txt", false).unwrap();
    assert!(observer.take().is_empty());

    // Releasing the final reference retires the inode exactly once.
    drop(file);
    assert_eq!(observer.take(), vec![(fs_id, inode)]);
}

#[test]
fn remove_and_rename_reports_defer_retirement_until_released_outside_lock() {
    let domain = VfsDomain::new();
    let (fs, _) = MemoryFs::create(
        &domain,
        MemoryKind::Tmpfs {
            bytes: None,
            inodes: None,
        },
        resident_file,
    );
    let fs_id = fs.id();
    let observer = RecordingLifecycleObserver::new();
    let weak = Arc::downgrade(&observer) as Weak<dyn InodeLifecycleObserver>;
    domain.register_inode_lifecycle_observer(weak);

    let root = Mountpoint::new_root(&fs).root_location();

    // 1. RemoveReport retains the unlinked entry until released outside NamespaceWrite.
    let closed_inode = {
        let f = root
            .create("closed.txt", CreateSpec::Regular, ATTR)
            .unwrap();
        InodeId::new(f.inode())
    };
    let mut txn = domain.write_namespace();
    let mut rm_report = root
        .unlink_checked_in(&mut txn, "closed.txt", false, false, &AllowAllPolicy)
        .unwrap();
    drop(txn);
    assert!(observer.take().is_empty());
    rm_report.release_removed_entry();
    assert_eq!(observer.take(), vec![(fs_id, closed_inode)]);

    // 2. RenameReport retains a closed overwritten destination until released outside NamespaceWrite.
    let src_inode = {
        let f = root.create("src.txt", CreateSpec::Regular, ATTR).unwrap();
        InodeId::new(f.inode())
    };
    let dst_inode = {
        let f = root.create("dst.txt", CreateSpec::Regular, ATTR).unwrap();
        InodeId::new(f.inode())
    };
    let mut txn = domain.write_namespace();
    let mut rename_report = root
        .rename_checked_report_in(
            &mut txn,
            "src.txt",
            (&root, "dst.txt"),
            RenameOptions::REPLACE,
            &AllowAllPolicy,
        )
        .unwrap();
    drop(txn);
    assert!(matches!(
        rename_report.outcome.effect.target,
        SlotAfter::Source
    ));
    let renamed = rename_report.renamed.as_ref().expect("renamed snapshot");
    assert_eq!(renamed.source_inode, src_inode);
    assert_eq!(renamed.target.as_ref().map(|t| t.inode), Some(dst_inode));
    assert!(observer.take().is_empty());
    rename_report.release_replaced_entry();
    assert_eq!(observer.take(), vec![(fs_id, dst_inode)]);

    // 3. Overwriting an open file defers retirement until both report and open handle drop.
    let open_dst = root
        .create("open_dst.txt", CreateSpec::Regular, ATTR)
        .unwrap();
    let open_dst_inode = InodeId::new(open_dst.inode());
    let mut txn = domain.write_namespace();
    let mut open_report = root
        .rename_checked_report_in(
            &mut txn,
            "dst.txt",
            (&root, "open_dst.txt"),
            RenameOptions::REPLACE,
            &AllowAllPolicy,
        )
        .unwrap();
    drop(txn);
    open_report.release_replaced_entry();
    assert!(observer.take().is_empty());
    drop(open_dst);
    assert_eq!(observer.take(), vec![(fs_id, open_dst_inode)]);
}
