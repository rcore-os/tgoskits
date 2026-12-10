#![cfg(feature = "host-test")]

use ax_runtime as _;
use axfs_backends::memory::tmpfs;
use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, Location, MountNamespace, Mountpoint,
    NodePermission, TerminalSlotError, VfsError, VfsResult,
};

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

#[test]
fn stale_terminal_observations_never_select_a_replacement() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let ns = MountNamespace::from_location(&root);
    let missing = ns.terminal_observation(&root, "slot", None).unwrap();
    let first = root.create("slot", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        missing.create_missing(ATTR, &AllowAllPolicy).unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(root.lookup_no_follow("slot").unwrap().ptr_eq(&first));

    let pin = ns
        .terminal_observation(&root, "slot", Some(&first))
        .unwrap()
        .pin_existing(&AllowAllPolicy)
        .unwrap();
    let stale = ns
        .terminal_observation(&root, "slot", Some(&first))
        .unwrap();
    let alias = root.link("alias", &first).unwrap();
    root.unlink("slot", false).unwrap();
    let replacement = root.link("slot", &alias).unwrap();
    assert_eq!(replacement.inode(), first.inode());
    assert!(!replacement.ptr_eq(&first));
    assert_eq!(
        stale.pin_existing(&AllowAllPolicy).unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(pin.ptr_eq(&first));
    assert!(!pin.ptr_eq(&root.lookup_no_follow("slot").unwrap()));
}

struct ParentPolicy<F>(F);

impl<F: Fn(&Location, NodePermission) -> VfsResult<()>> AccessPolicy for ParentPolicy<F> {
    fn check_access(&self, parent: &Location, mask: NodePermission) -> VfsResult<()> {
        (self.0)(parent, mask)
    }

    fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
        unreachable!("regular creation only checks access to its parent")
    }

    fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
        unreachable!("regular creation only checks access to its parent")
    }
}

#[test]
fn creation_reservation_conflicts_only_with_its_slot_and_parent_binding() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let parent = root.create("parent", CreateSpec::Directory, ATTR).unwrap();
    let ns = MountNamespace::from_location(&root);
    let source = parent.create("source", CreateSpec::Regular, ATTR).unwrap();

    let create = || ns.terminal_observation(&parent, "slot", None).unwrap();
    let deny = ParentPolicy(|dir: &Location, mask: NodePermission| {
        assert!(dir.ptr_eq(&parent));
        assert_eq!(mask.bits(), 0o3);
        assert_eq!(
            dir.create("slot", CreateSpec::Regular, ATTR).unwrap_err(),
            VfsError::ResourceBusy,
        );
        assert_eq!(
            dir.link("slot", &source).unwrap_err(),
            VfsError::ResourceBusy
        );
        assert_eq!(dir.unlink("slot", false), Err(VfsError::ResourceBusy));
        assert_eq!(
            dir.rename("source", dir, "slot"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(
            root.rename("parent", &root, "moved"),
            Err(VfsError::ResourceBusy),
        );
        assert_eq!(
            create().create_missing(ATTR, &AllowAllPolicy).unwrap_err(),
            TerminalSlotError::Reobserve,
        );
        dir.create("other", CreateSpec::Regular, ATTR).unwrap();
        Err(VfsError::PermissionDenied)
    });
    assert_eq!(
        create().create_missing(ATTR, &deny).unwrap_err(),
        TerminalSlotError::Rejected(VfsError::PermissionDenied),
    );
    assert!(matches!(
        parent.lookup_no_follow("slot"),
        Err(VfsError::NotFound)
    ));
    assert!(parent.lookup_no_follow("source").unwrap().ptr_eq(&source));

    let readonly = ParentPolicy(|dir: &Location, _: NodePermission| {
        dir.mountpoint().set_readonly(true)?;
        Ok(())
    });
    assert_eq!(
        create().create_missing(ATTR, &readonly).unwrap_err(),
        TerminalSlotError::Rejected(VfsError::ReadOnlyFilesystem),
    );
    assert!(matches!(
        parent.lookup_no_follow("slot"),
        Err(VfsError::NotFound)
    ));

    parent.mountpoint().set_readonly(false).unwrap();
    let created = create().create_missing(ATTR, &AllowAllPolicy).unwrap();
    assert!(parent.lookup_no_follow("slot").unwrap().ptr_eq(&created));
    root.rename("parent", &root, "moved").unwrap();
    assert!(root.lookup_no_follow("moved").unwrap().ptr_eq(&parent));
}

#[test]
fn cache_only_publishers_cannot_replace_a_parent_with_reserved_children() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let directory = root.entry().as_dir().unwrap();
    let parent = root.create("parent", CreateSpec::Directory, ATTR).unwrap();
    let ns = MountNamespace::from_location(&root);
    let during_reservation = ParentPolicy(|_: &Location, _: NodePermission| {
        directory.clear_cached_entries();
        root.mountpoint().set_readonly(true)?;
        let unrelated = root
            .create_transient_mount_dir("unrelated", ATTR.permission, 0, 0)
            .unwrap();
        assert!(
            root.lookup_no_follow("unrelated")
                .unwrap()
                .ptr_eq(&unrelated)
        );
        directory.insert_cache("parent".into(), unrelated.entry().clone());
        let winner = root
            .create_transient_mount_dir("parent", ATTR.permission, 0, 0)
            .unwrap();
        assert!(
            winner.ptr_eq(&parent),
            "cache-only insertion replaced the backing parent"
        );
        root.mountpoint().set_readonly(false)?;
        Ok(())
    });
    let created = ns
        .terminal_observation(&parent, "child", None)
        .unwrap()
        .create_missing(ATTR, &during_reservation)
        .unwrap();
    let visible = root.lookup_no_follow("parent").unwrap();
    assert!(visible.lookup_no_follow("child").unwrap().ptr_eq(&created));
    root.rename("parent", &root, "moved").unwrap();
    assert!(root.lookup_no_follow("moved").unwrap().ptr_eq(&parent));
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
    let ns = MountNamespace::from_location(&root);
    assert_eq!(
        ns.terminal_observation(&root, "bad-entry", Some(&transient))
            .unwrap()
            .pin_existing(&AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Rejected(VfsError::OperationNotSupported),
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
