#![cfg(feature = "host-test")]

use ax_runtime as _;
use axfs_backends::memory::tmpfs;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DentryPosition, Mountpoint, NodePermission, PinnedLocation, VfsError,
};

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
