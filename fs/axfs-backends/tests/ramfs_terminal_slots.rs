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
        dir.mountpoint().set_readonly(true);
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

    parent.mountpoint().set_readonly(false);
    let created = create().create_missing(ATTR, &AllowAllPolicy).unwrap();
    assert!(parent.lookup_no_follow("slot").unwrap().ptr_eq(&created));
    root.rename("parent", &root, "moved").unwrap();
    assert!(root.lookup_no_follow("moved").unwrap().ptr_eq(&parent));
}
